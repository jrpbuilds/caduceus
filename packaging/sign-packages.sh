#!/usr/bin/env bash
# Sign Caduceus release packages and checksums.
#
# Usage:
#   packaging/sign-packages.sh <artifact> [artifact...]
#
#   .rpm         embedded OpenPGP header signature via rpmsign --addsign
#   .deb         detached armored signature: <file>.deb.asc
#   SHA256SUMS   detached armored signature: SHA256SUMS.asc
#
# Environment:
#   CADUCEUS_GPG_KEY      secret key id, fingerprint, UID, or key file (required)
#   CADUCEUS_MAINTAINER   expected signing identity
#                         (default: "Jake Paine <jrp.builds@proton.me>")
#   GNUPGHOME             optional GnuPG home; used as-is when set
#
# CADUCEUS_GPG_KEY must resolve to exactly one secret key. A key file is
# imported into an isolated temporary GNUPGHOME so a shared keyring cannot
# supply the signing fingerprint. UID checks run only against that key.
# Fails closed when the key is missing or ambiguous, the key UID does not
# match CADUCEUS_MAINTAINER (a fingerprint match still requires a UID that
# contains that identity), or signing/verification fails.
set -euo pipefail

prog=$0
usage() {
    echo "usage: $prog <artifact> [artifact...]" >&2
}

die() {
    echo "error: $*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found: $1"
}

if [ "$#" -lt 1 ]; then
    usage
    exit 2
fi

maintainer="${CADUCEUS_MAINTAINER:-Jake Paine <jrp.builds@proton.me>}"
key="${CADUCEUS_GPG_KEY:-}"
[ -n "$key" ] || die "CADUCEUS_GPG_KEY is unset"

need_cmd gpg
need_cmd awk
need_cmd grep

gpg_batch=(gpg --batch --yes --pinentry-mode loopback)
isolated_home=""

cleanup() {
    if [ -n "$isolated_home" ]; then
        case "$isolated_home" in
            */caduceus-sign-gnupg.*)
                rm -rf "$isolated_home"
                ;;
            *)
                echo "error: refusing to remove unexpected GNUPGHOME: $isolated_home" >&2
                ;;
        esac
    fi
}
trap cleanup EXIT INT TERM

count_sec() {
    printf '%s\n' "$1" | awk -F: '$1 == "sec" { n++ } END { print n+0 }'
}

primary_fingerprint() {
    printf '%s\n' "$1" | awk -F: '
        $1 == "sec" { want = 1; next }
        want && $1 == "fpr" { print $10; exit }
    '
}

lookup="$key"
colon=""
if [ -f "$key" ]; then
    shown="$("${gpg_batch[@]}" --import --import-options show-only --with-colons "$key")" \
        || die "cannot inspect key file $key"
    shown_count="$(count_sec "$shown")"
    [ "$shown_count" -eq 1 ] \
        || die "key file $key must contain exactly one secret key (found $shown_count)"
    fingerprint="$(primary_fingerprint "$shown")"
    [ -n "$fingerprint" ] || die "could not read fingerprint from key file $key"

    isolated_home="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-sign-gnupg.XXXXXX")"
    chmod 0700 "$isolated_home"
    export GNUPGHOME="$isolated_home"
    "${gpg_batch[@]}" --import "$key" >/dev/null || die "gpg --import failed for $key"
    lookup="$fingerprint"
fi

if ! "${gpg_batch[@]}" --list-secret-keys -- "$lookup" >/dev/null 2>&1; then
    die "secret key not found for CADUCEUS_GPG_KEY=$key"
fi
colon="$("${gpg_batch[@]}" --list-secret-keys --with-colons -- "$lookup")" \
    || die "cannot list secret key CADUCEUS_GPG_KEY=$key"
secret_count="$(count_sec "$colon")"
[ "$secret_count" -eq 1 ] \
    || die "CADUCEUS_GPG_KEY=$key must resolve to exactly one secret key (found $secret_count)"

fingerprint="$(primary_fingerprint "$colon")"
[ -n "$fingerprint" ] || die "could not read fingerprint for CADUCEUS_GPG_KEY=$key"

# Re-list only the resolved primary fingerprint so UID checks cannot
# observe records from any other key that happened to share the lookup.
colon="$("${gpg_batch[@]}" --list-secret-keys --with-colons -- "$fingerprint")" \
    || die "cannot list secret key fingerprint $fingerprint"
secret_count="$(count_sec "$colon")"
[ "$secret_count" -eq 1 ] \
    || die "fingerprint $fingerprint must resolve to exactly one secret key (found $secret_count)"

uid_exact=0
uid_contains=0
while IFS= read -r uid; do
    [ -n "$uid" ] || continue
    if [ "$uid" = "$maintainer" ]; then
        uid_exact=1
    fi
    case "$uid" in
        *"$maintainer"*)
            uid_contains=1
            ;;
    esac
done < <(printf '%s\n' "$colon" | awk -F: '$1 == "uid" { print $10 }')

normalized_key="$(printf '%s' "$key" | tr '[:lower:]' '[:upper:]' | tr -d ' ')"
normalized_fpr="$(printf '%s' "$fingerprint" | tr '[:lower:]' '[:upper:]')"
key_is_fingerprint=0
if [ "$normalized_key" = "$normalized_fpr" ]; then
    key_is_fingerprint=1
else
    case "$normalized_key" in
        *[!0-9A-F]*|'')
            ;;
        *)
            # Hex key IDs and fingerprints select the contains-UID rule.
            if [ "${#normalized_key}" -ge 8 ]; then
                key_is_fingerprint=1
            fi
            ;;
    esac
fi

if [ "$key_is_fingerprint" -eq 1 ]; then
    [ "$uid_contains" -eq 1 ] \
        || die "fingerprint $fingerprint UID does not contain maintainer identity '$maintainer'"
else
    [ "$uid_exact" -eq 1 ] \
        || die "key UID does not match CADUCEUS_MAINTAINER '$maintainer'"
fi

need_rpm=0
for artifact in "$@"; do
    [ -f "$artifact" ] || die "artifact not found: $artifact"
    case "$artifact" in
        *.rpm)
            need_rpm=1
            ;;
        *.deb|*/SHA256SUMS|SHA256SUMS)
            ;;
        *)
            die "unsupported artifact (want .rpm, .deb, or SHA256SUMS): $artifact"
            ;;
    esac
done

if [ "$need_rpm" -eq 1 ]; then
    need_cmd rpmsign
    need_cmd rpm
fi

verify_rpm() {
    local rpm_path="$1"
    local db pubkey out rc=0
    db="$(mktemp -d "${TMPDIR:-/tmp}/caduceus-rpmdb.XXXXXX")"
    pubkey="$(mktemp "${TMPDIR:-/tmp}/caduceus-pubkey.XXXXXX")"
    if ! rpm --dbpath "$db" --initdb; then
        rm -rf "$db" "$pubkey"
        die "rpm --initdb failed for verification db"
    fi
    if ! "${gpg_batch[@]}" --export --armor "$fingerprint" > "$pubkey"; then
        rm -rf "$db" "$pubkey"
        die "gpg --export failed for $fingerprint"
    fi
    if ! rpm --dbpath "$db" --import "$pubkey"; then
        rm -rf "$db" "$pubkey"
        die "rpm --import failed for verification db"
    fi
    out="$(rpm --dbpath "$db" -K "$rpm_path" 2>&1)" || rc=$?
    rm -rf "$db" "$pubkey"
    printf '%s\n' "$out"
    if [ "$rc" -ne 0 ]; then
        die "rpm -K failed for $rpm_path"
    fi
    printf '%s\n' "$out" | grep -q 'signatures OK' \
        || die "rpm -K did not report signatures OK for $rpm_path: $out"
}

for artifact in "$@"; do
    case "$artifact" in
        *.rpm)
            rpmsign --define "_gpg_name $fingerprint" --addsign "$artifact" \
                || die "rpmsign --addsign failed for $artifact"
            verify_rpm "$artifact"
            ;;
        *.deb|*/SHA256SUMS|SHA256SUMS)
            sig="${artifact}.asc"
            "${gpg_batch[@]}" --local-user "$fingerprint" --armor --detach-sign \
                --output "$sig" "$artifact" \
                || die "gpg --detach-sign failed for $artifact"
            "${gpg_batch[@]}" --verify "$sig" "$artifact" \
                || die "gpg --verify failed for $artifact"
            ;;
    esac
done
