# caduceus-worker (image v3)

The canonical production OCI worker image: the `caduceus`
binary as entrypoint (`caduceus worker-run`, exec-form, no
shell, no harness) + `git` + CA roots on debian-slim. This
is the image `sandbox.image` pins for `review.engine: oci` —
not to be confused with `worker-reference-image/` (busybox
contract fixture, no LLM tooling).

Build context is this directory. The binary is staged into
the context at build time as `./caduceus` (git-ignored,
never committed); the Containerfile copies it to
`/usr/local/bin/caduceus`.

## Build from the repo alone

```bash
cargo build --release --locked --bin caduceus
cp target/release/caduceus oci-images/worker-image/caduceus
docker build -t caduceus-worker:dev oci-images/worker-image
```

(Podman works identically: `podman build`.)

Smoke: `docker run --rm caduceus-worker:dev` with no
contract env must fail loud (missing `CADUCEUS_INPUT_PATH`
etc. named) — never a silent success. CI's
`oci-worker-image` job builds exactly this way and asserts
the entrypoint/`USER`/contents pins below.

## Publish + pin

Publication paths, either way the result is the canonical
pin:

- **Release workflow** (`.github/workflows/release-worker-image.yml`,
  job `publish-worker`): on each `vX.Y.Z` tag it builds the
  release binary, builds this image, pushes
  `ghcr.io/jrpbuilds/caduceus-worker:<version>` + `:latest`,
  and echoes the digest into the workflow summary + release
  notes.
- **Manual push (OCI / buildx path)**: an operator with GHCR
  credentials stages the binary as above, then publishes with
  buildx directly (never `docker build` + tag + push), so the
  result carries OCI media types and the manifest annotations
  the release workflow asserts; `created` derives from
  `SOURCE_DATE_EPOCH` (else the latest commit time), as in the
  workflow. Record the digest from
  the push output / `docker buildx imagetools inspect`:

  ```bash
  epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
  created="$(date -u -d "@$epoch" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$epoch" +%Y-%m-%dT%H:%M:%SZ)"
  docker buildx build --platform linux/amd64 --provenance mode=max \
    -f oci-images/worker-image/Containerfile \
    --annotation org.opencontainers.image.created="$created" \
    --annotation org.opencontainers.image.version=<version> \
    --annotation org.opencontainers.image.revision=<full-source-sha> \
    --annotation org.opencontainers.image.source=https://github.com/jrpbuilds/caduceus \
    --annotation org.opencontainers.image.title=caduceus-worker \
    --annotation org.opencontainers.image.description="Caduceus first-class OCI worker: caduceus binary (worker-run) + git on debian-slim" \
    --annotation org.opencontainers.image.base.name=docker.io/library/debian:trixie-slim \
    --annotation org.opencontainers.image.base.digest=sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea \
    --annotation org.opencontainers.image.licenses=MIT \
    -t ghcr.io/jrpbuilds/caduceus-worker:<version> \
    -t ghcr.io/jrpbuilds/caduceus-worker:latest \
    --push oci-images/worker-image
  ```

  Use `unknown` for the revision annotation on a purely local
  build with no source SHA. SBOM attestation is deferred: SLSA
  provenance attaches via `mode=max`; SBOM is follow-on work.

  Warning: a plain `docker push` of a `docker build` result
  publishes Docker-format (`application/vnd.docker.*`) media
  types, not OCI media types. That path is interoperable but
  non-canonical — never use it for the published pin.

The stanza pin is **digest-only** —
`ghcr.io/jrpbuilds/caduceus-worker@sha256:f2bf8aa303bfff31701d46f934fe2de7a3be95649aed1edbc9dd6fb3b0db3e05`
(v3.0.0; form `name@sha256:<64hex>`) —
because the shipped `sandbox.image` validator accepts
exactly that form; `:<tag>@sha256:` and tag-only refs are
load errors. The digest documented for operators lives in
[docs/auto-review.md](../../docs/auto-review.md).

The Containerfile pins exact apt versions
(`git=1:2.47.3-0+deb13u1`, `ca-certificates=20250419+deb13u1`)
and asserts `git --version` at build. Record both pins and
the asserted version alongside each published digest, and
update the pins with any base bump.

Published record — v3.0.0, commit `73fd3ead`:
`sha256:f2bf8aa303bfff31701d46f934fe2de7a3be95649aed1edbc9dd6fb3b0db3e05`
(apt pins `git=1:2.47.3-0+deb13u1`,
`ca-certificates=20250419+deb13u1`; asserted
`git version 2.47.3`).

## Runtime defaults

Pin-or-defer posture per item. Pinned rows live in the shipped
renderer (`sandbox_renderer.rs`), the `resolve_sandbox`
validator, or this Containerfile; deferred rows are recorded
below the table.

| Item | Posture | Where it lives |
|---|---|---|
| Non-root `USER` | **Pinned** | `USER caduceus` (uid 10001); CI inspect-asserts non-root |
| `cap_drop: ALL` | **Pinned** | Renderer emits `--cap-drop ALL` unconditionally |
| `no_new_privileges` | **Pinned** | Renderer emits `--security-opt no-new-privileges` |
| Digest pin required | **Pinned** | `resolve_sandbox` takes only `name@sha256:<64hex>` |
| Pull policy | **Pinned** | `sandbox.pull_policy` (default `if_missing`) |
| CA roots | **Pinned (dual)** | rustls `webpki-roots` + installed `ca-certificates` (git HTTPS) |

Deferrals on record:

- **Non-root override.** Rootful renderer modes may override the
  image's `USER` via `--user <worktree-owner>` (the shipped
  identity matrix) — that is the daemon's pin; the image's
  non-root `USER` is the floor, and the cap-drop/no-new-privilege
  pins are defence-in-depth beneath it.
- **tmpfs `noexec` — deferred.** The renderer mounts `/tmp`
  tmpfs by size only. Adding `noexec` needs an exec-need audit of
  `/tmp` consumers (worker-run scratch, git temp files) plus
  renderer pin updates — that change belongs with the renderer,
  not this image. Until then the tmpfs is size-bounded and the
  rootfs is read-only.
- **Seccomp — deferred.** No seccomp profile is emitted today; a
  portable default profile is renderer-side work (an OCI image
  cannot carry one). The item lands with the renderer, not in the
  Containerfile.

## Contract env the entrypoint reads

Set by the daemon's binary-mode spec: the
canonical run keys plus `CADUCEUS_INPUT_PATH`
(host-written prep envelope in `/output`),
`CADUCEUS_RESULT_PATH`, `CADUCEUS_REPO_PATH` (read-only
mirror mount), stanza `CADUCEUS_SANDBOX_MODEL` /
`CADUCEUS_SANDBOX_BASE_URL` / `CADUCEUS_SANDBOX_VERIFIER_MODEL`,
and the dedicated worker key via same-name `pass_env`
(`CADUCEUS_WORKER_LLM_API_KEY`). The host LLM key
(`CADUCEUS_LLM_API_KEY`) is never exposed under its
own name: when the worker key is unset (or empty) in
`sandbox.pass_env`, the resolver copies the host
`CADUCEUS_LLM_API_KEY` value into the worker slot,
so operators who need key isolation must set a
distinct `CADUCEUS_WORKER_LLM_API_KEY`. GitHub
credentials, daemon config, and state DB never enter
the container.
