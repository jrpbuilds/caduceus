#!/bin/sh
# Build the caduceus deb from a prebuilt binary by staging a package tree.
#
# Usage:
#   packaging/debian/build-deb.sh <binary> <version> [arch] [output.deb]
#
#   <binary>   prebuilt caduceus binary (x86_64). Build it in a RHEL 9 /
#              Rocky 9 glibc 2.34 environment so the same artifact can ship
#              in the RPM; this script enforces that floor (see below).
#   <version>  package version; must match the Cargo.toml version.
#   [arch]     Debian architecture, default amd64. aarch64/arm64 is out of
#              scope for the initial 3.0.0 packages (see packaging/README.md).
#   [output]   output .deb path, default ./caduceus_<version>_<arch>.deb.
#
# Environment:
#   CADUCEUS_MAINTAINER  Maintainer field for the control file
#                        (default: "Jake Paine <jrp.builds@proton.me>").
#                        Confirm this identity before publishing packages.
#
# Requires dpkg-deb, binutils (readelf), and coreutils. This is a binary
# package build (dpkg-deb --build), matching the vendor repackaging model
# of packaging/rpm/caduceus.spec; it is not a Debian source package.
#
# Example:
#   cargo build --release --locked   # in a glibc 2.34 environment
#   packaging/debian/build-deb.sh target/release/caduceus 2.3.0
set -eu

prog=$0
usage() {
    echo "usage: $prog <binary> <version> [arch] [output.deb]" >&2
}

if [ "$#" -lt 2 ] || [ "$#" -gt 4 ]; then
    usage
    exit 2
fi

binary=$1
version=$2
arch=${3:-amd64}
output=${4:-./caduceus_${version}_${arch}.deb}
maintainer="${CADUCEUS_MAINTAINER:-Jake Paine <jrp.builds@proton.me>}"

case "$version" in
    *-*)
        echo "error: pre-release version not supported: $version" >&2
        exit 1
        ;;
    ''|*[!0-9A-Za-z.:+~]*)
        echo "error: invalid version: $version" >&2
        exit 1
        ;;
esac
case "$arch" in
    amd64)
        ;;
    *)
        echo "error: unsupported architecture: $arch (only amd64 is built for 3.0.0)" >&2
        exit 1
        ;;
esac

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
debian_dir="$script_dir"

if [ ! -f "$binary" ]; then
    echo "error: binary not found: $binary" >&2
    exit 1
fi
for tool in dpkg-deb readelf install sed du awk; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required tool not found: $tool" >&2
        exit 1
    fi
done

cargo_version="$(awk '
    /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
        sub(/^[^"]*"/, "")
        sub(/".*$/, "")
        print
        exit
    }
' "$root/Cargo.toml")"
if [ -z "$cargo_version" ]; then
    echo "error: could not read version from $root/Cargo.toml" >&2
    exit 1
fi
if [ "$version" != "$cargo_version" ]; then
    echo "error: version $version does not match Cargo.toml $cargo_version" >&2
    exit 1
fi

# Enforce the glibc floor shared with the RPM: refuse a binary that needs
# version requirements above glibc 2.34 (the oldest Debian/Ubuntu/rpm-distro
# glibc this package claims to run on). Inspect every version need with
# readelf: objdump -T misses GLIBC_ABI_DT_RELR (a glibc 2.36+ requirement),
# and a failed inspection must fail the build, never pass silently.
# GLIBC_PRIVATE carries no version; ignore it.
version_info="$(readelf --version-info "$binary")" || {
    echo "error: cannot inspect $binary version requirements (readelf failed)" >&2
    exit 1
}
if printf '%s\n' "$version_info" | grep -q 'GLIBC_ABI_DT_RELR'; then
    echo "error: binary requires GLIBC_ABI_DT_RELR, above the 2.34 floor (build on RHEL 9 / Rocky 9)" >&2
    exit 1
fi
latest=""
for v in $(printf '%s\n' "$version_info" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)*' | sed 's/^GLIBC_//' | sort -uV); do
    latest="$v"
done
if [ -z "$latest" ]; then
    echo "error: no GLIBC version requirements found in $binary; cannot verify the 2.34 floor" >&2
    exit 1
fi
if [ "$(printf '2.34\n%s\n' "$latest" | sort -V | tail -1)" != "2.34" ]; then
    echo "error: binary requires glibc $latest, above the 2.34 floor (build on RHEL 9 / Rocky 9)" >&2
    exit 1
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/caduceus-deb.XXXXXX")
cleanup() {
    case "$stage" in
        */caduceus-deb.*)
            rm -rf "$stage"
            ;;
        *)
            echo "error: refusing to remove unexpected stage dir: $stage" >&2
            ;;
    esac
}
trap cleanup EXIT INT TERM

doc_dir="$stage/usr/share/doc/caduceus"

install -Dm0755 "$binary" "$stage/usr/bin/caduceus"
install -Dm0644 "$root/packaging/systemd/system/caduceus.service" \
    "$stage/usr/lib/systemd/system/caduceus.service"
install -Dm0644 "$root/packaging/systemd/user/caduceus.service" \
    "$stage/usr/lib/systemd/user/caduceus.service"
install -Dm0644 "$root/packaging/sysusers.d/caduceus.conf" \
    "$stage/usr/lib/sysusers.d/caduceus.conf"
install -Dm0644 "$root/packaging/config.yaml" \
    "$stage/etc/caduceus/config.yaml"
install -Dm0600 "$root/packaging/environment" \
    "$stage/etc/caduceus/environment"
install -Dm0644 "$root/packaging/config.yaml" \
    "$doc_dir/examples/config.yaml"
install -Dm0644 "$root/README.md" "$doc_dir/README.md"
install -Dm0644 "$root/CHANGELOG.md" "$doc_dir/CHANGELOG.md"
install -Dm0644 "$root/packaging/README.md" "$doc_dir/README.packaging.md"

# Generate the man page from the staged binary (single CLI source) so
# the shipped caduceus.1 always matches the shipped executable.
mkdir -p "$stage/usr/share/man/man1"
man_page="$stage/usr/share/man/man1/caduceus.1"
if ! "$stage/usr/bin/caduceus" --generate-man > "$man_page"; then
    echo "error: failed to generate man page from staged binary" >&2
    exit 1
fi
if [ ! -s "$man_page" ]; then
    echo "error: generated man page is empty" >&2
    exit 1
fi
chmod 0644 "$man_page"
{
    echo "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
    echo "Upstream-Name: caduceus"
    echo "Source: https://github.com/jrpbuilds/caduceus"
    echo ""
    echo "Files: *"
    echo "License: MIT"
    echo ""
    cat "$root/LICENSE"
} > "$doc_dir/copyright"

installed_size=$(du -sk "$stage" | cut -f1)

escape_sed() {
    printf '%s' "$1" | sed 's/[&|\]/\\&/g'
}

mkdir -p "$stage/DEBIAN"
sed \
    -e "s|@VERSION@|$(escape_sed "$version")|g" \
    -e "s|@ARCH@|$(escape_sed "$arch")|g" \
    -e "s|^Maintainer: .*|Maintainer: $(escape_sed "$maintainer")|" \
    -e "s|@INSTALLED_SIZE@|$(escape_sed "$installed_size")|g" \
    "$debian_dir/control" > "$stage/DEBIAN/control"

printf '%s\n' "/etc/caduceus/config.yaml" "/etc/caduceus/environment" \
    > "$stage/DEBIAN/conffiles"

for script in postinst prerm postrm; do
    install -m0755 "$debian_dir/$script" "$stage/DEBIAN/$script"
done

dpkg-deb --build --root-owner-group "$stage" "$output"
echo "built $output"
