#!/usr/bin/env bash
# Produce 100% offline air-gapped vendored source tarball + platform-neutral assets tarball
# for distro OBS/Koji/sbuild and Xinchuang offline build farms.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${1:-$(tr -d '[:space:]' < "${ROOT}/VERSION" | cut -d- -f1)}"
OUT_DIR="${OUT_DIR:-${ROOT}/dist/release}"
mkdir -p "${OUT_DIR}"

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/libauri-vendor-XXXXXX")"
trap 'rm -rf "${STAGE}"' EXIT

SRC="${STAGE}/libauri-${VERSION}"
mkdir -p "${SRC}"
tar -C "${ROOT}" \
  --exclude='./.git' \
  --exclude='./target' \
  --exclude='./dist' \
  --exclude='./debian' \
  --exclude='./vendor' \
  --exclude='./data/lexicons/*/segments/*.alx' \
  -cf - . | tar -C "${SRC}" -xf -

# Vendor all Cargo dependencies using a writable temp CARGO_HOME copy so read-only
# ~/.cargo caches work cleanly inside sandboxes and CI containers.
mkdir -p "${SRC}/.cargo"
VENDOR_CARGO_HOME="${STAGE}/cargo-home"
mkdir -p "${VENDOR_CARGO_HOME}"
if [ -d "${CARGO_HOME:-${HOME}/.cargo}/registry" ]; then
  cp -a "${CARGO_HOME:-${HOME}/.cargo}/registry" "${VENDOR_CARGO_HOME}/registry"
fi
if [ -f "${CARGO_HOME:-${HOME}/.cargo}/config.toml" ]; then
  cp -a "${CARGO_HOME:-${HOME}/.cargo}/config.toml" "${VENDOR_CARGO_HOME}/config.toml"
fi
(
  cd "${SRC}"
  CARGO_HOME="${VENDOR_CARGO_HOME}" \
    cargo vendor --locked --offline vendor > .cargo/config.toml 2>/dev/null \
    || CARGO_HOME="${VENDOR_CARGO_HOME}" cargo vendor --locked vendor > .cargo/config.toml
)

tar -C "${STAGE}" -cJf "${OUT_DIR}/libauri-${VERSION}-vendored.tar.xz" "libauri-${VERSION}"
echo "Built offline vendored source tarball: ${OUT_DIR}/libauri-${VERSION}-vendored.tar.xz"

# Platform-neutral runtime assets bundle (for Android / iOS / Windows hosts)
ASSETS="${STAGE}/libauri-assets-${VERSION}"
mkdir -p "${ASSETS}"
cp -a "${ROOT}/data/config/config.toml" "${ASSETS}/"
cp -a "${ROOT}/data/emoji/emoji.bin" "${ASSETS}/"
cp -a "${ROOT}/data/symbol/symbol.bin" "${ASSETS}/"
cp -a "${ROOT}/data/models/channel-cost-v1.txt" "${ASSETS}/"
cp -a "${ROOT}/LICENSE" "${ASSETS}/"
tar -C "${STAGE}" -czf "${OUT_DIR}/libauri-assets-${VERSION}.tar.gz" "libauri-assets-${VERSION}"
echo "Built cross-platform runtime assets bundle: ${OUT_DIR}/libauri-assets-${VERSION}.tar.gz"
