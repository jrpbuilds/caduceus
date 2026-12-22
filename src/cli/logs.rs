//! `caduceus logs` — print the configured daemon log tail.
//!
//! P6-1/L9 port of the former chat-only `logs` surface (rulings
//! Q4=A): operators keep a daily log-watching command in the
//! standalone binary. The log path comes from the resolved config
//! (`log_path`, default `<state_dir>/processor.log`); rotation
//! bounds its size, so a whole-file read for the tail is safe.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use caduceus::config::Config;
use caduceus::error::{CaduceusError, CaduceusResult};

/// How often `--follow` re-reads the log file for appended bytes.
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) fn run_logs(lines: usize, follow: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let path = config.log_path.clone();
    let mut file = fs::File::open(&path).map_err(|err| read_error(&path, err))?;
    let (tail, offset) = read_tail_lines(&path, &mut file, lines)?;
    let mut stdout = std::io::stdout().lock();
    for line in &tail {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()?;
    if follow {
        follow_log(&path, offset, &mut stdout)?;
    }
    Ok(())
}

fn read_error(path: &Path, err: std::io::Error) -> CaduceusError {
    CaduceusError::Other(format!(
        "cannot read log file {}: {err} (has the daemon run yet?)",
        path.display()
    ))
}

/// Read the last `n` lines from the already-open *file*, returning
/// them plus the follow offset (the number of bytes consumed from
/// this handle). Deriving the tail and the follow start offset
/// from the same read closes the gap where bytes appended between
/// a separate tail read and a fresh `metadata()` call would be
/// silently skipped. A trailing final newline does not produce a
/// phantom empty line. Undecodable bytes render as replacement
/// characters: this is a diagnostic surface, never a stall.
pub(crate) fn read_tail_lines(
    path: &Path,
    file: &mut fs::File,
    n: usize,
) -> CaduceusResult<(Vec<String>, u64)> {
    file.seek(SeekFrom::Start(0))
        .map_err(|err| read_error(path, err))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| read_error(path, err))?;
    let offset = bytes.len() as u64;
    let body = String::from_utf8_lossy(&bytes);
    Ok((tail_lines(&body, n), offset))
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

/// Poll *path* for appended bytes starting at *offset* (the byte
/// count the tail read consumed), printing each new complete
/// line. The offset advances by the bytes actually read — never
/// by a size sampled before the read — so lines appended while a
/// poll is in flight are neither duplicated nor dropped. Bytes
/// are carried across polls in a `Vec<u8>` remainder: a multi-byte
/// character split across writes completes on a later poll, and
/// permanently invalid bytes decode lossily per completed line
/// instead of stalling the follow forever. A truncated/rotated
/// file resets the offset. Runs until the process is signalled
/// (Ctrl-C / SIGTERM default disposition).
fn follow_log(path: &Path, mut offset: u64, stdout: &mut impl Write) -> CaduceusResult<()> {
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
        if size < offset {
            // Rotated or truncated under us: start over.
            offset = 0;
            partial.clear();
        }
        if size == offset {
            continue;
        }
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut chunk = Vec::new();
        let read_result = (&mut file).take(size - offset).read_to_end(&mut chunk);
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
                writeln!(stdout, "{line}")?;
            }
        }
        stdout.flush()?;
    }
}
