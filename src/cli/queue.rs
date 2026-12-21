//! `caduceus queue` handlers: `show` (default), `reset`, `reprocess`, `remove`.

use std::path::Path;

use caduceus::config::Config;
use caduceus::daemon::display;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::issue::IssueKey;
use caduceus::queue::{display_digest, Phase, QueueEntry, QueueState, RemoveOutcome, StateStore};
use caduceus::DaemonLock;

/// Schema version of the `queue` JSON envelope emitted by
/// `queue show`, `queue reset --json`, and `queue remove --json`.
/// Bumped when the envelope shape changes so consumers can detect
/// the version. Distinct from `STATUS_SCHEMA_VERSION` — the queue
/// and status schemas version independently.
const QUEUE_SCHEMA_VERSION: &str = "queue/1.0";

/// `caduceus queue reset <owner/repo#number>` — the early-release
/// recovery operation for a `Failed` or `Skipped` entry.
///
/// The CLI acquires `DaemonLock` and the `state.lock` (so it
/// cannot run concurrently with a tick) and refuses entries
/// with an active claim file. The persisted
/// `FinalizationCheckpoint` is preserved by default; the
/// `--force-finalization-reset` flag drops it and surfaces the
/// branch / PR in a warning so the operator can reconcile
/// manually. The daemon never deletes the remote branch or PR
/// itself.
pub(super) fn run_queue_reset(
    issue: &str,
    dry_run: bool,
    json: bool,
    force_finalization_reset: bool,
) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)?;
    // Honour $CADUCEUS_CONFIG for explicit operator scripts; fall
    // back to the canonical resolution chain otherwise. The cron
    // tick uses `Config::load`, but a CLI reset typically runs
    // from a script that already has the config path in env.
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    if dry_run {
        // Dry-run: read-only. Don't take the daemon lock — we
        // still need to load the state to report what would
        // change, but we never write.
        let store = StateStore::open(&state_dir)?;
        let snap = store.snapshot()?;
        let entry = snap.entry(&key).ok_or_else(|| CaduceusError::Queue {
            context: "reset",
            stderr: format!("no entry for {}", key.display_key()),
        })?;
        let checkpoint = store.finalization_for(&key)?;
        if json {
            print_queue_json(
                &state_dir,
                serde_json::json!({
                    "action": "reset",
                    "dry_run": true,
                    "key": key.display_key(),
                    "cleared_finalization": force_finalization_reset,
                    "dropped_checkpoint": checkpoint,
                }),
            )?;
            return Ok(());
        }
        println!(
            "would reset {} (phase={:?}, attempts={}, last_error={:?}, last_run_id={:?})",
            key.display_key(),
            entry.phase,
            entry.attempts,
            entry.last_error,
            entry.last_run_id
        );
        if let Some(check) = checkpoint.as_ref() {
            println!(
                "  finalization checkpoint (would {}): branch={:?}, run_id={:?}, stage={:?}, pr_url={:?}",
                if force_finalization_reset { "drop" } else { "preserve" },
                check.branch_name,
                check.run_id,
                check.stage,
                check.pr_url
            );
        }
        return Ok(());
    }
    // Live path: take the daemon lock first so a concurrent tick
    // can't run while we're mutating state. Then take the
    // state.lock (acquired inside `StateStore::reset_entry`).
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to reset",
                state_dir.display()
            );
            return Err(CaduceusError::Queue {
                context: "reset",
                stderr: "another tick is in progress; refusing to reset".to_string(),
            });
        }
    };
    let store = StateStore::open(&state_dir)?;
    let outcome = store.reset_entry(&key, force_finalization_reset)?;
    if json {
        print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        return Ok(());
    }
    println!("reset {} to Queued", key.display_key());
    if let Some(check) = outcome.dropped_checkpoint.as_ref() {
        eprintln!(
            "warning: dropped finalization checkpoint branch={:?} run_id={:?} stage={:?} pr_url={:?} pr_number={:?} commit_oid={:?}",
            check.branch_name,
            check.run_id,
            check.stage,
            check.pr_url,
            check.pr_number,
            check.commit_oid
        );
        eprintln!(
            "warning: the remote branch and PR were NOT deleted; reconcile manually if appropriate"
        );
    }
    Ok(())
}

/// `caduceus queue show [<issue>] [--json]` — read-only inspection
/// of the queue. The list form renders every entry as a table in
/// `BTreeMap` (lexical) order; the detail form renders one entry
/// including its finalization checkpoint. Both forms support
/// `--json` with the versioned queue envelope. `show` never takes
/// the daemon lock and never writes state.
pub(super) fn run_queue_show(issue: Option<&str>, json: bool) -> CaduceusResult<()> {
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    let store = StateStore::open(&state_dir)?;
    let snap = store.snapshot()?;
    match issue {
        None => {
            if json {
                let entries: Vec<&QueueEntry> = snap.entries.values().collect();
                print_queue_json(&state_dir, serde_json::json!({ "entries": entries }))?;
            } else {
                println!("{}", render_queue_table(&snap));
            }
        }
        Some(issue_text) => {
            let key = IssueKey::parse(issue_text)?;
            match snap.entry(&key) {
                Some(entry) => {
                    if json {
                        print_queue_json(&state_dir, serde_json::to_value(entry)?)?;
                    } else {
                        println!("{}", render_entry_detail(entry));
                    }
                }
                None => {
                    let err = CaduceusError::Queue {
                        context: "show",
                        stderr: format!("no entry for {}", key.display_key()),
                    };
                    if json {
                        print_queue_json_with_diagnostic(
                            &state_dir,
                            serde_json::Value::Null,
                            Some("no_entry"),
                        )?;
                    }
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

/// `caduceus queue remove <issue> [--dry-run] [--force] [--json]` —
/// drop a queue entry entirely. Only the queue entry is removed:
/// the worktree, claim file, remote branch, and PR are left for the
/// reaper / `worktree-gc` and are never touched. `--force` relaxes
/// the phase guard only; an active claim file is always refused.
/// The live path takes the daemon lock so a concurrent tick cannot
/// run while state is mutated; the dry-run path is read-only and
/// never takes the lock.
pub(super) fn run_queue_remove(
    issue: &str,
    dry_run: bool,
    force: bool,
    json: bool,
) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)
        .map_err(|e| CaduceusError::Config(format!("invalid issue key: {e}")))?;
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    if dry_run {
        // Dry-run: read-only. Don't take the daemon lock — we
        // still need to load the state to report what would
        // change, but we never write.
        let store = StateStore::open(&state_dir)?;
        let snap = store.snapshot()?;
        let entry = snap.entry(&key).ok_or_else(|| CaduceusError::Queue {
            context: "remove",
            stderr: format!("no entry for {}", key.display_key()),
        })?;
        // Mirror the live guards so a dry-run surfaces the same
        // refusal the operator would hit on the real remove.
        if !force {
            match entry.phase {
                Phase::InProgress | Phase::AwaitingReview | Phase::Done => {
                    return Err(CaduceusError::Queue {
                        context: "remove",
                        stderr: format!(
                            "refusing to remove entry {}: phase is {:?}; use --force to override",
                            key.display_key(),
                            entry.phase
                        ),
                    });
                }
                _ => {}
            }
        }
        let digest = display_digest(&key.display_key());
        let claim_path = store.claims_dir().join(format!("{digest}.claim"));
        if claim_path.is_file() {
            return Err(CaduceusError::Queue {
                context: "remove",
                stderr: format!(
                    "refusing to remove entry {}: active claim file exists",
                    key.display_key()
                ),
            });
        }
        let outcome = RemoveOutcome {
            key: key.display_key(),
            phase: entry.phase.as_str().to_string(),
            dropped_checkpoint: entry.finalization.clone(),
        };
        if json {
            print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        } else {
            println!("would remove {} (phase={})", outcome.key, outcome.phase);
            if outcome.dropped_checkpoint.is_some() {
                println!("  finalization checkpoint would be dropped");
            }
        }
        return Ok(());
    }
    // Live path: take the daemon lock first so a concurrent tick
    // can't run while we're mutating state. Then take the
    // state.lock (acquired inside `StateStore::remove_entry`).
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to remove",
                state_dir.display()
            );
            return Err(CaduceusError::Queue {
                context: "remove",
                stderr: "another tick is in progress; refusing to remove".to_string(),
            });
        }
    };
    let store = StateStore::open(&state_dir)?;
    let outcome = store.remove_entry(&key, force)?;
    if json {
        print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        return Ok(());
    }
    println!("removed {}", outcome.key);
    if let Some(check) = outcome.dropped_checkpoint.as_ref() {
        eprintln!(
            "warning: dropped finalization checkpoint branch={:?} run_id={:?} stage={:?} pr_url={:?} pr_number={:?} commit_oid={:?}",
            check.branch_name,
            check.run_id,
            check.stage,
            check.pr_url,
            check.pr_number,
            check.commit_oid
        );
        eprintln!(
            "warning: the remote branch and PR were NOT deleted; reconcile manually if appropriate"
        );
    }
    Ok(())
}

/// Resolve the queue CLI config through `$CADUCEUS_CONFIG` first,
/// then the canonical chain — the same resolution every queue
/// subcommand uses (single CLI seam: [`Config::load_for_cli`]).
pub(crate) fn resolve_queue_config() -> CaduceusResult<Config> {
    Config::load_for_cli()
}

/// Print a versioned `queue/1.0` JSON envelope to stdout.
fn print_queue_json(state_dir: &Path, payload: serde_json::Value) -> CaduceusResult<()> {
    print_queue_json_with_diagnostic(state_dir, payload, None)
}

/// Print a versioned `queue/1.0` JSON envelope with an optional
/// top-level `diagnostic` string, mirroring the `status --json`
/// envelope convention.
fn print_queue_json_with_diagnostic(
    state_dir: &Path,
    payload: serde_json::Value,
    diagnostic: Option<&str>,
) -> CaduceusResult<()> {
    let envelope = serde_json::json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "schema": QUEUE_SCHEMA_VERSION,
        "state_dir": state_dir.display().to_string(),
        "diagnostic": diagnostic,
        "payload": payload,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&envelope).map_err(|err| {
            CaduceusError::Other(format!("serialise queue JSON envelope: {err}"))
        })?
    );
    Ok(())
}

/// Render the human list table for `queue show`. Columns: key,
/// phase, ticket type, attempts, generation, and age (seconds since
/// `updated_at`). Entries iterate in `BTreeMap` lexical order.
///
/// The rendering policy lives in [`caduceus::daemon::display`]: plain
/// mode (piped / CI / `NO_COLOR` / `TERM=dumb`) reproduces the
/// tab-separated legacy bytes verbatim; interactive mode aligns the
/// columns and colours the phase cells.
fn render_queue_table(state: &QueueState) -> String {
    display::render_queue_table(state, display::detect_style(), display::terminal_width())
}

/// Render the human detail view for `queue show <key>`, including
/// the finalization checkpoint (branch, run id, stage, PR).
fn render_entry_detail(entry: &QueueEntry) -> String {
    display::render_queue_entry_detail(entry, display::detect_style(), display::terminal_width())
}

/// `caduceus queue reprocess <issue> [--dry-run] [--json]` — create a
/// new generation for the issue, incrementing its generation counter
/// and moving it back to `Queued` if it was in a terminal phase.
///
/// `--json` emits the same versioned `queue/1.0` envelope as
/// reset/remove/show, with an `action: "reprocess"` payload carrying
/// the previous and new generation.
pub(super) fn run_queue_reprocess(issue: &str, dry_run: bool, json: bool) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)
        .map_err(|e| CaduceusError::Config(format!("invalid issue key: {e}")))?;
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    let store = StateStore::open(&state_dir)?;
    let snap = store.snapshot()?;
    let previous_generation = snap
        .entry(&key)
        .ok_or_else(|| CaduceusError::Queue {
            context: "reprocess",
            stderr: format!("entry {} not found in queue", key.display_key()),
        })?
        .generation;

    if dry_run {
        if json {
            print_queue_json(
                &state_dir,
                serde_json::json!({
                    "action": "reprocess",
                    "dry_run": true,
                    "key": key.display_key(),
                    "previous_generation": previous_generation,
                    "new_generation": previous_generation.saturating_add(1),
                }),
            )?;
            return Ok(());
        }
        println!(
            "reprocess {}: current generation={}, would set generation={}",
            key.display_key(),
            previous_generation,
            previous_generation.saturating_add(1),
        );
        return Ok(());
    }

    store.reprocess_entry(&key)?;
    // Re-read the persisted entry so the report carries the generation
    // the store actually wrote rather than a locally computed guess.
    let persisted = store.snapshot()?;
    let new_generation = persisted
        .entry(&key)
        .map(|entry| entry.generation)
        .unwrap_or_else(|| previous_generation.saturating_add(1));
    if json {
        print_queue_json(
            &state_dir,
            serde_json::json!({
                "action": "reprocess",
                "dry_run": false,
                "key": key.display_key(),
                "previous_generation": previous_generation,
                "new_generation": new_generation,
            }),
        )?;
        return Ok(());
    }
    println!(
        "reprocessed {}: new generation={}",
        key.display_key(),
        new_generation,
    );
    Ok(())
}
