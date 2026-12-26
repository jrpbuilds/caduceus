# Single-spec RPM for Fedora, Rocky Linux, and RHEL (see GitHub #983).
#
# Builder contract (vendor repackaging, not a distro source build):
#   1. Build the binary in an environment whose glibc is the floor:
#      RHEL 9 / Rocky 9 (glibc 2.34). Distro-packaged rustc on EL9 is
#      older than Cargo.toml's rust-version, so provide a current cargo
#      (e.g. rustup) inside that environment:
#        cargo build --release --locked
#      A binary built against a newer glibc will be rejected by the
#      %build floor check below instead of silently uninstallable.
#   2. Stage the sources (from the repository root):
#        git archive --format=tar.gz --prefix=caduceus-%{version}/
#            v%{version} > caduceus-%{version}.tar.gz
#        cp target/release/caduceus caduceus-<version>-<arch>-binary
#      Put both files in the rpmbuild SOURCES directory (Source0 and
#      Source1 respectively), then:
#        rpmbuild -bb packaging/rpm/caduceus.spec
#      The dist tag comes from the builder (.fcNN, .el9, ...), so one
#      spec produces the per-distro package name.
#
# Keep Version in sync with Cargo.toml. %prep and packaging CI fail closed
# if they disagree.

%{!?_unitdir:%global _unitdir %{_prefix}/lib/systemd/system}
%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}
%{!?_sysusersdir:%global _sysusersdir %{_prefix}/lib/sysusers.d}

# Vendor repackaging of a prebuilt binary: no sources are compiled in
# %build, so the debuginfo package would have an empty file list.
%global debug_package %{nil}

Name:           caduceus
Version:        2.3.0
Release:        1%{?dist}
Summary:        GitHub pull request review daemon

License:        MIT
URL:            https://github.com/jrpbuilds/caduceus
Packager:       Jake Paine <jrp.builds@proton.me>
Source0:        caduceus-%{version}.tar.gz
Source1:        caduceus-%{version}-%{_arch}-binary

# x86_64 only for the initial 3.0.0 packages; see packaging/README.md.
ExclusiveArch:  x86_64

BuildRequires:  binutils
BuildRequires:  systemd-rpm-macros

Requires:       git
Requires:       glibc >= 2.34
Requires:       systemd

%description
Caduceus is a standalone single-host daemon that auto-reviews GitHub
pull requests. This package installs the binary, its systemd units, a
man page, and a configuration skeleton under %{_sysconfdir}/caduceus.
Review runs in-process by default (LLM settings from the environment);
set `review.engine: oci` with a digest-pinned `sandbox:` block to run
reviews in a container instead.

%prep
%setup -q
# Cargo.toml is the version source of truth. Fail the RPM build rather
# than ship a package whose Version drifted from the crate.
cargo_version="$(awk '
    /^\[package\][ \t]*(#.*)?$/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[ \t]*=[ \t]*"[^"]*"[ \t]*(#.*)?$/ {
        sub(/^[^"]*"/, "")
        sub(/".*$/, "")
        print
        exit
    }
' Cargo.toml)"
if [ -z "$cargo_version" ]; then
    echo "error: could not read version from Cargo.toml" >&2
    exit 1
fi
if [ "$cargo_version" != "%{version}" ]; then
    echo "error: spec Version %{version} does not match Cargo.toml $cargo_version" >&2
    exit 1
fi

%build
# Enforce the RHEL 9 glibc floor on the prebuilt binary: fail the package
# build rather than ship an RPM that the oldest supported distro cannot
# run. Inspect every version need with readelf: objdump -T misses
# GLIBC_ABI_DT_RELR (a glibc 2.36+ requirement), and a failed inspection
# must fail the build, never pass silently. GLIBC_PRIVATE symbols carry
# no version and are ignored here.
version_info="$(readelf --version-info %{SOURCE1})" || {
    echo "error: cannot inspect %{SOURCE1} version requirements (readelf failed)" >&2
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
    echo "error: no GLIBC version requirements found in %{SOURCE1}; cannot verify the 2.34 floor" >&2
    exit 1
fi
if [ "$(printf '2.34\n%s\n' "$latest" | sort -V | tail -1)" != "2.34" ]; then
    echo "error: binary requires glibc $latest, above the 2.34 floor (build on RHEL 9 / Rocky 9)" >&2
    exit 1
fi

%install
install -Dm0755 %{SOURCE1} %{buildroot}%{_bindir}/caduceus
# Generate the man page from the staged binary so it always matches
# the shipped CLI (hidden --generate-man flag; no hand-maintained
# .1). Fail the build rather than ship without the page: a binary
# built before the flag existed exits nonzero here, and an empty
# page is rejected explicitly.
install -d %{buildroot}%{_mandir}/man1
%{buildroot}%{_bindir}/caduceus --generate-man \
    > %{buildroot}%{_mandir}/man1/caduceus.1 || exit 1
test -s %{buildroot}%{_mandir}/man1/caduceus.1 || {
    echo "error: generated man page is empty" >&2
    exit 1
}
chmod 0644 %{buildroot}%{_mandir}/man1/caduceus.1
install -Dm0644 packaging/systemd/system/caduceus.service \
    %{buildroot}%{_unitdir}/caduceus.service
install -Dm0644 packaging/systemd/user/caduceus.service \
    %{buildroot}%{_userunitdir}/caduceus.service
install -Dm0644 packaging/sysusers.d/caduceus.conf \
    %{buildroot}%{_sysusersdir}/caduceus.conf
install -Dm0644 packaging/config.yaml \
    %{buildroot}%{_sysconfdir}/caduceus/config.yaml
install -Dm0600 packaging/environment \
    %{buildroot}%{_sysconfdir}/caduceus/environment
install -Dm0644 packaging/config.yaml \
    %{buildroot}%{_docdir}/%{name}/examples/config.yaml
install -Dm0644 README.md %{buildroot}%{_docdir}/%{name}/README.md
install -Dm0644 CHANGELOG.md %{buildroot}%{_docdir}/%{name}/CHANGELOG.md
install -Dm0644 packaging/README.md \
    %{buildroot}%{_docdir}/%{name}/packaging/README.md

%check
# A bare invocation prints help and exits 0 (git-style); this also proves
# the staged binary actually executes on the builder.
%{buildroot}%{_bindir}/caduceus --help >/dev/null

%files
%{_bindir}/caduceus
%{_mandir}/man1/caduceus.1*
%{_unitdir}/caduceus.service
%{_userunitdir}/caduceus.service
%{_sysusersdir}/caduceus.conf
%dir %{_sysconfdir}/caduceus
%attr(0644,root,root) %config(noreplace) %{_sysconfdir}/caduceus/config.yaml
%attr(0600,root,root) %config(noreplace) %{_sysconfdir}/caduceus/environment
%dir %{_docdir}/%{name}
%dir %{_docdir}/%{name}/packaging
%dir %{_docdir}/%{name}/examples
%{_docdir}/%{name}/README.md
%{_docdir}/%{name}/CHANGELOG.md
%{_docdir}/%{name}/packaging/README.md
%{_docdir}/%{name}/examples/config.yaml
%license LICENSE

%post
# Create the service user. No sysusers_create macro is portable across
# the supported distros (%sysusers_create_oneshot is absent from EL9's
# systemd-rpm-macros and was removed from current Fedora ones), so call
# systemd-sysusers directly when it is present.
if [ -x %{_bindir}/systemd-sysusers ]; then
    %{_bindir}/systemd-sysusers %{_sysusersdir}/caduceus.conf || :
fi
%systemd_post caduceus.service

%preun
%systemd_preun caduceus.service

%postun
%systemd_postun_with_restart caduceus.service

%changelog
* Sat Dec 26 2026 Jake Paine <jrp.builds@proton.me> - 2.3.0-1
- Initial published RPM metadata: maintainer identity and changelog.
