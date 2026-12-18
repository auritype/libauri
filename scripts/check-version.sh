#!/usr/bin/env bash
# Verify the package version has one source of truth:
# repo-root VERSION <-> packaging/debian/changelog first entry.
#
# Usage: bash scripts/check-version.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION_FILE="${ROOT}/VERSION"
CHANGELOG="${ROOT}/packaging/debian/changelog"

[ -f "${VERSION_FILE}" ] || { echo "ERROR: missing ${VERSION_FILE}" >&2; exit 1; }
[ -f "${CHANGELOG}" ] || { echo "ERROR: missing ${CHANGELOG}" >&2; exit 1; }

expected="$(tr -d '[:space:]' < "${VERSION_FILE}")"
[[ "${expected}" =~ ^[0-9]+\.[0-9]+\.[0-9]+-[0-9]+$ ]] \
  || { echo "ERROR: VERSION format must be X.Y.Z-N, got: ${expected}" >&2; exit 1; }

cl_ver="$(sed -nE '1s/^[^()]+\(([^)]+)\).*/\1/p' "${CHANGELOG}")"
[ -n "${cl_ver}" ] || { echo "ERROR: cannot parse changelog first-entry version" >&2; exit 1; }

if [ "${cl_ver}" != "${expected}" ]; then
  echo "ERROR: version mismatch" >&2
  echo "  VERSION:   ${expected}" >&2
  echo "  changelog: ${cl_ver}" >&2
  exit 1
fi
echo "OK  VERSION=${expected} matches changelog"

# Cross-repo: the standalone lexicon-tag fallback in fetch-lexicons.sh must
# agree with the sibling auritype-data manifest (lexicons_tag is the single
# source). Skipped for standalone clones without a sibling checkout.
SIBLING_MANIFEST="${AURITYPE_DATA_SRC:-${ROOT}/../auritype-data}/data-manifest.json"
if [ -f "${SIBLING_MANIFEST}" ] && command -v python3 >/dev/null 2>&1; then
  want_tag="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1], encoding="utf-8")).get("lexicons_tag",""))' "${SIBLING_MANIFEST}")"
  fallback_tag="$(grep -oE 'TAG:-lexicons-v[0-9]+' "${ROOT}/scripts/fetch-lexicons.sh" | grep -oE 'lexicons-v[0-9]+' | head -n1 || true)"
  if [ -z "${want_tag}" ] || [ -z "${fallback_tag}" ]; then
    echo "ERROR: could not cross-check lexicon tag (manifest=${want_tag:-<empty>} fallback=${fallback_tag:-<unparsed>})" >&2
    exit 1
  fi
  if [ "${want_tag}" != "${fallback_tag}" ]; then
    echo "ERROR: lexicon tag drift: auritype-data lexicons_tag=${want_tag} vs fetch-lexicons.sh fallback=${fallback_tag}" >&2
    echo "  Fix: update the TAG fallback in scripts/fetch-lexicons.sh (or set AURI_LEXICON_TAG)." >&2
    exit 1
  fi
  echo "OK  lexicon tag fallback=${fallback_tag} matches sibling auritype-data manifest"
fi
