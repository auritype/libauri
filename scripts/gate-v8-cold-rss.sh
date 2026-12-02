#!/usr/bin/env bash
# V8 生产词库冷启动 RSS 门禁（替代已删的 v7 A2 / rss_v63）。
#
# 口径：DictHandle::open_uncached（mmap + RankHot WILLNEED）+ 首查询 prefix=n；
#       /proc/self/smaps_rollup 的 Anonymous / Rss 增量。
# 默认预算：anon ≤ 2 MiB，Rss ≤ 10 MiB（可用 AURI_COLD_RSS_*_MAX_MB 覆盖）。
#
# 用法：
#   bash scripts/gate-v8-cold-rss.sh [/path/to/lexicon-root]
#   AURI_LEXICON_ROOT=runtime/data/lexicons bash scripts/gate-v8-cold-rss.sh
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACT_ROOT="${1:-${AURI_LEXICON_ROOT:-}}"
if [ -z "${ARTIFACT_ROOT}" ]; then
  echo "用法: bash scripts/gate-v8-cold-rss.sh <产物根>   （或设置 AURI_LEXICON_ROOT）" >&2
  exit 2
fi
ARTIFACT_ROOT="$(cd "$(dirname "${ARTIFACT_ROOT}")" && pwd)/$(basename "${ARTIFACT_ROOT}")"
export AURI_LEXICON_ROOT="${ARTIFACT_ROOT}"
cd "${ROOT}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${DEB_HOST_MULTIARCH:-$(uname -m)-linux-gnu}}"
export CARGO_HOME="${CARGO_HOME:-$PWD/target/cargo-home}"

echo "== V8 cold RSS（产物=${ARTIFACT_ROOT}）=="
cargo run --release -q -p auri-lexical --example v8_prod_cold_rss -- "${ARTIFACT_ROOT}"
