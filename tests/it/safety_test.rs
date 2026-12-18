//! Safe transitions: manifest sources, the transition journal, conditional rollback, the
//! activation contract and the pointer generation.
//!
//! These reuse the pipeline fixture (a real signed manifest, a real receiver run, real shell
//! commands as the activation adapter); only the world outside the process is a fake.

use std::fs;
use std::path::{Path, PathBuf};

use nixdeploy::manifest::HttpFetcher;
use nixdeploy::{Outcome, Stage};

use crate::pipeline_test::{Fixture, NEW_PATH, OLD_PATH};

/// Rewrites a rendered receiver config in place through `edit`.
pub(crate) fn patch_config(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut doc: serde_json::Value =
        serde_json::from_slice(&fs::read(path).expect("read config")).expect("parse config");
    edit(&mut doc);
    fs::write(path, serde_json::to_vec_pretty(&doc).unwrap()).expect("write config");
}

/// A copy of the fixture's manifest (and its detached signature) under another name.
fn copy_manifest(fixture: &Fixture, name: &str, tamper: bool) -> PathBuf {
    let copy = fixture.dir.join(name);
    let mut body = fs::read_to_string(&fixture.manifest).expect("read manifest");
    if tamper {
        body = body.replace("rev-1", "rev-X");
    }
    fs::write(&copy, body).expect("write manifest copy");
    let mut sig = fixture.manifest.clone().into_os_string();
    sig.push(".sig");
    let mut copy_sig = copy.clone().into_os_string();
    copy_sig.push(".sig");
    fs::copy(&sig, &copy_sig).expect("copy signature");
    copy
}

fn use_sources(config: &Path, sources: &[String]) {
    patch_config(config, |doc| {
        let manifest = doc["manifest"].as_object_mut().unwrap();
        manifest.remove("url");
        manifest.insert("sources".to_string(), serde_json::json!(sources));
    });
}

// ---------------------------------------------------------------------------------------
// S1: manifest sources
// ---------------------------------------------------------------------------------------

#[test]
fn a_file_source_is_verified_like_an_http_one_and_converges() {
    let fixture = Fixture::new("sources-file", None);
    let config = fixture.config(Some(10_000), None, false);
    let source = copy_manifest(&fixture, "origin-manifest.json", false);
    use_sources(&config, &[source.display().to_string()]);
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string()
        }
    );
}

#[test]
fn a_file_url_reads_the_same_bytes_as_the_path() {
    let fixture = Fixture::new("sources-fileurl", None);
    let config = fixture.config(Some(10_000), None, false);
    let source = copy_manifest(&fixture, "origin-manifest.json", false);
    use_sources(&config, &[format!("file://{}", source.display())]);
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
}

#[test]
fn sources_are_tried_in_order_and_an_unreachable_first_one_is_skipped() {
    let fixture = Fixture::new("sources-order", None);
    let config = fixture.config(Some(10_000), None, false);
    let source = copy_manifest(&fixture, "origin-manifest.json", false);
    use_sources(
        &config,
        &[
            // The network source of the incident: the machine that serves it is being restarted.
            "http://127.0.0.1:1/manifest.json".to_string(),
            "/nonexistent/origin/manifest.json".to_string(),
            source.display().to_string(),
        ],
    );
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
}

#[test]
fn a_source_whose_bytes_do_not_verify_is_skipped_not_trusted() {
    let fixture = Fixture::new("sources-tampered", None);
    let config = fixture.config(Some(10_000), None, false);
    let tampered = copy_manifest(&fixture, "tampered.json", true);
    let good = copy_manifest(&fixture, "good.json", false);
    use_sources(
        &config,
        &[tampered.display().to_string(), good.display().to_string()],
    );
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
}

#[test]
fn when_no_source_verifies_every_failure_is_listed_and_nothing_activates() {
    let fixture = Fixture::new("sources-none", None);
    let config = fixture.config(Some(10_000), None, false);
    let tampered = copy_manifest(&fixture, "tampered.json", true);
    use_sources(
        &config,
        &[
            "/nonexistent/origin/manifest.json".to_string(),
            tampered.display().to_string(),
        ],
    );
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);

    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed {
            stage: Stage::Manifest,
            detail,
        } => {
            assert!(
                detail.contains("/nonexistent/origin/manifest.json"),
                "{detail}"
            );
            assert!(detail.contains("tampered.json"), "{detail}");
            assert!(detail.contains("signature"), "{detail}");
        }
        other => panic!("want a Manifest failure listing both sources, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_single_legacy_url_behaves_exactly_as_before_and_a_bad_source_is_a_config_error() {
    let fixture = Fixture::new("sources-config", None);
    let config = fixture.config(Some(10_000), None, false);
    // The legacy `url` alone is still a complete config.
    assert!(nixdeploy::receive::load_config(&config).is_ok());

    for bad in [
        serde_json::json!([]),
        serde_json::json!(["ftp://example.org/m"]),
        serde_json::json!(["relative/path"]),
    ] {
        patch_config(&config, |doc| {
            let manifest = doc["manifest"].as_object_mut().unwrap();
            manifest.remove("url");
            manifest.insert("sources".to_string(), bad.clone());
        });
        assert!(
            nixdeploy::receive::load_config(&config).is_err(),
            "{bad} must not load"
        );
    }
}

// ---------------------------------------------------------------------------------------
// S2: the transition journal and the switch unit
// ---------------------------------------------------------------------------------------

use nixdeploy::switch;
use nixdeploy::transition::{self, Journal, Phase};

use crate::pipeline_test::sh;

const OTHER: &str = "/nix/store/11111111111111111111111111111111-system-other";

/// The activation of the ordinary fixture config, but every call is also logged (one target per
/// line) and, when `watch` is set, the journal as it is AT THAT MOMENT is copied aside: the
/// receiver must have written its intent before it changed anything.
fn logging_activation(fixture: &Fixture, config: &Path, watch: Option<&Path>) -> PathBuf {
    let log = fixture.dir.join("activations.log");
    let journal_copy = watch
        .map(|dir| {
            format!(
                "; cp {}/transition-nixos.json {}/seen-at-activation.json",
                dir.display(),
                fixture.dir.display()
            )
        })
        .unwrap_or_default();
    let activate = sh(&format!(
        "printf %s $0 > {state}; echo $0 >> {log}{journal_copy}",
        state = fixture.state.display(),
        log = log.display(),
    ));
    patch_config(config, |doc| {
        doc["activation"]["activate"] = activate.into();
    });
    log
}

fn state_dir(config: &Path) -> PathBuf {
    nixdeploy::receive::load_config(config)
        .expect("load config")
        .state_directory
}

fn journal(config: &Path) -> Option<Journal> {
    let cfg = nixdeploy::receive::load_config(config).expect("load config");
    transition::load(&cfg).expect("read journal")
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A journal as an earlier, interrupted run would have left it.
fn seed_journal(config: &Path, target: &str, predecessor: &str, phase: Phase) {
    let cfg = nixdeploy::receive::load_config(config).expect("load config");
    let mut journal = Journal::intent(&cfg, target, predecessor, None, 1_785_758_000);
    journal.phase = phase;
    transition::store(&cfg, &mut journal, 1_785_758_001).expect("seed journal");
}

#[test]
fn intent_is_on_disk_before_the_switch_and_the_journal_ends_completed() {
    let fixture = Fixture::new("tx-intent", None);
    let config = fixture.config(Some(10_000), None, false);
    let dir = state_dir(&config);
    let log = logging_activation(&fixture, &config, Some(&dir));
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(lines(&log), vec![NEW_PATH.to_string()]);
    let seen: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.dir.join("seen-at-activation.json")).unwrap())
            .unwrap();
    assert_eq!(seen["phase"], "switching", "the intent precedes the switch");
    assert_eq!(seen["target"], NEW_PATH);
    assert_eq!(seen["predecessor"], OLD_PATH);
    let end = journal(&config).expect("the journal stays as the record of the last transition");
    assert_eq!(end.phase, Phase::Completed);
    assert!(end.switch_ok);
    assert_eq!(end.attempts, 1);
}

#[test]
fn a_rejected_target_ends_its_journal_rolled_back() {
    let fixture = Fixture::new("tx-rolled-back", None);
    let (config, _state, _attempts, _health) = fixture.partial_activation_config(0);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(journal(&config).unwrap().phase, Phase::RolledBack);
}

#[test]
fn an_unwritable_journal_means_nothing_is_activated() {
    let fixture = Fixture::new("tx-unwritable", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // The journal's place is taken by a non-empty directory: it can be neither read as a
    // journal nor replaced by one.
    let place = transition::journal_path(&nixdeploy::receive::load_config(&config).unwrap());
    fs::create_dir_all(place.join("x")).unwrap();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match outcome {
        Outcome::Failed { stage, .. } => assert_eq!(stage, Stage::Transition),
        other => panic!("want a Transition failure, got {other:?}"),
    }
    assert!(lines(&log).is_empty(), "no activation without a journal");
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn an_interrupted_switch_is_resumed_before_any_other_target_is_accepted() {
    let fixture = Fixture::new("tx-resume", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // An earlier run decided on OTHER and was killed in the middle of the switch. The pointer
    // meanwhile names NEW_PATH.
    seed_journal(&config, OTHER, OLD_PATH, Phase::Switching);
    let mut env = fixture.env(None);
    env.present.insert(OTHER.to_string());

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(
        lines(&log),
        vec![OTHER.to_string(), NEW_PATH.to_string()],
        "the unfinished transition is finished first, then the published target is taken"
    );
    assert_eq!(journal(&config).unwrap().target, NEW_PATH);
    assert_eq!(journal(&config).unwrap().phase, Phase::Completed);
}

#[test]
fn a_transition_that_never_started_is_closed_without_touching_the_machine() {
    let fixture = Fixture::new("tx-intent-only", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    seed_journal(&config, OTHER, OLD_PATH, Phase::Intent);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(
        lines(&log),
        vec![NEW_PATH.to_string()],
        "OTHER was never started, so it is not started now"
    );
}

#[test]
fn a_switch_unit_records_its_result_and_a_finished_switch_is_not_repeated() {
    let fixture = Fixture::new("tx-supervised", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // The receiver's supervisor: runs the real `nixdeploy switch` and waits, as
    // `systemctl start --wait` does for the declared unit.
    let supervisor = sh(&format!(
        "{} switch -config {}",
        env!("CARGO_BIN_EXE_nixdeploy"),
        config.display()
    ));
    patch_config(&config, |doc| {
        doc["activation"]["supervisor"] = supervisor.into();
    });
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(lines(&log), vec![NEW_PATH.to_string()]);
    let end = journal(&config).unwrap();
    assert_eq!(end.phase, Phase::Completed);
    assert!(end.switch_ok && end.switch_ran);
    assert_eq!(end.observed_path.as_deref(), Some(NEW_PATH));
}

#[test]
fn a_receiver_that_died_while_the_switch_unit_ran_resumes_from_the_recorded_result() {
    let fixture = Fixture::new("tx-died-waiting", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // The earlier receiver recorded its intent, handed the switch to the unit and was stopped.
    // The unit went on and finished: that is the whole point of the unit.
    seed_journal(&config, NEW_PATH, OLD_PATH, Phase::Switching);
    switch::run(&config).expect("the switch unit runs the recorded transition");
    assert_eq!(lines(&log), vec![NEW_PATH.to_string()]);
    assert_eq!(journal(&config).unwrap().phase, Phase::Switched);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::AlreadyCurrent {
            rev: NEW_PATH.to_string()
        },
        "the target is active and judged: nothing more to do"
    );
    assert_eq!(
        lines(&log),
        vec![NEW_PATH.to_string()],
        "the finished switch is read from the journal, not run again"
    );
    assert_eq!(journal(&config).unwrap().phase, Phase::Completed);
}

#[test]
fn a_switch_unit_that_reports_nothing_leaves_the_machine_and_the_journal_alone() {
    let fixture = Fixture::new("tx-silent-unit", None);
    let (config, _state, attempts, _health) = fixture.partial_activation_config(0);
    // The supervisor returns at once and never ran the switch (the unit could not be started).
    patch_config(&config, |doc| {
        doc["activation"]["supervisor"] = sh("exit 0").into();
    });
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, .. } => assert_eq!(*stage, Stage::Transition),
        other => panic!("want a Transition failure, got {other:?}"),
    }
    assert!(!attempts.exists(), "nothing was activated");
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert!(
        !state_dir(&config)
            .join("rejected-target-nixos.json")
            .exists(),
        "an unknown result pins nothing"
    );
    assert_eq!(
        journal(&config).unwrap().phase,
        Phase::Switching,
        "the journal stays open: the next run continues this transition"
    );
}

#[test]
fn work_left_by_an_interrupted_switch_is_completed_before_the_next_target() {
    let fixture = Fixture::new("tx-pending", None);
    let config = fixture.config(Some(10_000), None, false);
    let leftover = fixture.dir.join("start-list");
    fs::write(&leftover, b"service.a\nservice.b\n").unwrap();
    let log = fixture.dir.join("activations.log");
    // Completing the switch removes the leftover, as the real backend's second run does.
    let activate = sh(&format!(
        "printf %s $0 > {state}; echo $0 >> {log}; rm -f {leftover}",
        state = fixture.state.display(),
        log = log.display(),
        leftover = leftover.display()
    ));
    patch_config(&config, |doc| {
        doc["activation"]["activate"] = activate.into();
        doc["activation"]["pending"] = sh(&format!("test -e {}", leftover.display())).into();
    });
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(
        lines(&log),
        vec![OLD_PATH.to_string(), NEW_PATH.to_string()],
        "the active closure's switch is completed first"
    );
}

#[test]
fn an_interrupted_switch_that_cannot_be_completed_blocks_every_target() {
    let fixture = Fixture::new("tx-pending-fails", None);
    let config = fixture.config(Some(10_000), None, false);
    let leftover = fixture.dir.join("start-list");
    fs::write(&leftover, b"service.a\n").unwrap();
    patch_config(&config, |doc| {
        doc["activation"]["activate"] = sh("exit 1").into();
        doc["activation"]["pending"] = sh(&format!("test -e {}", leftover.display())).into();
    });
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, .. } => assert_eq!(*stage, Stage::Transition),
        other => panic!("want a Transition failure, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH, "NEW was not accepted");
    assert_eq!(journal(&config).unwrap().phase, Phase::Blocked);
}
