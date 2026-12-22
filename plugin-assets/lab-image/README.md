# caduceus-lab (Track L, slice L1 #927)

The amd64-only PHP test-execution image for the Phase 5 OCI
verification lab: PHP 8.4 CLI + a minimal extension set
(mbstring, xml, curl, zip) + Composer + Node.js 22.23.3
(npm) + `git` + CA roots on debian-slim, running as
non-root `caduceus` (uid 10001) with no `ENTRYPOINT`
(arbitrary profile argv overrides; the default
`CMD ["php", "--version"]` is smoke-only). Node exists so
lab setup can run the reference client's `npm ci` + asset
build before PHP tests, as its CI does.

This is the lab test-execution surface, distinct from
`caduceus-worker` (the production review engine — changes
there mean the shipped `caduceus` binary, not this image)
and from the busybox contract fixture. Say which surface a
change means before making it.

> **Name ruled, publish pending.** The GHCR name is
> `ghcr.io/jrpbuilds/caduceus-lab` (Jake, 2026-12-21,
> Q-P5-07/J5): generic "lab" rather than a PHP-specific
> name, as the image may serve generic/test use later.
> Nothing has been published under it: publication is
> tag-gated on the pending `v3.0.0` tag (to be cut after
> the #857/L1 workflow merges; below). Do not claim the
> name with a manual push.

## What the image contains

| Piece | Posture |
|---|---|
| Base | `debian:trixie-slim` pinned by linux/amd64 manifest digest — the same pin as the production worker image, verified live at build time (see the Containerfile comment for the date and command). |
| PHP | `php8.4-cli` plus `php8.4-mbstring`, `php8.4-xml`, `php8.4-curl`, `php8.4-zip`, named explicitly so the version never floats silently; CI asserts `php -v` reports 8.4. |
| Composer | 2.11.4, copied from the official `composer:2.11.4` image pinned by manifest digest; CI asserts `composer --version` reports 2.11.4. |
| Node.js | 22.23.3 (npm 10.9.9 bundled), copied from the official `node:22.23.3-trixie-slim` image pinned by linux/amd64 manifest digest — same trixie userland as the base; CI asserts `node --version` reports `v22.23.3` and `npm --version` runs as the lab user. |
| git + CA roots | Installed for public-source fetches during lab setup. |
| Credentials / private deps | **None, by design (R40).** No baked config, credentials, or private-dependency support of any kind: the image works with public-registry fetches only, and dependency installation happens at lab setup time. |

## Build from the repo alone

No staged binary — the build context is just this directory:

```bash
docker build --pull \
  -f plugin-assets/lab-image/Containerfile \
  -t caduceus-lab:local \
  plugin-assets/lab-image
```

(Podman works identically: `podman build`. Add
`--platform linux/amd64` where the host default differs.)

Smoke (also what CI asserts):

```bash
docker run --rm caduceus-lab:local
docker run --rm --entrypoint /bin/sh caduceus-lab:local -c '
  set -eu
  php -v
  composer --version
  node --version
  npm --version
  git --version
  test -s /etc/ssl/certs/ca-certificates.crt
  uid="$(id -u)"
  echo "container uid: $uid"
  [ "$uid" != "0" ]
'
```

## Publish + pin

Publication paths:

- **Release workflow (canonical)** (`.github/workflows/release-worker-image.yml`,
  job `publish-lab`): runs only on `v*` tags from the
  canonical repository. It builds this image locally,
  verifies the contract (non-root USER, no entrypoint,
  php/composer/git/node present) *before* publishing, then pushes
  `ghcr.io/jrpbuilds/caduceus-lab:<version>` + `:latest`
  for `linux/amd64` only, with `provenance: mode=max`,
  `sbom: false` (SBOM attestation deferred), manifest
  annotations, a post-push imagetools assert on the
  published digest, and a digest-only pin echoed into the
  workflow summary and release notes.
- **Manual push (OCI / buildx path)**: an operator with GHCR
  credentials publishes with buildx directly (never
  `docker build` + tag + push), so the result carries OCI
  media types and the manifest annotations the release
  workflow asserts; `created` derives from
  `SOURCE_DATE_EPOCH` (else the latest commit time), as in
  the workflow. Record the digest from the push output /
  `docker buildx imagetools inspect`:

  ```bash
  epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
  created="$(date -u -d "@$epoch" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$epoch" +%Y-%m-%dT%H:%M:%SZ)"
  docker buildx build --platform linux/amd64 --provenance mode=max \
    -f plugin-assets/lab-image/Containerfile \
    --annotation org.opencontainers.image.created="$created" \
    --annotation org.opencontainers.image.version=<version> \
    --annotation org.opencontainers.image.revision=<full-source-sha> \
    --annotation org.opencontainers.image.source=https://github.com/jrpbuilds/caduceus \
    --annotation org.opencontainers.image.title=caduceus-lab \
    --annotation org.opencontainers.image.description="Caduceus lab PHP test-execution image: PHP 8.4 + Composer + git + Node 22 on debian-slim (amd64)" \
    --annotation org.opencontainers.image.base.name=docker.io/library/debian:trixie-slim \
    --annotation org.opencontainers.image.base.digest=sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea \
    --annotation org.opencontainers.image.licenses=MIT \
    -t ghcr.io/jrpbuilds/caduceus-lab:<version> \
    -t ghcr.io/jrpbuilds/caduceus-lab:latest \
    --push plugin-assets/lab-image
  ```

  Use `unknown` for the revision annotation on a purely
  local build with no source SHA.

  Warning: a plain `docker push` of a `docker build` result
  publishes Docker-format (`application/vnd.docker.*`) media
  types, not OCI media types. That path is interoperable but
  non-canonical — never use it for the published pin.

The lab pin is **digest-only** —
`ghcr.io/jrpbuilds/caduceus-lab@sha256:<64hex>` — because
the shipped `sandbox.image` validator accepts exactly that
form and the lab profile validator requires it too;
tag-only refs and `:<tag>@sha256:` refs are load errors.
Record the first published digest on #927 at the tag moment
and verify it with a clean-store pull before relying on it.

## Runtime defaults

| Item | Posture |
|---|---|
| Non-root `USER` | **Pinned** — `USER caduceus` (uid 10001); CI inspect-asserts it. |
| Entrypoint | **None** — lab dispatch passes arbitrary argv; the default `CMD ["php", "--version"]` is smoke-only. |
| `HOME` / `TMPDIR` | **Pinned** — both `/tmp` (the bounded tmpfs the renderer mounts). |
| Architecture | **amd64 only** (`linux/amd64`); no multi-arch variants. |
| SBOM | **Deferred** — `sbom: false`; SLSA provenance attaches via `provenance: mode=max`. |
