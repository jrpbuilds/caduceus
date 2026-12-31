//! ANSI- and OSC-aware visible width calculation and escape stripping.

use anstyle_parse::{Parser, Perform, Utf8Parser};
use unicode_width::UnicodeWidthChar;

struct WidthCounter {
    width: usize,
}

impl Perform for WidthCounter {
    fn print(&mut self, c: char) {
        self.width = self.width.saturating_add(c.width().unwrap_or(0));
    }
}

struct Stripper {
    out: String,
}

impl Perform for Stripper {
    fn print(&mut self, c: char) {
        self.out.push(c);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\r' | b'\t') {
            self.out.push(byte as char);
        }
    }
}

/// Display width of `text` in terminal columns, ignoring CSI/OSC/DCS escapes
/// and measuring wide Unicode characters via `unicode-width`.
pub fn visible_width(text: &str) -> usize {
    let mut parser = Parser::<Utf8Parser>::new();
    let mut counter = WidthCounter { width: 0 };
    for &byte in text.as_bytes() {
        parser.advance(&mut counter, byte);
    }
    counter.width
}

/// Remove CSI, OSC, and other ANSI escape sequences while keeping printable
/// characters, newlines, carriage returns, and tabs.
pub fn strip_ansi(text: &str) -> String {
    let mut parser = Parser::<Utf8Parser>::new();
    let mut stripper = Stripper {
        out: String::with_capacity(text.len()),
    };
    for &byte in text.as_bytes() {
        parser.advance(&mut stripper, byte);
    }
    stripper.out
}
