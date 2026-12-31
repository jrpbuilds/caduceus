//! Strict ANSI-16 theme tokens, clap help styles, and Unicode/ASCII glyphs.
//!
//! Deliberately excludes `Black`, `White`, bright variants, `Blue`, 256-color,
//! and truecolor sequences so output stays legible on both dark and light
//! terminal backgrounds.

use anstyle::{AnsiColor, Effects, Style};
use clap::builder::styling::{AnsiColor as ClapColor, Effects as ClapEffects, Styles};

use super::caps::StreamCaps;

/// Semantic style tokens for Rule & Rail rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub title: Style,
    pub key: Style,
    pub value: Style,
    pub rule: Style,
    pub ok: Style,
    pub ok_bold: Style,
    pub warn: Style,
    pub warn_bold: Style,
    pub error: Style,
    pub active: Style,
    pub neutral: Style,
    pub link: Style,
    pub hint: Style,
    pub verdict_ok: Style,
    pub verdict_warn: Style,
    pub verdict_err: Style,
    pub badge_dry: Style,
}

impl Theme {
    /// Unstyled theme emitting zero SGR sequences.
    pub const fn plain() -> Self {
        let none = Style::new();
        Self {
            title: none,
            key: none,
            value: none,
            rule: none,
            ok: none,
            ok_bold: none,
            warn: none,
            warn_bold: none,
            error: none,
            active: none,
            neutral: none,
            link: none,
            hint: none,
            verdict_ok: none,
            verdict_warn: none,
            verdict_err: none,
            badge_dry: none,
        }
    }

    /// Strict ANSI-16 palette for color-enabled streams.
    pub const fn ansi16() -> Self {
        let bold = Style::new().bold();
        let dim = Style::new().dimmed();
        let green = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Green)));
        let yellow = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Yellow)));
        let red = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Red)));
        let cyan = Style::new().fg_color(Some(anstyle::Color::Ansi(AnsiColor::Cyan)));
        let inv_bold = Effects::BOLD.insert(Effects::INVERT);

        Self {
            title: bold,
            key: dim,
            value: Style::new(),
            rule: dim,
            ok: green,
            ok_bold: green.bold(),
            warn: yellow,
            warn_bold: yellow.bold(),
            error: red.bold(),
            active: cyan,
            neutral: dim,
            link: cyan.underline(),
            hint: cyan.bold(),
            verdict_ok: green.effects(inv_bold),
            verdict_warn: yellow.effects(inv_bold),
            verdict_err: red.effects(inv_bold),
            badge_dry: yellow.effects(inv_bold),
        }
    }

    /// Select ANSI-16 or plain theme based on stream capabilities.
    pub const fn for_stream(caps: StreamCaps) -> Self {
        if caps.color {
            Self::ansi16()
        } else {
            Self::plain()
        }
    }

    /// Wrap `text` with `style` only when `style` carries ANSI attributes.
    pub fn paint(&self, style: Style, text: &str) -> String {
        if style == Style::new() {
            text.to_string()
        } else {
            format!("{style}{text}{style:#}")
        }
    }

    /// Semantic style for a review queue phase name.
    pub fn phase_style(&self, phase: &str) -> Style {
        match phase {
            "done" => self.ok,
            "failed" => self.error,
            "needs_attention" => self.warn,
            "in_progress" => self.active,
            "queued" | "skipped" => self.neutral,
            _ => self.value,
        }
    }

    /// Semantic style for a review verdict string.
    pub fn verdict_style(&self, verdict: &str) -> Style {
        match verdict.to_ascii_lowercase().as_str() {
            "pass" | "passed" | "confirmed" => self.ok,
            "fail" | "failed" | "refuted" => self.error,
            "uncertain" | "needs_attention" => self.warn,
            _ => self.neutral,
        }
    }

    /// Semantic style for a capture disposition string.
    pub fn disposition_style(&self, disposition: &str) -> Style {
        match disposition {
            "persisted" => self.ok,
            "dropped" => self.warn,
            "finder_drop" => self.error,
            _ => self.value,
        }
    }
}

/// Clap `--help` / usage styling matching the Rule & Rail ANSI-16 palette.
pub fn cli_styles() -> Styles {
    Styles::styled()
        .header(Style::new().bold())
        .usage(Style::new().bold())
        .literal(Style::new().fg_color(Some(ClapColor::Cyan.into())).bold())
        .placeholder(Style::new().fg_color(Some(ClapColor::Cyan.into())))
        .error(
            Style::new()
                .fg_color(Some(ClapColor::Red.into()))
                .effects(ClapEffects::BOLD),
        )
        .valid(Style::new().fg_color(Some(ClapColor::Green.into())))
        .invalid(Style::new().fg_color(Some(ClapColor::Yellow.into())))
}

/// Glyphs with automatic Unicode vs ASCII fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyphs {
    pub ok: &'static str,
    pub fail: &'static str,
    pub warn: &'static str,
    pub active: &'static str,
    pub idle: &'static str,
    pub rail: &'static str,
    pub rule: &'static str,
    pub branch: &'static str,
    pub arrow: &'static str,
    pub dot: &'static str,
    pub dash: &'static str,
    pub ge: &'static str,
}

impl Glyphs {
    pub const UNICODE: Self = Self {
        ok: "✓",
        fail: "✗",
        warn: "!",
        active: "●",
        idle: "○",
        rail: "▎",
        rule: "─",
        branch: "└",
        arrow: "→",
        dot: "·",
        dash: "—",
        ge: "≥",
    };

    pub const ASCII: Self = Self {
        ok: "ok",
        fail: "x",
        warn: "!",
        active: "*",
        idle: "-",
        rail: "|",
        rule: "-",
        branch: "`",
        arrow: "->",
        dot: "-",
        dash: "-",
        ge: ">=",
    };

    pub const fn for_stream(caps: StreamCaps) -> Self {
        if caps.unicode {
            Self::UNICODE
        } else {
            Self::ASCII
        }
    }

    pub fn phase_glyph(&self, phase: &str) -> &'static str {
        match phase {
            "done" => self.ok,
            "failed" => self.fail,
            "needs_attention" => self.warn,
            "in_progress" => self.active,
            "queued" | "skipped" => self.idle,
            _ => "",
        }
    }

    pub fn verdict_glyph(&self, verdict: &str) -> &'static str {
        match verdict.to_ascii_lowercase().as_str() {
            "pass" | "passed" | "confirmed" => self.ok,
            "fail" | "failed" | "refuted" => self.fail,
            "uncertain" | "needs_attention" => self.warn,
            _ => "",
        }
    }
}
