//! Pre-3.0 config load bounds: parallelism, lease/drain zeros,
//! presence-based removed keys, sandbox ceilings, allowlist shape,
//! and reserved-key validation.

use caduceus::infra::config::Config;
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

fn sandbox_base() -> String {
    format!(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n  image: \"{VALID_IMAGE}\"\n"
    )
}

#[test]
fn defaults_still_load() {
    let cfg = load(&sandbox_base()).expect("defaults load");
    assert_eq!(cfg.worker_parallelism, 1);
    assert_eq!(cfg.worker_lease_ttl_seconds, 600);
    assert_eq!(cfg.drain_timeout_seconds, 30);
    assert_eq!(cfg.backpressure_budget_ms, 5000);
}

#[test]
fn worker_parallelism_zero_is_rejected() {
    let err = load(&format!("{}worker_parallelism: 0\n", sandbox_base()))
        .expect_err("worker_parallelism 0 must fail");
    let msg = format!("{err}");
    assert!(msg.contains("worker_parallelism must be > 0"), "got: {msg}");
}

#[test]
fn lease_drain_backpressure_zeros_are_rejected() {
    for (key, needle) in [
        (
            "worker_lease_ttl_seconds: 0\n",
            "worker_lease_ttl_seconds must be > 0",
        ),
        (
            "drain_timeout_seconds: 0\n",
            "drain_timeout_seconds must be > 0",
        ),
        (
            "backpressure_budget_ms: 0\n",
            "backpressure_budget_ms must be > 0",
        ),
        (
            "scheduler_lease_ttl_seconds: 0\n",
            "scheduler_lease_ttl_seconds must be > 0",
        ),
        (
            "scheduler_transaction_budget_ms: 0\n",
            "scheduler_transaction_budget_ms must be > 0",
        ),
    ] {
        let err = load(&format!("{}{key}", sandbox_base())).expect_err(needle);
        let msg = format!("{err}");
        assert!(msg.contains(needle), "{key} => got: {msg}");
    }
}

#[test]
fn bare_github_app_null_is_rejected() {
    let err =
        load(&format!("{}github_app:\n", sandbox_base())).expect_err("bare github_app must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("github_app.app_id") || msg.contains("github_app:"),
        "got: {msg}"
    );
}

#[test]
fn feedback_author_allowlist_rejects_empty_and_padded_entries() {
    for entry in ["\"\"", "\" alice\"", "\"alice \""] {
        let err = load(&format!(
            "{}feedback_author_allowlist: [{entry}]\n",
            sandbox_base()
        ))
        .expect_err("malformed allowlist entry must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("feedback_author_allowlist"),
            "{entry} => got: {msg}"
        );
    }
}

#[test]
fn circuit_backoff_zero_entry_is_rejected() {
    let err = load(&format!(
        "{}circuit_backoff_seconds: [30, 0, 600]\n",
        sandbox_base()
    ))
    .expect_err("zero backoff entry must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("circuit_backoff_seconds entries must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn worktree_gc_absurd_age_is_rejected() {
    let err = load(&format!(
        "{}worktree_gc_older_than_days: {}\n",
        sandbox_base(),
        u64::MAX
    ))
    .expect_err("unrepresentable GC age must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("worktree_gc_older_than_days is outside the supported range"),
        "got: {msg}"
    );
}

#[test]
fn sandbox_resource_ceilings_are_rejected() {
    for (snippet, needle) in [
        ("resources: { cpus: 257.0 }", "sandbox.resources.cpus"),
        (
            "resources: { memory_mb: 1048577 }",
            "sandbox.resources.memory_mb",
        ),
        ("resources: { pids: 1048577 }", "sandbox.resources.pids"),
        (
            "resources: { tmpfs_mb: 1048577 }",
            "sandbox.resources.tmpfs_mb",
        ),
        ("resources: { shm_mb: 1048577 }", "sandbox.resources.shm_mb"),
    ] {
        let err = load(&format!(
            "state_dir: \"__TMP__/state\"\nsandbox:\n  image: \"{VALID_IMAGE}\"\n  {snippet}\n"
        ))
        .expect_err(needle);
        let msg = format!("{err}");
        assert!(msg.contains(needle), "{snippet} => got: {msg}");
    }
}
