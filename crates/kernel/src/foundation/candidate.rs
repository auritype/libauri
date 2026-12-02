//! 候选更新语义 —— 槽位稳定器（Slot Locking）、更新标志与多路候选元数据
//!
//! # 背景
//! 异步 AI 精排返回后如果直接替换候选，会造成 UI 闪烁。
//! 业界标准做法是「非破坏性增量更新」：
//! - 已冻结的槽位（用户正在看的 Top-N）位置**绝对锁定**；
//! - 权重静默调序（Silent Reorder）不破坏槽位；
//! - 用户主动翻页（Page Turn）时才允许锁定槽位整体滑动。
//!
//! 多路候选合并（Sync Lattice / User Dict / AI Rerank / Jianpin）时，
//! 每个候选必须携带元数据（`Candidate`：文本 / 权重 / 来源 / 覆盖音节数），
//! 供 Merger 做去重、优先级与槽位锁定决策。
//!
//! 本模块定义跨 C-ABI 传递的更新标志、来源优先级与候选元数据。

use serde::{Deserialize, Serialize};

pub use auri_protocol::neural::is_rare_ideograph;
pub use auri_protocol::render::{CandidateProvenance, CandidateSlotPriority, CandidateSource};
pub use auri_protocol::UpdateFlag;

/// 输入与词条之间的匹配质量。数值越小，匹配越可靠。
///
/// 这是排序的硬分层，不是词频罚分：高频模糊音/纠错候选不能越过已经存在的
/// 精确全拼候选；语言模型、上下文和用户记忆只在同一层内竞争。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum MatchQuality {
    #[default]
    Exact = 0,
    Fuzzy = 1,
    Correction = 2,
    Abbreviation = 3,
    Raw = 4,
}

/// 整句候选在「首字 × 末词」生成器里的来历。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementKind {
    /// 主路径或独立整句（含无法归族的另一种切分）。
    #[default]
    None,
    /// 只换首字轴上的字。
    FirstChar,
    /// 只换末词。
    LastWord,
    /// 首字轴与末词都换。
    Cross,
    /// 锚定在已确认前缀上的另一条整句。
    PrefixAnchor,
    /// 不同切分的整句：首词或词序列与槽 0 不同，无法归入首字轴 Family。
    ///
    /// 这是 fallback 生成器的产物；它必须带非零 Family，否则会被误当成
    /// 「无元数据的独立候选」去和 StableSlot 比较。
    DifferentSegmentation,
}

impl ReplacementKind {
    /// 解码器是否明确标注了这条候选的生成轴。
    ///
    /// `None` 同时覆盖「主路径」和「旧载荷/未知来源」；只有主路径本身
    /// （index 0）可以直接参与稳定族比较，其它 `None` 候选不能当参照。
    pub fn is_typed(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 整句候选的轴元数据；由解码器标注，同步过滤器只读不猜。
///
/// - **Family**：共享同一首字轴锚点的整句（`family_key` 相同且非 0）。
/// - **Row**：同 Family 内的末词变体（`last_key` 区分）。
///
/// 全部字段默认值表示「无元数据」，旧载荷与旧构造器不受影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SentenceAxis {
    #[serde(default)]
    pub replacement: ReplacementKind,
    /// 首字轴锚点在 `text` 里的字符下标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis_char: Option<u16>,
    /// 0 = 不属于任何 Family（独立候选）。
    #[serde(default)]
    pub family_key: u32,
    /// Family 内末词行；0 = 主末词。
    #[serde(default)]
    pub last_key: u32,
    /// 含用户词/近期词的保留句；过滤器不得删除。
    #[serde(default)]
    pub protected: bool,
    /// 覆盖整段输入的多词整句。
    #[serde(default)]
    pub full_sentence: bool,
}

impl SentenceAxis {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// 多路候选元数据 —— 多路候选合并（Merger）的输入契约
///
/// 合并来自 Sync Lattice / User Dict / AI Rerank / Jianpin 等多路来源时，
/// 每个候选必须携带元数据：`text` / `weight` / `source` / `consumed_syllable_count`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    /// 候选词文本
    pub text: String,
    /// 权重（Viterbi 长度归一化得分 / AI confidence 等）
    pub weight: f32,
    /// 来源
    pub source: CandidateSource,
    /// 输入匹配质量；与词典/AI 等候选来源正交。
    #[serde(default)]
    pub match_quality: MatchQuality,
    /// Internal table tier: `None` = exact code row, `Some(1)` = prefix row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_tier: Option<u8>,
    /// 该候选覆盖的音节数（consumed syllable count）
    pub consumed_syllable_count: usize,
    /// Lattice path length. 1 = one dictionary word; >1 = concatenated words.
    /// 0 = unknown (legacy / non-lattice sources).
    #[serde(default)]
    pub word_count: usize,
    /// Bytes of raw input this candidate covers. 0 = unknown (treat as full or CJK fallback).
    #[serde(default)]
    pub consumed_end: usize,
    /// 整句路径上第一个词的结束字节。0 = 这条候选没有首词切分。
    #[serde(default)]
    pub head_end: usize,
    /// 整句路径上第一个词的汉字数。
    #[serde(default)]
    pub head_chars: usize,
    /// Path contains at least one han_len≥2 lexicon word.
    #[serde(default)]
    pub has_multi_char_word: bool,
    /// Stage C ConfidentSingles (Seen→τ or backoff Top-N). Default false.
    #[serde(default)]
    pub singles_confident: bool,
    /// 展示标签覆盖（None = 由 source 推导；用于 Emoji 等非四类来源）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_label: Option<String>,
    /// 读音（带调拼音；字节规范 §6.4：**仅整词命中的候选**填充）。
    ///
    /// 组合路径候选 MUST 为空；无码元表产物（`UNIT_TABLE = 0`，勘误 E-24）
    /// 整词命中也 MUST 为空。本层只做**上行通道**：是否整词命中、以及如何渲染
    /// （§6.1–§6.3，见 `foundation::reading`）均由上游决定，本字段不参与计算。
    ///
    /// 空值表示与 `display_label` 一致：`None` = 无读音；C-ABI 侧物化为**零长
    /// 字符串**（`len == 0`），宿主 MUST NOT free，生命周期同 `text` / `label`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<String>,
    /// NG-8：Lexical / NeuralLocal / NeuralCloud（与 `source` 槽位优先级正交）
    #[serde(default)]
    pub provenance: CandidateProvenance,
    /// 这条路径在键入串上的音节结束字节。空表示没有。
    /// 组合路径和用户词没有码元读音，预编辑靠它跟当前候选切分。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syllable_ends: Vec<usize>,
    /// 整句轴元数据；只有解码器整句候选会填。
    #[serde(default, skip_serializing_if = "SentenceAxis::is_default")]
    pub sentence_axis: SentenceAxis,
}

/// 候选来源 → ABI / OpaqueToken 的 source 桶。
///
/// 原 `auri-ranking::source_id_from` 的 runtime 内联；kernel 不依赖 ranking。
pub const fn source_id_from(src: CandidateSource) -> u8 {
    match src {
        CandidateSource::AiRerank => 3,
        _ => 1,
    }
}

impl Candidate {
    pub fn new(
        text: impl Into<String>,
        weight: f32,
        source: CandidateSource,
        consumed_syllable_count: usize,
    ) -> Self {
        let provenance = match source {
            CandidateSource::AiRerank => CandidateProvenance::NeuralLocal,
            _ => CandidateProvenance::Lexical,
        };
        Self {
            text: text.into(),
            weight,
            source,
            match_quality: MatchQuality::Exact,
            table_tier: None,
            consumed_syllable_count,
            word_count: 0,
            consumed_end: 0,
            head_end: 0,
            head_chars: 0,
            has_multi_char_word: false,
            singles_confident: false,
            display_label: None,
            reading: None,
            provenance,
            syllable_ends: Vec::new(),
            sentence_axis: SentenceAxis::default(),
        }
    }

    pub fn with_sentence_axis(mut self, sentence_axis: SentenceAxis) -> Self {
        self.sentence_axis = sentence_axis;
        self
    }

    pub fn with_provenance(mut self, provenance: CandidateProvenance) -> Self {
        self.provenance = provenance;
        self
    }

    pub fn with_match_quality(mut self, match_quality: MatchQuality) -> Self {
        self.match_quality = match_quality;
        self
    }

    /// Internal table tier marker (exact vs prefix); not projected to ABI.
    pub fn with_table_tier(mut self, tier: u8) -> Self {
        self.table_tier = Some(tier);
        self
    }

    /// Lexicon exact-code row under today's table packing:
    /// `CandidateSource::Viterbi` with `table_tier == None`.
    ///
    /// History uses `History` + `Some(1)`; user-dict uses `UserDict` + `None`;
    /// lexicon prefix uses `Viterbi` + `Some(1)`. This is the current decoder
    /// convention, not a Wubi-only contract.
    pub fn is_table_exact(&self) -> bool {
        self.source == CandidateSource::Viterbi && self.table_tier.is_none()
    }

    pub fn with_word_count(mut self, word_count: usize) -> Self {
        self.word_count = word_count;
        self
    }

    pub fn with_consumed_end(mut self, consumed_end: usize) -> Self {
        self.consumed_end = consumed_end;
        self
    }

    pub fn with_head(mut self, head_end: usize, head_chars: usize) -> Self {
        self.head_end = head_end;
        self.head_chars = head_chars;
        self
    }

    pub fn with_multi_char_word(mut self, has_multi_char_word: bool) -> Self {
        self.has_multi_char_word = has_multi_char_word;
        self
    }

    pub fn with_singles_confident(mut self, singles_confident: bool) -> Self {
        self.singles_confident = singles_confident;
        self
    }

    /// 覆盖展示标签（如 Emoji）
    pub fn with_display_label(mut self, label: impl Into<String>) -> Self {
        self.display_label = Some(label.into());
        self
    }

    /// 附加读音（规范 §6.4：调用方 MUST 只在**整词命中**时调用；
    /// 组合路径 / 无码元表产物 MUST NOT 调用）。本方法不做任何渲染或校验。
    pub fn with_reading(mut self, reading: impl Into<String>) -> Self {
        self.reading = Some(reading.into());
        self
    }

    pub fn with_syllable_ends(mut self, syllable_ends: Vec<usize>) -> Self {
        self.syllable_ends = syllable_ends;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flag_roundtrip() {
        assert_eq!(
            UpdateFlag::from_u8(UpdateFlag::SilentReorder.as_u8()),
            UpdateFlag::SilentReorder
        );
        assert_eq!(
            UpdateFlag::from_u8(UpdateFlag::PageTurnLock.as_u8()),
            UpdateFlag::PageTurnLock
        );
        assert_eq!(
            UpdateFlag::from_u8(UpdateFlag::FullRefresh.as_u8()),
            UpdateFlag::FullRefresh
        );
        // 越界回退全量刷新
        assert_eq!(UpdateFlag::from_u8(9), UpdateFlag::FullRefresh);
    }

    #[test]
    fn test_source_priority_order() {
        assert!(CandidateSource::UserDict.as_u8() < CandidateSource::Viterbi.as_u8());
        assert!(CandidateSource::Viterbi.as_u8() < CandidateSource::AiRerank.as_u8());
        assert!(CandidateSource::AiRerank.as_u8() < CandidateSource::Jianpin.as_u8());
        assert!(CandidateSource::Jianpin.as_u8() < CandidateSource::Correction.as_u8());
        // ABI：既有 0/1/2/3 不变；4 = Correction；5 = History
        assert_eq!(CandidateSource::Jianpin.as_u8(), 3);
        assert_eq!(CandidateSource::Correction.as_u8(), 4);
        assert_eq!(CandidateSource::History.as_u8(), 5);
        assert_eq!(CandidateSource::from_u8(3), CandidateSource::Jianpin);
        assert_eq!(CandidateSource::from_u8(4), CandidateSource::Correction);
        assert_eq!(CandidateSource::from_u8(5), CandidateSource::History);
        assert_eq!(CandidateSource::from_u8(9), CandidateSource::Viterbi);
        assert!(CandidateSource::Jianpin.is_abbrev_or_correction());
        assert!(CandidateSource::Correction.is_abbrev_or_correction());
        assert!(!CandidateSource::Viterbi.is_abbrev_or_correction());
    }

    #[test]
    fn test_candidate_metadata() {
        let c = Candidate::new("中国", 3.2, CandidateSource::Viterbi, 2);
        assert_eq!(c.text, "中国");
        assert_eq!(c.weight, 3.2);
        assert_eq!(c.source, CandidateSource::Viterbi);
        assert_eq!(c.consumed_syllable_count, 2);
        // §6.4：默认无读音（组合路径 / 无码元表产物恒为空）
        assert_eq!(c.reading, None);
    }

    #[test]
    fn is_table_exact_matches_viterbi_without_tier() {
        let exact = Candidate::new("式", 1.0, CandidateSource::Viterbi, 0);
        assert!(exact.is_table_exact());
        assert!(!exact.with_table_tier(1).is_table_exact());
        assert!(!Candidate::new("式", 1.0, CandidateSource::UserDict, 0).is_table_exact());
        assert!(!Candidate::new("式", 1.0, CandidateSource::History, 0)
            .with_table_tier(1)
            .is_table_exact());
    }

    #[test]
    fn reading_is_uplink_only_and_defaults_empty() {
        // 仅整词命中时由上游附加；本层不做渲染、不做判定。
        let whole_word =
            Candidate::new("中国", 3.2, CandidateSource::Viterbi, 2).with_reading("zhōngguó");
        assert_eq!(whole_word.reading.as_deref(), Some("zhōngguó"));

        // 组合路径候选：无值 → None（ABI 侧物化为零长串）。
        let composed = Candidate::new("中", 1.0, CandidateSource::Viterbi, 1);
        assert_eq!(composed.reading, None);

        // serde：None 不上线（skip_serializing_if），旧载荷仍可反序列化。
        let json = serde_json::to_string(&composed).unwrap();
        assert!(
            !json.contains("reading"),
            "None reading must be skipped: {json}"
        );
        let back: Candidate = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reading, None);
        let json2 = serde_json::to_string(&whole_word).unwrap();
        assert!(json2.contains("zhōngguó"));
    }

    #[test]
    fn sentence_axis_defaults_off_the_wire_and_roundtrips() {
        let plain = Candidate::new("爱滑冰", 1.0, CandidateSource::Viterbi, 3);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("sentence_axis"), "{json}");
        let back: Candidate = serde_json::from_str(&json).unwrap();
        assert!(back.sentence_axis.is_default());

        let axis = SentenceAxis {
            replacement: ReplacementKind::Cross,
            axis_char: Some(0),
            family_key: 2,
            last_key: 1,
            protected: false,
            full_sentence: true,
        };
        let tagged = plain.with_sentence_axis(axis);
        let json = serde_json::to_string(&tagged).unwrap();
        assert!(json.contains("\"cross\""), "{json}");
        let back: Candidate = serde_json::from_str(&json).unwrap();
        assert_eq!(back.sentence_axis, axis);
    }

    #[test]
    fn different_segmentation_is_typed_and_serializes() {
        assert!(!ReplacementKind::None.is_typed());
        assert!(ReplacementKind::DifferentSegmentation.is_typed());
        let json = serde_json::to_string(&ReplacementKind::DifferentSegmentation).unwrap();
        assert_eq!(json, "\"different_segmentation\"");
    }
}
