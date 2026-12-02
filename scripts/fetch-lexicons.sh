#!/usr/bin/env bash
# Fetch static AURILEX lexicon segments from auritype/auritype-data Releases
# (or a custom mirror / local directory for mainland China & air-gapped Xinchuang builds).
#
# Usage:
#   bash scripts/fetch-lexicons.sh [--out <dir>] [--tag <lexicons-vYYYYMMDD>] [--format raw|zst]
#
# Environment variables:
#   AURI_DATA_MIRROR   Base URL or local directory/file:// path overriding GitHub Releases
#                      Default: https://github.com/auritype/auritype-data/releases/download
#   AURI_LEXICON_TAG   Release tag (default: lexicons-v20261202)
#   AURI_SKIP_FETCH=1  Skip download if segments already exist and pass SHA-256
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${ROOT}/data/lexicons"
TAG="${AURI_LEXICON_TAG:-lexicons-v20261202}"
MIRROR="${AURI_DATA_MIRROR:-https://github.com/auritype/auritype-data/releases/download}"
FORMAT="zst"

while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="${2:?--out requires a directory}"; shift 2 ;;
    --tag) TAG="${2:?--tag requires a tag}"; shift 2 ;;
    --format) FORMAT="${2:?--format requires raw|zst}"; shift 2 ;;
    -h|--help) sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "ERROR: unknown arg: $1" >&2; exit 2 ;;
  esac
done

die() { echo "ERROR: $*" >&2; exit 1; }

fetch_one() {
  local rel_name="$1"
  local dst="$2"
  local base="${MIRROR%/}/${TAG}"
  if [[ "${MIRROR}" == file://* ]]; then
    local local_dir="${MIRROR#file://}"
    local src="${local_dir%/}/${TAG}/${rel_name}"
    [ -f "${src}" ] || src="${local_dir%/}/${rel_name}"
    [ -f "${src}" ] || die "missing local asset: ${src}"
    cp -f "${src}" "${dst}"
  elif [ -d "${MIRROR}" ]; then
    local src="${MIRROR%/}/${TAG}/${rel_name}"
    [ -f "${src}" ] || src="${MIRROR%/}/${rel_name}"
    [ -f "${src}" ] || die "missing local asset: ${src}"
    cp -f "${src}" "${dst}"
  else
    command -v curl >/dev/null 2>&1 || die "curl is required to download ${base}/${rel_name}"
    curl -fsSL --retry 3 --retry-delay 2 "${base}/${rel_name}" -o "${dst}"
  fi
}

for space in pinyin wubi86 wubi98; do
  dir="${OUT}/${space}"
  man="${dir}/manifest.json"
  mkdir -p "${dir}/segments"
  if [ ! -f "${man}" ]; then
    fetch_one "${space}-manifest.json" "${man}"
  fi
  seg_rel="$(sed -n 's/.*"path": *"\([^"]*\)".*/\1/p' "${man}" | head -n1)"
  sha="$(sed -n 's/.*"sha256": *"\([0-9a-f]*\)".*/\1/p' "${man}" | head -n1)"
  [ -n "${seg_rel}" ] && [ -n "${sha}" ] || die "invalid manifest: ${man}"
  target="${dir}/${seg_rel}"
  if [ -f "${target}" ] && echo "${sha}  ${target}" | sha256sum -c --quiet - 2>/dev/null; then
    echo "  OK  ${space}: cached ${seg_rel} (${sha:0:12})"
    continue
  fi
  if [ "${AURI_SKIP_FETCH:-0}" = "1" ]; then
    die "AURI_SKIP_FETCH=1 but ${target} is missing or failed SHA-256"
  fi
  tmp="$(mktemp "${target}.XXXXXX")"
  if [ "${FORMAT}" = "zst" ] && command -v zstd >/dev/null 2>&1; then
    echo "  GET ${space}: ${space}-base-1.alx.zst"
    fetch_one "${space}-base-1.alx.zst" "${tmp}.zst"
    zstd -d -f -q "${tmp}.zst" -o "${tmp}"
    rm -f "${tmp}.zst"
  else
    echo "  GET ${space}: ${space}-base-1.alx"
    fetch_one "${space}-base-1.alx" "${tmp}"
  fi
  echo "${sha}  ${tmp}" | sha256sum -c --quiet - || {
    rm -f "${tmp}"
    die "SHA-256 mismatch for ${space} (${seg_rel})"
  }
  mv -f "${tmp}" "${target}"
  echo "  OK  ${space}: verified ${seg_rel} (${sha:0:12})"
done
