//! Lab profile schema and eligibility matrix.
//!
//! Pins: absent `lab:` block resolves to `None`; a valid profile
//! resolves every field; malformed/unwatched keys, bad image refs,
//! missing commands/ceilings/effort, repo-relative argv[0], unknown
//! sourcing keys, and test-phase network egress refuse at load
//! naming the field; fork eligibility is independent of the review
//! fork policy; lab resources never come from `sandbox.resources`.
//!
//! Ceiling numbers below are load-shape fixtures only (1/2/3
//! seconds prove presence parses); they are not operator guidance.

use caduceus::config::{Config, LabCeilings, LabEffort, OciPullPolicy, SandboxNetwork};
use caduceus::github::fork_gate::ForkStatus;
use caduceus::infra::error::CaduceusError;

fn valid_image() -> String {
    format!("caduceus-lab@sha256:{}", "a".repeat(64))
}

fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

/// One valid profile body (6-space field indent) for *slug*.
fn profile_block(slug: &str) -> String {
    format!(
        "    {slug}:\n\
         \x20     image: \"{}\"\n\
         \x20     setup_commands:\n\
         \x20       - [\"composer\", \"install\", \"--no-interaction\"]\n\
         \x20     test_command: [\"vendor/bin/phpunit\"]\n\
         \x20     network:\n\
         \x20       setup: unrestricted\n\
         \x20       test: none\n\
         \x20     ceilings:\n\
         \x20       setup_wall_seconds: 1\n\
         \x20       test_wall_seconds: 2\n\
         \x20       repro_wall_seconds: 3\n\
         \x20     resources:\n\
         \x20       cpus: 1.5\n\
         \x20       memory_mb: 1024\n\
         \x20       pids: 128\n\
         \x20       tmpfs_mb: 128\n\
         \x20       shm_mb: 32\n\
         \x20     effort: high\n",
        valid_image()
    )
}

fn lab_block(fork_allow: Option<&str>, profiles: &str) -> String {
    let fork = match fork_allow {
        Some(list) => format!("  fork_policy:\n    allow_fork_prs: [{list}]\n"),
        None => String::new(),
    };
    format!("lab:\n{fork}  profiles:\n{profiles}")
}

fn config_with_lab(lab: &str) -> String {
    format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\", \"other/repo\"]\n\
         {lab}"
    )
}

fn valid_body() -> String {
    config_with_lab(&lab_block(
        Some("\"owner/repo\""),
        &profile_block("owner/repo"),
    ))
}

fn assert_rejected_with(body: &str, fragments: &[&str]) {
    let err = load(body).expect_err("config must be rejected");
    // Resolution failures arrive as Config; serde shape failures
    // (unknown fields, bad enum tokens) arrive as Yaml.
    let msg = match &err {
        CaduceusError::Config(msg) => msg.clone(),
        CaduceusError::Yaml(e) => e.to_string(),
        other => panic!("expected CaduceusError::Config/Yaml; got: {other:?}"),
    };
    for fragment in fragments {
        assert!(
            msg.contains(fragment),
            "error {msg:?} must mention {fragment:?}"
        );
    }
}

fn profile_block_without_resources(slug: &str) -> String {
    let block = profile_block(slug);
    let mut removing = false;
    let mut kept: Vec<&str> = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed == "resources:" {
            removing = true;
            continue;
        }
        if removing && trimmed.starts_with("effort:") {
            removing = false;
        }
        if !removing {
            kept.push(line);
        }
    }
    kept.join("\n") + "\n"
}

fn lab_eligible(cfg: &Config, repo: &str, status: &ForkStatus) -> bool {
    cfg.lab().is_some_and(|lab| lab.lab_eligible(repo, status))
}

#[test]
fn absent_lab_block_resolves_none() {
    let cfg = load(&config_with_lab("")).expect("pre-existing config shape loads");
    assert!(cfg.lab().is_none(), "absent lab block must resolve to None");
    let root = tempfile::tempdir().expect("tempdir");
    assert!(Config::test_defaults(root.path()).lab().is_none());
}

#[test]
fn valid_profile_resolves_every_field() {
    let cfg = load(&valid_body()).expect("valid lab config loads");
    let lab = cfg.lab().expect("lab block present");
    assert!(lab.fork_policy.is_allowed("owner/repo"));
    assert!(!lab.fork_policy.is_allowed("other/repo"));
    let profile = lab
        .profile_for("owner/repo")
        .expect("profile for watched repo");
    assert_eq!(profile.image, valid_image());
    assert_eq!(profile.pull_policy, OciPullPolicy::IfMissing);
    assert_eq!(
        profile.setup_commands,
        vec![vec![
            "composer".to_string(),
            "install".to_string(),
            "--no-interaction".to_string()
        ]]
    );
    assert_eq!(profile.test_command, vec!["vendor/bin/phpunit".to_string()]);
    assert_eq!(profile.network.setup, SandboxNetwork::Unrestricted);
    assert_eq!(profile.network.test, SandboxNetwork::None);
    assert_eq!(
        profile.ceilings,
        LabCeilings {
            setup_wall_seconds: 1,
            test_wall_seconds: 2,
            repro_wall_seconds: 3,
        }
    );
    assert_eq!(profile.resources.cpus, 1.5);
    assert_eq!(profile.resources.memory_mb, 1024);
    assert_eq!(profile.resources.pids, 128);
    assert_eq!(profile.resources.tmpfs_mb, 128);
    assert_eq!(profile.resources.shm_mb, 32);
    assert_eq!(profile.effort, LabEffort::High);
    assert!(lab.profile_for("other/repo").is_none());
}

#[test]
fn explicit_pull_policy_resolves() {
    let body = valid_body().replace(
        "      test_command:",
        "      pull_policy: always\n      test_command:",
    );
    let cfg = load(&body).expect("config loads");
    let profile = cfg
        .lab()
        .expect("lab present")
        .profile_for("owner/repo")
        .expect("profile present");
    assert_eq!(profile.pull_policy, OciPullPolicy::Always);
}

#[test]
fn unwatched_profile_key_is_rejected() {
    let body = config_with_lab(&lab_block(None, &profile_block("stranger/repo")));
    assert_rejected_with(
        &body,
        &[
            "lab.profiles lists 'stranger/repo' which is not in watched_repos",
            "stranger/repo",
        ],
    );
}

#[test]
fn malformed_profile_keys_are_rejected() {
    for slug in ["owner", "owner//repo", "/repo", "owner/"] {
        let body = config_with_lab(&lab_block(None, &profile_block(slug)));
        assert_rejected_with(&body, &["lab.profiles", "malformed slug"]);
    }
}

#[test]
fn missing_image_is_rejected_naming_the_profile() {
    let image_line = format!("      image: \"{}\"\n", valid_image());
    let body = valid_body().replace(&image_line, "");
    assert_rejected_with(&body, &["lab.profiles.owner/repo.image is required"]);
}

#[test]
fn tag_only_and_bad_digest_images_are_rejected() {
    let tag_only = valid_body().replace(&valid_image(), "caduceus-lab:latest");
    assert_rejected_with(
        &tag_only,
        &["lab.profiles.owner/repo.image", "name@sha256:<64 hex>"],
    );
    let short_digest = format!("caduceus-lab@sha256:{}", "a".repeat(32));
    let short = valid_body().replace(&valid_image(), &short_digest);
    assert_rejected_with(&short, &["exactly 64 hex chars"]);
    let wrong_algo_digest = format!("caduceus-lab@sha512:{}", "a".repeat(64));
    let wrong_algo = valid_body().replace(&valid_image(), &wrong_algo_digest);
    assert_rejected_with(&wrong_algo, &["must use the sha256 algorithm"]);
}

#[test]
fn missing_or_empty_test_command_is_rejected() {
    let test_line = "      test_command: [\"vendor/bin/phpunit\"]\n";
    let empty = valid_body().replace(test_line, "      test_command: []\n");
    assert_rejected_with(
        &empty,
        &["lab.profiles.owner/repo.test_command is required"],
    );
    let absent = valid_body().replace(test_line, "");
    assert_rejected_with(
        &absent,
        &["lab.profiles.owner/repo.test_command is required"],
    );
}

#[test]
fn empty_argv_element_is_rejected() {
    let body = valid_body().replace("[\"vendor/bin/phpunit\"]", "[\"vendor/bin/phpunit\", \"\"]");
    assert_rejected_with(&body, &["test_command[1] must not be empty"]);
}

#[test]
fn repo_relative_argv0_is_rejected() {
    for argv0 in ["./tools/test.sh", "../tools/test.sh"] {
        let body = valid_body().replace("[\"vendor/bin/phpunit\"]", &format!("[\"{argv0}\"]"));
        assert_rejected_with(&body, &["test_command[0]", "repo-relative"]);
    }
    let setup_body = valid_body().replace(
        "[\"composer\", \"install\", \"--no-interaction\"]",
        "[\"./setup.sh\"]",
    );
    assert_rejected_with(&setup_body, &["setup_commands[0][0]", "repo-relative"]);
    let empty_setup = valid_body().replace(
        "      setup_commands:\n        - [\"composer\", \"install\", \"--no-interaction\"]\n",
        "      setup_commands: [[]]\n",
    );
    assert_rejected_with(&empty_setup, &["setup_commands[0] must not be empty"]);
}

#[test]
fn unknown_sourcing_and_lab_keys_are_rejected() {
    let sourcing = valid_body().replace(
        "      test_command: [\"vendor/bin/phpunit\"]\n",
        "      test_command: [\"vendor/bin/phpunit\"]\n      test_command_file: \"run.sh\"\n",
    );
    assert_rejected_with(&sourcing, &["test_command_file"]);
    let unknown_lab = valid_body().replace("lab:\n", "lab:\n  bogus_key: true\n");
    assert_rejected_with(&unknown_lab, &["bogus_key"]);
}

#[test]
fn test_phase_network_egress_is_rejected() {
    let body = valid_body().replace("        test: none\n", "        test: unrestricted\n");
    assert_rejected_with(
        &body,
        &["lab.profiles.owner/repo.network.test must be 'none'"],
    );
}

#[test]
fn every_ceiling_is_required_and_positive() {
    let ceilings = [
        ("setup_wall_seconds", "1"),
        ("test_wall_seconds", "2"),
        ("repro_wall_seconds", "3"),
    ];
    for (field, value) in ceilings {
        let fragment = format!("ceilings.{field} is required");
        let absent = valid_body().replace(&format!("        {field}: {value}\n"), "");
        assert_rejected_with(&absent, &[&fragment]);
        let zero = valid_body().replace(&format!("{field}: {value}\n"), &format!("{field}: 0\n"));
        assert_rejected_with(&zero, &[&fragment]);
    }
    let mut block_absent = valid_body();
    for line in [
        "      ceilings:\n",
        "        setup_wall_seconds: 1\n",
        "        test_wall_seconds: 2\n",
        "        repro_wall_seconds: 3\n",
    ] {
        block_absent = block_absent.replace(line, "");
    }
    assert_rejected_with(
        &block_absent,
        &[
            "ceilings.setup_wall_seconds is required",
            "ceilings.test_wall_seconds is required",
            "ceilings.repro_wall_seconds is required",
        ],
    );
}

#[test]
fn effort_unknown_and_absent_are_rejected() {
    let unknown = valid_body().replace("      effort: high\n", "      effort: turbo\n");
    assert_rejected_with(
        &unknown,
        &["lab.profiles.owner/repo.effort", "unknown value 'turbo'"],
    );
    let absent = valid_body().replace("      effort: high\n", "");
    assert_rejected_with(&absent, &["lab.profiles.owner/repo.effort is required"]);
}

#[test]
fn fork_policy_slugs_are_validated_against_watched_repos() {
    let malformed = config_with_lab(&lab_block(Some("\"owner\""), &profile_block("owner/repo")));
    assert_rejected_with(
        &malformed,
        &["lab.fork_policy.allow_fork_prs lists malformed slug"],
    );
    let unwatched = config_with_lab(&lab_block(
        Some("\"stranger/repo\""),
        &profile_block("owner/repo"),
    ));
    assert_rejected_with(
        &unwatched,
        &["lab.fork_policy.allow_fork_prs lists 'stranger/repo' which is not in watched_repos"],
    );
}

#[test]
fn fork_matrix_on_the_composed_predicate() {
    let fork = ForkStatus::Fork {
        head_repo: "someone/fork".to_string(),
    };
    let cfg = load(&valid_body()).expect("config loads");
    assert!(lab_eligible(&cfg, "owner/repo", &ForkStatus::SameRepo));
    assert!(lab_eligible(&cfg, "owner/repo", &fork));
    assert!(!lab_eligible(
        &cfg,
        "owner/repo",
        &ForkStatus::HeadRepoMissing
    ));
    assert!(!lab_eligible(
        &cfg,
        "owner/repo",
        &ForkStatus::BaseRepoMissing {
            head_repo: "someone/fork".to_string(),
        }
    ));

    let no_lab_fork_policy = config_with_lab(&lab_block(None, &profile_block("owner/repo")));
    let cfg = load(&no_lab_fork_policy).expect("config loads");
    assert!(lab_eligible(&cfg, "owner/repo", &ForkStatus::SameRepo));
    assert!(!lab_eligible(&cfg, "owner/repo", &fork));

    let other_slug_only = config_with_lab(&lab_block(
        Some("\"other/repo\""),
        &profile_block("owner/repo"),
    ));
    let cfg = load(&other_slug_only).expect("config loads");
    assert!(!lab_eligible(&cfg, "owner/repo", &fork));
}

#[test]
fn review_fork_allow_alone_does_not_enable_lab() {
    let body = format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\", \"other/repo\"]\n\
         executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{}\"\n\
         auto_review:\n\
         \x20 enabled: true\n\
         \x20 fork_policy:\n\
         \x20   allow_fork_prs: [\"owner/repo\"]\n\
         {}",
        valid_image(),
        lab_block(None, &profile_block("owner/repo"))
    );
    let cfg = load(&body).expect("config loads");
    let review_policy = cfg
        .auto_review()
        .expect("auto_review present")
        .fork_policy
        .as_ref()
        .expect("review fork policy present");
    assert!(review_policy.is_allowed("owner/repo"));
    let fork = ForkStatus::Fork {
        head_repo: "someone/fork".to_string(),
    };
    assert!(
        !lab_eligible(&cfg, "owner/repo", &fork),
        "review fork opt-in must not enable lab"
    );
    assert!(lab_eligible(&cfg, "owner/repo", &ForkStatus::SameRepo));
}

#[test]
fn profile_less_repo_and_absent_block_are_never_eligible() {
    let cfg = load(&valid_body()).expect("config loads");
    assert!(cfg
        .lab()
        .expect("lab present")
        .profile_for("other/repo")
        .is_none());
    assert!(!lab_eligible(&cfg, "other/repo", &ForkStatus::SameRepo));
    let bare = load(&config_with_lab("")).expect("config loads");
    assert!(!lab_eligible(&bare, "owner/repo", &ForkStatus::SameRepo));
}

#[test]
fn lab_resources_do_not_follow_sandbox_resources() {
    let plain = load(&valid_body()).expect("config loads");
    let with_sandbox = format!(
        "executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{}\"\n\
         \x20 resources:\n\
         \x20   cpus: 0.5\n\
         \x20   memory_mb: 64\n\
         \x20   pids: 16\n\
         \x20   tmpfs_mb: 1\n\
         \x20   shm_mb: 1\n\
         {}",
        valid_image(),
        lab_block(Some("\"owner/repo\""), &profile_block("owner/repo"))
    );
    let body = config_with_lab(&with_sandbox);
    let sandboxed = load(&body).expect("config loads");
    assert_eq!(sandboxed.sandbox().resources.cpus, 0.5);
    let resources_of = |cfg: &Config| {
        let r = &cfg
            .lab()
            .expect("lab present")
            .profile_for("owner/repo")
            .expect("profile present")
            .resources;
        (r.cpus, r.memory_mb, r.pids, r.tmpfs_mb, r.shm_mb)
    };
    assert_eq!(resources_of(&plain), resources_of(&sandboxed));
    assert_eq!(resources_of(&sandboxed), (1.5, 1024, 128, 128, 32));
}

#[test]
fn lab_resource_defaults_apply_when_block_omitted() {
    let cfg = load(&config_with_lab(&lab_block(
        Some("\"owner/repo\""),
        &profile_block_without_resources("owner/repo"),
    )))
    .expect("profile without resources block loads");
    let profile = cfg
        .lab()
        .expect("lab block present")
        .profile_for("owner/repo")
        .expect("profile for watched repo");
    assert_eq!(profile.resources.cpus, 2.0);
    assert_eq!(profile.resources.memory_mb, 2048);
    assert_eq!(profile.resources.pids, 256);
    assert_eq!(profile.resources.tmpfs_mb, 256);
    assert_eq!(profile.resources.shm_mb, 64);
}

#[test]
fn lab_resource_floors_and_nonfinite_cpus_refuse_load() {
    for (from, to, fragment) in [
        ("cpus: 1.5", "cpus: 0.1", "resources.cpus"),
        ("cpus: 1.5", "cpus: .nan", "resources.cpus"),
        ("memory_mb: 1024", "memory_mb: 32", "resources.memory_mb"),
        ("pids: 128", "pids: 8", "resources.pids"),
        ("tmpfs_mb: 128", "tmpfs_mb: 0", "resources.tmpfs_mb"),
        ("shm_mb: 32", "shm_mb: 0", "resources.shm_mb"),
    ] {
        let body = valid_body().replace(from, to);
        assert_ne!(body, valid_body(), "mutation {from:?} must apply");
        assert_rejected_with(&body, &[fragment]);
    }
}
