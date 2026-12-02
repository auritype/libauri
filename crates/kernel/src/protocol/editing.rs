//! 三级编辑路径协议（§4.5 L7）：EditPathTier · EditDispatch · Markov Horizon
//!
//! 编辑重解码（第十五论 L7：保留增量解码，废弃坐标换算体系）：
//! ```text
//! Edit Operation（Insert / Delete / CommitClause）
//!   ├── Tier 1：Short / Medium Composition（≤ 15 音节，阈值以实测 P50 < 100µs 为准——G18.2）
//!   │     → 全量 Scratch Arena Viterbi Re-decode（无 bookkeeping）
//!   ├── Tier 2：Topology Stable（K2 检查：音节切分总数与边界不变）
//!   │     → 局部失效 + Markov Horizon Invalidation [EditStart−(N−1), EditEnd+(N−1)]
//!   └── Tier 3：Topology Changed（音节裂变/聚变，如 xian ↔ xi'an）
//!         → 全量重切分（re-segment）→ 全量或保守解码（以 decoder state anchor 重新锚定）
//! ```
//! - **K2 Topology Check 回归默认流程**：作为 Tier 2 / Tier 3 的**路径分派器**（一次拓扑比较，
//!   O(编辑点局部)），不是可选优化的前置验证器。
//! - **废弃「旧音节 index ↔ 新音节 index」映射**：坐标复杂度收敛到 re-segment → decoder
//!   state anchors（LM history 边界）一处。
//! - **G18 前置**：Tier 2 缝合须轻量边界检查（G18.3，默认）/ 严格证书（G18.1 语义锚）；
//!   Invalid / Unknown → 平滑升级 Tier 3 全量重切分。

use serde::{Deserialize, Serialize};

/// 三级编辑路径（L7）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EditPathTier {
    /// 全量 Scratch Arena Viterbi Re-decode（≤15 音节，无 bookkeeping）
    Tier1FullRedecode,
    /// 拓扑稳定 → 局部失效 + Markov Horizon Invalidation（持证缝合，G18）
    Tier2MarkovHorizon,
    /// 拓扑突变 → 全量重切分（re-segment，decoder state anchor 重新锚定）
    Tier3Resegment,
}

/// EditDispatch（L7 + K2）—— K2 Topology Check 为路径分派器
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditDispatch {
    /// 音节切分总数（K2 检查维度 1）
    pub syllable_count: usize,
    /// 音节切分边界是否不变（K2 检查维度 2；裂变/聚变 → false）
    pub topology_stable: bool,
    /// Tier 1 音节上界（默认 15，阈值以实测 P50 < 100µs 为准——G18.2）
    pub tier1_max_syllables: usize,
}

impl Default for EditDispatch {
    fn default() -> Self {
        Self {
            syllable_count: 0,
            topology_stable: true,
            tier1_max_syllables: 15,
        }
    }
}

impl EditDispatch {
    pub const fn new(syllable_count: usize, topology_stable: bool) -> Self {
        Self {
            syllable_count,
            topology_stable,
            tier1_max_syllables: 15,
        }
    }

    /// K2 路径分派：≤15 音节 → Tier 1；拓扑稳定 → Tier 2；拓扑突变 → Tier 3
    pub fn dispatch(&self) -> EditPathTier {
        if self.syllable_count <= self.tier1_max_syllables {
            EditPathTier::Tier1FullRedecode
        } else if self.topology_stable {
            EditPathTier::Tier2MarkovHorizon
        } else {
            EditPathTier::Tier3Resegment
        }
    }

    /// G18：Tier 2 缝合证书判定——Invalid / Unknown → 平滑升级 Tier 3
    pub fn resolve_tier2(&self, certificate_valid: bool) -> EditPathTier {
        match self.dispatch() {
            EditPathTier::Tier2MarkovHorizon if !certificate_valid => EditPathTier::Tier3Resegment,
            t => t,
        }
    }

    /// Markov Horizon Invalidation 区间 `[EditStart−(N−1), EditEnd+(N−1)]`（N = 马尔可夫阶）
    pub fn markov_horizon(edit_start: usize, edit_end: usize, order_n: usize) -> (usize, usize) {
        let start = edit_start.saturating_sub(order_n.saturating_sub(1));
        let end = edit_end.saturating_add(order_n.saturating_sub(1));
        (start, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l7_k2_dispatch_three_tiers() {
        // ≤15 音节 → Tier 1 全量
        assert_eq!(
            EditDispatch::new(8, true).dispatch(),
            EditPathTier::Tier1FullRedecode
        );
        // >15 音节 + 拓扑稳定 → Tier 2（持证缝合）
        assert_eq!(
            EditDispatch::new(20, true).dispatch(),
            EditPathTier::Tier2MarkovHorizon
        );
        // >15 音节 + 拓扑突变（xian ↔ xi'an）→ Tier 3 全量重切分
        assert_eq!(
            EditDispatch::new(20, false).dispatch(),
            EditPathTier::Tier3Resegment
        );
    }

    #[test]
    fn l7_tier2_certificate_escalates_to_tier3() {
        // 证书 Invalid → 平滑升级 Tier 3（全量重切分，正确性保障）
        assert_eq!(
            EditDispatch::new(20, true).resolve_tier2(false),
            EditPathTier::Tier3Resegment
        );
        // 证书 Valid → 保留 Tier 2（持证缝合）
        assert_eq!(
            EditDispatch::new(20, true).resolve_tier2(true),
            EditPathTier::Tier2MarkovHorizon
        );
    }

    #[test]
    fn l7_markov_horizon_invalidation_interval() {
        // 4-gram（N=4）：[EditStart−(N−1), EditEnd+(N−1)]
        assert_eq!(EditDispatch::markov_horizon(5, 6, 4), (2, 9));
        // 边界饱和（不 underflow）
        assert_eq!(EditDispatch::markov_horizon(0, 1, 4), (0, 4));
    }
}
