#!/usr/bin/env bash
# On pull requests rust-stable and clippy run the base branch's copy after full checkout.
# PR_BASE=<sha> PR_HEAD=<sha> GITHUB_OUTPUT=<file> bash scripts/ci-rust-scope.sh
#
# Rust contracts read docs and some workflows directly. Only exempt known unrelated paths.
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

only_exempt_paths() {
  local file
  while IFS= read -r -d '' file; do
    case "$file" in
      packaging/config.yaml|tests/unit/discovery_check.py) return 1 ;;
      packaging/*|scripts/packaging-ci*) ;;
      pyproject.toml|uv.lock|tests/*.py) ;;
      .github/workflows/codeql.yml|.github/workflows/commit-policy.yml) ;;
      .github/workflows/macos.yml|.github/workflows/packaging.yml) ;;
      .github/workflows/oci-certify.yml|.github/workflows/oci-live-nightly.yml) ;;
      .github/workflows/release.yml) ;;
      *) return 1 ;;
    esac
  done
}

# A rename must also expose the deleted path. With pipefail, even a partial diff
# cannot authorize a skip if Git fails.
rust_needed=true
if git diff --merge-base --no-renames --name-only -z "$base_sha" "$head_sha" -- |
    only_exempt_paths; then
  rust_needed=false
fi
echo "rust_needed=$rust_needed" >> "$GITHUB_OUTPUT"
echo "rust_needed=$rust_needed"
