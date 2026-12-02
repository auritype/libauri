//! Presentation DTOs — platform-agnostic display values.
//!
//! `Candidate` (merger input) stays in kernel foundation. `from_candidate`
//! stays in kernel. This module is the unique definition for the types
//! render and ranking publish across the plane boundary.
//!
//! `CandidateSource` here is slot-priority (UserDict / Viterbi / …).
//! It is not `kernel::protocol::candidate::CandidateSource` (Lexical / Synthetic).

use serde::{Deserialize, Serialize};

/// 候选更新标志 —— 通知 UI 本次更新的性质
///
/// 对应 C-ABI `AIIMEUpdateFlag`（顺序不可变）。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UpdateFlag {
    SilentReorder = 0,
    PageTurnLock = 1,
    FullRefresh = 2,
}

impl UpdateFlag {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::SilentReorder,
            1 => Self::PageTurnLock,
            _ => Self::FullRefresh,
        }
    }
}

/// 槽位来源优先级（数值越低越“官方”）。对应 C-ABI `source_priority`。
///
/// 0..=3 为冻结 ABI；4 = Correction 为可区分扩展（未知值仍回退 Viterbi）。
///
/// 规范别名：[`CandidateSlotPriority`]，用于与生成分类（`CandidateTaxonomy`）显式区分。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidateSource {
    UserDict = 0,
    Viterbi = 1,
    AiRerank = 2,
    Jianpin = 3,
    /// Lattice 纠错边（TypoCorrection / Transposition）。投影守卫：无闭合音节时
    /// 有纠错整词 → FullPhrase，不得 RawPassThrough。
    Correction = 4,
    /// 输入历史插队（P3b；可 inject 新表面，非段习惯重排）。
    History = 5,
}

/// 槽位来源优先级规范别名（CandidateSlotPriority）
pub type CandidateSlotPriority = CandidateSource;

/// 候选 provenance（ADS-AURI-NEURAL NG-8）—— 与槽位优先级 `CandidateSource` 正交。
///
/// - `Lexical`：本地词典 / Viterbi / 用户词
/// - `NeuralLocal`：端侧神经精排
/// - `NeuralCloud`：云端语句推荐（ADR-0019：云端不再做词精排；wire 值 2 冻结，
///   见 [`CandidateProvenance::CLOUD_SENTENCE`] 别名）
///
/// C-ABI `auri_candidate_t.label` 仍为选词数字键；本字段走 Rust DTO /
/// `DisplayCandidate.source_label`（角标文案），不扩大冻结 ABI 尺寸。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum CandidateProvenance {
    #[default]
    Lexical = 0,
    NeuralLocal = 1,
    NeuralCloud = 2,
}

impl CandidateProvenance {
    /// ADR-0019 语义别名：云端整句推荐。wire 值与 `NeuralCloud`（2）相同，
    /// 因 `auri_candidates_t._reserved0` 与前端角标映射已冻结（0/1/2）。
    pub const CLOUD_SENTENCE: Self = Self::NeuralCloud;

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::NeuralLocal,
            2 => Self::NeuralCloud,
            _ => Self::Lexical,
        }
    }

    /// 角标文案（禁拼进 surface）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Lexical => "词典",
            Self::NeuralLocal => "AI·本地",
            Self::NeuralCloud => "AI·云端",
        }
    }

    pub fn is_neural(self) -> bool {
        matches!(self, Self::NeuralLocal | Self::NeuralCloud)
    }
}

impl CandidateSource {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::UserDict,
            1 => Self::Viterbi,
            2 => Self::AiRerank,
            3 => Self::Jianpin,
            4 => Self::Correction,
            5 => Self::History,
            _ => Self::Viterbi,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UserDict => "用户词",
            Self::Viterbi => "词典",
            Self::AiRerank => "AI",
            Self::Jianpin => "简拼",
            Self::Correction => "纠错",
            Self::History => "历史",
        }
    }

    /// 简拼或纠错假设边——投影 RawPassThrough 守卫用（方案：无闭合音节时先问这两种）。
    pub fn is_abbrev_or_correction(self) -> bool {
        matches!(self, Self::Jianpin | Self::Correction)
    }
}

/// 不透明 Token —— 平台原样回传，不解释语义。
///
/// `[source_id:8][epoch_low:16][index:40]`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct OpaqueToken(pub u64);

impl OpaqueToken {
    pub fn new(id: u64) -> Self {
        Self(id)
    }

    pub fn from_index(index: usize, source_id: u8, epoch: u64) -> Self {
        let epoch_low = epoch & 0xFFFF;
        Self(((source_id as u64) << 56) | (epoch_low << 40) | (index as u64 & 0xFF_FFFF_FFFF))
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

/// 平台无关的展示模型。适配层只渲染，不解释 Token。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PresentationEvent {
    Preedit {
        text: String,
        cursor_pos: usize,
        epoch: u64,
    },
    Candidates {
        frozen: Vec<DisplayCandidate>,
        append: Vec<DisplayCandidate>,
        epoch: u64,
        flag: UpdateFlag,
        #[serde(default)]
        rendered_candidate_generation: u64,
    },
    Commit {
        text: String,
        epoch: u64,
    },
    Clear {
        epoch: u64,
    },
    InputMode {
        #[serde(alias = "is_english")]
        is_direct: bool,
        epoch: u64,
    },
    GhostText {
        text: String,
        confidence: f32,
        is_streaming: bool,
        epoch: u64,
    },
    /// ROW3 suggestion bank (arrival order; keys 6/7/8/9/0 → slots 0–4).
    Suggestions {
        texts: [Option<String>; 5],
        epoch: u64,
    },
    ClearGhost {
        epoch: u64,
    },
}

/// 展示用候选 —— 平台无关，携带 Token / Epoch / 槽位元数据。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DisplayCandidate {
    pub text: String,
    pub token: OpaqueToken,
    pub source_epoch: u64,
    pub source_label: Option<String>,
    #[serde(default)]
    pub is_slot_locked: bool,
    #[serde(default)]
    pub source_priority: u8,
    #[serde(default)]
    pub weight: f32,
    #[serde(default)]
    pub consumed_syllable_count: usize,
    /// 读音（带调拼音）—— 上行通道，字节规范 §6.4/§6.5：
    /// **仅整词命中的候选**填充，组合路径与无码元表产物恒为 `None`。
    ///
    /// 本字段是**透传**：DTO 层不做渲染、不做判定、不做二次加工（§6.5
    /// 「拿到什么字符串就渲染什么字符串」）。`None` = 无读音；平台侧对应
    /// C-ABI 的**零长字符串**，宿主 MUST NOT free（生命周期同 `text`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<String>,
    /// NG-8：候选 provenance（Lexical / NeuralLocal / NeuralCloud）
    #[serde(default)]
    pub provenance: CandidateProvenance,
}

impl DisplayCandidate {
    pub fn new(text: impl Into<String>, token: OpaqueToken, source_epoch: u64) -> Self {
        Self {
            text: text.into(),
            token,
            source_epoch,
            source_label: None,
            is_slot_locked: false,
            source_priority: CandidateSource::Viterbi.as_u8(),
            weight: 0.0,
            consumed_syllable_count: 0,
            reading: None,
            provenance: CandidateProvenance::Lexical,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.source_label = Some(label.into());
        self
    }

    /// 附加读音（§6.4：调用方 MUST 只在整词命中时调用）。
    pub fn with_reading(mut self, reading: impl Into<String>) -> Self {
        self.reading = Some(reading.into());
        self
    }

    pub fn with_slot_lock(mut self, locked: bool) -> Self {
        self.is_slot_locked = locked;
        self
    }

    pub fn with_source_priority(mut self, priority: CandidateSource) -> Self {
        self.source_priority = priority.as_u8();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_flag_roundtrip() {
        assert_eq!(
            UpdateFlag::from_u8(UpdateFlag::SilentReorder.as_u8()),
            UpdateFlag::SilentReorder
        );
        assert_eq!(UpdateFlag::from_u8(9), UpdateFlag::FullRefresh);
    }

    #[test]
    fn opaque_token_encodes_index_source_epoch() {
        let a = OpaqueToken::from_index(3, 1, 0x1_0005);
        let b = OpaqueToken::from_index(3, 1, 0x2_0005);
        assert_eq!(a, b, "only low 16 bits of epoch participate");
        let c = OpaqueToken::from_index(3, 1, 0x0006);
        assert_ne!(a, c);
    }

    #[test]
    fn display_candidate_reads_optional_reading() {
        let tok = OpaqueToken::from_index(0, 1, 1);
        // §6.4：默认空（组合路径 / 无码元表产物）
        assert_eq!(DisplayCandidate::new("中", tok, 1).reading, None);
        let with = DisplayCandidate::new("中国", tok, 1).with_reading("zhōngguó");
        assert_eq!(with.reading.as_deref(), Some("zhōngguó"));

        // serde：None 不上线；旧载荷（无 reading 字段）仍可反序列化。
        let json = serde_json::to_string(&with).unwrap();
        assert!(json.contains("zhōngguó"));
        let back: DisplayCandidate = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reading.as_deref(), Some("zhōngguó"));
        let legacy: DisplayCandidate =
            serde_json::from_str(r#"{"text":"中","token":0,"source_epoch":1}"#).unwrap();
        assert_eq!(legacy.reading, None);
    }
}
