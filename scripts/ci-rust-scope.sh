#!/usr/bin/env bash
# Shared Rust-suite scope detection for the rust-stable and clippy jobs.
# Invoked only on pull_request events; push and schedule skip this step.
#
# Usage (from the repository root, after a full-history checkout):
#   PR_BASE=<sha> PR_HEAD=<sha> GITHUB_OUTPUT=<file> bash scripts/ci-rust-scope.sh
#
# Writes rust_needed=true|false to $GITHUB_OUTPUT and prints the same
# decision. Workflows execute the base-branch copy of this script, not
# the PR checkout. Native git-diff scope detection (no third-party filter
# action). The Rust jobs are needed unless EVERY changed file is
# provably Python / packaging / non-ci workflow surface. Docs and
# markdown are Rust-relevant: tests pin operator docs and README
# contracts. Anything else — including paths this list does not know
# about — runs the full suite. When in doubt, run it. Workflow files
# other than ci.yml itself are provably non-Rust (they cannot affect
# cargo outcomes), so they join the allowlist explicitly; ci.yml stays
# relevant so edits to these job definitions are exercised pre-merge,
# and any future workflow file defaults to relevant.
set -euo pipefail

base_sha="${PR_BASE:-}"
head_sha="${PR_HEAD:-}"
if [ -z "$base_sha" ] || [ -z "$head_sha" ]; then
  echo "usage: PR_BASE=<sha> PR_HEAD=<sha> $0" >&2
  exit 2
fi
if [ -z "${GITHUB_OUTPUT:-}" ]; then
  echo "GITHUB_OUTPUT must be set" >&2
  exit 2
fi

merge_base="$(git merge-base "$base_sha" "$head_sha")"
rust_needed=false
while IFS= read -r -d '' file; do
  case "$file" in
    packaging/config.yaml)
      rust_needed=true
      ;;
    packaging/*|scripts/packaging-ci*|pyproject.toml|uv.lock|tests/*.py|.github/workflows/codeql.yml|.github/workflows/macos.yml|.github/workflows/commit-policy.yml|.github/workflows/oci-certify.yml|.github/workflows/oci-live-nightly.yml|.github/workflows/packaging.yml|.github/workflows/release.yml|.github/workflows/release-worker-image.yml|.github/workflows/repro-attribution.yml)
      ;;
    *)
      rust_needed=true
      ;;
  esac
done < <(git diff --name-only -z "$merge_base" "$head_sha")
echo "rust_needed=$rust_needed" >> "$GITHUB_OUTPUT"
echo "rust_needed=$rust_needed (merge-base $merge_base)"
