//! `--generate-man` renders the roff man page and stays hidden.
//!
//! OS packaging installs a `caduceus.1` generated from the shipped
//! binary, so the flag must print a real man page (title block plus
//! the command name) to stdout, exit 0, and never appear in
//! `--help` output.

use std::process::{Command, Stdio};

fn run_binary(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env_remove("RUST_LOG")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus")
}

#[test]
fn generate_man_prints_roff_page_and_exits_zero() {
    let output = run_binary(&["--generate-man"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`caduceus --generate-man` must exit 0; got {:?}\nstderr: {stderr}",
        output.status,
    );
    assert!(
        stdout.contains(".TH"),
        "man page must start with a roff title block; got: {stdout:?}"
    );
    assert!(
        stdout.contains("caduceus"),
        "man page must name the command; got: {stdout:?}"
    );
}

#[test]
fn generate_man_flag_is_hidden_from_help() {
    let output = run_binary(&["--help"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "`caduceus --help` must exit 0");
    assert!(
        !stdout.contains("generate-man"),
        "--generate-man must stay hidden from --help; got: {stdout:?}"
    );
}
