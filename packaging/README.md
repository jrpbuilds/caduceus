# Packaging

OS packaging for Caduceus installs: systemd units, RPM, and deb.

## Layout (locked FHS)

| Payload | Path |
|---|---|
| Binary | `/usr/bin/caduceus` |
| System unit | `/usr/lib/systemd/system/caduceus.service` |
| User unit | `/usr/lib/systemd/user/caduceus.service` |
| System user | `/usr/lib/sysusers.d/caduceus.conf` (`caduceus`, `/var/lib/caduceus`) |
| System config | `/etc/caduceus/config.yaml` (`%config(noreplace)`, deb conffile) |
| Service environment | `/etc/caduceus/environment` (`%config(noreplace)`, deb, `0600`) |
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
- `el9/Containerfile`, `el9/build-binary.sh` — pinned Rocky 9 builder
  (glibc 2.34, Rust 1.97) and release-binary driver
- `rpm/caduceus.spec` — single RPM spec for Fedora/Rocky/RHEL
- `rpm/build-rpm.sh` — stages Source0/Source1 and runs `rpmbuild`
- `debian/` — deb control files, maintainer scripts, and build script
- `sign-packages.sh` — signs `.rpm` (`rpmsign --addsign`) and writes
  detached `.deb.asc` / `SHA256SUMS.asc`

Removing a package never deletes `/var/lib/caduceus`; purge data by hand
after stopping the service if you really mean it.

## Architectures

The initial 3.0.0 published packages are `x86_64` / `amd64` only.
`aarch64` / `arm64` packages are out of scope for 3.0.0 and deferred
until after 3.0. The RPM spec declares `ExclusiveArch: x86_64`, and
`debian/build-deb.sh` accepts `amd64` only, as that deliberate scope
decision.

## Build

Build the release binary in the pinned EL9 environment, then package it.
`podman` or `docker` is auto-detected.

```bash
packaging/el9/build-binary.sh ./caduceus
version=$(awk '
    /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
        sub(/^[^"]*"/, "")
        sub(/".*$/, "")
        print
        exit
    }
' Cargo.toml)
packaging/rpm/build-rpm.sh ./caduceus "$version"
packaging/debian/build-deb.sh ./caduceus "$version"
```

`build-rpm.sh` writes Source0 with `git archive` (or `CADUCEUS_SOURCE_TGZ`)
and Source1 from the given binary. When `[output.rpm]` is omitted it writes
the rpmbuild NVR basename (`caduceus-<version>-1.*.rpm`). Both package
builds fail closed if the ELF needs glibc newer than 2.34 or
`GLIBC_ABI_DT_RELR`.

## Sign

Set `CADUCEUS_GPG_KEY` to the release secret key. The key UID must match
`CADUCEUS_MAINTAINER` (default `Jake Paine <jrp.builds@proton.me>`).
Missing keys fail closed.

```bash
CADUCEUS_GPG_KEY=<key-id> packaging/sign-packages.sh caduceus-*.rpm
sha256sum caduceus-*.rpm caduceus_*.deb > SHA256SUMS
CADUCEUS_GPG_KEY=<key-id> packaging/sign-packages.sh \
  caduceus_*.deb SHA256SUMS
```

RPM signatures are embedded (`rpmsign --addsign` rewrites the `.rpm`
bytes in place), so the RPMs are signed before `SHA256SUMS` is built
over them. Deb and checksum signatures are detached armored files
(`*.deb.asc`, `SHA256SUMS.asc`). Full GitHub releases also include
`caduceus-*.tar.gz` in `SHA256SUMS` (see [RELEASING.md](../RELEASING.md)).

Verify any release (signed or unsigned):

```bash
sha256sum -c SHA256SUMS
```

For signed artifacts only (when `.asc` files and the release public key
are published):

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
gpg --verify caduceus_<version>_amd64.deb.asc caduceus_<version>_amd64.deb
rpm --import <pubkey.asc>
rpm -K caduceus-<version>-1.*.rpm
```

## CI

`.github/workflows/packaging.yml` asserts the RPM spec `Version:`,
`Cargo.toml` version, and deb version match, parses the RPM spec, builds
both packages from a glibc-floor stub, signs them with a throwaway key,
installs them on Fedora and Ubuntu LTS, and checks payload, conffiles,
sysusers, units, and the man page.
