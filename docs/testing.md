# Testing

## Local checks

Run the [pre-push checks](../AGENTS.md#pre-push-checks) from the repository root.
See [test placement and registration](../AGENTS.md#tests) and
[sandbox build rules](../AGENTS.md#local-builds).

The default Rust suite needs `git daemon` for loopback Git origins. On Fedora, install the
separate `git-daemon` package. Check availability with `git daemon -h` and look for the usage text.
Git fixtures create commits in temporary repositories. Make sure Git can resolve a name and
email address outside this checkout.

## Rust test gates

[Linux CI](../.github/workflows/ci.yml) and [macOS CI](../.github/workflows/macos.yml) retry
failed nextest cases twice. On `main` pushes, macOS checks all targets and runs a scoped subset;
weekly/manual runs execute the full gate. Label `repro-attribution` triggers
[repro-attribution](../.github/workflows/repro-attribution.yml). The
[release workflow](../.github/workflows/release.yml) disables retries and runs six shared-process
threads, exposing interference via env, caches and file size limits.

Check the job summary for first-attempt failures, retries and final outcomes. The
`nextest-<OS>` artifact lists every affected case, including those that passed on retry.
A missing report fails the job if the suite ran. Linux CI records deliberate scope skips
separately.

## Rust test discovery

Run from the repository root with fresh output from this checkout. The
[checker](../tests/unit/discovery_check.py) executes the binaries named in Cargo's build
output with `--list`.

```bash
(
  set -eu
  unset GITHUB_TOKEN GH_TOKEN
  export TMPDIR="$HOME/.cache/build-tmp"
  mkdir -p "$TMPDIR"
  inventory="$(mktemp -d "$TMPDIR/discovery.XXXXXXXX")"
  printf 'Discovery files in %s\n' "$inventory"
  cargo metadata --locked --no-deps --format-version 1 > "$inventory/metadata.json"
  cargo test --locked --all-targets --target-dir "$PWD/target" -j 6 \
    --no-run --message-format json > "$inventory/artifacts.jsonl"
  uv run --frozen python -I tests/unit/discovery_check.py \
    "$inventory/metadata.json" "$inventory/artifacts.jsonl"
)
```

Linux CI and scheduled/manual macOS CI compare Cargo targets with compiled listings, including
ignored tests. For a missing target or unowned file, check registration and module path. For a
repeated declaration, trace the file and line back to each importing harness. Equal names in
different files are valid. Check warnings against the platform's listing, especially for gated
or generated tests. A clean check cannot prove every case in a covered file was collected.

Link platform-specific files directly with `mod`, `#[path]` or `include!` at module scope.
The checker skips macro bodies, so a file loaded only through a wrapper macro can appear
unowned on platforms where that macro is inactive.

On manual runs the macOS workflow adds `--inventory` to compare the JSON listing with
`--list` and `--list --ignored`, then uploads the inventory. To compare locally, append
`--inventory "$inventory/inventory.json"` to the checker command. The output file must
be new and Git must track the listed sources. Look under the intended binary's key for
each new or moved case, its ignore flag and its source location.

## Suite scope and fakes

| Surface | Test home | Transport / boundary |
|---|---|---|
| Review engine (finders, verifier, dedupe, wiring) | `tests/review/*_test.rs`, `tests/eval/lab_taps_test.rs` | `tests/fixtures/fake_llm.rs` (`FakeClient`): in-process queue, no socket/HTTP client |
| LLM HTTP wire contract | `tests/llm/chat_client_test.rs` (`chat_client_test`) | Wiremock HTTP server against real `ReqwestChatClient` |
| PR review lifecycle | `tests/review/lifecycle_test.rs` (`lifecycle_test`) | Real daemon store/dispatch/finalizer + local bare git; wiremock GitHub + in-process `FakeExecutor` |
| Pure OCI policy & argv | `tests/executor/policy_test.rs`, `sandbox_renderer_test.rs`, `oci_args_test.rs` | Pure `SandboxSpec` resolution and renderer; no container engine |
| Live OCI isolation & env | `tests/executor/oci_isolation_live_test.rs`, `tests/integration/oci_env_live_test.rs` | Real Docker/Podman engine, ignored by default |
| Live OCI image acquisition | `tests/oci_image_live_test.rs` | Real Docker/Podman engine, ignored by default (opt-in) |
| Reference image contract smoke | `tests/oci_reference_image_smoke_test.rs` | Real Docker daemon, ignored by default |

The [tool-loop harness](../tests/review/engine_loop_test.rs) loads
`tests/review/engine_loop/*_test.rs` as modules of the `engine_loop_test` binary.

### Transport-less LLM fake (`tests/fixtures/fake_llm.rs`)

`FakeClient` implements `ChatClient` purely in-process over per-lane `VecDeque` queues keyed by
the system message's `## Lane focus` section (or a single queue for verifier-only suites). It has
no transport: no socket, HTTP client, model endpoint, or provider-key read exists in the fixture,
and it performs no retry, repair, or decode logic of its own.

Wire-level HTTP coverage lives in `tests/llm/chat_client_test.rs` (`chat_client_test`), which
drives `ReqwestChatClient` against a local wiremock server to test request payloads, retries, 401
terminal handling, structured-output downgrade, secret redaction, and the 2 MiB response cap.

### In-process lifecycle harness (`tests/review/lifecycle_test.rs`)

The lifecycle suite drives real discovery, queue, dispatch, finalizer, JSON/SQLite stores, and
local bare git mirror/worktree code, while faking GitHub HTTP via wiremock and worker execution
via an in-process `FakeExecutor` (no OCI container or worker subprocess). See
[testing/e2e-lifecycle.md](testing/e2e-lifecycle.md).

## Live OCI test gating

Live container tests are marked `#[ignore]` so default runs (`cargo nextest run --locked
--all-targets` and `cargo test --locked --all-targets`) report explicit skips rather than vacuous
passes. Once armed via `--run-ignored all` or `--ignored`, every live suite fails closed if its
required engine, digest-pinned image, or environment gate is missing.

| Binary | Default state | Required env when run | CI placement |
|---|---|---|---|
| `oci_isolation_live_test` | `#[ignore]` via `cfg_attr` | `CADUCEUS_RUN_ISOLATION_TESTS=1`, `CADUCEUS_LIVE_TEST_IMAGE`, `CADUCEUS_LIVE_NEUTRALITY_IMAGE` (neutrality case) | `oci-live-certification` (PR rootful Docker), `oci-live-nightly.yml`, `release.yml` |
| `oci_env_live_test` | `#[ignore]` via `cfg_attr` | `CADUCEUS_RUN_ISOLATION_TESTS=1`, `CADUCEUS_LIVE_TEST_IMAGE` | Same as `oci_isolation_live_test` |
| `oci_image_live_test` | `#[ignore]` | `CADUCEUS_OCI_LIVE=docker\|podman\|1`, `CADUCEUS_LIVE_TEST_IMAGE` | Opt-in local/manual only |
| `oci_reference_image_smoke_test` | `#[ignore]` | Docker daemon | `oci-reference-image` |
| `certification_mapping_test` | Active (pure) | None | Every CI leg + live certification |

Optional engine selector: `CADUCEUS_LIVE_TEST_ENGINE=docker|podman` forces `oci_isolation_live_test`
and `oci_env_live_test` onto a specific binary when both are installed. Per-mode identity canaries
in `oci_isolation_live_test` skip when the host engine does not match their mode.

Run the live certification binaries locally (requires a digest-pinned image with `@sha256:`):

```bash
CADUCEUS_RUN_ISOLATION_TESTS=1 \
CADUCEUS_LIVE_TEST_IMAGE=<repo@sha256:...> \
CADUCEUS_LIVE_NEUTRALITY_IMAGE=<repo@sha256:...> \
cargo nextest run --locked --all-targets --run-ignored all \
  -E 'binary(oci_isolation_live_test) or binary(oci_env_live_test) or binary(certification_mapping_test)'
```

Run the opt-in live image acquisition suite for a single engine:

```bash
CADUCEUS_OCI_LIVE=docker \
CADUCEUS_LIVE_TEST_IMAGE=<repo@sha256:...> \
cargo test --test oci_image_live_test docker_tier -- --ignored
```

Run the reference-image contract smoke on a Docker host:

```bash
cargo nextest run --locked --test oci_reference_image_smoke_test --run-ignored all
```

For the full certification matrix, engine legs, and residual-risk scope, see
[certification/oci-certification.md](certification/oci-certification.md).

## Lab taps and soak runs

Ordered finder call taps (`tests/eval/lab_taps_test.rs`) and the opt-in live soak runner
(`tests/eval/lab_soak_test.rs`, `#[ignore]`d by default) are documented in
[testing/lab-tests.md](testing/lab-tests.md).
