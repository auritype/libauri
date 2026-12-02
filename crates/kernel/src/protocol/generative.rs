//! 生成式双通道协议（§6.8，P1）：SyntheticDraft（P1-4 1–4 token 先行）+
//! MultiProvenanceResolver（G16 异步合并器）
//!
//! - **Stage B′（生成式双通道，异步侧挂，Enhancement Path）**：本地 Tiny AR Character-LM
//!   自回归采样 k 条 SyntheticCandidate → ResultStamp + dependency_mask 准入 → 并入后续轮次
//!   Lattice。纪律：不违反 Non-Blocking Invariant、不污染 Observed Memory、不与首屏词典路径
//!   争夺资源；**SyntheticCandidate ≠ LexicalSource（G14）**。
//! - **P1-4 分阶段落地**：第一阶段只生成 **1–4 token** 的 OOV / phrase candidates；P4 升级
//!   Speculative Multi-Token（Medusa 式 4–8 token，仍异步仍 Synthetic）。
//! - **热路径物化（G13/G17）**：≤14B → `InlineText` 内联；>14B / >4 词素 → `SlabRef` promote
//!   进 SessionCandidateSlab（CoreState 只存句柄）。
//! - **G16 同形异源合并（Multi-Provenance Edge Merging）**：同 surface ≠ 同 edge；合并索引
//!   （SurfaceTextHash）在**异步注入路径**构建，不在每键 Critical Path 做 String 物化；
//!   判定链 Hash → CanonicalSurface 验证 → CandidateEquivalenceKey 全等 → Merge
//!   （primary_identity = LexicalId；provenance = Multi；synthetic_prior → generative_boost）。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::foundation::syllables::{shared_syllable_trie, split_syllables, SYLLABLES};
use crate::protocol::candidate::{
    CandidateEquivalenceKey, CandidateSource, GeneratingPath, MergeDecision,
};
use crate::protocol::epoch::{CompositionRevision, CoreEpoch, IntentToken};
use crate::protocol::query::SyllableAtom;
use crate::protocol::segment::Span;

/// 本阶段只注入 1–4 token。更长的并行草稿不在这里做。
pub const STAGE1_TOKEN_MAX: usize = 4;
/// 超过这个长度，或调用方已经超时，草稿丢掉。
pub const DRAFT_DROP_TOKEN_MAX: usize = 20;

/// 本地草稿的结局。`Dropped` 是超时或超过 20 token；其余不注入的原因是 `Discarded`。
#[derive(Debug, Clone, PartialEq)]
pub enum LocalDraftFate {
    Admit(SyntheticDraft),
    Dropped,
    Discarded,
}

/// 默认生成性折价（G16.3：奥卡姆先验；2026-08-18 由 auri-ranking/generative 迁入协议，
/// 供 runtime Scheduler 使用——runtime 不得依赖 auri-ranking）
pub const GENERATIVITY_PENALTY_DEFAULT: f32 = 0.3;

/// G16.3 先验折价路径：synthetic 候选最终分 = log_prior + lm_score − |generativity_penalty|
pub fn synthetic_score(log_prior: f32, lm_score: f32, generativity_penalty: f32) -> f32 {
    log_prior + lm_score - generativity_penalty.abs()
}

/// 物化提示（G13/G17 热路径物化）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MaterializationHint {
    /// ≤14B 短文本内联（InlineText，零堆分配；附字节数）
    Inline(u8),
    /// >14B / >4 词素 → Slab promote（SessionCandidateSlab 句柄）
    SlabPromote,
}

/// SyntheticDraft（P1-4）—— 生成式候选草稿（异步侧挂产物，先验 + generativity_penalty 折价）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyntheticDraft {
    /// EphemeralId（会话内有界编号，不强行分配虚拟 lexical_id）
    pub draft_id: u32,
    /// 神经 token 序列（第一阶段 1–4 token 上界）
    pub tokens: SmallVec<[u32; 4]>,
    /// 表面文本（≤14B 内联或 Slab promote）
    pub realization: String,
    /// 词典外先验（log 空间）
    pub log_prior: f32,
    /// 生成性惩罚（奥卡姆先验：词典内已有合理解释优先）
    pub generativity_penalty: f32,
    /// G10.3 生成路径（音节序列 + span 边界；注入准入元数据）
    pub generating_path: GeneratingPath,
    /// 生成时生命周期三元组（ResultStamp 准入输入）
    pub intent: IntentToken,
    pub revision: CompositionRevision,
    pub core_epoch: CoreEpoch,
}

impl SyntheticDraft {
    /// P1-4 第一阶段预算：1–4 token
    pub fn within_stage1_budget(&self) -> bool {
        !self.tokens.is_empty() && self.tokens.len() <= 4
    }

    /// 热路径物化提示：≤14B → Inline；超限 → Slab promote（G17）
    pub fn materialization_hint(&self) -> MaterializationHint {
        if self.realization.len() <= 14 {
            MaterializationHint::Inline(self.realization.len() as u8)
        } else {
            MaterializationHint::SlabPromote
        }
    }

    /// provenance = Synthetic（G14：不混入 Lexical Substrate 物理可达性回答）
    pub const fn source(&self) -> CandidateSource {
        CandidateSource::Synthetic
    }

    pub fn path_is_empty(&self) -> bool {
        self.generating_path.syllable_sequence.is_empty()
            || self.generating_path.span.start == self.generating_path.span.end
    }
}

/// 本地、异步、1–4 token 的草稿。
///
/// 生成路径必须能落在 `root_raw + extension_raw` 上，而且追加之后音节不能裂开或并拢。
/// 词典里已有的表面，在神经分没有高出本地分时不注入。空路径、5–19 token 丢弃；
/// 超时或超过 20 token 丢掉。
pub fn prepare_local_draft(
    surface: &str,
    root_raw: &str,
    extension_raw: &str,
    lexical_hit: bool,
    score_ar: f32,
    score_lm: f32,
    timed_out: bool,
    intent: IntentToken,
    revision: CompositionRevision,
    core_epoch: CoreEpoch,
) -> LocalDraftFate {
    if timed_out {
        return LocalDraftFate::Dropped;
    }
    let token_count = surface.chars().count();
    if token_count > DRAFT_DROP_TOKEN_MAX {
        return LocalDraftFate::Dropped;
    }
    if token_count == 0 || token_count > STAGE1_TOKEN_MAX || extension_raw.is_empty() {
        return LocalDraftFate::Discarded;
    }
    if lexical_hit && score_ar <= score_lm {
        return LocalDraftFate::Discarded;
    }
    let trie = shared_syllable_trie();
    let root = if root_raw.is_empty() {
        Vec::new()
    } else {
        split_syllables(trie, root_raw)
    };
    if !root_raw.is_empty() && root.is_empty() {
        return LocalDraftFate::Discarded;
    }
    let extension = split_syllables(trie, extension_raw);
    if extension.is_empty() {
        return LocalDraftFate::Discarded;
    }
    let combined = format!("{root_raw}{extension_raw}");
    let actual = split_syllables(trie, &combined);
    let mut expected = root;
    expected.extend(extension.iter().cloned());
    if actual != expected {
        return LocalDraftFate::Discarded;
    }
    let mut syllable_sequence = SmallVec::new();
    for syllable in &extension {
        let Some(index) = SYLLABLES.iter().position(|item| *item == syllable) else {
            return LocalDraftFate::Discarded;
        };
        syllable_sequence.push(SyllableAtom::SyllableId(index as u16));
    }
    let tokens: SmallVec<[u32; 4]> = surface.chars().map(|ch| ch as u32).collect();
    let span_start = root_raw.len();
    LocalDraftFate::Admit(SyntheticDraft {
        draft_id: 0,
        tokens,
        realization: surface.to_string(),
        log_prior: -2.0,
        generativity_penalty: GENERATIVITY_PENALTY_DEFAULT,
        generating_path: GeneratingPath {
            syllable_sequence,
            span: Span::new(span_start, span_start + extension_raw.len()),
        },
        intent,
        revision,
        core_epoch,
    })
}

/// MultiProvenanceResolver（G16）—— 同形异源合并器（异步注入路径构建索引）
///
/// 合并索引（SurfaceTextHash）在异步注入路径构建，不在每键 Critical Path 做 String 物化；
/// 热路径只消费已合并的边，零拷贝契约不变。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MultiProvenanceResolver {
    /// SurfaceTextHash → 等价键（合并索引；异步路径构建）
    by_surface_hash: Vec<(u64, CandidateEquivalenceKey)>,
}

impl MultiProvenanceResolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 异步注入路径构建索引（不在 Critical Path）
    pub fn build_index(&mut self, key: CandidateEquivalenceKey) {
        let h = key.hash_match();
        if let Some(e) = self.by_surface_hash.iter_mut().find(|(_, k)| k == &key) {
            *e = (h, key);
        } else {
            self.by_surface_hash.push((h, key));
        }
    }

    /// 判定链：Hash 命中 → CandidateEquivalenceKey 三键全等 → Merge / KeepParallelEdges
    pub fn resolve(&self, incoming: &CandidateEquivalenceKey) -> MergeDecision {
        let hit = self
            .by_surface_hash
            .iter()
            .any(|(h, k)| *h == incoming.hash_match() && k.is_equivalent(incoming));
        if hit {
            MergeDecision::Merge
        } else {
            MergeDecision::KeepParallelEdges
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::candidate::SegmentationCompatibility;
    use crate::protocol::query::SyllableAtom;
    use crate::protocol::segment::Span;

    fn draft(realization: &str) -> SyntheticDraft {
        SyntheticDraft {
            draft_id: 1,
            tokens: SmallVec::from_slice(&[1, 2, 3, 4]),
            realization: realization.into(),
            log_prior: -2.0,
            generativity_penalty: 0.3,
            generating_path: GeneratingPath {
                syllable_sequence: SmallVec::from_slice(&[SyllableAtom::SyllableId(1)]),
                span: Span::new(0, 4),
            },
            intent: IntentToken(0),
            revision: CompositionRevision(0),
            core_epoch: CoreEpoch(0),
        }
    }

    #[test]
    fn p14_stage1_budget_and_materialization() {
        // 1–4 token 上界（第一阶段）
        assert!(draft("人工智能").within_stage1_budget());
        // 空 token → 不合法
        let empty = SyntheticDraft {
            tokens: SmallVec::new(),
            ..draft("x")
        };
        assert!(!empty.within_stage1_budget());

        // ≤14B → Inline；超限 → Slab promote（G17）
        assert_eq!(
            draft("人工智能").materialization_hint(),
            MaterializationHint::Inline(12)
        );
        assert_eq!(
            draft("internationalization").materialization_hint(),
            MaterializationHint::SlabPromote
        );

        // provenance = Synthetic（G14）
        assert!(draft("x").source().is_synthetic());
    }

    #[test]
    fn g16_multi_provenance_resolver_async_index() {
        let full = SegmentationCompatibility::new(true, true, true);
        let mut resolver = MultiProvenanceResolver::new();
        let lexical_key = CandidateEquivalenceKey::new("人工智能", 1, full);
        resolver.build_index(lexical_key); // 异步注入路径构建索引

        // 同 surface + 同语义 + tokenization 兼容 → Merge
        let incoming = CandidateEquivalenceKey::new("人工智能", 1, full);
        assert_eq!(resolver.resolve(&incoming), MergeDecision::Merge);

        // tokenization 不兼容 → KeepParallelEdges（同 surface ≠ 同 edge）
        let broken = CandidateEquivalenceKey::new(
            "人工智能",
            1,
            SegmentationCompatibility::new(false, true, true),
        );
        assert_eq!(resolver.resolve(&broken), MergeDecision::KeepParallelEdges);

        // 未知 surface → KeepParallelEdges
        let unknown = CandidateEquivalenceKey::new("新词", 1, full);
        assert_eq!(resolver.resolve(&unknown), MergeDecision::KeepParallelEdges);
    }

    fn ids() -> (IntentToken, CompositionRevision, CoreEpoch) {
        (IntentToken(1), CompositionRevision(2), CoreEpoch(3))
    }

    #[test]
    fn oov_surface_keeps_a_stable_syllable_path() {
        let (intent, revision, epoch) = ids();
        let fate = prepare_local_draft(
            "好", "ni", "hao", false, 0.2, 0.0, false, intent, revision, epoch,
        );
        let LocalDraftFate::Admit(draft) = fate else {
            panic!("稳定追加应注入");
        };
        assert!(draft.within_stage1_budget());
        assert!(!draft.path_is_empty());
        assert_eq!(draft.realization, "好");
        assert_eq!(draft.generating_path.span, Span::new(2, 5));
    }

    #[test]
    fn empty_path_and_syllable_merge_are_discarded() {
        let (intent, revision, epoch) = ids();
        assert!(matches!(
            prepare_local_draft("好", "ni", "", false, 0.2, 0.0, false, intent, revision, epoch),
            LocalDraftFate::Discarded
        ));
        assert!(matches!(
            prepare_local_draft("安", "xi", "an", false, 0.2, 0.0, false, intent, revision, epoch),
            LocalDraftFate::Discarded
        ));
        assert!(matches!(
            prepare_local_draft(
                "你好世界呀",
                "ni",
                "hao",
                false,
                0.2,
                0.0,
                false,
                intent,
                revision,
                epoch
            ),
            LocalDraftFate::Discarded
        ));
    }

    #[test]
    fn lexical_hit_without_neural_gain_is_not_injected() {
        let (intent, revision, epoch) = ids();
        assert!(matches!(
            prepare_local_draft("好", "ni", "hao", true, 0.2, 0.8, false, intent, revision, epoch),
            LocalDraftFate::Discarded
        ));
        assert!(matches!(
            prepare_local_draft("好", "ni", "hao", true, 1.2, 0.4, false, intent, revision, epoch),
            LocalDraftFate::Admit(_)
        ));
    }

    #[test]
    fn timeout_and_overlong_drafts_are_dropped() {
        let (intent, revision, epoch) = ids();
        assert!(matches!(
            prepare_local_draft("好", "ni", "hao", false, 0.2, 0.0, true, intent, revision, epoch),
            LocalDraftFate::Dropped
        ));
        let long = "字".repeat(21);
        assert!(matches!(
            prepare_local_draft(
                &long, "ni", "hao", false, 0.2, 0.0, false, intent, revision, epoch
            ),
            LocalDraftFate::Dropped
        ));
    }
}
