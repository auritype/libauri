#!/usr/bin/env bash
# Normative v1.0 composition semantics conformance gate.
# Usage: from repo root or runtime/: ./scripts/run-conformance.sh
# CI: .github/workflows/conformance.yml
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUNTIME="${ROOT}"
if [[ ! -f "${RUNTIME}/Cargo.toml" ]]; then
  RUNTIME="${ROOT}"
fi

cd "${RUNTIME}"
echo "== kernel case_* / punct =="
cargo test -p kernel --lib case_
cargo test -p kernel --lib punct
echo "== auri-decoder conformance_runner =="
cargo test -p auri-decoder --test conformance_runner
echo "OK: conformance green"
