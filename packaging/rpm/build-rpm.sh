#!/usr/bin/env bash
# Build the caduceus RPM from a prebuilt binary by staging Source0/Source1.
#
# Usage:
#   packaging/rpm/build-rpm.sh <binary> <version> [output.rpm]
#
#   <binary>   prebuilt caduceus binary (x86_64). Build it with
#              packaging/el9/build-binary.sh so the spec glibc 2.34 floor
#              check passes.
#   <version>  package version; must match the Cargo.toml version.
#   [output]   output .rpm path; default is the rpmbuild NVR basename
#              (./caduceus-<version>-<release>.<arch>.rpm)
#
# Environment:
#   CADUCEUS_SOURCE_TGZ  optional prebuilt Source0 tarball (worktrees
#                        without git archive)
#   RPMBUILD_TOPDIR      rpmbuild topdir (default: a private temp dir)
#   CADUCEUS_MAINTAINER  expected Packager identity
#                        (default: "Jake Paine <jrp.builds@proton.me>")
set -euo pipefail

prog=$0
usage() {
    echo "usage: $prog <binary> <version> [output.rpm]" >&2
}

die() {
    echo "error: $*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found: $1"
}

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    usage
    exit 2
fi

binary=$1
version=$2
output=${3:-}
maintainer="${CADUCEUS_MAINTAINER:-Jake Paine <jrp.builds@proton.me>}"

case "$version" in
    *-*)
        die "pre-release version not supported: $version"
        ;;
    ''|*[!0-9A-Za-z.:+~]*)
        die "invalid version: $version"
        ;;
esac

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
spec="$script_dir/caduceus.spec"

[ -f "$binary" ] || die "binary not found: $binary"
[ -f "$spec" ] || die "spec not found: $spec"

for tool in rpmbuild rpmspec rpm git tar awk install find grep tee; do
    need_cmd "$tool"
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
[ -n "$cargo_version" ] || die "could not read version from $root/Cargo.toml"
[ "$version" = "$cargo_version" ] || die "version $version does not match Cargo.toml $cargo_version"

spec_version="$(rpmspec -q --srpm --qf '%{VERSION}\n' "$spec" | head -n1)"
[ -n "$spec_version" ] || die "could not read Version from $spec"
[ "$spec_version" = "$cargo_version" ] || die "RPM spec Version '$spec_version' does not match Cargo.toml '$cargo_version'"

created_topdir=0
if [ -n "${RPMBUILD_TOPDIR:-}" ]; then
    topdir="$RPMBUILD_TOPDIR"
else
    topdir="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-rpm.XXXXXX")"
    created_topdir=1
fi

log=""
cleanup() {
    if [ -n "$log" ]; then
        rm -f "$log"
        log=""
    fi
    if [ "$created_topdir" -eq 1 ]; then
        case "$topdir" in
            */caduceus-rpm.*)
                rm -rf "$topdir"
                ;;
            *)
                echo "error: refusing to remove unexpected topdir: $topdir" >&2
                ;;
        esac
    fi
}
trap cleanup EXIT INT TERM

mkdir -p "$topdir"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}

if [ -n "${CADUCEUS_SOURCE_TGZ:-}" ]; then
    [ -f "$CADUCEUS_SOURCE_TGZ" ] || die "CADUCEUS_SOURCE_TGZ not found: $CADUCEUS_SOURCE_TGZ"
    cp "$CADUCEUS_SOURCE_TGZ" "$topdir/SOURCES/caduceus-${version}.tar.gz"
else
    need_cmd git
    git config --global --add safe.directory "$root" || true
    git -C "$root" archive --format=tar.gz --prefix="caduceus-${version}/" HEAD \
        > "$topdir/SOURCES/caduceus-${version}.tar.gz"
fi
install -m0755 "$binary" "$topdir/SOURCES/caduceus-${version}-x86_64-binary"

log="$(mktemp "${TMPDIR:-/tmp}/caduceus-rpmbuild.XXXXXX")"
# Keep the log until we have inspected it; cleanup() removes it on every exit.
rpmbuild -bb --define "_topdir $topdir" "$spec" 2>&1 | tee "$log"
if grep -q 'source_date_epoch_from_changelog' "$log"; then
    die "rpmbuild warned that %changelog has no entries for %source_date_epoch_from_changelog"
fi

rpm_path="$(find "$topdir/RPMS" -name "caduceus-${version}-*.rpm" ! -name '*.src.rpm' -print -quit)"
[ -n "$rpm_path" ] && [ -f "$rpm_path" ] || die "rpmbuild produced no caduceus RPM"

got_version="$(rpm -qp --qf '%{VERSION}\n' "$rpm_path")"
[ "$got_version" = "$cargo_version" ] || die "built RPM Version '$got_version' does not match Cargo.toml '$cargo_version'"
got_packager="$(rpm -qp --qf '%{PACKAGER}\n' "$rpm_path")"
[ "$got_packager" = "$maintainer" ] || die "built RPM Packager '$got_packager' does not match '$maintainer'"

# When [output.rpm] is omitted, keep rpmbuild's <name>-<ver>-<rel>.<arch>.rpm
# basename so the written file matches docs/install.md and RELEASING.md.
if [ -z "$output" ]; then
    output="./$(basename -- "$rpm_path")"
fi
out_dir=$(CDPATH= cd -- "$(dirname -- "$output")" && pwd)
output="$out_dir/$(basename -- "$output")"
cp "$rpm_path" "$output"
echo "built $output"
