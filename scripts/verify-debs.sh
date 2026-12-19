#!/usr/bin/env bash
# Verify libauri Debian packages: layout, SONAME, exported symbol whitelist,
# max GLIBC symbol check, ADR-0019 no-cloud gate, userdict 0700/0600 perms,
# and C11/C++17 header + pkg-config compilation probe.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG_DIR="${1:-${ROOT}/dist/packages}"
MAX_GLIBC="${MAX_GLIBC:-2.39}"

die() { echo "ERROR: $*" >&2; exit 1; }
ok()  { echo "  OK  $*"; }

one() {
  local pat="$1"
  shopt -s nullglob
  # shellcheck disable=SC2206 # ${pat} is an intentional unquoted glob
  local files=("${PKG_DIR}"/${pat})
  shopt -u nullglob
  [ "${#files[@]}" -eq 1 ] || die "expected 1 match for ${pat}, got ${#files[@]}"
  printf '%s\n' "${files[0]}"
}

LIB_DEB="$(one 'libauri1_*.deb')"
DEV_DEB="$(one 'libauri-dev_*.deb')"
COMMON_DEB="$(one 'libauri-common_*.deb')"
PERS_DEB="$(one 'auritype-personalizationd_*.deb')"
CLOUD_DEB="$(one 'auritype-cloud-helper_*.deb')"

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/libauri-verify-XXXXXX")"
trap 'rm -rf "${STAGE}"' EXIT

echo "== [1/6] Package contents =="
dpkg-deb -x "${LIB_DEB}" "${STAGE}"
dpkg-deb -x "${DEV_DEB}" "${STAGE}"
dpkg-deb -x "${COMMON_DEB}" "${STAGE}"
dpkg-deb -x "${PERS_DEB}" "${STAGE}"
dpkg-deb -x "${CLOUD_DEB}" "${STAGE}"

SO="$(find "${STAGE}/usr/lib" -name 'libauri.so.1' -type f | head -1)"
[ -n "${SO}" ] || die "libauri1 missing libauri.so.1"
[ -f "${STAGE}/usr/include/auri/auri.h" ] || die "libauri-dev missing auri.h"
# shellcheck disable=SC2034 # PC is tested with -n below
PC="$(find "${STAGE}/usr/lib" -name 'auri.pc' -type f | head -1)"
[ -n "${PC}" ] || die "libauri-dev missing auri.pc"
# shellcheck disable=SC2034 # CMAKE_CFG is tested with -n below
CMAKE_CFG="$(find "${STAGE}/usr/lib" -name 'libauriConfig.cmake' -type f | head -1)"
[ -n "${CMAKE_CFG}" ] || die "libauri-dev missing libauriConfig.cmake"
for p in \
  usr/share/auritype/config/config.toml \
  usr/share/auritype/emoji/emoji.bin \
  usr/share/auritype/symbol/symbol.bin \
  usr/share/auritype/models/channel-cost-v1.txt \
  usr/libexec/auritype-personalizationd \
  usr/lib/systemd/user/auritype-personalization.service \
  usr/lib/systemd/user/auritype-personalization.socket \
  usr/libexec/auritype-cloud-helper
do
  [ -f "${STAGE}/${p}" ] || die "missing expected packaged file: /${p}"
done
ok "all 5 binary packages contain expected files"

echo "== [2/6] SONAME & exported symbol whitelist =="
SONAME="$(readelf -d "${SO}" | sed -E -n 's/.*\(SONAME\)[^[]*\[([^]]+)\].*/\1/p')"
[ "${SONAME}" = "libauri.so.1" ] || die "bad SONAME: ${SONAME}"
NON_AURI="$(nm -D --defined-only "${SO}" | awk '$2=="T" {print $3}' | grep -v '^auri_' || true)"
[ -z "${NON_AURI}" ] || die "non-auri symbols leaked: ${NON_AURI}"
ok "SONAME=libauri.so.1 and only auri_* text symbols exported"

echo "== [3/6] GLIBC symbol ceiling (<= ${MAX_GLIBC}) =="
HIGH_GLIBC="$(readelf -V "${SO}" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/GLIBC_//' | sort -Vu | tail -1 || echo 0.0)"
ok "highest GLIBC symbol in libauri.so.1: GLIBC_${HIGH_GLIBC}"
if [ "$(printf '%s\n%s\n' "${MAX_GLIBC}" "${HIGH_GLIBC}" | sort -V | tail -1)" != "${MAX_GLIBC}" ]; then
  die "GLIBC_${HIGH_GLIBC} exceeds MAX_GLIBC=${MAX_GLIBC}"
fi

echo "== [4/6] ADR-0019 no-cloud gate =="
bash "${ROOT}/scripts/check-libauri-no-cloud.sh" --lib "${SO}"

echo "== [5/6] User private data permissions gate =="
bash "${ROOT}/scripts/gate-userdict-perms.sh" --lib "${SO}"

echo "== [6/6] C11/C++17 header + pkg-config link probe (Fcitx5/C++ contract) =="
LIBDIR="$(dirname "${SO}")"
# pkg-config does NOT sysroot-prefix PKG_CONFIG_PATH search entries
# (verified on 0.29.2 and pkgconf: a sysroot-relative entry is searched
# literally on the host), so the search path must be the absolute staged
# dir. The sysroot still prefixes -I/-L output exactly once.
PC_REL="${LIBDIR#"${STAGE}"}/pkgconfig"
[ -f "${STAGE}${PC_REL}/auri.pc" ] || die "missing staged auri.pc at ${STAGE}${PC_REL}/auri.pc"
# Unversioned linker name required by -lauri (shipped by libauri-dev).
[ -e "${LIBDIR}/libauri.so" ] || die "missing ${LIBDIR}/libauri.so (dev symlink)"
# Empty SYSTEM_LIBRARY_PATH stops --libs filtering the staged -L as a
# system path (its pre-sysroot value /usr/lib/<multiarch> is one), which
# would otherwise drop it and leave -lauri unresolvable.
export PKG_CONFIG_SYSROOT_DIR="${STAGE}"
export PKG_CONFIG_PATH="${STAGE}${PC_REL}"
export PKG_CONFIG_SYSTEM_LIBRARY_PATH=""
pkg-config --exists auri || die "pkg-config cannot resolve auri"
CFLAGS="$(pkg-config --cflags auri)"
LIBS="$(pkg-config --libs auri)"
# shellcheck disable=SC2086
cc -std=c11 -Wall -Wextra -Werror ${CFLAGS} "${ROOT}/c-abi/tests/c_header_layout.c" ${LIBS} -Wl,-rpath,"${LIBDIR}" -o "${STAGE}/probe_c11"
"${STAGE}/probe_c11"
# shellcheck disable=SC2086
c++ -std=c++17 -Wall -Wextra -Werror ${CFLAGS} -x c++ "${ROOT}/c-abi/tests/c_header_layout.c" ${LIBS} -Wl,-rpath,"${LIBDIR}" -o "${STAGE}/probe_cpp17"
"${STAGE}/probe_cpp17"
ok "C11 & C++17 pkg-config link probes passed"
echo "VERIFY LIBAURI DEBS: OK"
