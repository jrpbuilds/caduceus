//! `caduceus logs` — print the configured daemon log tail.
//!
//! Tails from the end of `log_path` in bounded reverse chunks so an
//! unrotated log file cannot OOM the CLI. `--follow` detects rotation
//! by file identity `(dev, ino)` in addition to size regression.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use caduceus::config::Config;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::ui::logs::{format_log_line, is_multi_day, render_log_footer, render_log_header};
use caduceus::ui::{ColorChoice, LayoutMode, StreamCaps};

/// How often `--follow` re-reads the log file for appended bytes.
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(250);
const TAIL_CHUNK_BYTES: u64 = 64 * 1024;
const MAX_TAIL_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FOLLOW_CHUNK_BYTES: u64 = 1024 * 1024;

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

pub(super) fn run_logs(
    lines: usize,
    follow: bool,
    raw: bool,
    color_choice: ColorChoice,
    caps: StreamCaps,
) -> CaduceusResult<()> {
    if lines == 0 {
        return Err(CaduceusError::Config(
            "caduceus logs: --lines must be >= 1".to_string(),
        ));
    }
    let config = Config::load_for_cli()?;
    let path = config.log_path.clone();
    let mut file = fs::File::open(&path).map_err(|err| read_error(&path, err))?;
    let initial_id = file.metadata().ok().and_then(|m| file_identity(&m));
    let (tail, offset) = read_tail_lines(&path, &mut file, lines)?;
    // Keep piped stdout raw NDJSON even when CLICOLOR_FORCE=1 so `logs | jq`
    // stays unbroken; only explicit `--color always` overrides a pipe.
    let pretty = !raw
        && ((caps.is_tty && caps.layout == LayoutMode::Rich)
            || color_choice == ColorChoice::Always);
    let multi_day = pretty && is_multi_day(&tail);
    let mut stdout = std::io::stdout().lock();
    if pretty && !follow {
        write!(stdout, "{}", render_log_header(&path, tail.len(), caps))?;
    }
    for line in &tail {
        if pretty {
            writeln!(stdout, "{}", format_log_line(line, caps, multi_day))?;
        } else {
            writeln!(stdout, "{line}")?;
        }
    }
    if pretty && !follow {
        write!(stdout, "{}", render_log_footer(caps))?;
    }
    stdout.flush()?;
    if follow {
        follow_log(
            &path,
            offset,
            initial_id,
            &mut stdout,
            pretty,
            caps,
            multi_day,
        )?;
    }
    Ok(())
}

fn read_error(path: &Path, err: std::io::Error) -> CaduceusError {
    CaduceusError::Other(format!(
        "cannot read log file {}: {err} (has the daemon run yet?)",
        path.display()
    ))
}

/// Read the last `n` lines from the end of *file* in bounded reverse
/// chunks without loading an unbounded log into memory. Returns the
/// tail lines plus the byte offset at EOF so `--follow` resumes cleanly.
pub(crate) fn read_tail_lines(
    path: &Path,
    file: &mut fs::File,
    n: usize,
) -> CaduceusResult<(Vec<String>, u64)> {
    let file_len = file
        .seek(SeekFrom::End(0))
        .map_err(|err| read_error(path, err))?;
    if file_len == 0 || n == 0 {
        return Ok((Vec::new(), file_len));
    }

    let floor = file_len.saturating_sub(MAX_TAIL_READ_BYTES);
    let mut pos = file_len;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut newline_count = 0usize;
    // Collect at least `n + 1` newlines (accounts for a trailing '\n').
    let needed_newlines = n.saturating_add(1);

    while pos > floor && newline_count < needed_newlines {
        let start = pos.saturating_sub(TAIL_CHUNK_BYTES).max(floor);
        let to_read = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))
            .map_err(|err| read_error(path, err))?;
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf)
            .map_err(|err| read_error(path, err))?;
        newline_count += buf.iter().filter(|&&b| b == b'\n').count();
        chunks.push(buf);
        pos = start;
    }

    let total_bytes: usize = chunks.iter().map(Vec::len).sum();
    let mut bytes = Vec::with_capacity(total_bytes);
    for chunk in chunks.into_iter().rev() {
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&bytes);
    Ok((tail_lines(&body, n), file_len))
}

fn tail_lines(body: &str, n: usize) -> Vec<String> {
    if n == 0 {
        return Vec::new();
    }
    let mut lines: Vec<&str> = body.lines().collect();
    if lines.len() > n {
        lines = lines.split_off(lines.len() - n);
    }
    lines.into_iter().map(str::to_string).collect()
}

/// Poll *path* for appended bytes starting at *offset*. Detects rotation
/// by file identity `(dev, ino)` as well as size regression so a rotated
/// file that quickly grows past the previous offset is still followed
/// from byte 0.
fn follow_log(
    path: &Path,
    mut offset: u64,
    mut last_identity: Option<(u64, u64)>,
    stdout: &mut impl Write,
    pretty: bool,
    caps: StreamCaps,
    multi_day: bool,
) -> CaduceusResult<()> {
    let mut partial: Vec<u8> = Vec::new();
    loop {
        std::thread::sleep(FOLLOW_POLL_INTERVAL);
        let Ok(mut file) = fs::File::open(path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        let size = meta.len();
        let current_identity = file_identity(&meta);
        let rotated = last_identity.is_some()
            && current_identity.is_some()
            && current_identity != last_identity;
        if rotated || size < offset {
            offset = 0;
            partial.clear();
            last_identity = current_identity;
        }
        if size == offset {
            continue;
        }
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut chunk = Vec::new();
        let to_read = (size - offset).min(MAX_FOLLOW_CHUNK_BYTES);
        let read_result = (&mut file).take(to_read).read_to_end(&mut chunk);
        if read_result.is_err() && chunk.is_empty() {
            continue;
        }
        if chunk.is_empty() {
            continue;
        }
        offset += chunk.len() as u64;
        partial.extend_from_slice(&chunk);
        if let Some(last_newline) = partial.iter().rposition(|byte| *byte == b'\n') {
            let complete: Vec<u8> = partial.drain(..=last_newline).collect();
            let text = String::from_utf8_lossy(&complete);
            for line in text.lines() {
                if pretty {
                    writeln!(stdout, "{}", format_log_line(line, caps, multi_day))?;
                } else {
                    writeln!(stdout, "{line}")?;
                }
            }
        }
        stdout.flush()?;
    }
}
