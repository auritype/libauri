#!/usr/bin/env bash
# 信道代价矩阵门禁：校准资产必须通过 holdout（含 margin>0 分数域约束）。
#
# 用法：
#   bash scripts/gate-channel-cost.sh
#
# 退出码：0 通过；非 0 拒收（勿提交/勿打包未过 holdout 的 channel-cost-v1.txt）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LIBAURI_SRC="${ROOT}"
ASSET="${AURI_CHANNEL_COST:-${ROOT}/data/models/channel-cost-v1.txt}"
HOLDOUT="${LIBAURI_SRC}/crates/decoder/tests/fixtures/channel-cost-v1.holdout.tsv"
export AURI_CHANNEL_COST="${ASSET}"

if [[ ! -f "${ASSET}" ]]; then
  echo "缺少校准资产: ${ASSET}" >&2
  exit 1
fi
if [[ ! -f "${HOLDOUT}" ]]; then
  echo "缺少 holdout: ${HOLDOUT}" >&2
  exit 1
fi

cd "${LIBAURI_SRC}"
echo "== channel-cost holdout (bundled asset) =="
cargo test -p auri-decoder --lib \
  channel_holdout::tests::bundled_asset_passes_holdout \
  -- --nocapture

echo "== channel-cost fuzzy-off order invariant =="
cargo test -p auri-decoder --lib \
  channel_holdout::tests::fuzzy_off_channel_matrix_does_not_reorder_exact \
  -- --nocapture

echo "== channel-cost asset ↔ PhoneticCostMatrix::default =="
cargo test -p auri-decoder --lib \
  channel::tests::load_repo_channel_cost_v1 \
  -- --nocapture

# 真实词库分数域（可选；CI 无语料时跳过。AURI_REQUIRE_LEXICON=1 时缺词库即拒收，
# 供 lexicon-gate 工作流证明本段真跑过，避免静默 SKIP 还报 OK 的假绿。）
if [[ -n "${AURI_LEXICON_ROOT:-}" && -d "${AURI_LEXICON_ROOT}" ]]; then
  echo "== channel-cost real-lexicon score domain =="
  # 过滤器匹配：*_calibrated_asset + loads_channel_cost_path + Exact 全覆盖进结果集
  cargo test -p auri-decoder --test channel_exact_anchor \
    calibrated_asset \
    -- --nocapture --test-threads=1
  cargo test -p auri-decoder --test channel_exact_anchor \
    loads_channel_cost_path \
    -- --nocapture --test-threads=1
  cargo test -p auri-decoder --test channel_exact_anchor \
    exact_full_coverage_present \
    -- --nocapture --test-threads=1
  cargo test -p auri-decoder --test channel_exact_anchor \
    fuzzy_off_slot0 \
    -- --nocapture --test-threads=1
elif [[ "${AURI_REQUIRE_LEXICON:-0}" == "1" ]]; then
  echo "== channel-cost real-lexicon: FAIL (AURI_REQUIRE_LEXICON=1 but AURI_LEXICON_ROOT unset/invalid) ==" >&2
  exit 1
else
  echo "== channel-cost real-lexicon: SKIP (set AURI_LEXICON_ROOT) =="
fi

echo "gate-channel-cost: OK"
