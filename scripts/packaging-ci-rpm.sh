#!/usr/bin/env bash
# Build, install, and smoke-test the caduceus RPM inside a Fedora container.
#
# Usage (from the repository root, as root in the Fedora image):
#   CADUCEUS_PACKAGE_BINARY=/path/to/caduceus bash scripts/packaging-ci-rpm.sh
#
# CADUCEUS_PACKAGE_BINARY is the prebuilt ELF to package. CI currently
# supplies a glibc-2.34 stub; a later release-binary gate can pass the real
# binary through the same variable. CADUCEUS_SOURCE_TGZ optionally points at
# a prebuilt Source0 tarball when git archive is unavailable (worktrees).
set -euo pipefail

repo_root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
spec="$repo_root/packaging/rpm/caduceus.spec"
builder="$repo_root/packaging/rpm/build-rpm.sh"
signer="$repo_root/packaging/sign-packages.sh"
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
[ -f "$spec" ] || die "spec not found: $spec"
[ -x "$builder" ] || die "rpm builder not executable: $builder"
[ -x "$signer" ] || die "signer not executable: $signer"

need_cmd rpmspec
need_cmd rpmbuild
need_cmd rpm
need_cmd rpmsign
need_cmd git
need_cmd dnf
need_cmd sed
need_cmd tar
need_cmd awk
need_cmd gpg
need_cmd install

read_cargo_version() {
    awk '
        /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
            sub(/^[^"]*"/, "")
            sub(/".*$/, "")
            print
            exit
        }
    ' "$repo_root/Cargo.toml"
}

read_spec_version() {
    rpmspec -q --srpm --qf '%{VERSION}\n' "$1" | head -n1
}

# Return 0 only when the spec Version and Cargo.toml version are both
# present and equal. Callers decide whether a mismatch is fatal.
versions_match() {
    local spec_path="$1"
    local cargo_ver spec_ver
    cargo_ver="$(read_cargo_version)"
    spec_ver="$(read_spec_version "$spec_path")"
    [ -n "$cargo_ver" ] && [ -n "$spec_ver" ] && [ "$spec_ver" = "$cargo_ver" ]
}

echo "== parse spec =="
rpmspec -P "$spec" >/dev/null
cargo_version="$(read_cargo_version)"
[ -n "$cargo_version" ] || die "could not read version from Cargo.toml"
version="$(read_spec_version "$spec")"
[ -n "$version" ] || die "could not read Version from $spec"
versions_match "$spec" || die "RPM spec Version '$version' does not match Cargo.toml '$cargo_version'"
echo "version=$version"

topdir="${RPMBUILD_TOPDIR:-$HOME/rpmbuild}"
rm -rf "$topdir"
mkdir -p "$topdir"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}

echo "== fail-closed: mismatched spec Version vs Cargo.toml =="
mismatch_spec="$topdir/SPECS/caduceus-mismatch.spec"
sed 's/^Version:.*/Version:        0.0.0/' "$spec" > "$mismatch_spec"
if versions_match "$mismatch_spec"; then
    die "version sync accepted a spec Version that disagrees with Cargo.toml"
fi
mismatch_version="$(read_spec_version "$mismatch_spec")"
[ "$mismatch_version" = "0.0.0" ] || die "negative test setup failed: rewritten spec Version is '$mismatch_version'"
echo "mismatch correctly rejected: spec=$mismatch_version cargo=$cargo_version"

echo "== build RPM via packaging/rpm/build-rpm.sh =="
export RPMBUILD_TOPDIR="$topdir"
rpm_path="$topdir/caduceus-${version}.rpm"
"$builder" "$binary" "$version" "$rpm_path"
[ -f "$rpm_path" ] || die "build-rpm.sh produced no caduceus RPM"
assert_eq "$(rpm -qp --qf '%{VERSION}\n' "$rpm_path")" "$cargo_version" "built RPM Version vs Cargo.toml"
assert_eq "$(rpm -qp --qf '%{PACKAGER}\n' "$rpm_path")" "Jake Paine <jrp.builds@proton.me>" "built RPM Packager"

echo "== fail-closed: rpmbuild rejects a spec Version that disagrees with Cargo.toml =="
# %setup expects the tarball prefix to match the rewritten Version.
mismatch_src="$topdir/mismatch-src"
rm -rf "$mismatch_src"
mkdir -p "$mismatch_src"
tar -xzf "$topdir/SOURCES/caduceus-${version}.tar.gz" -C "$mismatch_src"
mv "$mismatch_src/caduceus-${version}" "$mismatch_src/caduceus-0.0.0"
tar -czf "$topdir/SOURCES/caduceus-0.0.0.tar.gz" -C "$mismatch_src" caduceus-0.0.0
install -m0755 "$binary" "$topdir/SOURCES/caduceus-0.0.0-x86_64-binary"
if rpmbuild -bp --define "_topdir $topdir" "$mismatch_spec" >/tmp/caduceus-rpm-version.log 2>&1; then
    die "rpmbuild accepted a spec Version that disagrees with Cargo.toml"
fi
grep -qE '^error: spec Version 0\.0\.0 does not match Cargo\.toml ' /tmp/caduceus-rpm-version.log \
    || die "version mismatch did not report the Cargo.toml diagnostic: $(cat /tmp/caduceus-rpm-version.log)"
rm -rf "$mismatch_src"
rm -f "$mismatch_spec" "$topdir/SOURCES/caduceus-0.0.0.tar.gz" \
    "$topdir/SOURCES/caduceus-0.0.0-x86_64-binary"

echo "== payload, ownership, modes, conffiles =="
rpm -qlvp "$rpm_path"
mapfile -t conffiles < <(rpm -qcp "$rpm_path")
printf '%s\n' "${conffiles[@]}" | grep -qx '/etc/caduceus/config.yaml' \
    || die "RPM conffiles missing /etc/caduceus/config.yaml"
printf '%s\n' "${conffiles[@]}" | grep -qx '/etc/caduceus/environment' \
    || die "RPM conffiles missing /etc/caduceus/environment"

rpm -qp --qf '[%{FILENAMES} %{FILEMODES:perms} %{FILEUSERNAME} %{FILEGROUPNAME} %{FILEFLAGS:fflags}\n]' \
    "$rpm_path" | tee /tmp/caduceus-rpm-files.txt
grep -E '^/usr/bin/caduceus -rwxr-xr-x root root' /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "binary payload mode/owner mismatch"
grep -E '^/etc/caduceus/config.yaml -rw-r--r-- root root .*cn' /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "config.yaml is not a root-owned 0644 %config(noreplace) file"
grep -E '^/etc/caduceus/environment -rw------- root root .*cn' /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "environment is not a root-owned 0600 %config(noreplace) file"
grep -E '^/usr/lib/systemd/system/caduceus.service -rw-r--r-- root root' \
    /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "system unit payload mismatch"
grep -E '^/usr/lib/systemd/user/caduceus.service -rw-r--r-- root root' \
    /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "user unit payload mismatch"
grep -E '^/usr/lib/sysusers.d/caduceus.conf -rw-r--r-- root root' /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "sysusers payload mismatch"
grep -E '^/usr/share/man/man1/caduceus\.1' /tmp/caduceus-rpm-files.txt >/dev/null \
    || die "man page missing from RPM payload"

echo "== fail-closed: glibc floor rejects a too-new binary =="
# /usr/bin/ls on current Fedora requires symbols above the 2.34 floor.
# Stop after %build so a later %install cannot mask a skipped floor check.
install -m0755 /usr/bin/ls "$topdir/SOURCES/caduceus-${version}-x86_64-binary"
if rpmbuild -bc --define "_topdir $topdir" "$spec" >/tmp/caduceus-rpm-floor.log 2>&1; then
    die "rpmbuild accepted a binary above the glibc 2.34 floor"
fi
grep -qE '^error: binary requires (GLIBC_ABI_DT_RELR|glibc .+), above the 2\.34 floor' \
    /tmp/caduceus-rpm-floor.log \
    || die "floor failure did not report the glibc 2.34 diagnostic"
install -m0755 "$binary" "$topdir/SOURCES/caduceus-${version}-x86_64-binary"

echo "== fail-closed: broken %files list fails the build =="
broken_spec="$topdir/SPECS/caduceus-broken.spec"
# Drop the binary from %files so check-files reports an unpackaged path.
sed '\|^%{_bindir}/caduceus$|d' "$spec" > "$broken_spec"
if rpmbuild -bb --define "_topdir $topdir" "$broken_spec" >/tmp/caduceus-rpm-broken.log 2>&1; then
    die "rpmbuild succeeded with a broken %files list"
fi
grep -Eqi 'unpackaged|Installed \(but unpackaged\)' /tmp/caduceus-rpm-broken.log \
    || die "broken spec did not fail on unpackaged files"

echo "== fail-closed: broken %post fails install =="
# systemd is a package Requires. Install it first so rpm -ivh reaches
# %post instead of failing on missing dependencies.
dnf -y install --setopt=tsflags= systemd
fail_spec="$topdir/SPECS/caduceus-failpost.spec"
awk '
    { print }
    $0 == "%post" { print "exit 1" }
' "$spec" > "$fail_spec"
rpmbuild -bb --define "_topdir $topdir" --define "_builddir $topdir/BUILD-fail" \
    "$fail_spec"
# The previous good RPM is still present; pick the newest.
fail_rpm="$(ls -1t "$topdir"/RPMS/*/caduceus-"${version}"-*.rpm | head -n1)"
# Local rpmbuild output is unsigned; Fedora rpm rejects it before %post
# unless signature checks are skipped.
if rpm -ivh --nosignature "$fail_rpm" >/tmp/caduceus-rpm-failpost.log 2>&1; then
    rpm -e caduceus >/dev/null 2>&1 || true
    die "rpm install succeeded with a failing %post scriptlet"
fi
grep -qE '%post.*scriptlet failed' /tmp/caduceus-rpm-failpost.log \
    || die "broken %post did not report a scriptlet failure: $(cat /tmp/caduceus-rpm-failpost.log)"
rpm -e caduceus >/dev/null 2>&1 || true

echo "== rebuild the good RPM after the negative cases =="
rm -f "$topdir"/RPMS/*/caduceus-"${version}"-*.rpm "$rpm_path"
install -m0755 "$binary" "$topdir/SOURCES/caduceus-${version}-x86_64-binary"
"$builder" "$binary" "$version" "$rpm_path"
[ -f "$rpm_path" ] || die "rebuild produced no caduceus RPM"

echo "== fail-closed: unsigned local RPM fails rpm -K =="
# Fedora 45 rpm -K exits nonzero for an unsigned package
# ("digests SIGNATURES NOT OK"). dnf local install of that same
# unsigned rpmbuild output is exercised later and must still succeed.
if rpm -K "$rpm_path" >/tmp/caduceus-rpm-unsigned.log 2>&1; then
    die "rpm -K accepted an unsigned RPM"
fi
grep -q 'SIGNATURES NOT OK' /tmp/caduceus-rpm-unsigned.log \
    || die "unsigned rpm -K did not report SIGNATURES NOT OK: $(cat /tmp/caduceus-rpm-unsigned.log)"

echo "== signing: ephemeral throwaway key =="
gpg_home="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-gnupg.XXXXXX")"
export GNUPGHOME="$gpg_home"
chmod 700 "$GNUPGHOME"
printf '%s\n' 'pinentry-mode loopback' > "$GNUPGHOME/gpg.conf"
printf '%s\n' 'allow-loopback-pinentry' > "$GNUPGHOME/gpg-agent.conf"
cat > "$GNUPGHOME/keygen" <<'EOF'
%no-protection
Key-Type: RSA
Key-Length: 3072
Name-Real: Jake Paine
Name-Email: jrp.builds@proton.me
Expire-Date: 1d
%commit
EOF
gpg --batch --generate-key "$GNUPGHOME/keygen"
gpg_fpr="$(gpg --batch --list-secret-keys --with-colons | awk -F: '$1 == "fpr" { print $10; exit }')"
[ -n "$gpg_fpr" ] || die "ephemeral GPG key generation produced no fingerprint"

echo "== fail-closed: signing without CADUCEUS_GPG_KEY fails =="
if env -u CADUCEUS_GPG_KEY "$signer" "$rpm_path" >/tmp/caduceus-rpm-nokey.log 2>&1; then
    die "sign-packages.sh succeeded without CADUCEUS_GPG_KEY"
fi

echo "== sign RPM and verify with a temp rpm db =="
signed_rpm="$topdir/caduceus-${version}-signed.rpm"
cp "$rpm_path" "$signed_rpm"
CADUCEUS_GPG_KEY="$gpg_fpr" "$signer" "$signed_rpm"
pubkey="$topdir/caduceus-ci.asc"
gpg --batch --export --armor "$gpg_fpr" > "$pubkey"
rpmdb="$topdir/rpmdb"
rm -rf "$rpmdb"
mkdir -p "$rpmdb"
rpm --dbpath "$rpmdb" --initdb
rpm --dbpath "$rpmdb" --import "$pubkey"
rpm --dbpath "$rpmdb" -K "$signed_rpm" | tee /tmp/caduceus-rpm-signed-k.log
grep -q 'signatures OK' /tmp/caduceus-rpm-signed-k.log \
    || die "signed RPM did not verify with rpm -K"

echo "== fail-closed: tampered RPM fails rpm -K =="
tampered_rpm="$topdir/caduceus-${version}-tampered.rpm"
cp "$signed_rpm" "$tampered_rpm"
# Byte 64 is still inside the 96-byte RPM lead; rpm 6 on Fedora 45 ignores
# lead corruption. Flip the last payload byte so the digest check fails.
tamper_off=$(( $(stat -c '%s' "$tampered_rpm") - 1 ))
printf 'X' | dd of="$tampered_rpm" bs=1 seek="$tamper_off" conv=notrunc status=none
if rpm --dbpath "$rpmdb" -K "$tampered_rpm" >/tmp/caduceus-rpm-tampered.log 2>&1; then
    die "rpm -K accepted a tampered RPM"
fi

echo "== fail-closed: two secret keys in one GNUPGHOME =="
# Unrelated key is generated first so a whole-keyring fingerprint pick
# would sign with the wrong identity. Duplicate maintainer UIDs make
# lookup by CADUCEUS_MAINTAINER ambiguous and must fail closed.
two_key_home="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-gnupg-two.XXXXXX")"
export GNUPGHOME="$two_key_home"
chmod 700 "$GNUPGHOME"
printf '%s\n' 'pinentry-mode loopback' > "$GNUPGHOME/gpg.conf"
printf '%s\n' 'allow-loopback-pinentry' > "$GNUPGHOME/gpg-agent.conf"
cat > "$GNUPGHOME/keygen-unrelated" <<'EOF'
%no-protection
Key-Type: RSA
Key-Length: 3072
Name-Real: Unrelated Signer
Name-Email: unrelated@example.com
Expire-Date: 1d
%commit
EOF
cat > "$GNUPGHOME/keygen-maint" <<'EOF'
%no-protection
Key-Type: RSA
Key-Length: 3072
Name-Real: Jake Paine
Name-Email: jrp.builds@proton.me
Expire-Date: 1d
%commit
EOF
gpg --batch --generate-key "$GNUPGHOME/keygen-unrelated"
gpg --batch --generate-key "$GNUPGHOME/keygen-maint"
gpg --batch --generate-key "$GNUPGHOME/keygen-maint"
if CADUCEUS_GPG_KEY='Jake Paine <jrp.builds@proton.me>' "$signer" "$rpm_path" \
    >/tmp/caduceus-rpm-ambiguous.log 2>&1; then
    die "sign-packages.sh accepted an ambiguous maintainer UID lookup"
fi
grep -q 'exactly one secret key' /tmp/caduceus-rpm-ambiguous.log \
    || die "ambiguous lookup did not fail closed: $(cat /tmp/caduceus-rpm-ambiguous.log)"

echo "== key-file import signs with the imported key fingerprint =="
rm -rf "$two_key_home"
two_key_home="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-gnupg-two.XXXXXX")"
export GNUPGHOME="$two_key_home"
chmod 700 "$GNUPGHOME"
printf '%s\n' 'pinentry-mode loopback' > "$GNUPGHOME/gpg.conf"
printf '%s\n' 'allow-loopback-pinentry' > "$GNUPGHOME/gpg-agent.conf"
cat > "$GNUPGHOME/keygen-unrelated" <<'EOF'
%no-protection
Key-Type: RSA
Key-Length: 3072
Name-Real: Unrelated Signer
Name-Email: unrelated@example.com
Expire-Date: 1d
%commit
EOF
cat > "$GNUPGHOME/keygen-maint" <<'EOF'
%no-protection
Key-Type: RSA
Key-Length: 3072
Name-Real: Jake Paine
Name-Email: jrp.builds@proton.me
Expire-Date: 1d
%commit
EOF
gpg --batch --generate-key "$GNUPGHOME/keygen-unrelated"
gpg --batch --generate-key "$GNUPGHOME/keygen-maint"
unrelated_fpr="$(gpg --batch --list-secret-keys --with-colons -- 'unrelated@example.com' | awk -F: '$1 == "fpr" { print $10; exit }')"
maint_fpr="$(gpg --batch --list-secret-keys --with-colons -- 'jrp.builds@proton.me' | awk -F: '$1 == "fpr" { print $10; exit }')"
first_fpr="$(gpg --batch --list-secret-keys --with-colons | awk -F: '$1 == "fpr" { print $10; exit }')"
[ -n "$unrelated_fpr" ] && [ -n "$maint_fpr" ] || die "two-key setup produced no fingerprints"
[ "$first_fpr" = "$unrelated_fpr" ] || die "two-key keyring first fingerprint is not the unrelated key"
maint_keyfile="$topdir/caduceus-maintainer.sec"
gpg --batch --export-secret-keys --armor "$maint_fpr" > "$maint_keyfile"
keyfile_rpm="$topdir/caduceus-${version}-keyfile.rpm"
cp "$rpm_path" "$keyfile_rpm"
CADUCEUS_GPG_KEY="$maint_keyfile" "$signer" "$keyfile_rpm"
maint_pub="$topdir/caduceus-maint.asc"
unrelated_pub="$topdir/caduceus-unrelated.asc"
gpg --batch --export --armor "$maint_fpr" > "$maint_pub"
gpg --batch --export --armor "$unrelated_fpr" > "$unrelated_pub"
maint_db="$topdir/rpmdb-maint"
unrelated_db="$topdir/rpmdb-unrelated"
rm -rf "$maint_db" "$unrelated_db"
mkdir -p "$maint_db" "$unrelated_db"
rpm --dbpath "$maint_db" --initdb
rpm --dbpath "$unrelated_db" --initdb
rpm --dbpath "$maint_db" --import "$maint_pub"
rpm --dbpath "$unrelated_db" --import "$unrelated_pub"
rpm --dbpath "$maint_db" -K "$keyfile_rpm" | tee /tmp/caduceus-rpm-keyfile-k.log
grep -q 'signatures OK' /tmp/caduceus-rpm-keyfile-k.log \
    || die "key-file signature did not verify with the imported maintainer key"
if rpm --dbpath "$unrelated_db" -K "$keyfile_rpm" >/tmp/caduceus-rpm-keyfile-wrong.log 2>&1; then
    die "key-file import signed with the unrelated keyring fingerprint"
fi

echo "== install =="
# Official Fedora container images set tsflags=nodocs, which would skip the
# man page and documentation this smoke test has to verify.
if [ -f /etc/dnf/dnf.conf ]; then
    sed -i '/^tsflags=nodocs$/d' /etc/dnf/dnf.conf
fi
dnf -y install --setopt=tsflags= "$rpm_path"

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
assert_eq "$(mode_of /usr/lib/systemd/user/caduceus.service)" "644" "user unit mode"
assert_eq "$(mode_of /usr/lib/sysusers.d/caduceus.conf)" "644" "sysusers mode"

man_page=""
for candidate in /usr/share/man/man1/caduceus.1 /usr/share/man/man1/caduceus.1.gz; do
    if [ -f "$candidate" ]; then
        man_page="$candidate"
        break
    fi
done
assert_file /usr/share/doc/caduceus/README.md
assert_file /usr/share/doc/caduceus/examples/config.yaml
[ -n "$man_page" ] || die "installed man page missing"
if [[ "$man_page" == *.gz ]]; then
    gzip -dc "$man_page" | grep -q '.' || die "installed man page is empty"
else
    [ -s "$man_page" ] || die "installed man page is empty"
fi

echo "== sysusers created the service account =="
getent passwd caduceus >/dev/null || die "caduceus user was not created"
getent group caduceus >/dev/null || die "caduceus group was not created"
assert_eq "$(getent passwd caduceus | cut -d: -f6)" "/var/lib/caduceus" "caduceus home"
assert_eq "$(getent passwd caduceus | cut -d: -f7)" "/usr/sbin/nologin" "caduceus shell"

rpm -V caduceus

echo "== conffile noreplace =="
printf '\n# ci-operator-edit\n' >> /etc/caduceus/config.yaml
dnf -y reinstall --setopt=tsflags= "$rpm_path"
grep -q 'ci-operator-edit' /etc/caduceus/config.yaml \
    || die "RPM upgrade overwrote an edited config.yaml conffile"

echo "rpm smoke ok: $rpm_path"
