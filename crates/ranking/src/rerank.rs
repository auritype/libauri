//! P3-C §6.3：Neural Reranker 64→16→8 两段精排纯管线
//!
//! - Stage 0: 本地 N-gram+Memory 候选池（≤64，来自同步解码）
//! - Stage 1: `select_stage_1` —— 按本地分取 top-N（`NeuralPolicy.max_candidates`，默认 16）
//! - Stage 2: `rerank_stage_2` —— 神经重排输出截取 top-M（默认 8；NeuralTokenContract 输出上界）
//!
//! 纯函数（无 IO / 无引擎依赖）—— 决策与编排逻辑可独立单测；protocol-preserving。
//! `NeuralMode::Disabled` → `should_run_neural` = false（关停 → 退化 N-gram+Memory，P3 Gate）。

use kernel::protocol::plan::{NeuralMode, NeuralPolicy};

/// 神经重排输出上界（NeuralTokenContract Stage-2 最终输出数；64→16→8 的 8）
pub const NEURAL_OUTPUT_TOP_N: usize = 8;

/// Stage-0 本地候选池上界（协议收编；runtime Scheduler 依赖）
pub use kernel::protocol::stage::NEURAL_POOL_TOP_N;

/// 是否运行神经重排（§6.3 NeuralMode；Disabled = 关停 → 退化 N-gram+Memory）
pub fn should_run_neural(policy: NeuralPolicy) -> bool {
    policy.mode != NeuralMode::Disabled
}

/// Stage-1 精选：本地候选池（≤64）→ 按本地分降序取 top-N（`NeuralPolicy.max_candidates`，默认 16）
///
/// 纯排序 + 截断：不改变输入所有权、不引入随机性；同分保持原序（稳定排序）。
pub fn select_stage_1(pool: &[(String, f32)], max_candidates: usize) -> Vec<(String, f32)> {
    let mut sorted: Vec<(String, f32)> = pool.to_vec();
    sorted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    sorted.truncate(max_candidates.max(1));
    sorted
}

/// Stage-2 截取：神经重排输出 → 取 top-N（默认 8）
///
/// `RefinementMode::RefinementOnly`：仅重排（不替换 Slot 0；Slot 0 解锁走 G7/G9）——
/// 神经阶段不改变 Slot 0 归属，只调整 Slot 1+ 顺序。
pub fn rerank_stage_2(neural: Vec<(String, f32)>, top_n: usize) -> Vec<(String, f32)> {
    let mut ranked = neural;
    ranked.truncate(top_n.max(1));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::protocol::plan::{NeuralMode, NeuralPolicy};

    fn pool(n: usize) -> Vec<(String, f32)> {
        (0..n)
            .map(|i| (format!("w{}", i), (n - i) as f32))
            .collect()
    }

    #[test]
    fn disabled_degrades() {
        // P3 Gate：Disabled → 不运行神经重排（退化 N-gram+Memory）
        assert!(
            !should_run_neural(NeuralPolicy::default()),
            "默认 Disabled 关停"
        );
        let p = NeuralPolicy {
            mode: NeuralMode::Opportunistic,
            ..NeuralPolicy::default()
        };
        assert!(should_run_neural(p), "Opportunistic 运行神经重排");
    }

    #[test]
    fn stage1_64_to_16() {
        // 64→16：本地池按分取 top-16，保持降序
        let p = pool(64);
        let s = select_stage_1(&p, 16);
        assert_eq!(s.len(), 16, "Stage-1 取 top-16");
        assert_eq!(s[0].0, "w0", "最高分居首");
        assert_eq!(s[15].0, "w15");
        for w in s.windows(2) {
            assert!(w[0].1 >= w[1].1, "保持本地分降序");
        }
    }

    #[test]
    fn stage1_respects_max_candidates() {
        // max_candidates 可配（NeuralPolicy.max_candidates 读取）
        let p = pool(64);
        assert_eq!(select_stage_1(&p, 8).len(), 8);
        assert_eq!(select_stage_1(&p, 32).len(), 32);
        // 池小于 N → 全量
        assert_eq!(select_stage_1(&p, 128).len(), 64);
    }

    #[test]
    fn stage2_truncate_to_8() {
        // 16→8：神经重排输出截取 top-8（NEURAL_OUTPUT_TOP_N）
        let ranked: Vec<(String, f32)> = (0..16)
            .map(|i| (format!("r{}", i), 1.0 / (i as f32 + 1.0)))
            .collect();
        let out = rerank_stage_2(ranked, NEURAL_OUTPUT_TOP_N);
        assert_eq!(out.len(), NEURAL_OUTPUT_TOP_N);
        assert_eq!(out[0].0, "r0", "神经输出首项保留");
        assert_eq!(out[7].0, "r7");
    }

    #[test]
    fn stage2_empty_or_small() {
        assert!(rerank_stage_2(vec![], NEURAL_OUTPUT_TOP_N).is_empty());
        let small = vec![("a".to_string(), 1.0), ("b".to_string(), 0.5)];
        assert_eq!(
            rerank_stage_2(small, NEURAL_OUTPUT_TOP_N).len(),
            2,
            "不足 8 全量保留"
        );
    }
}
