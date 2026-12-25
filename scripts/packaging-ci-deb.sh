#!/usr/bin/env bash
# Build, install, and smoke-test the caduceus deb inside an Ubuntu LTS container.
#
# Usage (from the repository root, as root in the Ubuntu image):
#   CADUCEUS_PACKAGE_BINARY=/path/to/caduceus bash scripts/packaging-ci-deb.sh
#
# CADUCEUS_PACKAGE_BINARY is the prebuilt ELF to package. CI currently
# supplies a glibc-2.34 stub; a later release-binary gate can pass the real
# binary through the same variable.
set -euo pipefail

repo_root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
builder="$repo_root/packaging/debian/build-deb.sh"
binary="${CADUCEUS_PACKAGE_BINARY:-}"

die() {
    echo "error: $*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found: $1"
}

assert_eq() {
    local got="$1" want="$2" label="$3"
    [ "$got" = "$want" ] || die "$label: got '$got', want '$want'"
}

assert_file() {
    [ -e "$1" ] || die "missing $1"
}

mode_of() {
    stat -c '%a' "$1"
}

owner_of() {
    stat -c '%U:%G' "$1"
}

[ -n "$binary" ] || die "CADUCEUS_PACKAGE_BINARY is unset"
[ -f "$binary" ] || die "binary not found: $binary"
[ -x "$builder" ] || die "deb builder not executable: $builder"

need_cmd dpkg-deb
need_cmd dpkg
need_cmd apt-get
need_cmd readelf
need_cmd rpmspec
need_cmd sed
need_cmd awk

spec="$repo_root/packaging/rpm/caduceus.spec"
[ -f "$spec" ] || die "spec not found: $spec"

version="$(awk '
    /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
        sub(/^[^"]*"/, "")
        sub(/".*$/, "")
        print
        exit
    }
' "$repo_root/Cargo.toml")"
[ -n "$version" ] || die "could not read version from Cargo.toml"
spec_version="$(rpmspec -q --srpm --qf '%{VERSION}\n' "$spec" | head -n1)"
[ -n "$spec_version" ] || die "could not read Version from $spec"
assert_eq "$spec_version" "$version" "RPM spec Version vs Cargo.toml"

out_dir="${CADUCEUS_DEB_OUT:-/tmp/caduceus-deb-ci}"
mkdir -p "$out_dir"
deb_path="$out_dir/caduceus_${version}_amd64.deb"

echo "== fail-closed: deb version must match Cargo.toml =="
if "$builder" "$binary" "0.0.0" amd64 "$out_dir/should-not-exist-version.deb" \
    >/tmp/caduceus-deb-version.log 2>&1; then
    die "build-deb.sh accepted a version that disagrees with Cargo.toml"
fi
grep -qE '^error: version 0\.0\.0 does not match Cargo\.toml ' /tmp/caduceus-deb-version.log \
    || die "deb version mismatch did not report the Cargo.toml diagnostic: $(cat /tmp/caduceus-deb-version.log)"
[ ! -e "$out_dir/should-not-exist-version.deb" ] \
    || die "failed version check still wrote a deb"

echo "== fail-closed: glibc floor rejects a too-new binary =="
if "$builder" /usr/bin/ls "$version" amd64 "$out_dir/should-not-exist.deb" \
    >/tmp/caduceus-deb-floor.log 2>&1; then
    die "build-deb.sh accepted a binary above the glibc 2.34 floor"
fi
grep -qE '^error: binary requires .*above the 2\.34 floor' /tmp/caduceus-deb-floor.log \
    || die "floor failure did not report the glibc 2.34 diagnostic"
[ ! -e "$out_dir/should-not-exist.deb" ] || die "failed floor check still wrote a deb"

echo "== fail-closed: missing binary fails the build =="
if "$builder" "$out_dir/no-such-caduceus" "$version" amd64 "$out_dir/missing.deb" \
    >/tmp/caduceus-deb-missing.log 2>&1; then
    die "build-deb.sh accepted a missing binary"
fi
[ ! -e "$out_dir/missing.deb" ] || die "missing-binary build still wrote a deb"

echo "== build deb =="
"$builder" "$binary" "$version" amd64 "$deb_path"
[ -f "$deb_path" ] || die "build-deb.sh produced no deb"
assert_eq "$(dpkg-deb -f "$deb_path" Version)" "$version" "deb Version vs Cargo.toml"
assert_eq "$(dpkg-deb -f "$deb_path" Version)" "$spec_version" "deb Version vs RPM spec Version"

echo "== payload, modes, conffiles =="
dpkg-deb -c "$deb_path" | tee /tmp/caduceus-deb-files.txt
dpkg-deb -I "$deb_path"
ctrl_dir="$out_dir/control"
rm -rf "$ctrl_dir"
mkdir -p "$ctrl_dir"
dpkg-deb -e "$deb_path" "$ctrl_dir"
grep -qx '/etc/caduceus/config.yaml' "$ctrl_dir/conffiles" \
    || die "deb conffiles missing /etc/caduceus/config.yaml"
grep -qx '/etc/caduceus/environment' "$ctrl_dir/conffiles" \
    || die "deb conffiles missing /etc/caduceus/environment"
grep -E '^-rwxr-xr-x root/root .* ./usr/bin/caduceus$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb binary payload mode/owner mismatch"
grep -E '^-rw-r--r-- root/root .* ./etc/caduceus/config.yaml$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb config.yaml payload mode/owner mismatch"
grep -E '^-rw------- root/root .* ./etc/caduceus/environment$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb environment payload mode/owner mismatch"
grep -E './usr/lib/systemd/system/caduceus.service$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb system unit missing from payload"
grep -E './usr/lib/systemd/user/caduceus.service$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb user unit missing from payload"
grep -E './usr/lib/sysusers.d/caduceus.conf$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb sysusers entry missing from payload"
grep -E './usr/share/man/man1/caduceus.1$' /tmp/caduceus-deb-files.txt >/dev/null \
    || die "deb man page missing from payload"
grep -q '^Depends: .*libc6 (>= 2.34)' "$ctrl_dir/control" \
    || die "deb control is missing the glibc 2.34 floor Depends"

echo "== fail-closed: maintainer scripts parse =="
sh -n "$ctrl_dir/postinst"
sh -n "$ctrl_dir/prerm"
sh -n "$ctrl_dir/postrm"

echo "== install =="
# Official Ubuntu images exclude man and doc paths to keep the image small.
# Drop those excludes so the installed man page and docs can be verified.
rm -f /etc/dpkg/dpkg.cfg.d/excludes
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq "$deb_path"

echo "== installed payload =="
assert_file /usr/bin/caduceus
assert_eq "$(mode_of /usr/bin/caduceus)" "755" "installed binary mode"
assert_eq "$(owner_of /usr/bin/caduceus)" "root:root" "installed binary owner"
assert_file /etc/caduceus/config.yaml
assert_eq "$(mode_of /etc/caduceus/config.yaml)" "644" "installed config mode"
assert_eq "$(owner_of /etc/caduceus/config.yaml)" "root:root" "installed config owner"
assert_file /etc/caduceus/environment
assert_eq "$(mode_of /etc/caduceus/environment)" "600" "installed environment mode"
assert_eq "$(owner_of /etc/caduceus/environment)" "root:root" "installed environment owner"
cmp -s /usr/lib/systemd/system/caduceus.service \
    "$repo_root/packaging/systemd/system/caduceus.service" \
    || die "installed system unit does not match packaging/systemd/system/caduceus.service"
cmp -s /usr/lib/systemd/user/caduceus.service \
    "$repo_root/packaging/systemd/user/caduceus.service" \
    || die "installed user unit does not match packaging/systemd/user/caduceus.service"
cmp -s /usr/lib/sysusers.d/caduceus.conf \
    "$repo_root/packaging/sysusers.d/caduceus.conf" \
    || die "installed sysusers entry does not match packaging/sysusers.d/caduceus.conf"
assert_eq "$(mode_of /usr/lib/systemd/system/caduceus.service)" "644" "system unit mode"
assert_eq "$(owner_of /usr/lib/systemd/system/caduceus.service)" "root:root" "system unit owner"
assert_eq "$(mode_of /usr/lib/systemd/user/caduceus.service)" "644" "user unit mode"
assert_eq "$(owner_of /usr/lib/systemd/user/caduceus.service)" "root:root" "user unit owner"
assert_eq "$(mode_of /usr/lib/sysusers.d/caduceus.conf)" "644" "sysusers mode"
assert_eq "$(owner_of /usr/lib/sysusers.d/caduceus.conf)" "root:root" "sysusers owner"
assert_file /usr/share/doc/caduceus/README.md
assert_file /usr/share/doc/caduceus/examples/config.yaml
assert_file /usr/share/doc/caduceus/copyright

man_page=""
for candidate in /usr/share/man/man1/caduceus.1 /usr/share/man/man1/caduceus.1.gz; do
    if [ -f "$candidate" ]; then
        man_page="$candidate"
        break
    fi
done
[ -n "$man_page" ] || die "installed man page missing"
if [[ "$man_page" == *.gz ]]; then
    gzip -dc "$man_page" | grep -q '.' || die "installed man page is empty"
else
    [ -s "$man_page" ] || die "installed man page is empty"
fi

echo "== service account =="
getent passwd caduceus >/dev/null || die "caduceus user was not created"
getent group caduceus >/dev/null || die "caduceus group was not created"
assert_eq "$(getent passwd caduceus | cut -d: -f6)" "/var/lib/caduceus" "caduceus home"
assert_eq "$(getent passwd caduceus | cut -d: -f7)" "/usr/sbin/nologin" "caduceus shell"
assert_file /var/lib/caduceus
assert_eq "$(owner_of /var/lib/caduceus)" "caduceus:caduceus" "state directory owner"

verify_out="$(dpkg -V caduceus)"
[ -z "$verify_out" ] || die "dpkg -V: $verify_out"

echo "== conffile preservation =="
printf '\n# ci-operator-edit\n' >> /etc/caduceus/config.yaml
printf '\n# ci-operator-edit\n' >> /etc/caduceus/environment
apt-get install -y -qq --reinstall -o Dpkg::Options::=--force-confold "$deb_path"
grep -q 'ci-operator-edit' /etc/caduceus/config.yaml \
    || die "deb reinstall overwrote an edited config.yaml conffile"
grep -q 'ci-operator-edit' /etc/caduceus/environment \
    || die "deb reinstall overwrote an edited environment conffile"

echo "deb smoke ok: $deb_path"
