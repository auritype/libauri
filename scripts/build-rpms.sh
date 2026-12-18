#!/usr/bin/env bash
# RPM packaging entrypoint for libauri (libauri1, libauri-devel,
# libauri-common, auritype-personalizationd, auritype-cloud-helper).
#
# Uses packaging/rpm/libauri.spec. Runs on the host when rpmbuild is
# available, otherwise in a Fedora container (override with
# RPM_BASE_IMAGE / --base-image). Artifacts land in <artifact_root>/rpms
# (default dist/rpms); the checkout stays free of rpmbuild residue.
#
# Usage:
#   bash scripts/build-rpms.sh [options] [artifact_root]
#
# Options:
#   --native             Force host rpmbuild
#   --docker             Force container rpmbuild
#   --base-image=IMAGE   Container base image (default fedora:42)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEFAULT_ART_ROOT="${ROOT}/dist"

RUNNER="auto"
BASE_IMAGE="${RPM_BASE_IMAGE:-fedora:42}"

while [ $# -gt 0 ]; do
  case "$1" in
    --native) RUNNER="native"; shift ;;
    --docker) RUNNER="docker"; shift ;;
    --base-image=*) BASE_IMAGE="${1#--base-image=}"; shift ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    -*) echo "ERROR: unknown flag: $1" >&2; exit 2 ;;
    *) break ;;
  esac
done

ART_ROOT="${1:-${DEFAULT_ART_ROOT}}"
RPM_DIR="${ART_ROOT}/rpms"
mkdir -p "${RPM_DIR}"
RPM_DIR="$(cd "${RPM_DIR}" && pwd)"

if [ "${RUNNER}" = "auto" ]; then
  if command -v rpmbuild >/dev/null 2>&1; then
    RUNNER="native"
  elif command -v docker >/dev/null 2>&1; then
    RUNNER="docker"
  else
    echo "ERROR: neither rpmbuild nor docker found." >&2
    echo "       Debian/Ubuntu: sudo apt install rpm (or use a Fedora/openEuler host)." >&2
    exit 1
  fi
fi

echo "== [pre] Version gate =="
bash "${ROOT}/scripts/check-version.sh"

FULL_VER="$(tr -d '[:space:]' < "${ROOT}/VERSION")"
PKG_VERSION="${FULL_VER%-*}"
PKG_RELEASE="${FULL_VER##*-}"

if [ "${RUNNER}" = "native" ]; then
  command -v rpmbuild >/dev/null 2>&1 || { echo "ERROR: rpmbuild not found on host" >&2; exit 1; }
  TOPDIR="$(mktemp -d "${TMPDIR:-/tmp}/libauri-rpmbuild-XXXXXX")"
  trap 'rm -rf "${TOPDIR}"' EXIT
  mkdir -p "${TOPDIR}"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
  AURI_SRC_ROOT="${ROOT}" rpmbuild -bb \
    --define "_topdir ${TOPDIR}" \
    --define "pkg_version ${PKG_VERSION}" \
    --define "pkg_release ${PKG_RELEASE}" \
    "${ROOT}/packaging/rpm/libauri.spec"
  find "${TOPDIR}/RPMS" -type f -name '*.rpm' -exec cp -f {} "${RPM_DIR}/" \;
else
  command -v docker >/dev/null 2>&1 || { echo "ERROR: docker not found" >&2; exit 1; }
  docker run --rm \
    -v "${ROOT}:/src:ro" \
    -v "${RPM_DIR}:/out" \
    -e "PKG_VERSION=${PKG_VERSION}" \
    -e "PKG_RELEASE=${PKG_RELEASE}" \
    -e "HOST_UID=$(id -u)" \
    -e "HOST_GID=$(id -g)" \
    "${BASE_IMAGE}" \
    bash -euo pipefail -c '
      dnf install -y --setopt=install_weak_deps=False \
        rpm-build gcc pkgconf-pkg-config binutils make curl rust cargo
      # (dnf rust/cargo stays installed to satisfy BuildRequires;
      # rustup is placed first on PATH for the actual build.)
      # Fedora packaged rustc injects redhat-package-notes specs whose
      # anonymous version tag conflicts with c-abi/libauri.map (named
      # AURI_1.0 script) at link time; use a rustup toolchain instead,
      # matching the Debian builders.
      export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
      curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path
      export PATH="${CARGO_HOME}/bin:${PATH}"
      TOPDIR="$(mktemp -d)"
      mkdir -p "${TOPDIR}"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
      export CARGO_TARGET_DIR="${TOPDIR}/target"
      export CARGO_HOME="${TOPDIR}/cargo-home"
      AURI_SRC_ROOT=/src rpmbuild -bb \
        --define "_topdir ${TOPDIR}" \
        --define "pkg_version ${PKG_VERSION}" \
        --define "pkg_release ${PKG_RELEASE}" \
        /src/packaging/rpm/libauri.spec
      find "${TOPDIR}/RPMS" -type f -name "*.rpm" -exec install -m 644 {} /out/ \;
      chown -R "${HOST_UID}:${HOST_GID}" /out 2>/dev/null || true
    '
fi

echo "OK  RPMs in ${RPM_DIR}"
ls -lh "${RPM_DIR}"/*.rpm
