#!/usr/bin/env bash
# V8 接线性能专项：计量 prefix_filtered / 长前缀 miss / exact×3 / decode。
# 用法：
#   bash scripts/bench-v8-wiring-micro.sh [产物根]
#   AURI_LEXICON_ROOT=runtime/data/lexicons bash scripts/bench-v8-wiring-micro.sh
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACT_ROOT="${1:-${AURI_LEXICON_ROOT:-$ROOT/data/lexicons}}"
ARTIFACT_ROOT="$(cd "$(dirname "${ARTIFACT_ROOT}")" && pwd)/$(basename "${ARTIFACT_ROOT}")"
export AURI_LEXICON_ROOT="${ARTIFACT_ROOT}"
cd "${ROOT}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${DEB_HOST_MULTIARCH:-$(uname -m)-linux-gnu}}"
export CARGO_HOME="${CARGO_HOME:-$PWD/target/cargo-home}"

echo "== lexicon microbench（产物=${ARTIFACT_ROOT}）=="
cargo run --release -p auri-lexical --example v8_wiring_microbench -- "${ARTIFACT_ROOT}"
echo
echo "== decode microbench =="
cargo run --release -p auri-decoder --example wiring_decode_microbench
