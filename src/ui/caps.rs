//! Per-stream terminal capability detection with testable pure resolution.

use std::io::IsTerminal;

use clap::ValueEnum;
use terminal_size::{terminal_size_of, Width};

/// Fallback terminal width when probing fails or reports zero columns.
pub const FALLBACK_WIDTH: usize = 80;

/// User-selectable color policy mapped from global `--color`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

/// Structural rendering mode for human-facing CLI surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMode {
    /// Legacy byte-stable output for pipes, scripts, and `TERM=dumb`.
    Plain,
    /// Rule & Rail layout with alignment, IEC units, and relative times.
    Rich,
}

/// Borrowed environment snapshot passed to [`StreamCaps::resolve`].
#[derive(Clone, Copy, Debug, Default)]
pub struct EnvSnapshot<'a> {
    pub term: Option<&'a str>,
    pub no_color: Option<&'a str>,
    pub clicolor: Option<&'a str>,
    pub clicolor_force: Option<&'a str>,
    pub force_hyperlink: Option<&'a str>,
    pub lc_all: Option<&'a str>,
    pub lc_ctype: Option<&'a str>,
    pub lang: Option<&'a str>,
    pub is_ssh: bool,
}

/// Resolved terminal capabilities for a single output stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamCaps {
    pub is_tty: bool,
    pub color: bool,
    pub unicode: bool,
    pub hyperlinks: bool,
    pub file_links: bool,
    pub layout: LayoutMode,
    pub width: usize,
}

impl StreamCaps {
    /// Plain, uncolored ASCII-safe capabilities for legacy/piped output.
    pub const fn plain(width: usize) -> Self {
        Self {
            is_tty: false,
            color: false,
            unicode: false,
            hyperlinks: false,
            file_links: false,
            layout: LayoutMode::Plain,
            width,
        }
    }

    /// Rich ANSI-16 UTF-8 TTY capabilities without hyperlinks (for tests).
    pub const fn rich(width: usize) -> Self {
        Self {
            is_tty: true,
            color: true,
            unicode: true,
            hyperlinks: false,
            file_links: false,
            layout: LayoutMode::Rich,
            width,
        }
    }

    /// Resolve capabilities without reading process globals or probing a PTY.
    pub fn resolve(is_tty: bool, choice: ColorChoice, width: usize, env: EnvSnapshot<'_>) -> Self {
        let term_dumb = env
            .term
            .is_some_and(|value| value.eq_ignore_ascii_case("dumb"));
        // Per no-color.org, only a present AND non-empty NO_COLOR disables color.
        let no_color_set = env.no_color.is_some_and(|value| !value.is_empty());
        let clicolor_force = env
            .clicolor_force
            .is_some_and(|value| !value.is_empty() && value != "0");
        let clicolor_zero = env.clicolor == Some("0");

        let color = match choice {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => {
                if term_dumb || no_color_set {
                    false
                } else if clicolor_force {
                    true
                } else if clicolor_zero {
                    false
                } else {
                    is_tty
                }
            }
        };

        // NO_COLOR / CLICOLOR=0 / --color never keep Rich layout on a real TTY
        // with zero ESC bytes. Ambient CLICOLOR_FORCE never promotes piped
        // stdout to Rich layout; explicit --color always overrides env vars.
        let layout = if choice == ColorChoice::Always {
            LayoutMode::Rich
        } else if term_dumb {
            LayoutMode::Plain
        } else if is_tty {
            LayoutMode::Rich
        } else {
            LayoutMode::Plain
        };

        let unicode = detect_unicode(term_dumb, env);

        // Never emit OSC 8 when color is disabled (NO_COLOR, CLICOLOR=0, or
        // --color never), even if FORCE_HYPERLINK=1 is set, so zero ESC bytes
        // are strictly guaranteed.
        let hyperlinks = if !color || term_dumb || !is_tty {
            false
        } else {
            match env.force_hyperlink {
                Some("0") => false,
                Some("1") => true,
                _ => true,
            }
        };
        let file_links = hyperlinks && !env.is_ssh;

        let effective_width = if width == 0 { FALLBACK_WIDTH } else { width };
        Self {
            is_tty,
            color,
            unicode,
            hyperlinks,
            file_links,
            layout,
            width: effective_width,
        }
    }
}

/// Capabilities for both standard output streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermCaps {
    pub stdout: StreamCaps,
    pub stderr: StreamCaps,
}

impl TermCaps {
    /// Detect stdout and stderr capabilities from the live process environment.
    pub fn detect(choice: ColorChoice) -> Self {
        let term = std::env::var("TERM").ok();
        let no_color = std::env::var("NO_COLOR").ok();
        let clicolor = std::env::var("CLICOLOR").ok();
        let clicolor_force = std::env::var("CLICOLOR_FORCE").ok();
        let force_hyperlink = std::env::var("FORCE_HYPERLINK").ok();
        let lc_all = std::env::var("LC_ALL").ok();
        let lc_ctype = std::env::var("LC_CTYPE").ok();
        let lang = std::env::var("LANG").ok();
        let is_ssh = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|val| !val.is_empty()));

        let env = EnvSnapshot {
            term: term.as_deref(),
            no_color: no_color.as_deref(),
            clicolor: clicolor.as_deref(),
            clicolor_force: clicolor_force.as_deref(),
            force_hyperlink: force_hyperlink.as_deref(),
            lc_all: lc_all.as_deref(),
            lc_ctype: lc_ctype.as_deref(),
            lang: lang.as_deref(),
            is_ssh,
        };

        let stdout_tty = std::io::stdout().is_terminal();
        let stderr_tty = std::io::stderr().is_terminal();
        let stdout_width = probe_width(std::io::stdout());
        let stderr_width = probe_width(std::io::stderr());

        Self {
            stdout: StreamCaps::resolve(stdout_tty, choice, stdout_width, env),
            stderr: StreamCaps::resolve(stderr_tty, choice, stderr_width, env),
        }
    }
}

/// Extract `--color <val>` or `--color=<val>` from raw argv without failing on
/// unknown flags, so pre-clap error paths still honor user color preference.
pub fn color_choice_from_args<I, S>(args: I) -> ColorChoice
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let mut choice = ColorChoice::Auto;
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--" {
            break;
        }
        if let Some(value) = s.strip_prefix("--color=") {
            if let Ok(parsed) = ColorChoice::from_str(value, true) {
                choice = parsed;
            }
        } else if s == "--color" {
            if let Some(next) = iter.next() {
                if let Ok(parsed) = ColorChoice::from_str(next.as_ref(), true) {
                    choice = parsed;
                }
            }
        }
    }
    choice
}

/// True when raw argv (including `argv[0]`) invokes the `run` subcommand,
/// skipping leading `--color <val>` / `--color=<val>` flags.
pub fn is_tick_invocation_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let _bin = iter.next();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--color" {
            let _val = iter.next();
            continue;
        }
        if s.starts_with("--color=") {
            continue;
        }
        return s == "run";
    }
    false
}

fn detect_unicode(term_dumb: bool, env: EnvSnapshot<'_>) -> bool {
    if term_dumb {
        return false;
    }
    let locale = env
        .lc_all
        .filter(|value| !value.is_empty())
        .or_else(|| env.lc_ctype.filter(|value| !value.is_empty()))
        .or_else(|| env.lang.filter(|value| !value.is_empty()));
    match locale {
        Some(loc) => {
            let lower = loc.to_ascii_lowercase();
            if lower == "c" || lower == "posix" {
                return false;
            }
            lower.contains("utf-8") || lower.contains("utf8")
        }
        None => true,
    }
}

fn probe_width<T: std::os::fd::AsFd>(stream: T) -> usize {
    match terminal_size_of(stream) {
        Some((Width(columns), _)) if columns > 0 => usize::from(columns),
        _ => FALLBACK_WIDTH,
    }
}
