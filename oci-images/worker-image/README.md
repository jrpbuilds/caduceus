# caduceus-worker (image v3)

The canonical production OCI worker image: the `caduceus`
binary as entrypoint (`caduceus worker-run`, exec-form, no
shell, no harness) + `git` + CA roots on debian-slim. This
is the image `sandbox.image` pins for `executor_mode: oci`
after the first-class binary slices (#710–#712) land — not
to be confused with `worker-reference-image/` (busybox
contract fixture, no LLM tooling).

Build context is this directory. The binary is staged into
the context at build time as `./caduceus` (git-ignored,
never committed); the Containerfile copies it to
`/usr/local/bin/caduceus`.

## Build from the repo alone

```bash
cargo build --release --locked --bin caduceus
cp target/release/caduceus plugin-assets/worker-image/caduceus
docker build -t caduceus-worker:dev plugin-assets/worker-image
```

(Podman works identically: `podman build`.)

Smoke: `docker run --rm caduceus-worker:dev` with no
contract env must fail loud (missing `CADUCEUS_INPUT_PATH`
etc. named) — never a silent success. CI's
`oci-worker-image` job builds exactly this way and asserts
the entrypoint/`USER`/contents pins below.

## Publish + pin (#705/#713)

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
  the release workflow asserts (#857); `created` derives from
  `SOURCE_DATE_EPOCH` (else the latest commit time), as in the
  workflow. Record the digest from
  the push output / `docker buildx imagetools inspect`:

  ```bash
  epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
  created="$(date -u -d "@$epoch" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$epoch" +%Y-%m-%dT%H:%M:%SZ)"
  docker buildx build --platform linux/amd64 --provenance mode=max \
    -f plugin-assets/worker-image/Containerfile \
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
    --push plugin-assets/worker-image
  ```

  Use `unknown` for the revision annotation on a purely local
  build with no source SHA. SBOM attestation is deferred (#857
  decision; SLSA provenance attaches via `mode=max` — revisit
  during OCI lab scoping, #780).

  Warning: a plain `docker push` of a `docker build` result
  publishes Docker-format (`application/vnd.docker.*`) media
  types, not OCI media types. That path is interoperable but
  non-canonical — never use it for the published pin.

The stanza pin is **digest-only** — `ghcr.io/jrpbuilds/caduceus-worker@sha256:<64hex>`
— because the shipped `sandbox.image` validator accepts
exactly that form; `:<tag>@sha256:` and tag-only refs are
load errors. The digest documented for operators lives in
`docs/auto-review.md` (#705); this slice feeds it.

The Containerfile pins exact apt versions
(`git=1:2.47.3-0+deb13u1`, `ca-certificates=20250419+deb13u1`)
and asserts `git --version` at build. Record both pins and
the asserted version alongside each published digest, and
update the pins with any base bump.

## Runtime defaults (C4: pin or defer, per item)

| Item | Posture | Where it lives |
|---|---|---|
| Non-root `USER` | **Pinned** | `USER caduceus` (uid 10001) in the Containerfile; CI inspect-asserts a non-root user. Rootful renderer modes may override via `--user <worktree-owner>` (shipped identity matrix) — that is the daemon's pin, this is the floor. |
| `cap_drop: ALL` | **Pinned** | Shipped renderer emits `--cap-drop ALL` unconditionally (`sandbox_renderer.rs`); non-root USER is defence-in-depth beneath it. |
| `no_new_privileges` | **Pinned** | Shipped renderer emits `--security-opt no-new-privileges` unconditionally. |
| tmpfs `noexec` | **Deferred on record** | The shipped renderer mounts `/tmp` tmpfs by size only. Adding `noexec` needs an exec-need audit of `/tmp` consumers (worker-run scratch, git temp files) plus renderer pin updates — that change belongs with the renderer, not this image. What would change it: the audit shows no exec from `/tmp`, then the renderer gains `noexec` and the sandbox pins follow. Until then the tmpfs is size-bounded and the rootfs is read-only. |
| Digest pin required | **Pinned** | Shipped `resolve_sandbox` validator: digest-only `name@sha256:<64hex>` form mandatory, tag-only is a load error (config tests pin it). |
| Pull policy | **Pinned** | Shipped `sandbox.pull_policy` enum (default `if_missing`) + live readiness gate; `never`/`always` are operator choices. |
| Seccomp (R53C J4) | **Deferred on record** | No seccomp profile is emitted today; profile selection is R53C brokering-track work (J4/J5 pins stand there). An OCI image cannot carry a portable default seccomp profile — this item lands renderer-side when J4 rules, not in the Containerfile. |
| CA roots | **Pinned (dual)** | The binary's reqwest `rustls-tls` bundles webpki roots (verified: `webpki-roots` in `Cargo.lock`); `ca-certificates` is also installed for git's HTTPS leg. |

## Contract env the entrypoint reads

Set by the daemon's binary-mode spec (slices 1–3): the
canonical run keys plus `CADUCEUS_INPUT_PATH`
(host-written prep envelope in `/output`),
`CADUCEUS_RESULT_PATH`, `CADUCEUS_REPO_PATH` (read-only
mirror mount), stanza `CADUCEUS_SANDBOX_MODEL` /
`CADUCEUS_SANDBOX_BASE_URL` / `CADUCEUS_SANDBOX_VERIFIER_MODEL`,
and the dedicated worker key via same-name `pass_env`
(`CADUCEUS_WORKER_LLM_API_KEY`). The host LLM key, GitHub
credentials, daemon config, and state DB never enter the
container.
