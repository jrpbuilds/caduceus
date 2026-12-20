//! Log-only webhook receiver spike pins (uncompiled draft).
//!
//! Signature vectors below were computed out-of-tree (Python
//! `hmac`/`hashlib`) so the hand-rolled HMAC in the receiver is
//! anchored independently of its own implementation; the RFC 4231
//! case-1 vector pins the primitive itself. Wiring TODO for the
//! compile slot: declare `webhook_receiver` in
//! `src/github/mod.rs` (this draft adds new files only).

use caduceus::github::webhook_receiver::{
    handle_delivery, verify_signature, DeliveryDedup, DeliveryOutcome, HintKind, ReceiverConfig,
};

const SECRET: &str = "spike-secret";
const P1: &str = r#"{"action":"opened","installation":{"id":194642052},"repository":{"full_name":"jrpbuilds/caduceus"},"pull_request":{"number":42,"head":{"sha":"abc123"}},"sender":{"login":"alice","type":"User"}}"#;
const P1_SIG: &str = "6c0b300a67e4c354751dc0d3f04c9567392168f0875dcadd03c0a04d2cffa9d5";
const P1_OLD_SECRET_SIG: &str = "7599b8032b6ee4c1bd0b682b8009b250725564f05874f7aa980ca51d83cccc9d";
const P2: &str = r#"{"action":"created","installation":{"id":194642052},"repository":{"full_name":"jrpbuilds/caduceus"},"issue":{"number":7},"sender":{"login":"jake","type":"User"}}"#;
const P2_SIG: &str = "a9936268e6dc39799dd69b9c1e3f55dc5788e7e8628313a61aa0001bf74b44bd";

fn cfg() -> ReceiverConfig {
    ReceiverConfig {
        secrets: vec![SECRET.to_string()],
        max_body_bytes: 1_048_576,
        expected_installation_id: Some(194642052),
        app_slug: "caduceus-review".to_string(),
    }
}

fn headers(signature: &str, guid: &str, event: &str) -> Vec<(String, String)> {
    vec![
        (
            "x-hub-signature-256".to_string(),
            format!("sha256={signature}"),
        ),
        ("x-github-delivery".to_string(), guid.to_string()),
        ("x-github-event".to_string(), event.to_string()),
    ]
}

/// RFC 4231 test case 1 anchors the hand-rolled HMAC-SHA256:
/// key = 20 bytes of 0x0b, data = "Hi There".
#[test]
fn verify_signature_matches_rfc4231_case1() {
    let key = "\u{b}".repeat(20);
    assert!(verify_signature(
        &[key],
        b"Hi There",
        "sha256=b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    ));
    assert!(!verify_signature(
        &[key],
        b"Hi There!",
        "sha256=b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    ));
    assert!(!verify_signature(
        &[key],
        b"Hi There",
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    ));
}

#[test]
fn accepted_pull_request_delivery_classifies_hint() {
    let mut dedup = DeliveryDedup::new();
    let outcome = handle_delivery(
        &cfg(),
        &mut dedup,
        &headers(P1_SIG, "guid-1", "pull_request"),
        P1.as_bytes(),
    );
    match outcome {
        DeliveryOutcome::Accepted(hint) => {
            assert_eq!(hint.kind, HintKind::PullRequest);
            assert_eq!(hint.action.as_deref(), Some("opened"));
            assert_eq!(hint.repo.as_deref(), Some("jrpbuilds/caduceus"));
            assert_eq!(hint.pr_number, Some(42));
            assert_eq!(hint.head_sha.as_deref(), Some("abc123"));
        }
        other => panic!("expected Accepted, got {other:?}"),
    }
}

#[test]
fn tampered_body_fails_signature() {
    let mut dedup = DeliveryDedup::new();
    let tampered = P1.replacen("abc123", "deadbe", 1);
    let outcome = handle_delivery(
        &cfg(),
        &mut dedup,
        &headers(P1_SIG, "guid-1", "pull_request"),
        tampered.as_bytes(),
    );
    assert_eq!(outcome, DeliveryOutcome::RejectedBadSignature);
}

#[test]
fn duplicate_guid_is_ack_without_reprocessing() {
    let mut dedup = DeliveryDedup::new();
    let first = handle_delivery(
        &cfg(),
        &mut dedup,
        &headers(P1_SIG, "guid-1", "pull_request"),
        P1.as_bytes(),
    );
    assert!(matches!(first, DeliveryOutcome::Accepted(_)));
    let second = handle_delivery(
        &cfg(),
        &mut dedup,
        &headers(P1_SIG, "guid-1", "pull_request"),
        P1.as_bytes(),
    );
    assert_eq!(second, DeliveryOutcome::Duplicate);
}

#[test]
fn dual_secret_accepts_previous_during_rotation() {
    let mut cfg = cfg();
    cfg.secrets = vec![SECRET.to_string(), "old-secret".to_string()];
    let mut dedup = DeliveryDedup::new();
    let outcome = handle_delivery(
        &cfg,
        &mut dedup,
        &headers(P1_OLD_SECRET_SIG, "guid-rot", "pull_request"),
        P1.as_bytes(),
    );
    assert!(matches!(outcome, DeliveryOutcome::Accepted(_)));
}

#[test]
fn wrong_installation_rejected_after_signature() {
    // P2 signed correctly but presented under a mismatched pin:
    // installation check runs after signature verification.
    let mut cfg = cfg();
    cfg.expected_installation_id = Some(999);
    let mut dedup = DeliveryDedup::new();
    let outcome = handle_delivery(
        &cfg,
        &mut dedup,
        &headers(P2_SIG, "guid-2", "issue_comment"),
        P2.as_bytes(),
    );
    assert_eq!(outcome, DeliveryOutcome::RejectedWrongInstallation);
}

#[test]
fn oversized_and_missing_headers_rejected() {
    let mut cfg = cfg();
    cfg.max_body_bytes = 16;
    let mut dedup = DeliveryDedup::new();
    assert_eq!(
        handle_delivery(
            &cfg,
            &mut dedup,
            &headers(P1_SIG, "guid-1", "pull_request"),
            P1.as_bytes()
        ),
        DeliveryOutcome::RejectedOversized
    );
    assert_eq!(
        handle_delivery(&cfg(), &mut dedup, &[], P1.as_bytes()),
        DeliveryOutcome::RejectedMissingHeaders
    );
}

#[test]
fn self_events_classify_as_self_not_hint() {
    // Real GitHub shape: App-authored events carry the login
    // "<slug>[bot]" (reviewer finding F1 — the bare slug alone
    // must not be the only accepted form).
    let payload: serde_json::Value = serde_json::from_str(
        r#"{"action":"submitted","sender":{"login":"caduceus-review[bot]","type":"Bot"}}"#,
    )
    .expect("fixture parses");
    let hint = caduceus::github::webhook_receiver::classify_hint(
        "pull_request_review",
        &payload,
        "caduceus-review",
    );
    assert_eq!(hint.kind, HintKind::SelfEvent);

    // The bare-slug form is accepted too (exclusion guard
    // over-matching is safe: worst case a hint is lost to the
    // reconciler backstop).
    let bare: serde_json::Value = serde_json::from_str(
        r#"{"action":"submitted","sender":{"login":"caduceus-review","type":"Bot"}}"#,
    )
    .expect("fixture parses");
    let hint = caduceus::github::webhook_receiver::classify_hint(
        "pull_request_review",
        &bare,
        "caduceus-review",
    );
    assert_eq!(hint.kind, HintKind::SelfEvent);
}

#[test]
fn signed_malformed_json_is_rejected_malformed() {
    // Signature computed out-of-tree (Python hmac) over the exact
    // bytes "not json" with SECRET: verification passes, JSON
    // parsing then fails → RejectedMalformed (never a panic).
    let mut dedup = DeliveryDedup::new();
    let outcome = handle_delivery(
        &cfg(),
        &mut dedup,
        &headers(
            "de45c96cb35abf640df84451f338fe2e48bf8e8f9dcf1409a3a457e197493153",
            "guid-malformed",
            "pull_request",
        ),
        b"not json",
    );
    assert_eq!(outcome, DeliveryOutcome::RejectedMalformed);
}

#[test]
fn empty_secret_list_rejects_everything() {
    // Fail closed: with no configured secrets nothing verifies,
    // however valid the presented signature looks.
    let mut cfg = cfg();
    cfg.secrets = vec![];
    let mut dedup = DeliveryDedup::new();
    let outcome = handle_delivery(
        &cfg,
        &mut dedup,
        &headers(P1_SIG, "guid-1", "pull_request"),
        P1.as_bytes(),
    );
    assert_eq!(outcome, DeliveryOutcome::RejectedBadSignature);
}
