//! Interactive-vs-plain rendering for the CLI's human surfaces,
//! driven through the library's `display` module.
//!
//! `render_human` (status) is library code (`src/daemon/status.rs`)
//! and is called directly here; the review renderers are
//! binary-local (`src/cli/review.rs`) because their row view types
//! are, so their table shares this module's `render_table` — the
//! same function `src/cli/review.rs` calls — and is exercised with
//! review-shaped rows below. The binary's piped (plain-mode) bytes
//! are pinned by the pre-existing subprocess suites (`status_test`,
//! `review_cli_test`) plus `plain_mode_zero_esc_bytes_every_surface`
//! here. (The issue-queue table/detail renderers were deleted with
//! the queue store in P6-3b, #958.)

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::Utc;

use caduceus::daemon::display::{self, DisplayStyle, TableCell};
use caduceus::daemon::status::{
    render_human, render_human_styled, DoctorStatus, LiveWorker, StatusReport,
};
use caduceus::meta::TickOutcome;

const TTY: DisplayStyle = DisplayStyle::INTERACTIVE;
const PLAIN: DisplayStyle = DisplayStyle::PLAIN;

/// A report carrying healthy, failed, and attention review phases
/// and a long recent error.
fn sample_report() -> StatusReport {
    let long_error = "worker supervision failure during result: commit_message exceeds limit of 256 bytes (got 425) — the run was discarded and the entry requeued";
    StatusReport {
        version: "7.11.0".to_string(),
        state_dir: PathBuf::from("/state"),
        last_tick_started: Some(Utc::now()),
        last_tick_finished: Some(Utc::now()),
        last_outcome: Some(TickOutcome::Processed),
        last_http_status: Some(200),
        next_allowed_poll_at: Some(Utc::now()),
        review_phases: BTreeMap::from([
            ("queued".to_string(), 0),
            ("in_progress".to_string(), 1),
            ("done".to_string(), 1),
            ("failed".to_string(), 2),
            ("skipped".to_string(), 0),
            ("needs_attention".to_string(), 1),
        ]),
        recent_errors: vec![long_error.to_string()],
        rate_limit: None,
        live_workers: vec![LiveWorker {
            run_id: "01J8RUN".to_string(),
            issue: "owner/repo#42".to_string(),
            pid: 4242,
            started_at: Utc::now(),
            updated_at: Utc::now(),
            transcript_path: PathBuf::from("/state/runs/01J8RUN.log"),
            freshness: "stale".to_string(),
        }],
        diagnostics: Vec::new(),
        state_corrupt: false,
        readiness: None,
        pool_state: Some("active(1)".to_string()),
        doctor: Some(DoctorStatus {
            verdict: "READY".to_string(),
            generated_at: Utc::now(),
            informational: true,
            failed_checks: Vec::new(),
            disk_classes: Vec::new(),
            processor_log_degraded: false,
        }),
    }
}

/// The review-list table the binary builds, in plain mode.
fn review_rows() -> Vec<Vec<TableCell>> {
    vec![
        vec![
            TableCell::plain("owner/repo#42@aaaaaaaaaaaa"),
            TableCell::status(display::phase_color("done"), "done"),
            TableCell::plain("0"),
            TableCell::plain("1"),
            TableCell::status(display::verdict_color("fail"), "fail"),
            TableCell::plain("published"),
            TableCell::plain("RUN-B"),
        ],
        vec![
            TableCell::plain("owner/repo#43@bbbbbbbbbbbb"),
            TableCell::status(display::phase_color("failed"), "failed"),
            TableCell::plain("3"),
            TableCell::plain("2"),
            TableCell::status(display::verdict_color("pass"), "pass"),
            TableCell::plain("pending"),
            TableCell::plain("-"),
        ],
    ]
}

const REVIEW_HEADERS: [&str; 7] = [
    "key",
    "phase",
    "attempts",
    "generation",
    "verdict",
    "publication",
    "run_id",
];

// ---------------------------------------------------------------------------
// review list (the binary's table, driven through the shared renderer)
// ---------------------------------------------------------------------------

#[test]
fn review_list_plain_bytes_verbatim() {
    let out = display::render_table(PLAIN, 80, &REVIEW_HEADERS, &review_rows());
    assert_eq!(
        out,
        "key\tphase\tattempts\tgeneration\tverdict\tpublication\trun_id\n\
         owner/repo#42@aaaaaaaaaaaa\tdone\t0\t1\tfail\tpublished\tRUN-B\n\
         owner/repo#43@bbbbbbbbbbbb\tfailed\t3\t2\tpass\tpending\t-\n"
    );
}

#[test]
fn review_list_interactive_colors_verdicts() {
    let out = display::render_table(TTY, 200, &REVIEW_HEADERS, &review_rows());
    assert!(!out.contains('\t'), "interactive table kept tabs: {out}");
    assert!(out.contains("\x1b[31mfail"), "fail verdict not red: {out}");
    assert!(
        out.contains("\x1b[32mpass"),
        "pass verdict not green: {out}"
    );
    // The verdict cell keeps its text; only SGR wraps it.
    assert!(out.contains("fail"));
    assert!(out.contains("pass"));
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

#[test]
fn status_render_interactive_colors_phase_counts() {
    let report = sample_report();
    let out = render_human_styled(&report, None, TTY, 200);
    assert!(
        out.contains("  review phases:\n"),
        "phase header changed: {out}"
    );
    // Headers stay uncoloured; only the counts are painted.
    assert!(!out.contains("\x1b[32mreview phases"));
    assert!(
        out.contains("\x1b[32m1\x1b[0m"),
        "done count not green: {out}"
    );
    assert!(
        out.contains("\x1b[31m2\x1b[0m"),
        "failed count not red: {out}"
    );
    assert!(
        out.contains("\x1b[33m1\x1b[0m"),
        "needs_attention count not yellow: {out}"
    );
    // Every plain label survives verbatim (glyph prefixes aside).
    let stripped = strip_sgr(&out);
    for label in [
        "caduceus status",
        "  state dir: /state",
        "  review phases:",
        "    queued: 0",
        "  live workers: 1",
        "  recent errors:",
    ] {
        assert!(stripped.contains(label), "missing {label:?} in\n{stripped}");
    }
    // Status-bearing phase rows carry a glyph prefix in interactive mode.
    assert!(
        stripped.contains("✓ done: 1"),
        "missing glyph row:\n{stripped}"
    );
    assert!(
        stripped.contains("✗ failed: 2"),
        "missing glyph row:\n{stripped}"
    );
    assert!(
        stripped.contains("! needs_attention: 1"),
        "missing glyph row:\n{stripped}"
    );
}

#[test]
fn status_render_interactive_wraps_long_error() {
    let report = sample_report();
    let out = render_human_styled(&report, None, TTY, 60);
    let mut wrapped_lines = 0;
    for line in out.lines() {
        assert!(
            display::visible_len(line) <= 60,
            "line over the 60-column budget ({}): {line:?}",
            display::visible_len(line)
        );
        if line.trim_start().starts_with('/') || line.contains("requeued") {
            wrapped_lines += 1;
        }
    }
    assert!(wrapped_lines > 0, "nothing wrapped at width 60:\n{out}");
    // Nothing was truncated: the error text survives in full.
    let stripped = strip_sgr(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(stripped.contains("the run was discarded and the entry requeued"));
}

#[test]
fn plain_mode_zero_esc_bytes_every_surface() {
    let report = sample_report();
    let surfaces = [
        render_human_styled(&report, None, PLAIN, 80),
        render_human(&report, None),
        display::render_table(PLAIN, 80, &REVIEW_HEADERS, &review_rows()),
    ];
    for surface in surfaces {
        assert!(
            !surface.contains('\x1b'),
            "plain surface emitted SGR: {surface}"
        );
        for glyph in ["✓", "✗"] {
            assert!(
                !surface.contains(glyph),
                "plain surface emitted the {glyph} glyph: {surface}"
            );
        }
        // ... and no plain surface wraps: every line is the logical line.
        assert!(surface.contains('\n'));
    }
}

#[test]
fn status_plain_styled_matches_render_human() {
    // `render_human` resolves the style from stdout (a pipe under the
    // harness), so it must equal the explicit plain rendering byte for
    // byte — the plain-mode contract for the status surface.
    let report = sample_report();
    assert_eq!(
        render_human(&report, None),
        render_human_styled(&report, None, PLAIN, 80)
    );
}

#[test]
fn status_interactive_keeps_ops_skill_labels() {
    // The caduceus-daemon-ops skill greps these labels from the human
    // output; interactive mode must not rename or re-shape any of them.
    let report = sample_report();
    let stripped = strip_sgr(&render_human_styled(&report, None, TTY, 120));
    for label in ["review phases:", "queued:", "live workers:"] {
        assert!(stripped.contains(label), "missing {label:?} in\n{stripped}");
    }
    // And the plain rendering (what the ops skill actually greps) is
    // unaffected by the new code path.
    let plain = render_human_styled(&report, None, PLAIN, 80);
    for label in ["review phases:", "queued:", "live workers:"] {
        assert!(plain.contains(label), "missing {label:?} in\n{plain}");
    }
}

/// Drop SGR sequences so a coloured line can be compared with its plain
/// text.
fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut iter = text.chars().peekable();
    while let Some(ch) = iter.next() {
        if ch == '\x1b' && iter.peek() == Some(&'[') {
            for next in iter.by_ref() {
                if next == 'm' {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}
