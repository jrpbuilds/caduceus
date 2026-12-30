# Releasing

This is the maintainer runbook for a public Caduceus release.
Release only from a reviewed, clean `main` checkout. Do not
move or rewrite a published release tag — a bad release gets
a follow-up patch, never a retag.

## Versioning

Caduceus follows [Semantic Versioning 2.0.0](https://semver.org/).
The versioned surface — what a version number promises
something about — is:

- **The `caduceus` CLI.** Subcommands, flags, exit codes,
  and the `--json` output shape of `status`.
- **The `Config` YAML schema.** Field names, types, and
  defaults in the flat 3.0 schema (`review:`, `sandbox:`,
  `github_app:`, and top-level keys). `serde` rejects
  unknown fields on purpose: an unknown key is a config
  error, never a silent ignore.
- **The worker contract.** The `caduceus worker-run` OCI
  input/output envelope (`CADUCEUS_INPUT_PATH`,
  `CADUCEUS_RESULT_PATH`, `CADUCEUS_REPO_PATH`,
  `CADUCEUS_SANDBOX_*`) and the exit-code semantics.
- **The state format.** JSON review store files
  (`review_queue.json`, `review_state.json`,
  `review_history.json`, `review_ci_rejections.json`,
  `state_meta.json`) and the SQLite schema. The daemon
  validates both at open and refuses to run against an
  unknown schema.
- **`comment_forbidden_strings`.** The public-voice reject
  list is part of the surface; the shipped default is empty
  (`[]`). Changing the key's meaning is a breaking change.

A breaking change is any change to the surface above that
could make an existing installation behave differently
without the operator opting in.

- Use a **patch** release for compatible fixes.
- Use a **minor** release for compatible additions and
  documented deprecations.
- Use a **major** release for a change that requires
  operator action — a removed or incompatible public
  interface, or a state format change. Every breaking
  state change must ship with a tested migration path and
  clear guidance, documented before the release is tagged.

Record all operator-visible changes in
[CHANGELOG.md](CHANGELOG.md).

## Prepare the release

1. **Green main.** The tip of `main` passes CI and your
   working tree is clean. Commits follow the scoped
   Conventional Commit rules in `AGENTS.md` /
   `CONTRIBUTING.md`.
2. **Bump the version.** `Cargo.toml` is the source of
   truth (`version = "X.Y.Z"`). Update `Cargo.lock`,
   `pyproject.toml`, and `uv.lock` alongside it so
   `--locked` and `uv sync --frozen` stay green. Set
   `packaging/rpm/caduceus.spec` `Version:` to the same
   value, then confirm the crate and spec agree:

   ```bash
   cargo_version=$(awk '
       /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
       /^\[/ { in_pkg = 0 }
       in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
           sub(/^[^"]*"/, "")
           sub(/".*$/, "")
           print
           exit
       }
   ' Cargo.toml)
   spec_version=$(rpmspec -q --srpm --qf '%{VERSION}\n' packaging/rpm/caduceus.spec)
   test -n "$cargo_version" && test "$cargo_version" = "$spec_version"
   ```

   Packaging CI fails closed if those versions, or the
   built deb version, disagree. Commit as
   `chore(release): bump to vX.Y.Z`.
3. **Finalise the changelog.** In `CHANGELOG.md`, rename
   `## [Unreleased]` to `## [X.Y.Z] - <date>`, open a fresh
   empty `## [Unreleased]`, and fix the compare links at
   the bottom (`[Unreleased]` → `compare/vX.Y.Z...HEAD`,
   `[X.Y.Z]` → `releases/tag/vX.Y.Z`). Commit.
4. **Document and gate.** Update operator documentation for
   every public change. Review `SECURITY.md` when the
   release fixes a security issue. Run the full gate on the
   release commit:

   ```bash
   cargo fmt --check
   cargo clippy --locked --all-targets -- -D warnings
   cargo test --locked --all-targets
   uv run pytest -q tests/unit/
   cargo build --locked --release
   ```

   Run these with the Rust version declared in `Cargo.toml`
   from a clean checkout. Do not release on a failed,
   skipped, or waived check.

## Publish

1. Commit the version, changelog, and documentation
   updates.
2. Create an annotated tag for that exact commit (use `-s`
   when a GPG signing key is configured):

   ```bash
   git tag -a vX.Y.Z -m "caduceus vX.Y.Z"
   ```

3. Push `main` and the tag without force-pushing:

   ```bash
   git push origin main
   git push origin vX.Y.Z
   ```

4. The `release` workflow (`.github/workflows/release.yml`)
   does the rest — note that CI does *not* run for tags, so
   this workflow is the tag's only gate. It verifies the tag
   matches both `Cargo.toml` and `packaging/rpm/caduceus.spec`
   `Version:` (a mismatch fails the run — that's the point),
   runs the gates, builds the glibc-2.34 portable release
   binary with the pinned EL9 builder, builds and smoke-tests
   `caduceus-<tag>-x86_64-unknown-linux-gnu.tar.gz`, Fedora
   and EL9 `.rpm` packages, and the Debian/Ubuntu `.deb`,
   generates `SHA256SUMS` covering all four artifacts, slices
   the matching `## [X.Y.Z]` section out of `CHANGELOG.md`,
   and publishes the GitHub release with those notes and
   artifacts. Mark it as the latest release only when it is
   the highest supported non-prerelease. The
   `release-worker-image` workflow
   (`.github/workflows/release-worker-image.yml`) runs on the
   same tag. Job `publish-worker` publishes the production
   image `ghcr.io/jrpbuilds/caduceus-worker` (`X.Y.Z` and
   `latest`) and records the digest-only pin
   `ghcr.io/jrpbuilds/caduceus-worker@sha256:...`. Job
   `publish` still publishes the contract-fixture image
   `ghcr.io/jrpbuilds/caduceus-worker-reference`. Because
   `release-worker-image.yml` typically finishes before
   `release.yml` completes its live certification matrix,
   `gh release view` often finds no GitHub Release yet and
   skips appending the image digests to the release notes.
5. **Verify.** The published tag resolves to the reviewed
   release commit; the release notes match the changelog
   section; the tarball and checksum are attached. If the
   production worker pin is missing from the notes, paste
   `ghcr.io/jrpbuilds/caduceus-worker@sha256:...` from the
   `release-worker-image` workflow summary. Download, unpack,
   `./caduceus --version` — it should print the released
   version. The project does not publish to crates.io.

If a step fails before publishing: fix, merge to `main`,
delete the tag (`git push origin :refs/tags/vX.Y.Z`), retag
from the new tip. Tags are cheap until they are published.

## Packages

Confirm the published-package maintainer identity is
`Jake Paine <jrp.builds@proton.me>` before building. That
value must appear as `Maintainer:` in
`packaging/debian/control`, as the `CADUCEUS_MAINTAINER`
default in `packaging/debian/build-deb.sh`, and as
`Packager:` in `packaging/rpm/caduceus.spec`. Do not
publish packages that still carry a placeholder identity.

Add a `%changelog` entry to `packaging/rpm/caduceus.spec`
for this release build. Use the RPM date format
(`* DDD MMM DD YYYY Name <email> - X.Y.Z-1`), the same
maintainer identity, and a weekday that matches the
calendar date (`date -d YYYY-MM-DD`). `rpmbuild` warns
when `%changelog` has no entries.

`.github/workflows/release.yml` automatically builds,
smoke-tests, and attaches the `.tar.gz`, Fedora/EL9 `.rpm`,
`.deb`, and `SHA256SUMS` using the pinned EL9 builder on
tag push. To reproduce or rebuild the packages locally with
the EL9 driver so the RPM and deb glibc 2.34 floor checks
pass (no manual Source0 or Source1 copies):

```bash
packaging/el9/build-binary.sh ./caduceus
packaging/rpm/build-rpm.sh ./caduceus X.Y.Z
packaging/debian/build-deb.sh ./caduceus X.Y.Z
```

To smoke-test locally with the same scripts CI uses, run
inside ephemeral Fedora and Ubuntu LTS containers as root
(the scripts mutate container system files). Pass the
release binary:

```bash
# Fedora container as root. Install:
#   rpm-build rpm-sign systemd-rpm-macros binutils git
#   gzip findutils tar gnupg2
CADUCEUS_PACKAGE_BINARY=/path/to/caduceus \
  bash scripts/packaging-ci-rpm.sh

# Ubuntu LTS container as root. Install:
#   dpkg-dev binutils rpm gnupg
CADUCEUS_PACKAGE_BINARY=/path/to/caduceus \
  bash scripts/packaging-ci-deb.sh
```

GPG signing is optional and required only when publishing
signed artifacts. When signing, use the release key via
`packaging/sign-packages.sh`. `rpmsign --addsign` embeds the
OpenPGP signature into `.rpm` files in place, changing their
bytes: sign the RPMs first, then build `SHA256SUMS` over the
`.tar.gz`, the signed RPMs, and the `.deb`, and detach-sign
the `.deb` and `SHA256SUMS` last. The script refuses to run
when `CADUCEUS_GPG_KEY` is unset or the key UID does not
match `Jake Paine <jrp.builds@proton.me>`. Confirm the
signed package versions match `Cargo.toml` and the release
tag.

```bash
CADUCEUS_GPG_KEY=<release-key> packaging/sign-packages.sh \
  caduceus-X.Y.Z-1.*.rpm
sha256sum caduceus-*.tar.gz caduceus-X.Y.Z-1.*.rpm \
  caduceus_X.Y.Z_amd64.deb > SHA256SUMS
CADUCEUS_GPG_KEY=<release-key> packaging/sign-packages.sh \
  caduceus_X.Y.Z_amd64.deb SHA256SUMS
```

Unsigned releases publish the `.tar.gz`, `.rpm`, `.deb`, and
`SHA256SUMS`. Signed releases also publish `.deb.asc`,
`SHA256SUMS.asc`, and the ASCII-armored public key.
Installer verification commands are in
[docs/install.md](docs/install.md).

## After release

- Confirm the GitHub release, tag, changelog, and installed
  version agree.
- Watch issue reports and security mail for regressions.
- Keep the next user-visible change under `[Unreleased]`.

If a release is defective, do not retag or force-push.
Publish a follow-up patch as soon as it is safe, document
the impact in the changelog, and update the GitHub release
notes with an operator-facing warning when appropriate.
Handle vulnerabilities through `SECURITY.md`, not public
issues.
