//! P4-E §6.8：Generative Dual-Path 运行时接线 —— generativity_penalty 校准锚点 +
//! SyntheticDraft 骨架（Tiny AR 采样器为 P4-F Speculative 升级，当前以输入文本构造）
//!
//! - **G16.5 边界校准似然比**：`generative_boost = clamp(Score_AR/L^α − Score_LM_Normalized, [−2.0, +3.0])`
//!   （逐字对数先验等价尺度；废除切片 Softmax；文档 §6.8）。
//! - **G16.6 词法命中非负律**：词典命中未获神经增益 = 0——`clamp(max(0, …), [0, +3])`，对称下界废止。
//! - **synthetic_score**：生成候选 = `log_prior(词典外先验) + LM 序列分 − |generativity_penalty|`
//!   （奥卡姆先验：词典内已有合理解释优先；先验折价路径，G16.3 语义）。
//! - protocol-preserving：纯函数 + 运行时策略（penalty 默认值非协议语义）；默认关停不改变既有行为。

use kernel::protocol::epoch::{CompositionRevision, CoreEpoch, IntentToken};
use kernel::protocol::generative::SyntheticDraft;

/// G16.3 先验折价路径（协议收编；runtime 依赖）
pub use kernel::protocol::generative::{synthetic_score, GENERATIVITY_PENALTY_DEFAULT};

/// G16.5 对称钳制界
const G16_5_LOWER: f32 = -2.0;
const G16_5_UPPER: f32 = 3.0;

/// G16.5/G16.6 生成性增益（边界校准似然比）—— 校准锚点。
///
/// - 词典命中（lexical_hit=true）：G16.6 非负律 `clamp(max(0, Score_AR/L^α − Score_LM), [0, +3])`
///   （未获神经增益 = 0，对称下界废止）；
/// - 纯 Synthetic（lexical_hit=false）：G16.5 对称 `clamp(Score_AR/L^α − Score_LM, [−2, +3])`。
pub fn generative_boost(score_ar: f32, score_lm: f32, lexical_hit: bool) -> f32 {
    let residual = score_ar - score_lm;
    if lexical_hit {
        residual.max(0.0).clamp(0.0, G16_5_UPPER)
    } else {
        residual.clamp(G16_5_LOWER, G16_5_UPPER)
    }
}

/// 本地 1–4 token 草稿。空路径不返回草稿。4–8 token 并行生成不在这里做。
pub struct SyntheticGenerator;

impl SyntheticGenerator {
    /// 只有带得上音节路径的表面才成稿。空路径、并拢/裂开、超时和超长都是 `None`。
    pub fn draft_from_text(
        text: &str,
        _log_prior: f32,
        root_raw: &str,
        extension_raw: &str,
        lexical_hit: bool,
        score_ar: f32,
        score_lm: f32,
        timed_out: bool,
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
    ) -> Option<SyntheticDraft> {
        match kernel::protocol::generative::prepare_local_draft(
            text,
            root_raw,
            extension_raw,
            lexical_hit,
            score_ar,
            score_lm,
            timed_out,
            intent,
            revision,
            core_epoch,
        ) {
            kernel::protocol::generative::LocalDraftFate::Admit(draft) => Some(draft),
            kernel::protocol::generative::LocalDraftFate::Dropped
            | kernel::protocol::generative::LocalDraftFate::Discarded => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g16_5_boost_symmetric_for_synthetic() {
        // 纯 Synthetic：G16.5 对称钳制 [−2, +3]
        assert_eq!(generative_boost(1.0, 0.5, false), 0.5);
        assert_eq!(generative_boost(5.0, 0.0, false), 3.0, "上界 +3 钳制");
        assert_eq!(generative_boost(0.0, 3.0, false), -2.0, "下界 −2 钳制");
    }

    #[test]
    fn g16_6_lexical_hit_non_negative() {
        // 词典命中：G16.6 非负律 [0, +3]——未获神经增益 = 0
        assert_eq!(generative_boost(0.5, 1.0, true), 0.0, "负残差归零");
        assert_eq!(generative_boost(2.0, 0.5, true), 1.5);
        assert_eq!(generative_boost(6.0, 0.0, true), 3.0, "上界 +3 钳制");
        assert_eq!(generative_boost(0.0, 0.0, true), 0.0);
    }

    #[test]
    fn synthetic_score_discounts_penalty() {
        // G16.3 先验折价：惩罚越大越不被优先；默认 0.3
        assert_eq!(
            synthetic_score(-2.0, 1.0, GENERATIVITY_PENALTY_DEFAULT),
            -1.3
        );
        assert_eq!(synthetic_score(-2.0, 1.0, 0.0), -1.0, "penalty=0 不折价");
        assert!(synthetic_score(-2.0, 1.0, 0.6) < synthetic_score(-2.0, 1.0, 0.3));
    }

    #[test]
    fn draft_from_text_builds_stage1_skeleton() {
        let d = SyntheticGenerator::draft_from_text(
            "好",
            -2.0,
            "ni",
            "hao",
            false,
            0.4,
            0.0,
            false,
            IntentToken(1),
            CompositionRevision(2),
            CoreEpoch(3),
        )
        .expect("带路径的 1 token 草稿");
        assert!(d.within_stage1_budget(), "≤4 token");
        assert!(!d.path_is_empty());
        assert!(SyntheticGenerator::draft_from_text(
            "好",
            -2.0,
            "ni",
            "",
            false,
            0.4,
            0.0,
            false,
            IntentToken(1),
            CompositionRevision(2),
            CoreEpoch(3),
        )
        .is_none());
        assert_eq!(d.realization, "好");
        assert_eq!(d.generativity_penalty, GENERATIVITY_PENALTY_DEFAULT);
        assert_eq!(d.intent, IntentToken(1));
        assert_eq!(d.revision, CompositionRevision(2));
        assert_eq!(d.core_epoch, CoreEpoch(3));
        match d.materialization_hint() {
            kernel::protocol::generative::MaterializationHint::Inline(n) => {
                assert_eq!(n, 3, "≤14B → Inline")
            }
            _ => panic!("≤14B 应 Inline"),
        }
        assert!(d.source().is_synthetic(), "G14 provenance=Synthetic");
    }
}
