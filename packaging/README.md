# Packaging

OS packaging for Caduceus installs: systemd units, RPM, and deb.

## Layout (locked FHS)

| Payload | Path |
|---|---|
| Binary | `/usr/bin/caduceus` |
| System unit | `/usr/lib/systemd/system/caduceus.service` |
| User unit | `/usr/lib/systemd/user/caduceus.service` |
| System user | `/usr/lib/sysusers.d/caduceus.conf` (`caduceus`, home `/var/lib/caduceus`) |
| System config | `/etc/caduceus/config.yaml` (RPM `%config(noreplace)`, deb conffile) |
| Service environment | `/etc/caduceus/environment` (RPM `%config(noreplace)`, deb conffile, mode `0600`) |
| Example config | `/usr/share/doc/caduceus/examples/config.yaml` |
| System state | `/var/lib/caduceus` (via `StateDirectory=`) |
| User config | `~/.config/caduceus/config.yaml` |
| User state | `~/.local/state/caduceus` |

Both units run `caduceus run --loop` (`Type=simple`, `Restart=on-failure`).
Only the system unit pins `CADUCEUS_CONFIG=/etc/caduceus/config.yaml`; the
user unit relies on normal config discovery. There is no systemd timer in
v1.

## Files in this directory

- `systemd/system/caduceus.service`, `systemd/user/caduceus.service` — units
- `sysusers.d/caduceus.conf` — service user definition (consumed by the
  RPM/deb packaging through `systemd-sysusers`, the deb with an
  `adduser` fallback)
- `config.yaml` — system configuration skeleton installed to
  `/etc/caduceus/config.yaml` and shipped as the doc example
- `environment` — service environment skeleton (secrets; edit on the host)
- `rpm/caduceus.spec` — single RPM spec for Fedora/Rocky/RHEL
- `debian/` — deb control files, maintainer scripts, and build script

Removing a package never deletes `/var/lib/caduceus`; purge data by hand
after stopping the service if you really mean it.

## Architectures

The initial 3.0.0 published packages are `x86_64` / `amd64` only.
`aarch64` / `arm64` packages are out of scope for 3.0.0 and deferred
until after 3.0. The RPM spec declares `ExclusiveArch: x86_64`, and
`debian/build-deb.sh` accepts `amd64` only, as that deliberate scope
decision.

## CI

`.github/workflows/packaging.yml` asserts the RPM spec `Version:`,
`Cargo.toml` version, and deb version match, parses the RPM spec, builds
both packages from a glibc-floor stub, installs them on Fedora and Ubuntu
LTS, and checks payload, conffiles, sysusers, units, and the man page.
