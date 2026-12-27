# Install

Caduceus is a standalone review-only daemon: it polls GitHub for pull
requests on the repos you list, runs each admitted review, and posts the
verdict to the PR. One `caduceus` binary, one YAML file, one state
directory — no plugins, wrappers, or pre-cloned repos. This page installs
the binary; [configuration.md](configuration.md) explains every key and
[operations.md](operations.md) covers running it.

## Prerequisites

- Linux x86_64 (the published release binary; the crate also builds on
  macOS under CI). No Windows support.
- Git on `PATH` — the daemon maintains its own bare mirrors under the
  state directory, authenticating fetches with the same GitHub
  credentials, and never pushes.
- Rust 1.97+ only if you build from source.
- GitHub credentials: a GitHub App (`github_app:` block) or
  `CADUCEUS_GITHUB_TOKEN` in the environment. See
  [configuration.md](configuration.md#github-authentication).
- For the default in-process review engine: an LLM gateway reachable from
  the host (`CADUCEUS_LLM_BASE_URL`, `CADUCEUS_LLM_MODEL`,
  `CADUCEUS_LLM_API_KEY`). No container engine is needed.
- Docker or Podman only for `review.engine: oci` (see
  [configuration.md](configuration.md#review-engine)).

## Install the binary

From a GitHub release (preferred):

```bash
base=https://github.com/jrpbuilds/caduceus/releases/download/<tag>
curl -LO "$base/caduceus-<tag>-x86_64-unknown-linux-gnu.tar.gz"
curl -LO "$base/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf caduceus-<tag>-x86_64-unknown-linux-gnu.tar.gz
install -m 0755 caduceus ~/.local/bin/caduceus
```

Or build from source:

```bash
git clone https://github.com/jrpbuilds/caduceus
cd caduceus
cargo build --release --locked
install -m 0755 target/release/caduceus ~/.local/bin/caduceus
```

`caduceus --version` prints the version; a bare `caduceus` prints help and
exits 0 without running a tick.

## Create the config and environment

`caduceus setup` writes a minimal non-secret skeleton at
`~/.config/caduceus/config.yaml` (mode 0600), never overwrites an existing
file, and refuses to run while `$CADUCEUS_CONFIG` is set. The skeleton is
already flat 3.0 shape (no `caduceus:` wrapper) with an active
`review: { engine: in_process }` block (`sandbox:` is commented out). Add
`watched_repos:` if you are not using GitHub App auto-discovery, and export
the `CADUCEUS_LLM_*` variables:

```yaml
poll_interval_seconds: 120
watched_repos:
  - example-org/example-repo
review:
  engine: in_process
  instruction: "Focus on correctness, tests, and security."
```

Secrets never belong in YAML. Put them in an environment file the service
reads (systemd `EnvironmentFile=` syntax):

```bash
# ~/.config/caduceus/environment
CADUCEUS_LLM_BASE_URL=https://llm-gateway.example.com
CADUCEUS_LLM_MODEL=your-model-id
CADUCEUS_LLM_API_KEY=sk-...
# CADUCEUS_LLM_MODEL_VERIFIER=...   # optional; distinct verifier model
# CADUCEUS_GITHUB_TOKEN=...         # or a github_app: block in config.yaml
```

The full schema — `github_app:`, `sandbox:`, budgets, publication modes —
is in [configuration.md](configuration.md). Upgrading a 2.x install? Use a fresh
`state_dir` and a fresh flat config, then follow
[migration.md](migration.md).

## Verify

```bash
caduceus doctor --config-check   # validate flat 3.0 config; exit 0 when valid
caduceus doctor --llm-probe      # probe the LLM gateway (in-process engine)
caduceus run                     # one tick
caduceus status                  # review-queue phases; exit 2 before first tick
caduceus logs --follow           # tail <state_dir>/processor.log
```

Plain `caduceus doctor` runs live OCI readiness and exits 0 only on
`Ready`; with no `sandbox:` section (the in-process engine) it reports
`Unavailable` — use `--config-check` and `--llm-probe` there, and reach
`Ready` before enabling `review.engine: oci`. Flag and exit-code detail is
in the [CLI reference](cli.md).

## Run under systemd

The shipped units run `ExecStart=/usr/bin/caduceus run --loop` with
`Restart=on-failure` and log to the journal (`SyslogIdentifier=caduceus`).
There is no timer unit; `--loop` is the primary mode.

- System service (RPM/deb installs): config pinned at
  `/etc/caduceus/config.yaml` via `CADUCEUS_CONFIG` in
  `/etc/caduceus/environment` (mode 0600); state in `/var/lib/caduceus`
  under the `caduceus` service user. Start with
  `sudo systemctl enable --now caduceus`; read with
  `journalctl -u caduceus -f`.
- User service: config found by normal discovery at
  `~/.config/caduceus/config.yaml`, optional secrets in
  `~/.config/caduceus/environment`, state in `~/.local/state/caduceus`.
  Start with `systemctl --user enable --now caduceus`; read with
  `journalctl --user -u caduceus -f`.

Without systemd, prefer `caduceus run --loop` under a supervisor (or wrap cron with `flock -n`)
for strict single-process pacing; overlapping cron ticks stay duplicate-safe via per-target
leases, `publish.lock` + CAS, per-run `lifecycle.lock`, and `CadenceGate` (`last_tick_finished`).

## RPM and deb

RPM and deb packages from `packaging/` install the binary, units, system
user, config skeletons, and a man page
([packaging/README.md](../packaging/README.md)). Verify published files
(`PUBKEY` is the release public key) before install:

```bash
sha256sum -c --ignore-missing SHA256SUMS
gpg --verify SHA256SUMS.asc SHA256SUMS
gpg --verify caduceus_<version>_amd64.deb.asc caduceus_<version>_amd64.deb
rpm --import PUBKEY
rpm -K caduceus-<version>-1.*.rpm
```

Removing a package never deletes `/var/lib/caduceus`; purge by hand after stopping the service.

## Next steps

1. Fill in [configuration.md](configuration.md) — auth, `review:` knobs,
   `sandbox:` for the OCI engine.
2. Follow [operations.md](operations.md) for the run/status/doctor/gc loop
   and troubleshooting.
3. Command and exit-code reference: [cli.md](cli.md). State repair: [recovery.md](recovery.md).
