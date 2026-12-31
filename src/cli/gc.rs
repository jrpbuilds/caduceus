//! `caduceus worktree-gc` handler.

use caduceus::config::Config;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::ui::sanitize::neutralize_controls;
use caduceus::ui::{layout, Glyphs, LayoutMode, TermCaps, Theme};
use caduceus::DaemonLock;

/// `caduceus worktree-gc [--older-than-days N] [--dry-run]` —
/// the early-release maintenance entry point that sweeps stale
/// worktrees across every repository in
/// `config.watched_repos`.
///
/// The action is a thin wrapper around
/// [`caduceus::worktree::gc`]; it owns config loading, the
/// `DaemonLock` (so a tick is not concurrent with the sweep),
/// and the report rendering.
pub(super) fn run_worktree_gc(
    older_than_days: Option<u64>,
    dry_run: bool,
    caps: TermCaps,
) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let out_caps = caps.stdout;
    let theme = Theme::for_stream(out_caps);
    let glyphs = Glyphs::for_stream(out_caps);
    if config.worktree_gc_disabled {
        if out_caps.layout == LayoutMode::Rich {
            println!(
                "{}",
                theme.paint(
                    theme.neutral,
                    "skipped worktree-gc (worktree_gc_disabled is true)"
                )
            );
        } else {
            println!("caduceus worktree-gc: skipped (worktree_gc_disabled is true)");
        }
        return Ok(());
    }
    let older_than_days = older_than_days.unwrap_or(config.worktree_gc_older_than_days);
    if older_than_days == 0 {
        return Err(CaduceusError::Config(
            "older_than_days must be > 0".to_string(),
        ));
    }
    if !caduceus::config::worktree_gc_days_supported(older_than_days) {
        return Err(CaduceusError::Config(
            "older_than_days is outside the supported range".to_string(),
        ));
    }
    let state_dir = config.state_dir.clone();
    // The GC may legitimately take seconds when many
    // worktrees are present; the daemon lock is non-blocking
    // so a concurrent tick wins the race. We log a clear
    // error so the operator can re-run later.
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to GC",
                neutralize_controls(&state_dir.display().to_string())
            );
            return Err(CaduceusError::Worktree {
                context: "gc",
                stderr: "another tick is in progress; refusing to GC".to_string(),
            });
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Worktree {
            context: "gc",
            stderr: format!("build tokio runtime: {err}"),
        })?;
    let removed = rt.block_on(caduceus::worktree::gc(&config, older_than_days, dry_run))?;
    let review_removed = {
        let runner = caduceus::worktree::GitRunner::new(&config);
        rt.block_on(caduceus::repo::review_worktree::gc_review_worktrees(
            &config,
            &runner,
            older_than_days,
            dry_run,
        ))?
    };
    if dry_run {
        if out_caps.layout == LayoutMode::Rich {
            print!(
                "{}",
                layout::dry_run_callout(
                    "caduceus worktree-gc",
                    &["0 worktrees removed (use without --dry-run to apply)".to_string()],
                    out_caps,
                    &theme,
                )
            );
        } else {
            println!("caduceus worktree-gc: dry-run complete; 0 worktrees removed (use without --dry-run to apply)");
        }
    } else if out_caps.layout == LayoutMode::Rich {
        println!(
            "{} removed {removed} worktree(s) and {review_removed} review worktree(s)",
            theme.paint(theme.ok, glyphs.ok)
        );
    } else {
        println!(
            "caduceus worktree-gc: removed {removed} worktree(s) and {review_removed} review worktree(s)"
        );
    }
    Ok(())
}
