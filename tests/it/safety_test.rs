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
