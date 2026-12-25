//! Matrix for `review.publication_mode`:
//! absent => `update` (zero behavior change); all three values
//! accepted; unknown value => hard error naming the field
//! (the lesson).

use caduceus::config::{Config, PublicationMode};
use caduceus::infra::error::CaduceusError;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

fn config_body(mode_line: &str) -> String {
    let block = if mode_line.is_empty() {
        "review: {}\n".to_string()
    } else {
        format!("review:\n{mode_line}")
    };
    format!(
        "state_dir: \"__TMP__/state\"\n\
         watched_repos: [\"owner/repo\"]\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         {block}"
    )
}

fn assert_rejected_with(body: &str, expected_fragment: &str) {
    let err = load(body).expect_err("config must be rejected");
    match &err {
        CaduceusError::Config(msg) => assert!(
            msg.contains(expected_fragment),
            "error {msg:?} must mention {expected_fragment:?}"
        ),
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

#[test]
fn absent_publication_mode_defaults_to_update() {
    let cfg = load(&config_body("")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.publication_mode, PublicationMode::Update);
}

#[test]
fn explicit_update_value_resolves() {
    let cfg = load(&config_body("  publication_mode: update\n")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.publication_mode, PublicationMode::Update);
}

#[test]
fn update_notify_on_change_value_resolves() {
    let cfg = load(&config_body(
        "  publication_mode: update_notify_on_change\n",
    ))
    .expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.publication_mode, PublicationMode::UpdateNotifyOnChange);
}

#[test]
fn new_comment_value_resolves() {
    let cfg = load(&config_body("  publication_mode: new_comment\n")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.publication_mode, PublicationMode::NewComment);
}

#[test]
fn unknown_value_is_a_hard_error_naming_the_field() {
    assert_rejected_with(
        &config_body("  publication_mode: banana\n"),
        "review.publication_mode",
    );
    assert_rejected_with(&config_body("  publication_mode: banana\n"), "banana");
}
