//! Static contract for the lab image (Track L, L1 #927).
//!
//! The lab image (`plugin-assets/lab-image/`, published as
//! `ghcr.io/jrpbuilds/caduceus-lab` — Jake's 2026-12-21 naming
//! ruling, generic "lab") is an amd64-only PHP test-execution
//! image: digest-pinned base, pinned Composer, non-root USER,
//! no ENTRYPOINT, nothing baked in. This file pins that
//! contract without needing a container engine:
//!
//! 1. Base, Composer and Node are manifest-digest pinned (64-hex).
//! 2. LABELs are title/description/source, title `caduceus-lab`.
//! 3. A non-root `USER` (uid 10001 parity) exists; no ENTRYPOINT.
//! 4. php/composer/git install lines are present; the only COPYs
//!    are the pinned Composer and Node binaries — no credentials.
//! 5. The `publish-lab` release job is amd64-only, provenance
//!    `mode=max`, SBOM off, annotations present (base matching
//!    the Containerfile FROM), imagetools assert before the
//!    digest-only pin echo, and never emits a `:tag@` pin.
//! 6. The `oci-lab-image` CI job filters on the lab surface and
//!    is wired into the `gate` roll-up needs/env pair.
//! 7. The README documents the buildx publish path and labels a
//!    plain `docker push` Docker-format/non-canonical.

use std::fs;
use std::path::PathBuf;

const CONTAINERFILE: &str = "plugin-assets/lab-image/Containerfile";
const LAB_README: &str = "plugin-assets/lab-image/README.md";
const RELEASE_WORKFLOW: &str = ".github/workflows/release-worker-image.yml";
const CI_WORKFLOW: &str = ".github/workflows/ci.yml";

const ANNOTATION_KEYS: &[&str] = &[
    "created",
    "version",
    "revision",
    "source",
    "title",
    "description",
    "base.name",
    "base.digest",
    "licenses",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {rel}: {err}"))
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract `(name, digest)` from the final-stage base `FROM` line
/// (earlier `FROM`s are copy-source stages, e.g. Node).
fn from_pin(containerfile: &str) -> (String, String) {
    let from_line = containerfile
        .lines()
        .find(|line| line.starts_with("FROM docker.io/library/debian:"))
        .expect("Containerfile has a debian FROM line");
    let pin = from_line.strip_prefix("FROM ").expect("FROM prefix").trim();
    let (name, digest) = pin
        .split_once('@')
        .unwrap_or_else(|| panic!("FROM line is not digest-pinned: {from_line}"));
    (name.to_string(), digest.trim().to_string())
}

/// Everything from `marker` to EOF (job-scoped workflow slice).
fn slice_from<'a>(text: &'a str, marker: &str) -> &'a str {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} present"));
    &text[at..]
}

#[test]
fn base_composer_and_node_are_digest_pinned() {
    let containerfile = read_repo_file(CONTAINERFILE);
    let (name, digest) = from_pin(&containerfile);
    assert_eq!(name, "docker.io/library/debian:trixie-slim");
    let digest_hex = digest
        .strip_prefix("sha256:")
        .expect("base digest carries the sha256: prefix");
    assert!(is_hex64(digest_hex), "base digest is 64-hex: {digest}");
    assert!(
        containerfile.contains("docker buildx imagetools inspect"),
        "Containerfile must record the live imagetools verification"
    );
    let composer_line = containerfile
        .lines()
        .find(|line| line.starts_with("COPY --from=docker.io/library/composer:"))
        .expect("pinned Composer COPY line present");
    assert!(
        composer_line.contains("composer:2.11.4@sha256:"),
        "Composer must be version-pinned (2.11.4), got: {composer_line}"
    );
    let composer_digest = composer_line
        .split("@sha256:")
        .nth(1)
        .expect("composer digest present")
        .split_whitespace()
        .next()
        .expect("composer digest token");
    assert!(
        is_hex64(composer_digest),
        "composer digest is 64-hex: {composer_digest}"
    );
    let node_line = containerfile
        .lines()
        .find(|line| line.starts_with("FROM docker.io/library/node:"))
        .expect("pinned Node stage FROM line present");
    assert!(
        node_line.starts_with("FROM docker.io/library/node:22.23.3-trixie-slim@sha256:"),
        "Node must be version-pinned (22.23.3 trixie-slim), got: {node_line}"
    );
    let node_digest = node_line
        .split("@sha256:")
        .nth(1)
        .expect("node digest present")
        .split_whitespace()
        .next()
        .expect("node digest token");
    assert!(
        is_hex64(node_digest),
        "node digest is 64-hex: {node_digest}"
    );
}

#[test]
fn php_git_and_ca_roots_install_lines_present() {
    let containerfile = read_repo_file(CONTAINERFILE);
    assert!(
        containerfile.contains("apt-get install -y --no-install-recommends git ca-certificates"),
        "git + CA roots install line present"
    );
    for package in [
        "php8.4-cli",
        "php8.4-mbstring",
        "php8.4-xml",
        "php8.4-curl",
        "php8.4-zip",
    ] {
        assert!(
            containerfile.contains(package),
            "explicit PHP package {package} present (no floating php pin)"
        );
    }
}

#[test]
fn user_entrypoint_labels_and_env_are_pinned() {
    let containerfile = read_repo_file(CONTAINERFILE);
    let user_line = containerfile
        .lines()
        .find(|line| line.starts_with("USER "))
        .expect("USER line present");
    assert_eq!(user_line, "USER caduceus");
    assert!(
        containerfile.contains("groupadd --gid 10001 caduceus")
            && containerfile.contains("useradd --uid 10001 --gid caduceus"),
        "uid/gid 10001 parity with the worker image"
    );
    assert!(
        !containerfile
            .lines()
            .any(|line| line.starts_with("ENTRYPOINT")),
        "no ENTRYPOINT: lab dispatch passes arbitrary argv"
    );
    assert!(
        containerfile.contains("CMD [\"php\", \"--version\"]"),
        "default CMD is the php --version smoke"
    );
    assert!(
        containerfile.contains("ENV HOME=/tmp TMPDIR=/tmp"),
        "HOME/TMPDIR tmpfs parity pin"
    );
    assert_eq!(
        count_occurrences(&containerfile, "org.opencontainers.image."),
        3,
        "config LABELs stay title/description/source"
    );
    assert!(containerfile.contains("org.opencontainers.image.title=\"caduceus-lab\""));
    assert!(containerfile
        .contains("org.opencontainers.image.source=\"https://github.com/jrpbuilds/caduceus\""));
    assert!(
        containerfile.contains("PHP 8.4 + Composer + git"),
        "description label names the contents"
    );
}

#[test]
fn nothing_credential_or_state_bearing_is_baked_in() {
    let containerfile = read_repo_file(CONTAINERFILE);
    let copy_lines: Vec<&str> = containerfile
        .lines()
        .filter(|line| line.starts_with("COPY "))
        .collect();
    assert_eq!(
        copy_lines.len(),
        3,
        "the only COPYs are pinned Composer + Node: {copy_lines:?}"
    );
    for forbidden in [
        ".env",
        "auth.json",
        "credentials",
        ".ssh",
        "id_rsa",
        "config.yaml",
        "state",
        "oci-runs",
        "token",
        "password",
        ".pem",
    ] {
        for line in &copy_lines {
            assert!(
                !line.contains(forbidden),
                "COPY line must not bake {forbidden}: {line}"
            );
        }
    }
    assert!(
        !containerfile.contains("VOLUME"),
        "lab image stays stateless (no VOLUME)"
    );
}

#[test]
fn publish_lab_job_is_amd64_provenance_annotated_and_digest_only() {
    let containerfile = read_repo_file(CONTAINERFILE);
    let (base_name, base_digest) = from_pin(&containerfile);
    let workflow = read_repo_file(RELEASE_WORKFLOW);
    let job = slice_from(&workflow, "\n  publish-lab:\n");

    assert!(job.contains("platforms: linux/amd64"));
    assert!(
        !job.contains("arm64"),
        "publish-lab must stay amd64-only (no arm64 platform)"
    );
    assert!(job.contains("provenance: mode=max"));
    assert!(job.contains("sbom: false"));

    assert_eq!(
        count_occurrences(job, "annotations: |"),
        1,
        "publish-lab passes one manifest annotations block"
    );
    for key in ANNOTATION_KEYS {
        assert!(
            job.contains(&format!("org.opencontainers.image.{key}=")),
            "annotation {key} present in publish-lab"
        );
    }
    assert!(job.contains("org.opencontainers.image.title=caduceus-lab\n"));
    assert!(
        job.contains(&format!("org.opencontainers.image.base.name={base_name}")),
        "base.name annotation matches the Containerfile FROM"
    );
    assert!(
        job.contains(&format!(
            "org.opencontainers.image.base.digest={base_digest}"
        )),
        "base.digest annotation matches the Containerfile FROM"
    );
    assert!(
        job.contains("${SOURCE_DATE_EPOCH:-") && job.contains("git log -1 --format=%ct"),
        "created derives from SOURCE_DATE_EPOCH / commit time"
    );
    assert!(
        !job.contains("$(date -u +"),
        "created must never derive from the build wall clock"
    );

    // Push tags carry :version + :latest; the echoed pin must
    // be digest-only (never a :tag@ form).
    assert!(job.contains("caduceus-lab:${{ steps.version.outputs.version }}"));
    assert!(job.contains("caduceus-lab:latest"));
    assert!(job.contains("caduceus-lab@${{ steps.build-lab.outputs.digest }}"));
    assert!(
        !job.contains("caduceus-lab:${{ steps.version.outputs.version }}@${{"),
        "pin echo must be digest-only, never :tag@"
    );

    assert!(job.contains("imagetools"));
    assert!(job.contains("::error::"));
    let verify_at = job
        .find("Verify image contract before publishing")
        .expect("verify step");
    let push_at = job.find("Build and push lab image").expect("push step");
    let assert_at = job
        .find("Assert manifest annotations on published digest")
        .expect("imagetools assert step");
    let echo_at = job
        .find("Echo digest-only pin into workflow summary")
        .expect("echo step");
    let append_at = job
        .find("Append digest-only pin to release notes (idempotent)")
        .expect("release-notes append step");
    assert!(
        verify_at < push_at,
        "pre-publish verification must run before the push"
    );
    assert!(
        push_at < assert_at && assert_at < echo_at && assert_at < append_at,
        "annotation assert must run after the push and before echo/append"
    );
}

#[test]
fn ci_job_filters_on_lab_surface_and_gate_rollup_needs_it() {
    let ci = read_repo_file(CI_WORKFLOW);
    assert!(ci.contains("\n  oci-lab-image:\n"), "CI job present");
    let job = slice_from(&ci, "\n  oci-lab-image:\n");
    let job = &job[..job
        .find("\n  oci-live-certification:\n")
        .expect("next job boundary")];
    assert!(job.contains("'plugin-assets/lab-image/**'"));
    assert!(job.contains("docker build --pull"));
    assert!(job.contains("-t caduceus-lab:ci"));
    assert!(job.contains("PHP 8.4"));
    assert!(job.contains("Composer version 2.11.4"));
    assert!(job.contains("v22.23.3"), "CI smoke pins Node v22.23.3");
    assert!(job.contains("git --version"));

    let gate = slice_from(&ci, "\n  gate:\n");
    assert!(
        gate.contains("oci-lab-image"),
        "gate needs include oci-lab-image"
    );
    assert!(gate.contains("OCI_LAB_IMAGE: ${{ needs['oci-lab-image'].result }}"));
    assert!(gate.contains("\"oci-lab-image=$OCI_LAB_IMAGE\""));
}

#[test]
fn readme_documents_buildx_publish_and_noncanonical_docker_push() {
    let readme = read_repo_file(LAB_README);
    assert!(readme.contains("docker buildx build"));
    assert!(
        readme.contains("Docker-format") && readme.contains("non-canonical"),
        "plain docker push must be labelled Docker-format/non-canonical"
    );
    let without_warning = readme.replace("`docker push`", "");
    assert!(
        !without_warning.contains("docker push"),
        "no plain docker push instruction outside the warning"
    );
    assert!(
        readme.contains("ghcr.io/jrpbuilds/caduceus-lab@sha256:"),
        "digest-only pin form documented"
    );
    assert!(
        readme.contains("private-dependency support") && readme.contains("R40"),
        "private-dependency non-support stated (R40)"
    );
    assert!(
        readme.contains("SOURCE_DATE_EPOCH") && readme.contains("date -u -r"),
        "manual publish derives created portably from SOURCE_DATE_EPOCH"
    );
    assert!(
        !readme.contains("$(date -u +"),
        "manual publish must not derive created from the wall clock"
    );
    assert!(
        readme.contains("v3.0.0"),
        "tag-gated first publish recorded in the README"
    );
    assert!(
        readme.contains("22.23.3") && readme.contains("node --version"),
        "Node 22.23.3 pin and smoke documented in the README"
    );
}
