//! `caduceus migrate-state` handlers (legacy import, SQLite migration, vacuums).

use caduceus::config::{Config, RawEnv};
use caduceus::error::CaduceusResult;

/// `caduceus migrate-state --to-sqlite [--dry-run]` —
/// migrate the current JSON state to the SQLite store.
pub(super) fn run_migrate_state_to_sqlite(dry_run: bool) -> CaduceusResult<()> {
    let cfg_path = resolve_config_path_for_write();
    let config = match cfg_path.as_ref() {
        Some(path) => Config::load_from_captured(path, &RawEnv::from_process_env())?,
        None => Config::load()?,
    };
    let state_dir = config.state_dir.clone();
    let report = caduceus::migrate_to_sqlite::migrate_to_sqlite(
        &state_dir,
        dry_run,
        caduceus::migrate_to_sqlite::LockPolicy::Acquire,
        cfg_path.as_deref(),
    )?;
    match &report.outcome {
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::Migrated {
            entries,
            review,
            skipped_review_tables,
        } => {
            println!(
                "caduceus migrate-state: migrated {entries} issue entries and review rows \
                 (queue={}, state={}, history={}, ci_rejections={}) to SQLite (backend: sqlite)",
                review.queue, review.state, review.history, review.ci_rejections
            );
            if !skipped_review_tables.is_empty() {
                println!(
                    "caduceus migrate-state: skipped non-empty review tables: {}",
                    skipped_review_tables.join(", ")
                );
            }
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::DryRun {
            would_migrate,
            review,
        } => {
            println!(
                "caduceus migrate-state: dry-run; would migrate {would_migrate} issue entries \
                 and review rows (queue={}, state={}, history={}, ci_rejections={}) \
                 (backend would be: sqlite)",
                review.queue, review.state, review.history, review.ci_rejections
            );
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::AlreadyCurrent => {
            println!("caduceus migrate-state: already current; backend: json");
        }
    }
    Ok(())
}

/// `caduceus migrate-state --rebuild-incremental-vacuum [--dry-run]` —
/// retrofit `auto_vacuum=INCREMENTAL` onto the SQLite store via a
/// verified `VACUUM INTO` rebuild. Refuses while another process
/// holds the daemon lock.
pub(super) fn run_migrate_state_rebuild_vacuum(dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let report =
        caduceus::migrate_to_sqlite::rebuild_incremental_vacuum(&config.state_dir, dry_run)?;
    match &report.outcome {
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::Rebuilt {
            rows_verified,
            bytes_before,
            bytes_after,
            backup_path,
        } => {
            println!(
                "caduceus migrate-state: rebuilt SQLite store with auto_vacuum=INCREMENTAL \
                 ({rows_verified} rows verified, {bytes_before} -> {bytes_after} bytes); \
                 prior database preserved at {}",
                backup_path.display()
            );
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::AlreadyIncremental { bytes } => {
            println!(
                "caduceus migrate-state: SQLite store already uses auto_vacuum=INCREMENTAL \
                 ({bytes} bytes); nothing to rebuild"
            );
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::DryRun { auto_vacuum_mode } => {
            println!(
                "caduceus migrate-state: dry-run; SQLite store auto_vacuum={auto_vacuum_mode} \
                 (rebuild would set INCREMENTAL)"
            );
        }
    }
    Ok(())
}

/// `caduceus migrate-state --full-vacuum [--dry-run]` — reclaim the
/// whole freelist now. Refuses while another process holds the
/// daemon lock.
pub(super) fn run_migrate_state_full_vacuum(dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let report = caduceus::migrate_to_sqlite::full_vacuum(&config.state_dir, dry_run)?;
    if report.dry_run {
        println!(
            "caduceus migrate-state: dry-run; SQLite store is {} bytes with {} freelist pages",
            report.bytes_before, report.freelist_pages_before
        );
    } else {
        println!(
            "caduceus migrate-state: full VACUUM complete ({} -> {} bytes, freelist {} -> {} pages)",
            report.bytes_before,
            report.bytes_after,
            report.freelist_pages_before,
            report.freelist_pages_after
        );
    }
    Ok(())
}

/// Best-effort resolution of the config file path so the migration
/// command can write `state_backend` back to the same file the daemon
/// loads from. Returns `None` when no canonical path is known (the
/// migration still succeeds, but the config is left untouched).
fn resolve_config_path_for_write() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("CADUCEUS_CONFIG") {
        return Some(std::path::PathBuf::from(path));
    }
    if let Some(hermes_home) = std::env::var_os("HERMES_HOME") {
        return Some(std::path::PathBuf::from(hermes_home).join("config.yaml"));
    }
    if let Ok(home) = std::env::var("HOME") {
        return Some(std::path::PathBuf::from(home).join(".config/caduceus/config.yaml"));
    }
    None
}

/// `caduceus migrate-state --from <path> [--dry-run]` —
/// import a legacy v0 state file into the current schema
/// under `<state_dir>/state.json`. The import path is
/// idempotent: a second invocation with the same input
/// against an unchanged live state is a no-op. See
/// "The migrate-state Subcommand" in
/// https://github.com/jrpbuilds/caduceus/wiki/State-Recovery for
/// the rollout, rollback, and recovery procedures.
pub(super) fn run_migrate_state(from: &std::path::Path, dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let state_dir = config.state_dir.clone();
    let report = caduceus::migrate::run(from, &state_dir, dry_run)?;
    match &report.outcome {
        caduceus::migrate::MigrationOutcome::Imported { migrated, skipped } => {
            println!("caduceus migrate-state: imported {migrated} entries, skipped {skipped}");
        }
        caduceus::migrate::MigrationOutcome::DryRun {
            would_migrate,
            would_skip,
        } => {
            println!(
                "caduceus migrate-state: dry-run; would import {would_migrate}, would skip {would_skip}"
            );
        }
        caduceus::migrate::MigrationOutcome::AlreadyCurrent => {
            println!("caduceus migrate-state: already current; no changes");
        }
    }
    Ok(())
}
