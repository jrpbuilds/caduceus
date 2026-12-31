//! Unit tests for `caduceus::ui` capability resolution, sanitization, width
//! measurement, formatting, error rendering, log formatting, doctor/probe Rich
//! vs Plain rendering, and tick argv detection.

use std::path::Path;

use chrono::{TimeZone, Utc};

use caduceus::error::CaduceusError;
use caduceus::llm::capabilities::{
    AutoToolsVerdict, ParallelToolsVerdict, StructuredVerdicts, ThinkingClass, TierVerdict,
    ToolsVerdicts, UsageShape,
};
use caduceus::llm::probe::{ModelProbeReport, ProbeReport};
use caduceus::readiness::{
    assemble_report, render_human, render_human_with_caps, CheckId, CheckResult, CheckStatus,
    ReadinessVerdict,
};
use caduceus::ui::caps::{
    color_choice_from_args, is_tick_invocation_args, ColorChoice, EnvSnapshot, LayoutMode,
    StreamCaps,
};
use caduceus::ui::error::render_error;
use caduceus::ui::format::{
    format_bytes_iec, format_file_link, format_hyperlink, format_relative_time,
    format_time_with_age, github_pr_url,
};
use caduceus::ui::logs::{format_log_line, is_multi_day, render_log_footer, render_log_header};
use caduceus::ui::measure::{strip_ansi, visible_width};
use caduceus::ui::sanitize::{neutralize_controls, sanitize_osc8_url};
use caduceus::ui::{Glyphs, Theme};

fn utf8_env() -> EnvSnapshot<'static> {
    EnvSnapshot {
        term: Some("xterm-256color"),
        lang: Some("en_US.UTF-8"),
        ..EnvSnapshot::default()
    }
}

#[test]
fn caps_precedence_matrix() {
    // Default TTY: rich + color + unicode + hyperlinks + file_links.
    let tty = StreamCaps::resolve(true, ColorChoice::Auto, 120, utf8_env());
    assert!(tty.color);
    assert!(tty.unicode);
    assert!(tty.hyperlinks);
    assert!(tty.file_links);
    assert_eq!(tty.layout, LayoutMode::Rich);
    assert_eq!(tty.width, 120);

    // NO_COLOR=1 on a real TTY keeps Rich layout with zero color/hyperlinks.
    let no_color = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        100,
        EnvSnapshot {
            no_color: Some("1"),
            clicolor_force: Some("1"),
            ..utf8_env()
        },
    );
    assert!(!no_color.color);
    assert!(!no_color.hyperlinks);
    assert!(!no_color.file_links);
    assert!(no_color.unicode);
    assert_eq!(no_color.layout, LayoutMode::Rich);

    // NO_COLOR="" is treated as unset per no-color.org.
    let empty_no_color = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            no_color: Some(""),
            ..utf8_env()
        },
    );
    assert!(empty_no_color.color);
    assert!(empty_no_color.hyperlinks);

    // CLICOLOR_FORCE=1 sets color on piped Auto, but never flips layout to Rich
    // so piped stdout preserves legacy anchors, TSV tables, and `logs | jq`.
    let forced_pipe = StreamCaps::resolve(
        false,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            clicolor_force: Some("1"),
            ..utf8_env()
        },
    );
    assert!(forced_pipe.color);
    assert!(!forced_pipe.hyperlinks);
    assert_eq!(forced_pipe.layout, LayoutMode::Plain);

    // Explicit --color always enables both color and Rich layout when piped.
    let always_pipe = StreamCaps::resolve(false, ColorChoice::Always, 80, utf8_env());
    assert!(always_pipe.color);
    assert_eq!(always_pipe.layout, LayoutMode::Rich);

    let forced_zero = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            clicolor_force: Some("0"),
            ..utf8_env()
        },
    );
    assert!(forced_zero.color);

    // CLICOLOR=0 disables color on TTY while keeping Rich layout.
    let clicolor_zero = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            clicolor: Some("0"),
            ..utf8_env()
        },
    );
    assert!(!clicolor_zero.color);
    assert_eq!(clicolor_zero.layout, LayoutMode::Rich);

    // TERM=dumb forces Plain, ASCII, no color, no hyperlinks.
    let dumb = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            term: Some("DUMB"),
            clicolor_force: Some("1"),
            ..utf8_env()
        },
    );
    assert!(!dumb.color);
    assert!(!dumb.unicode);
    assert!(!dumb.hyperlinks);
    assert_eq!(dumb.layout, LayoutMode::Plain);

    // Explicit --color always overrides NO_COLOR and CLICOLOR=0.
    let always = StreamCaps::resolve(
        false,
        ColorChoice::Always,
        90,
        EnvSnapshot {
            no_color: Some("1"),
            clicolor: Some("0"),
            ..utf8_env()
        },
    );
    assert!(always.color);
    assert_eq!(always.layout, LayoutMode::Rich);

    // Explicit --color never overrides CLICOLOR_FORCE=1.
    let never = StreamCaps::resolve(
        true,
        ColorChoice::Never,
        90,
        EnvSnapshot {
            clicolor_force: Some("1"),
            ..utf8_env()
        },
    );
    assert!(!never.color);
    assert!(!never.hyperlinks);
    assert_eq!(never.layout, LayoutMode::Rich);

    // Default piped Auto is Plain with no color and no hyperlinks.
    let piped = StreamCaps::resolve(false, ColorChoice::Auto, 0, utf8_env());
    assert!(!piped.color);
    assert!(!piped.hyperlinks);
    assert_eq!(piped.layout, LayoutMode::Plain);
    assert_eq!(piped.width, 80);
}

#[test]
fn unicode_and_ssh_file_link_detection() {
    let c_locale = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            lc_all: Some("C"),
            lang: Some("en_US.UTF-8"),
            ..utf8_env()
        },
    );
    assert!(!c_locale.unicode);
    assert_eq!(Glyphs::for_stream(c_locale).ok, "ok");

    let posix_locale = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            lc_ctype: Some("POSIX"),
            ..utf8_env()
        },
    );
    assert!(!posix_locale.unicode);

    let ssh = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            is_ssh: true,
            ..utf8_env()
        },
    );
    assert!(ssh.hyperlinks);
    assert!(!ssh.file_links);
    assert!(!format_file_link(ssh, Path::new("/tmp/a.log"), "a.log").contains('\x1b'));
}

#[test]
fn theme_uses_only_ansi16_and_zero_esc_when_uncolored() {
    let plain_theme = Theme::for_stream(StreamCaps::plain(80));
    assert!(!plain_theme
        .paint(plain_theme.error, "boom")
        .contains('\x1b'));

    let theme = Theme::for_stream(StreamCaps::rich(80));
    for styled in [
        theme.paint(theme.title, "t"),
        theme.paint(theme.key, "k"),
        theme.paint(theme.ok, "o"),
        theme.paint(theme.warn, "w"),
        theme.paint(theme.error, "e"),
        theme.paint(theme.active, "a"),
        theme.paint(theme.link, "l"),
        theme.paint(theme.hint, "h"),
        theme.paint(theme.verdict_ok, "OK"),
        theme.paint(theme.verdict_warn, "WARN"),
        theme.paint(theme.verdict_err, "ERR"),
        theme.paint(theme.badge_dry, "DRY"),
    ] {
        assert!(!styled.contains("38;5"), "256-color leaked: {styled:?}");
        assert!(!styled.contains("38;2"), "truecolor leaked: {styled:?}");
        assert!(!styled.contains("48;5"), "256-color bg leaked: {styled:?}");
        assert!(!styled.contains("48;2"), "truecolor bg leaked: {styled:?}");
    }
}

#[test]
fn measure_and_strip_ansi_handle_sgr_osc8_and_wide_unicode() {
    let caps = StreamCaps {
        hyperlinks: true,
        file_links: true,
        ..StreamCaps::rich(80)
    };
    let theme = Theme::for_stream(caps);
    let link = format_hyperlink(caps, "https://github.com/o/r/pull/7", "o/r#7", theme.link);
    assert!(link.contains("\x1b]8;;https://github.com/o/r/pull/7\x1b\\"));
    assert!(link.ends_with("\x1b]8;;\x1b\\"));
    assert!(!link.contains('\x07'));
    assert_eq!(strip_ansi(&link), "o/r#7");
    assert_eq!(visible_width(&link), 5);
    assert_eq!(visible_width("\x1b[32m✓\x1b[0m 日本"), 6);
    assert_eq!(strip_ansi("\x1b[1mhi\x1b[0m\nline2"), "hi\nline2");
}

#[test]
fn sanitize_blocks_controls_and_bad_osc8_urls() {
    let hostile = "ok\x1b]0;spoof\x07\n\u{202E}bidi";
    let clean = neutralize_controls(hostile);
    assert!(!clean.contains('\x1b'));
    assert!(!clean.contains('\x07'));
    assert!(!clean.contains('\n'));
    assert!(!clean.contains('\u{202E}'));

    assert!(sanitize_osc8_url("https://github.com/org/repo/pull/1").is_some());
    assert!(sanitize_osc8_url("file:///tmp/log.txt").is_some());
    assert!(sanitize_osc8_url("javascript:alert(1)").is_none());
    assert!(sanitize_osc8_url("https://example.com/\x1b]0;x\x07").is_none());
    assert!(sanitize_osc8_url("https://example.com/has space").is_none());
    assert!(sanitize_osc8_url("https://").is_none());

    assert_eq!(
        github_pr_url("https://api.github.com", "jrpbuilds/caduceus", 42).as_deref(),
        Some("https://github.com/jrpbuilds/caduceus/pull/42")
    );
    assert_eq!(
        github_pr_url("https://git.example.com/api/v3", "org/repo", 9).as_deref(),
        Some("https://git.example.com/org/repo/pull/9")
    );
    assert_eq!(github_pr_url("https://api.github.com", "org/repo", 0), None);
}

#[test]
fn format_bytes_and_times() {
    assert_eq!(format_bytes_iec(0), "0 B");
    assert_eq!(format_bytes_iec(512), "512 B");
    assert_eq!(format_bytes_iec(98_714), "96.4 KiB");
    assert_eq!(format_bytes_iec(14 * 1024 * 1024 + 205 * 1024), "14.2 MiB");
    assert_eq!(
        format_bytes_iec(3 * 1024 * 1024 * 1024 + 102 * 1024 * 1024),
        "3.1 GiB"
    );

    let now = Utc.with_ymd_and_hms(2026, 12, 31, 10, 2, 0).unwrap();
    assert_eq!(
        format_relative_time(Utc.with_ymd_and_hms(2026, 12, 31, 10, 1, 48).unwrap(), now),
        "12s ago"
    );
    assert_eq!(
        format_relative_time(Utc.with_ymd_and_hms(2026, 12, 31, 9, 57, 0).unwrap(), now),
        "5m ago"
    );
    assert_eq!(
        format_relative_time(Utc.with_ymd_and_hms(2026, 12, 31, 8, 2, 0).unwrap(), now),
        "2h ago"
    );
    assert_eq!(
        format_relative_time(Utc.with_ymd_and_hms(2026, 12, 28, 10, 2, 0).unwrap(), now),
        "3d ago"
    );
    assert_eq!(
        format_relative_time(Utc.with_ymd_and_hms(2026, 12, 31, 10, 2, 18).unwrap(), now),
        "in 18s"
    );
    assert_eq!(
        format_time_with_age(Utc.with_ymd_and_hms(2026, 12, 31, 10, 1, 48).unwrap(), now),
        "12s ago · 2026-12-31 10:01:48Z"
    );
}

#[test]
fn error_rendering_plain_vs_rich() {
    let err = CaduceusError::Config("bad value".to_string());
    assert_eq!(
        render_error(&err, StreamCaps::plain(80)),
        "caduceus: caduceus configuration error: bad value"
    );

    let rich = render_error(&err, StreamCaps::rich(100));
    let stripped = strip_ansi(&rich);
    assert!(stripped.contains("error:"));
    assert!(stripped.contains("bad value"));
    assert!(stripped.contains("hint:"));
    assert!(rich.contains('\x1b'));

    let io_err = CaduceusError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "missing file",
    ));
    let plain_io = render_error(&io_err, StreamCaps::plain(80));
    assert_eq!(plain_io, format!("caduceus: {io_err}"));
}

#[test]
fn log_formatting_and_non_json_passthrough() {
    let day1 = r#"{"timestamp":"2026-12-30T23:59:58Z","level":"INFO","target":"caduceus::tick::inner","fields":{"message":"tick started","pr":42}}"#;
    let day2 = r#"{"timestamp":"2026-12-31T00:00:02Z","level":"ERROR","target":"caduceus::review","fields":{"message":"boom\u001b]0;spoof\u0007"}}"#;
    assert!(is_multi_day(&[day1.to_string(), day2.to_string()]));
    assert!(!is_multi_day(&[day1.to_string()]));

    let caps = StreamCaps::rich(100);
    let formatted1 = format_log_line(day1, caps, true);
    let s1 = strip_ansi(&formatted1);
    assert!(s1.contains("12-30 23:59:58"));
    assert!(s1.contains("INFO"));
    assert!(s1.contains("tick::inner"));
    assert!(s1.contains("tick started"));
    assert!(s1.contains("pr=42"));

    let formatted2 = format_log_line(day2, caps, false);
    assert!(!formatted2.contains("\x1b]0;spoof"));
    assert!(!formatted2.contains('\x07'));
    assert!(strip_ansi(&formatted2).contains("ERROR"));

    let raw_non_json = "plain line\x1b]0;x\x07";
    let passthrough = format_log_line(raw_non_json, caps, false);
    assert!(!passthrough.contains('\x1b'));
    assert!(!passthrough.contains('\x07'));
    assert!(passthrough.contains("plain line"));

    let header = strip_ansi(&render_log_header(Path::new("/tmp/processor.log"), 5, caps));
    assert!(header.contains("caduceus logs"));
    assert!(header.contains("5 lines"));
    assert!(strip_ansi(&render_log_footer(caps)).contains("--raw"));
}

#[test]
#[serial_test::serial]
fn doctor_and_probe_rich_vs_plain() {
    let mut report = assemble_report(vec![
        CheckResult {
            id: CheckId::Platform,
            status: CheckStatus::Pass,
            detail: "linux".to_string(),
            remediation: None,
        },
        CheckResult {
            id: CheckId::Engine,
            status: CheckStatus::Fail,
            detail: "missing podman".to_string(),
            remediation: Some("install podman".to_string()),
        },
    ]);
    report.verdict = ReadinessVerdict::Unavailable;

    let plain = temp_env::with_vars(
        [
            ("CLICOLOR_FORCE", None::<&str>),
            ("NO_COLOR", None::<&str>),
            ("TERM", Some("xterm-256color")),
        ],
        || render_human(&report),
    );
    assert!(!plain.contains('\x1b'));
    assert!(plain.contains("[PASS] platform: linux"));
    assert!(plain.contains("[FAIL] engine: missing podman"));
    assert!(plain.contains("readiness: UNAVAILABLE"));

    let rich = render_human_with_caps(&report, StreamCaps::rich(100));
    assert!(rich.contains('\x1b'));
    let stripped = strip_ansi(&rich);
    assert!(stripped.contains("Checks"));
    assert!(stripped.contains("✓ platform"));
    assert!(stripped.contains("✗ engine"));
    assert!(stripped.contains("→ install podman"));
    assert!(stripped.contains("UNAVAILABLE"));

    let no_color_rich = render_human_with_caps(
        &report,
        StreamCaps {
            color: false,
            ..StreamCaps::rich(100)
        },
    );
    assert!(!no_color_rich.contains('\x1b'));
    assert!(no_color_rich.contains("[UNAVAILABLE]"));

    let probe = ProbeReport {
        diagnostic: Some("fail_drop".to_string()),
        capabilities_dropped_rows: 1,
        models: vec![ModelProbeReport {
            model: "test-model".to_string(),
            origin_display: "https://llm.example".to_string(),
            ladder_level: Some(1),
            structured: StructuredVerdicts {
                strict: TierVerdict::Pass,
                non_strict: TierVerdict::FailDrop,
                json_object: TierVerdict::FailLoud,
                forced_tool: TierVerdict::Unprobed,
            },
            dropped_params: vec!["temperature".to_string()],
            dropped_params_dropped: 0,
            tools: ToolsVerdicts {
                auto: AutoToolsVerdict::Pass,
                forced: TierVerdict::Pass,
                parallel: ParallelToolsVerdict::OmittedOk,
            },
            effort_ok: vec!["high".to_string()],
            usage_shape: UsageShape::Reported,
            thinking: ThinkingClass::Safe,
            attempts: 4,
            suspect_strikes: 0,
            suspect_first_at: None,
            suspect_last_at: None,
            probed_at: Some("2026-12-31T00:00:00Z".to_string()),
        }],
        warnings: Vec::new(),
    };
    let probe_plain = temp_env::with_vars(
        [
            ("CLICOLOR_FORCE", None::<&str>),
            ("NO_COLOR", None::<&str>),
            ("TERM", Some("xterm-256color")),
        ],
        || probe.render_human(),
    );
    assert!(!probe_plain.contains('\x1b'));
    assert!(probe_plain.contains("LLM capability probe\n- model test-model"));

    let probe_rich = probe.render_human_with_caps(StreamCaps::rich(100));
    assert!(probe_rich.contains('\x1b'));
    let probe_stripped = strip_ansi(&probe_rich);
    assert!(probe_stripped.contains("test-model"));
    assert!(probe_stripped.contains("pass"));
    assert!(probe_stripped.contains("fail_drop"));
    assert!(probe_stripped.contains("fail_loud"));
}

#[test]
fn tick_invocation_and_color_arg_parsing() {
    assert!(is_tick_invocation_args(["caduceus", "run"]));
    assert!(is_tick_invocation_args([
        "caduceus", "--color", "never", "run"
    ]));
    assert!(is_tick_invocation_args([
        "caduceus",
        "--color=always",
        "run",
        "--loop"
    ]));
    assert!(!is_tick_invocation_args([
        "caduceus", "--color", "never", "status"
    ]));
    assert!(!is_tick_invocation_args(["caduceus"]));

    assert_eq!(
        color_choice_from_args(["caduceus", "--color", "never", "status"]),
        ColorChoice::Never
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color=always", "status"]),
        ColorChoice::Always
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--", "--color=always"]),
        ColorChoice::Auto
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color"]),
        ColorChoice::Auto
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color", "never", "--help"]),
        ColorChoice::Never
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color=always", "-h"]),
        ColorChoice::Always
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color", "never", "--version"]),
        ColorChoice::Never
    );
    assert_eq!(
        color_choice_from_args(["caduceus", "--color=always", "-V"]),
        ColorChoice::Always
    );
    assert!(!is_tick_invocation_args(["caduceus", "--help"]));
    assert!(!is_tick_invocation_args(["caduceus", "-h"]));
    assert!(!is_tick_invocation_args(["caduceus", "--version"]));
    assert!(!is_tick_invocation_args(["caduceus", "-V"]));
    assert!(!is_tick_invocation_args(["caduceus", "--", "run"]));
    assert!(!is_tick_invocation_args(["caduceus", "--color"]));
}

#[test]
fn non_ascii_log_timestamps_never_panic() {
    let jp = r#"{"timestamp":"日本語です日本語です","level":"INFO","target":"caduceus::tick","fields":{"message":"ok"}}"#;
    let partial = r#"{"timestamp":"2026-01-01T12:34:5é","level":"WARN","target":"caduceus::tick","fields":{"message":"warn"}}"#;

    assert!(!is_multi_day(&[jp.to_string(), partial.to_string()]));

    let caps = StreamCaps::rich(100);
    let out_jp = format_log_line(jp, caps, true);
    assert!(strip_ansi(&out_jp).contains("日本語です日本語です"));
    let out_partial = format_log_line(partial, caps, false);
    assert!(strip_ansi(&out_partial).contains("2026-01-01T12:34:5é"));
}

#[test]
fn force_hyperlink_cannot_emit_esc_when_color_disabled() {
    let no_color = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            no_color: Some("1"),
            force_hyperlink: Some("1"),
            ..utf8_env()
        },
    );
    assert!(!no_color.color);
    assert!(!no_color.hyperlinks);
    assert!(!no_color.file_links);

    let never = StreamCaps::resolve(
        true,
        ColorChoice::Never,
        80,
        EnvSnapshot {
            force_hyperlink: Some("1"),
            ..utf8_env()
        },
    );
    assert!(!never.color);
    assert!(!never.hyperlinks);
    assert!(!never.file_links);

    let opt_out = StreamCaps::resolve(
        true,
        ColorChoice::Auto,
        80,
        EnvSnapshot {
            force_hyperlink: Some("0"),
            ..utf8_env()
        },
    );
    assert!(opt_out.color);
    assert!(!opt_out.hyperlinks);
}

#[test]
fn osc8_rejects_encoded_controls_and_preserves_ghes_subpath() {
    for bad in [
        "file:///tmp/a%1B]0;spoof%07",
        "file:///tmp/a%0Ab",
        "file:///tmp/a%7Fb",
        "file:///tmp/a%9B31m",
        "file:///tmp/a%9D0;spoof",
        "https://example.com/%00x",
    ] {
        assert!(sanitize_osc8_url(bad).is_none(), "should reject {bad:?}");
    }

    let caps = StreamCaps {
        hyperlinks: true,
        file_links: true,
        ..StreamCaps::rich(80)
    };
    let bad_path = Path::new("/tmp/bad\x1bpath.log");
    assert!(!format_file_link(caps, bad_path, "bad").contains('\x1b'));

    assert_eq!(
        github_pr_url("https://ghes.example/github/api/v3", "org/repo", 12).as_deref(),
        Some("https://ghes.example/github/org/repo/pull/12")
    );
    assert_eq!(
        github_pr_url("https://ghes.example:8443/sub/api/v3/", "org/repo", 12).as_deref(),
        Some("https://ghes.example:8443/sub/org/repo/pull/12")
    );
}

#[test]
fn wrap_hanging_ansi_balances_sgr_and_osc8_across_lines() {
    let input = "\x1b[31m\x1b]8;;https://github.com/o/r/pull/1\x1b\\alpha beta gamma delta epsilon zeta eta\x1b]8;;\x1b\\\x1b[0m";
    let wrapped = caduceus::ui::layout::wrap_hanging_ansi(input, 22, 4);
    let lines: Vec<&str> = wrapped.split('\n').collect();
    assert!(lines.len() >= 2, "expected wrapped lines: {wrapped:?}");
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            assert!(
                line.starts_with("    "),
                "indent should stay unstyled: {line:?}"
            );
        }
        let osc_opens = line
            .matches("\x1b]8;;https://github.com/o/r/pull/1\x1b\\")
            .count();
        let osc_closes = line.matches("\x1b]8;;\x1b\\").count();
        assert_eq!(osc_opens, osc_closes, "unbalanced OSC 8 on line: {line:?}");
        assert!(
            line.contains("\x1b[0m"),
            "missing SGR reset on line: {line:?}"
        );
    }
}

#[test]
fn error_rendering_scrubs_secrets_and_hides_no_publish_source() {
    let secret = "ghp_TEST_SECRET_VALUE_9876543210";
    caduceus::error::register_secret_value(secret);

    let err = CaduceusError::Config(format!("failed with {secret}"));
    let plain = render_error(&err, StreamCaps::plain(80));
    let rich = render_error(&err, StreamCaps::rich(100));
    assert!(!plain.contains(secret), "plain leaked secret: {plain}");
    assert!(!rich.contains(secret), "rich leaked secret: {rich}");

    let hostile = CaduceusError::Config("bad\x1b]0;spoof\x07path".to_string());
    let hostile_plain = render_error(&hostile, StreamCaps::plain(80));
    assert!(!hostile_plain.contains('\x1b'));
    assert!(!hostile_plain.contains('\x07'));

    let wrapped = CaduceusError::NoPublish {
        capture: None,
        source: Box::new(CaduceusError::Config(format!(
            "hidden inner cause {secret}"
        ))),
    };
    let wrapped_rich = strip_ansi(&render_error(&wrapped, StreamCaps::rich(100)));
    assert!(wrapped_rich.contains("review did not publish"));
    assert!(!wrapped_rich.contains("caused by:"));
    assert!(!wrapped_rich.contains("hidden inner cause"));
    assert!(!wrapped_rich.contains(secret));
}

#[test]
fn rich_table_handles_narrow_and_wide_widths() {
    use caduceus::ui::layout::{Align, ColumnSpec, RichCell, RichTable};

    let mut table = RichTable::new(vec![
        ColumnSpec::new("key", Align::Left, 0),
        ColumnSpec::new("phase", Align::Left, 0),
        ColumnSpec::new("attempts", Align::Right, 1),
        ColumnSpec::new("reason", Align::Left, 2),
        ColumnSpec::new("title", Align::Left, 3),
    ]);
    table.push_row(vec![
        RichCell::new("very-long-owner/very-long-repo#123456"),
        RichCell::new("failed"),
        RichCell::with_label("3", "attempts"),
        RichCell::with_label("timeout_exceeded", "reason"),
        RichCell::with_label("fix race condition in worker supervision", "title"),
    ]);

    for width in [60, 80, 100, 120] {
        let caps = StreamCaps::rich(width);
        let theme = Theme::for_stream(caps);
        let rendered = table.render(caps, &theme);
        let stripped = strip_ansi(&rendered);
        let flattened = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flattened.contains("very-long-owner/very-long-repo#123456"));
        assert!(flattened.contains("failed"));
        assert!(flattened.contains("timeout_exceeded"));
        assert!(flattened.contains("fix race condition in worker supervision"));
    }
}

#[test]
fn plain_doctor_and_probe_neutralize_controls() {
    let mut report = assemble_report(vec![CheckResult {
        id: CheckId::Platform,
        status: CheckStatus::Fail,
        detail: "bad\x1b]0;spoof\x07\ndetail".to_string(),
        remediation: Some("fix\x1b[31mnow\nline".to_string()),
    }]);
    report.verdict = ReadinessVerdict::Unavailable;
    let plain = render_human_with_caps(&report, StreamCaps::plain(80));
    assert!(!plain.contains('\x1b'));
    assert!(!plain.contains('\x07'));
    assert!(!plain.contains("\ndetail"));

    let probe = ProbeReport {
        diagnostic: Some("bad\x1b]0;x\x07".to_string()),
        capabilities_dropped_rows: 0,
        models: vec![ModelProbeReport {
            model: "m\x1b[31m".to_string(),
            origin_display: "https://example.com\x07".to_string(),
            ladder_level: Some(1),
            structured: StructuredVerdicts {
                strict: TierVerdict::Pass,
                non_strict: TierVerdict::Pass,
                json_object: TierVerdict::Pass,
                forced_tool: TierVerdict::Pass,
            },
            dropped_params: vec!["p\x1b".to_string()],
            dropped_params_dropped: 0,
            tools: ToolsVerdicts {
                auto: AutoToolsVerdict::Pass,
                forced: TierVerdict::Pass,
                parallel: ParallelToolsVerdict::OmittedOk,
            },
            effort_ok: vec!["high\x07".to_string()],
            usage_shape: UsageShape::Reported,
            thinking: ThinkingClass::Safe,
            attempts: 1,
            suspect_strikes: 0,
            suspect_first_at: None,
            suspect_last_at: None,
            probed_at: None,
        }],
        warnings: Vec::new(),
    };
    let probe_plain = probe.render_human_with_caps(StreamCaps::plain(80));
    assert!(!probe_plain.contains('\x1b'));
    assert!(!probe_plain.contains('\x07'));
}

#[test]
#[serial_test::serial]
fn library_render_human_stays_plain_under_clicolor_force() {
    temp_env::with_vars(
        [
            ("CLICOLOR_FORCE", Some("1")),
            ("NO_COLOR", None::<&str>),
            ("TERM", Some("xterm-256color")),
        ],
        || {
            let mut report = assemble_report(vec![CheckResult {
                id: CheckId::Platform,
                status: CheckStatus::Pass,
                detail: "linux".to_string(),
                remediation: None,
            }]);
            report.sqlite_store = Some(caduceus::store::SqliteStoreReport {
                present: true,
                db_bytes: 4096,
                wal_bytes: 0,
                page_count: 1,
                freelist_pages: 0,
                auto_vacuum_mode: "INCREMENTAL".to_string(),
                quick_check_ok: true,
            });
            let doc_plain = render_human(&report);
            assert!(!doc_plain.contains('\x1b'));
            assert!(doc_plain.contains("[PASS] platform: linux"));
            assert!(doc_plain.contains("sqlite store: state.db 4096 bytes"));

            let probe = ProbeReport {
                diagnostic: None,
                capabilities_dropped_rows: 0,
                models: vec![ModelProbeReport {
                    model: "m".to_string(),
                    origin_display: "https://llm.example".to_string(),
                    ladder_level: Some(1),
                    structured: StructuredVerdicts {
                        strict: TierVerdict::Pass,
                        non_strict: TierVerdict::Pass,
                        json_object: TierVerdict::Pass,
                        forced_tool: TierVerdict::Pass,
                    },
                    dropped_params: Vec::new(),
                    dropped_params_dropped: 0,
                    tools: ToolsVerdicts {
                        auto: AutoToolsVerdict::Pass,
                        forced: TierVerdict::Pass,
                        parallel: ParallelToolsVerdict::OmittedOk,
                    },
                    effort_ok: Vec::new(),
                    usage_shape: UsageShape::Reported,
                    thinking: ThinkingClass::Safe,
                    attempts: 1,
                    suspect_strikes: 0,
                    suspect_first_at: None,
                    suspect_last_at: None,
                    probed_at: None,
                }],
                warnings: Vec::new(),
            };
            let probe_plain = probe.render_human();
            assert!(!probe_plain.contains('\x1b'));
            assert!(probe_plain.contains("LLM capability probe\n- model m @ https://llm.example"));
        },
    );
}
