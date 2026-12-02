//! Candidate 身份与等价协议（G13 / G14 / G16 / G1，§4.7 / §6.3 / §6.8）：
//! CandidateSource · CandidateHandle · CandidatePayload · CompactCandidate ·
//! CanonicalCandidate · EmbeddingKey · GeneratingPath · CandidateEquivalenceKey ·
//! SegmentationCompatibility · generative_boost
//!
//! 关键语义：
//! - `LexicalId ≠ CandidateId ≠ NeuralTokenId`：三套身份显式解耦（G13）；
//! - 热路径物理布局 `CompactCandidate`（K1：24–32B 胖值，纯值语义，无外部 String Interner，
//!   禁存文本引用；G1 容器定界：semantic_max ≤ inline_capacity，超限显式 spill 阶梯）；
//! - `CandidateHandle = LexicalId | EphemeralId | Inline | SlabRef`（G17：SlabRef 单调递增，
//!   ABA 免疫；SessionCandidateSlab 由 CoreState/Session 持有，非 Event Arena）；
//! - `SyntheticCandidate ≠ LexicalSource`（G14 边界）；`CandidateEquivalenceKey`（G16）：
//!   同 surface ≠ 同 edge——仅 tokenization 兼容才合并；
//! - `generative_boost = clamp(max(0, Score_AR/L^α − Score_LM_Normalized), [0,+3])`（G16.6
//!   单侧非负；对称下界废止；词典命中未获神经增益 = 0）。

use serde::{Deserialize, Serialize};

use crate::protocol::query::SyllableAtom;
use crate::protocol::segment::Span;

pub use auri_protocol::render::CandidateSource as CandidateSlotPriority;
pub use auri_protocol::{hash_surface, CandidateHandle, EmbeddingKey};

/// 候选生成分类（G14 三族 + G16 合并态，生成器/解码图分类）
///
/// 规范别名：[`CandidateTaxonomy`]。
/// 注意区分：UI 槽位优先级为 [`CandidateSlotPriority`]（UserDict / Viterbi / AiRerank 等）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidateSource {
    /// 词法来源（物理词典事实，存在性权威）
    Lexical,
    /// 生成式（神经生成假设，先验 + generativity_penalty 折价）
    Synthetic,
    /// 透明透传（英文字母 / 符号 / Emoji）
    PassThrough,
    /// 同形异源合并态（G16）
    Multi,
}

/// 候选生成分类规范别名（CandidateTaxonomy）
pub type CandidateTaxonomy = CandidateSource;

impl CandidateSource {
    /// G14：是否为物理词法事实（存在性权威；L3 词法可达性回答）
    pub const fn is_lexical_fact(&self) -> bool {
        matches!(self, CandidateSource::Lexical)
    }

    /// G14：是否为生成式假设（**SyntheticCandidate ≠ LexicalSource**——不混入 Lexical
    /// Substrate 的物理可达性回答，以标记进入 Lattice）
    pub const fn is_synthetic(&self) -> bool {
        matches!(self, CandidateSource::Synthetic)
    }
}

/// IdentityMap（G13 集成）—— 三身份解耦映射表
///
/// `LexicalId ≠ CandidateId ≠ NeuralTokenId`：三套身份体系显式解耦，映射表由
/// CanonicalNormalizer 在 Stage B 出口维护（scratch 生命周期）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityMap {
    /// lexical_id → candidate_handle（语义身份）
    pub lexical_to_handle: Vec<(u64, CandidateHandle)>,
    /// lexical_id → EmbeddingKey（神经 token 键）
    pub lexical_to_embedding: Vec<(u64, EmbeddingKey)>,
}

impl Default for IdentityMap {
    fn default() -> Self {
        Self {
            lexical_to_handle: Vec::new(),
            lexical_to_embedding: Vec::new(),
        }
    }
}

impl IdentityMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, lexical_id: u64, handle: CandidateHandle, embedding: EmbeddingKey) {
        self.lexical_to_handle.push((lexical_id, handle));
        self.lexical_to_embedding.push((lexical_id, embedding));
    }

    /// 词法 id → 候选句柄（CandidateId 维度）
    pub fn lookup_handle(&self, lexical_id: u64) -> Option<CandidateHandle> {
        self.lexical_to_handle
            .iter()
            .find(|(id, _)| *id == lexical_id)
            .map(|(_, h)| *h)
    }

    /// 词法 id → 神经 token 键（NeuralTokenId 维度）
    pub fn lookup_embedding(&self, lexical_id: u64) -> Option<EmbeddingKey> {
        self.lexical_to_embedding
            .iter()
            .find(|(id, _)| *id == lexical_id)
            .map(|(_, e)| *e)
    }
}

/// CandidatePayload（K1：热路径胖值联合体，无堆路径）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidatePayload {
    /// 静态词 lexical_id（8B）
    Single(u64),
    /// 多词素路径（4 = 语义上限 = 内联容量，G1）
    Compound { len: u8, ids: [u32; 4] },
    /// ≤14B 短文本内联（零堆分配）
    InlineText([u8; 14], u8),
}

/// CompactCandidate（K1 + G1：热路径物理布局 24–32B 胖值；纯值语义可入 SmallVec）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[repr(C)]
pub struct CompactCandidate {
    pub score: f32,
    pub source: CandidateSource,
    pub payload: CandidatePayload,
}

impl CompactCandidate {
    pub const fn new(score: f32, source: CandidateSource, payload: CandidatePayload) -> Self {
        Self {
            score,
            source,
            payload,
        }
    }
}

/// GeneratingPath（G10.3，S5）—— SyntheticCandidate 生成时绑定的单条生成路径
///
/// 注入准入：(1) 前缀包含（G10.1）∧ (2) generating_path 在当前 Lattice 中仍为
/// 合法边路径（span 对齐；边存在性为准，cost 允许重估——G10.4）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GeneratingPath {
    /// 生成时记录的音节序列
    pub syllable_sequence: smallvec::SmallVec<[SyllableAtom; 8]>,
    /// 生成路径的 span 边界
    pub span: Span,
}

/// CanonicalCandidate（G13，Candidate Identity 解耦）—— 语义身份模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalCandidate {
    /// 语义身份（LexicalId | EphemeralId | Inline | SlabRef）
    pub candidate_handle: CandidateHandle,
    /// 来源三族 + Multi
    pub provenance: CandidateSource,
    /// 表面文本（Render/Commit 边界物化）
    pub realization: String,
    /// 神经 token 序列（EmbeddingKey 四态）
    pub tokenization: EmbeddingKey,
    /// 合成候选对既有词素的弱绑定（可选）
    pub lexical_binding: Option<u64>,
    pub score: f32,
    pub flags: u8,
    /// 生成路径（仅 Synthetic；G10.3 准入元数据）
    pub generating_path: Option<GeneratingPath>,
}

/// SegmentationCompatibility（G16.1 三要素）—— 同 surface 是否同 edge 的机械判定
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SegmentationCompatibility {
    /// 词素切分边界一致
    pub token_boundary: bool,
    /// decoder state / LM history 一致
    pub decoder_state: bool,
    /// 上下文化历史一致
    pub lm_history: bool,
}

impl SegmentationCompatibility {
    pub const fn new(token_boundary: bool, decoder_state: bool, lm_history: bool) -> Self {
        Self {
            token_boundary,
            decoder_state,
            lm_history,
        }
    }

    /// 三要素全兼容
    pub const fn all(&self) -> bool {
        self.token_boundary && self.decoder_state && self.lm_history
    }
}

/// CandidateEquivalenceKey（G16）—— 同 surface ≠ 同 edge；三键全兼容才合并
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateEquivalenceKey {
    pub canonical_surface: String,
    pub output_semantic_key: u64,
    pub segmentation: SegmentationCompatibility,
}

impl CandidateEquivalenceKey {
    pub fn new(
        canonical_surface: impl Into<String>,
        output_semantic_key: u64,
        segmentation: SegmentationCompatibility,
    ) -> Self {
        Self {
            canonical_surface: canonical_surface.into(),
            output_semantic_key,
            segmentation,
        }
    }

    /// G16.1 判定链第一步：Hash match（仅候选，非命中证明）
    pub fn hash_match(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        self.canonical_surface.hash(&mut h);
        h.finish()
    }

    /// 全等判定：Hash → CanonicalSurface 验证 → 三键全等
    pub fn is_equivalent(&self, other: &Self) -> bool {
        self.canonical_surface == other.canonical_surface
            && self.output_semantic_key == other.output_semantic_key
            && self.segmentation.all()
            && other.segmentation.all()
    }
}

/// G16.6 NonNegativeResidualBoost —— 生成式残差单侧非负
///
/// `clamp(max(0, Score_AR / L^α − Score_LM_Normalized), [0, +3])`；
/// 词典命中未获神经增益 = 0；对称下界 −2.0 废止（T3）。
pub fn generative_boost(
    score_ar: f32,
    ar_length: f32,
    alpha: f32,
    score_lm_normalized: f32,
) -> f32 {
    let raw = score_ar / ar_length.powf(alpha) - score_lm_normalized;
    raw.max(0.0).min(3.0)
}

/// G16 合并判定（同形异源 Multi-Provenance Edge Merging）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MergeDecision {
    /// 合并（primary_identity = LexicalId；provenance = Multi；synthetic_prior →
    /// generative_boost 折算进该 Lexical 边）
    Merge,
    /// 保持并行边（保护 Lattice 表达力）
    KeepParallelEdges,
}

/// CandidateMergeChain（G16.1 判定链：Hash → CanonicalSurface 验证 → 三键全等 → merge）
///
/// 合并索引（SurfaceTextHash）在异步注入路径构建，不在每键 Critical Path 做 String 物化。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateMergeChain {
    pub key: CandidateEquivalenceKey,
}

impl CandidateMergeChain {
    pub fn new(key: CandidateEquivalenceKey) -> Self {
        Self { key }
    }

    /// 判定链第一步：Hash match（非命中证明）
    pub fn hash_match(&self, other: &CandidateEquivalenceKey) -> bool {
        self.key.hash_match() == other.hash_match()
    }

    /// 完整判定链：Hash → CanonicalSurface 验证 → CandidateEquivalenceKey 三键全等
    pub fn decide(&self, other: &CandidateEquivalenceKey) -> MergeDecision {
        if self.hash_match(other) && self.key.is_equivalent(other) {
            MergeDecision::Merge
        } else {
            MergeDecision::KeepParallelEdges
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::ModelEpoch;

    #[test]
    fn compact_candidate_is_fat_value_under_40_bytes() {
        use std::mem::size_of;
        // G1：24–32B 胖值目标（repr(C) + u64 对齐下实测）
        let c = CompactCandidate::new(0.5, CandidateSource::Lexical, CandidatePayload::Single(42));
        assert_eq!(c.payload, CandidatePayload::Single(42));
        assert!(
            size_of::<CompactCandidate>() <= 40,
            "fat value must stay compact"
        );
    }

    #[test]
    fn candidate_handle_four_states_are_distinct() {
        let h1 = CandidateHandle::LexicalId(1);
        let h2 = CandidateHandle::EphemeralId(1);
        let h3 = CandidateHandle::Inline;
        let h4 = CandidateHandle::SlabRef(1);
        assert_ne!(h1, h2);
        assert_ne!(h2, h3);
        assert_ne!(h3, h4);
        assert_ne!(h1, h4);
    }

    #[test]
    fn embedding_key_four_states() {
        let a = EmbeddingKey::LexicalId(7);
        let b = EmbeddingKey::SurfaceHash(99);
        let c = EmbeddingKey::TokenSequenceHash(5);
        let d = EmbeddingKey::ModelEpoch(ModelEpoch(3));
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(c, d);
    }

    #[test]
    fn equivalence_requires_full_three_key_compat() {
        // 同 surface + 同输出语义 + tokenization 兼容 → Merge（G16）
        let full = SegmentationCompatibility::new(true, true, true);
        let a = CandidateEquivalenceKey::new("人工智能", 1, full);
        let b = CandidateEquivalenceKey::new("人工智能", 1, full);
        assert!(a.is_equivalent(&b));
        assert_eq!(a.hash_match(), b.hash_match());

        // tokenization 不兼容 → 保持并行边（保护 Lattice 表达力）
        let broken = SegmentationCompatibility::new(false, true, true);
        let c = CandidateEquivalenceKey::new("人工智能", 1, broken);
        assert!(!a.is_equivalent(&c));

        // 不同 surface → 不合并
        let d = CandidateEquivalenceKey::new("人工智障", 1, full);
        assert!(!a.is_equivalent(&d));
    }

    #[test]
    fn generative_boost_is_single_sided_non_negative() {
        // 词典命中未获神经增益 → 0（非负下界）
        assert_eq!(generative_boost(0.5, 2.0, 0.75, 2.0), 0.0);
        assert!(generative_boost(0.5, 2.0, 0.75, 2.0) >= 0.0);

        // 获得增益 → clamp [0, +3]
        let g = generative_boost(4.0, 2.0, 0.75, 1.0);
        assert!(g > 0.0);
        assert!(g <= 3.0);

        // 极端大 → 上界 3.0
        let g2 = generative_boost(1000.0, 2.0, 0.75, 1.0);
        assert_eq!(g2, 3.0);
    }

    #[test]
    fn canonical_candidate_carries_generating_path_metadata() {
        let mut path = GeneratingPath {
            syllable_sequence: smallvec::smallvec![SyllableAtom::SyllableId(1)],
            span: Span::new(0, 4),
        };
        path.syllable_sequence.push(SyllableAtom::SyllableId(2));

        let cand = CanonicalCandidate {
            candidate_handle: CandidateHandle::EphemeralId(9),
            provenance: CandidateSource::Synthetic,
            realization: "人工智能".into(),
            tokenization: EmbeddingKey::TokenSequenceHash(3),
            lexical_binding: None,
            score: 0.8,
            flags: 0,
            generating_path: Some(path.clone()),
        };
        assert_eq!(cand.provenance, CandidateSource::Synthetic);
        assert_eq!(cand.generating_path.as_ref().unwrap().span, Span::new(0, 4));
        assert_eq!(path.syllable_sequence.len(), 2);
    }

    #[test]
    fn candidate_types_serde_roundtrip() {
        let c = CompactCandidate::new(
            0.5,
            CandidateSource::Multi,
            CandidatePayload::Compound {
                len: 2,
                ids: [1, 2, 3, 4],
            },
        );
        let json = serde_json::to_string(&c).unwrap();
        let back: CompactCandidate = serde_json::from_str(&json).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn g16_merge_chain_hash_verify_equivalence() {
        let full = SegmentationCompatibility::new(true, true, true);
        let key = CandidateEquivalenceKey::new("人工智能", 1, full);
        let chain = CandidateMergeChain::new(key.clone());

        // 同 surface + 同输出语义 + tokenization 兼容 → Merge
        let same = CandidateEquivalenceKey::new("人工智能", 1, full);
        assert_eq!(chain.decide(&same), MergeDecision::Merge);

        // tokenization 不兼容 → KeepParallelEdges（同 surface ≠ 同 edge）
        let broken = CandidateEquivalenceKey::new(
            "人工智能",
            1,
            SegmentationCompatibility::new(false, true, true),
        );
        assert!(chain.hash_match(&broken)); // hash 命中
        assert_eq!(chain.decide(&broken), MergeDecision::KeepParallelEdges);

        // 不同 surface → KeepParallelEdges
        let diff = CandidateEquivalenceKey::new("人工智障", 1, full);
        assert!(!chain.hash_match(&diff));
        assert_eq!(chain.decide(&diff), MergeDecision::KeepParallelEdges);
    }

    #[test]
    fn g13_identity_map_three_identity_decoupling() {
        // LexicalId ≠ CandidateId ≠ NeuralTokenId：同一词法 id 的句柄与嵌入键各自独立
        let mut map = IdentityMap::new();
        map.register(
            42,
            CandidateHandle::LexicalId(42),
            EmbeddingKey::LexicalId(42), // 静态词 → Cache[LexicalId]
        );
        map.register(
            7,
            CandidateHandle::EphemeralId(9),
            EmbeddingKey::TokenSequenceHash(123),
        );

        assert_eq!(map.lookup_handle(42), Some(CandidateHandle::LexicalId(42)));
        assert_eq!(map.lookup_embedding(42), Some(EmbeddingKey::LexicalId(42)));
        // EphemeralId 候选：candidate id 与 lexical id 解耦（无虚拟 lexical_id）
        assert_eq!(map.lookup_handle(7), Some(CandidateHandle::EphemeralId(9)));
        assert_eq!(
            map.lookup_embedding(7),
            Some(EmbeddingKey::TokenSequenceHash(123))
        );
        assert!(map.lookup_handle(999).is_none());
    }

    #[test]
    fn g14_provenance_boundaries() {
        // SyntheticCandidate ≠ LexicalSource（G14 边界）
        assert!(CandidateSource::Lexical.is_lexical_fact());
        assert!(!CandidateSource::Synthetic.is_lexical_fact());
        assert!(CandidateSource::Synthetic.is_synthetic());
        assert!(!CandidateSource::Lexical.is_synthetic());
        // PassThrough 透明透传
        assert!(!CandidateSource::PassThrough.is_lexical_fact());
        assert!(!CandidateSource::PassThrough.is_synthetic());
    }

    // ===== P3-C：NeuralTokenContract 运行时派生（2026-08-17）=====

    #[test]
    fn embedding_key_derive_priority() {
        // 1) 有静态 lexical_id → LexicalId
        let k = EmbeddingKey::derive("中国", Some(0xAA), Some(42));
        assert_eq!(k, EmbeddingKey::LexicalId(42));
        // 2) 无 lexical_id、有 token_sequence_hash → TokenSequenceHash
        let k2 = EmbeddingKey::derive("中国", Some(0xBB), None);
        assert_eq!(k2, EmbeddingKey::TokenSequenceHash(0xBB));
        // 3) 均无 → SurfaceHash(text)
        let k3 = EmbeddingKey::derive("中国", None, None);
        assert!(matches!(k3, EmbeddingKey::SurfaceHash(h) if h == hash_surface("中国")));
        // 确定性：同输入同键
        assert_eq!(EmbeddingKey::derive("中国", None, None), k3);
        // 不同输入不同键（SurfaceHash 区分）
        assert_ne!(
            EmbeddingKey::derive("中国", None, None),
            EmbeddingKey::derive("中国a", None, None)
        );
    }

    #[test]
    fn hash_surface_stable_and_distinct() {
        // FNV-1a 稳定性：跨调用一致
        assert_eq!(hash_surface("nihao"), hash_surface("nihao"));
        // 空串有确定值（不 panic）
        let _ = hash_surface("");
        // 不同文本大概率不同
        assert_ne!(hash_surface("你好"), hash_surface("您好"));
    }
}
