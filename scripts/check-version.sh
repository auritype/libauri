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
