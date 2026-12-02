//! Stage C ScoreFusion — memory 分量（架构归属：ranking）
//!
//! 纯函数实现位于 `kernel::protocol::score_fusion`（避免 ranking → kernel → ranking
//! 依赖环）。本模块再导出，作为 crate-map 上 ScoreFusion 的公开入口。
//!
//! 契约：
//! - 消费 `MemoryScoreView` + `λ_mem`，**不**依赖 `auri-memory` 具体类型；
//! - Dense 仅 boost，永不贡献候选；
//! - `λ_mem == 0` 或空视图 → bit-identical。

pub use kernel::protocol::score_fusion::{
    fuse_memory, score_mem_parts, MemoryFusionParams, MemoryScoreParts, MemoryScoreView,
    MEMORY_ALPHA_SPECULATIVE, MEMORY_BETA_DENSE, MEMORY_SCORE_TOP_K,
};

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::foundation::candidate::{Candidate, CandidateSource};
    use kernel::protocol::candidate::hash_surface;

    fn cand(text: &str, w: f32) -> Candidate {
        Candidate::new(text, w, CandidateSource::Viterbi, 1)
    }

    #[test]
    fn ranking_reexport_fuse_reorders_on_memory() {
        let cands = vec![cand("甲", 1.0), cand("乙", 0.99)];
        let mut view = MemoryScoreView::default();
        view.observed.insert(hash_surface("乙") as u32, 8.0);
        let out = fuse_memory(cands, &view, 0.15, MemoryFusionParams::default());
        assert_eq!(out[0].text, "乙");
    }

    #[test]
    fn speculative_contributes_with_alpha() {
        let cands = vec![cand("甲", 1.0), cand("乙", 1.0)];
        let mut view = MemoryScoreView::default();
        view.speculative.insert(hash_surface("乙") as u32, 1.0);
        let out = fuse_memory(cands, &view, 1.0, MemoryFusionParams::default());
        assert_eq!(out[0].text, "乙");
        assert!((out[0].weight - 1.0 - MEMORY_ALPHA_SPECULATIVE).abs() < 1e-5);
    }
}
