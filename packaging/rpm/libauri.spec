%global debug_package %{nil}

%if %{undefined _userunitdir}
%global _userunitdir %{_prefix}/lib/systemd/user
%endif

Name:           libauri
Version:        %{?pkg_version}%{!?pkg_version:2.1.0}
Release:        %{?pkg_release}%{!?pkg_release:3}%{?dist}
Summary:        AuriType cross-platform C-ABI IME runtime library
License:        BSD-3-Clause AND Apache-2.0
URL:            https://github.com/auritype/libauri

BuildRequires:  cargo
BuildRequires:  rustc
BuildRequires:  binutils
BuildRequires:  pkgconf-pkg-config

%description
Cross-platform C-ABI input method runtime library for the AuriType ecosystem.

%package -n libauri1
Summary:        AuriType C-ABI shared runtime library
License:        BSD-3-Clause AND Apache-2.0

%description -n libauri1
Shared library (libauri.so.1) implementing AuriType input semantics, lattice
decoding, and lexical/ranking pipelines. Links no network or TLS stack.

%package -n libauri-devel
Summary:        Development headers, pkg-config, and CMake files for libauri
Requires:       libauri1 = %{version}-%{release}

%description -n libauri-devel
Provides auri.h, libauri.so symlink, auri.pc, and libauriConfig.cmake for
building Fcitx5, Wayland, and custom C/C++ frontends against libauri.

%package -n libauri-common
Summary:        Shared runtime assets and default config for libauri
BuildArch:      noarch

%description -n libauri-common
Provides /usr/share/auritype/config/config.toml, emoji.bin, symbol.bin, and
channel-cost-v1.txt shared across IBus, Fcitx5, and Wayland frontends.

%package -n auritype-personalizationd
Summary:        Per-UID single-writer personalization daemon for AuriType

%description -n auritype-personalizationd
Coordinates disk writes to user input history and segment habit stores across
concurrent sessions and frontends via systemd user socket activation.

%package -n auritype-cloud-helper
Summary:        Optional out-of-process cloud sidecar for AuriType

%description -n auritype-cloud-helper
Optional HTTPS continuation/recommendation helper and Secret Service credential
CLI. Omitting this package yields a provably on-device-only installation.

%build
SRC_ROOT="${AURI_SRC_ROOT:-%{_builddir}}"
CARGO_OFFLINE=""
if [ -d "${SRC_ROOT}/vendor" ]; then
  CARGO_OFFLINE="--offline"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-%{_builddir}/target}"
export CARGO_HOME="${CARGO_HOME:-${HOME}/.cargo}"
export CARGO_INCREMENTAL=0
make -C "${SRC_ROOT}" build \
  CARGO="cargo ${CARGO_OFFLINE}" \
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR}" \
  CARGO_HOME="${CARGO_HOME}" \
  CARGO_OUT_DIR="${CARGO_TARGET_DIR}/release"
if [ -f "${SRC_ROOT}/crates/cloud-helper/Cargo.toml" ]; then
  make -C "${SRC_ROOT}" cloud-helper \
    CARGO="cargo ${CARGO_OFFLINE}" \
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR}" \
    CARGO_HOME="${CARGO_HOME}" \
    CARGO_OUT_DIR="${CARGO_TARGET_DIR}/release"
fi

%install
SRC_ROOT="${AURI_SRC_ROOT:-%{_builddir}}"
OUT="${CARGO_TARGET_DIR:-%{_builddir}/target}/release"
install -d "%{buildroot}%{_libdir}" "%{buildroot}%{_includedir}/auri" \
  "%{buildroot}%{_libdir}/pkgconfig" "%{buildroot}%{_libdir}/cmake/libauri"
install -m 644 "${OUT}/libauri.so" "%{buildroot}%{_libdir}/libauri.so.1"
ln -sf libauri.so.1 "%{buildroot}%{_libdir}/libauri.so"
install -m 644 "${SRC_ROOT}/c-abi/include/auri.h" "%{buildroot}%{_includedir}/auri/auri.h"
sed -e 's|@PREFIX@|/usr|g' -e 's|@LIBDIR@|%{_libdir}|g' -e 's|@VERSION@|%{version}|g' \
  "${SRC_ROOT}/packaging/pkgconfig/auri.pc.in" > "%{buildroot}%{_libdir}/pkgconfig/auri.pc"
sed -e 's|@VERSION@|%{version}|g' \
  "${SRC_ROOT}/packaging/cmake/libauriConfig.cmake.in" > "%{buildroot}%{_libdir}/cmake/libauri/libauriConfig.cmake"
sed -e 's|@VERSION@|%{version}|g' \
  "${SRC_ROOT}/packaging/cmake/libauriConfigVersion.cmake.in" > "%{buildroot}%{_libdir}/cmake/libauri/libauriConfigVersion.cmake"
install -D -m 644 "${SRC_ROOT}/LICENSE" "%{buildroot}%{_licensedir}/libauri1/LICENSE"
install -D -m 644 "${SRC_ROOT}/crates/protocol/third_party/ferrous-opencc/LICENSE" \
  "%{buildroot}%{_docdir}/libauri1/third_party/ferrous-opencc/LICENSE"
install -D -m 644 "${SRC_ROOT}/crates/protocol/third_party/ferrous-opencc/NOTICE" \
  "%{buildroot}%{_docdir}/libauri1/third_party/ferrous-opencc/NOTICE"
install -D -m 755 "${OUT}/auritype-personalizationd" \
  "%{buildroot}%{_libexecdir}/auritype-personalizationd"
install -D -m 644 "${SRC_ROOT}/packaging/systemd/auritype-personalization.service" \
  "%{buildroot}%{_userunitdir}/auritype-personalization.service"
install -D -m 644 "${SRC_ROOT}/packaging/systemd/auritype-personalization.socket" \
  "%{buildroot}%{_userunitdir}/auritype-personalization.socket"
if [ -f "${OUT}/auritype-cloud-helper" ]; then
  install -D -m 755 "${OUT}/auritype-cloud-helper" \
    "%{buildroot}%{_libexecdir}/auritype-cloud-helper"
  install -D -m 644 "${SRC_ROOT}/packaging/systemd/examples/auritype-cloud.service" \
    "%{buildroot}%{_docdir}/auritype-cloud-helper/examples/auritype-cloud.service"
  install -D -m 644 "${SRC_ROOT}/packaging/systemd/examples/auritype-cloud.socket" \
    "%{buildroot}%{_docdir}/auritype-cloud-helper/examples/auritype-cloud.socket"
fi
install -D -m 644 "${SRC_ROOT}/data/config/config.toml" \
  "%{buildroot}/usr/share/auritype/config/config.toml"
install -D -m 644 "${SRC_ROOT}/data/emoji/emoji.bin" \
  "%{buildroot}/usr/share/auritype/emoji/emoji.bin"
install -D -m 644 "${SRC_ROOT}/data/symbol/symbol.bin" \
  "%{buildroot}/usr/share/auritype/symbol/symbol.bin"
install -D -m 644 "${SRC_ROOT}/data/models/channel-cost-v1.txt" \
  "%{buildroot}/usr/share/auritype/models/channel-cost-v1.txt"

%post -n libauri1 -p /sbin/ldconfig
%postun -n libauri1 -p /sbin/ldconfig

%files -n libauri1
%license %{_licensedir}/libauri1/LICENSE
%{_libdir}/libauri.so.1
%{_docdir}/libauri1/third_party/ferrous-opencc/LICENSE
%{_docdir}/libauri1/third_party/ferrous-opencc/NOTICE

%files -n libauri-devel
%{_libdir}/libauri.so
%{_includedir}/auri/auri.h
%{_libdir}/pkgconfig/auri.pc
%{_libdir}/cmake/libauri

%files -n libauri-common
/usr/share/auritype/config/config.toml
/usr/share/auritype/emoji/emoji.bin
/usr/share/auritype/symbol/symbol.bin
/usr/share/auritype/models/channel-cost-v1.txt

%files -n auritype-personalizationd
%{_libexecdir}/auritype-personalizationd
%{_userunitdir}/auritype-personalization.service
%{_userunitdir}/auritype-personalization.socket

%files -n auritype-cloud-helper
%{_libexecdir}/auritype-cloud-helper
%{_docdir}/auritype-cloud-helper/examples

%changelog
* Sat Dec 19 2026 Auritype Group <dev@auritype.com> - 2.1.0-6
- Release pipeline builds arm64 linux .debs alongside amd64.
- c-abi: skip libauri.map on GNU non-x86 (rustc owns the version
  script there; ld.bfd rejects combining both).
* Sat Dec 19 2026 AuriType Group <dev@auritype.com> - 2.1.0-5
- Android AAR: cargo-ndk --platform flag, 32-bit ARMv7 PendingState
  padding and AAPCS32 u64 alignment asserts.
- Fix same-tick stale reloads (FileStamp mtime+len+dev+ino) in
  input-history and segment-habit.
* Sat Dec 19 2026 AuriType Group <dev@auritype.com> - 2.1.0-4
- CI green end-to-end: pinned dtolnay toolchain (1.98), aarch64
  std::arch feature-detect path, unconditional userdict modes, deb
  pkg-config probe fix, clippy/test hermeticity.
* Sat Dec 19 2026 AuriType Group <dev@auritype.com> - 2.1.0-3
- Release CI: Windows flock cfg, deb pkg-config sysroot probe, Android
  platform 26 + ubuntu-22.04 pin, iOS macos-latest.
* Fri Dec 18 2026 AuriType Group <dev@auritype.com> - 2.1.0-2
- Hermetic real-lexicon test gating (alignment probe, wubi/decoder guards).
- Sync-filter/conformance snapshots synced to lexicons-v20261202 / model-4m-v2.3.0.
- Reproducible lexicon builds, sibling discovery, emoji/symbol targets, clean/distclean.
* Wed Dec 02 2026 AuriType Group <dev@auritype.com> - 2.1.0-1
- Standalone BSD-3-Clause libauri RPM packaging (libauri1, libauri-devel, libauri-common, auritype-personalizationd, auritype-cloud-helper).
