//! OCI manifest-annotation contract for the published worker images.
//!
//! Issue #857: both images published by `release-worker-image.yml`
//! (`caduceus-worker-reference` and `caduceus-worker` v3, jobs
//! `publish`/`publish-worker`) must carry
//! manifest annotations so registry consumers can identify version,
//! revision, and base image from the manifest alone. This file pins
//! the static contract:
//!
//! 1. Both publish jobs pass an `annotations:` block with all nine
//!    required `org.opencontainers.image.*` keys.
//! 2. Each `base.digest`/`base.name` annotation equals the digest-
//!    pinned `FROM` in the matching Containerfile (no drift).
//! 3. `provenance: mode=max` is retained and the SBOM deferral
//!    decision is recorded in the workflow.
//! 4. The imagetools assert step runs on the published digest in
//!    both jobs, before digest echo / release-notes append.
//! 5. Containerfile config LABELs stay the existing three keys
//!    (annotations live on the manifest, not in config labels).
//! 6. Both image READMEs document the buildx (OCI) manual publish
//!    path and label plain `docker push` Docker-format/non-canonical.
//!    Counts below are sliced to the two #857 jobs: the later
//!    `publish-lab` job (#927) carries the same annotation pattern
//!    under its own contract (`lab_image_contract_test`).
//! 7. `created` derives from `SOURCE_DATE_EPOCH` (else the source
//!    commit time), never the build wall clock (Q-P5-11).

use std::fs;
use std::path::PathBuf;

const WORKFLOW: &str = ".github/workflows/release-worker-image.yml";
const WORKER_CONTAINERFILE: &str = "plugin-assets/worker-image/Containerfile";
const REFERENCE_CONTAINERFILE: &str = "plugin-assets/worker-reference-image/Containerfile";
const WORKER_README: &str = "plugin-assets/worker-image/README.md";
const REFERENCE_README: &str = "plugin-assets/worker-reference-image/README.md";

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

/// The two #857 worker publish jobs' workflow text, concatenated.
/// Whole-file counts cannot be used: `publish-lab` (#927) carries
/// the same annotation/assert strings, so job-slice first.
fn worker_jobs_text(workflow: &str) -> String {
    let mut bounds: Vec<(usize, &str)> = ["publish", "publish-worker", "publish-lab"]
        .iter()
        .filter_map(|job| {
            workflow
                .find(&format!("\n  {job}:\n"))
                .map(|at| (at, *job))
        })
        .collect();
    bounds.sort_by_key(|(at, _)| *at);
    let mut text = String::new();
    for (i, (at, job)) in bounds.iter().enumerate() {
        if *job == "publish-lab" {
            continue;
        }
        let end = bounds.get(i + 1).map_or(workflow.len(), |(next, _)| *next);
        text.push_str(&workflow[*at..end]);
        text.push('\n');
    }
    assert!(
        text.contains("publish-worker:"),
        "both #857 publish jobs must be present to slice"
    );
    text
}

/// Extract `(name, digest)` from the single `FROM <name>@<digest>`
/// line of a Containerfile.
fn from_pin(containerfile: &str) -> (String, String) {
    let from_line = containerfile
        .lines()
        .find(|line| line.starts_with("FROM "))
        .expect("Containerfile has a FROM line");
    let pin = from_line
        .strip_prefix("FROM ")
        .expect("FROM line prefix")
        .trim();
    let (name, digest) = pin
        .split_once('@')
        .unwrap_or_else(|| panic!("FROM line is not digest-pinned: {from_line}"));
    (name.to_string(), digest.to_string())
}

#[test]
fn both_publish_jobs_annotate_all_nine_keys() {
    let workflow = read_repo_file(WORKFLOW);
    let jobs = worker_jobs_text(&workflow);
    assert_eq!(
        count_occurrences(&jobs, "annotations: |"),
        2,
        "both publish jobs must pass an annotations block"
    );
    for key in ANNOTATION_KEYS {
        let needle = format!("org.opencontainers.image.{key}=");
        assert_eq!(
            count_occurrences(&jobs, &needle),
            2,
            "annotation {needle} must appear once per publish job"
        );
    }
    assert!(
        jobs.contains("org.opencontainers.image.licenses=MIT"),
        "licenses annotation must record the repository license (MIT)"
    );
}

#[test]
fn base_annotations_match_containerfile_from_pins() {
    let workflow = read_repo_file(WORKFLOW);
    for containerfile_path in [WORKER_CONTAINERFILE, REFERENCE_CONTAINERFILE] {
        let containerfile = read_repo_file(containerfile_path);
        let (name, digest) = from_pin(&containerfile);
        assert!(
            workflow.contains(&format!("org.opencontainers.image.base.name={name}")),
            "{containerfile_path}: workflow must annotate base.name={name}"
        );
        assert!(
            workflow.contains(&format!("org.opencontainers.image.base.digest={digest}")),
            "{containerfile_path}: workflow must annotate base.digest={digest}"
        );
    }
}

#[test]
fn provenance_retained_and_sbom_deferral_recorded() {
    let workflow = read_repo_file(WORKFLOW);
    let jobs = worker_jobs_text(&workflow);
    assert_eq!(
        count_occurrences(&jobs, "provenance: mode=max"),
        2,
        "SLSA provenance attestation must stay enabled in both jobs"
    );
    assert_eq!(
        count_occurrences(&jobs, "SBOM attestation deferred (#857 decision)"),
        2,
        "the SBOM deferral decision must be recorded in both jobs"
    );
    assert_eq!(
        count_occurrences(&jobs, "sbom: false"),
        2,
        "SBOM stays explicitly off until the recorded decision changes"
    );
}

#[test]
fn assert_step_verifies_published_digest_before_echo() {
    let workflow = read_repo_file(WORKFLOW);
    let jobs = worker_jobs_text(&workflow);
    assert_eq!(
        count_occurrences(&jobs, "Assert manifest annotations on published digest"),
        2,
        "both publish jobs must assert annotations on the published digest"
    );
    assert!(
        workflow.contains("imagetools"),
        "assert step must inspect the published digest via imagetools"
    );
    assert!(
        workflow.contains("::error::"),
        "assert step must fail loudly with ::error:: on a missing annotation"
    );
    // Per-job ordering: slice at the publish-worker boundary (and
    // bound the worker job at publish-lab when present) so each
    // job's assert is checked against its own echo/append steps
    // (whole-file first occurrences are both in the reference job
    // and would leave the worker job unchecked).
    let split_at = workflow
        .find("\n  publish-worker:\n")
        .expect("publish-worker job present");
    let worker_end = workflow[split_at..]
        .find("\n  publish-lab:\n")
        .map_or(workflow.len(), |rel| split_at + rel);
    let (reference_job, worker_job) = workflow.split_at(split_at);
    let worker_job = &worker_job[..worker_end - split_at];
    for (job, text, echo, append) in [
        (
            "publish",
            reference_job,
            "Echo digest into workflow summary",
            "Append digest to release notes (idempotent)",
        ),
        (
            "publish-worker",
            worker_job,
            "Echo digest-only pin into workflow summary",
            "Append digest-only pin to release notes (idempotent)",
        ),
    ] {
        let assert_at = text
            .find("Assert manifest annotations on published digest")
            .unwrap_or_else(|| panic!("{job}: assert step present"));
        let echo_at = text
            .find(echo)
            .unwrap_or_else(|| panic!("{job}: echo step present"));
        let append_at = text
            .find(append)
            .unwrap_or_else(|| panic!("{job}: release-notes append step present"));
        assert!(
            assert_at < echo_at && assert_at < append_at,
            "{job}: assert step must run before digest echo and release-notes append"
        );
    }
}

#[test]
fn containerfile_labels_stay_the_existing_three_keys() {
    let worker = read_repo_file(WORKER_CONTAINERFILE);
    let reference = read_repo_file(REFERENCE_CONTAINERFILE);
    for (label, text) in [("worker", &worker), ("reference", &reference)] {
        assert_eq!(
            count_occurrences(text, "org.opencontainers.image."),
            3,
            "{label} Containerfile config LABELs must stay title/description/source \
             (manifest annotations are not config labels)"
        );
        for key in ["title", "description", "source"] {
            assert!(
                text.contains(&format!("org.opencontainers.image.{key}=")),
                "{label} Containerfile must keep the {key} label"
            );
        }
    }
}

#[test]
fn created_derives_from_source_date_epoch_not_wall_clock() {
    let workflow = read_repo_file(WORKFLOW);
    let jobs = worker_jobs_text(&workflow);
    assert_eq!(
        count_occurrences(&jobs, "git log -1 --format=%ct"),
        2,
        "both jobs must fall back to the source commit time for `created`"
    );
    assert!(
        workflow.contains("${SOURCE_DATE_EPOCH:-"),
        "both jobs must honour SOURCE_DATE_EPOCH for `created` (Q-P5-11)"
    );
    assert!(
        !workflow.contains("$(date -u +"),
        "no job may derive `created` from the build wall clock"
    );
    for readme_path in [WORKER_README, REFERENCE_README] {
        let readme = read_repo_file(readme_path);
        assert!(
            readme.contains("SOURCE_DATE_EPOCH"),
            "{readme_path} manual publish must derive `created` from SOURCE_DATE_EPOCH"
        );
        assert!(
            readme.contains("date -u -r"),
            "{readme_path} manual publish must fall back to BSD `date -r` \
             (GNU `date -d` is rejected on macOS/BSD)"
        );
        assert!(
            !readme.contains("$(date -u +"),
            "{readme_path} must not derive `created` from the wall clock"
        );
    }
}

#[test]
fn readmes_document_buildx_publish_and_warn_on_docker_push() {
    for readme_path in [WORKER_README, REFERENCE_README] {
        let readme = read_repo_file(readme_path);
        assert!(
            readme.contains("docker buildx build"),
            "{readme_path} must document the buildx (OCI) manual publish path"
        );
        assert!(
            readme.contains("Docker-format") && readme.contains("non-canonical"),
            "{readme_path} must label plain docker push as Docker-format/non-canonical"
        );
        let without_warning = readme.replace("`docker push`", "");
        assert!(
            !without_warning.contains("docker push"),
            "{readme_path} must not instruct a plain docker push outside the warning"
        );
    }
}
