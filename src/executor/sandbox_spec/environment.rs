use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use super::facts::RuntimeFacts;
use crate::executor::ExecutorSpec;
use crate::infra::config::SandboxConfig;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worker::worker_contract::{
    denied_name, validate_pr_env, CONTAINER_OUTPUT_PATH, CONTAINER_WORKSPACE_PATH,
    WORKER_RESULT_FILE,
};

/// The canonical `CADUCEUS_*` variable names every OCI **issue-path**
/// worker receives (the frozen worker-environment contract).
/// Shared authority for `resolve_with_env` issue-arm assembly
/// and for the `sandbox.pass_env` reserved-key collision check at
/// config load. PR-path names (`CADUCEUS_WORK_TARGET`, `CADUCEUS_PR_*`)
/// are emitted by `resolve_with_env` for PR targets but are not
/// reserved here — the canonical layer overrides any colliding
/// `pass_env` entry anyway (design D3 step 3).
pub const CANONICAL_ENV_KEYS: &[&str] = &[
    "CADUCEUS_RUN_ID",
    "CADUCEUS_ISSUE_ID",
    "CADUCEUS_ISSUE_NUMBER",
    "CADUCEUS_ISSUE_REPO",
    "CADUCEUS_ISSUE_TITLE",
    "CADUCEUS_ISSUE_BODY",
    "CADUCEUS_ISSUE_LABELS_JSON",
    "CADUCEUS_CONTEXT_JSON",
    "CADUCEUS_BRANCH_NAME",
    "CADUCEUS_WORKTREE_PATH",
    "CADUCEUS_RESULT_PATH",
];

/// Env keys emitted only for binary-worker (#712) resolutions:
/// the host-written prep input path and the container-side
/// mirror path the `worker-run` entrypoint reads. Reserved in
/// `sandbox.pass_env` at config load (the resolver's canonical
/// writes are authoritative), but not part of
/// [`CANONICAL_ENV_KEYS`] — harness resolutions never emit them.
pub const BINARY_WORKER_ENV_KEYS: &[&str] = &["CADUCEUS_INPUT_PATH", "CADUCEUS_REPO_PATH"];

/// Compat values always present in the OCI worker environment. The
/// container root filesystem is read-only with a bounded tmpfs at
/// `/tmp`, so both point there; they are never inherited from the
/// host environment.
pub const COMPAT_ENV_KEYS: &[&str] = &["HOME", "TMPDIR"];

/// Conditional canonical keys (OCI model parity slice 1, #710):
/// emitted beside the always-present canonical set **only** when
/// the matching `sandbox:` stanza field is declared, and always
/// from config — never inherited daemon env. Undeclared ⇒ the
/// key is absent and the worker env stays byte-identical to the
/// canonical contract above. Reserved in `sandbox.pass_env` at
/// load (name-based, any stanza state) so operator config cannot
/// spoof them.
pub const CONDITIONAL_ENV_KEYS: &[&str] = &[
    "CADUCEUS_SANDBOX_MODEL",
    "CADUCEUS_SANDBOX_BASE_URL",
    "CADUCEUS_SANDBOX_VERIFIER_MODEL",
];

/// The worker LLM key name (slice 1, #710). Routed by the
/// same-name `pass_env` leg. When the dedicated worker value is
/// unset (or empty) in the daemon environment, the host key
/// [`HOST_LLM_API_KEY_ENV`] value is copied into this slot at
/// resolve time (host-key reuse, operator direction); a set
/// worker value always wins. Equality with the host key loads
/// (the former C3 distinct-key refusal is removed — see the
/// config guard in `infra::config` and `docs/auto-review.md`).
pub const WORKER_LLM_API_KEY_ENV: &str = "CADUCEUS_WORKER_LLM_API_KEY";

/// The host LLM key name. Consulted by the resolver ONLY as the
/// copy source for an unset worker slot above; the host name
/// itself is denied in `sandbox.pass_env` and is never emitted
/// into the worker environment under its own name.
pub const HOST_LLM_API_KEY_ENV: &str = "CADUCEUS_LLM_API_KEY";

/// Newline normalization for canonical free-text values (issue
/// title/body, context JSON, …): the OCI env file is line-based and
/// cannot represent a newline, so a multi-line canonical value is
/// collapsed deterministically — `\r\n` and lone `\n` first, then
/// any remaining `\r`, each becoming a single space. GitHub issue
/// bodies are routinely multi-line, so this lets every real issue
/// resolve and run instead of hard-failing at env-file creation.
/// Content fidelity is unaffected: the full multi-line prompt is
/// written into the worktree by `write_prompt`, and operator
/// `pass_env` values are never normalized (they fail closed,
/// design D3).
pub(super) fn normalize_canonical_value(value: &str) -> String {
    value.replace("\r\n", "\n").replace(['\n', '\r'], " ")
}

/// Step 10 of `resolve_with_env`: assemble the worker environment
/// (resolved `sandbox.pass_env` entries, the canonical `CADUCEUS_*`
/// set, binary-worker conditional keys, the two compat values, and
/// the conditional declarative model keys) as a sorted vector.
pub(super) fn resolve_environment(
    sandbox: &SandboxConfig,
    runtime: &RuntimeFacts,
    spec: &ExecutorSpec,
    parent_env: &BTreeMap<OsString, OsString>,
) -> CaduceusResult<Vec<(String, String)>> {
    // 10. Environment — frozen sources: the resolved
    //     `sandbox.pass_env` entries, the canonical `CADUCEUS_*`
    //     set, the two compat values, and (only when declared)
    //     the conditional declarative model keys (slice 1, #710).
    //     Stored as a sorted map so the env-file byte layout is
    //     deterministic.
    //
    //     `pass_env` resolution (spec R4, FROZEN v1): each entry is
    //     an EXACT daemon-environment variable name. PRESENT ⇒ its
    //     value is included; ABSENT ⇒ a typed error FAILS the run
    //     BEFORE container create — never warn-and-skip. One
    //     deliberate exception: an unset (or empty) worker key
    //     entry copies the host `CADUCEUS_LLM_API_KEY` value into
    //     the worker slot (host-key reuse, operator direction) —
    //     the copied value is emitted under the worker name only
    //     and passes the same validation below. The shared
    //     `denied_name` authority is re-applied defensively here
    //     (a denied name is refused regardless of presence), and
    //     values must be valid UTF-8 free of `\n`/`\r` because the
    //     OCI env file is line-based. Error messages carry the
    //     variable NAME only — never its value.
    let mut environment: BTreeMap<String, String> = BTreeMap::new();
    for name in &sandbox.pass_env {
        let name_os = OsStr::new(name.as_str());
        if denied_name(name_os) {
            return Err(CaduceusError::Config(format!(
                "sandbox.pass_env entry {name:?} is a denied credential or \
             daemon-internal name"
            )));
        }
        // Host-key reuse for the worker slot: a set (non-empty)
        // worker value always wins; when it is unset or empty,
        // copy the host key value instead. Empty counts as unset
        // here only — an empty value for any other entry keeps
        // the frozen PRESENT semantics below. Both-absent fails
        // loud naming both source names, never a value.
        let value = if name == WORKER_LLM_API_KEY_ENV {
            match parent_env.get(name_os).filter(|value| !value.is_empty()) {
                Some(value) => value,
                None => match parent_env
                    .get(OsStr::new(HOST_LLM_API_KEY_ENV))
                    .filter(|value| !value.is_empty())
                {
                    Some(value) => value,
                    None => {
                        return Err(CaduceusError::Config(format!(
                            "sandbox.pass_env name {name} not present in daemon \
                         environment (set CADUCEUS_WORKER_LLM_API_KEY, or \
                         CADUCEUS_LLM_API_KEY to reuse the host key)"
                        )));
                    }
                },
            }
        } else {
            match parent_env.get(name_os) {
                Some(value) => value,
                None => {
                    return Err(CaduceusError::Config(format!(
                        "sandbox.pass_env name {name} not present in daemon environment"
                    )));
                }
            }
        };
        let value = value.to_str().ok_or_else(|| {
            CaduceusError::Config(format!(
                "sandbox.pass_env name {name} is not valid UTF-8 in the \
             daemon environment"
            ))
        })?;
        if value.contains('\n') || value.contains('\r') {
            return Err(CaduceusError::Config(format!(
                "sandbox.pass_env name {name} contains a newline and cannot \
             be transported in the OCI env file"
            )));
        }
        // Resolved entries go in first; the canonical + compat writes
        // below are authoritative even if a reserved-key collision
        // somehow bypassed config validation (design D3 step 3).
        environment.insert(name.clone(), value.to_string());
    }

    //     The canonical `CADUCEUS_*` set carries CONTAINER-side path
    //     values so host paths never leak into the container
    //     environment. Value formatting mirrors the
    //     canonical layer of `worker_contract::sanitized_env`; only
    //     `CADUCEUS_WORKTREE_PATH` and `CADUCEUS_RESULT_PATH` are
    //     substituted for their container paths — every other
    //     canonical variable carries the same value as TrustedHost.
    //     No credential variable is ever emitted here.
    //
    //     Canonical values are newline-normalized (below) because the
    //     OCI env file is line-based and GitHub issue titles/bodies
    //     are routinely multi-line: normalization lets every real
    //     issue resolve and run instead of failing pre-create. The
    //     full multi-line content still reaches the worker verbatim
    //     through the prompt file written into the worktree
    //     (`write_prompt`). Operator `pass_env` values are NOT
    //     normalized — a newline-bearing one fails closed above
    //     (design D3).
    //     Issue arm: the historical 10-name canonical contract
    //     byte-for-byte (including the OCI-only compat
    //     `CADUCEUS_ISSUE_ID`); PR arm: the `pr` mode marker plus
    //     the four `CADUCEUS_PR_*` values. The
    //     `caduceus.issue_id` *label* carries the target identity on
    //     both arms.
    let canonical: Vec<(String, String)> = match &spec.target {
        crate::executor::WorkTarget::Issue(issue) => {
            let labels_json = serde_json::to_string(&issue.labels)
                .map_err(|err| CaduceusError::Config(format!("labels JSON serialise: {err}")))?;
            let issue_canonical: Vec<(String, String)> = vec![
                ("CADUCEUS_RUN_ID".to_string(), runtime.run_id.clone()),
                ("CADUCEUS_ISSUE_ID".to_string(), runtime.target.clone()),
                (
                    "CADUCEUS_ISSUE_NUMBER".to_string(),
                    issue.key.number.to_string(),
                ),
                (
                    "CADUCEUS_ISSUE_REPO".to_string(),
                    format!("{}/{}", issue.key.owner, issue.key.repo),
                ),
                ("CADUCEUS_ISSUE_TITLE".to_string(), issue.title.clone()),
                ("CADUCEUS_ISSUE_BODY".to_string(), issue.body.clone()),
                (
                    "CADUCEUS_ISSUE_LABELS_JSON".to_string(),
                    labels_json.clone(),
                ),
                (
                    "CADUCEUS_CONTEXT_JSON".to_string(),
                    spec.context_json.clone(),
                ),
                (
                    "CADUCEUS_BRANCH_NAME".to_string(),
                    issue.branch_name.clone(),
                ),
                (
                    "CADUCEUS_WORKTREE_PATH".to_string(),
                    CONTAINER_WORKSPACE_PATH.to_string(),
                ),
                (
                    "CADUCEUS_RESULT_PATH".to_string(),
                    format!("{CONTAINER_OUTPUT_PATH}/{WORKER_RESULT_FILE}"),
                ),
            ];
            issue_canonical
        }
        crate::executor::WorkTarget::PullRequest(pr) => {
            validate_pr_env(pr)?;
            let pr_canonical: Vec<(String, String)> = vec![
                ("CADUCEUS_RUN_ID".to_string(), runtime.run_id.clone()),
                ("CADUCEUS_WORK_TARGET".to_string(), "pr".to_string()),
                (
                    "CADUCEUS_PR_NUMBER".to_string(),
                    pr.pull_request.to_string(),
                ),
                ("CADUCEUS_PR_REPO".to_string(), pr.repository.full_name()),
                ("CADUCEUS_PR_BASE_SHA".to_string(), pr.base_sha.clone()),
                ("CADUCEUS_PR_HEAD_SHA".to_string(), pr.head_sha.clone()),
                (
                    "CADUCEUS_CONTEXT_JSON".to_string(),
                    spec.context_json.clone(),
                ),
                (
                    "CADUCEUS_WORKTREE_PATH".to_string(),
                    if runtime.binary_worker {
                        crate::executor::oci_tail::CONTAINER_MIRROR_PATH.to_string()
                    } else {
                        CONTAINER_WORKSPACE_PATH.to_string()
                    },
                ),
                (
                    "CADUCEUS_RESULT_PATH".to_string(),
                    format!("{CONTAINER_OUTPUT_PATH}/{WORKER_RESULT_FILE}"),
                ),
            ];
            pr_canonical
        }
    };
    for (key, value) in canonical {
        environment.insert(key, normalize_canonical_value(&value));
    }
    // Binary-worker conditional keys (authoritative over any
    // colliding `pass_env` entry, D3 step 3): where the host
    // tail wrote the prep input envelope and where the
    // read-only mirror is mounted. Harness resolutions never
    // emit either key.
    if runtime.binary_worker {
        environment.insert(
            "CADUCEUS_INPUT_PATH".to_string(),
            format!(
                "{CONTAINER_OUTPUT_PATH}/{}",
                crate::executor::oci_tail::PREP_INPUT_FILE_NAME
            ),
        );
        environment.insert(
            "CADUCEUS_REPO_PATH".to_string(),
            crate::executor::oci_tail::CONTAINER_MIRROR_PATH.to_string(),
        );
    }
    // Two compat values, always present (frozen contract): the
    // container rootfs is read-only with a bounded tmpfs at `/tmp`.
    for (key, value) in [("HOME", "/tmp"), ("TMPDIR", "/tmp")] {
        environment.insert(key.to_string(), value.to_string());
    }
    // Conditional declarative keys (slice 1, #710): emitted from
    // `sandbox:` config only, never inherited env. Declared ⇒ the
    // config value (already trimmed/validated at load; otherwise
    // verbatim — no normalization). Undeclared ⇒ remove the name
    // so neither a `pass_env` residue nor daemon-env inheritance
    // can shadow the declaration state.
    let declared_values: [&Option<String>; CONDITIONAL_ENV_KEYS.len()] =
        [&sandbox.model, &sandbox.base_url, &sandbox.verifier_model];
    for (key, declared) in CONDITIONAL_ENV_KEYS
        .iter()
        .copied()
        .zip(declared_values.iter())
    {
        match declared {
            Some(value) => {
                environment.insert(key.to_string(), value.clone());
            }
            None => {
                environment.remove(key);
            }
        }
    }
    let environment: Vec<(String, String)> = environment.into_iter().collect();
    Ok(environment)
}
