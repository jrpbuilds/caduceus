# Packaging

OS packaging for standalone (non-Hermes) Caduceus installs: systemd units,
RPM, and deb. The Hermes plugin is not part of these packages.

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
- `sysusers.d/caduceus.conf` — service user definition (the follow-up
  RPM/deb packaging runs it through `systemd-sysusers`, the deb with an
  `adduser` fallback)
- `config.yaml` — system configuration skeleton installed to
  `/etc/caduceus/config.yaml` and shipped as the doc example
- `environment` — service environment skeleton (secrets; edit on the host)
- `rpm/caduceus.spec` — single RPM spec for Fedora/Rocky/RHEL
  (added by a follow-up packaging change)
- `debian/` — deb control files, maintainer scripts, and build script
  (added by a follow-up packaging change)

Removing a package never deletes `/var/lib/caduceus`; purge data by hand
after stopping the service if you really mean it.
