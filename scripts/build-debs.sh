#!/usr/bin/env bash
# DEP-14 clean Debian builder for libauri.
# Builds into a staged copy (keeping repo root free of debian/) so downstream
# distro maintainers never hit merge conflicts with upstream debian/.
#
# Usage:
#   bash scripts/build-debs.sh [--profile=release|dev] [--offline] [out_dir]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="release"
OFFLINE=0
OUT_DIR=""

while [ $# -gt 0 ]; do
  case "$1" in
    --profile=*) PROFILE="${1#--profile=}"; shift ;;
    --offline)   OFFLINE=1; shift ;;
    -h|--help)   sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *)           OUT_DIR="$1"; shift ;;
  esac
done

bash "${ROOT}/scripts/check-version.sh"

OUT_DIR="${OUT_DIR:-${ROOT}/dist/packages}"
mkdir -p "${OUT_DIR}"

OPTS="${DEB_BUILD_OPTIONS:-}"
if [ "${PROFILE}" = "dev" ]; then
  case " ${OPTS} " in *" nodbg "*) ;; *) OPTS="${OPTS:+${OPTS} }nodbg" ;; esac
fi
if ! [[ "${OPTS}" =~ parallel=[0-9]+ ]]; then
  OPTS="${OPTS:+${OPTS} }parallel=$(nproc 2>/dev/null || echo 2)"
fi
export DEB_BUILD_OPTIONS="${OPTS}"
export CARGO_HOME="${CARGO_HOME:-${HOME}/.cargo}"

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/libauri-deb-XXXXXX")"
trap 'rm -rf "${STAGE}"' EXIT

SRC="${STAGE}/libauri"
mkdir -p "${SRC}"
# Copy clean workspace tree (excluding target, dist, .git, and large .alx lexicons)
tar -C "${ROOT}" \
  --exclude='./.git' \
  --exclude='./target' \
  --exclude='./dist' \
  --exclude='./debian' \
  --exclude='./data/lexicons/*/segments/*.alx' \
  -cf - . | tar -C "${SRC}" -xf -

cp -a "${ROOT}/packaging/debian" "${SRC}/debian"
chmod +x "${SRC}/debian/rules"

DPKG_FLAGS=(-b -us -uc)
# Allow rustup toolchain when distro apt cargo/rustc is not installed.
if ! dpkg-query -W -f '${Status}' cargo 2>/dev/null | grep -q "install ok installed"; then
  DPKG_FLAGS+=(-d)
fi

if [ "${OFFLINE}" -eq 1 ] && [ ! -d "${SRC}/vendor" ]; then
  echo "ERROR: --offline requested but vendor/ is absent (build from vendored tarball or run cargo vendor)" >&2
  exit 1
fi

(cd "${SRC}" && dpkg-buildpackage "${DPKG_FLAGS[@]}")

shopt -s nullglob
for f in "${STAGE}"/*.deb "${STAGE}"/*.ddeb "${STAGE}"/*.changes "${STAGE}"/*.buildinfo; do
  mv -f "$f" "${OUT_DIR}/"
done
shopt -u nullglob

echo "== libauri Debian packages → ${OUT_DIR} =="
ls -lh "${OUT_DIR}"/*.deb
