//! Stage C ScoreFusion — memory 分量（纯函数，无锁 / 无 I/O）
//!
//! 权威：`docs/architecture/inference-ranking.md` §分数融合 / 自适应记忆。
//! Decoder 只产出 `base_lm`；本模块在 BaseProjectionApply 之前叠加 `λ_mem·Score_mem`。
//! Dense 仅 boost，永不贡献候选。

use std::collections::HashMap;

use crate::foundation::candidate::Candidate;
use crate::protocol::candidate::hash_surface;

/// 默认同步记忆 top-K（有界；避免全表扫描进热路径）
pub const MEMORY_SCORE_TOP_K: usize = 64;

/// SpeculativeEvidence 相对权重 α
pub const MEMORY_ALPHA_SPECULATIVE: f32 = 0.3;

/// Dense boost 相对权重 β（仅 boost）
pub const MEMORY_BETA_DENSE: f32 = 0.25;

/// 事件作用域记忆打分视图（Scheduler 拉一次后交给纯融合）
#[derive(Debug, Clone, Default)]
pub struct MemoryScoreView {
    /// word_id → observed effective_score
    pub observed: HashMap<u32, f32>,
    /// word_id → speculative confidence（TTL 内最高）
    pub speculative: HashMap<u32, f32>,
    /// word_id → dense cosine boost（预计算；缺省 0）
    pub dense: HashMap<u32, f32>,
    /// Dense 库非空时为 true
    pub dense_ready: bool,
}

impl MemoryScoreView {
    pub fn is_empty(&self) -> bool {
        self.observed.is_empty() && self.speculative.is_empty() && self.dense.is_empty()
    }
}

/// 记忆融合可调参数（非协议语义）
#[derive(Debug, Clone, Copy)]
pub struct MemoryFusionParams {
    pub alpha_speculative: f32,
    pub beta_dense: f32,
}

impl Default for MemoryFusionParams {
    fn default() -> Self {
        Self {
            alpha_speculative: MEMORY_ALPHA_SPECULATIVE,
            beta_dense: MEMORY_BETA_DENSE,
        }
    }
}

/// 单候选记忆分量（可观测）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryScoreParts {
    pub observed_norm: f32,
    pub speculative: f32,
    pub dense: f32,
}

impl MemoryScoreParts {
    pub fn total(&self, params: &MemoryFusionParams) -> f32 {
        self.observed_norm
            + params.alpha_speculative * self.speculative
            + params.beta_dense * self.dense
    }
}

/// 计算 `Score_mem` 分项（不做 λ 缩放）
pub fn score_mem_parts(word_id: u32, view: &MemoryScoreView) -> MemoryScoreParts {
    let max_obs = view
        .observed
        .values()
        .copied()
        .fold(0.0_f32, f32::max)
        .max(1e-6);
    let observed = view.observed.get(&word_id).copied().unwrap_or(0.0);
    let observed_norm = (observed / max_obs).clamp(0.0, 1.0);
    let speculative = view
        .speculative
        .get(&word_id)
        .copied()
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let dense = if view.dense_ready {
        view.dense.get(&word_id).copied().unwrap_or(0.0).max(0.0)
    } else {
        0.0
    };
    MemoryScoreParts {
        observed_norm,
        speculative,
        dense,
    }
}

/// 增强投影的线性融合。槽 0 保持本地首选。后排只在已有候选上加
/// `λ_neural · Score_neural`；没有神经分的候选这一项为 0，不新增表面。
///
/// `lambda_neural == 0` 或没有神经分 → 后排与本地序一致。
pub fn fuse_enhancement_tail(
    local: &[(String, f32)],
    neural: &[(String, f32)],
    lambda_neural: f32,
) -> Vec<String> {
    let Some((_, _)) = local.first() else {
        return Vec::new();
    };
    let rest = &local[1..];
    if lambda_neural == 0.0 || neural.is_empty() || rest.is_empty() {
        return rest.iter().map(|(text, _)| text.clone()).collect();
    }
    let mut scored: Vec<(usize, f32, &str)> = rest
        .iter()
        .enumerate()
        .map(|(index, (text, local_weight))| {
            let neural_score = neural
                .iter()
                .find(|(surface, _)| surface == text)
                .map(|(_, score)| *score);
            let fused = local_weight
                + neural_score
                    .map(|score| lambda_neural * score)
                    .unwrap_or(0.0);
            (index, fused, text.as_str())
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    scored
        .into_iter()
        .map(|(_, _, text)| text.to_string())
        .collect()
}

/// 纯记忆融合：`weight' = weight + λ_mem · Score_mem`，再按权重降序稳定重排。
///
/// `lambda_mem == 0` 或 `view` 全空 → 原样返回（bit-identical 序与权重）。
pub fn fuse_memory(
    mut candidates: Vec<Candidate>,
    view: &MemoryScoreView,
    lambda_mem: f64,
    params: MemoryFusionParams,
) -> Vec<Candidate> {
    if lambda_mem == 0.0 || view.is_empty() || candidates.is_empty() {
        return candidates;
    }
    let lambda = lambda_mem as f32;
    for c in &mut candidates {
        let word_id = hash_surface(&c.text) as u32;
        let score_mem = score_mem_parts(word_id, view).total(&params);
        if score_mem != 0.0 {
            c.weight += lambda * score_mem;
        }
    }
    // 稳定重排：权重降序，相等时保持相对序
    let mut indexed: Vec<(usize, Candidate)> = candidates.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| {
        b.1.weight
            .partial_cmp(&a.1.weight)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    indexed.into_iter().map(|(_, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::CandidateSource;

    fn cand(text: &str, w: f32) -> Candidate {
        Candidate::new(text, w, CandidateSource::Viterbi, 1)
    }

    #[test]
    fn lambda_zero_is_bit_identical() {
        let cands = vec![cand("你", 1.0), cand("尼", 0.9)];
        let mut view = MemoryScoreView::default();
        view.observed.insert(hash_surface("尼") as u32, 10.0);
        let out = fuse_memory(cands.clone(), &view, 0.0, MemoryFusionParams::default());
        assert_eq!(out, cands);
    }

    #[test]
    fn empty_view_is_bit_identical() {
        let cands = vec![cand("你", 1.0), cand("尼", 0.9)];
        let out = fuse_memory(
            cands.clone(),
            &MemoryScoreView::default(),
            0.15,
            MemoryFusionParams::default(),
        );
        assert_eq!(out, cands);
    }

    #[test]
    fn observed_boost_can_reorder() {
        let cands = vec![cand("你", 1.0), cand("尼", 0.95)];
        let mut view = MemoryScoreView::default();
        view.observed.insert(hash_surface("尼") as u32, 10.0);
        let out = fuse_memory(cands, &view, 0.15, MemoryFusionParams::default());
        assert_eq!(out[0].text, "尼", "高记忆分应升序");
        assert!(out[0].weight > out[1].weight);
    }

    #[test]
    fn enhancement_fusion_keeps_slot0_and_drops_unknown_surfaces() {
        let local = vec![
            ("你".to_string(), 1.0),
            ("尼".to_string(), 0.9),
            ("泥".to_string(), 0.4),
        ];
        let neural = vec![("泥".to_string(), 0.95), ("幽灵".to_string(), 1.0)];
        let tail = fuse_enhancement_tail(&local, &neural, 1.0);
        assert_eq!(tail, vec!["泥".to_string(), "尼".to_string()]);
        assert!(!tail.iter().any(|text| text == "幽灵"));
    }

    #[test]
    fn enhancement_fusion_zero_lambda_keeps_local_order() {
        let local = vec![
            ("你".to_string(), 1.0),
            ("尼".to_string(), 0.9),
            ("泥".to_string(), 0.4),
        ];
        let neural = vec![("泥".to_string(), 0.95)];
        let tail = fuse_enhancement_tail(&local, &neural, 0.0);
        assert_eq!(tail, vec!["尼".to_string(), "泥".to_string()]);
    }

    #[test]
    fn enhancement_fusion_missing_neural_score_adds_nothing() {
        let local = vec![
            ("你".to_string(), 1.0),
            ("尼".to_string(), 0.9),
            ("泥".to_string(), 0.4),
        ];
        let neural = vec![("泥".to_string(), 0.2)];
        let tail = fuse_enhancement_tail(&local, &neural, 1.0);
        assert_eq!(tail[0], "尼", "没有神经分的候选只保留本地分");
    }

    #[test]
    fn dense_never_adds_candidates() {
        let cands = vec![cand("你", 1.0)];
        let mut view = MemoryScoreView::default();
        view.dense_ready = true;
        view.dense.insert(hash_surface("幽灵") as u32, 1.0);
        let out = fuse_memory(cands.clone(), &view, 0.15, MemoryFusionParams::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "你");
    }
}
