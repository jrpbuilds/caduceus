//! Phase 0.1 config migration pre-scan (`migration_3_0`):
//! table completeness against hardcoded expectations, per-key
//! findings, sorting, Hermes unwrap, load-unchanged pinning, and
//! the `doctor --config-check` CLI surface.

use std::collections::BTreeSet;
use std::process::Command;

use caduceus::config::load::read_config_section;
use caduceus::config::migration_3_0::{
    format_migration_report, scan_config_migration_3_0, MigrationFindingKind, REMOVED_IN_3_0,
    RENAMED_IN_3_0,
};
use caduceus::config::Config;

fn scan_yaml(text: &str) -> Vec<caduceus::config::migration_3_0::MigrationFinding> {
    let value: serde_yaml::Value = serde_yaml::from_str(text).expect("test YAML parses");
    scan_config_migration_3_0(&value).expect("scan succeeds")
}

fn keys(
    findings: &[caduceus::config::migration_3_0::MigrationFinding],
) -> Vec<(&str, MigrationFindingKind)> {
    findings.iter().map(|f| (f.key.as_str(), f.kind)).collect()
}

#[test]
fn tables_match_hardcoded_expectations() {
    let expected_removed: BTreeSet<&str> = [
        "archive_on_retry",
        "attic_retention_days",
        "comment_ignore_patterns",
        "executor_mode",
        "github_token",
        "git_author_email",
        "git_author_name",
        "max_issues_per_tick",
        "reduced_containment_acknowledged",
        "remove_label_on_completion",
        "ticket_label_code",
        "worker_command",
        "worker_env_allowlist",
        "workdir_base",
    ]
    .into_iter()
    .collect();
    let actual_removed: BTreeSet<&str> = REMOVED_IN_3_0.iter().map(|(k, _)| *k).collect();
    assert_eq!(actual_removed, expected_removed);

    let expected_renamed: BTreeSet<(&str, &str)> = [
        ("auto_review", "review"),
        ("max_retries_per_issue", "max_attempts_per_review"),
        ("worker_instruction", "review.instruction"),
        ("worker_timeout_seconds", "run_timeout_seconds"),
    ]
    .into_iter()
    .collect();
    let actual_renamed: BTreeSet<(&str, &str)> =
        RENAMED_IN_3_0.iter().map(|(o, n, _)| (*o, *n)).collect();
    assert_eq!(actual_renamed, expected_renamed);
}

#[test]
fn each_removed_key_yields_one_removed_finding() {
    for (key, _) in REMOVED_IN_3_0.iter() {
        let findings = scan_yaml(&format!("{key}: true\n"));
        assert_eq!(
            keys(&findings),
            vec![(*key, MigrationFindingKind::Removed)],
            "key {key}"
        );
    }
    let findings = scan_yaml("worker_command: [\"python3\"]\n");
    assert_eq!(
        findings[0].message,
        "removed — 3.0 runs the LLM in-process (set CADUCEUS_LLM_MODEL)"
    );
    let findings = scan_yaml("github_token: secret\n");
    assert_eq!(
        findings[0].message,
        "removed — never store tokens in YAML; auth comes from the environment / GitHub App"
    );
    // Values are never echoed into findings.
    assert!(!findings[0].message.contains("secret"));
}

#[test]
fn executor_mode_trusted_host_gets_special_message() {
    let findings = scan_yaml("executor_mode: trusted_host\n");
    assert_eq!(findings.len(), 1);
    assert_eq!(
        findings[0].message,
        "removed in 3.0 — trusted_host is removed in the 3.0 target state; it is still the default today and sandbox: has no effect under it today (configure sandbox: with executor_mode: oci)"
    );
    // The sandbox: inertness under trusted_host is stated also when a
    // sandbox: block is present (#789).
    let findings = scan_yaml(
        "executor_mode: trusted_host\nsandbox:\n  image: registry.example.com/worker@sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
    );
    assert_eq!(findings.len(), 1);
    assert!(
        findings[0]
            .message
            .contains("sandbox: has no effect under it today"),
        "{findings:?}"
    );
    let findings = scan_yaml("executor_mode: oci\n");
    assert_eq!(
        findings[0].message,
        "removed — 3.0 review is OCI-only; sandbox: is required"
    );
}

#[test]
fn each_renamed_key_yields_one_renamed_finding() {
    for (old, new, _) in RENAMED_IN_3_0.iter() {
        let findings = scan_yaml(&format!("{old}: true\n"));
        assert_eq!(
            keys(&findings),
            vec![(*old, MigrationFindingKind::Renamed)],
            "key {old}"
        );
        assert!(
            findings[0].message.contains(new),
            "message for {old} must name {new}: {}",
            findings[0].message
        );
    }
}

#[test]
fn auto_review_enabled_is_a_separate_dropped_finding() {
    let findings = scan_yaml("auto_review:\n  enabled: true\n");
    assert_eq!(
        keys(&findings),
        vec![
            ("auto_review", MigrationFindingKind::Renamed),
            ("auto_review.enabled", MigrationFindingKind::Removed),
        ]
    );
    let findings = scan_yaml("auto_review:\n  publication_mode: update\n");
    assert_eq!(
        keys(&findings),
        vec![("auto_review", MigrationFindingKind::Renamed)]
    );
}

#[test]
fn clean_and_unknown_keys_produce_no_findings() {
    assert!(scan_yaml("watched_repos: []\nstate_dir: /tmp/state\n").is_empty());
    assert!(scan_yaml("bogus_key: 1\n").is_empty());
    assert_eq!(
        format_migration_report(&[]),
        "config: no 3.0 migration issues found"
    );
}

#[test]
fn scan_requires_a_mapping_section() {
    let value: serde_yaml::Value = serde_yaml::from_str("- a\n- b\n").expect("parses");
    assert!(scan_config_migration_3_0(&value).is_err());
}

#[test]
fn hermes_wrapper_is_unwrapped_by_read_config_section() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hermes = dir.path().join("hermes.yaml");
    std::fs::write(
        &hermes,
        "model: x\ncaduceus:\n  worker_command: [\"python3\"]\n",
    )
    .expect("write");
    let section = read_config_section(&hermes).expect("section reads");
    let findings = scan_config_migration_3_0(&section).expect("scan");
    assert_eq!(
        keys(&findings),
        vec![("worker_command", MigrationFindingKind::Removed)]
    );

    let standalone = dir.path().join("standalone.yaml");
    std::fs::write(&standalone, "worker_command: [\"python3\"]\n").expect("write");
    let section = read_config_section(&standalone).expect("section reads");
    let findings = scan_config_migration_3_0(&section).expect("scan");
    assert_eq!(
        keys(&findings),
        vec![("worker_command", MigrationFindingKind::Removed)]
    );
}

#[test]
fn findings_are_sorted_by_key() {
    let findings = scan_yaml(
        "workdir_base: /tmp/w\nticket_label_code: autofix\nauto_review:\n  enabled: true\narchive_on_retry: false\n",
    );
    let found: Vec<&str> = findings.iter().map(|f| f.key.as_str()).collect();
    let mut sorted = found.clone();
    sorted.sort();
    assert_eq!(found, sorted);
}

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

#[test]
fn legacy_valid_config_still_loads_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"{}/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         ticket_label_code: autofix\n\
         executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         auto_review:\n\
         \x20 enabled: true\n",
        dir.path().display()
    );
    std::fs::write(&path, body).expect("write config");
    // Preview only: load is unchanged.
    let cfg = Config::load_from(&path).expect("valid 2.x config still loads");
    assert_eq!(cfg.ticket_label_code, "autofix");

    let section = read_config_section(&path).expect("section reads");
    let findings = scan_config_migration_3_0(&section).expect("scan");
    let found: BTreeSet<&str> = findings.iter().map(|f| f.key.as_str()).collect();
    for expected in [
        "worker_command",
        "ticket_label_code",
        "reduced_containment_acknowledged",
        "auto_review",
        "auto_review.enabled",
    ] {
        assert!(found.contains(expected), "missing finding for {expected}");
    }
}

fn run_doctor_config_check(
    config_path: &std::path::Path,
    json: bool,
    llm_model: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.args(["doctor", "--config-check", "--config"])
        .arg(config_path)
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("HERMES_HOME");
    if json {
        cmd.arg("--json");
    }
    match llm_model {
        Some(m) => {
            cmd.env("CADUCEUS_LLM_MODEL", m);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_MODEL");
        }
    }
    cmd.output().expect("doctor --config-check runs")
}

#[test]
fn cli_config_check_exit_codes_output_and_warning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("legacy.yaml");
    std::fs::write(&legacy, "worker_command: [\"python3\"]\n").expect("write");
    let clean = dir.path().join("clean.yaml");
    std::fs::write(&clean, "watched_repos: []\n").expect("write");

    // Findings => exit 1, key named, LLM warning present when unset.
    let out = run_doctor_config_check(&legacy, false, None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("worker_command"), "{stdout}");
    assert!(stdout.contains("CADUCEUS_LLM_MODEL is not set"), "{stdout}");

    // Clean + model set => exit 0, no warning.
    let out = run_doctor_config_check(&clean, false, Some("test-model"));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no 3.0 migration issues"), "{stdout}");
    assert!(
        !stdout.contains("CADUCEUS_LLM_MODEL is not set"),
        "{stdout}"
    );

    // JSON envelope carries findings/warnings.
    let out = run_doctor_config_check(&legacy, true, None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(doc["findings"][0]["key"], "worker_command");
    assert_eq!(doc["findings"][0]["kind"], "removed");
    assert_eq!(doc["warnings"].as_array().expect("warnings").len(), 1);
}

// --- load_config_section_from_env precedence (barkley warning) ---

use caduceus::config::load::load_config_section_from_env;
use caduceus::config::RawEnv;

fn write_standalone(home: &std::path::Path, state_dir: &str) -> std::path::PathBuf {
    let path = home.join(".config/caduceus/config.yaml");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdirs");
    std::fs::write(&path, format!("state_dir: \"{state_dir}\"\n")).expect("write standalone");
    path
}

fn write_hermes(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).expect("mkdir hermes");
    let path = dir.join("config.yaml");
    std::fs::write(&path, body).expect("write hermes config");
    path
}

#[test]
fn env_chain_explicit_missing_file_is_hard_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.yaml");
    let env = RawEnv {
        caduceus_config: Some(missing.to_string_lossy().to_string()),
        ..RawEnv::default()
    };
    let err = load_config_section_from_env(&env).expect_err("missing explicit config must fail");
    assert!(
        format!("{err}").contains("but the file is missing"),
        "got: {err}"
    );
}

#[test]
fn env_chain_hermes_without_section_falls_through_to_standalone() {
    let home = tempfile::tempdir().expect("tempdir");
    let hermes = tempfile::tempdir().expect("tempdir");
    let standalone = write_standalone(home.path(), "/standalone-state");
    write_hermes(hermes.path(), "model: some-model\n");
    temp_env::with_vars(
        [("HOME", Some(home.path().to_string_lossy().to_string()))],
        || {
            let env = RawEnv {
                hermes_home: Some(hermes.path().to_string_lossy().to_string()),
                ..RawEnv::default()
            };
            let (path, section) =
                load_config_section_from_env(&env).expect("standalone fall-through resolves");
            assert_eq!(path, standalone);
            assert_eq!(
                section.get("state_dir").and_then(|v| v.as_str()),
                Some("/standalone-state")
            );
        },
    );
}

#[test]
fn env_chain_hermes_without_section_and_no_standalone_errors() {
    let home = tempfile::tempdir().expect("tempdir");
    let hermes = tempfile::tempdir().expect("tempdir");
    write_hermes(hermes.path(), "model: some-model\n");
    temp_env::with_vars(
        [("HOME", Some(home.path().to_string_lossy().to_string()))],
        || {
            let env = RawEnv {
                hermes_home: Some(hermes.path().to_string_lossy().to_string()),
                ..RawEnv::default()
            };
            let err =
                load_config_section_from_env(&env).expect_err("no usable candidate must fail");
            assert!(
                format!("{err}")
                    .contains("Hermes config has no 'caduceus:' section and standalone config"),
                "got: {err}"
            );
        },
    );
}

#[test]
fn env_chain_hermes_section_preferred_and_matches_loader() {
    let home = tempfile::tempdir().expect("tempdir");
    let hermes = tempfile::tempdir().expect("tempdir");
    let standalone_state = home.path().join("standalone-state");
    write_standalone(home.path(), &standalone_state.to_string_lossy());
    let hermes_state = hermes.path().join("hermes-state");
    let body = format!(
        "caduceus:\n\
         \x20 worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         \x20 state_dir: \"{}\"\n\
         \x20 reduced_containment_acknowledged: true\n\
         \x20 watched_repos: [\"owner/repo\"]\n\
         \x20 executor_mode: oci\n\
         \x20 sandbox:\n\
         \x20\x20 image: \"{VALID_IMAGE}\"\n",
        hermes_state.display()
    );
    let hermes_path = write_hermes(hermes.path(), &body);
    temp_env::with_vars(
        [
            ("HOME", Some(home.path().to_string_lossy().to_string())),
            ("CADUCEUS_GITHUB_TOKEN", Some("test-token".to_string())),
        ],
        || {
            let env = RawEnv {
                hermes_home: Some(hermes.path().to_string_lossy().to_string()),
                ..RawEnv::default()
            };
            let (path, section) =
                load_config_section_from_env(&env).expect("hermes section resolves");
            assert_eq!(path, hermes_path);
            assert_eq!(
                section.get("state_dir").and_then(|v| v.as_str()),
                Some(hermes_state.to_string_lossy().as_ref())
            );
            // Mirror property: the daemon loader picks the same file.
            let cfg = Config::load_with_context(&env).expect("loader resolves same candidate");
            assert_eq!(cfg.state_dir, hermes_state);
        },
    );
}
