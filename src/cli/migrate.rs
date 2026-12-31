//! `caduceus migrate-state` handlers (legacy import, SQLite migration, vacuums).

use caduceus::config::{Config, RawEnv};
use caduceus::error::CaduceusResult;
use caduceus::ui::format::format_bytes_iec;
use caduceus::ui::sanitize::neutralize_controls;
use caduceus::ui::{layout, Glyphs, LayoutMode, TermCaps, Theme};

/// `caduceus migrate-state --to-sqlite [--dry-run]` —
/// migrate the current JSON state to the SQLite store.
pub(super) fn run_migrate_state_to_sqlite(dry_run: bool, caps: TermCaps) -> CaduceusResult<()> {
    let out_caps = caps.stdout;
    let theme = Theme::for_stream(out_caps);
    let glyphs = Glyphs::for_stream(out_caps);
    let cfg_path = resolve_config_path_for_write();
    let config = match cfg_path.as_ref() {
        Some(path) => Config::load_from_captured(path, &RawEnv::from_process_env())?,
        None => Config::load_for_cli()?,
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
            review,
            skipped_review_tables,
        } => {
            if out_caps.layout == LayoutMode::Rich {
                println!(
                    "{} migrated review rows (queue={}, state={}, history={}, ci_rejections={}) {} sqlite",
                    theme.paint(theme.ok, glyphs.ok),
                    review.queue,
                    review.state,
                    review.history,
                    review.ci_rejections,
                    glyphs.arrow
                );
                if !skipped_review_tables.is_empty() {
                    println!(
                        "  {} skipped non-empty review tables: {}",
                        theme.paint(theme.warn, glyphs.warn),
                        neutralize_controls(&skipped_review_tables.join(", "))
                    );
                }
            } else {
                println!(
                    "caduceus migrate-state: migrated review rows \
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
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::DryRun { review } => {
            if out_caps.layout == LayoutMode::Rich {
                print!(
                    "{}",
                    layout::dry_run_callout(
                        "caduceus migrate-state --to-sqlite",
                        &[format!(
                            "would migrate review rows (queue={}, state={}, history={}, ci_rejections={}) {} sqlite",
                            review.queue,
                            review.state,
                            review.history,
                            review.ci_rejections,
                            glyphs.arrow
                        )],
                        out_caps,
                        &theme,
                    )
                );
            } else {
                println!(
                    "caduceus migrate-state: dry-run; would migrate review rows \
                     (queue={}, state={}, history={}, ci_rejections={}) \
                     (backend would be: sqlite)",
                    review.queue, review.state, review.history, review.ci_rejections
                );
            }
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::AlreadyCurrent => {
            if out_caps.layout == LayoutMode::Rich {
                println!(
                    "{} already current (backend: json)",
                    theme.paint(theme.ok, glyphs.ok)
                );
            } else {
                println!("caduceus migrate-state: already current; backend: json");
            }
        }
    }
    Ok(())
}

/// `caduceus migrate-state --rebuild-incremental-vacuum [--dry-run]` —
/// retrofit `auto_vacuum=INCREMENTAL` onto the SQLite store via a
/// verified `VACUUM INTO` rebuild. Refuses while another process
/// holds the daemon lock.
pub(super) fn run_migrate_state_rebuild_vacuum(
    dry_run: bool,
    caps: TermCaps,
) -> CaduceusResult<()> {
    let out_caps = caps.stdout;
    let theme = Theme::for_stream(out_caps);
    let glyphs = Glyphs::for_stream(out_caps);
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
            if out_caps.layout == LayoutMode::Rich {
                let safe_backup = neutralize_controls(&backup_path.display().to_string());
                println!(
                    "{} rebuilt SQLite store with auto_vacuum=INCREMENTAL ({rows_verified} rows verified, {} {} {})",
                    theme.paint(theme.ok, glyphs.ok),
                    format_bytes_iec(*bytes_before),
                    glyphs.arrow,
                    format_bytes_iec(*bytes_after)
                );
                println!(
                    "  {} backup {safe_backup}",
                    theme.paint(theme.neutral, glyphs.branch)
                );
            } else {
                println!(
                    "caduceus migrate-state: rebuilt SQLite store with auto_vacuum=INCREMENTAL \
                     ({rows_verified} rows verified, {bytes_before} -> {bytes_after} bytes); \
                     prior database preserved at {}",
                    backup_path.display()
                );
            }
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::AlreadyIncremental { bytes } => {
            if out_caps.layout == LayoutMode::Rich {
                println!(
                    "{} SQLite store already uses auto_vacuum=INCREMENTAL ({})",
                    theme.paint(theme.ok, glyphs.ok),
                    format_bytes_iec(*bytes)
                );
            } else {
                println!(
                    "caduceus migrate-state: SQLite store already uses auto_vacuum=INCREMENTAL \
                     ({bytes} bytes); nothing to rebuild"
                );
            }
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::DryRun { auto_vacuum_mode } => {
            if out_caps.layout == LayoutMode::Rich {
                print!(
                    "{}",
                    layout::dry_run_callout(
                        "caduceus migrate-state --rebuild-incremental-vacuum",
                        &[format!(
                            "auto_vacuum={auto_vacuum_mode} {} INCREMENTAL",
                            glyphs.arrow
                        )],
                        out_caps,
                        &theme,
                    )
                );
            } else {
                println!(
                    "caduceus migrate-state: dry-run; SQLite store auto_vacuum={auto_vacuum_mode} \
                     (rebuild would set INCREMENTAL)"
                );
            }
        }
    }
    Ok(())
}

/// `caduceus migrate-state --full-vacuum [--dry-run]` — reclaim the
/// whole freelist now. Refuses while another process holds the
/// daemon lock.
pub(super) fn run_migrate_state_full_vacuum(dry_run: bool, caps: TermCaps) -> CaduceusResult<()> {
    let out_caps = caps.stdout;
    let theme = Theme::for_stream(out_caps);
    let glyphs = Glyphs::for_stream(out_caps);
    let config = Config::load_for_cli()?;
    let report = caduceus::migrate_to_sqlite::full_vacuum(&config.state_dir, dry_run)?;
    if report.dry_run {
        if out_caps.layout == LayoutMode::Rich {
            print!(
                "{}",
                layout::dry_run_callout(
                    "caduceus migrate-state --full-vacuum",
                    &[format!(
                        "SQLite store {} with {} freelist pages",
                        format_bytes_iec(report.bytes_before),
                        report.freelist_pages_before
                    )],
                    out_caps,
                    &theme,
                )
            );
        } else {
            println!(
                "caduceus migrate-state: dry-run; SQLite store is {} bytes with {} freelist pages",
                report.bytes_before, report.freelist_pages_before
            );
        }
    } else if out_caps.layout == LayoutMode::Rich {
        println!(
            "{} full VACUUM complete ({} {} {}, freelist {} {} {} pages)",
            theme.paint(theme.ok, glyphs.ok),
            format_bytes_iec(report.bytes_before),
            glyphs.arrow,
            format_bytes_iec(report.bytes_after),
            report.freelist_pages_before,
            glyphs.arrow,
            report.freelist_pages_after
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
    if let Ok(home) = std::env::var("HOME") {
        return Some(std::path::PathBuf::from(home).join(".config/caduceus/config.yaml"));
    }
    None
}
