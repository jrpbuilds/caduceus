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
    let tail = read_tail_lines(&path, lines)?;
    let mut stdout = std::io::stdout().lock();
    for line in &tail {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()?;
    if follow {
        follow_log(&path, &mut stdout)?;
    }
    Ok(())
}

/// Read the last `n` lines of the file at *path*. A trailing final
/// newline does not produce a phantom empty line. Missing or
/// unreadable files are a named error, never an empty success.
pub(crate) fn read_tail_lines(path: &Path, n: usize) -> CaduceusResult<Vec<String>> {
    let body = fs::read_to_string(path).map_err(|err| {
        CaduceusError::Other(format!(
            "cannot read log file {}: {err} (has the daemon run yet?)",
            path.display()
        ))
    })?;
    Ok(tail_lines(&body, n))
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

/// Poll *path* for appended bytes, printing each new complete line.
/// A truncated/rotated file resets the offset. Runs until the
/// process is signalled (Ctrl-C / SIGTERM default disposition).
fn follow_log(path: &Path, stdout: &mut impl Write) -> CaduceusResult<()> {
    let mut offset = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let mut partial = String::new();
    loop {
        std::thread::sleep(FOLLOW_POLL_INTERVAL);
        let Ok(mut file) = fs::File::open(path) else {
            continue;
        };
        let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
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
        let mut chunk = String::new();
        if file.read_to_string(&mut chunk).is_err() {
            continue;
        }
        offset = size;
        partial.push_str(&chunk);
        let mut start = 0;
        for (idx, byte) in partial.bytes().enumerate() {
            if byte == b'\n' {
                writeln!(stdout, "{}", &partial[start..idx])?;
                start = idx + 1;
            }
        }
        partial.drain(..start);
        stdout.flush()?;
    }
}
