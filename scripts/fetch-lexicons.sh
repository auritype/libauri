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
#   AURI_MIRROR        Unified mirror root (one flat directory/URL may hold
#                      every repo's assets by basename). When set (and
#                      AURI_DATA_MIRROR is unset) each file is tried, in order:
#                      <AURI_MIRROR>/<filename>, then
#                      <AURI_MIRROR>/auritype-data/releases/download/<tag>/<filename>.
#                      AURI_DATA_MIRROR likewise tries <mirror>/<filename>
#                      before <mirror>/<tag>/<filename>.
#   AURI_CACHE_DIR     Shared content-addressed cache (default ~/.cache/auritype;
#                      "off" disables). Verified .alx blobs are keyed by SHA-256
#                      under sha256/<sha>, shared with auritype-data's fetch.
#   AURI_LEXICON_TAG   Release tag. Default: derived from the sibling
#                      auritype-data checkout's data-manifest.json
#                      (lexicons_tag) when present, else the standalone
#                      fallback lexicons-v20261202 (keep in sync with
#                      auritype-data; scripts/check-version.sh verifies).
#   AURI_SKIP_FETCH=1  Skip download if segments already exist and pass SHA-256
#   AURI_NO_LEXICON_REUSE=1  Do not hardlink lexicons already present in a
#                      sibling auritype-data checkout (../auritype-data/
#                      downloaded/lexicons, or $AURITYPE_DATA_SRC) or in
#                      /usr/share/auritype/lexicons; always fetch into --out.
#                      Manifests likewise prefer the sibling checkout's
#                      tracked lexicons/<space>/manifest.json.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${ROOT}/data/lexicons"
# Tag single-source: sibling auritype-data/data-manifest.json (lexicons_tag)
# wins when a multi-repo checkout is present; the literal below is only the
# standalone-clone fallback (check-version.sh fails on drift when a sibling
# manifest exists).
TAG="${AURI_LEXICON_TAG:-}"
if [ -z "${TAG}" ]; then
  for _cand in "${AURITYPE_DATA_SRC:-}" "${ROOT}/../auritype-data"; do
    if [ -n "${_cand}" ] && [ -f "${_cand}/data-manifest.json" ] && command -v python3 >/dev/null 2>&1; then
      TAG="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1], encoding="utf-8")).get("lexicons_tag",""))' "${_cand}/data-manifest.json" 2>/dev/null || true)"
      [ -n "${TAG}" ] && break
    fi
  done
fi
TAG="${TAG:-lexicons-v20261202}"
unset _cand
MIRROR_MODE="default"
MIRROR="${AURI_DATA_MIRROR:-}"
if [ -n "${MIRROR}" ]; then
  MIRROR_MODE="specific"
elif [ -n "${AURI_MIRROR:-}" ]; then
  MIRROR="${AURI_MIRROR}"
  MIRROR_MODE="unified"
fi
MIRROR="${MIRROR:-https://github.com/auritype/auritype-data/releases/download}"

# Shared content-addressed cache (same layout as auritype-data fetch).
if [ "${AURI_CACHE_DIR:-}" = "off" ] || [ "${AURI_CACHE_DIR:-}" = "none" ]; then
  CACHE_SHA_DIR=""
elif [ -n "${AURI_CACHE_DIR:-}" ]; then
  CACHE_SHA_DIR="${AURI_CACHE_DIR}/sha256"
else
  CACHE_SHA_DIR="${XDG_CACHE_HOME:-${HOME}/.cache}/auritype/sha256"
fi

cache_store() {
  # $1 = verified file, $2 = its sha256
  [ -n "${CACHE_SHA_DIR}" ] || return 0
  mkdir -p "${CACHE_SHA_DIR}"
  if [ -f "${CACHE_SHA_DIR}/$2" ]; then return 0; fi
  cp "$1" "${CACHE_SHA_DIR}/$2.tmp.$$"
  mv -f "${CACHE_SHA_DIR}/$2.tmp.$$" "${CACHE_SHA_DIR}/$2"
}
FORMAT="zst"

while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="${2:?--out requires a directory}"; shift 2 ;;
    --tag) TAG="${2:?--tag requires a tag}"; shift 2 ;;
    --format) FORMAT="${2:?--format requires raw|zst}"; shift 2 ;;
    -h|--help) sed -n '2,27p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "ERROR: unknown arg: $1" >&2; exit 2 ;;
  esac
done

die() { echo "ERROR: $*" >&2; exit 1; }

# Candidate mirror-relative paths for one asset, in the order tried:
# flat basename first (when a mirror is configured), then the release
# layout <tag>/<name>, then the org-mirror layout (unified root only).
candidate_rels() {
  local rel_name="$1"
  if [ "${MIRROR_MODE}" != "default" ]; then
    printf '%s\n' "${rel_name}"
  fi
  printf '%s\n' "${TAG}/${rel_name}"
  if [ "${MIRROR_MODE}" = "unified" ]; then
    printf '%s\n' "auritype-data/releases/download/${TAG}/${rel_name}"
  fi
}

# fetch_one_soft <filename> <dst>: copy/download the first candidate that
# exists. Returns 1 (instead of dying) when no candidate exists, so callers
# can fall back (e.g. raw .alx when a raw-only mirror has no .alx.zst).
fetch_one_soft() {
  local rel_name="$1"
  local dst="$2"
  local rel src tmp
  if [[ "${MIRROR}" == file://* ]]; then
    local local_dir="${MIRROR#file://}"
    while IFS= read -r rel; do
      src="${local_dir%/}/${rel}"
      if [ -f "${src}" ]; then cp -f "${src}" "${dst}"; return 0; fi
    done < <(candidate_rels "${rel_name}")
    return 1
  elif [ -d "${MIRROR}" ]; then
    while IFS= read -r rel; do
      src="${MIRROR%/}/${rel}"
      if [ -f "${src}" ]; then cp -f "${src}" "${dst}"; return 0; fi
    done < <(candidate_rels "${rel_name}")
    return 1
  else
    command -v curl >/dev/null 2>&1 || die "curl is required to download ${rel_name}"
    tmp="${dst}.part.$$"
    while IFS= read -r rel; do
      if curl -fsSL --retry 3 --retry-delay 2 "${MIRROR%/}/${rel}" -o "${tmp}" 2>/dev/null; then
        mv -f "${tmp}" "${dst}"
        return 0
      fi
      rm -f "${tmp}"
    done < <(candidate_rels "${rel_name}")
    return 1
  fi
}

fetch_one() {
  local rel_name="$1"
  local dst="$2"
  if fetch_one_soft "${rel_name}" "${dst}"; then return 0; fi
  die "missing asset ${rel_name} under mirror ${MIRROR} (tried: $(candidate_rels "${rel_name}" | tr '\n' ' '))"
}

# Link (hardlink preferred, symlink fallback) a file into place without
# duplicating its bytes. Callers replace such files via rename (mv), never
# by truncating in place, so the source inode is never corrupted.
link_file() {
  local src="$1" dst="$2"
  mkdir -p "$(dirname "${dst}")"
  ln -f "${src}" "${dst}" 2>/dev/null && return 0
  ln -sf "${src}" "${dst}" && return 0
  cp -f "${src}" "${dst}"
}

# Reuse lexicons already on this machine instead of downloading a second
# copy: sibling auritype-data checkout, then the installed system tree.
# Only missing files are linked; the SHA-256 loop below still verifies
# every segment before declaring it cached.
reuse_local_lexicons() {
  [ "${AURI_NO_LEXICON_REUSE:-0}" = "1" ] && return 0
  local cand space src_man src_seg linked_any=0
  local -a roots=()
  [ -n "${AURITYPE_DATA_SRC:-}" ] && roots+=("${AURITYPE_DATA_SRC}/downloaded/lexicons")
  roots+=("${ROOT}/../auritype-data/downloaded/lexicons" "/usr/share/auritype/lexicons")
  for cand in "${roots[@]}"; do
    [ -d "${cand}" ] || continue
    for space in pinyin wubi86 wubi98; do
      src_man="${cand}/${space}/manifest.json"
      src_seg="${cand}/${space}/segments/base-1.alx"
      { [ -f "${src_man}" ] && [ -f "${src_seg}" ]; } || continue
      if [ ! -f "${OUT}/${space}/manifest.json" ]; then
        link_file "${src_man}" "${OUT}/${space}/manifest.json"
        echo "  LINK ${space}/manifest.json <- ${src_man}"
        linked_any=1
      fi
      if [ ! -f "${OUT}/${space}/segments/base-1.alx" ]; then
        link_file "${src_seg}" "${OUT}/${space}/segments/base-1.alx"
        echo "  LINK ${space}/segments/base-1.alx <- ${src_seg}"
        linked_any=1
      fi
    done
  done
  [ "${linked_any}" -eq 0 ] || echo "  (local lexicons reused; set AURI_NO_LEXICON_REUSE=1 to force a fresh fetch)"
}

# Manifest tracked in the auritype-data repo (sibling checkout): prefer it
# over downloading *-manifest.json from the mirror.
sibling_manifest() {
  local space="$1" cand
  local -a roots=()
  [ -n "${AURITYPE_DATA_SRC:-}" ] && roots+=("${AURITYPE_DATA_SRC}")
  roots+=("${ROOT}/../auritype-data")
  for cand in "${roots[@]}"; do
    if [ -f "${cand}/lexicons/${space}/manifest.json" ]; then
      printf '%s\n' "${cand}/lexicons/${space}/manifest.json"
      return 0
    fi
  done
  return 1
}

reuse_local_lexicons

for space in pinyin wubi86 wubi98; do
  dir="${OUT}/${space}"
  man="${dir}/manifest.json"
  mkdir -p "${dir}/segments"
  if [ ! -f "${man}" ]; then
    src_man="$(sibling_manifest "${space}" || true)"
    if [ -n "${src_man}" ]; then
      cp -f "${src_man}" "${man}"
    else
      fetch_one "${space}-manifest.json" "${man}"
    fi
  fi
  # Parse segments[0] as JSON (python3 when available; sed fallback keeps
  # minimal environments working). Field order must not matter.
  seg_rel=""; sha=""
  if command -v python3 >/dev/null 2>&1; then
    read -r seg_rel sha < <(python3 -c 'import json,sys; s=json.load(open(sys.argv[1], encoding="utf-8"))["segments"][0]; print(s["path"], s["sha256"])' "${man}" 2>/dev/null) || true
  fi
  if [ -z "${seg_rel}" ] || [ -z "${sha}" ]; then
    seg_rel="$(sed -n 's/.*"path": *"\([^"]*\)".*/\1/p' "${man}" | head -n1)"
    sha="$(sed -n 's/.*"sha256": *"\([0-9a-f]*\)".*/\1/p' "${man}" | head -n1)"
  fi
  [ -n "${seg_rel}" ] && [ -n "${sha}" ] || die "invalid manifest: ${man}"
  target="${dir}/${seg_rel}"
  if [ -f "${target}" ] && echo "${sha}  ${target}" | sha256sum -c --quiet - 2>/dev/null; then
    echo "  OK  ${space}: cached ${seg_rel} (${sha:0:12})"
    cache_store "${target}" "${sha}"
    continue
  fi
  if [ -n "${CACHE_SHA_DIR}" ] && [ -f "${CACHE_SHA_DIR}/${sha}" ] \
    && echo "${sha}  ${CACHE_SHA_DIR}/${sha}" | sha256sum -c --quiet - 2>/dev/null; then
    # Replace via rename, never truncate in place: ${target} may be a
    # hardlink to a sibling checkout's segment (see reuse_local_lexicons).
    cp "${CACHE_SHA_DIR}/${sha}" "${target}.tmp.$$"
    mv -f "${target}.tmp.$$" "${target}"
    echo "  OK  ${space}: cache hit ${seg_rel} (${sha:0:12})"
    continue
  fi
  if [ "${AURI_SKIP_FETCH:-0}" = "1" ]; then
    die "AURI_SKIP_FETCH=1 but ${target} is missing or failed SHA-256"
  fi
  tmp="$(mktemp "${target}.XXXXXX")"
  fetched=0
  if [ "${FORMAT}" = "zst" ] && command -v zstd >/dev/null 2>&1; then
    echo "  GET ${space}: ${space}-base-1.alx.zst"
    if fetch_one_soft "${space}-base-1.alx.zst" "${tmp}.zst"; then
      if zstd -d -f -q "${tmp}.zst" -o "${tmp}"; then fetched=1; fi
      rm -f "${tmp}.zst"
      [ "${fetched}" -eq 1 ] || echo "  WARN ${space}: zstd decompress failed, trying raw"
    else
      echo "  WARN ${space}: no .alx.zst on mirror, trying raw"
    fi
  fi
  via_zst=0
  if [ "${fetched}" -eq 0 ]; then
    echo "  GET ${space}: ${space}-base-1.alx"
    fetch_one "${space}-base-1.alx" "${tmp}"
  else
    via_zst=1
  fi
  if ! echo "${sha}  ${tmp}" | sha256sum -c --quiet - 2>/dev/null; then
    # A recompressed/corrupt .zst must not be fatal when the mirror also
    # carries the raw segment: retry once with the raw asset.
    if [ "${via_zst}" -eq 1 ]; then
      echo "  WARN ${space}: SHA-256 mismatch after zstd decompress, trying raw"
      echo "  GET ${space}: ${space}-base-1.alx"
      fetch_one "${space}-base-1.alx" "${tmp}"
    fi
    echo "${sha}  ${tmp}" | sha256sum -c --quiet - || {
      rm -f "${tmp}"
      die "SHA-256 mismatch for ${space} (${seg_rel})"
    }
  fi
  mv -f "${tmp}" "${target}"
  cache_store "${target}" "${sha}"
  echo "  OK  ${space}: verified ${seg_rel} (${sha:0:12})"
done
