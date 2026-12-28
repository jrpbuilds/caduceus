![Caduceus logo](caduceus-logo.webp)

# Caduceus

[![Latest release](https://img.shields.io/github/v/release/jrpbuilds/caduceus?color=7C3AED&label=version)](https://github.com/jrpbuilds/caduceus/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![CI](https://github.com/jrpbuilds/caduceus/actions/workflows/ci.yml/badge.svg)](https://github.com/jrpbuilds/caduceus/actions/workflows/ci.yml)

Standalone, single-host, review-only Rust daemon for GitHub pull requests (Linux tier-1, macOS
tier-2; Windows is not a target). Caduceus is pull-only (no inbound webhooks) and authenticates as
a GitHub App (`caduceus-review`), running a budget-capped finder + blinded-verifier gated review
pipeline over daemon-managed bare mirrors and posting a `PASS`/`FAIL` sticky PR summary comment
plus an advisory `caduceus-review` Check Run summary. It never commits, pushes, merges, closes PRs,
or posts `REQUEST_CHANGES`.

## Install

Build from source, or install RPM/deb packages with systemd units (`caduceus run --loop`) via
[packaging/README.md](packaging/README.md):

```bash
git clone https://github.com/jrpbuilds/caduceus && cd caduceus
cargo build --release --locked
install -m 0755 target/release/caduceus ~/.local/bin/caduceus
```

Config resolves from `$CADUCEUS_CONFIG`, else `~/.config/caduceus/config.yaml` (`caduceus setup`
writes a minimal non-secret skeleton). Default `state_dir` is `~/.local/state/caduceus`.

## Quick start

Write a flat 3.0 YAML config (`deny_unknown_fields`, no top-level `caduceus:` wrapper):

```yaml
poll_interval_seconds: 120
watched_repos:
  - owner/repo              # omit or leave [] with github_app to discover installed repos
github_app:
  app_id: 1234567
  private_key_path: /etc/caduceus/app.pem  # mode <= 0600; or private_key_env
review:                     # presence enables PR review (default engine: in_process)
  budget_preset: recommended  # recommended | frugal | expert
```

For the default `in_process` engine, set LLM settings in the environment (never in YAML; there is
no silent default model or endpoint):

```bash
export CADUCEUS_LLM_BASE_URL="https://api.example.com/v1"
export CADUCEUS_LLM_MODEL="model-id"
export CADUCEUS_LLM_API_KEY="secret"
# optional: export CADUCEUS_LLM_MODEL_VERIFIER="verifier-model-id"
```

- **Engine selection:** Presence of `review:` enables PR review (omitting it disables review).
  Default `review.engine` is `in_process`, running inside the daemon with **no `sandbox:` block
  required**. Set `review.engine: oci` to run inside a read-only Docker/Podman container
  (`--cap-drop ALL`, `no-new-privileges`, `network: none` default or `unrestricted` bridge, never
  host) requiring a `sandbox:` block with a digest-pinned `sandbox.image`
  (`name@sha256:<64 hex>`); it runs `caduceus worker-run` (binary-worker mode) when
  `sandbox.model`, `sandbox.base_url`, and `CADUCEUS_WORKER_LLM_API_KEY` in `sandbox.pass_env`
  are configured. See [Auto Review](docs/auto-review.md) for full OCI details and
  [OCI certification](docs/certification/oci-certification.md).
- **Verify first:** Run `caduceus doctor --config-check`, then `caduceus doctor --llm-probe`
  (`in_process`) or `caduceus doctor` (OCI), and run `CADUCEUS_DRY_RUN=1 caduceus run` to test
  config, auth, and repo discovery (it skips PR discovery and review dispatch).

## Authentication and repositories

- **GitHub App (recommended):** `github_app:` mints per-installation tokens for GitHub API calls
  and bare-mirror HTTPS fetches (no SSH key or git credential helper needed) and enables the
  advisory `caduceus-review` Check Run.
- **Static GitHub token / PAT (fallback):** `CADUCEUS_GITHUB_TOKEN` → `GITHUB_TOKEN`, falling
  back to `gh auth token` (only the `gh auth token` rung is deprecated with load-time warnings;
  `github_token` in YAML fails load). Static tokens publish sticky comments only (no Check Run).
- **Mirrors:** Reviews maintain bare mirrors with an `origin` remote under `repo_storage_root`
  (default `<state_dir>/repos`), skipping fork PRs unless opted in via `review.fork_policy`
  (quarantine clones). Pre-cloned `~/projects/<owner>/<repo>` checkouts are not required for PR
  review (`caduceus worktree-gc` sweeps stale worktrees from them if present, not main clones).

## Review defaults

| Key | Default | Behaviour |
|---|---|---|
| `review.engine` | `in_process` | `in_process` (no `sandbox:`) or `oci` (pinned `sandbox:`) |
| `review.checks_enabled` | `true` | Advisory Check Run (App auth, non-fork; summary-only) |
| `review.publication_mode` | `update` | `update`, `new_comment`, or `update_notify_on_change` |
| `review.require_ci_pass` | `true` | Skip known-red CI heads; pending/absent CI admits |
| `review.cancel_if_merged` | `true` | Skip or cancel reviews once a PR merges |
| `review.draft_pull_requests` | `false` | Skip draft PRs unless set to `true` |
| `review.token_ceiling` | `6000000` | Per-review cap (`3000000` frugal; optional `usd_ceiling`) |
| `review.max_changed_files` | `300` | Prep file cap (`1..=1000`; pair with `token_ceiling`) |
| `review.rerun_command` | `/caduceus review` | Re-run trigger (`feedback_author_allowlist`) |

## CLI

Bare `caduceus` prints help and exits `0`. Full flags and exit codes: [docs/cli.md](docs/cli.md).

| Command | Purpose |
|---|---|
| `caduceus run [--loop]` | Run one tick (cron) or loop every `poll_interval_seconds` |
| `caduceus doctor --config-check` | Validate the flat 3.0 config and print LLM/engine advisories |
| `caduceus doctor [--llm-probe]` | Check OCI readiness, or probe LLM gateway/model capabilities |
| `caduceus status [--json]` | Daemon state and review counts (`0` ok, `1` corrupt, `2` empty) |
| `caduceus review [list\|show\|reset\|reprocess\|remove]` | Inspect or recover review entries |
| `caduceus logs [--lines N] [--follow]` | Tail the daemon log file |
| `caduceus migrate-state --to-sqlite` | Move JSON state (default) to SQLite |
| `caduceus worktree-gc [--dry-run]` | Sweep stale worktrees (config GC age) |

Never hand-edit daemon state, claim files, or transcripts; use the CLI and
[docs/recovery.md](docs/recovery.md). Outgoing PR comments and Check Runs pass through the
public-voice filter (`comment_forbidden_strings`).

## Upgrading from 2.x

3.0 is a clean-slate, review-only release. Use a fresh `state_dir` (pre-3.0 SQLite stores are
refused unmodified) and a fresh flat YAML config (2.x keys and the `caduceus:` wrapper fail
load). Validate it with `caduceus doctor --config-check`; see
[docs/migration.md](docs/migration.md) and [docs/release-notes.md](docs/release-notes.md).

## Documentation

- [Install](docs/install.md) · [Configuration](docs/configuration.md) ·
  [GitHub App setup](docs/github-app-setup.md) ·
  [Operations](docs/operations.md) · [CLI reference](docs/cli.md)
- [Auto Review](docs/auto-review.md) ·
  [Architecture](docs/architecture/auto-review.md) ·
  [Recovery](docs/recovery.md) · [Packaging](packaging/README.md)
- [Migration](docs/migration.md) · [Release notes](docs/release-notes.md) ·
  [Security](SECURITY.md)
- Contributing & license (MIT): [LICENSE](LICENSE) ·
  [CONTRIBUTING.md](CONTRIBUTING.md) · [RELEASING.md](RELEASING.md) ·
  [CHANGELOG.md](CHANGELOG.md) · [AGENTS.md](AGENTS.md)
