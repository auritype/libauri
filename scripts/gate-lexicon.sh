#!/usr/bin/env bash
# 词库发布门禁（AURILEX 单段，产物侧）
#
# 覆盖：发布校验 + 全量行审计 → 体积预算 → 行为回归（conformance / C ABI）→
#       交互基准（延迟/分配，须串行）→ 全模糊长串/对抗集/熔断/产出率（WI-26，须串行）
#       → 短按键 character 基线（p50≤0.43/p95≤0.90，3 轮 2 过）→ 冷启动 RSS
#       → workspace 门禁。
# 体积预算默认：段 ≤128MiB、索引（R1）≤48MiB；可用 SEGMENT_BUDGET_MB / INDEX_BUDGET_MB 覆盖。
# 冷启动 RSS：anon≤2MiB / Rss≤10MiB（AURI_COLD_RSS_*_MAX_MB）；见 scripts/gate-v8-cold-rss.sh。
#
# 用法：
#   bash scripts/gate-lexicon.sh [/path/to/lexicon-root]
#   AURI_LEXICON_ROOT=/path/to/lexicon-root bash scripts/gate-lexicon.sh
# 产物根形态：`<root>/pinyin/{manifest.json, segments/}`。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACT_ROOT="${1:-${AURI_LEXICON_ROOT:-}}"
if [ -z "${ARTIFACT_ROOT}" ]; then
  echo "用法: bash scripts/gate-lexicon.sh <产物根>   （或设置 AURI_LEXICON_ROOT）" >&2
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
MULTIARCH="${DEB_HOST_MULTIARCH:-$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || echo "$(uname -m)-linux-gnu")}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/${MULTIARCH}}"
export CARGO_HOME="${CARGO_HOME:-${HOME}/.cargo}"

start=$(date +%s)
failed=0
step() { echo; echo "== [$1] $2 =="; }
ok()   { echo "   ✅ $1"; }
bad()  { echo "   ❌ $1"; failed=1; }
# 运行并断言输出含某标记（用于把"测试通过"与"断言真跑到了"区分开）
expect_marker() { # <标记> <命令...>
  local marker="$1"; shift
  local out; out="$("$@" 2>&1)"
  if grep -qF -- "${marker}" <<<"${out}"; then ok "$marker"; else bad "缺少标记：${marker}"; echo "${out}" | tail -20; fi
}

step 1/8 "发布校验 + 全量行审计（SHA-256 / 码序 / 读音码元 / 异读）"
expect_marker "AUDIT OK" cargo run --release -p auri-lexical --example audit_lexicon -- "${ARTIFACT_ROOT}"
if [ -f "${ARTIFACT_ROOT}/wubi86/manifest.json" ] || [ -f "${ARTIFACT_ROOT}/wubi98/manifest.json" ]; then
  expect_marker "AUDIT OK" cargo run --release -p auri-lexical --example audit_table -- \
    "${ARTIFACT_ROOT}/wubi86" "${ARTIFACT_ROOT}/wubi98"
fi

step 2/8 "体积预算：段 ≤${SEGMENT_BUDGET_MB:-128}MiB / 索引 ≤${INDEX_BUDGET_MB:-48}MiB"
release="${ARTIFACT_ROOT}/pinyin"
seg_rel=$(sed -n 's/.*"path": *"\([^"]*\)".*/\1/p' "${release}/manifest.json" | head -n1)
report="$(cargo run --release -q -p auri-static-store --example v8_release -- inspect --segment "${release}/${seg_rel}" 2>&1)"
file_b=$(awk '$1 == "file_size" { print $2 }' <<<"${report}")
index_b=$(awk '$1 == "index_size" { print $3 }' <<<"${report}")
if [ -n "${file_b}" ] && [ -n "${index_b}" ] \
   && [ "${file_b}" -le $(( ${SEGMENT_BUDGET_MB:-128} * 1048576 )) ] \
   && [ "${index_b}" -le $(( ${INDEX_BUDGET_MB:-48} * 1048576 )) ]; then
  ok "segment=${file_b}B index=${index_b}B"
else
  bad "体积超预算或无法读取：segment=${file_b:-?}B index=${index_b:-?}B"
  echo "${report}" | tail -12
fi

step 3/8 "行为回归：conformance（真词库）+ C ABI 全量"
expect_marker "test result: ok" cargo test --release -p auri-decoder --test conformance_runner
expect_marker "test result: ok" cargo test --release -p auri --no-fail-fast

step 4/8 "交互基准：延迟/分配预算（**必须串行**，并行会因负载抖动产生假失败）"
# 短按键 character 基线单独放到步骤 6（3 轮 2 过），这里跳过单轮版本，避免负载抖动误判。
expect_marker "test result: ok" cargo test --release -p auri-decoder -- --ignored --test-threads=1   --skip short_key_character_latency_aligned

step 5/8 "WI-26 基准：全模糊长串 P99 / 对抗集 / 熔断降级 / 长句产出率快照（须串行）"
expect_marker "test result: ok" cargo test --release -p auri-decoder --test fuzzy_long_bench -- --ignored --test-threads=1

step 6/8 "短按键 character 基线（p50≤0.43ms / p95≤0.90ms，3 轮 2 过）"
if bash "${ROOT}/scripts/bench-short-key.sh" "${ARTIFACT_ROOT}"; then
  ok "SHORT-KEY GREEN"
else
  bad "短按键 character 基线未达标"
fi

step 7/8 "冷启动 RSS（anon≤2MiB / Rss≤10MiB，生产 DictHandle 打开路径）"
if bash "${ROOT}/scripts/gate-v8-cold-rss.sh" "${ARTIFACT_ROOT}"; then
  ok "COLD RSS OK"
else
  bad "冷启动 RSS 超预算"
fi

step 8/8 "workspace 门禁（跳过既有 release-only 失败用例）"
# `test_unsorted_panics_in_debug` 依赖 debug_assert，release 下必然失败（既有、非本计划引入）
expect_marker "test result: ok" cargo test --release --workspace --no-fail-fast -- \
  --skip test_unsorted_panics_in_debug

echo
if [ "${failed}" -eq 0 ]; then
  echo "GATE GREEN（产物=${ARTIFACT_ROOT}，用时 $(( $(date +%s) - start ))s）"
else
  echo "GATE FAILED（产物=${ARTIFACT_ROOT}，用时 $(( $(date +%s) - start ))s）" >&2
fi
exit "${failed}"
