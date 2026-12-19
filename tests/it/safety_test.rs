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

// ---------------------------------------------------------------------------------------
// Signed releases (schema v4) for the receiver, used by S3 and S5
// ---------------------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use nixdeploy::manifest::{parse_signing_key, Backend, Fetcher};
use nixdeploy::release::{
    Artifact, ArtifactProvenance, ArtifactRequirements, BuilderProvenance, NoReturnPoint,
    PromotionRequest, PromotionStatus, ReleaseBootSpec, ReleaseHostEntry, ReleasePlaneEntry,
    ReleaseStore, SourceProvenance, TransitionDeclaration,
};

pub(crate) fn v4_artifact(path: &str, byte: u8, revision_digit: char) -> Artifact {
    Artifact {
        target: path.to_string(),
        nar_hash: format!("sha256-{}", BASE64.encode([byte; 32])),
        closure_digest: format!("sha256:{}", format!("{:02x}", byte + 64).repeat(32)),
        provenance: ArtifactProvenance {
            source: SourceProvenance {
                repository: "https://example.org/infra".to_string(),
                revision: std::iter::repeat_n(revision_digit, 40).collect(),
                lock_digest: format!("sha256:{}", format!("{:02x}", byte).repeat(32)),
            },
            builder: BuilderProvenance {
                id: "builder-a/x86_64-linux".to_string(),
                nix_version: "nix (Nix) 2.35.1".to_string(),
                store_version: "2.35.1".to_string(),
            },
        },
        requirements: ArtifactRequirements {
            system: "x86_64-linux".to_string(),
            minimum_store_version: "2.18.0".to_string(),
        },
    }
}

pub(crate) fn v4_candidates(
    target: &str,
    byte: u8,
    declaration: Option<TransitionDeclaration>,
) -> BTreeMap<String, ReleaseHostEntry> {
    [(
        "host-a".to_string(),
        ReleaseHostEntry {
            planes: [(
                "nixos".to_string(),
                ReleasePlaneEntry {
                    backend: Backend::Nixos,
                    identity: None,
                    artifact: v4_artifact(target, byte, 'a'),
                    boot: Some(ReleaseBootSpec::None),
                    allow_units: Vec::new(),
                    transition: declaration,
                },
            )]
            .into_iter()
            .collect(),
        },
    )]
    .into_iter()
    .collect()
}

/// Serves the stable channel of a release origin as the receiver's manifest, whatever the URL.
pub(crate) struct ChannelFetcher {
    pub(crate) channel: PathBuf,
}

impl Fetcher for ChannelFetcher {
    fn get(&self, _url: &str) -> Result<String, String> {
        fs::read_to_string(&self.channel).map_err(|e| e.to_string())
    }
}

/// A release origin next to the fixture, signed with the fixture's own key (so the ordinary
/// config's public key verifies it).
pub(crate) struct Origin {
    pub(crate) store: ReleaseStore,
    pub(crate) key_name: String,
    pub(crate) key: ed25519_dalek::SigningKey,
    pub(crate) dir: PathBuf,
}

impl Origin {
    pub(crate) fn new(fixture: &Fixture) -> Origin {
        let (key_name, key) =
            parse_signing_key(&fs::read_to_string(fixture.dir.join("signing.key")).unwrap())
                .expect("fixture signing key");
        let dir = fixture.dir.join("origin");
        Origin {
            store: ReleaseStore::new(&dir),
            key_name,
            key,
            dir,
        }
    }

    /// Promotes `target` as the whole stable set and returns the new generation.
    pub(crate) fn promote(
        &self,
        target: &str,
        byte: u8,
        declaration: Option<TransitionDeclaration>,
        expected_base: Option<String>,
        when: &str,
    ) -> nixdeploy::release::PromotionOutcome {
        let outcome = self
            .store
            .promote(
                &PromotionRequest {
                    candidates: v4_candidates(target, byte, declaration),
                    hosts: BTreeSet::new(),
                    planes: BTreeSet::new(),
                    expected_base,
                    published_at: when.to_string(),
                },
                &self.key_name,
                &self.key,
            )
            .expect("promote");
        assert_eq!(outcome.status, PromotionStatus::Promoted, "{outcome:?}");
        outcome
    }

    /// What a receiver that understands pointers reads: the pointer channel when the origin is
    /// in pointer mode, else the plain one.
    pub(crate) fn channel(&self) -> PathBuf {
        if self.store.pointer_enabled() {
            self.dir.join("channels/stable.pointer.json")
        } else {
            self.plain_channel()
        }
    }

    /// What a receiver that predates pointers reads.
    pub(crate) fn plain_channel(&self) -> PathBuf {
        self.dir.join("channels/stable.json")
    }
}

// ---------------------------------------------------------------------------------------
// S3: conditional rollback
// ---------------------------------------------------------------------------------------

fn storage_change() -> TransitionDeclaration {
    TransitionDeclaration {
        no_return_from: NoReturnPoint::Switch,
        needs: Some("the new storage writer to come up on the new layout".to_string()),
    }
}

/// A receiver whose activation selects the target and then exits `exit` (4 = "target selected,
/// some jobs failed"), with a rollback that leaves a marker and the old path.
fn failing_switch_config(fixture: &Fixture, exit: i32) -> (PathBuf, PathBuf, PathBuf) {
    let config = fixture.config(Some(10_000), None, false);
    let log = fixture.dir.join("activations.log");
    let rollbacks = fixture.dir.join("rollbacks.log");
    patch_config(&config, |doc| {
        doc["activation"]["activate"] = sh(&format!(
            "printf %s $0 > {state}; echo $0 >> {log}; exit {exit}",
            state = fixture.state.display(),
            log = log.display(),
        ))
        .into();
        doc["activation"]["rollback"] = sh(&format!(
            "printf %s {old} > {state}; echo $0 >> {rollbacks}",
            old = OLD_PATH,
            state = fixture.state.display(),
            rollbacks = rollbacks.display(),
        ))
        .into();
    });
    (config, log, rollbacks)
}

fn v4_env(fixture: &Fixture, origin: &Origin) -> crate::pipeline_test::TestEnv {
    let mut env = fixture.env(None);
    env.fetcher = Box::new(ChannelFetcher {
        channel: origin.channel(),
    });
    env
}

#[test]
fn past_a_declared_point_of_no_return_a_failed_switch_is_not_rolled_back() {
    let fixture = Fixture::new("nr-switch", None);
    let origin = Origin::new(&fixture);
    origin.promote(
        NEW_PATH,
        1,
        Some(storage_change()),
        None,
        "2026-12-18T10:00:00Z",
    );
    let (config, log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Blocked, "{detail}");
            assert!(
                detail.contains("the new storage writer"),
                "needs is said: {detail}"
            );
            assert!(detail.contains("nothing was rolled back"), "{detail}");
        }
        other => panic!("want a Blocked failure, got {other:?}"),
    }
    assert!(
        lines(&rollbacks).is_empty(),
        "the predecessor was never activated"
    );
    assert_eq!(
        fixture.current_path(),
        NEW_PATH,
        "the machine is left as it is"
    );
    assert_eq!(
        lines(&log),
        vec![NEW_PATH.to_string()],
        "and not retried in the same run"
    );
    assert!(
        !state_dir(&config)
            .join("rejected-target-nixos.json")
            .exists(),
        "a blocked transition pins nothing"
    );
    let end = journal(&config).unwrap();
    assert_eq!(end.phase, Phase::Blocked);
    assert!(end.past_no_return());
}

#[test]
fn a_blocked_transition_is_continued_forward_by_the_next_run() {
    let fixture = Fixture::new("nr-forward", None);
    let origin = Origin::new(&fixture);
    origin.promote(
        NEW_PATH,
        1,
        Some(storage_change()),
        None,
        "2026-12-18T10:00:00Z",
    );
    let (config, log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed {
            stage: Stage::Blocked,
            ..
        }
    ));

    // What the machine needed has come up: the same activation now ends well.
    patch_config(&config, |doc| {
        doc["activation"]["activate"] = sh(&format!(
            "printf %s $0 > {state}; echo $0 >> {log}",
            state = fixture.state.display(),
            log = log.display(),
        ))
        .into();
    });
    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::AlreadyCurrent {
            rev: NEW_PATH.to_string()
        }
    );
    assert_eq!(journal(&config).unwrap().phase, Phase::Completed);
    assert!(lines(&rollbacks).is_empty(), "never a step backward");
    assert_eq!(
        lines(&log).len(),
        2,
        "one failed switch, one completing it forward"
    );
}

#[test]
fn a_gate_that_fails_after_the_declared_point_is_reported_not_undone() {
    let fixture = Fixture::new("nr-gate", None);
    let origin = Origin::new(&fixture);
    let declaration = TransitionDeclaration {
        no_return_from: NoReturnPoint::Gate,
        needs: None,
    };
    origin.promote(NEW_PATH, 1, Some(declaration), None, "2026-12-18T10:00:00Z");
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 0);
    patch_config(&config, |doc| {
        doc["healthGate"] = serde_json::json!([sh("exit 1")]);
    });
    let env = v4_env(&fixture, &origin);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Blocked, "{detail}");
            assert!(detail.contains("health gate"), "{detail}");
        }
        other => panic!("want a Blocked failure, got {other:?}"),
    }
    assert!(lines(&rollbacks).is_empty());
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn the_gate_point_still_rolls_back_a_switch_that_failed_before_the_gate() {
    let fixture = Fixture::new("nr-gate-early", None);
    let origin = Origin::new(&fixture);
    let declaration = TransitionDeclaration {
        no_return_from: NoReturnPoint::Gate,
        needs: None,
    };
    origin.promote(NEW_PATH, 1, Some(declaration), None, "2026-12-18T10:00:00Z");
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(&outcome, Outcome::Failed { stage, .. } if *stage != Stage::Blocked),
        "{outcome:?}"
    );
    assert!(
        !lines(&rollbacks).is_empty(),
        "the gate point was not reached: today's behaviour"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn without_a_declaration_a_failed_switch_is_rolled_back_as_before() {
    let fixture = Fixture::new("nr-none", None);
    let origin = Origin::new(&fixture);
    origin.promote(NEW_PATH, 1, None, None, "2026-12-18T10:00:00Z");
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Failed { .. }));
    assert!(!lines(&rollbacks).is_empty());
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(journal(&config).unwrap().phase, Phase::RolledBack);
}

#[test]
fn the_declaration_is_signed_into_the_release_and_the_promote_flag_writes_it() {
    // Part of the identity: the same artifact with and without the declaration are two releases.
    let fixture = Fixture::new("nr-signed", None);
    let origin = Origin::new(&fixture);
    let plain = origin.promote(NEW_PATH, 1, None, None, "2026-12-18T10:00:00Z");
    let declared = origin.promote(
        NEW_PATH,
        1,
        Some(storage_change()),
        plain.deployment_set_id.clone(),
        "2026-12-18T10:05:00Z",
    );
    assert_ne!(plain.deployment_set_id, declared.deployment_set_id);

    let parsed = nixdeploy::promote::parse_args(
        &[
            "--targets",
            "t.json",
            "--origin",
            "o",
            "--expected-base",
            "none",
            "--signing-key-file",
            "k",
            "--request-id",
            "r1",
            "--result",
            "r.json",
            "--no-return",
            "host-a/nixos=switch:wait for the storage writer",
        ]
        .map(String::from),
    )
    .expect("parse");
    assert_eq!(parsed.no_return.len(), 1);
    assert_eq!(parsed.no_return[0].host, "host-a");
    assert_eq!(
        parsed.no_return[0].declaration,
        TransitionDeclaration {
            no_return_from: NoReturnPoint::Switch,
            needs: Some("wait for the storage writer".to_string()),
        }
    );
    for bad in [
        "host-a/nixos=never",
        "host-a=switch",
        "host-a/nixos=switch:",
        "=switch",
    ] {
        let result = nixdeploy::promote::parse_args(
            &[
                "--targets",
                "t.json",
                "--origin",
                "o",
                "--expected-base",
                "none",
                "--signing-key-file",
                "k",
                "--request-id",
                "r1",
                "--result",
                "r.json",
                "--no-return",
                bad,
            ]
            .map(String::from),
        );
        assert!(result.is_err(), "{bad} must be a usage error");
    }
}

// ---------------------------------------------------------------------------------------
// S4: the contract gate
// ---------------------------------------------------------------------------------------

/// A world of fake units: the state of each is the content of a file, "starting" one writes
/// `active`, and the failed-units listing is a file.
struct Units {
    dir: PathBuf,
}

impl Units {
    fn new(fixture: &Fixture) -> Units {
        let dir = fixture.dir.join("units");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("failed"), b"").unwrap();
        Units { dir }
    }

    fn set(&self, unit: &str, state: &str) {
        fs::write(self.dir.join(unit), format!("{state}\n")).unwrap();
    }

    fn fail(&self, listing: &str) {
        fs::write(self.dir.join("failed"), listing).unwrap();
    }

    fn started(&self) -> Vec<String> {
        lines(&self.dir.join("started.log"))
    }

    fn state_command(&self) -> String {
        sh(&format!("cat {}/$0", self.dir.display()))
    }

    fn start_command(&self) -> String {
        sh(&format!(
            "echo $0 >> {d}/started.log; echo active > {d}/$0",
            d = self.dir.display()
        ))
    }

    fn failed_command(&self) -> String {
        sh(&format!("cat {}/failed", self.dir.display()))
    }
}

/// The receiver config of a switch that selects the target and exits 4, judged by `contract`
/// (the contract the target closure ships), with a rollback that leaves a marker.
fn contract_world(
    fixture: &Fixture,
    env: &crate::pipeline_test::TestEnv,
    units: &Units,
    contract: serde_json::Value,
) -> (PathBuf, PathBuf) {
    contract_world_exiting(fixture, env, units, contract, 4)
}

/// `contract_world` with a switch that ends with `exit` (0: it succeeds).
fn contract_world_exiting(
    fixture: &Fixture,
    env: &crate::pipeline_test::TestEnv,
    units: &Units,
    mut contract: serde_json::Value,
    exit: i32,
) -> (PathBuf, PathBuf) {
    let (config, _log, rollbacks) = failing_switch_config(fixture, exit);
    patch_config(&config, |doc| {
        doc["activation"]["selectedExitCodes"] = serde_json::json!([4]);
    });
    contract["stateCommand"] = units.state_command().into();
    contract["startCommand"] = units.start_command().into();
    contract["failedCommand"] = units.failed_command().into();
    let shipped = serde_json::json!({
        "plane": { "name": "nixos", "backend": "nixos" },
        "healthGate": [],
        "contract": contract,
    });
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));
    (config, rollbacks)
}

#[test]
fn an_unrelated_failed_unit_is_reported_and_does_not_roll_back_a_good_switch() {
    // The incident: the switch exited 4 because a unit that reports to the cluster failed while
    // the cluster was restarting, and the machine was rolled back for it.
    let fixture = Fixture::new("ct-unrelated", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    units.fail("delivery-time.service  loaded failed failed  accounting\n");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty());
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(journal(&config).unwrap().phase, Phase::Completed);
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(state_dir(&config).join("contract-nixos.json")).unwrap())
            .unwrap();
    let notes = verdict["notes"].to_string();
    assert!(notes.contains("delivery-time.service"), "{notes}");
    assert!(verdict["fatal"].as_array().unwrap().is_empty());
}

#[test]
fn a_required_unit_that_is_down_fails_the_gate_and_rolls_back() {
    let fixture = Fixture::new("ct-required", None);
    let units = Units::new(&fixture);
    units.set("core.service", "failed");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(
                detail.contains("core.service must be active and is failed"),
                "{detail}"
            );
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
    assert!(!lines(&rollbacks).is_empty());
    assert_eq!(fixture.current_path(), OLD_PATH);
}

// ---- contract.mode: `report` judges and records, `enforce` (the default) decides ----

/// The contract of a machine whose required unit is down after a switch that itself succeeded.
fn violated_contract(mode: Option<&str>) -> serde_json::Value {
    let mut contract = serde_json::json!({ "baseline": ["core.service"] });
    if let Some(mode) = mode {
        contract["mode"] = mode.into();
    }
    contract
}

#[test]
fn a_violation_in_report_mode_leaves_the_generation_in_place_and_records_the_note() {
    let fixture = Fixture::new("ct-report", None);
    let units = Units::new(&fixture);
    units.set("core.service", "failed");
    let env = fixture.env(None);
    let (config, rollbacks) =
        contract_world_exiting(&fixture, &env, &units, violated_contract(Some("report")), 0);
    patch_config(&config, |doc| {
        doc["metrics"] =
            serde_json::json!({ "textfile": fixture.textfile().display().to_string() });
    });

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty(), "report-only never rolls back");
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(journal(&config).unwrap().phase, Phase::Completed);
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(state_dir(&config).join("contract-nixos.json")).unwrap())
            .unwrap();
    let notes = verdict["notes"].to_string();
    assert!(notes.contains("report-only, not enforced"), "{notes}");
    assert!(
        notes.contains("core.service must be active and is failed"),
        "{notes}"
    );
    assert!(verdict["fatal"].as_array().unwrap().is_empty());
    assert!(verdict["unavailable"].as_array().unwrap().is_empty());
    assert!(
        fixture
            .metrics_text()
            .contains("nixdeploy_contract_notes 1\n"),
        "{}",
        fixture.metrics_text()
    );
}

#[test]
fn a_probe_that_cannot_run_in_report_mode_is_a_note_not_an_unavailable_gate() {
    let fixture = Fixture::new("ct-report-unavailable", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) =
        contract_world_exiting(&fixture, &env, &units, violated_contract(Some("report")), 0);
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["failedCommand"] = "/nonexistent/list-failed".into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty());
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(state_dir(&config).join("contract-nixos.json")).unwrap())
            .unwrap();
    assert!(verdict["unavailable"].as_array().unwrap().is_empty());
    let notes = verdict["notes"].to_string();
    assert!(notes.contains("probe could not run"), "{notes}");
}

#[test]
fn the_same_violation_in_enforce_mode_fails_the_gate_and_rolls_back_as_before() {
    // No `mode` at all is enforce: today's behaviour exactly.
    for (tag, mode) in [("absent", None), ("explicit", Some("enforce"))] {
        let fixture = Fixture::new(&format!("ct-enforce-{tag}"), None);
        let units = Units::new(&fixture);
        units.set("core.service", "failed");
        let env = fixture.env(None);
        let (config, rollbacks) =
            contract_world_exiting(&fixture, &env, &units, violated_contract(mode), 0);

        let outcome = nixdeploy::receive::run_with(&config, &env);

        match &outcome {
            Outcome::Failed { stage, detail } => {
                assert_eq!(*stage, Stage::HealthCheckFailed, "{tag}: {detail}");
                assert!(
                    detail.contains("core.service must be active and is failed"),
                    "{tag}: {detail}"
                );
            }
            other => panic!("{tag}: want a failed gate, got {other:?}"),
        }
        assert!(!lines(&rollbacks).is_empty(), "{tag}");
        assert_eq!(fixture.current_path(), OLD_PATH, "{tag}");
    }
}

#[test]
fn report_mode_does_not_let_a_failed_switch_through_on_a_contract_that_judges_nothing() {
    // `selectedExitCodes` hands a switch that reported failed jobs to the contract. A contract in
    // report mode decides nothing, so that handover would pass a failed switch unjudged: the
    // switch's failure is not the contract's, and rolls back as it does without a contract.
    let fixture = Fixture::new("ct-report-exit", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) =
        contract_world(&fixture, &env, &units, violated_contract(Some("report")));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, .. } => assert_eq!(*stage, Stage::Activate, "{outcome:?}"),
        other => panic!("want the failed switch to fail the run, got {other:?}"),
    }
    assert!(!lines(&rollbacks).is_empty());
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_service_the_switch_stopped_must_be_back_and_one_declared_stopped_must_not_be() {
    let fixture = Fixture::new("ct-return", None);
    let units = Units::new(&fixture);
    units.set("writer.service", "inactive"); // stopped by the switch, never came back
    units.set("old.service", "active"); // declared stopped, still running
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "mustReturn": ["writer.service"],
            "services": [{ "unit": "old.service", "state": "inactive" }],
        }),
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(
                detail.contains("writer.service must be active and is inactive"),
                "{detail}"
            );
            assert!(
                detail.contains("old.service must be stopped and is active"),
                "{detail}"
            );
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
}

#[test]
fn expected_mounts_are_read_from_the_mount_table() {
    let fixture = Fixture::new("ct-mounts", None);
    let units = Units::new(&fixture);
    let table = fixture.dir.join("mountinfo");
    fs::write(
        &table,
        "22 1 8:1 / / rw - ext4 /dev/sda1 rw\n40 22 0:30 / /srv/pool rw - zfs p rw\n",
    )
    .unwrap();
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "mounts": ["/srv/pool"],
            "mountsFile": table.display().to_string(),
        }),
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(lines(&rollbacks).is_empty());

    // The same contract with a mount that is not there.
    let fixture = Fixture::new("ct-mounts-missing", None);
    let units = Units::new(&fixture);
    let table = fixture.dir.join("mountinfo");
    fs::write(&table, "22 1 8:1 / / rw - ext4 /dev/sda1 rw\n").unwrap();
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "mounts": ["/srv/pool"],
            "mountsFile": table.display().to_string(),
        }),
    );
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::HealthCheckFailed);
            assert!(detail.contains("/srv/pool is not mounted"), "{detail}");
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
    assert!(!lines(&rollbacks).is_empty());
}

#[test]
fn readiness_is_a_command_and_a_probe_that_cannot_run_is_not_an_unhealthy_machine() {
    let fixture = Fixture::new("ct-ready", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "readiness": [sh("exit 1")] }),
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            ..
        }
    ));
    assert!(!lines(&rollbacks).is_empty());

    let fixture = Fixture::new("ct-ready-broken", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "readiness": ["/nonexistent/probe"] }),
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed {
            stage: Stage::HealthCheckUnavailable,
            ..
        }
    ));
    assert!(
        lines(&rollbacks).is_empty(),
        "a probe that cannot run rolls nothing back"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn deferred_units_start_once_the_rest_holds_and_report_their_own_result() {
    let fixture = Fixture::new("ct-deferred", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "baseline": ["core.service"],
            "deferred": ["delivery-time.service"],
        }),
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(units.started(), vec!["delivery-time.service".to_string()]);

    // Not while the contract fails: a unit that waits for readiness must not be started on a
    // machine that is about to be rolled back.
    let fixture = Fixture::new("ct-deferred-failing", None);
    let units = Units::new(&fixture);
    units.set("core.service", "failed");
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "baseline": ["core.service"],
            "deferred": ["delivery-time.service"],
        }),
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            ..
        }
    ));
    assert!(units.started().is_empty());
}

#[test]
fn a_machine_that_could_no_longer_receive_a_repair_does_not_pass() {
    let fixture = Fixture::new("ct-repair", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(&fixture, &env, &units, serde_json::json!({}));
    // The switch takes the publication's origin away (as a restarted cluster took the pod that
    // served it): the activation selects the target, exits 4, and the manifest is gone.
    let manifest = fixture.dir.join("manifest.json");
    patch_config(&config, |doc| {
        let activate = doc["activation"]["activate"].as_str().unwrap().to_string();
        let activate = activate.replacen(
            " exit 4",
            &format!(" rm -f {}; exit 4", manifest.display()),
            1,
        );
        doc["activation"]["activate"] = activate.into();
    });

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(detail.contains("could not receive a repair"), "{detail}");
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
    assert!(!lines(&rollbacks).is_empty());
}

#[test]
fn the_active_target_is_judged_by_its_contract_on_later_runs_without_starting_anything() {
    let fixture = Fixture::new("ct-active", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({
            "baseline": ["core.service"],
            "deferred": ["delivery-time.service"],
        }),
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert_eq!(units.started().len(), 1);

    units.set("core.service", "failed");
    // The unchanged-publication fast path (receive.rs) reuses a passed check within a boot; a
    // reboot, a changed config or a missing record sends the next run through the full gate.
    fs::remove_file(state_dir(&config).join("converged-nixos.json")).unwrap();
    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(detail.contains("core.service"), "{detail}");
        }
        other => panic!("want a failed gate on the active target, got {other:?}"),
    }
    assert!(
        lines(&rollbacks).is_empty(),
        "no activation this run, so no rollback"
    );
    assert_eq!(
        units.started().len(),
        1,
        "deferred units are started after an activation only"
    );
}

// ---------------------------------------------------------------------------------------
// S5: pointer generation, replay refusal, the receiver's result
// ---------------------------------------------------------------------------------------

use nixdeploy::release::{verify_channel, verify_release};

const WHEN_1: &str = "2026-12-18T10:00:00Z";
const WHEN_2: &str = "2026-12-18T10:05:00Z";
const WHEN_3: &str = "2026-12-18T10:10:00Z";

fn result_record(config: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(state_dir(config).join("result-nixos.json")).unwrap()).unwrap()
}

fn result_of(config: &Path, generation: u64) -> String {
    result_record(config)["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["generation"] == generation)
        .map(|entry| entry["result"].as_str().unwrap().to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn pointer_env(fixture: &Fixture, origin: &Origin) -> crate::pipeline_test::TestEnv {
    let mut env = v4_env(fixture, origin);
    env.present.insert(OTHER.to_string());
    env.present.insert(NEW_PATH.to_string());
    env
}

fn public_key(fixture: &Fixture) -> String {
    fixture.public_key.clone()
}

#[test]
fn a_pointer_carries_a_rising_generation_and_the_predecessor_and_recovery_rebuilds_it() {
    let fixture = Fixture::new("pt-shape", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let b = origin.promote(OTHER, 2, None, a.deployment_set_id.clone(), WHEN_2);
    // A -> B -> A: the old immutable release file is reused, the generation is a new one.
    let c = origin.promote(NEW_PATH, 1, None, b.deployment_set_id.clone(), WHEN_3);
    assert_eq!(c.deployment_set_id, a.deployment_set_id);

    let bytes = fs::read(origin.channel()).unwrap();
    let (doc, identity) = verify_channel(&bytes, &public_key(&fixture)).expect("verify");
    let identity = identity.expect("pointer mode: the channel is a pointer");
    assert_eq!(identity.generation, 3);
    assert_eq!(
        identity.deployment_set_id,
        a.deployment_set_id.clone().unwrap()
    );
    assert_eq!(
        identity.predecessor_deployment_set_id,
        b.deployment_set_id.clone()
    );
    assert_eq!(doc.deployment_set_id, identity.deployment_set_id);
    // The readers of a bare release read the pointer's release without knowing about pointers.
    assert_eq!(
        verify_release(&bytes, &public_key(&fixture))
            .unwrap()
            .deployment_set_id,
        doc.deployment_set_id
    );

    // Recovery rebuilds exactly the bytes the promotion wrote (signatures are deterministic).
    fs::remove_file(origin.channel()).unwrap();
    origin.store.recover(&origin.key).expect("recover");
    assert_eq!(fs::read(origin.channel()).unwrap(), bytes);
}

#[test]
fn without_pointer_mode_the_channel_is_the_plain_release_as_before() {
    let fixture = Fixture::new("pt-off", None);
    let origin = Origin::new(&fixture);
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let bytes = fs::read(origin.channel()).unwrap();
    let release = fs::read(origin.dir.join("releases").join(format!(
        "{}.json",
        a.deployment_set_id.unwrap().trim_start_matches("sha256:")
    )))
    .unwrap();
    assert_eq!(bytes, release);
    assert!(verify_channel(&bytes, &public_key(&fixture))
        .unwrap()
        .1
        .is_none());
}

#[test]
fn a_replay_of_an_older_generation_is_refused_and_a_new_generation_may_go_back() {
    let fixture = Fixture::new("pt-replay", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    let env = pointer_env(&fixture, &origin);

    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let gen1_channel = fs::read(origin.channel()).unwrap();
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    let b = origin.promote(OTHER, 2, None, a.deployment_set_id.clone(), WHEN_2);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert_eq!(fixture.current_path(), OTHER);
    assert_eq!(result_record(&config)["appliedGeneration"], 2);

    // Yesterday's signed channel served again (a stale mirror, a replaying attacker).
    fs::write(origin.channel(), &gen1_channel).unwrap();
    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(detail.contains("replay refused"), "{detail}");
        }
        other => panic!("want a replay refusal, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OTHER, "nothing moved");
    assert_eq!(lines(&log).len(), 2, "no activation for the replay");
    assert_eq!(result_of(&config, 1), "superseded");
    assert_eq!(
        result_record(&config)["appliedGeneration"],
        2,
        "the replay did not unapply 2"
    );

    // The publisher's way back is a NEW generation naming the older set.
    origin.promote(NEW_PATH, 1, None, b.deployment_set_id, WHEN_3);
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(result_of(&config, 3), "applied");
    assert_eq!(result_record(&config)["appliedGeneration"], 3);
}

#[test]
fn two_sets_under_one_generation_and_a_bare_release_after_a_pointer_are_refused() {
    let fixture = Fixture::new("pt-fork", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let config = fixture.config(Some(10_000), None, false);
    let env = pointer_env(&fixture, &origin);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);

    // This plane remembers having accepted generation 1 as a different set.
    fs::write(
        state_dir(&config).join("pointer-nixos.json"),
        serde_json::json!({
            "version": 1, "plane": "nixos", "generation": 1,
            "deploymentSetId": format!("sha256:{}", "0".repeat(64)), "acceptedAt": 1
        })
        .to_string(),
    )
    .unwrap();
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Manifest);
            assert!(detail.contains("under the same generation"), "{detail}");
        }
        other => panic!("want a fork refusal, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);

    // And a channel that is no longer a pointer, on a plane that accepted one.
    fs::write(
        state_dir(&config).join("pointer-nixos.json"),
        serde_json::json!({
            "version": 1, "plane": "nixos", "generation": 1,
            "deploymentSetId": "sha256:x", "acceptedAt": 1
        })
        .to_string(),
    )
    .unwrap();
    fs::remove_file(origin.dir.join("pointer-mode")).unwrap();
    origin.store.recover(&origin.key).unwrap();
    let env = pointer_env(&fixture, &origin); // now reads the plain channel
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Manifest);
            assert!(detail.contains("downgrade"), "{detail}");
        }
        other => panic!("want a downgrade refusal, got {other:?}"),
    }
}

#[test]
fn the_receiver_reports_blocked_against_the_pointer_and_a_newer_generation_supersedes_it() {
    let fixture = Fixture::new("pt-blocked", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let (config, log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = pointer_env(&fixture, &origin);
    let a = origin.promote(NEW_PATH, 1, Some(storage_change()), None, WHEN_1);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Blocked,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(result_of(&config, 1), "blocked");
    assert_eq!(journal(&config).unwrap().pointer_generation, Some(1));

    // The repair: a newer generation naming a different target. The blocked transition does not
    // hold it back, nothing is rolled back, and the repair is taken from where the machine is.
    patch_config(&config, |doc| {
        doc["activation"]["activate"] = sh(&format!(
            "printf %s $0 > {state}; echo $0 >> {log}",
            state = fixture.state.display(),
            log = log.display()
        ))
        .into();
    });
    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);
    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(fixture.current_path(), OTHER);
    assert!(lines(&rollbacks).is_empty());
    assert_eq!(result_of(&config, 2), "applied");
    assert_eq!(
        result_of(&config, 1),
        "superseded",
        "the older, blocked account is satisfied by the newer application"
    );
    let end = journal(&config).unwrap();
    assert_eq!((end.target.as_str(), end.phase), (OTHER, Phase::Completed));
}

#[test]
fn a_failed_run_is_reported_failed_and_a_hold_is_not_reported_at_all() {
    let fixture = Fixture::new("pt-failed", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let (config, _log, _rollbacks) = failing_switch_config(&fixture, 4);
    let env = pointer_env(&fixture, &origin);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed { .. }
    ));
    assert_eq!(result_of(&config, 1), "failed");
    assert!(result_record(&config).get("appliedGeneration").is_none());

    // A hold (the operator's own guard says "not now") decides nothing.
    let fixture = Fixture::new("pt-held", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let config = fixture.config(Some(10_000), None, false);
    patch_config(&config, |doc| {
        doc["holdWhile"] = sh("exit 1").into();
    });
    let env = pointer_env(&fixture, &origin);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Held { .. }
    ));
    assert!(!state_dir(&config).join("result-nixos.json").exists());
}

// ---------------------------------------------------------------------------------------
// Review blockers
// ---------------------------------------------------------------------------------------

// B4: an operator's own switch is running, or an empty list survived a finished one

#[test]
fn a_switch_somebody_else_is_running_holds_the_run_instead_of_being_completed() {
    let fixture = Fixture::new("b4-busy", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // The probe's third answer: exit 75 = "the switch lock is held", the lists are not ours.
    patch_config(&config, |doc| {
        doc["activation"]["pending"] = sh("exit 75").into();
    });
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Held { .. }), "{outcome:?}");
    assert!(
        lines(&log).is_empty(),
        "nothing is activated over somebody else's switch"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert!(journal(&config).is_none());
}

#[test]
fn a_blocked_completion_of_the_active_closure_is_closed_when_somebody_switched_since() {
    let fixture = Fixture::new("b4-changed", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // An earlier run could not complete the switch of OLD (target == predecessor, blocked);
    // meanwhile an operator's nixos-rebuild put OTHER on the machine.
    seed_journal(&config, OLD_PATH, OLD_PATH, Phase::Blocked);
    fs::write(&fixture.state, OTHER).unwrap();
    let mut env = fixture.env(None);
    env.present.insert(OTHER.to_string());

    let _ = nixdeploy::receive::run_with(&config, &env);

    assert!(
        !lines(&log).contains(&OLD_PATH.to_string()),
        "the old closure must not be activated over the operator's newer system: {:?}",
        lines(&log)
    );
    assert_eq!(
        lines(&log),
        vec![NEW_PATH.to_string()],
        "only the published target is taken, from where the operator left the machine"
    );
    assert_eq!(journal(&config).unwrap().target, NEW_PATH);
}

// B5: the newest verifying source wins, a stale validly signed one is not trusted for its order

#[test]
fn a_stale_but_validly_signed_first_source_does_not_downgrade_the_machine() {
    let fixture = Fixture::new("b5-stale", None);
    let config = fixture.config(Some(10_000), None, false);
    let stale = copy_manifest(&fixture, "stale-mirror.json", false); // rev-1: NEW_PATH
    crate::pipeline_test::republish(&fixture.dir, &fixture.manifest, OTHER); // rev-2: OTHER
    let fresh = copy_manifest(&fixture, "fresh-origin.json", false);
    use_sources(
        &config,
        &[stale.display().to_string(), fresh.display().to_string()],
    );
    let mut env = fixture.env(None);
    env.fetcher = Box::new(HttpFetcher);
    env.present.insert(OTHER.to_string());

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: OTHER.to_string()
        },
        "the newer publication wins whatever the order of the list"
    );
}

#[test]
fn in_pointer_mode_a_stale_first_source_falls_through_instead_of_halting_convergence() {
    let fixture = Fixture::new("b5-pointer", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let config = fixture.config(Some(10_000), None, false);
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let gen1 = fixture.dir.join("stale-gen1.json");
    fs::copy(origin.channel(), &gen1).unwrap();
    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);
    let mut env = pointer_env(&fixture, &origin);
    // This receiver has accepted generation 2 and runs OTHER.
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    use_sources(
        &config,
        &[
            gen1.display().to_string(),
            origin.channel().display().to_string(),
        ],
    );
    env.fetcher = Box::new(HttpFetcher);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(outcome, Outcome::AlreadyCurrent { .. }),
        "a stale source must not stop the run: {outcome:?}"
    );
}

// B6: units the switch itself failed are fatal unless the contract says otherwise

/// The contract world, but the activation also fails `unit` (appends it to the failed listing),
/// as a switch that breaks a service outside the contract does.
fn breaking_world(
    fixture: &Fixture,
    env: &crate::pipeline_test::TestEnv,
    units: &Units,
    contract: serde_json::Value,
    breaks: &str,
) -> (PathBuf, PathBuf) {
    let (config, rollbacks) = contract_world(fixture, env, units, contract);
    let failed = units.dir.join("failed");
    patch_config(&config, |doc| {
        let activate = doc["activation"]["activate"].as_str().unwrap().to_string();
        let activate = activate.replacen(
            " exit 4",
            &format!(
                " echo \"{breaks} loaded failed failed\" >> {}; exit 4",
                failed.display()
            ),
            1,
        );
        doc["activation"]["activate"] = activate.into();
    });
    (config, rollbacks)
}

#[test]
fn a_unit_the_switch_broke_outside_the_contract_is_fatal() {
    let fixture = Fixture::new("b6-new-failure", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) = breaking_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
        "proxy.service",
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed, "{detail}");
            assert!(detail.contains("proxy.service"), "{detail}");
            assert!(detail.contains("failed during the activation"), "{detail}");
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
    assert!(
        !lines(&rollbacks).is_empty(),
        "the failure is the switch's: rolled back"
    );
}

#[test]
fn a_broken_unit_declared_deferred_or_informational_is_reported_not_fatal() {
    for (tag, field) in [("deferred", "deferred"), ("informational", "informational")] {
        let fixture = Fixture::new(&format!("b6-{tag}"), None);
        let units = Units::new(&fixture);
        units.set("core.service", "active");
        let env = fixture.env(None);
        let (config, rollbacks) = breaking_world(
            &fixture,
            &env,
            &units,
            serde_json::json!({ "baseline": ["core.service"], field: ["proxy.service"] }),
            "proxy.service",
        );

        let outcome = nixdeploy::receive::run_with(&config, &env);

        assert!(
            matches!(outcome, Outcome::Converged { .. }),
            "{tag}: {outcome:?}"
        );
        assert!(lines(&rollbacks).is_empty());
    }
}

#[test]
fn a_contract_run_with_notes_is_visible_in_the_metrics() {
    let fixture = Fixture::new("b6-metrics", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    units.fail("old-unrelated.service loaded failed failed\n");
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );
    patch_config(&config, |doc| {
        doc["metrics"] =
            serde_json::json!({ "textfile": fixture.textfile().display().to_string() });
    });

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));

    assert!(
        fixture
            .metrics_text()
            .contains("nixdeploy_contract_notes 1\n"),
        "a converged run with notes must be its own alertable series:\n{}",
        fixture.metrics_text()
    );
}

// B1 and B2: the declaration belongs to the closure, and a floor keeps the old one from coming back

/// The receiver config a closure ships, with the transition it declares (`None`: a closure of
/// before the change, which knows nothing of epochs).
fn closure_config(transition: Option<serde_json::Value>) -> String {
    let mut doc = serde_json::json!({
        "plane": { "name": "nixos", "backend": "nixos" },
        "healthGate": [],
    });
    if let Some(transition) = transition {
        doc["transition"] = transition;
    }
    doc.to_string()
}

fn declare(
    env: &crate::pipeline_test::TestEnv,
    closure: &str,
    transition: Option<serde_json::Value>,
) {
    env.shipped
        .borrow_mut()
        .insert(closure.to_string(), Some(closure_config(transition)));
}

fn floor_epoch(config: &Path) -> Option<u64> {
    let bytes = fs::read(state_dir(config).join("floor-nixos.json")).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()?["epoch"].as_u64()
}

fn storage_closure() -> serde_json::Value {
    serde_json::json!({
        "noReturnFrom": "switch",
        "needs": "the new storage writer on the new layout",
        "stateEpoch": 2
    })
}

#[test]
fn the_declaration_shipped_in_the_closure_holds_when_the_release_does_not_carry_it() {
    // The release (a later, unrelated promotion; an operator who forgot the flag) names the
    // closure WITHOUT a transition. The closure itself says it may not be undone.
    let fixture = Fixture::new("b1-closure", None);
    let origin = Origin::new(&fixture);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);
    declare(&env, NEW_PATH, Some(storage_closure()));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Blocked,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(
        lines(&rollbacks).is_empty(),
        "never back to the predecessor"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn the_earlier_of_the_two_declared_points_applies() {
    let fixture = Fixture::new("b1-earliest", None);
    let origin = Origin::new(&fixture);
    let release_says_gate = TransitionDeclaration {
        no_return_from: NoReturnPoint::Gate,
        needs: None,
    };
    origin.promote(NEW_PATH, 1, Some(release_says_gate), None, WHEN_1);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = v4_env(&fixture, &origin);
    declare(&env, NEW_PATH, Some(storage_closure())); // the closure says: from the switch

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Blocked,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(lines(&rollbacks).is_empty());
}

#[test]
fn crossing_the_point_raises_a_persistent_floor_and_a_revert_publication_does_not_supersede_a_blocked_transition(
) {
    let fixture = Fixture::new("b2-revert", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let (config, log, rollbacks) = failing_switch_config(&fixture, 4);
    let env = pointer_env(&fixture, &origin);
    declare(&env, NEW_PATH, Some(storage_closure()));
    declare(&env, OTHER, None); // W: the closure of before the change
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Failed {
            stage: Stage::Blocked,
            ..
        }
    ));
    assert_eq!(
        floor_epoch(&config),
        Some(2),
        "raised BEFORE the switch could write anything"
    );

    // Somebody publishes W again, as a higher generation (a revert under pressure).
    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);
    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        !lines(&log).contains(&OTHER.to_string()),
        "W must never run on the new layout: {:?}",
        lines(&log)
    );
    assert!(lines(&rollbacks).is_empty());
    assert!(matches!(&outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(
        journal(&config).unwrap().target,
        NEW_PATH,
        "X is still being continued"
    );
}

#[test]
fn below_the_floor_no_target_is_activated_and_nothing_is_pinned() {
    let fixture = Fixture::new("b2-floor", None);
    let origin = Origin::new(&fixture);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    let env = pointer_env(&fixture, &origin);
    declare(&env, NEW_PATH, Some(storage_closure()));
    declare(&env, OTHER, None);
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert_eq!(floor_epoch(&config), Some(2));

    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);
    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Floor, "{detail}");
            assert!(detail.contains("below"), "{detail}");
        }
        other => panic!("want a floor refusal, got {other:?}"),
    }
    assert_eq!(
        lines(&log),
        vec![NEW_PATH.to_string()],
        "W was not activated"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert!(!state_dir(&config)
        .join("rejected-target-nixos.json")
        .exists());
}

#[test]
fn a_reverse_target_that_declares_the_migration_may_go_below_the_floor_and_lowers_it() {
    let fixture = Fixture::new("b2-reverse", None);
    let origin = Origin::new(&fixture);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    let env = pointer_env(&fixture, &origin);
    declare(&env, NEW_PATH, Some(storage_closure()));
    // R: the old software again, shipped WITH the procedure that reads the new layout back.
    declare(
        &env,
        OTHER,
        Some(serde_json::json!({ "noReturnFrom": "switch", "stateEpoch": 1, "migratesFrom": 2 })),
    );
    origin.store.enable_pointer().unwrap();
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(lines(&log), vec![NEW_PATH.to_string(), OTHER.to_string()]);
    assert_eq!(floor_epoch(&config), Some(1));
}

#[test]
fn an_active_closure_below_the_floor_is_not_called_current() {
    // The boot menu (or boot counting) put the machine back on W; W is also what is published.
    let fixture = Fixture::new("b2-fallback", None);
    let origin = Origin::new(&fixture);
    let config = fixture.config(Some(10_000), None, false);
    let env = pointer_env(&fixture, &origin);
    declare(&env, NEW_PATH, None); // the published target is a pre-change closure
    fs::write(
        state_dir(&config).join("floor-nixos.json"),
        serde_json::json!({ "version": 1, "plane": "nixos", "epoch": 2, "raisedBy": OTHER, "at": 1 })
            .to_string(),
    )
    .unwrap();
    fs::write(&fixture.state, NEW_PATH).unwrap();
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Floor,
                ..
            }
        ),
        "{outcome:?}"
    );
}

// B7: two channels, an origin epoch

#[test]
fn pointer_mode_keeps_the_plain_channel_for_receivers_that_predate_pointers() {
    let fixture = Fixture::new("b7-two-channels", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    origin.promote(OTHER, 2, None, a.deployment_set_id, WHEN_2);

    // A v0.1.0 receiver reads stable.json and knows nothing of pointers: it must still be the bare
    // release (which that receiver parses), not a pointer it would refuse.
    let plain = fs::read(origin.plain_channel()).unwrap();
    let (_, identity) = verify_channel(&plain, &public_key(&fixture)).unwrap();
    assert!(identity.is_none(), "stable.json must stay a bare release");
    let pointer = fs::read(origin.dir.join("channels/stable.pointer.json")).unwrap();
    let (doc, identity) = verify_channel(&pointer, &public_key(&fixture)).unwrap();
    assert_eq!(identity.unwrap().generation, 2);
    assert_eq!(
        verify_release(&plain, &public_key(&fixture))
            .unwrap()
            .deployment_set_id,
        doc.deployment_set_id,
        "both name the same release"
    );

    // Recovery rebuilds both.
    fs::remove_file(origin.plain_channel()).unwrap();
    fs::remove_file(origin.dir.join("channels/stable.pointer.json")).unwrap();
    origin.store.recover(&origin.key).unwrap();
    assert_eq!(fs::read(origin.plain_channel()).unwrap(), plain);
    assert_eq!(
        fs::read(origin.dir.join("channels/stable.pointer.json")).unwrap(),
        pointer
    );
}

#[test]
fn a_restored_origin_is_refused_as_a_replay_unless_it_declares_a_new_origin_epoch() {
    let fixture = Fixture::new("b7-restore", None);
    let config = fixture.config(Some(10_000), None, false);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer().unwrap();
    let a = origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let b = origin.promote(OTHER, 2, None, a.deployment_set_id.clone(), WHEN_2);
    origin.promote(NEW_PATH, 1, None, b.deployment_set_id, WHEN_3); // generation 3
    let env = pointer_env(&fixture, &origin);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));

    // The origin's disk is restored from a backup that only reaches generation 1.
    fs::remove_dir_all(&origin.dir).unwrap();
    let restored = Origin::new(&fixture);
    restored.store.enable_pointer().unwrap();
    restored.promote(OTHER, 2, None, None, "2026-12-18T11:00:00Z");
    let env = pointer_env(&fixture, &restored);
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Manifest);
            assert!(detail.contains("replay refused"), "{detail}");
        }
        other => panic!("a restored origin without a declared recovery must be refused: {other:?}"),
    }

    // The declared recovery: the operator, who holds the signing key, starts a new origin epoch.
    restored.store.enable_pointer_with_epoch(Some(2)).unwrap();
    restored.promote(
        OTHER,
        3,
        None,
        restored_base(&restored),
        "2026-12-18T11:05:00Z",
    );
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert_eq!(fixture.current_path(), OTHER);
    assert_eq!(result_record(&config)["appliedOriginEpoch"], 2);
}

fn restored_base(origin: &Origin) -> Option<String> {
    let bytes = fs::read(origin.plain_channel()).unwrap();
    let (doc, _) = verify_channel(&bytes, &origin_public(origin)).unwrap();
    Some(doc.deployment_set_id)
}

fn origin_public(origin: &Origin) -> String {
    format!(
        "{}:{}",
        origin.key_name,
        BASE64.encode(origin.key.verifying_key().to_bytes())
    )
}

#[test]
fn the_origin_epoch_never_goes_down_and_ranks_before_the_generation() {
    let fixture = Fixture::new("b7-epoch", None);
    let origin = Origin::new(&fixture);
    origin.store.enable_pointer_with_epoch(Some(3)).unwrap();
    assert!(
        origin.store.enable_pointer_with_epoch(Some(2)).is_err(),
        "lowering is refused"
    );
    origin.store.enable_pointer_with_epoch(None).unwrap(); // keeps 3
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let bytes = fs::read(origin.channel()).unwrap();
    let (_, identity) = verify_channel(&bytes, &public_key(&fixture)).unwrap();
    assert_eq!(identity.unwrap().origin_epoch, 3);
}

// VM finding (ctrdtest2, scenario 2c): selectedExitCodes comes from the RUNNING generation

#[test]
fn the_first_generation_that_declares_a_contract_is_judged_by_it_even_from_one_without() {
    let fixture = Fixture::new("ct-first-contract", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    units.fail("old-unrelated.service loaded failed failed\n");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );
    // The RUNNING generation's config knows no selectedExitCodes (it predates the contract); the
    // target's own shipped config says status 4 is "selected, jobs failed".
    patch_config(&config, |doc| {
        doc["activation"]
            .as_object_mut()
            .unwrap()
            .remove("selectedExitCodes");
    });
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["activation"] = serde_json::json!({ "selectedExitCodes": [4] });
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty());
}

// VM finding (V14): a unit that is still activating when the switch returns

/// Replaces the state command of the target's contract by one that answers `activating` for
/// `activating_for` questions and `active` after.
fn slow_unit(
    fixture: &Fixture,
    env: &crate::pipeline_test::TestEnv,
    activating_for: u32,
    settle: u64,
) {
    let counter = fixture.dir.join("asked");
    let command = sh(&format!(
        "n=$(cat {c} 2>/dev/null || echo 0); echo $((n+1)) > {c}; if [ $n -ge {k} ]; then echo active; else echo activating; fi",
        c = counter.display(),
        k = activating_for
    ));
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["stateCommand"] = command.into();
    shipped["contract"]["settleSeconds"] = settle.into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));
}

#[test]
fn a_unit_that_is_still_activating_gets_a_bounded_settle_wait_before_it_is_judged() {
    let fixture = Fixture::new("ct-settle", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "mustReturn": ["slow.service"] }),
    );
    slow_unit(&fixture, &env, 2, 20);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(
        lines(&rollbacks).is_empty(),
        "a good change must not be rolled back for 15 more seconds"
    );
}

#[test]
fn a_unit_that_does_not_settle_in_time_still_fails_the_gate() {
    let fixture = Fixture::new("ct-settle-never", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "mustReturn": ["slow.service"] }),
    );
    slow_unit(&fixture, &env, 1_000_000, 1);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(
                detail.contains("slow.service must be active and is activating"),
                "{detail}"
            );
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
    assert!(!lines(&rollbacks).is_empty());
}

// ---- delta review: no activation of any kind may put a closure below the floor on the machine ----

fn set_floor(config: &Path, epoch: u64) {
    fs::write(
        state_dir(config).join("floor-nixos.json"),
        serde_json::json!({ "version": 1, "plane": "nixos", "epoch": epoch, "raisedBy": "x", "at": 1 })
            .to_string(),
    )
    .unwrap();
}

#[test]
fn pending_completion_does_not_re_activate_a_current_closure_below_the_floor() {
    let fixture = Fixture::new("dr-pending-floor", None);
    let config = fixture.config(Some(10_000), None, false);
    let leftover = fixture.dir.join("start-list");
    fs::write(&leftover, b"service.a\n").unwrap();
    let log = fixture.dir.join("activations.log");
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
    set_floor(&config, 2);
    let env = fixture.env(None);
    declare(&env, OLD_PATH, None);
    declare(
        &env,
        NEW_PATH,
        Some(serde_json::json!({ "stateEpoch": 2, "noReturnFrom": "switch" })),
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        !lines(&log).contains(&OLD_PATH.to_string()),
        "a closure below the floor was activated by pending completion: {:?}",
        lines(&log)
    );
    assert!(
        matches!(outcome, Outcome::Converged { .. }),
        "the run still goes forward: {outcome:?}"
    );
}

#[test]
fn a_rollback_never_activates_a_predecessor_below_the_floor() {
    let fixture = Fixture::new("dr-rollback-floor", None);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    set_floor(&config, 2);
    let env = fixture.env(None);
    declare(&env, OLD_PATH, None);
    // Y declares an epoch but no point of no return (the natural clean-up after the change).
    declare(&env, NEW_PATH, Some(serde_json::json!({ "stateEpoch": 2 })));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        lines(&rollbacks).is_empty(),
        "the receiver rolled back to a closure below the floor"
    );
    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Blocked,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        fixture.current_path(),
        NEW_PATH,
        "the machine is left going forward"
    );
}

#[test]
fn a_stale_journal_whose_target_is_below_the_floor_is_not_resumed() {
    let fixture = Fixture::new("dr-resume-floor", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    set_floor(&config, 2);
    seed_journal(&config, OTHER, OLD_PATH, Phase::Switching);
    let mut env = fixture.env(None);
    env.present.insert(OTHER.to_string());
    declare(&env, OTHER, None); // epoch 0
    declare(&env, NEW_PATH, Some(serde_json::json!({ "stateEpoch": 2 })));

    let _ = nixdeploy::receive::run_with(&config, &env);

    assert!(
        !lines(&log).contains(&OTHER.to_string()),
        "resume activated a target below the floor: {:?}",
        lines(&log)
    );
}

#[test]
fn a_hand_started_switch_unit_does_not_activate_a_journal_target_below_the_floor() {
    let fixture = Fixture::new("dr-switch-floor", None);
    let config = fixture.config(Some(10_000), None, false);
    let log = logging_activation(&fixture, &config, None);
    // The target is a real directory carrying its own receiver config (epoch 0), because the
    // switch unit reads it the way a receiver does, from the closure itself.
    let target = fixture.dir.join("closure-below-the-floor");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("nixdeploy-receiver.json"), closure_config(None)).unwrap();
    let target = target.display().to_string();
    set_floor(&config, 2);
    // A stale journal in phase `switching` (a restored state directory, an old intent): only
    // an operator starting the unit by hand can make it run, since the receiver asks the floor
    // before it writes one.
    seed_journal(&config, &target, OLD_PATH, Phase::Switching);

    switch::run(&config).expect("the unit records that it did nothing");

    assert!(
        lines(&log).is_empty(),
        "the switch unit activated a closure below the floor: {:?}",
        lines(&log)
    );
    let end = journal(&config).unwrap();
    assert_eq!(end.phase, Phase::Switched);
    assert!(!end.switch_ran && !end.switch_ok);
    assert!(
        end.detail.as_deref().unwrap_or("").contains("floor"),
        "{:?}",
        end.detail
    );
}

// ---- delta review: a lost or restored floor is loud ----

#[test]
fn a_lost_floor_is_noticed_raised_again_and_reported_not_silently_healed() {
    let fixture = Fixture::new("dr-floor-lost", None);
    let config = fixture.config(Some(10_000), None, false);
    let env = fixture.env(None);
    // The machine runs X (epoch 2) and its floor file is gone (a state directory restored from a
    // backup that predates the transition, or deleted by hand).
    fs::write(&fixture.state, NEW_PATH).unwrap();
    declare(
        &env,
        NEW_PATH,
        Some(serde_json::json!({ "stateEpoch": 2, "noReturnFrom": "switch" })),
    );
    assert_eq!(floor_epoch(&config), None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Floor, "{detail}");
            assert!(detail.contains("floor"), "{detail}");
        }
        other => panic!("a lost floor must fail the run loudly, got {other:?}"),
    }
    assert_eq!(
        floor_epoch(&config),
        Some(2),
        "raised again from what the machine runs"
    );
    // The next run is ordinary.
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
}

#[test]
fn a_restored_older_floor_is_noticed_and_never_lowered() {
    let fixture = Fixture::new("dr-floor-old", None);
    let config = fixture.config(Some(10_000), None, false);
    let env = fixture.env(None);
    fs::write(&fixture.state, NEW_PATH).unwrap();
    declare(
        &env,
        NEW_PATH,
        Some(serde_json::json!({ "stateEpoch": 3, "noReturnFrom": "switch" })),
    );
    set_floor(&config, 1); // an older copy

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Floor,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(floor_epoch(&config), Some(3));

    // And a floor higher than the closure's epoch is left alone (never lowered by a run).
    set_floor(&config, 5);
    let _ = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(floor_epoch(&config), Some(5));
}

// ---- delta review: no-return applies to a transition that RAISES the state epoch ----

#[test]
fn a_later_switch_of_the_same_epoch_keeps_the_ordinary_rollback() {
    // noReturnFrom is host configuration, so every later closure of the host carries it. A switch
    // from epoch 2 to another closure of epoch 2 changes no state format: it rolls back as usual.
    let fixture = Fixture::new("dr-same-epoch", None);
    let origin = Origin::new(&fixture);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    set_floor(&config, 2);
    let env = v4_env(&fixture, &origin);
    declare(&env, OLD_PATH, Some(storage_closure())); // running: epoch 2
    declare(&env, NEW_PATH, Some(storage_closure())); // target: epoch 2 too

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(&outcome, Outcome::Failed { stage, .. } if *stage != Stage::Blocked),
        "{outcome:?}"
    );
    assert!(
        !lines(&rollbacks).is_empty(),
        "equal epochs: the ordinary rollback"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_switch_that_raises_the_epoch_is_still_no_return() {
    let fixture = Fixture::new("dr-higher-epoch", None);
    let origin = Origin::new(&fixture);
    origin.promote(NEW_PATH, 1, None, None, WHEN_1);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 4);
    set_floor(&config, 1);
    let env = v4_env(&fixture, &origin);
    declare(
        &env,
        OLD_PATH,
        Some(serde_json::json!({ "noReturnFrom": "switch", "stateEpoch": 1 })),
    );
    declare(&env, NEW_PATH, Some(storage_closure())); // epoch 2

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::Blocked,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(lines(&rollbacks).is_empty());
}

// ---- delta review: no snapshot of the failed units means no verdict on them ----

#[test]
fn a_contract_that_cannot_snapshot_the_failed_units_does_not_pass_on_notes_alone() {
    let fixture = Fixture::new("dr-no-snapshot", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );
    // The failed-units command cannot be run at all (before or after the switch).
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["failedCommand"] = "/nonexistent/list-failed".into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(
            &outcome,
            Outcome::Failed {
                stage: Stage::HealthCheckUnavailable,
                ..
            }
        ),
        "an unanswerable failed-units question is not a pass: {outcome:?}"
    );
    assert!(
        lines(&rollbacks).is_empty(),
        "and not a reason to roll back either"
    );
}

// ---- delta review: a crash-looping must-return unit does not pass by flickering `active` ----

/// A state command that answers, call after call, `(ActiveState, SubState, NRestarts)` from
/// `script` (the last one repeats), in `systemctl show` form.
fn scripted_state(
    fixture: &Fixture,
    env: &crate::pipeline_test::TestEnv,
    script: &[(&str, &str, u32)],
    settle: u64,
    stable: u64,
) {
    let counter = fixture.dir.join("scripted-asked");
    let mut arms = String::new();
    for (i, (active, sub, restarts)) in script.iter().enumerate() {
        let pattern = if i + 1 == script.len() {
            "*".to_string()
        } else {
            i.to_string()
        };
        arms.push_str(&format!(
            "{pattern}) printf \"ActiveState={active}\\nSubState={sub}\\nNRestarts={restarts}\\n\";; "
        ));
    }
    let command = sh(&format!(
        "n=$(cat {c} 2>/dev/null || echo 0); echo $((n+1)) > {c}; case $n in {arms} esac",
        c = counter.display(),
    ));
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["stateCommand"] = command.into();
    shipped["contract"]["settleSeconds"] = settle.into();
    shipped["contract"]["stableSeconds"] = stable.into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));
}

fn crash_loop_world(
    tag: &str,
    script: &[(&str, &str, u32)],
    settle: u64,
    stable: u64,
) -> (Outcome, Vec<String>) {
    crash_loop_world_with(tag, 0, script, settle, stable, serde_json::json!({}))
}

/// `before`: the restart counter the unit has when the transition is decided (the first answer
/// of the scripted state command is the baseline snapshot; the gate's own samples follow).
/// `extra`: more contract keys (`readiness`, `noRestartUnits`, `allowedRestarts`).
fn crash_loop_world_with(
    tag: &str,
    before: u32,
    script: &[(&str, &str, u32)],
    settle: u64,
    stable: u64,
    extra: serde_json::Value,
) -> (Outcome, Vec<String>) {
    let fixture = Fixture::new(tag, None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let mut contract = serde_json::json!({ "mustReturn": ["worker.service"] });
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        contract[key] = value;
    }
    let (config, rollbacks) = contract_world(&fixture, &env, &units, contract);
    let mut full = vec![("active", "running", before)];
    full.extend_from_slice(script);
    scripted_state(&fixture, &env, &full, settle, stable);
    let outcome = nixdeploy::receive::run_with(&config, &env);
    (outcome, lines(&rollbacks))
}

fn failed_gate_detail(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed, "{detail}");
            detail.clone()
        }
        other => panic!("want a failed gate, got {other:?}"),
    }
}

#[test]
fn a_unit_in_auto_restart_is_crash_looping_and_is_not_waited_for() {
    let started = std::time::Instant::now();
    let (outcome, rollbacks) = crash_loop_world(
        "dr-auto-restart",
        &[("activating", "auto-restart", 3)],
        30,
        0,
    );
    let detail = failed_gate_detail(&outcome);
    assert!(
        detail.contains("worker.service") && detail.contains("restarting"),
        "{detail}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "no settle wait for a failure in progress"
    );
    assert!(!rollbacks.is_empty());
}

#[test]
fn a_unit_in_auto_restart_queued_is_crash_looping_and_is_not_waited_for() {
    // systemd 254 and later: a service that failed and whose restart job is queued behind other
    // jobs reports `activating` with the sub-state `auto-restart-queued`, not `auto-restart`.
    let started = std::time::Instant::now();
    let (outcome, rollbacks) = crash_loop_world(
        "dr-auto-restart-queued",
        &[("activating", "auto-restart-queued", 3)],
        30,
        0,
    );
    let detail = failed_gate_detail(&outcome);
    assert!(
        detail.contains("worker.service") && detail.contains("restarting"),
        "{detail}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "no settle wait for a failure in progress"
    );
    assert!(!rollbacks.is_empty());
}

#[test]
fn a_unit_that_flickers_active_between_restarts_does_not_pass() {
    // first glance: active; then it falls over again inside the stable period
    let (outcome, _) = crash_loop_world(
        "dr-flicker",
        &[
            ("active", "running", 0),
            ("active", "running", 0),
            ("activating", "auto-restart", 1),
        ],
        10,
        3,
    );
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("worker.service"), "{detail}");
}

#[test]
fn a_rising_restart_counter_during_the_stable_period_fails_the_gate() {
    let (outcome, _) = crash_loop_world(
        "dr-nrestarts",
        &[
            ("active", "running", 0),
            ("active", "running", 0),
            ("active", "running", 1),
        ],
        10,
        3,
    );
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("restarted"), "{detail}");
}

#[test]
fn a_unit_with_an_old_restart_count_is_judged_by_the_delta_not_the_absolute_number() {
    // A baseline unit was not necessarily started by the switch: its counter may predate it.
    let fixture = Fixture::new("dr-baseline-restarted", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["worker.service"] }),
    );
    // 2 restarts before the switch and still 2 at the gate: no restart since the activation
    scripted_state(
        &fixture,
        &env,
        &[("active", "running", 2), ("active", "running", 2)],
        10,
        0,
    );

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty());
}

fn with_readiness() -> serde_json::Value {
    serde_json::json!({ "readiness": ["true"] })
}

#[test]
fn one_failed_start_and_a_successful_restart_is_allowed_and_recorded() {
    let (outcome, rollbacks) = crash_loop_world_with(
        "dr-one-recovered",
        0,
        &[
            // the first failure, waiting out the restart delay (the counter moves with the restart)
            ("activating", "auto-restart", 0),
            ("activating", "start", 1),
            ("active", "running", 1),
        ],
        10,
        1,
        with_readiness(),
    );
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(rollbacks.is_empty());
}

#[test]
fn a_recovered_restart_is_a_note_in_the_verdict() {
    let fixture = Fixture::new("dr-recovered-note", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "mustReturn": ["worker.service"], "readiness": ["true"] }),
    );
    scripted_state(
        &fixture,
        &env,
        &[
            ("active", "running", 0),
            ("activating", "auto-restart", 0),
            ("active", "running", 1),
        ],
        10,
        1,
    );
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    let verdict = fs::read_to_string(state_dir(&config).join("contract-nixos.json")).unwrap();
    assert!(
        verdict.contains("worker.service recovered after 1 failed start"),
        "{verdict}"
    );
}

#[test]
fn a_recovered_restart_without_a_readiness_check_or_stable_period_is_fatal() {
    let script = [("activating", "auto-restart", 0), ("active", "running", 1)];
    let (outcome, _) =
        crash_loop_world_with("dr-no-readiness", 0, &script, 10, 1, serde_json::json!({}));
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("readiness command"), "{detail}");
    let (outcome, _) = crash_loop_world_with("dr-no-stable", 0, &script, 10, 0, with_readiness());
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("stableSeconds"), "{detail}");
}

#[test]
fn a_second_failure_is_fatal_at_once() {
    let started = std::time::Instant::now();
    let (outcome, rollbacks) = crash_loop_world_with(
        "dr-second-failure",
        0,
        &[("activating", "auto-restart", 1)],
        30,
        1,
        with_readiness(),
    );
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("2 failed start(s)"), "{detail}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "a unit past its allowance is not waited for"
    );
    assert!(!rollbacks.is_empty());
}

#[test]
fn the_instant_between_the_counter_rising_and_the_allowed_restart_starting_is_not_a_second_failure()
{
    // systemd raises NRestarts when the restart job is scheduled; the unit is still in
    // auto-restart for a moment, with the allowed count already reached
    let (outcome, rollbacks) = crash_loop_world_with(
        "dr-restart-instant",
        0,
        &[
            ("activating", "auto-restart", 0),
            ("activating", "auto-restart", 1),
            ("active", "running", 1),
        ],
        10,
        1,
        with_readiness(),
    );
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(rollbacks.is_empty());
}

#[test]
fn a_unit_that_keeps_restarting_is_fatal_even_when_it_is_active_for_a_moment() {
    // active at the gate with two restarts since the activation: past the allowance of one
    let (outcome, _) = crash_loop_world_with(
        "dr-keeps-restarting",
        0,
        &[("active", "running", 2)],
        10,
        1,
        with_readiness(),
    );
    let detail = failed_gate_detail(&outcome);
    assert!(
        detail.contains("worker.service") && detail.contains("2 failed start(s)"),
        "{detail}"
    );
}

#[test]
fn a_unit_with_a_zero_restart_policy_fails_on_its_first_failed_start() {
    let (outcome, rollbacks) = crash_loop_world_with(
        "dr-zero-restart",
        0,
        &[("activating", "auto-restart", 0)],
        30,
        1,
        serde_json::json!({ "readiness": ["true"], "noRestartUnits": ["worker.service"] }),
    );
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("allows no restart"), "{detail}");
    assert!(!rollbacks.is_empty());
    // the same recovery is fine for a unit without that policy (see the test above), and a
    // zero-restart unit that is already past a restart fails when it is merely active
    let (outcome, _) = crash_loop_world_with(
        "dr-zero-restart-active",
        0,
        &[("active", "running", 1)],
        10,
        1,
        serde_json::json!({ "readiness": ["true"], "noRestartUnits": ["worker.service"] }),
    );
    failed_gate_detail(&outcome);
}

#[test]
fn the_readiness_window_expiring_while_the_unit_waits_out_its_restart_is_fatal() {
    let started = std::time::Instant::now();
    let (outcome, _) = crash_loop_world_with(
        "dr-window-expiry",
        0,
        &[("activating", "auto-restart", 0)],
        2,
        1,
        with_readiness(),
    );
    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("readiness window of 2 s"), "{detail}");
    assert!(started.elapsed() >= std::time::Duration::from_secs(2));
}

#[test]
fn a_counter_the_switch_reset_is_counted_from_zero() {
    // 5 restarts long ago; the switch's own start reset the counter; no restart since
    let (outcome, rollbacks) = crash_loop_world_with(
        "dr-reset-counter",
        5,
        &[("active", "running", 0), ("active", "running", 0)],
        10,
        1,
        serde_json::json!({}),
    );
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(rollbacks.is_empty());
}

#[test]
fn a_unit_that_stays_active_for_the_stable_period_passes() {
    let started = std::time::Instant::now();
    let (outcome, rollbacks) = crash_loop_world(
        "dr-stable",
        &[("activating", "start", 0), ("active", "running", 0)],
        10,
        1,
    );
    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(rollbacks.is_empty());
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "the stable period was waited"
    );
}

// ---- delta review: the whole gate has one declared deadline ----

fn hangs() -> String {
    // A probe that never answers. `exec` so the shell is the sleep and a kill ends it.
    sh("exec sleep 120")
}

#[test]
fn a_hung_health_gate_command_times_out_instead_of_holding_the_run_forever() {
    let fixture = Fixture::new("dr-gate-hung", None);
    let (config, _log, rollbacks) = failing_switch_config(&fixture, 0);
    patch_config(&config, |doc| {
        doc["healthGate"] = serde_json::json!([hangs()]);
        doc["gateDeadlineSeconds"] = 1.into();
    });
    let env = fixture.env(None);
    let started = std::time::Instant::now();

    let outcome = nixdeploy::receive::run_with(&config, &env);

    let detail = failed_gate_detail(&outcome);
    assert!(detail.contains("timed out"), "{detail}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert!(
        !lines(&rollbacks).is_empty(),
        "a gate that cannot answer is a failed gate: rolled back"
    );
    let end = journal(&config).unwrap();
    assert!(
        end.detail.as_deref().unwrap_or("").contains("timed out"),
        "the journal says where: {:?}",
        end.detail
    );
}

#[test]
fn a_hung_contract_probe_times_out_with_the_step_named() {
    let fixture = Fixture::new("dr-probe-hung", None);
    let units = Units::new(&fixture);
    let env = fixture.env(None);
    let (config, _rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"] }),
    );
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["stateCommand"] = hangs().into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));
    patch_config(&config, |doc| {
        doc["gateDeadlineSeconds"] = 1.into();
    });

    let outcome = nixdeploy::receive::run_with(&config, &env);

    let detail = failed_gate_detail(&outcome);
    assert!(
        detail.contains("timed out") && detail.contains("core.service"),
        "{detail}"
    );
}

#[test]
fn a_deferred_unit_whose_start_hangs_is_a_note_not_a_failed_gate() {
    let fixture = Fixture::new("dr-deferred-hung", None);
    let units = Units::new(&fixture);
    units.set("core.service", "active");
    let env = fixture.env(None);
    let (config, rollbacks) = contract_world(
        &fixture,
        &env,
        &units,
        serde_json::json!({ "baseline": ["core.service"], "deferred": ["delivery-time.service"] }),
    );
    let mut shipped: serde_json::Value =
        serde_json::from_str(env.shipped.borrow()[NEW_PATH].as_ref().unwrap()).unwrap();
    shipped["contract"]["startCommand"] = hangs().into();
    env.shipped
        .borrow_mut()
        .insert(NEW_PATH.to_string(), Some(shipped.to_string()));
    patch_config(&config, |doc| {
        doc["gateDeadlineSeconds"] = 2.into();
    });
    let started = std::time::Instant::now();

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(matches!(outcome, Outcome::Converged { .. }), "{outcome:?}");
    assert!(lines(&rollbacks).is_empty());
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
}
