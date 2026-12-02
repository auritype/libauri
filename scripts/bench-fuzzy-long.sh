#!/usr/bin/env bash
# WI-26 基准包装：全模糊长串 P99 / 对抗性测试集 / 熔断降级 / 长句产出率快照（RFC §9.3）
#
# 用法：
#   bash scripts/bench-fuzzy-long.sh [/path/to/lexicon-root]
#   AURI_LEXICON_ROOT=dist/lexicon bash scripts/bench-fuzzy-long.sh
#
# 说明：
# - **必须串行**（`--test-threads=1`）：延迟类基准并行执行会因负载抖动产生假失败。
# - 样本规模可用 `AURI_FUZZY_BENCH_N`（默认 12）调节；快照路径用 `AURI_BENCH_SNAPSHOT`。
# - 无产物时 4 个基准各自打印 `SKIP` 并退出（退出码仍为 0，便于无产物环境跑门禁）。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACT_ROOT="${1:-${AURI_LEXICON_ROOT:-}}"
if [ -z "${ARTIFACT_ROOT}" ]; then
  echo "用法: bash scripts/bench-fuzzy-long.sh <产物根>   （或设置 AURI_LEXICON_ROOT）" >&2
  exit 2
fi
if [ ! -e "${ARTIFACT_ROOT}" ]; then
  echo "产物根不存在: ${ARTIFACT_ROOT}" >&2
  exit 2
fi

export AURI_LEXICON_ROOT="${ARTIFACT_ROOT}"
cd "${ROOT}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${DEB_HOST_MULTIARCH:-$(uname -m)-linux-gnu}}"
export CARGO_HOME="${CARGO_HOME:-$PWD/target/cargo-home}"

start=$(date +%s)
echo "== WI-26 基准（产物=${ARTIFACT_ROOT}，样本/档=${AURI_FUZZY_BENCH_N:-12}）=="
cargo test --release -p auri-decoder --test fuzzy_long_bench \
  -- --ignored --test-threads=1 --nocapture
rc=$?

echo
if [ -n "${AURI_BENCH_SNAPSHOT:-}" ] && [ -f "${AURI_BENCH_SNAPSHOT}" ]; then
  echo "快照：${AURI_BENCH_SNAPSHOT}"
fi
if [ "${rc}" -eq 0 ]; then
  echo "BENCH GREEN（用时 $(( $(date +%s) - start ))s；阈值待人类裁决，见上方实测表）"
else
  echo "BENCH FAILED（用时 $(( $(date +%s) - start ))s）" >&2
fi
exit "${rc}"
