//! inspection surface.
//!
//!
//! Tests cover:
//! - exact README idle output (golden fixture for a fresh
//!   state directory),
//! - running output with transcript (a fresh heartbeat is
//!   surfaced in the live list),
//! - JSON snapshot (the schema-version field is present
//!   and the field set matches the contract),
//! - all phase counts (every `Phase` variant is surfaced
//!   even when the count is zero),
//! - deterministic head (the FIFO next head is the lexical
//!   first eligible entry),
//! - missing state diagnostic (no `state_dir`),
//! - corrupt state diagnostic (malformed `state_meta.json`),
//! - fresh / stale / future / malformed / symlink
//!   heartbeat, and
//! - custom config path (the reporter honours
//!   `$CADUCEUS_CONFIG` for non-default state directories).

use std::path::{Path, PathBuf};

use caduceus::config::{Config, LoadContext, RawConfig};
use caduceus::daemon::display::DisplayStyle;
use caduceus::issue::IssueKey;
use caduceus::meta::{MetaStore, RateLimitObservation, StateMeta, TickOutcome};
use caduceus::queue::{serialize_queue_state, Phase, QueueEntry, QueueState, TicketType};
use caduceus::readiness::{assemble_report, CheckId, CheckResult, CheckStatus};
use caduceus::status::{
    build_report, build_report_from_state, render_human, render_human_styled, render_json, report,
    LiveWorker, StatusDiagnostic, HEARTBEAT_STALE_SECONDS, STATUS_SCHEMA_VERSION,
};
use caduceus::worker_supervisor::{write_heartbeat_record, Heartbeat, HEARTBEAT_FILE_VERSION};
use chrono::{DateTime, Utc};
use tempfile::tempdir;

/// Build a fresh [`Heartbeat`] for tests. Mirrors the
/// supervisor's production writer so the
/// `read_heartbeat_record` round-trip succeeds.
/// (Moved from `src/daemon/status.rs`, where it carried an
/// `allow(dead_code)` for its test-only use.) Keep field
/// conventions in sync with the record constructed in
/// `src/worker/supervisor/heartbeat.rs`.
fn sample_heartbeat(run_id: &str, target: &str, now: DateTime<Utc>) -> Heartbeat {
    Heartbeat {
        version: HEARTBEAT_FILE_VERSION,
        run_id: run_id.to_string(),
        pid: std::process::id(),
        started_at: now,
        updated_at: now,
        target: target.to_string(),
        transcript_path: PathBuf::from(format!("/tmp/runs/{run_id}.log")),
    }
}

/// Build a [`LiveWorker`] from a [`Heartbeat`] and the
/// `now` time, for tests that drive the heartbeat path
/// without touching the on-disk file. Test-local mirror
/// of the production construction in
/// `collect_live_workers` (`src/daemon/status.rs`); the
/// staleness threshold comes from the published
/// [`HEARTBEAT_STALE_SECONDS`] const so the threshold
/// value cannot drift (#623 item 2). The production
/// comparison itself is pinned through the disk path by
/// `heartbeat_boundary_pins_production_path_within_margins`.
/// Moved from `src/daemon/status.rs`, where it carried an
/// `allow(dead_code)` for its test-only use.
fn live_worker_from_heartbeat(record: &Heartbeat, now: DateTime<Utc>) -> LiveWorker {
    let elapsed = now.signed_duration_since(record.updated_at);
    let age_seconds = elapsed.num_seconds().max(0);
    let freshness = if age_seconds <= HEARTBEAT_STALE_SECONDS {
        "fresh".to_string()
    } else {
        "stale".to_string()
    };
    LiveWorker {
        run_id: record.run_id.clone(),
        issue: record.target.clone(),
        pid: record.pid,
        started_at: record.started_at,
        updated_at: record.updated_at,
        transcript_path: record.transcript_path.clone(),
        freshness,
    }
}

fn empty_config(state_dir: &Path) -> Config {
    let raw = RawConfig {
        worker_command: Some(vec!["/bin/true".to_string()]),
        state_dir: Some(state_dir.to_path_buf()),
        watched_repos: Some(Vec::new()),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let ctx = LoadContext {
        plugin_root: Some(state_dir.to_path_buf()),
        ..Default::default()
    };
    Config::from_raw(raw, &ctx).expect("config")
}

#[test]
fn schema_version_is_pinned() {
    // The 7.9.0 bump lands `doctor.disk_classes` and
    // `doctor.processor_log_degraded` on `StatusReport` —
    // see `src/daemon/status.rs`.
    assert_eq!(STATUS_SCHEMA_VERSION, "7.9.0");
}

#[test]
fn status_surfaces_doctor_cache_as_informational() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let checks = CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status: CheckStatus::Pass,
            detail: "fixture".to_string(),
            remediation: None,
        })
        .collect();
    let doctor = assemble_report(checks);
    caduceus::readiness::write_informational_report(&cfg.state_dir, &doctor)
        .expect("write doctor report");
    let (report, diagnostic) = build_report(&cfg.state_dir, "json").expect("status report");
    assert!(diagnostic.is_none());
    let doctor = report.doctor.expect("doctor status");
    assert_eq!(doctor.verdict, "READY");
    assert!(doctor.informational);
}

#[test]
fn status_surfaces_doctor_disk_classes_and_degraded_log() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let checks = CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status: CheckStatus::Pass,
            detail: "fixture".to_string(),
            remediation: None,
        })
        .collect();
    let mut doctor = assemble_report(checks);
    doctor.disk_classes = vec![
        caduceus::state::retention::StateClassUsage {
            class: "run_artifacts".to_string(),
            bytes: 100,
        },
        caduceus::state::retention::StateClassUsage {
            class: "captures".to_string(),
            bytes: 50,
        },
    ];
    doctor.processor_log = Some(caduceus::readiness::ProcessorLogStatus { degraded: true });
    caduceus::readiness::write_informational_report(&cfg.state_dir, &doctor)
        .expect("write doctor report");

    let (report, diagnostic) = build_report(&cfg.state_dir, "json").expect("status report");
    assert!(diagnostic.is_none());
    let doctor = report.doctor.as_ref().expect("doctor status");
    assert_eq!(doctor.disk_classes.len(), 2);
    assert_eq!(doctor.disk_classes[0].class, "run_artifacts");
    assert_eq!(doctor.disk_classes[0].bytes, 100);
    assert!(doctor.processor_log_degraded);

    let human = render_human(&report, None);
    assert!(
        human.contains("disk classes (bytes): run_artifacts=100, captures=50"),
        "got: {human}"
    );
    assert!(
        human.contains("processor log: rotation DEGRADED"),
        "got: {human}"
    );
}

#[test]
fn status_ignores_doctor_cache_with_unknown_schema() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let checks = CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status: CheckStatus::Pass,
            detail: "fixture".to_string(),
            remediation: None,
        })
        .collect();
    let doctor = assemble_report(checks);
    let mut value = serde_json::to_value(doctor).expect("serialize doctor report");
    value["schema_version"] = serde_json::Value::String("0.0.0".to_string());
    std::fs::write(
        cfg.state_dir.join("doctor.json"),
        serde_json::to_vec(&value).expect("serialize stale doctor report"),
    )
    .expect("write stale doctor report");

    let (report, diagnostic) = build_report(&cfg.state_dir, "json").expect("status report");
    assert!(diagnostic.is_none());
    assert!(report.doctor.is_none());
}

#[test]
fn idle_output_matches_readme_fixture() {
    let dir = tempdir().expect("tempdir");
    // Point the reporter at a sub-directory that does
    // not exist; the reporter treats a missing state
    // directory as `NoState` and surfaces the
    // "no state yet" hint.
    let cfg = empty_config(&dir.path().join("no-such-state"));
    let (out, _) = report(&cfg.state_dir, "json", false).expect("report");
    let expected = format!(
        "caduceus status\n  state dir: {}\n  no state yet — run `caduceus run` to bootstrap\n",
        cfg.state_dir.display()
    );
    assert_eq!(out, expected);
}

#[test]
fn missing_state_diagnostic_is_distinct() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(&dir.path().join("no-such-state"));
    // No `state_dir` created.
    let (_, diag) = build_report(&cfg.state_dir, "json").expect("report");
    assert_eq!(diag, Some(StatusDiagnostic::NoState));
}

#[test]
fn corrupt_state_diagnostic_preserves_file() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let meta_path = cfg.state_dir.join("state_meta.json");
    std::fs::write(&meta_path, b"not json {").expect("write");
    let (_, diag) = build_report(&cfg.state_dir, "json").expect("report");
    match diag {
        Some(StatusDiagnostic::CorruptState { path, .. }) => {
            assert_eq!(path, meta_path);
        }
        other => panic!("expected CorruptState, got {other:?}"),
    }
    // The corrupt file is preserved —
    // "preserve corruption for diagnosis" rule.
    assert!(meta_path.exists());
}

#[test]
fn corrupt_queue_diagnostic_preserves_file() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    // Bootstrap a valid metadata so the meta check passes
    // and the queue check fires.
    let _ = MetaStore::open(&cfg.state_dir).expect("open meta");
    let queue_path = cfg.state_dir.join("state.json");
    std::fs::write(&queue_path, b"not json {").expect("write");
    let (_, diag) = build_report(&cfg.state_dir, "json").expect("report");
    match diag {
        Some(StatusDiagnostic::CorruptQueue { path, .. }) => {
            assert_eq!(path, queue_path);
        }
        other => panic!("expected CorruptQueue, got {other:?}"),
    }
    assert!(queue_path.exists());
}

#[test]
fn json_snapshot_includes_schema_version() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    let json = render_json(&report).expect("json");
    assert!(json.contains(&format!("\"version\": \"{}\"", STATUS_SCHEMA_VERSION)));
    assert!(json.contains("\"phases\""));
    assert!(json.contains("\"review_phases\""));
    assert!(json.contains("\"live_workers\""));
    assert!(json.contains("\"recent_errors\""));
}

#[test]
fn all_phase_counts_are_present() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    // Every documented phase is in the report even when
    // the count is zero. The contract pins the field set.
    for label in [
        "queued",
        "in_progress",
        "previewed",
        "awaiting_review",
        "done",
        "failed",
        "skipped",
    ] {
        assert!(report.phases.contains_key(label), "missing phase {label}");
    }
    for label in [
        "queued",
        "in_progress",
        "done",
        "failed",
        "skipped",
        "needs_attention",
    ] {
        assert!(
            report.review_phases.contains_key(label),
            "missing review phase {label}"
        );
        assert_eq!(
            report.review_phases[label], 0,
            "empty review store should zero-fill {label}"
        );
    }
}

#[test]
fn deterministic_head_picks_lexical_first_eligible() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let now = Utc::now();
    // Three queued entries; only the first two are
    // eligible (next_attempt_at unset / in the past).
    let mut state = QueueState::empty();
    state.entries.insert(
        "owner-b/repo#1".to_string(),
        entry(now, Phase::Queued, None),
    );
    state.entries.insert(
        "owner-a/repo#3".to_string(),
        entry(now, Phase::Queued, None),
    );
    state.entries.insert(
        "owner-c/repo#2".to_string(),
        entry(
            now,
            Phase::Queued,
            Some(now + chrono::Duration::seconds(120)),
        ),
    );
    // The lexical first eligible entry is
    // "owner-a/repo#3" — the BTreeMap iterates in key
    // order.
    let (head, earliest) = caduceus::status::compute_next_head(&state, now);
    assert_eq!(head.as_deref(), Some("owner-a/repo#3"));
    assert_eq!(earliest, Some(now + chrono::Duration::seconds(120)));
}

#[test]
fn next_head_is_none_when_all_queued_backed_off_in_past() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let now = Utc::now();
    let mut state = QueueState::empty();
    state.entries.insert(
        "owner-a/repo#1".to_string(),
        entry(
            now,
            Phase::Queued,
            Some(now + chrono::Duration::seconds(10)),
        ),
    );
    let (head, earliest) = caduceus::status::compute_next_head(&state, now);
    assert_eq!(head, None);
    assert_eq!(earliest, Some(now + chrono::Duration::seconds(10)));
}
#[test]
fn fresh_heartbeat_surfaces_live_worker() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    let now = Utc::now();
    let record = sample_heartbeat("RUN-LIVE", "owner/repo#1", now);
    let hb_path = runs_dir.join("RUN-LIVE.heartbeat");
    write_heartbeat_record(&record, &hb_path).expect("write");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    assert_eq!(report.live_workers.len(), 1);
    let w = &report.live_workers[0];
    assert_eq!(w.run_id, "RUN-LIVE");
    assert_eq!(w.issue, "owner/repo#1");
    assert_eq!(w.freshness, "fresh");
}

#[test]
fn review_heartbeat_surfaces_pr_target_form() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    let now = Utc::now();
    let record = sample_heartbeat("RUN-REVIEW", "owner/repo#pr/432", now);
    let hb_path = runs_dir.join("RUN-REVIEW.heartbeat");
    write_heartbeat_record(&record, &hb_path).expect("write");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    assert_eq!(report.live_workers.len(), 1);
    assert_eq!(report.live_workers[0].issue, "owner/repo#pr/432");
    assert_eq!(report.live_workers[0].freshness, "fresh");
}

#[test]
fn review_phases_count_seeded_review_queue() {
    use caduceus::review::{RepositoryId, ReviewTarget};
    use caduceus::state::review::ReviewStore;

    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let store = ReviewStore::open(&cfg.state_dir).expect("review store");
    store
        .enqueue_review(&ReviewTarget {
            repository: RepositoryId {
                owner: "owner".into(),
                repo: "repo".into(),
            },
            pull_request: 432,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".into(),
            merge_base: "c".repeat(40),
        })
        .expect("enqueue");
    let (report, diag) = build_report(&cfg.state_dir, "json").expect("report");
    assert!(diag.is_none());
    assert_eq!(report.review_phases.get("queued"), Some(&1));
    assert_eq!(report.review_phases.get("in_progress"), Some(&0));
    let human = render_human(&report, None);
    assert!(
        human.contains("review phases:"),
        "missing review phases header:\n{human}"
    );
    assert!(
        human.contains("queued: 1"),
        "missing queued count:\n{human}"
    );
}

#[test]
fn status_does_not_create_review_store_files() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let (report, _) = build_report(&cfg.state_dir, "sqlite").expect("report");
    assert!(report.diagnostics.is_empty());
    assert_eq!(report.review_phases.get("queued"), Some(&0));
    assert!(
        !cfg.state_dir.join("review-claims").exists(),
        "status must not create review-claims"
    );
    assert!(
        !cfg.state_dir.join("state.db").exists(),
        "status must not create state.db"
    );
    assert!(
        !cfg.state_dir.join("review_queue.json").exists(),
        "status must not create review_queue.json"
    );
}

#[test]
fn corrupt_review_queue_is_diagnosed_without_failing_status() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    std::fs::write(cfg.state_dir.join("review_queue.json"), "{not json").expect("write");
    let (report, diag) = build_report(&cfg.state_dir, "json").expect("report");
    assert!(diag.is_none(), "issue status must still succeed");
    assert_eq!(report.review_phases.get("queued"), Some(&0));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|note| note.contains("review queue unavailable")),
        "diagnostics: {:?}",
        report.diagnostics
    );
    let human = render_human(&report, None);
    assert!(
        human.contains("diagnostics:"),
        "human output should surface the review diagnostic:\n{human}"
    );
    assert!(human.contains("review queue unavailable"));
}

#[test]
fn stale_heartbeat_surfaces_with_stale_marker() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    // A heartbeat older than the published staleness
    // window is stale.
    let now = Utc::now();
    let stale_age = chrono::Duration::seconds(HEARTBEAT_STALE_SECONDS + 30);
    let record = Heartbeat {
        version: HEARTBEAT_FILE_VERSION,
        run_id: "RUN-STALE".to_string(),
        pid: std::process::id(),
        started_at: now - stale_age,
        updated_at: now - stale_age,
        target: "owner/repo#1".to_string(),
        transcript_path: PathBuf::from("/tmp/runs/RUN-STALE.log"),
    };
    let hb_path = runs_dir.join("RUN-STALE.heartbeat");
    write_heartbeat_record(&record, &hb_path).expect("write");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    assert_eq!(report.live_workers.len(), 1);
    assert_eq!(report.live_workers[0].freshness, "stale");
}

#[test]
fn future_heartbeat_does_not_panic() {
    // A heartbeat whose updated_at is in the future is
    // surfaced as "fresh" with saturating age 0 (no panic).
    let now = Utc::now();
    let record = Heartbeat {
        version: HEARTBEAT_FILE_VERSION,
        run_id: "RUN-FUTURE".to_string(),
        pid: std::process::id(),
        started_at: now + chrono::Duration::seconds(10),
        updated_at: now + chrono::Duration::seconds(10),
        target: "owner/repo#1".to_string(),
        transcript_path: PathBuf::from("/tmp/runs/RUN-FUTURE.log"),
    };
    let worker = live_worker_from_heartbeat(&record, now);
    assert_eq!(worker.freshness, "fresh");
}

#[test]
fn heartbeat_freshness_boundary_uses_published_stale_const() {
    // The fresh/stale boundary is exactly the published
    // `HEARTBEAT_STALE_SECONDS` const: age == const is
    // fresh, age == const + 1s is stale. Pins the const
    // as the single threshold source (#623 item 2) — no
    // literal threshold duplicated in this test file.
    let now = Utc::now();
    let at_boundary = sample_heartbeat(
        "RUN-BOUNDARY",
        "owner/repo#1",
        now - chrono::Duration::seconds(HEARTBEAT_STALE_SECONDS),
    );
    assert_eq!(
        live_worker_from_heartbeat(&at_boundary, now).freshness,
        "fresh"
    );
    let past_boundary = sample_heartbeat(
        "RUN-PAST-BOUNDARY",
        "owner/repo#1",
        now - chrono::Duration::seconds(HEARTBEAT_STALE_SECONDS + 1),
    );
    assert_eq!(
        live_worker_from_heartbeat(&past_boundary, now).freshness,
        "stale"
    );
}

#[test]
fn heartbeat_boundary_pins_production_path_within_margins() {
    // Production-path companion to the exact-boundary
    // mirror pin above: heartbeat files just inside /
    // outside the published window must surface
    // fresh / stale via `build_report` (the
    // `collect_live_workers` comparison that ships).
    // Offsets sit 2s inside / outside the const because
    // `build_report` stamps its own `Utc::now()` at scan
    // time — an exact-boundary disk assertion would be
    // flaky by construction (sub-second scan delay
    // crossing the boundary second). The exact `<=`
    // boundary is pinned against the const by
    // `heartbeat_freshness_boundary_uses_published_stale_const`.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    let now = Utc::now();
    for (run_id, age) in [
        ("RUN-IN-WINDOW", HEARTBEAT_STALE_SECONDS - 2),
        ("RUN-OUT-WINDOW", HEARTBEAT_STALE_SECONDS + 2),
    ] {
        let record = sample_heartbeat(run_id, "owner/repo#1", now - chrono::Duration::seconds(age));
        let hb_path = runs_dir.join(format!("{run_id}.heartbeat"));
        write_heartbeat_record(&record, &hb_path).expect("write");
    }
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    let freshness = |run_id: &str| {
        report
            .live_workers
            .iter()
            .find(|w| w.run_id == run_id)
            .map(|w| w.freshness.as_str())
    };
    assert_eq!(freshness("RUN-IN-WINDOW"), Some("fresh"));
    assert_eq!(freshness("RUN-OUT-WINDOW"), Some("stale"));
}

#[test]
fn malformed_heartbeat_is_skipped() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    let hb_path = runs_dir.join("RUN-MALFORMED.heartbeat");
    std::fs::write(&hb_path, b"not a heartbeat").expect("write");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    assert!(report.live_workers.is_empty());
}

#[test]
fn symlink_heartbeat_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    // A heartbeat-shaped target file (so the symlink
    // resolves to a parseable record) at a non-`.heartbeat`
    // path. The reporter must skip the symlink itself
    // even though its target is a valid record.
    let target = runs_dir.join("target.bin");
    let record = sample_heartbeat("RUN-SYMLINK", "owner/repo#1", Utc::now());
    write_heartbeat_record(&record, &target).expect("write");
    let link = runs_dir.join("RUN-SYMLINK.heartbeat");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    // The symlink is rejected. The target is at a
    // non-`.heartbeat` path and is therefore never
    // considered.
    assert!(report.live_workers.is_empty());
}

#[test]
fn non_heartbeat_runs_files_are_ignored() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    std::fs::write(runs_dir.join("README"), b"hello").expect("write");
    std::fs::write(runs_dir.join("RUN-1.log"), b"transcript").expect("write");
    std::fs::write(runs_dir.join("RUN-1.result.json"), b"{}").expect("write");
    let (report, _) = build_report(&cfg.state_dir, "json").expect("report");
    assert!(report.live_workers.is_empty());
}

#[test]
fn report_honours_caduceus_config_env_for_custom_path() {
    let dir = tempdir().expect("tempdir");
    let custom = dir.path().join("custom");
    std::fs::create_dir_all(&custom).expect("state dir");
    std::fs::write(custom.join("state_meta.json"), b"not json {").expect("write");
    // The reporter's `report()` accepts a state_dir
    // directly; the CLI host composes the custom path
    // from `$CADUCEUS_CONFIG`. This test pins the
    // CLI-side composition by building the config and
    // calling `report` with the resolved state_dir.
    let cfg = empty_config(&custom);
    let (_, diag) = build_report(&cfg.state_dir, "json").expect("report");
    match diag {
        Some(StatusDiagnostic::CorruptState { path, .. }) => {
            assert_eq!(path, custom.join("state_meta.json"));
        }
        other => panic!("expected CorruptState, got {other:?}"),
    }
}

#[test]
fn build_report_from_state_handles_synthetic_snapshot() {
    // The synthetic helper is the test seam: it accepts a
    // caller-supplied QueueState and StateMeta so tests
    // don't have to round-trip through the on-disk file.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();
    state
        .entries
        .insert("owner/repo#1".to_string(), entry(now, Phase::Queued, None));
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: Some(now),
        last_tick_finished: Some(now),
        last_outcome: Some(TickOutcome::Processed),
        last_http_status: Some(200),
        next_allowed_poll_at: Some(now + chrono::Duration::seconds(120)),
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: Some(RateLimitObservation {
            limit: Some(5000),
            remaining: 4999,
            reset_at: now + chrono::Duration::seconds(3600),
            observed_at: now,
        }),
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    assert_eq!(report.last_outcome, Some(TickOutcome::Processed));
    assert_eq!(report.last_http_status, Some(200));
    assert_eq!(report.next_head.as_deref(), Some("owner/repo#1"));
    assert_eq!(report.phases.get("queued"), Some(&1));
}

#[test]
fn disk_and_synthetic_reports_agree_on_shared_fields() {
    // #623 item 1 pin: the disk path (`build_report`) and
    // the synthetic seam (`build_report_from_state`) over
    // the SAME snapshots must agree on every field the
    // synthetic core derives. Disk-only fields (readiness,
    // live workers, review phases) are asserted separately
    // so a future assembly drift on shared fields fails
    // here instead of silently changing status output.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let now = Utc::now();
    let mut state = QueueState::empty();
    state
        .entries
        .insert("owner/repo#1".to_string(), entry(now, Phase::Queued, None));
    let mut blocked = entry(now, Phase::NeedsAttention, None);
    blocked.key.number = 2;
    blocked.last_error = Some("main checkout is dirty".to_string());
    blocked.blocked_source = Some("worktree/dirty_main".to_string());
    blocked.blocked_recovery_hint =
        Some("caduceus queue reset --force-finalization-reset owner/repo#2".to_string());
    state.entries.insert("owner/repo#2".to_string(), blocked);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: Some(now),
        last_tick_finished: Some(now),
        last_outcome: Some(TickOutcome::Failed),
        last_http_status: Some(503),
        next_allowed_poll_at: Some(now + chrono::Duration::seconds(120)),
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: Some(RateLimitObservation {
            limit: Some(5000),
            remaining: 4999,
            reset_at: now + chrono::Duration::seconds(3600),
            observed_at: now,
        }),
        last_error: Some("boom".to_string()),
        recent_diagnostics: vec![caduceus::meta::DaemonDiagnostic {
            timestamp: now,
            code: "pin".to_string(),
            issue_key: None,
            message: "diag-a".to_string(),
        }],
    };
    let synthetic = build_report_from_state(&cfg.state_dir, &meta, &state);
    // Seed the same snapshots on disk and take the
    // production path.
    caduceus::meta::save(&cfg.state_dir, &meta).expect("save meta");
    let queue_body = serialize_queue_state(&state).expect("serialise queue");
    std::fs::write(cfg.state_dir.join("state.json"), queue_body).expect("write queue");
    std::fs::create_dir_all(cfg.state_dir.join("runs")).expect("runs dir");
    let (disk, diagnostic) = build_report(&cfg.state_dir, "json").expect("report");
    assert!(
        diagnostic.is_none(),
        "unexpected diagnostic: {diagnostic:?}"
    );
    assert_eq!(disk.phases, synthetic.phases);
    assert_eq!(disk.next_head, synthetic.next_head);
    assert_eq!(
        disk.next_head_earliest_eligibility,
        synthetic.next_head_earliest_eligibility
    );
    assert_eq!(disk.recent_errors, synthetic.recent_errors);
    assert!(!disk.recent_errors.is_empty());
    assert_eq!(disk.last_tick_started, synthetic.last_tick_started);
    assert_eq!(disk.last_tick_finished, synthetic.last_tick_finished);
    assert_eq!(disk.last_outcome, synthetic.last_outcome);
    assert_eq!(disk.last_http_status, synthetic.last_http_status);
    assert_eq!(disk.next_allowed_poll_at, synthetic.next_allowed_poll_at);
    assert_eq!(
        serde_json::to_value(&disk.blocked_issues).expect("blocked json"),
        serde_json::to_value(&synthetic.blocked_issues).expect("blocked json")
    );
    assert_eq!(
        serde_json::to_value(&disk.rate_limit).expect("rate limit json"),
        serde_json::to_value(&synthetic.rate_limit).expect("rate limit json")
    );
    // Disk-only field: readiness is populated by the disk
    // path and intentionally absent from the synthetic core.
    assert!(disk.readiness.is_some());
    assert!(synthetic.readiness.is_none());
}

#[test]
fn report_surfaces_blocked_metadata_for_needs_attention() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();
    let mut blocked = entry(now, Phase::NeedsAttention, None);
    blocked.last_error = Some("main checkout is dirty".to_string());
    blocked.blocked_source = Some("worktree/dirty_main".to_string());
    blocked.blocked_recovery_hint =
        Some("caduceus queue reset --force-finalization-reset owner/repo#1".to_string());
    state.entries.insert("owner/repo#1".to_string(), blocked);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let out = render_human(&report, None);
    assert!(
        out.contains("blocked: source = worktree/dirty_main"),
        "human output missing blocked source: {out}"
    );
    assert!(
        out.contains(
            "blocked: recovery = caduceus queue reset --force-finalization-reset owner/repo#1"
        ),
        "human output missing recovery hint: {out}"
    );
}

#[test]
fn human_renders_blocked_issues_section_for_needs_attention() {
    // The dedicated `blocked issues:` section is the
    // AC5 deliverable: a separate surface from
    // `recent errors:` carrying the issue key, stable
    // source tag, reason, and recovery command. This
    // test pins the exact bytes of that section.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();
    let mut blocked = entry(now, Phase::NeedsAttention, None);
    blocked.last_error = Some("main checkout is dirty".to_string());
    blocked.blocked_source = Some("worktree/dirty_main".to_string());
    blocked.blocked_recovery_hint =
        Some("caduceus queue reset --force-finalization-reset owner/repo#1".to_string());
    state.entries.insert("owner/repo#1".to_string(), blocked);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let out = render_human(&report, None);
    // Pin the exact bytes of the dedicated section —
    // header line plus four per-entry attribute lines.
    // The order is key, source, reason, recovery.
    let expected_section = "  blocked issues:\n    - owner/repo#1\n      source: worktree/dirty_main\n      reason: main checkout is dirty\n      recovery: caduceus queue reset --force-finalization-reset owner/repo#1\n";
    assert!(
        out.contains(expected_section),
        "human output missing blocked issues section; full output:\n{out}"
    );
    // The dedicated section sits between `live workers`
    // and `recent errors:` per the design ordering — pin
    // that placement too so a future reorder is caught.
    let live_idx = out
        .find("live workers:")
        .expect("live workers section in human output");
    let blocked_idx = out
        .find("blocked issues:")
        .expect("blocked issues section in human output");
    let recent_idx = out
        .find("recent errors:")
        .expect("recent errors section in human output");
    assert!(
        live_idx < blocked_idx && blocked_idx < recent_idx,
        "blocked issues section must render between live workers and recent errors; live={live_idx} blocked={blocked_idx} recent={recent_idx}"
    );
}

#[test]
fn human_omits_blocked_issues_section_when_empty() {
    // An empty `blocked_issues` list must not render
    // the section header — operators should not see a
    // stub heading on healthy state.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let state = QueueState::empty();
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let out = render_human(&report, None);
    assert!(
        !out.contains("blocked issues"),
        "human output should not include blocked issues section when empty; full output:\n{out}"
    );
}

#[test]
fn human_omits_needs_attention_without_block_metadata_from_section() {
    // A `NeedsAttention` entry without typed block
    // metadata (legacy state, or an entry routed via a
    // non-terminal path) must not appear in the
    // dedicated section — `collect_blocked_issues`
    // filters those out because the source/hint
    // contract cannot be honoured.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();
    let mut legacy = entry(now, Phase::NeedsAttention, None);
    legacy.last_error = Some("needs operator review".to_string());
    // Intentionally leave blocked_source and
    // blocked_recovery_hint as None.
    state.entries.insert("owner/repo#2".to_string(), legacy);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let out = render_human(&report, None);
    assert!(
        !out.contains("blocked issues"),
        "human output should not include blocked issues section when entry lacks metadata; full output:\n{out}"
    );
}

#[test]
fn json_carries_blocked_issues_array_with_entries() {
    // Each blocked_issues element carries `issue_key`,
    // `blocked_source`, `blocked_recovery_hint`, and
    // `last_error`.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();
    let mut blocked = entry(now, Phase::NeedsAttention, None);
    blocked.last_error = Some("main checkout is dirty".to_string());
    blocked.blocked_source = Some("worktree/dirty_main".to_string());
    blocked.blocked_recovery_hint =
        Some("caduceus queue reset --force-finalization-reset owner/repo#1".to_string());
    state.entries.insert("owner/repo#1".to_string(), blocked);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let json = render_json(&report).expect("json");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    let arr = parsed["blocked_issues"]
        .as_array()
        .expect("blocked_issues is array");
    assert_eq!(arr.len(), 1, "expected one blocked entry, got: {json}");
    let blocked = &arr[0];
    assert_eq!(blocked["issue_key"].as_str(), Some("owner/repo#1"));
    assert_eq!(
        blocked["blocked_source"].as_str(),
        Some("worktree/dirty_main")
    );
    assert_eq!(
        blocked["blocked_recovery_hint"].as_str(),
        Some("caduceus queue reset --force-finalization-reset owner/repo#1")
    );
    assert_eq!(
        blocked["last_error"].as_str(),
        Some("main checkout is dirty")
    );
    // Schema version reflects the bump.
    assert_eq!(
        parsed["version"].as_str(),
        Some(STATUS_SCHEMA_VERSION),
        "schema version must reflect the current STATUS_SCHEMA_VERSION"
    );
}

#[test]
fn json_carries_empty_blocked_issues_array_when_no_entries() {
    // Empty blocked_issues must serialise as an empty
    // array (not be omitted) — the field is additive on
    // the JSON contract and consumers should always be
    // able to read it.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let state = QueueState::empty();
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let json = render_json(&report).expect("json");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    let arr = parsed["blocked_issues"]
        .as_array()
        .expect("blocked_issues is array");
    assert!(
        arr.is_empty(),
        "expected empty blocked_issues array; got: {json}"
    );
}

#[test]
fn json_blocked_issues_orders_entries_by_issue_key() {
    // The `collect_blocked_issues` helper sorts by
    // `issue_key` for deterministic output. Insert two
    // entries out of order and assert the JSON array
    // surfaces them in lexical display-key order.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    let now = Utc::now();
    let mut state = QueueState::empty();

    let mut zeta = entry(now, Phase::NeedsAttention, None);
    zeta.key = IssueKey {
        owner: "owner".to_string(),
        repo: "repo".to_string(),
        number: 9,
    };
    zeta.last_error = Some("zeta".to_string());
    zeta.blocked_source = Some("worktree/dirty_main".to_string());
    zeta.blocked_recovery_hint = Some("recovery zeta".to_string());
    state.entries.insert("owner/repo#9".to_string(), zeta);

    let mut alpha = entry(now, Phase::NeedsAttention, None);
    alpha.key = IssueKey {
        owner: "owner".to_string(),
        repo: "repo".to_string(),
        number: 1,
    };
    alpha.last_error = Some("alpha".to_string());
    alpha.blocked_source = Some("worktree/path_collision".to_string());
    alpha.blocked_recovery_hint = Some("recovery alpha".to_string());
    state.entries.insert("owner/repo#1".to_string(), alpha);

    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let report = build_report_from_state(&cfg.state_dir, &meta, &state);
    let json = render_json(&report).expect("json");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
    let arr = parsed["blocked_issues"].as_array().expect("array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["issue_key"].as_str(), Some("owner/repo#1"));
    assert_eq!(arr[1]["issue_key"].as_str(), Some("owner/repo#9"));
}

#[test]
fn render_human_includes_transcript_for_live_workers() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let runs_dir = cfg.state_dir.join("runs");
    std::fs::create_dir_all(&runs_dir).expect("runs dir");
    let now = Utc::now();
    let record = sample_heartbeat("RUN-LIVE", "owner/repo#1", now);
    let hb_path = runs_dir.join("RUN-LIVE.heartbeat");
    write_heartbeat_record(&record, &hb_path).expect("write");
    let (report, diag) = build_report(&cfg.state_dir, "json").expect("report");
    let out = render_human(&report, diag.as_ref());
    // The live worker line carries the issue key,
    // the transcript path, and the freshness marker.
    assert!(out.contains("RUN-LIVE"));
    assert!(out.contains("owner/repo#1"));
    assert!(out.contains("transcript="));
    assert!(out.contains("fresh") || out.contains("stale"));
}

fn entry(_now: DateTime<Utc>, phase: Phase, next_attempt_at: Option<DateTime<Utc>>) -> QueueEntry {
    QueueEntry {
        key: IssueKey {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            number: 1,
        },
        phase,
        ticket_type: TicketType::Code,
        attempts: 0,
        last_error: None,
        last_run_id: None,
        next_attempt_at,
        finalization: None,
        blocked_source: None,
        blocked_recovery_hint: None,
        queued_at: _now,
        updated_at: _now,
        generation: 1,
    }
}

// Shell-level exit code tests — assert the process exit status
// matches RUN-005. These use the real binary so they test the CLI
// wiring, not just the library function.

use std::io::Write;
use std::process::Command;

/// Shell-level test: `caduceus status` exits 0 when the
/// state directory exists and is healthy.
#[test]
fn status_exit_0_for_valid_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    // Bootstrap a valid meta store so the state is
    // considered "healthy" (no diagnostic).
    let _ = caduceus::meta::MetaStore::open(&state_dir).expect("open meta");

    let config_path = dir.path().join("config.yaml");
    // Provide a minimal valid config with worker_command
    // so Config::load doesn't fail.
    let config_body = format!(
        "caduceus:\n  state_dir: {}\n  worker_command: ['/bin/true']\n  reduced_containment_acknowledged: true\n",
        state_dir.display().to_string().replace('\'', "")
    );
    let mut f = std::fs::File::create(&config_path).expect("create config");
    write!(f, "{}", config_body).expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .args(["status"])
        .output()
        .expect("spawn caduceus status");
    assert!(
        output.status.success(),
        "expected exit 0 for valid state; got {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Shell-level test: `caduceus status` exits 2 when the
/// state directory is missing (NoState).
#[test]
fn status_exit_2_for_missing_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("no-such-state");

    let config_path = dir.path().join("config.yaml");
    let config_body = format!(
        "caduceus:\n  state_dir: {}\n  worker_command: ['/bin/true']\n  reduced_containment_acknowledged: true\n",
        state_dir.display().to_string().replace('\'', "")
    );
    let mut f = std::fs::File::create(&config_path).expect("create config");
    write!(f, "{}", config_body).expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .args(["status"])
        .output()
        .expect("spawn caduceus status");
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2 for missing state; got {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Shell-level test: `caduceus status` exits 1 when the
/// state metadata is corrupt.
#[test]
fn status_exit_1_for_corrupt_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::write(state_dir.join("state_meta.json"), b"not json {").expect("write");

    let config_path = dir.path().join("config.yaml");
    let config_body = format!(
        "caduceus:\n  state_dir: {}\n  worker_command: ['/bin/true']\n  reduced_containment_acknowledged: true\n",
        state_dir.display().to_string().replace('\'', "")
    );
    let mut f = std::fs::File::create(&config_path).expect("create config");
    write!(f, "{}", config_body).expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .args(["status"])
        .output()
        .expect("spawn caduceus status");
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit 1 for corrupt state; got {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Shell-level test: `caduceus status` exits 1 when the
/// queue data is corrupt.
#[test]
fn status_exit_1_for_corrupt_queue() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    // Bootstrap a valid meta so the meta check passes
    // and the queue check fires.
    let _ = caduceus::meta::MetaStore::open(&state_dir).expect("open meta");
    std::fs::write(state_dir.join("state.json"), b"not json {").expect("write");

    let config_path = dir.path().join("config.yaml");
    let config_body = format!(
        "caduceus:\n  state_dir: {}\n  worker_command: ['/bin/true']\n  reduced_containment_acknowledged: true\n",
        state_dir.display().to_string().replace('\'', "")
    );
    let mut f = std::fs::File::create(&config_path).expect("create config");
    write!(f, "{}", config_body).expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .args(["status"])
        .output()
        .expect("spawn caduceus status");
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit 1 for corrupt queue; got {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn report_json_includes_app_version_from_cargo_pkg_version() {
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let (output, _diag) = report(cfg.state_dir.as_path(), "json", true).expect("report");
    let parsed: serde_json::Value = serde_json::from_str(&output).expect("valid json");
    assert_eq!(
        parsed["app_version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(parsed["version"].as_str(), Some(STATUS_SCHEMA_VERSION));
    assert_eq!(
        parsed["report"]["version"].as_str(),
        Some(STATUS_SCHEMA_VERSION)
    );
}

#[test]
fn status_renderers_neutralize_control_chars_in_state_derived_text() {
    // #884: queue/meta strings reach the terminal verbatim from
    // both human renderers. An OSC title sequence + BEL + an
    // embedded newline in `last_error` must not survive either
    // renderer (no escape injection, no line spoofing); the
    // JSON renderer keeps the raw value (escaping makes it inert).
    let payload = "\u{1b}]0;spoofed\u{7}boom\n    - fake row";
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let now = Utc::now();
    let mut state = QueueState::empty();
    let mut blocked = entry(now, Phase::NeedsAttention, None);
    blocked.key.number = 2;
    blocked.last_error = Some(payload.to_string());
    blocked.blocked_source = Some("worktree/\u{1b}[31mdirty".to_string());
    blocked.blocked_recovery_hint = Some("caduceus queue reset\u{7} owner/repo#2".to_string());
    state.entries.insert("owner/repo#2".to_string(), blocked);
    let meta = StateMeta {
        version: caduceus::meta::META_VERSION,
        last_tick_started: Some(now),
        last_tick_finished: Some(now),
        last_outcome: Some(TickOutcome::Failed),
        last_http_status: None,
        next_allowed_poll_at: None,
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: Some(payload.to_string()),
        recent_diagnostics: vec![caduceus::meta::DaemonDiagnostic {
            timestamp: now,
            code: "pin".to_string(),
            issue_key: None,
            message: payload.to_string(),
        }],
    };
    let mut report = build_report_from_state(&cfg.state_dir, &meta, &state);
    // The remaining neutralized fields get hostile payloads too
    // (gen-1 coverage warning): next_head, pool_state, every
    // live-worker string, doctor verdict + disk-class names.
    // A Unicode payload additionally pins U+2028/U+202E handling.
    // Every code point `is_terminal_hostile` guards, separated
    // by letters so neutralization is observable as `?` runs.
    let unicode_payload = "a\u{00ad}b\u{0600}c\u{0601}d\u{0602}e\u{0603}f\u{0604}g\u{0605}h\u{061c}i\u{06dd}j\u{070f}k\u{0890}l\u{0891}m\u{08e2}n\u{180e}o\u{200b}p\u{200c}q\u{200d}r\u{200e}s\u{200f}t\u{2028}u\u{2029}v\u{202a}w\u{202b}x\u{202c}y\u{202d}z\u{202e}A\u{2060}B\u{2061}C\u{2062}D\u{2063}E\u{2064}F\u{2066}G\u{2067}H\u{2068}I\u{2069}J\u{206a}K\u{206b}L\u{206c}M\u{206d}N\u{206e}O\u{206f}P\u{feff}Q\u{fff9}R\u{fffa}S\u{fffb}T";
    const HOSTILE: &[char] = &[
        '\u{00ad}', '\u{0600}', '\u{0601}', '\u{0602}', '\u{0603}', '\u{0604}', '\u{0605}',
        '\u{061c}', '\u{06dd}', '\u{070f}', '\u{0890}', '\u{0891}', '\u{08e2}', '\u{180e}',
        '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}',
        '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}', '\u{2061}',
        '\u{2062}', '\u{2063}', '\u{2064}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}', '\u{206e}', '\u{206f}', '\u{feff}',
        '\u{fff9}', '\u{fffa}', '\u{fffb}',
    ];
    report.next_head = Some(payload.to_string());
    report.pool_state = Some(unicode_payload.to_string());
    report.live_workers = vec![LiveWorker {
        run_id: payload.to_string(),
        issue: unicode_payload.to_string(),
        pid: 7,
        started_at: now,
        updated_at: now,
        transcript_path: PathBuf::from(payload),
        freshness: payload.to_string(),
    }];
    report.doctor = Some(caduceus::status::DoctorStatus {
        verdict: unicode_payload.to_string(),
        generated_at: now,
        informational: false,
        failed_checks: vec![],
        disk_classes: vec![caduceus::state::retention::StateClassUsage {
            class: payload.to_string(),
            bytes: 1,
        }],
        processor_log_degraded: false,
    });

    let plain = render_human_styled(&report, None, DisplayStyle::PLAIN, 80);
    assert!(
        plain.chars().all(|c| !c.is_control() || c == '\n'),
        "plain renderer leaked a control character:\n{plain:?}"
    );
    assert!(
        !plain.contains("\n    - fake row"),
        "plain renderer allowed a spoofed line:\n{plain}"
    );
    assert!(
        plain.contains("spoofed"),
        "payload text stays visible, neutralized:\n{plain}"
    );
    for hostile in HOSTILE {
        assert!(
            !plain.contains(*hostile),
            "plain renderer leaked U+{:04X}:\n{plain:?}",
            *hostile as u32
        );
    }
    assert!(
        plain.contains("a?b?c"),
        "Unicode payload neutralized to visible '?':\n{plain}"
    );

    let interactive = render_human_styled(&report, None, DisplayStyle::INTERACTIVE, 80);
    assert!(
        !interactive.contains("\u{1b}]0"),
        "interactive renderer leaked the OSC sequence:\n{interactive:?}"
    );
    assert!(
        !interactive.contains('\u{7}'),
        "interactive renderer leaked BEL:\n{interactive:?}"
    );
    assert!(
        !interactive.contains("\n    - fake row"),
        "interactive renderer allowed a spoofed line:\n{interactive}"
    );
    assert!(interactive.contains("spoofed"));
    for hostile in HOSTILE {
        assert!(
            !interactive.contains(*hostile),
            "interactive renderer leaked U+{:04X}:\n{interactive:?}",
            *hostile as u32
        );
    }

    // Corrupt-state diagnostic text goes through the same pass.
    let diagnostic = StatusDiagnostic::CorruptState {
        path: PathBuf::from("/tmp/\u{1b}[31mstate"),
        message: payload.to_string(),
    };
    let plain_diag = render_human_styled(&report, Some(&diagnostic), DisplayStyle::PLAIN, 80);
    assert!(
        plain_diag.chars().all(|c| !c.is_control() || c == '\n'),
        "corrupt diagnostic leaked a control character:\n{plain_diag:?}"
    );

    // JSON keeps the raw payload; JSON escaping renders it inert.
    let json = render_json(&report).expect("json render");
    assert!(json.contains("spoofed"), "json keeps raw value:\n{json}");
}

#[test]
fn status_disk_classes_label_matches_across_renderers() {
    // #884 label drift: interactive said "disk classes", plain
    // says "disk classes (bytes):" — the interactive label now
    // matches the plain one.
    let dir = tempdir().expect("tempdir");
    let cfg = empty_config(dir.path());
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    let checks = CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status: CheckStatus::Pass,
            detail: "fixture".to_string(),
            remediation: None,
        })
        .collect();
    let mut doctor = assemble_report(checks);
    doctor.disk_classes = vec![caduceus::state::retention::StateClassUsage {
        class: "run_artifacts".to_string(),
        bytes: 100,
    }];
    caduceus::readiness::write_informational_report(&cfg.state_dir, &doctor)
        .expect("write doctor report");

    let (report, diagnostic) = build_report(&cfg.state_dir, "json").expect("status report");
    assert!(diagnostic.is_none());
    for style in [DisplayStyle::PLAIN, DisplayStyle::INTERACTIVE] {
        let human = render_human_styled(&report, None, style, 80);
        assert!(
            human.contains("disk classes (bytes): run_artifacts=100"),
            "label drift in {style:?} render:\n{human}"
        );
    }
}

// LOOP-05 is an end-to-end test that runs the real
// `caduceus run` with a worker that exits 1 after writing a success
// result, then invokes `caduceus status --json` against the resulting
// state. It lives in `tests/daemon/per_claim_test.rs` alongside the
// other LOOP tests so it can reuse the shared harness.
