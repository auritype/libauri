//! 执行计划协议（§6.3 / §4.2）：InferencePlan 族 + QueryPlan
//!
//! - **PolicyEvaluator** 融合「配置 × 能力 × 上下文」产出 `EffectivePolicySnapshot`。
//!   Scheduler 在该策略下收窄出 `InferencePlan`，不得重新打开策略禁止的能力。
//! - 策略优先级：Hard Config > Context Policy > User Memory > Neural > Base LM（§2.3）。
//! - `QueryPlan` 为 Stage A 输出（§4.2）：`mode · scheme · PinyinQuery(借用/SmallVec) ·
//!   correction_policy · candidate_limit · context`——不物化纠错假设字符串。
//!   本类型为单键 scratch（含借用，不持久化、不 serde）。

use serde::{Deserialize, Serialize};

use crate::protocol::epoch::{ConfigEpoch, ModelEpoch};
use crate::protocol::mode::{InputMode, InputScheme};
use crate::protocol::query::{CorrectionPolicy, PinyinQuery};

/// Lexical 数据源（G14 三族中的 Lexical 族；Synthetic ≠ LexicalSource 边界）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LexicalSource {
    Static,
    Delta,
    UserLexicon,
}

/// 解码器类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DecoderKind {
    BeamSearch,
    Viterbi,
}

/// 模型引用（N-gram / Neural 版本）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub name: String,
    pub model_epoch: ModelEpoch,
}

impl ModelRef {
    pub fn new(name: impl Into<String>, model_epoch: ModelEpoch) -> Self {
        Self {
            name: name.into(),
            model_epoch,
        }
    }
}

/// Neural policy values — canonical definitions live in `auri-protocol`.
pub use auri_protocol::{NeuralMode, NeuralPolicy, RefinementMode};

/// 云端语句推荐策略（ADR-0019：云端只出整句 TOP-1，不做词精排）。
///
/// 仅表达「隐私/策略/配置」前置闸是否放行；是否真正武装还要看音节数等
/// 触发谓词（ROW3 仲裁，Scheduler `arm_post_frame_enhancement`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CloudSentence {
    Disabled,
    Enabled { provider_id: u8 },
}

impl CloudSentence {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled { .. })
    }
}

/// InferencePlan（§6.3）—— 本键执行计划
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferencePlan {
    pub mode: InputMode,
    pub scheme: InputScheme,
    pub segmentation: bool,
    pub phonetic_fuzzy: bool,
    pub typo_correction: bool,
    /// [Static, Delta, UserLexicon]
    pub lexical_sources: Vec<LexicalSource>,
    pub decoder: DecoderKind,
    pub base_lm: Option<ModelRef>,
    pub neural_rerank: NeuralPolicy,
    pub cloud_sentence: CloudSentence,
    /// 默认 2000µs（Critical 部分）
    pub latency_budget_us: u32,
}

impl Default for InferencePlan {
    fn default() -> Self {
        Self {
            mode: InputMode::Native,
            scheme: InputScheme::FullPinyin,
            segmentation: true,
            phonetic_fuzzy: false,
            typo_correction: false,
            lexical_sources: vec![
                LexicalSource::Static,
                LexicalSource::Delta,
                LexicalSource::UserLexicon,
            ],
            decoder: DecoderKind::BeamSearch,
            base_lm: None,
            neural_rerank: NeuralPolicy::default(),
            cloud_sentence: CloudSentence::Disabled,
            latency_budget_us: 2000,
        }
    }
}

/// QueryPlan（§4.2，Stage A 输出；单键 scratch）
#[derive(Debug, Clone, PartialEq)]
pub struct QueryPlan<'a> {
    pub mode: InputMode,
    pub scheme: InputScheme,
    /// PinyinQuery（借用/SmallVec；不物化纠错假设字符串）
    pub pinyin: PinyinQuery<'a>,
    pub correction_policy: CorrectionPolicy,
    pub candidate_limit: u32,
    pub context: Vec<String>,
    /// 生成时的配置代次（供 Stage B/C 校验）
    pub config_epoch: ConfigEpoch,
}

impl<'a> QueryPlan<'a> {
    pub fn new(pinyin: PinyinQuery<'a>, correction_policy: CorrectionPolicy) -> Self {
        Self {
            mode: InputMode::Native,
            scheme: pinyin.scheme,
            pinyin,
            correction_policy,
            candidate_limit: 0,
            context: Vec::new(),
            config_epoch: ConfigEpoch(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::query::SyllableAtom;

    #[test]
    fn inference_plan_defaults_match_section_6_3() {
        let p = InferencePlan::default();
        assert_eq!(p.mode, InputMode::Native);
        assert_eq!(p.scheme, InputScheme::FullPinyin);
        assert!(p.segmentation);
        assert_eq!(p.decoder, DecoderKind::BeamSearch);
        assert_eq!(
            p.lexical_sources,
            vec![
                LexicalSource::Static,
                LexicalSource::Delta,
                LexicalSource::UserLexicon
            ]
        );
        assert_eq!(p.cloud_sentence, CloudSentence::Disabled);
        assert_eq!(p.latency_budget_us, 2000);
    }

    #[test]
    fn inference_plan_serde_roundtrip() {
        let mut p = InferencePlan::default();
        p.mode = InputMode::Native;
        p.scheme = InputScheme::Abbreviation;
        p.base_lm = Some(ModelRef::new("ngram_v4", ModelEpoch(3)));
        p.latency_budget_us = 1500;

        let json = serde_json::to_string(&p).unwrap();
        let back: InferencePlan = serde_json::from_str(&json).unwrap();
        assert_eq!(p, back);
        assert_eq!(back.base_lm.unwrap().name, "ngram_v4");
    }

    #[test]
    fn query_plan_carries_pinyin_borrow_and_policy() {
        let raw = b"ni";
        let mut pq = PinyinQuery::new(raw, InputScheme::FullPinyin);
        pq.syllables.push(SyllableAtom::SyllableId(1));
        pq.syllables.push(SyllableAtom::SyllableId(2));

        let qp = QueryPlan::new(pq, CorrectionPolicy::default());
        assert_eq!(qp.pinyin.raw, b"ni");
        assert_eq!(qp.scheme, InputScheme::FullPinyin);
        assert_eq!(qp.mode, InputMode::Native);
        assert_eq!(qp.pinyin.syllables.len(), 2);
        assert_eq!(qp.correction_policy.max_edit_distance, 1);
    }
}
