#!/usr/bin/env bash
# Build the caduceus release binary inside the pinned EL9 container.
#
# Usage:
#   packaging/el9/build-binary.sh [output-binary]
#   packaging/el9/build-binary.sh --verify-only <binary>
#
# Environment:
#   CONTAINER_ENGINE          podman or docker (auto-detected when unset)
#   CADUCEUS_EL9_IMAGE        image tag to build/run
#                             (default: caduceus-el9-builder:local)
#   CADUCEUS_EL9_TARGET_DIR   host cargo target dir (must not be the repo
#                             target/ tree). Default:
#                             ${XDG_CACHE_HOME:-$HOME/.cache}/caduceus/el9-target
#   CADUCEUS_EL9_CARGO_HOME   host cargo home for registry/git caches.
#                             Default:
#                             ${XDG_CACHE_HOME:-$HOME/.cache}/caduceus/el9-cargo
#
# The resulting ELF is rejected unless every GLIBC version need is <= 2.34
# and GLIBC_ABI_DT_RELR is absent. --verify-only runs that same floor check
# against an existing binary and does not invoke cargo or a container build.
set -euo pipefail

prog=$0
usage() {
    echo "usage: $prog [output-binary]" >&2
    echo "       $prog --verify-only <binary>" >&2
}

die() {
    echo "error: $*" >&2
    exit 1
}

# Shared glibc 2.34 / GLIBC_ABI_DT_RELR floor check. version_info is the
# full readelf --version-info output for the candidate ELF.
verify_glibc_floor() {
    local binary="$1"
    local version_info="$2"
    local latest=""
    local v
    if printf '%s\n' "$version_info" | grep -q 'GLIBC_ABI_DT_RELR'; then
        die "binary requires GLIBC_ABI_DT_RELR, above the 2.34 floor"
    fi
    for v in $(printf '%s\n' "$version_info" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)*' | sed 's/^GLIBC_//' | sort -uV); do
        latest="$v"
    done
    [ -n "$latest" ] || die "no GLIBC version requirements found in $binary"
    if [ "$(printf '2.34\n%s\n' "$latest" | sort -V | tail -1)" != "2.34" ]; then
        die "binary requires glibc $latest, above the 2.34 floor"
    fi
    printf '%s\n' "$latest"
}

inspect_version_info() {
    local binary="$1"
    if command -v readelf >/dev/null 2>&1; then
        readelf --version-info "$binary" || die "readelf --version-info failed for $binary"
        return
    fi
    detect_engine
    [ -n "${image:-}" ] || image="${CADUCEUS_EL9_IMAGE:-caduceus-el9-builder:local}"
    local ro_suffix=":ro"
    if [ "$engine" = podman ]; then
        ro_suffix=":ro,Z"
    fi
    "$engine" run --rm -v "$binary:/caduceus${ro_suffix}" "$image" \
        readelf --version-info /caduceus \
        || die "readelf --version-info failed for $binary"
}

detect_engine() {
    if [ -n "${engine:-}" ]; then
        return
    fi
    engine="${CONTAINER_ENGINE:-}"
    if [ -z "$engine" ]; then
        if command -v podman >/dev/null 2>&1; then
            engine=podman
        elif command -v docker >/dev/null 2>&1; then
            engine=docker
        else
            die "neither podman nor docker is available"
        fi
    fi
    command -v "$engine" >/dev/null 2>&1 || die "container engine not found: $engine"
}

if [ "${1:-}" = "--verify-only" ]; then
    [ "$#" -eq 2 ] || {
        usage
        exit 2
    }
    binary=$2
    [ -f "$binary" ] || die "binary not found: $binary"
    echo "== verify glibc 2.34 floor =="
    latest="$(verify_glibc_floor "$binary" "$(inspect_version_info "$binary")")"
    echo "verified $binary (glibc $latest)"
    exit 0
fi

if [ "$#" -gt 1 ]; then
    usage
    exit 2
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
output=${1:-./caduceus}
image="${CADUCEUS_EL9_IMAGE:-caduceus-el9-builder:local}"
containerfile="$script_dir/Containerfile"
cache_root="${XDG_CACHE_HOME:-$HOME/.cache}/caduceus"
target_dir="${CADUCEUS_EL9_TARGET_DIR:-$cache_root/el9-target}"
cargo_home="${CADUCEUS_EL9_CARGO_HOME:-$cache_root/el9-cargo}"

[ -f "$containerfile" ] || die "missing $containerfile"
[ -f "$root/Cargo.toml" ] || die "Cargo.toml not found under $root"
[ -f "$root/Cargo.lock" ] || die "Cargo.lock not found under $root"

detect_engine

# Read-only source: cargo build scripts must not mutate the checkout.
# Podman needs :Z on SELinux hosts; Docker rejects that label.
src_suffix=":ro"
target_suffix=""
cargo_suffix=""
if [ "$engine" = podman ]; then
    src_suffix=":ro,Z"
    target_suffix=":Z"
    cargo_suffix=":Z"
fi

case "$target_dir" in
    "$root/target"|"$root/target/"*)
        die "refusing to use repo target/ as the EL9 cargo target dir"
        ;;
esac
case "$cargo_home" in
    "$root"|"$root/"*)
        die "refusing to use the repository checkout as the EL9 cargo home"
        ;;
esac

mkdir -p "$target_dir" "$cargo_home"
out_dir=$(CDPATH= cd -- "$(dirname -- "$output")" && pwd)
out_base=$(basename -- "$output")
output="$out_dir/$out_base"

echo "== build EL9 image $image =="
"$engine" build -t "$image" -f "$containerfile" "$script_dir"

echo "== cargo build --release --locked in $image =="
"$engine" run --rm \
    -v "$root:/src${src_suffix}" \
    -v "$target_dir:/target${target_suffix}" \
    -v "$cargo_home:/usr/local/cargo${cargo_suffix}" \
    -e CARGO_TARGET_DIR=/target \
    -e CARGO_HOME=/usr/local/cargo \
    -w /src \
    "$image" \
    cargo build --release --locked

built="$target_dir/release/caduceus"
[ -f "$built" ] || die "container build produced no $built"
install -m0755 "$built" "$output"

echo "== verify glibc 2.34 floor =="
ro_suffix=":ro"
if [ "$engine" = podman ]; then
    ro_suffix=":ro,Z"
fi
version_info="$("$engine" run --rm -v "$output:/caduceus${ro_suffix}" "$image" \
    readelf --version-info /caduceus)" || die "readelf --version-info failed for $output"
latest="$(verify_glibc_floor "$output" "$version_info")"

echo "built $output (glibc $latest)"
