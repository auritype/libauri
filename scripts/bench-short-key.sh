#!/usr/bin/env bash
# 短按键 character 基线门禁：p50 ≤ 0.43ms / p95 ≤ 0.90ms（msime keystroke_latency/character）。
#
# 延迟类基准必须串行；同一构建连续跑也会受宿主负载影响，因此默认跑 3 轮、
# 至少 2 轮通过才算 GREEN（单轮抖动不判死，系统性回退仍会红）。
#
# 用法：
#   bash scripts/bench-short-key.sh [/path/to/lexicon-root]
#   AURI_LEXICON_ROOT=dist/lexicon bash scripts/bench-short-key.sh
# 可选：
#   AURI_SHORT_KEY_ROUNDS=3 AURI_SHORT_KEY_MIN_PASS=2
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACT_ROOT="${1:-${AURI_LEXICON_ROOT:-}}"
if [ -z "${ARTIFACT_ROOT}" ]; then
  echo "用法: bash scripts/bench-short-key.sh <产物根>   （或设置 AURI_LEXICON_ROOT）" >&2
  exit 2
fi
if [ ! -e "${ARTIFACT_ROOT}" ]; then
  echo "产物根不存在: ${ARTIFACT_ROOT}" >&2
  exit 2
fi
# 后续会 cd 到 runtime；先把产物根固定成绝对路径。
ARTIFACT_ROOT="$(cd "$(dirname "${ARTIFACT_ROOT}")" && pwd)/$(basename "${ARTIFACT_ROOT}")"

export AURI_LEXICON_ROOT="${ARTIFACT_ROOT}"
cd "${ROOT}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${DEB_HOST_MULTIARCH:-$(uname -m)-linux-gnu}}"
export CARGO_HOME="${CARGO_HOME:-$PWD/target/cargo-home}"

ROUNDS="${AURI_SHORT_KEY_ROUNDS:-3}"
MIN_PASS="${AURI_SHORT_KEY_MIN_PASS:-2}"
pass=0
start=$(date +%s)
echo "== 短按键 character 基线（产物=${ARTIFACT_ROOT}，${ROUNDS} 轮，至少 ${MIN_PASS} 轮通过）=="

for round in $(seq 1 "${ROUNDS}"); do
  echo
  echo "---- round ${round}/${ROUNDS} ----"
  if cargo test --release -p auri-decoder --test short_key_latency \
      -- --ignored --test-threads=1 --nocapture; then
    pass=$((pass + 1))
  fi
done

echo
if [ "${pass}" -ge "${MIN_PASS}" ]; then
  echo "SHORT-KEY GREEN（${pass}/${ROUNDS} 轮通过，用时 $(( $(date +%s) - start ))s）"
  exit 0
fi
echo "SHORT-KEY FAILED（${pass}/${ROUNDS} 轮通过；阈值 p50≤0.43ms / p95≤0.90ms）" >&2
exit 1
