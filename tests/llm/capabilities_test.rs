//! #503 tick seeding + coalesced live-bump/strike persistence
//! pins (S-01…S-15, readiness amendments A1/A2/A4/A5/A6):
//! strike apply semantics, derivation-only seeding, field-scoped
//! merge-at-flush, cold-start live fabrication, and the real
//! `per_review` tick entry end to end (S-01 discharges #504's
//! P-12 tick-entry obligation).
//!
//! Assert messages are static text — never interpolated content.

#[path = "../fixtures/mod.rs"]
mod fixtures;

use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use caduceus::config::{Config, PublicationMode, ReviewConfig};
use caduceus::executor::{Executor, ExecutorOutcome, ExecutorSpec};
use caduceus::github::{Client, HttpCache};
use caduceus::install::{atomic_write_0600_calls_for_tests, recover_temp_artifacts};
use caduceus::llm::capabilities::{
    apply_finder_strike_scope, apply_strike, capabilities_path, is_snapshot_excluded_name,
    key_fingerprint, load_capabilities, merge_tick_flush, normalise_origin, row_key,
    save_capabilities, seeded_level, snapshot_copy_entries, CapabilitiesFile, CapabilityRow,
    LoadedCapabilities, RowSource, StructuredVerdicts, TickCapabilityEntry, TierVerdict,
    ToolsVerdicts, CAPABILITIES_FILE_NAME, MAX_CAPABILITIES_FILE_BYTES, SNAPSHOT_COPY_FILE_NAMES,
};
use caduceus::meta::TickOutcome;
use caduceus::orchestration::{
    GitRunnerAdapter, GithubClientAdapter, ReviewRunGuard, Services, SystemClock,
};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::scheduler::{DrainConfig, Pool};
use caduceus::state::review::ReviewStore;
use caduceus::worktree::GitRunner;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use fixtures::tempdir;

const ORIGIN: &str = "http://127.0.0.1:9/v1";
const MODEL: &str = "fake-model";
const T1: &str = "2026-01-01T00:00:00Z";
const T2: &str = "2026-01-02T00:00:00Z";
const T3: &str = "2026-01-03T00:00:00Z";

// ---------------------------------------------------------------------
// Unit helpers
// ---------------------------------------------------------------------

fn tick_row(ladder: u8, live: u8, probed_at: &str) -> CapabilityRow {
    CapabilityRow {
        origin: ORIGIN.to_string(),
        model: MODEL.to_string(),
        structured: StructuredVerdicts {
            strict: TierVerdict::Pass,
            ..StructuredVerdicts::default()
        },
        dropped_params: Vec::new(),
        ladder_level: ladder,
        live_level: live,
        tools: ToolsVerdicts::default(),
        effort_ok: Vec::new(),
        thinking: caduceus::llm::capabilities::ThinkingClass::Unprobed,
        usage_shape: caduceus::llm::capabilities::UsageShape::Reported,
        source: RowSource::Probe,
        probed_at: probed_at.to_string(),
        live_bumped_at: None,
        attempts: 3,
        suspect_strikes: 0,
        suspect_first_at: None,
        suspect_last_at: None,
    }
}

fn tick_entry(
    loaded: Option<CapabilityRow>,
    live: u8,
    signal: u32,
    now: &str,
) -> TickCapabilityEntry {
    TickCapabilityEntry {
        key: row_key(ORIGIN, MODEL, "nokey"),
        origin: ORIGIN.to_string(),
        model: MODEL.to_string(),
        loaded_row: loaded,
        live_level: live,
        strike_signal: signal,
        now: now.to_string(),
    }
}

fn stored_loaded(rows: Vec<(String, CapabilityRow)>) -> LoadedCapabilities {
    let mut file = CapabilitiesFile::empty();
    for (key, row) in rows {
        file.rows.insert(key, row);
    }
    LoadedCapabilities {
        file,
        warning: None,
        unknown_schema: false,
        dropped_rows: 0,
    }
}

fn merged_row(stored: &LoadedCapabilities, entry: &TickCapabilityEntry) -> Option<CapabilityRow> {
    let merged = merge_tick_flush(stored, std::slice::from_ref(entry))?;
    merged.rows.get(&entry.key).cloned()
}

// ---------------------------------------------------------------------
// Strike apply (S-04/S-05/S-06)
// ---------------------------------------------------------------------

/// REV524-F4: a finder strike signal scopes to the finder
/// entry only; the verifier entry flushes at zero and its
/// persisted row does not move.
#[test]
fn rev524_f4_strike_scoped_to_finder_entry() {
    let finder = tick_entry(Some(tick_row(1, 1, T1)), 1, 0, T2);
    let mut verifier = tick_entry(Some(tick_row(1, 1, T1)), 1, 0, T2);
    verifier.model = "verifier-model".to_string();
    verifier.key = row_key(ORIGIN, "verifier-model", "nokey");
    let mut entries = vec![finder.clone(), verifier];
    apply_finder_strike_scope(&mut entries, MODEL, 7);
    assert_eq!(
        entries[0].strike_signal, 7,
        "finder entry carries the signal"
    );
    assert_eq!(entries[1].strike_signal, 0, "verifier entry stays zero");
    let stored = stored_loaded(vec![
        (row_key(ORIGIN, MODEL, "nokey"), tick_row(1, 1, T1)),
        (
            row_key(ORIGIN, "verifier-model", "nokey"),
            tick_row(1, 1, T1),
        ),
    ]);
    let merged = merge_tick_flush(&stored, &entries).expect("merge");
    let finder_row = merged
        .rows
        .get(&row_key(ORIGIN, MODEL, "nokey"))
        .expect("finder row present");
    let verifier_row = merged
        .rows
        .get(&row_key(ORIGIN, "verifier-model", "nokey"))
        .expect("verifier row present");
    assert_eq!(finder_row.suspect_strikes, 1, "finder strike applied");
    assert_eq!(verifier_row.suspect_strikes, 0, "verifier strikes unmoved");
}

#[test]
#[serial_test::serial]
fn s04_strike_one_records_without_bump() {
    let mut row = tick_row(1, 1, T1);
    apply_strike(&mut row, 1, T1);
    assert_eq!(row.suspect_strikes, 1, "one signal records one strike");
    assert_eq!(row.suspect_first_at.as_deref(), Some(T1));
    assert_eq!(row.suspect_last_at.as_deref(), Some(T1));
    assert_eq!(row.live_level, 1, "strike one never bumps");
    assert_eq!(row.live_bumped_at, None, "no bump stamp on strike one");
    assert_eq!(row.source, RowSource::Probe, "provenance untouched");
    assert_eq!(row.effective_level(), 1);
}

#[test]
#[serial_test::serial]
fn s05_strike_two_raises_one_rung() {
    let mut row = tick_row(1, 1, T1);
    apply_strike(&mut row, 2, T1);
    apply_strike(&mut row, 1, T2);
    assert_eq!(row.suspect_strikes, 2);
    assert_eq!(
        row.live_level, 2,
        "strike two raises live one rung above probe"
    );
    assert_eq!(row.live_bumped_at.as_deref(), Some(T2));
    assert_eq!(row.suspect_first_at.as_deref(), Some(T1));
    assert_eq!(row.suspect_last_at.as_deref(), Some(T2));
    assert_eq!(
        row.source,
        RowSource::ProbeLive,
        "tick raise flips provenance"
    );
    assert_eq!(row.ladder_level, 1, "tick never writes the probe channel");

    // Ladder at text tier: rung clamps to 3, never 4.
    let mut top = tick_row(3, 0, T1);
    apply_strike(&mut top, 1, T1);
    apply_strike(&mut top, 1, T2);
    assert_eq!(top.live_level, 3, "rung clamps at the text tier");
    assert_eq!(top.effective_level(), 3);

    // Already at 3: strike two records but stamps no bump.
    let mut saturated_live = tick_row(3, 3, T1);
    apply_strike(&mut saturated_live, 1, T1);
    apply_strike(&mut saturated_live, 1, T2);
    assert_eq!(saturated_live.suspect_strikes, 2);
    assert_eq!(saturated_live.live_level, 3);
    assert_eq!(saturated_live.live_bumped_at, None);
}

#[test]
#[serial_test::serial]
fn s06_strikes_saturate_at_two() {
    let mut row = tick_row(1, 1, T1);
    apply_strike(&mut row, 1, T1);
    apply_strike(&mut row, 1, T2);
    let bumped_at = row.live_bumped_at.clone();
    apply_strike(&mut row, 9, T3);
    apply_strike(&mut row, 1, "2026-01-04T00:00:00Z");
    assert_eq!(row.suspect_strikes, 2, "count magnitude never adds past 2");
    assert_eq!(row.live_level, 2, "no ratchet per signal pair");
    assert_eq!(row.live_bumped_at, bumped_at, "bump stamp frozen");
    assert_eq!(row.suspect_first_at.as_deref(), Some(T1));
    assert_eq!(
        row.suspect_last_at.as_deref(),
        Some("2026-01-04T00:00:00Z"),
        "last_at still moves at saturation"
    );

    // Zero signal is a strict no-op.
    let mut clean = tick_row(1, 1, T1);
    apply_strike(&mut clean, 0, T1);
    assert_eq!(clean.suspect_strikes, 0);
    assert_eq!(clean.suspect_first_at, None);
    assert_eq!(clean.suspect_last_at, None);
}

// ---------------------------------------------------------------------
// Derivation-only seeding (A5 negative pin)
// ---------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn seeded_level_resolves_by_derivation_only() {
    let fingerprint = key_fingerprint(Some("key-one"));
    let key = row_key(ORIGIN, MODEL, &fingerprint);
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(key, tick_row(1, 2, T1));
    assert_eq!(
        seeded_level(&file, ORIGIN, &fingerprint, MODEL),
        Some(2),
        "current key fingerprint seeds the effective level"
    );
    assert_eq!(
        seeded_level(&file, ORIGIN, "rotatedfingerprint", MODEL),
        None,
        "rotated key orphans the row; nothing seeds"
    );
    assert_eq!(
        seeded_level(&file, ORIGIN, &fingerprint, "other-model"),
        None,
        "other model strings never seed by scan"
    );
    assert_eq!(
        seeded_level(&file, "http://127.0.0.1:10/v1", &fingerprint, MODEL),
        None,
        "other origins never seed"
    );
}

// ---------------------------------------------------------------------
// Merge-at-flush (S-07/S-10/S-11/S-13b, A1/A4/A6/A7)
// ---------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn s10_probe_newer_wins_wholesale() {
    let stored_row = tick_row(2, 2, T3);
    let stored = stored_loaded(vec![(row_key(ORIGIN, MODEL, "nokey"), stored_row.clone())]);
    let mut loaded = tick_row(1, 1, T1);
    loaded.suspect_strikes = 1;
    loaded.suspect_first_at = Some(T1.to_string());
    let entry = tick_entry(Some(loaded), 1, 1, T2);
    let merged = merged_row(&stored, &entry).expect("merge produces a row");
    assert_eq!(merged, stored_row, "newer probe wins wholesale");
    assert_eq!(merged.suspect_strikes, 0, "older tick strike discarded");
}

#[test]
#[serial_test::serial]
fn s10_probe_older_merges_max_with_winning_timestamps() {
    let mut stored_row = tick_row(1, 1, T1);
    stored_row.suspect_strikes = 1;
    stored_row.suspect_first_at = Some(T1.to_string());
    stored_row.suspect_last_at = Some(T1.to_string());
    let stored = stored_loaded(vec![(row_key(ORIGIN, MODEL, "nokey"), stored_row)]);

    let mut loaded = tick_row(1, 1, T1);
    loaded.suspect_strikes = 1;
    loaded.suspect_first_at = Some(T2.to_string());
    loaded.suspect_last_at = Some(T2.to_string());
    let entry = tick_entry(Some(loaded), 2, 1, T3);
    let merged = merged_row(&stored, &entry).expect("merge produces a row");
    assert_eq!(merged.suspect_strikes, 2, "strikes merge max-wins");
    assert_eq!(merged.live_level, 2, "live merges max-wins");
    assert_eq!(
        merged.suspect_first_at.as_deref(),
        Some(T2),
        "the higher-strike side contributes first_at"
    );
    assert_eq!(
        merged.suspect_last_at.as_deref(),
        Some(T3),
        "the higher-strike side contributes last_at"
    );
    assert_eq!(
        merged.live_bumped_at.as_deref(),
        Some(T3),
        "the higher-live side contributes the bump stamp"
    );
    assert_eq!(merged.source, RowSource::ProbeLive);
    assert_eq!(merged.ladder_level, 1, "all other fields come from stored");
}

#[test]
#[serial_test::serial]
fn s10_equal_probed_at_merges_max_wins_not_wholesale() {
    // Equal stamps merge (recorded choice, F2): `merge_tick_flush`
    // treats stored-newer strictly (`>`), so a probe that re-ran
    // within the same second the tick loaded at does NOT win
    // wholesale — live/strike channels merge max-wins over the
    // stored row, every other field stays stored. Wholesale-on-`>=`
    // was the rejected alternative; this pin locks the choice.
    let stored_row = tick_row(1, 0, T1);
    let stored = stored_loaded(vec![(row_key(ORIGIN, MODEL, "nokey"), stored_row)]);

    let loaded = tick_row(1, 1, T1);
    let entry = tick_entry(Some(loaded), 2, 1, T2);
    let merged = merged_row(&stored, &entry).expect("merge produces a row");
    assert_eq!(
        merged.live_level, 2,
        "equal stamps merge: tick live level wins max"
    );
    assert_eq!(
        merged.suspect_strikes, 1,
        "equal stamps merge: tick strike survives"
    );
    assert_eq!(
        merged.ladder_level, 1,
        "non-channel fields come from stored"
    );
    assert_eq!(merged.probed_at, T1, "stored stamp kept on equal stamps");
    assert_eq!(
        merged.source,
        RowSource::ProbeLive,
        "live raise over a probe row flips provenance"
    );
}

#[test]
#[serial_test::serial]
fn merge_equal_strikes_keep_stored_timestamps() {
    let mut stored_row = tick_row(1, 1, T1);
    stored_row.suspect_strikes = 1;
    stored_row.suspect_first_at = Some(T1.to_string());
    stored_row.suspect_last_at = Some(T1.to_string());
    stored_row.live_bumped_at = Some(T1.to_string());
    let stored = stored_loaded(vec![(row_key(ORIGIN, MODEL, "nokey"), stored_row)]);

    let mut loaded = tick_row(1, 1, T1);
    loaded.suspect_strikes = 1;
    loaded.suspect_first_at = Some(T2.to_string());
    loaded.suspect_last_at = Some(T2.to_string());
    let entry = tick_entry(Some(loaded), 1, 0, T3);
    let merged = merged_row(&stored, &entry).expect("merge produces a row");
    assert_eq!(
        merged.suspect_first_at.as_deref(),
        Some(T1),
        "stored wins ties"
    );
    assert_eq!(
        merged.suspect_last_at.as_deref(),
        Some(T1),
        "stored wins ties"
    );
    assert_eq!(
        merged.live_bumped_at.as_deref(),
        Some(T1),
        "stored wins the bump stamp on a live tie"
    );
}

#[test]
#[serial_test::serial]
fn s07_strikes_survive_signal_zero_tick_and_s11_preserves_foreign() {
    let mut current = tick_row(1, 1, T1);
    current.suspect_strikes = 2;
    current.suspect_first_at = Some(T1.to_string());
    current.suspect_last_at = Some(T2.to_string());
    let mut foreign = tick_row(0, 0, T1);
    foreign.origin = "https://other.example/v1".to_string();
    foreign.model = "foreign-model".to_string();
    let mut sibling = tick_row(0, 3, T1);
    sibling.model = "sibling-model".to_string();

    let current_key = row_key(ORIGIN, MODEL, "nokey");
    let foreign_key = row_key("https://other.example/v1", "foreign-model", "nokey");
    let sibling_key = row_key(ORIGIN, "sibling-model", "nokey");
    let stored = stored_loaded(vec![
        (current_key.clone(), current.clone()),
        (foreign_key.clone(), foreign.clone()),
        (sibling_key.clone(), sibling.clone()),
    ]);
    let entry = tick_entry(Some(current.clone()), 1, 0, T3);
    let merged = merge_tick_flush(&stored, std::slice::from_ref(&entry)).expect("merge");
    assert_eq!(merged.rows.len(), 3, "flush never prunes");
    assert_eq!(
        merged.rows.get(&foreign_key),
        Some(&foreign),
        "foreign-origin row preserved byte-identical"
    );
    assert_eq!(
        merged.rows.get(&sibling_key),
        Some(&sibling),
        "other-model row preserved byte-identical"
    );
    let merged_current = merged.rows.get(&current_key).expect("current row");
    assert_eq!(
        merged_current.suspect_strikes, 2,
        "ticks never reset strikes"
    );
    assert_eq!(merged_current.suspect_first_at.as_deref(), Some(T1));
    assert_eq!(merged_current.suspect_last_at.as_deref(), Some(T2));
    assert_eq!(merged_current, &current);
}

#[test]
#[serial_test::serial]
fn merge_clamps_survive_reload() {
    let stored = stored_loaded(vec![]);
    let mut loaded = tick_row(3, 3, T1);
    loaded.suspect_strikes = 2;
    let entry = tick_entry(Some(loaded), 3, 5, T2);
    let merged = merge_tick_flush(&stored, std::slice::from_ref(&entry)).expect("merge");
    let dir = tempfile::tempdir().expect("tempdir");
    save_capabilities(&capabilities_path(dir.path()), &merged).expect("persist merged");
    let reloaded = load_capabilities(&capabilities_path(dir.path()));
    assert_eq!(reloaded.dropped_rows, 0, "clamped row reloads, never drops");
    let row = reloaded
        .file
        .rows
        .get(&entry.key)
        .expect("row survives reload");
    assert_eq!(row.live_level, 3);
    assert_eq!(row.suspect_strikes, 2);
}

#[test]
#[serial_test::serial]
fn s13b_unknown_schema_refuses_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let future = json!({
        "schema": 99,
        "ladder_version": 1,
        "probe_version": 1,
        "rows": {}
    });
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&future).expect("serialize"),
    )
    .expect("seed future file");
    let before = std::fs::read(&path).expect("read seeded file");
    let stored = load_capabilities(&path);
    assert!(stored.unknown_schema, "future schema loads as tombstone");
    let entry = tick_entry(None, 2, 0, T2);
    assert_eq!(
        merge_tick_flush(&stored, std::slice::from_ref(&entry)),
        None,
        "tombstone refuses the tick merge"
    );
    assert_eq!(
        std::fs::read(&path).expect("reread file"),
        before,
        "refused flush leaves the future file untouched"
    );
}

#[test]
#[serial_test::serial]
fn s03_bump_without_flush_is_lost() {
    // Unit form of the accepted crash-loss class: tick state
    // mutated in memory and dropped without merge/persist
    // leaves the stored file exactly as it was.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let mut file = CapabilitiesFile::empty();
    file.rows
        .insert(row_key(ORIGIN, MODEL, "nokey"), tick_row(0, 0, T1));
    save_capabilities(&path, &file).expect("seed row");
    let entry = tick_entry(None, 2, 0, T2);
    drop(entry);
    let loaded = load_capabilities(&path);
    let row = loaded
        .file
        .rows
        .get(&row_key(ORIGIN, MODEL, "nokey"))
        .expect("seeded row still loads");
    assert_eq!(row.live_level, 0, "unflushed bump never reached disk");
}

#[test]
#[serial_test::serial]
fn a1_cold_start_fabrication_and_source_flip() {
    let stored = stored_loaded(vec![]);
    let entry = tick_entry(None, 2, 0, T2);
    let row = merged_row(&stored, &entry).expect("fabrication merges");
    assert_eq!(row.source, RowSource::Live, "fabricated rows are live-born");
    assert_eq!(row.ladder_level, 0);
    assert_eq!(row.live_level, 2);
    assert_eq!(row.structured.strict, TierVerdict::Unprobed);
    assert_eq!(row.probed_at, T2, "born at the bump, honestly stamped");
    assert_eq!(row.live_bumped_at.as_deref(), Some(T2));
    assert_eq!(row.attempts, 0);
    assert_eq!(row.suspect_strikes, 0);

    // No bump and no signal: nothing fabricates.
    let idle = tick_entry(None, 0, 0, T2);
    let merged = merge_tick_flush(&stored, std::slice::from_ref(&idle)).expect("merge");
    assert!(merged.rows.is_empty(), "idle cold start writes no row");

    // A live raise into a probe row flips provenance (A1c).
    let stored = stored_loaded(vec![(row_key(ORIGIN, MODEL, "nokey"), tick_row(0, 0, T1))]);
    let bumped = tick_entry(Some(tick_row(0, 0, T1)), 2, 0, T2);
    let row = merged_row(&stored, &bumped).expect("merge produces a row");
    assert_eq!(row.source, RowSource::ProbeLive, "tick raise flips source");
    assert_eq!(row.live_bumped_at.as_deref(), Some(T2));
}

// ---------------------------------------------------------------------
// Real tick entry fixture (minimal mirror of the dispatch harness)
// ---------------------------------------------------------------------

fn init_bare_remote_with_feature(path: &Path) -> (String, String, String) {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(Command::new("git").arg("init").arg("--bare").arg(path));
    run(Command::new("git")
        .current_dir(path)
        .args(["symbolic-ref", "HEAD", "refs/heads/main"]));
    let tree = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["hash-object", "-w", "-t", "tree", "/dev/null"])
            .output()
            .expect("hash-object");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = |message: &str, parent: Option<&str>| -> String {
        let mut args = vec!["commit-tree".to_string(), tree.clone()];
        if let Some(p) = parent {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
        args.push("-m".to_string());
        args.push(message.to_string());
        let output = Command::new("git")
            .current_dir(path)
            .args(&args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit_a = commit("base", None);
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/main", &commit_a]));
    let commit_b = commit("feature", Some(&commit_a));
    let commit_c = commit("feature tip", Some(&commit_b));
    run(Command::new("git").current_dir(path).args([
        "update-ref",
        "refs/heads/feature",
        &commit_c,
    ]));
    (commit_a, commit_b, commit_c)
}

fn pr_row_open(head_sha: &str) -> Value {
    json!({
        "number": 7,
        "title": "Feature",
        "state": "open",
        "merged": false,
        "draft": false,
        "user": {"login": "author"},
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/r"}},
        "head": {"ref": "feature", "sha": head_sha, "repo": {"full_name": "owner/r"}}
    })
}

struct MockExecutor<F> {
    f: F,
}

impl<F> Executor for MockExecutor<F>
where
    F: Fn(&ExecutorSpec) -> ExecutorOutcome + Send + Sync,
{
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = caduceus::error::CaduceusResult<ExecutorOutcome>> + Send + 'a>>
    {
        let outcome = (self.f)(spec);
        Box::pin(async move { Ok(outcome) })
    }
}

struct TickFixture {
    server: MockServer,
    cfg: Config,
    client: Arc<Client>,
    store: Arc<ReviewStore>,
    runner: GitRunner,
    pool: Arc<Pool>,
    remote_dir: PathBuf,
    base_sha: String,
    mid_sha: String,
    tip_sha: String,
}

async fn tick_fixture(label: &str) -> TickFixture {
    let root = tempdir(label);
    let remote_dir = root.join("remote.git");
    let (base_sha, mid_sha, tip_sha) = init_bare_remote_with_feature(&remote_dir);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr_row_open(&mid_sha)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let mut cfg = Config::test_defaults(&root);
    cfg.api_base = server.uri();
    cfg.watched_repos = vec!["owner/r".to_string()];
    cfg.review = Some(ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::InProcess,
        require_ci_pass: false,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        budget_preset: caduceus::infra::config::BudgetPreset::Recommended,
        limits: caduceus::infra::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    cfg.llm.base_url = Some(format!("{}/v1", server.uri()));
    cfg.llm.model = Some(MODEL.to_string());
    cfg.llm.api_key = None;
    cfg.git_timeout_seconds = 30;

    let cache = HttpCache::open(&cfg.state_dir).expect("http cache opens");
    let client = Arc::new(Client::with_cache(&cfg, cache).expect("client builds"));
    let store = Arc::new(ReviewStore::open(&cfg.state_dir).expect("review store opens"));
    let runner = GitRunner::new(&cfg);
    let pool = Arc::new(
        Pool::new(
            cfg.worker_parallelism,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        ),
    );
    TickFixture {
        server,
        cfg,
        client,
        store,
        runner,
        pool,
        remote_dir,
        base_sha,
        mid_sha,
        tip_sha,
    }
}

async fn run_once(fixture: &TickFixture, run_id: &str, head_sha: &str) -> TickOutcome {
    run_once_with_token(fixture, run_id, head_sha, CancellationToken::new()).await
}

async fn run_once_with_token(
    fixture: &TickFixture,
    run_id: &str,
    head_sha: &str,
    token: CancellationToken,
) -> TickOutcome {
    fixture
        .store
        .enqueue_review(&ReviewTarget {
            repository: RepositoryId {
                owner: "owner".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: head_sha.to_string(),
            base_sha: fixture.base_sha.clone(),
            base_ref: "main".to_string(),
            merge_base: fixture.base_sha.clone(),
        })
        .expect("enqueue review target");
    let claimed = fixture
        .store
        .acquire_next_review(run_id, std::process::id(), chrono::Utc::now())
        .expect("acquire")
        .expect("eligible review entry");
    let mut guard = ReviewRunGuard::new(
        claimed.claim.clone(),
        Arc::clone(&fixture.store),
        fixture.cfg.state_dir.join("processor.log"),
        claimed.entry.target.clone(),
        fixture.runner.clone(),
    );
    let services = Services::for_tests(
        Arc::new(SystemClock),
        Arc::new(GithubClientAdapter::new(Arc::clone(&fixture.client))),
        Arc::new(GitRunnerAdapter::new(fixture.runner.clone())),
        Arc::new(MockExecutor {
            f: |_spec: &ExecutorSpec| panic!("executor must not run on the in-process path"),
        }),
        Arc::clone(&fixture.pool),
    );
    let admit = fixture
        .pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("pool admits under cap");
    let remote_url = format!("file://{}", fixture.remote_dir.display());
    let resolve_remote: caduceus::daemon::tick::per_review::RemoteResolver =
        Arc::new(move |_owner: &str, _repo: &str| Ok(remote_url.clone()));
    caduceus::daemon::tick::per_review::run_review_claim_for_tests(
        fixture.cfg.clone(),
        &services,
        Arc::clone(&fixture.client),
        fixture.store.as_ref(),
        claimed,
        &mut guard,
        token,
        &mut None,
        admit,
        resolve_remote,
    )
    .await
    .expect("claim-side dispatch succeeds")
}

struct BodyMatch(fn(&Value) -> bool);

impl Match for BodyMatch {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| (self.0)(&body))
            .unwrap_or(false)
    }
}

fn is_strict_shape(body: &Value) -> bool {
    body["response_format"]["json_schema"]["strict"] == json!(true)
}

fn is_non_strict_shape(body: &Value) -> bool {
    body["response_format"]["type"] == json!("json_schema")
        && body["response_format"]["json_schema"]["strict"] != json!(true)
}

async fn mount_shape(
    server: &MockServer,
    predicate: fn(&Value) -> bool,
    template: ResponseTemplate,
) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(BodyMatch(predicate))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn mount_llm_catch_all(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(template)
        .mount(server)
        .await;
}

fn is_json_object_shape(body: &Value) -> bool {
    body["response_format"]["type"] == json!("json_object")
}

/// One tool-loop round response: the engine explores via tools
/// for `MAX_ROUNDS` rounds before its forced strict final call,
/// so gateway scripts answer round calls with a harmless
/// `list_files` invocation on the empty-tree fixture repo.
fn toolcall_template() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "model": MODEL,
        "choices": [{
            "message": {"role": "assistant", "content": "", "tool_calls": [{
                "id": "call_list_1",
                "type": "function",
                "function": {"name": "list_files", "arguments": "{}"}
            }]},
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    }))
}

fn findings_template() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "model": MODEL,
        "choices": [{
            "message": {"role": "assistant", "content": "{\"findings\":[]}"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    }))
}

async fn llm_bodies(server: &MockServer) -> Vec<Value> {
    let requests = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled");
    requests
        .iter()
        .filter(|request| request.url.path().ends_with("/v1/chat/completions"))
        .map(|request| serde_json::from_slice(&request.body).unwrap_or(Value::Null))
        .collect()
}

fn history_rows(fixture: &TickFixture) -> Vec<Value> {
    let rows = fixture
        .store
        .history_for_pull_request(
            &RepositoryId {
                owner: "owner".to_string(),
                repo: "r".to_string(),
            },
            7,
        )
        .expect("history rows");
    rows.iter()
        .map(|row| serde_json::from_str(&row.result_json).expect("result json"))
        .collect()
}

fn fixture_capability_row(fixture: &TickFixture) -> Option<CapabilityRow> {
    let loaded = load_capabilities(&capabilities_path(&fixture.cfg.state_dir));
    let origin = normalise_origin(&format!("{}/v1", fixture.server.uri()))
        .expect("fixture origin normalises");
    let key = row_key(&origin, MODEL, &key_fingerprint(None));
    loaded.file.rows.get(&key).cloned()
}

fn seed_fixture_row(fixture: &TickFixture, ladder: u8, live: u8) {
    let origin = normalise_origin(&format!("{}/v1", fixture.server.uri()))
        .expect("fixture origin normalises");
    let mut row = tick_row(ladder, live, T1);
    row.origin = origin.clone();
    let mut file = CapabilitiesFile::empty();
    file.rows
        .insert(row_key(&origin, MODEL, &key_fingerprint(None)), row);
    save_capabilities(&capabilities_path(&fixture.cfg.state_dir), &file)
        .expect("seed capability row");
}

// ---------------------------------------------------------------------
// S-01 seeding through the real tick entry (discharges P-12)
// ---------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn s01_tick_seeds_from_row_and_sends_downgraded_first() {
    let fixture = tick_fixture("tick-s01").await;
    seed_fixture_row(&fixture, 2, 2);
    // Strict shapes are refused; the seeded rung answers findings.
    mount_shape(
        &fixture.server,
        is_strict_shape,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
    )
    .await;
    mount_shape(&fixture.server, is_json_object_shape, findings_template()).await;
    mount_llm_catch_all(&fixture.server, toolcall_template()).await;

    let outcome = run_once(&fixture, "RUN-S01", &fixture.mid_sha.clone()).await;
    assert_eq!(outcome, TickOutcome::Processed);

    let bodies = llm_bodies(&fixture.server).await;
    assert!(!bodies.is_empty(), "engine sent finder requests");
    assert!(
        bodies.iter().all(|body| !is_strict_shape(body)),
        "zero strict sends from a level-2 seed"
    );
    assert!(
        bodies
            .iter()
            .all(|body| body["response_format"]["type"] != json!("json_schema")),
        "no schema-asking send at the seeded rung"
    );
    assert!(
        bodies.iter().any(is_json_object_shape),
        "the structured finder call went out at the seeded rung"
    );

    let rows = history_rows(&fixture);
    assert_eq!(rows.len(), 1, "exactly one history row");
    assert_eq!(rows[0]["schema_version"], 3, "native v3 history row");
    assert_eq!(rows[0]["review"]["verdict"], "pass");
}

#[tokio::test]
#[serial_test::serial]
async fn a5_rotated_key_tick_entry_seeds_nothing() {
    let mut fixture = tick_fixture("tick-s01-rotated").await;
    // Row exists, but keyed under a rotated-away fingerprint.
    let origin = normalise_origin(&format!("{}/v1", fixture.server.uri()))
        .expect("fixture origin normalises");
    let mut row = tick_row(2, 2, T1);
    row.origin = origin.clone();
    let mut file = CapabilitiesFile::empty();
    let rotated_key = row_key(&origin, MODEL, &key_fingerprint(Some("old-key")));
    file.rows.insert(rotated_key.clone(), row);
    save_capabilities(&capabilities_path(&fixture.cfg.state_dir), &file)
        .expect("seed rotated-key capability row");
    // Tick runs under a different key: derivation misses.
    fixture.cfg.llm.api_key = Some("new-key".to_string());

    mount_shape(&fixture.server, is_strict_shape, findings_template()).await;
    mount_shape(&fixture.server, is_json_object_shape, findings_template()).await;
    mount_llm_catch_all(&fixture.server, toolcall_template()).await;

    let outcome = run_once(&fixture, "RUN-A5R", &fixture.mid_sha.clone()).await;
    assert_eq!(outcome, TickOutcome::Processed);

    let bodies = llm_bodies(&fixture.server).await;
    assert!(!bodies.is_empty(), "engine sent finder requests");
    assert!(
        bodies.iter().any(is_strict_shape),
        "rotated key seeds nothing: strict sends occur at rung 0"
    );

    // The orphaned row survives the flush content-identical
    // (tick never prunes), and no row is fabricated under
    // the current key on a no-bump/no-signal tick.
    let loaded = load_capabilities(&capabilities_path(&fixture.cfg.state_dir));
    assert!(
        loaded.file.rows.contains_key(&rotated_key),
        "rotated-key row untouched by the tick flush"
    );
    assert!(
        !loaded
            .file
            .rows
            .contains_key(&row_key(&origin, MODEL, &key_fingerprint(Some("new-key")))),
        "no row fabricated under the current key"
    );
}

// ---------------------------------------------------------------------
// S-02 coalesced persist: exactly one write; second tick relearns 0
// ---------------------------------------------------------------------

fn capture_record_count(state_dir: &Path) -> usize {
    let dir = state_dir.join(caduceus::review::engine::capture::CAPTURE_DIR_NAME);
    std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with("run-") && name.ends_with(".json"))
                })
                .count()
        })
        .unwrap_or(0)
}

#[tokio::test]
#[serial_test::serial]
async fn s02_mid_run_bump_persists_once_and_reseeds() {
    let fixture = tick_fixture("tick-s02").await;
    mount_shape(
        &fixture.server,
        is_strict_shape,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
    )
    .await;
    mount_shape(
        &fixture.server,
        is_non_strict_shape,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
    )
    .await;
    mount_shape(&fixture.server, is_json_object_shape, findings_template()).await;
    mount_llm_catch_all(&fixture.server, toolcall_template()).await;

    let before = atomic_write_0600_calls_for_tests();
    let outcome = run_once(&fixture, "RUN-S02-A", &fixture.mid_sha.clone()).await;
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(
        atomic_write_0600_calls_for_tests() - before,
        9,
        "one coalesced capabilities flush, the capture SCHEMA stamp upsert \
         (first tick only, #542), one capture persist per tick, plus the \
         review-store persists that share the hardened primitive"
    );
    assert_eq!(
        capture_record_count(&fixture.cfg.state_dir),
        1,
        "exactly one capture record persisted"
    );

    let row = fixture_capability_row(&fixture).expect("bump persisted");
    assert_eq!(
        row.source,
        RowSource::Live,
        "cold-start fabrication is live-born"
    );
    assert_eq!(row.ladder_level, 0);
    assert_eq!(row.live_level, 2, "the run's downgrade walk persisted");
    assert!(row.live_bumped_at.is_some(), "bump stamp recorded");

    let seen = llm_bodies(&fixture.server).await.len();
    let before_second = atomic_write_0600_calls_for_tests();
    let outcome = run_once(&fixture, "RUN-S02-B", &fixture.tip_sha.clone()).await;
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(
        atomic_write_0600_calls_for_tests() - before_second,
        8,
        "second tick also flushes once plus one capture persist, plus \
         the review-store persists that share the hardened primitive"
    );
    assert_eq!(
        capture_record_count(&fixture.cfg.state_dir),
        2,
        "second tick persists exactly one more capture record"
    );

    let bodies = llm_bodies(&fixture.server).await;
    let second_run = &bodies[seen..];
    assert!(!second_run.is_empty(), "second tick sent requests");
    assert!(
        second_run
            .iter()
            .all(|body| body["response_format"]["type"] != json!("json_schema")),
        "second tick makes zero strict or non-strict sends"
    );
}

// ---------------------------------------------------------------------
// S-09 error-path flush before infra routing returns
// ---------------------------------------------------------------------

/// Responder that cancels the run token and refuses the strict
/// shape: the client records the downgrade bump, then the
/// cancelled engine unwinds through infra routing — the
/// flush-on-every-exit path under test.
struct CancelOnStrict {
    token: CancellationToken,
}

impl wiremock::Respond for CancelOnStrict {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.token.cancel();
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported")
    }
}

#[tokio::test]
#[serial_test::serial]
async fn s09_engine_error_still_flushes_bump() {
    let fixture = tick_fixture("tick-s09").await;
    let token = CancellationToken::new();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(BodyMatch(is_strict_shape))
        .respond_with(CancelOnStrict {
            token: token.clone(),
        })
        .mount(&fixture.server)
        .await;
    mount_shape(
        &fixture.server,
        is_non_strict_shape,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
    )
    .await;
    mount_shape(&fixture.server, is_json_object_shape, findings_template()).await;
    mount_llm_catch_all(&fixture.server, toolcall_template()).await;

    let before = atomic_write_0600_calls_for_tests();
    let outcome = run_once_with_token(&fixture, "RUN-S09", &fixture.mid_sha.clone(), token).await;
    assert_ne!(
        outcome,
        TickOutcome::Processed,
        "cancelled run does not complete"
    );
    assert_eq!(
        atomic_write_0600_calls_for_tests() - before,
        5,
        "error path flushes exactly once, plus the review-store \
         persists that share the hardened primitive"
    );
    let row = fixture_capability_row(&fixture).expect("bump persisted on error path");
    assert!(
        row.live_level >= 1,
        "the downgrade bump reached the client ladder before cancellation"
    );
    assert_eq!(row.source, RowSource::Live);
}

// ---------------------------------------------------------------------
// S-08 unwritable capabilities destination: warn and continue
// ---------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn s08_unwritable_capabilities_path_never_blocks_review() {
    let fixture = tick_fixture("tick-s08").await;
    // A directory squatting on the capabilities path makes the
    // flush rename fail deterministically.
    let cap_path = capabilities_path(&fixture.cfg.state_dir);
    std::fs::create_dir_all(&cap_path).expect("plant directory at capabilities path");
    mount_llm_catch_all(&fixture.server, findings_template()).await;

    let outcome = run_once(&fixture, "RUN-S08", &fixture.mid_sha.clone()).await;
    assert_eq!(
        outcome,
        TickOutcome::Processed,
        "capabilities IO never becomes a review failure"
    );
    let rows = history_rows(&fixture);
    assert_eq!(rows.len(), 1, "review completed and recorded normally");
}

// ---------------------------------------------------------------------
// S-13 corrupt / oversize cache: tick proceeds, first flush replaces
// ---------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn s13_corrupt_and_oversize_replace_on_first_flush() {
    for (label, payload) in [
        ("tick-s13-corrupt", b"not json at all".to_vec()),
        (
            "tick-s13-oversize",
            vec![b'x'; (MAX_CAPABILITIES_FILE_BYTES + 1) as usize],
        ),
    ] {
        let fixture = tick_fixture(label).await;
        let cap_path = capabilities_path(&fixture.cfg.state_dir);
        std::fs::write(&cap_path, &payload).expect("seed garbage cache");
        mount_llm_catch_all(&fixture.server, findings_template()).await;

        let outcome = run_once(&fixture, &format!("RUN-{label}"), &fixture.mid_sha.clone()).await;
        assert_eq!(
            outcome,
            TickOutcome::Processed,
            "garbage cache never wedges"
        );

        let loaded = load_capabilities(&cap_path);
        assert!(
            !loaded.unknown_schema,
            "replaced envelope is current schema"
        );
        assert_eq!(loaded.file.schema, 1);
        let mode = std::fs::metadata(&cap_path)
            .expect("capabilities file exists after flush")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "replaced file is born 0600");
    }
}

// ---------------------------------------------------------------------
// S-12 plain readiness doctor never surfaces capabilities
// ---------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn s12_plain_doctor_output_has_no_capabilities_surface() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("doctor.yaml");
    std::fs::write(
        &config_path,
        "watched_repos: []\nworker_command: [\"/bin/true\"]\nreduced_containment_acknowledged: true\n",
    )
    .expect("write doctor config");
    let out = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .args(["doctor", "--skip-canary", "--json"])
        .env("CADUCEUS_CONFIG", &config_path)
        .env("CADUCEUS_STATE_DIR", dir.path().join("state"))
        .output()
        .expect("doctor spawns");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_lowercase();
    assert!(
        !combined.is_empty(),
        "readiness doctor produced output to inspect"
    );
    assert!(
        !combined.contains("strike"),
        "plain doctor carries no strike surface"
    );
    assert!(
        !combined.contains("capabilit"),
        "plain doctor carries no capabilities surface"
    );
}

// ---------------------------------------------------------------------
// S-14 snapshot inventory after tick activity + docs contract
// ---------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn s14_snapshot_inventory_after_tick_matches_single_list() {
    let fixture = tick_fixture("tick-s14").await;
    mount_llm_catch_all(&fixture.server, findings_template()).await;
    let outcome = run_once(&fixture, "RUN-S14", &fixture.mid_sha.clone()).await;
    assert_eq!(outcome, TickOutcome::Processed);

    // Tick activity left a capabilities file behind.
    let cap_path = capabilities_path(&fixture.cfg.state_dir);
    assert!(cap_path.exists(), "tick flush wrote the capabilities file");

    let entries = snapshot_copy_entries(&fixture.cfg.state_dir).expect("snapshot enumeration");
    for entry in &entries {
        let name = entry.file_name().expect("entry name").to_string_lossy();
        assert!(
            SNAPSHOT_COPY_FILE_NAMES.contains(&name.as_ref()),
            "copy set stays inside the single allowlist"
        );
    }
    assert!(
        entries.iter().all(|entry| entry != &cap_path),
        "capabilities file is never in the copy set"
    );
    assert!(is_snapshot_excluded_name(CAPABILITIES_FILE_NAME));
    assert!(is_snapshot_excluded_name(
        "llm-capabilities.json.tmp.0123456789abcdef"
    ));
    assert!(is_snapshot_excluded_name("caduceus_env_run.env"));
    assert!(is_snapshot_excluded_name("capture"));
    assert!(is_snapshot_excluded_name("oci-runs"));
    assert_eq!(
        SNAPSHOT_COPY_FILE_NAMES,
        ["config.yaml", "state.db", "state.db-wal"],
        "single documented copy list"
    );

    // Docs-contract half: the recovery doc's snapshot copy-set
    // sentence and exclude list name the same set.
    let doc_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/recovery.md");
    let doc = std::fs::read_to_string(&doc_path).expect("recovery doc readable");
    let normalized = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        normalized.contains("snapshot copy set = config + `state.db`(+WAL) only"),
        "recovery doc names the same copy set"
    );
    assert!(
        normalized.contains("exclude list incl. capabilities/env/capture artefacts"),
        "recovery doc names the same exclude classes"
    );
}

// ---------------------------------------------------------------------
// S-15 orphan temp recovery by temp-suffix shape (B1)
// ---------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn s15_orphan_hex_temp_recovered_ulid_shape_left() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cap_path = capabilities_path(dir.path());
    let mut file = CapabilitiesFile::empty();
    file.rows
        .insert(row_key(ORIGIN, MODEL, "nokey"), tick_row(1, 1, T1));
    save_capabilities(&cap_path, &file).expect("seed live file");

    let hex_orphan = dir
        .path()
        .join(format!("{CAPABILITIES_FILE_NAME}.tmp.0123456789abcdef"));
    let ulid_orphan = dir.path().join(format!(
        "{CAPABILITIES_FILE_NAME}.tmp.01ARZ3NDEKTSV4RRFFQ69G5FAV"
    ));
    std::fs::write(&hex_orphan, b"orphan").expect("plant hex orphan");
    std::fs::write(&ulid_orphan, b"orphan").expect("plant ulid orphan");

    let removed = recover_temp_artifacts(dir.path()).expect("recovery runs");
    assert_eq!(removed, 1, "exactly the hex-shaped orphan is recovered");
    assert!(!hex_orphan.exists(), "hex16 temp swept");
    assert!(ulid_orphan.exists(), "non-hex suffix is not ours to sweep");
    let loaded = load_capabilities(&cap_path);
    assert_eq!(loaded.file.rows.len(), 1, "live file intact after recovery");
}
