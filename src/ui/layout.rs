//! Rule & Rail layout primitives for interactive human CLI surfaces.

use std::collections::BTreeMap;

use anstyle::Style;

use super::caps::StreamCaps;
use super::measure::visible_width;
use super::theme::{Glyphs, Theme};

/// Maximum rendered width of horizontal hairline rules.
pub const RULE_MAX_WIDTH: usize = 100;

/// Minimum text room after a hanging indent before wrapping gives up.
const MIN_WRAP_TEXT_WIDTH: usize = 12;

/// Two-space gutter between aligned table columns.
const COLUMN_GUTTER: &str = "  ";

/// Horizontal hairline rule capped at [`RULE_MAX_WIDTH`].
pub fn rule(width: usize, caps: StreamCaps, theme: &Theme) -> String {
    let glyphs = Glyphs::for_stream(caps);
    let len = width.min(RULE_MAX_WIDTH);
    theme.paint(theme.rule, &glyphs.rule.repeat(len))
}

/// Bold section title with optional dim subtitle, followed by a hairline rule.
pub fn section_header(
    title: &str,
    subtitle: Option<&str>,
    caps: StreamCaps,
    theme: &Theme,
) -> String {
    let glyphs = Glyphs::for_stream(caps);
    let mut out = theme.paint(theme.title, title);
    if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
        out.push(' ');
        out.push_str(&theme.paint(theme.neutral, glyphs.dot));
        out.push(' ');
        out.push_str(&theme.paint(theme.neutral, sub));
    }
    out.push('\n');
    out.push_str(&rule(caps.width, caps, theme));
    out.push('\n');
    out
}

/// Render lines prefixed by a semantic vertical rail with hanging wrap.
pub fn rail_block(rail_style: Style, lines: &[String], caps: StreamCaps, theme: &Theme) -> String {
    let glyphs = Glyphs::for_stream(caps);
    let rail = format!("{} ", theme.paint(rail_style, glyphs.rail));
    let rail_width = visible_width(&rail);
    let inner_width = caps.width.saturating_sub(rail_width);
    let mut out = String::new();
    for line in lines {
        if inner_width < MIN_WRAP_TEXT_WIDTH || visible_width(line) <= inner_width {
            out.push_str(&rail);
            out.push_str(line);
            out.push('\n');
        } else {
            let wrapped = wrap_hanging_ansi(line, inner_width, 0);
            for segment in wrapped.split('\n') {
                out.push_str(&rail);
                out.push_str(segment);
                out.push('\n');
            }
        }
    }
    out
}

/// Reverse-video bold verdict/badge pill on color streams; `[TEXT]` otherwise.
pub fn pill(caps: StreamCaps, style: Style, text: &str) -> String {
    if caps.color {
        let theme = Theme::for_stream(caps);
        theme.paint(style, &format!(" {text} "))
    } else {
        format!("[{text}]")
    }
}

#[derive(Default)]
struct AnsiState {
    active_sgr: Vec<String>,
    active_osc8: Option<String>,
}

impl AnsiState {
    fn feed(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'[' => {
                        let start = i;
                        i += 2;
                        while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                            i += 1;
                        }
                        if i < bytes.len() {
                            let final_byte = bytes[i];
                            let seq = &text[start..=i];
                            i += 1;
                            if final_byte == b'm' {
                                let params = &seq[2..seq.len() - 1];
                                if params.is_empty() || params == "0" {
                                    self.active_sgr.clear();
                                } else {
                                    self.active_sgr.push(seq.to_string());
                                }
                            }
                        }
                        continue;
                    }
                    b']' => {
                        let payload_start = i + 2;
                        i += 2;
                        let mut payload_end = None;
                        while i < bytes.len() {
                            if bytes[i] == 0x07 {
                                payload_end = Some(i);
                                i += 1;
                                break;
                            }
                            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                                payload_end = Some(i);
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        if let Some(end) = payload_end {
                            if let Some(rest) = text[payload_start..end].strip_prefix("8;") {
                                let has_url =
                                    rest.split_once(';').is_some_and(|(_, url)| !url.is_empty());
                                if has_url {
                                    self.active_osc8 = Some(format!("8;{rest}"));
                                } else {
                                    self.active_osc8 = None;
                                }
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
    }

    fn close_suffix(&self) -> String {
        let mut out = String::new();
        if self.active_osc8.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        if !self.active_sgr.is_empty() {
            out.push_str("\x1b[0m");
        }
        out
    }

    fn open_prefix(&self) -> String {
        let mut out = String::new();
        for seq in &self.active_sgr {
            out.push_str(seq);
        }
        if let Some(ref payload) = self.active_osc8 {
            out.push_str(&format!("\x1b]{payload}\x1b\\"));
        }
        out
    }
}

/// Word-wrap `text` to `width` columns with continuation indent `hang`,
/// ignoring ANSI/OSC escape widths, never splitting unbreakable tokens, and
/// closing/reopening active SGR and OSC 8 sequences across line breaks.
pub fn wrap_hanging_ansi(text: &str, width: usize, hang: usize) -> String {
    if width < hang + MIN_WRAP_TEXT_WIDTH {
        return text.to_string();
    }
    let trimmed = text.trim_start_matches(' ');
    let lead = &text[..text.len() - trimmed.len()];
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.is_empty() {
        return text.to_string();
    }
    let mut state = AnsiState::default();
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::from(lead);
    state.feed(lead);
    let mut current_w = visible_width(&current);
    let mut has_word = false;
    let mut budget = width;
    for word in words {
        let word_w = visible_width(word);
        let candidate = if has_word {
            current_w + 1 + word_w
        } else {
            current_w + word_w
        };
        if has_word && candidate > budget {
            current.push_str(&state.close_suffix());
            lines.push(current);
            current = state.open_prefix();
            current_w = 0;
            budget = width.saturating_sub(hang);
            has_word = false;
        }
        if has_word {
            current.push(' ');
            current_w += 1;
        }
        current.push_str(word);
        state.feed(word);
        current_w += word_w;
        has_word = true;
    }
    if has_word {
        lines.push(current);
    }
    if lines.len() <= 1 {
        return text.to_string();
    }
    let indent = " ".repeat(hang);
    lines.join(&format!("\n{indent}"))
}

/// Aligned dim-key / default-value block without colons in Rich mode.
#[derive(Clone, Debug, Default)]
pub struct KvBlock {
    indent: usize,
    rows: Vec<(String, String, Option<Style>)>,
}

impl KvBlock {
    pub fn new(indent: usize) -> Self {
        Self {
            indent,
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, key: impl Into<String>, value: impl Into<String>, style: Option<Style>) {
        self.rows.push((key.into(), value.into(), style));
    }

    pub fn render(&self, caps: StreamCaps, theme: &Theme) -> String {
        if self.rows.is_empty() {
            return String::new();
        }
        let max_key = self
            .rows
            .iter()
            .map(|(k, _, _)| visible_width(k))
            .max()
            .unwrap_or(0);
        let pad_indent = " ".repeat(self.indent);
        let hang = self.indent + max_key + 2;
        let mut out = String::new();
        for (key, value, style) in &self.rows {
            let gap = max_key.saturating_sub(visible_width(key)) + 2;
            let painted_key = theme.paint(theme.key, key);
            let painted_val = match style {
                Some(s) => theme.paint(*s, value),
                None => value.clone(),
            };
            let line = format!("{pad_indent}{painted_key}{}{painted_val}", " ".repeat(gap));
            if line.contains('\n') || visible_width(&line) <= caps.width {
                out.push_str(&line);
                out.push('\n');
            } else {
                out.push_str(&wrap_hanging_ansi(&line, caps.width, hang));
                out.push('\n');
            }
        }
        out
    }
}

/// Compact review-phase chip strip with dimmed zero counts.
pub fn phase_chip_strip(counts: &BTreeMap<String, u64>, caps: StreamCaps, theme: &Theme) -> String {
    let glyphs = Glyphs::for_stream(caps);
    let preferred_order = [
        "in_progress",
        "done",
        "failed",
        "needs_attention",
        "queued",
        "skipped",
    ];
    let mut chips: Vec<String> = Vec::new();
    let mut emit = |label: &str, count: u64| {
        let glyph = glyphs.phase_glyph(label);
        let text = if glyph.is_empty() {
            format!("{label} {count}")
        } else {
            format!("{glyph} {label} {count}")
        };
        if count == 0 {
            chips.push(theme.paint(theme.neutral, &text));
        } else {
            chips.push(theme.paint(theme.phase_style(label), &text));
        }
    };
    for label in preferred_order {
        if let Some(&count) = counts.get(label) {
            emit(label, count);
        }
    }
    for (label, &count) in counts {
        if !preferred_order.contains(&label.as_str()) {
            emit(label, count);
        }
    }
    let budget = caps.width.saturating_sub(2);
    if budget < MIN_WRAP_TEXT_WIDTH {
        return chips.join("  ");
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_w = 0usize;
    for chip in chips {
        let chip_w = visible_width(&chip);
        let needed = if current.is_empty() {
            chip_w
        } else {
            current_w + 2 + chip_w
        };
        if !current.is_empty() && needed > budget {
            lines.push(current);
            current = chip;
            current_w = chip_w;
        } else {
            if !current.is_empty() {
                current.push_str("  ");
                current_w += 2;
            }
            current.push_str(&chip);
            current_w += chip_w;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines.join("\n  ")
}

/// Warning-rail callout for `--dry-run` mutation previews.
pub fn dry_run_callout(action: &str, lines: &[String], caps: StreamCaps, theme: &Theme) -> String {
    let mut block_lines = Vec::with_capacity(lines.len() + 1);
    let badge = pill(caps, theme.badge_dry, "DRY RUN");
    block_lines.push(format!("{badge} {}", theme.paint(theme.title, action)));
    block_lines.extend(lines.iter().cloned());
    rail_block(theme.warn, &block_lines, caps, theme)
}

/// Column alignment in [`RichTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Column specification for [`RichTable`]. Priority `0` stays in the main row;
/// higher priority values fold onto hanging continuation lines on narrow widths.
#[derive(Clone, Debug)]
pub struct ColumnSpec {
    pub header: &'static str,
    pub align: Align,
    pub priority: u8,
}

impl ColumnSpec {
    pub const fn new(header: &'static str, align: Align, priority: u8) -> Self {
        Self {
            header,
            align,
            priority,
        }
    }
}

/// Styled cell carrying pre-rendered text (may contain SGR or OSC 8).
#[derive(Clone, Debug)]
pub struct RichCell {
    pub text: String,
    pub folded_label: Option<&'static str>,
}

impl RichCell {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            folded_label: None,
        }
    }

    pub fn with_label(text: impl Into<String>, label: &'static str) -> Self {
        Self {
            text: text.into(),
            folded_label: Some(label),
        }
    }
}

/// Adaptive ANSI/OSC/Unicode-aware table with dim headers and hairline rule.
#[derive(Clone, Debug)]
pub struct RichTable {
    columns: Vec<ColumnSpec>,
    rows: Vec<Vec<RichCell>>,
}

impl RichTable {
    pub fn new(columns: Vec<ColumnSpec>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
        }
    }

    pub fn push_row(&mut self, row: Vec<RichCell>) {
        self.rows.push(row);
    }

    pub fn render(&self, caps: StreamCaps, theme: &Theme) -> String {
        if self.columns.is_empty() {
            return String::new();
        }
        let glyphs = Glyphs::for_stream(caps);
        let col_count = self.columns.len();
        let mut widths: Vec<usize> = self
            .columns
            .iter()
            .map(|c| visible_width(c.header))
            .collect();
        for row in &self.rows {
            for (idx, cell) in row.iter().enumerate() {
                if let Some(slot) = widths.get_mut(idx) {
                    *slot = (*slot).max(visible_width(&cell.text));
                }
            }
        }

        // Progressively fold highest-priority columns onto continuation lines
        // until the active main-row columns fit `caps.width`.
        let mut active: Vec<bool> = vec![true; col_count];
        while table_width(&active, &widths) > caps.width {
            let max_pri = self
                .columns
                .iter()
                .enumerate()
                .filter(|(idx, col)| active[*idx] && col.priority > 0)
                .map(|(_, col)| col.priority)
                .max();
            let Some(pri) = max_pri else {
                break;
            };
            for (idx, col) in self.columns.iter().enumerate() {
                if col.priority == pri {
                    active[idx] = false;
                }
            }
        }

        let active_indices: Vec<usize> = active
            .iter()
            .enumerate()
            .filter_map(|(i, &keep)| keep.then_some(i))
            .collect();
        let folded_indices: Vec<usize> = active
            .iter()
            .enumerate()
            .filter_map(|(i, &keep)| (!keep).then_some(i))
            .collect();

        let rendered_width = table_width(&active, &widths)
            .min(caps.width.max(1))
            .min(RULE_MAX_WIDTH);
        let mut out = String::new();

        // Header line + hairline rule.
        let mut header_parts: Vec<String> = Vec::with_capacity(active_indices.len());
        let last_active = active_indices.len().saturating_sub(1);
        for (pos, &idx) in active_indices.iter().enumerate() {
            let col = &self.columns[idx];
            let cell = if pos == last_active && col.align == Align::Left {
                col.header.to_string()
            } else {
                pad_aligned(col.header, widths[idx], col.align)
            };
            header_parts.push(theme.paint(theme.key, &cell));
        }
        out.push_str(&header_parts.join(COLUMN_GUTTER));
        out.push('\n');
        out.push_str(&theme.paint(theme.rule, &glyphs.rule.repeat(rendered_width)));
        out.push('\n');

        // Rows + folded continuation lines.
        for row in &self.rows {
            let mut parts: Vec<String> = Vec::with_capacity(active_indices.len());
            for (pos, &idx) in active_indices.iter().enumerate() {
                let text = row.get(idx).map(|c| c.text.as_str()).unwrap_or("");
                let col = &self.columns[idx];
                if pos == last_active && col.align == Align::Left {
                    parts.push(text.to_string());
                } else {
                    parts.push(pad_aligned(text, widths[idx], col.align));
                }
            }
            out.push_str(&parts.join(COLUMN_GUTTER));
            out.push('\n');

            if !folded_indices.is_empty() {
                let mut extras: Vec<String> = Vec::new();
                for &idx in &folded_indices {
                    if let Some(cell) = row.get(idx) {
                        let plain_val = cell.text.as_str();
                        let label = cell.folded_label.unwrap_or(self.columns[idx].header);
                        if !plain_val.is_empty() && plain_val != "-" {
                            extras.push(format!("{}={plain_val}", theme.paint(theme.key, label)));
                        }
                    }
                }
                if !extras.is_empty() {
                    let prefix = format!("  {} ", theme.paint(theme.neutral, glyphs.branch));
                    let detail = format!("{prefix}{}", extras.join("  "));
                    if visible_width(&detail) <= caps.width {
                        out.push_str(&detail);
                    } else {
                        let hang = visible_width(&prefix);
                        out.push_str(&wrap_hanging_ansi(&detail, caps.width, hang));
                    }
                    out.push('\n');
                }
            }
        }
        out
    }
}

fn table_width(active: &[bool], widths: &[usize]) -> usize {
    let mut sum = 0usize;
    let mut count = 0usize;
    for (&keep, &w) in active.iter().zip(widths) {
        if keep {
            sum += w;
            count += 1;
        }
    }
    sum + COLUMN_GUTTER.len() * count.saturating_sub(1)
}

fn pad_aligned(text: &str, width: usize, align: Align) -> String {
    let visible = visible_width(text);
    if visible >= width {
        return text.to_string();
    }
    let pad = " ".repeat(width - visible);
    match align {
        Align::Left => format!("{text}{pad}"),
        Align::Right => format!("{pad}{text}"),
    }
}
