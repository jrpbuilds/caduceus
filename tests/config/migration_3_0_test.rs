//! Phase 0.1 config migration pre-scan (`migration_3_0`):
//! table completeness against hardcoded expectations, per-key
//! findings, sorting, wrapped unwrap, load-unchanged pinning, and
//! the `doctor --config-check` CLI surface.

use std::collections::BTreeSet;
use std::process::Command;

use caduceus::config::load::read_config_section;
use caduceus::config::migration_3_0::{
    format_migration_report, scan_config_migration_3_0, MigrationFindingKind,
    CADUCEUS_WRAPPER_MESSAGE, REMOVED_IN_3_0, RENAMED_IN_3_0,
};
use caduceus::config::{Config, LoadContext, RawConfig};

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
        "removed — 3.0 review runs in-process or via the OCI binary worker; there is no host worker command"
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
        "removed in 3.0 — trusted_host execution is deleted; configure `sandbox:` for OCI execution (or use the in-process review engine)"
    );
    // The special message is also used when a sandbox: block is
    // present alongside `executor_mode: trusted_host` (#789).
    let findings = scan_yaml(
        "executor_mode: trusted_host\nsandbox:\n  image: registry.example.com/worker@sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
    );
    assert_eq!(findings.len(), 1);
    assert!(
        findings[0]
            .message
            .contains("configure `sandbox:` for OCI execution"),
        "{findings:?}"
    );
    let findings = scan_yaml("executor_mode: oci\n");
    assert_eq!(
        findings[0].message,
        "removed — the default in-process engine needs no `sandbox:` block; `sandbox:` is required only for `review.engine: oci` or when `review:` is omitted"
    );
    let findings = scan_yaml("reduced_containment_acknowledged: true\n");
    assert_eq!(
        findings[0].message,
        "removed — there is no reduced-containment mode; the default in-process engine needs no `sandbox:` block (`sandbox:` is required only for `review.engine: oci` or when `review:` is omitted)"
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
fn wrapper_is_unwrapped_by_read_config_section() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wrapped = dir.path().join("wrapped.yaml");
    std::fs::write(
        &wrapped,
        "model: x\ncaduceus:\n  worker_command: [\"python3\"]\n",
    )
    .expect("write");
    let section = read_config_section(&wrapped).expect("section reads");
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
fn legacy_config_intercepted_at_load_scan_still_reports() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"{}/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         auto_review:\n\
         \x20 enabled: true\n",
        dir.path().display()
    );
    std::fs::write(&path, body).expect("write config");
    // P6-4: the legacy keys are intercepted at load (the scan
    // below still reports them for the migration preview).
    let err = Config::load_from(&path).expect_err("legacy keys intercepted at load");
    let msg = format!("{err}");
    assert!(msg.contains("worker_command: removed"), "got: {msg}");
    assert!(msg.contains("executor_mode: removed"), "got: {msg}");
    assert!(msg.contains("auto_review: renamed to review"), "got: {msg}");
    assert!(msg.contains("auto_review.enabled: removed"), "got: {msg}");

    let section = read_config_section(&path).expect("section reads");
    let findings = scan_config_migration_3_0(&section).expect("scan");
    let found: BTreeSet<&str> = findings.iter().map(|f| f.key.as_str()).collect();
    for expected in [
        "worker_command",
        "reduced_containment_acknowledged",
        "auto_review",
        "auto_review.enabled",
    ] {
        assert!(found.contains(expected), "missing finding for {expected}");
    }
}

#[test]
fn p6_2_removed_keys_hard_fail_at_load_with_named_messages() {
    // Phase 6 P6-2 (#956): each deleted ticket-work key hard-fails
    // Config::from_raw with its named migration message — presence
    // only, values never read, never a generic serde error.
    for (key_line, fragment) in [
        ("archive_on_retry: true", "archive_on_retry: removed"),
        ("attic_retention_days: 30", "attic_retention_days: removed"),
        (
            "comment_ignore_patterns: [\"x\"]",
            "comment_ignore_patterns: removed",
        ),
        ("git_author_email: a@b.c", "git_author_email: removed"),
        ("git_author_name: Bot", "git_author_name: removed"),
        ("max_issues_per_tick: 4", "max_issues_per_tick: removed"),
        (
            "remove_label_on_completion: false",
            "remove_label_on_completion: removed",
        ),
        ("ticket_label_code: bugfix", "ticket_label_code: removed"),
    ] {
        let yaml = format!(
            "{key_line}\nworker_command: [\"python3\", \"/tmp/bridge.py\"]\nreduced_containment_acknowledged: true\n"
        );
        let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
        let err =
            Config::from_raw(raw, &LoadContext::default()).expect_err("removed key must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains(fragment),
            "{key_line}: expected {fragment:?} in: {msg}"
        );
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
        .env_remove("CADUCEUS_CONFIG");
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

use caduceus::config::load::load_config_section_from_env;
use caduceus::config::RawEnv;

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
fn env_chain_no_sources_errors() {
    let home = tempfile::tempdir().expect("tempdir");
    temp_env::with_vars(
        [("HOME", Some(home.path().to_string_lossy().to_string()))],
        || {
            let env = RawEnv {
                ..RawEnv::default()
            };
            let err =
                load_config_section_from_env(&env).expect_err("no usable candidate must fail");
            assert!(
                format!("{err}").contains("no configuration source found"),
                "got: {err}"
            );
        },
    );
}

#[test]
fn env_chain_standalone_resolves_and_matches_loader() {
    let home = tempfile::tempdir().expect("tempdir");
    let state_dir = home.path().join("state");
    let standalone_path = home.path().join(".config/caduceus/config.yaml");
    std::fs::create_dir_all(standalone_path.parent().expect("parent")).expect("mkdirs");
    let body = format!(
        "state_dir: \"{}\"\n\
         watched_repos: [\"owner/repo\"]\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n",
        state_dir.display()
    );
    std::fs::write(&standalone_path, body).expect("write standalone config");
    temp_env::with_vars(
        [
            ("HOME", Some(home.path().to_string_lossy().to_string())),
            ("CADUCEUS_GITHUB_TOKEN", Some("test-token".to_string())),
        ],
        || {
            let env = RawEnv {
                ..RawEnv::default()
            };
            let (path, section) =
                load_config_section_from_env(&env).expect("standalone section resolves");
            assert_eq!(path, standalone_path);
            assert_eq!(
                section.get("state_dir").and_then(|v| v.as_str()),
                Some(state_dir.to_string_lossy().as_ref())
            );
            // Mirror property: the daemon loader picks the same file.
            let cfg = Config::load_with_context(&env).expect("loader resolves same candidate");
            assert_eq!(cfg.state_dir, state_dir);
        },
    );
}

fn load_yaml_body(
    dir: &std::path::Path,
    body: &str,
) -> Result<Config, caduceus::error::CaduceusError> {
    let path = dir.join("config.yaml");
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

#[test]
fn removed_keys_hard_fail_at_load_with_named_messages() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (key_line, fragment) in [
        ("archive_on_retry: true", "archive_on_retry: removed"),
        ("attic_retention_days: 30", "attic_retention_days: removed"),
        (
            "comment_ignore_patterns: [\"x\"]",
            "comment_ignore_patterns: removed",
        ),
        ("executor_mode: oci", "executor_mode: removed"),
        ("executor_mode:", "executor_mode: removed"),
        ("git_author_email: a@b.c", "git_author_email: removed"),
        ("git_author_name: Bot", "git_author_name: removed"),
        ("max_issues_per_tick: 4", "max_issues_per_tick: removed"),
        (
            "reduced_containment_acknowledged: true",
            "reduced_containment_acknowledged: removed",
        ),
        (
            "reduced_containment_acknowledged:",
            "reduced_containment_acknowledged: removed",
        ),
        (
            "remove_label_on_completion: false",
            "remove_label_on_completion: removed",
        ),
        ("ticket_label_code: bugfix", "ticket_label_code: removed"),
        ("worker_command: [\"python3\"]", "worker_command: removed"),
        ("worker_command:", "worker_command: removed"),
        (
            "worker_env_allowlist: [\"X\"]",
            "worker_env_allowlist: removed",
        ),
        ("worker_env_allowlist:", "worker_env_allowlist: removed"),
        (
            "workdir_base: /tmp/w",
            "workdir_base: removed — review worktrees live under repo_storage_root",
        ),
    ] {
        let err = load_yaml_body(dir.path(), &format!("{key_line}\n"))
            .expect_err("removed key must fail at load");
        let msg = format!("{err}");
        assert!(
            msg.contains(fragment),
            "{key_line}: expected {fragment:?} in: {msg}"
        );
    }
    // trusted_host keeps its special message at load.
    let err = load_yaml_body(dir.path(), "executor_mode: trusted_host\n")
        .expect_err("trusted_host must fail at load");
    let msg = format!("{err}");
    assert!(msg.contains("executor_mode: removed in 3.0"), "got: {msg}");
    assert!(
        msg.contains("trusted_host execution is deleted"),
        "got: {msg}"
    );
    // github_token keeps its rung message at load, and
    // the value is never echoed.
    let err = load_yaml_body(dir.path(), "github_token: secret-value\n")
        .expect_err("github_token must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains(caduceus::config::GITHUB_TOKEN_RUNG_REMOVED_MESSAGE),
        "got: {msg}"
    );
    assert!(!msg.contains("secret-value"), "got: {msg}");
}

#[test]
fn renamed_keys_hard_fail_at_load_with_named_messages() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (key_line, fragment) in [
        (
            "worker_timeout_seconds: 60",
            "worker_timeout_seconds: renamed to run_timeout_seconds",
        ),
        (
            "max_retries_per_issue: 3",
            "max_retries_per_issue: renamed to max_attempts_per_review",
        ),
        (
            "worker_instruction: focus",
            "worker_instruction: renamed to review.instruction",
        ),
        (
            "auto_review:\n  engine: oci",
            "auto_review: renamed to review",
        ),
    ] {
        let err = load_yaml_body(dir.path(), &format!("{key_line}\n"))
            .expect_err("renamed key must fail at load");
        let msg = format!("{err}");
        assert!(
            msg.contains(fragment),
            "{key_line}: expected {fragment:?} in: {msg}"
        );
    }
    // The legacy block's dropped enabled key is named separately.
    let err = load_yaml_body(dir.path(), "auto_review:\n  enabled: true\n")
        .expect_err("legacy enabled must fail at load");
    let msg = format!("{err}");
    assert!(msg.contains("auto_review: renamed to review"), "got: {msg}");
    assert!(msg.contains("auto_review.enabled: removed"), "got: {msg}");
    // The new block's enabled key is dropped the same way:
    // presence enables review, there is no enabled switch.
    let err = load_yaml_body(dir.path(), "review:\n  enabled: true\n")
        .expect_err("review.enabled must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.enabled: removed — review.enabled is dropped"),
        "got: {msg}"
    );
    // A non-boolean enabled value still surfaces the named message,
    // not a generic type error.
    let err = load_yaml_body(dir.path(), "review:\n  enabled: \"yes\"\n")
        .expect_err("review.enabled string must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.enabled: removed — review.enabled is dropped"),
        "got: {msg}"
    );
}

#[test]
fn review_enabled_is_a_dropped_scan_finding() {
    let findings = scan_yaml("review:\n  enabled: true\n");
    assert_eq!(
        keys(&findings),
        vec![("review.enabled", MigrationFindingKind::Removed)]
    );
}

#[test]
fn load_matrix_flat_accepted_wrapped_rejected_nested_sections_identical() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    let flat = format!(
        "state_dir: \"{}\"\n\
         watched_repos: [\"owner/repo\"]\n\
         run_timeout_seconds: 42\n\
         max_attempts_per_review: 5\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         review:\n\
         \x20 engine: oci\n\
         \x20 instruction: \"focus\"\n\
         github_app:\n\
         \x20 app_id: 123\n\
         \x20 private_key_path: \"/tmp/app.pem\"\n",
        state_dir.display()
    );
    let cfg = load_yaml_body(dir.path(), &flat).expect("flat 3.0 config loads");
    assert_eq!(cfg.run_timeout_seconds, 42);
    assert_eq!(cfg.max_attempts_per_review, 5);
    let review = cfg.review().expect("review block present");
    assert_eq!(review.instruction, "focus");
    assert_eq!(review.engine, caduceus::config::ReviewEngine::Oci);
    assert_eq!(cfg.sandbox().image, VALID_IMAGE);
    assert_eq!(
        cfg.github_app.as_ref().expect("github_app block").app_id,
        123
    );

    // A bare `review:` (YAML null) resolves identically to
    // `review: {}`, with and without a sandbox section.
    for (bare_body, empty_body) in [
        (
            format!(
                "state_dir: \"{}\"\n\
                 sandbox:\n\
                 \x20 image: \"{VALID_IMAGE}\"\n\
                 review:\n",
                state_dir.display()
            ),
            format!(
                "state_dir: \"{}\"\n\
                 sandbox:\n\
                 \x20 image: \"{VALID_IMAGE}\"\n\
                 review: {{}}\n",
                state_dir.display()
            ),
        ),
        (
            format!("state_dir: \"{}\"\nreview:\n", state_dir.display()),
            format!("state_dir: \"{}\"\nreview: {{}}\n", state_dir.display()),
        ),
    ] {
        let bare_cfg = load_yaml_body(dir.path(), &bare_body).expect("bare review loads");
        let empty_cfg = load_yaml_body(dir.path(), &empty_body).expect("empty review loads");
        assert_eq!(
            serde_json::to_value(&bare_cfg).expect("serialize bare cfg"),
            serde_json::to_value(&empty_cfg).expect("serialize empty cfg")
        );
        let bare_review = bare_cfg.review().expect("bare review block present");
        assert_eq!(
            bare_review.engine,
            caduceus::config::ReviewEngine::InProcess
        );
        assert_eq!(bare_review.instruction, "");
    }

    // Wrapped shape (only the heading) is a named migration error.
    let wrapped_body: String = flat
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let wrapped = format!("caduceus:\n{wrapped_body}\n");
    let err = load_yaml_body(dir.path(), &wrapped).expect_err("wrapped shape must fail");
    let msg = format!("{err}");
    assert_eq!(
        CADUCEUS_WRAPPER_MESSAGE,
        "removed — the top-level `caduceus:` wrapper is cut in 3.0; flatten the file \
         (nested sections such as `review:`, `sandbox:`, and `github_app:` are unchanged)"
    );
    assert_eq!(
        msg,
        "caduceus configuration error: caduceus: removed — the top-level `caduceus:` wrapper is \
         cut in 3.0; flatten the file (nested sections such as `review:`, `sandbox:`, and \
         `github_app:` are unchanged)"
    );
}

#[test]
fn cli_config_check_reports_wrapper_and_renamed_findings() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Wrapped legacy file: doctor lists the wrapper heading
    // alongside the inner findings (load rejects the same file).
    let wrapped = dir.path().join("wrapped.yaml");
    std::fs::write(&wrapped, "caduceus:\n  worker_command: [\"python3\"]\n").expect("write");
    let out = run_doctor_config_check(&wrapped, true, Some("test-model"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let found: Vec<&str> = doc["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .map(|f| f["key"].as_str().expect("key"))
        .collect();
    assert!(found.contains(&"caduceus"), "findings: {found:?}");
    assert!(found.contains(&"worker_command"), "findings: {found:?}");

    // Renamed legacy block: doctor reports the rename (load
    // hard-fails the same file with the named message).
    let legacy = dir.path().join("legacy.yaml");
    std::fs::write(&legacy, "auto_review:\n  enabled: true\n").expect("write");
    let out = run_doctor_config_check(&legacy, true, Some("test-model"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let renamed = doc["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .find(|f| f["key"] == "auto_review")
        .expect("auto_review finding");
    assert_eq!(renamed["kind"], "renamed");
    let err = load_yaml_body(dir.path(), "auto_review:\n  enabled: true\n")
        .expect_err("renamed block must fail at load");
    assert!(format!("{err}").contains("auto_review: renamed to review"));

    // Clean 3.0 file: no findings, exit 0.
    let clean = dir.path().join("clean.yaml");
    std::fs::write(&clean, "watched_repos: []\nreview: {}\n").expect("write");
    let out = run_doctor_config_check(&clean, false, Some("test-model"));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no 3.0 migration issues"), "{stdout}");
}

#[test]
fn cli_config_check_reports_bare_caduceus_wrapper() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bare = dir.path().join("bare.yaml");
    std::fs::write(&bare, "caduceus:\n").expect("write");
    let out = run_doctor_config_check(&bare, true, Some("test-model"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let findings = doc["findings"].as_array().expect("findings");
    assert_eq!(findings.len(), 1, "findings: {findings:?}");
    assert_eq!(findings[0]["key"], "caduceus");
    assert_eq!(findings[0]["kind"], "removed");
    assert_eq!(findings[0]["message"], CADUCEUS_WRAPPER_MESSAGE);
}
