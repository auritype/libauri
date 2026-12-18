//! AdmissionApply — admitted async result → permitted refinement overlay only.
//!
//! Distinct from FactTransition (Amendment 0001). This family MUST NOT:
//! - invoke the key-event Reducer
//! - modify Composition Fact, StableSlot, CommitAnchor, or original disposition
//! - invent platform `PassedThrough`
//!
//! It may write only `refinement_overlay` (Slot 1..N) and `speculative_slot`.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::foundation::candidate::{Candidate, CandidateProvenance, CandidateSource};
use crate::protocol::epoch::{CompositionRevision, CoreEpoch};
use crate::protocol::event::{AsyncResultEvent, EffectLevel, InternalEventOutcome, RuntimeEvent};
use crate::protocol::runtime::EffectivePolicySnapshot;
use crate::protocol::stamp::ResultStamp;
use crate::runtime::frame_shadow::SuggestionModelRole;
use crate::state::{CandidateEntry, CompositionState};

pub use crate::protocol::async_contract::{
    AdmissionDecision, AdmissionPolicy, AdmissionRejectionReason, AsyncCategory, AsyncIntent,
    AsyncPayload, AsyncResult,
};

const AI_SOURCE_ID: u8 = 3;
/// Speculative 必须是本地候选前 9 名，且本地分不得落后 Stable 超过 1.0。

/// Which suggestion channel produced a ROW3 bank entry.
///
/// Slots fill by arrival; channel is retained for → continuation-suffix gating
/// and telemetry (ADR-0004 multi-row supersedes single-slot Tab ownership).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionChannel {
    /// Divergent neural / cloud top-1, or a local collocation hint.
    Rerank,
    /// Dictionary-external generative surface.
    Generative,
    /// Post-commit continuation. → may read bank text / `PredictionResult.surface_text`.
    Continuation,
    /// Lexicon pinyin-prefix extension (ROW3 side-car; longer code than typed).
    PrefixCompletion,
    /// 单音节段习惯同音 TOP-1（到达序占建议槽；不改 ROW2 单字序）。
    HabitPersonalization,
    /// 高置信 Emoji 内联入口（最多 1 个；与其它建议共享 ROW3 槽位）。
    Emoji,
    /// 云端语句推荐 TOP-1（ADR-0019）。只占 ROW3 槽，不写 Slot 1..N / SpeculativeSlot，
    /// 不经 `admit_neural`、不查本地池成员（云整句本就不在本地池里）。
    CloudSentence,
}

/// 云整句准入的长度上限（Unicode 标量）。超长多为模型跑偏 / 注入。
pub const CLOUD_SENTENCE_MAX_CHARS: usize = 64;
/// 云整句最短长度：一个字不是「语句」，本地候选已覆盖。
pub const CLOUD_SENTENCE_MIN_CHARS: usize = 2;

/// Overlay payload declared by the result class.
///
/// Cloud sentence (`SuggestionChannel::CloudSentence`, ADR-0019) carries only
/// `speculative` (the sentence); `slot1n` is always empty.
///
/// On-device async neural overlays have been removed; local neural is sync-only.
#[derive(Debug, Clone)]
pub struct RefinementOverlay {
    /// Async suggestion role. Only [`SuggestionModelRole::CloudSentence`] owns
    /// suggestion overlays; SyncNoise is filter-only.
    pub model_role: SuggestionModelRole,
    pub slot1n: Vec<(String, f32)>,
    /// `(surface, confidence)` — confidence feeds Ghost presentation only.
    pub speculative: Option<(String, f32)>,
    /// NG-8：本批增强的 provenance（Lexical 仅用于纯生成轨）。
    pub provenance: CandidateProvenance,
    /// Tab 采纳时读哪一条通道（ADR-0004）。
    pub channel: SuggestionChannel,
    /// P4-B3: optional role-result TTL from the producer (cloud result).
    pub ttl_ms: Option<u64>,
}

impl RefinementOverlay {
    fn generative(text: String) -> Self {
        Self {
            model_role: SuggestionModelRole::CloudSentence,
            slot1n: Vec::new(),
            speculative: Some((text, 0.0)),
            provenance: CandidateProvenance::Lexical,
            channel: SuggestionChannel::Generative,
            ttl_ms: None,
        }
    }

    fn cloud_sentence(text: String, score: f32, ttl_ms: Option<u64>) -> Self {
        Self {
            model_role: SuggestionModelRole::CloudSentence,
            slot1n: Vec::new(),
            speculative: Some((text, score)),
            provenance: CandidateProvenance::CLOUD_SENTENCE,
            channel: SuggestionChannel::CloudSentence,
            ttl_ms,
        }
    }
}

/// Role arbitration for async suggestions. Only CloudSentence owns overlays;
/// SyncNoise never does. Same role may refresh.
pub fn role_arbitrates(incoming: SuggestionModelRole, current: SuggestionModelRole) -> bool {
    fn rank(role: SuggestionModelRole) -> u8 {
        match role {
            SuggestionModelRole::CloudSentence => 1,
            SuggestionModelRole::SyncNoise => 0,
        }
    }
    rank(incoming) >= rank(current)
}

#[derive(Debug, Clone)]
pub struct AdmissionApplyResult {
    pub internal: InternalEventOutcome,
    pub overlay: Option<RefinementOverlay>,
}

fn fence(event: &AsyncResultEvent) -> (CompositionRevision, CoreEpoch) {
    match event {
        AsyncResultEvent::NeuralResult {
            revision,
            core_epoch,
            ..
        }
        | AsyncResultEvent::GenerativeResult {
            revision,
            core_epoch,
            ..
        }
        | AsyncResultEvent::PredictionResult {
            revision,
            core_epoch,
            ..
        }
        | AsyncResultEvent::CloudResult {
            revision,
            core_epoch,
            ..
        } => (*revision, *core_epoch),
    }
}

/// Lift legacy `RuntimeEvent::CloudResult` onto the canonical delayed-result path.
pub fn async_from_runtime(event: &RuntimeEvent) -> Option<AsyncResultEvent> {
    match event {
        RuntimeEvent::CloudResult {
            intent,
            revision,
            core_epoch,
            effect_level,
            candidates,
            ttl_ms,
        } => Some(AsyncResultEvent::CloudResult {
            intent: *intent,
            revision: *revision,
            core_epoch: *core_epoch,
            effect_level: *effect_level,
            candidates: candidates.clone(),
            ttl_ms: *ttl_ms,
        }),
        _ => None,
    }
}

fn composing_for_slot_overlay(state: &CompositionState) -> bool {
    state.is_composing()
}

/// Validate an async result. Does not write CoreState.
pub fn admit(
    state: &CompositionState,
    event: &AsyncResultEvent,
    policy: &EffectivePolicySnapshot,
) -> AdmissionApplyResult {
    admit_with_options(
        state,
        event,
        policy,
        false,
        true,
        crate::foundation::fuzzy::DEFAULT_FUZZY_PAIRS,
    )
}

/// `experimental_unfiltered`：只用于真实测试；放开 Speculative/overlay 的
/// 生僻字、本地排名、分差限制，让模型 Top-1 有机会进入建议位。
///
/// `fuzzy_enabled` / `fuzzy_pairs`：云整句音节覆盖（ADR-0019 §5.4）。
pub fn admit_with_options(
    state: &CompositionState,
    event: &AsyncResultEvent,
    policy: &EffectivePolicySnapshot,
    _experimental_unfiltered: bool,
    fuzzy_enabled: bool,
    fuzzy_pairs: &[crate::foundation::fuzzy::FuzzyPair],
) -> AdmissionApplyResult {
    if state.password_mode
        || policy.suppresses_ime_engagement()
        || !policy.chinese_composition_allowed
    {
        return AdmissionApplyResult {
            internal: InternalEventOutcome::Rejected,
            overlay: None,
        };
    }
    let (revision, core_epoch) = fence(event);
    if revision.as_u64() != state.revision || core_epoch.as_u64() != state.epoch {
        return AdmissionApplyResult {
            internal: InternalEventOutcome::Ignored,
            overlay: None,
        };
    }

    match event {
        // On-device async neural removed: local neural is sync-only; ignore stale jobs.
        AsyncResultEvent::NeuralResult { .. } => AdmissionApplyResult {
            internal: InternalEventOutcome::Ignored,
            overlay: None,
        },
        AsyncResultEvent::CloudResult {
            effect_level,
            candidates,
            ttl_ms,
            ..
        } => {
            let level = effect_level.unwrap_or(EffectLevel::L0CurrentUi);
            match level {
                EffectLevel::L0CurrentUi | EffectLevel::L0DependencyScoped => {
                    if !policy.cloud_allowed {
                        return AdmissionApplyResult {
                            internal: InternalEventOutcome::Rejected,
                            overlay: None,
                        };
                    }
                    // ADR-0019：云结果是整句 TOP-1，不走 admit_neural / 本地池门闩。
                    admit_cloud_sentence(state, candidates, *ttl_ms, fuzzy_enabled, fuzzy_pairs)
                }
                EffectLevel::L1SpeculativeContext | EffectLevel::L2ObservedMemory => {
                    AdmissionApplyResult {
                        internal: InternalEventOutcome::Ignored,
                        overlay: None,
                    }
                }
            }
        }
        AsyncResultEvent::GenerativeResult {
            text,
            path_syllables,
            ..
        } => {
            let tokens = text.chars().count();
            if text.is_empty()
                || path_syllables.is_empty()
                || tokens == 0
                || tokens > 4
                || !composing_for_slot_overlay(state)
            {
                return AdmissionApplyResult {
                    internal: InternalEventOutcome::Ignored,
                    overlay: None,
                };
            }
            AdmissionApplyResult {
                internal: InternalEventOutcome::Applied,
                overlay: Some(RefinementOverlay::generative(text.clone())),
            }
        }
        // 续写走 Ghost mailbox，不占用精排的 speculative_slot（ADR-0004）。
        AsyncResultEvent::PredictionResult { .. } => AdmissionApplyResult {
            internal: InternalEventOutcome::Ignored,
            overlay: None,
        },
    }
}

/// 云整句字面校验：长度、控制字符、罕见字。纯函数，无本地池依赖。
pub fn cloud_sentence_valid(text: &str) -> bool {
    let n = text.chars().count();
    (CLOUD_SENTENCE_MIN_CHARS..=CLOUD_SENTENCE_MAX_CHARS).contains(&n)
        && !text.chars().any(|c| c.is_control())
        && !text
            .chars()
            .any(crate::foundation::candidate::is_rare_ideograph)
}

fn is_cjk_ideograph(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF
    )
}

fn cloud_sentence_han_count(text: &str) -> usize {
    text.chars().filter(|c| is_cjk_ideograph(*c)).count()
}

fn syllables_compatible(
    reading: &[String],
    typed: &[String],
    fuzzy_enabled: bool,
    pairs: &[crate::foundation::fuzzy::FuzzyPair],
) -> bool {
    if reading.len() != typed.len() {
        return false;
    }
    if !fuzzy_enabled || pairs.is_empty() {
        return reading == typed;
    }
    let matcher = crate::foundation::fuzzy::FuzzyMatcher::new(pairs);
    reading.iter().zip(typed.iter()).all(|(r, t)| {
        if r == t {
            return true;
        }
        matcher
            .variants(r)
            .is_some_and(|vs| vs.iter().any(|v| v.pinyin == *t))
            || matcher
                .variants(t)
                .is_some_and(|vs| vs.iter().any(|v| v.pinyin == *r))
    })
}

/// ADR-0019 §5.4：云整句须覆盖当前键入拼音（汉字数 = 音节数；有读音时按模糊对兼容）。
pub fn cloud_sentence_covers_typed(
    text: &str,
    typed_pinyin: &str,
    reading: Option<&str>,
    fuzzy_enabled: bool,
    pairs: &[crate::foundation::fuzzy::FuzzyPair],
) -> bool {
    let han = cloud_sentence_han_count(text);
    if han == 0 {
        return false;
    }
    let letters = crate::foundation::canonical_pinyin::normalize_pinyin(typed_pinyin);
    if letters.is_empty() {
        return false;
    }
    let trie = crate::foundation::syllables::shared_syllable_trie();
    let typed_syls = crate::foundation::syllables::split_syllables(trie, &letters);
    if typed_syls.is_empty() || typed_syls.len() != han {
        return false;
    }
    let Some(reading) = reading.filter(|r| !r.is_empty()) else {
        return true;
    };
    let reading_letters = crate::foundation::canonical_pinyin::normalize_pinyin(reading);
    let reading_syls = crate::foundation::syllables::split_syllables(trie, &reading_letters);
    if reading_syls.is_empty() {
        return true;
    }
    syllables_compatible(&reading_syls, &typed_syls, fuzzy_enabled, pairs)
}

/// Cloud sentence TOP-1 → ROW3 suggestion overlay (ADR-0019).
///
/// Deliberately **not** `admit_neural`: no `speculative_admissible` local-pool
/// membership, no `slot1n`, only the first candidate is considered. StableSlot is
/// never written; a sentence equal to the current Stable surface is ignored.
fn admit_cloud_sentence(
    state: &CompositionState,
    candidates: &[(String, f32)],
    ttl_ms: Option<u64>,
    fuzzy_enabled: bool,
    fuzzy_pairs: &[crate::foundation::fuzzy::FuzzyPair],
) -> AdmissionApplyResult {
    let ignored = AdmissionApplyResult {
        internal: InternalEventOutcome::Ignored,
        overlay: None,
    };
    if !composing_for_slot_overlay(state) {
        return ignored;
    }
    let Some((text, score)) = candidates.first() else {
        return ignored;
    };
    if !cloud_sentence_valid(text) {
        return ignored;
    }
    let typed: String = state.preedit.iter().collect();
    let reading = state
        .candidates()
        .iter()
        .find(|c| c.text == *text)
        .and_then(|c| {
            if c.reading.is_empty() {
                None
            } else {
                Some(c.reading.as_str())
            }
        })
        .or_else(|| {
            state
                .candidates()
                .first()
                .filter(|c| c.text == *text)
                .and_then(|_| state.preferred_reading())
        });
    if !cloud_sentence_covers_typed(text, &typed, reading, fuzzy_enabled, fuzzy_pairs) {
        return ignored;
    }
    if state
        .candidates()
        .first()
        .is_some_and(|stable| stable.text == *text)
    {
        return ignored;
    }
    AdmissionApplyResult {
        internal: InternalEventOutcome::Applied,
        overlay: Some(RefinementOverlay::cloud_sentence(
            text.clone(),
            *score,
            ttl_ms,
        )),
    }
}

/// Write only declared overlay fields. Stable base and Composition Fact stay.
pub fn admission_apply(state: CompositionState, overlay: RefinementOverlay) -> CompositionState {
    let mut next = state;
    next.candidate.set_refinement_overlay(
        overlay
            .slot1n
            .iter()
            .enumerate()
            .map(|(i, (text, score))| {
                CandidateEntry::new(text.clone(), AI_SOURCE_ID, i.saturating_add(1))
                    .with_weight(*score)
            })
            .collect(),
    );
    next.candidate.set_speculative_slot(
        overlay
            .speculative
            .map(|(text, _)| CandidateEntry::new(text, AI_SOURCE_ID, 0)),
    );
    next.enhancement_provenance = overlay.provenance;
    // P0-B: async admission may not mutate the synchronous base candidate list.
    // M1 "filtered" deletion is retired; only SuggestionFrame/overlay fields change.
    // Emphasis is evaluated by Scheduler (G7∨G9); reset until that pass.
    next.speculative_emphasized = false;
    next
}

/// Enhancement Frame candidates: StableSlot stays Slot 0; overlay is Slot 1..N (INV-07).
/// SpeculativeSlot is **not** folded into Slot 1..N — it is presented via Ghost /
/// Tab adoption (ADS Phase A). Overlay rows carry NG-8 provenance.
pub fn enhancement_projection(state: &CompositionState) -> Vec<Candidate> {
    let mut out = Vec::with_capacity(
        usize::from(!state.candidates().is_empty()) + state.refinement_overlay().len(),
    );
    if let Some(stable) = state.candidates().first() {
        let mut slot = Candidate::new(stable.text.clone(), 1.0, CandidateSource::Viterbi, 0)
            .with_provenance(CandidateProvenance::Lexical)
            .with_match_quality(stable.match_quality);
        if !stable.reading.is_empty() {
            slot = slot.with_reading(stable.reading.clone());
        }
        out.push(slot);
    }
    let prov = state.enhancement_provenance;
    for entry in state.refinement_overlay() {
        out.push(
            Candidate::new(entry.text.clone(), 1.0, CandidateSource::AiRerank, 0)
                .with_provenance(prov),
        );
    }
    out
}

/// Bounded mailbox so workers deliver results without writing CoreState or PresentSink.
pub const ASYNC_ADMISSION_BOUND: usize = 8;

#[derive(Clone)]
pub struct QueuedNeural {
    pub candidates: Vec<(String, f32)>,
    pub epoch: u64,
    pub stamp: Option<ResultStamp>,
    /// NG-8：端侧 vs 云端（mailbox 投递时钉死，admit 后写入 Overlay）
    pub provenance: CandidateProvenance,
}

pub struct AsyncMailbox<T> {
    inner: Mutex<VecDeque<T>>,
    bound: usize,
}

impl<T> AsyncMailbox<T> {
    pub fn new(bound: usize) -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            bound: bound.max(1),
        }
    }

    /// Overflow drops the oldest queued item (keep the latest).
    pub fn push(&self, item: T) {
        let mut q = self.inner.lock().unwrap();
        if q.len() >= self.bound {
            q.pop_front();
        }
        q.push_back(item);
    }

    pub fn pop_front(&self) -> Option<T> {
        self.inner.lock().unwrap().pop_front()
    }

    pub fn drain(&self) -> Vec<T> {
        let mut q = self.inner.lock().unwrap();
        q.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

/// 云整句 mailbox 条目（与 [`QueuedNeural`] 分开：不同平面，不同准入）。
#[derive(Clone)]
pub struct QueuedCloudSentence {
    pub text: String,
    pub score: f32,
    pub epoch: u64,
    pub stamp: Option<ResultStamp>,
}

pub type AsyncAdmissionMailbox = AsyncMailbox<QueuedNeural>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{IntentToken, PrivacyEnvelope};

    fn composing() -> CompositionState {
        let mut s = CompositionState::new();
        // 3 syllables ↔ 「你好吗」云整句覆盖校验（ADR-0019 §5.4）。
        s.preedit = "nihaoma".chars().collect();
        s.revision = 2;
        s.epoch = 7;
        s.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你", 1, 0).with_weight(1.0),
            CandidateEntry::new("泥", 1, 1).with_weight(0.8),
            CandidateEntry::new("尼", 1, 2).with_weight(0.7),
        ]));
        s
    }

    #[test]
    fn cloud_sentence_outranks_sync_noise_and_may_refresh() {
        assert!(role_arbitrates(
            SuggestionModelRole::CloudSentence,
            SuggestionModelRole::SyncNoise
        ));
        assert!(!role_arbitrates(
            SuggestionModelRole::SyncNoise,
            SuggestionModelRole::CloudSentence
        ));
        assert!(role_arbitrates(
            SuggestionModelRole::CloudSentence,
            SuggestionModelRole::CloudSentence
        ));
    }

    fn open_policy() -> EffectivePolicySnapshot {
        let mut p = EffectivePolicySnapshot::default();
        p.neural_allowed = true;
        p.cloud_allowed = true;
        p.candidates_allowed = true;
        p
    }

    fn neural(cands: Vec<(&str, f32)>) -> AsyncResultEvent {
        AsyncResultEvent::NeuralResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            candidates: cands.into_iter().map(|(t, s)| (t.to_string(), s)).collect(),
        }
    }

    #[test]
    fn neural_result_is_always_ignored() {
        let state = composing();
        for cands in [
            vec![("泥", 0.9), ("尼", 0.8)],
            vec![("你", 0.95), ("泥", 0.9), ("尼", 0.8)],
            vec![("泥", 0.9)],
            vec![("你", 1.0)],
            vec![("泥", 0.99)],
            vec![("𠕅", 0.494)],
        ] {
            let r = admit(&state, &neural(cands), &open_policy());
            assert_eq!(r.internal, InternalEventOutcome::Ignored);
            assert!(r.overlay.is_none());
        }
        let r = admit_with_options(
            &state,
            &neural(vec![("泥", -7.0), ("尼", -9.5)]),
            &open_policy(),
            true,
            true,
            crate::foundation::fuzzy::DEFAULT_FUZZY_PAIRS,
        );
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn admission_apply_never_mutates_sync_candidates() {
        let state = composing();
        let before: Vec<String> = state.candidates().iter().map(|c| c.text.clone()).collect();
        let overlay = RefinementOverlay {
            model_role: SuggestionModelRole::CloudSentence,
            slot1n: vec![("泥".into(), -7.0), ("尼".into(), -9.5)],
            speculative: Some(("泥".into(), -7.0)),
            provenance: CandidateProvenance::NeuralCloud,
            channel: SuggestionChannel::Rerank,
            ttl_ms: None,
        };
        let out = admission_apply(state.clone(), overlay);
        let after: Vec<String> = out.candidates().iter().map(|c| c.text.clone()).collect();
        assert_eq!(
            after, before,
            "P0-B: async admission must not delete base candidates"
        );
    }

    #[test]
    fn secret_policy_rejects() {
        let mut p = open_policy();
        p.privacy_envelope = PrivacyEnvelope::Secret;
        p.neural_allowed = false;
        p.cloud_allowed = false;
        p.candidates_allowed = false;
        let r = admit(&composing(), &neural(vec![("泥", 0.9)]), &p);
        assert_eq!(r.internal, InternalEventOutcome::Rejected);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn lamp_overlay_rejects_han() {
        let mut p = open_policy();
        p.chinese_composition_allowed = false;
        p.input_mode_toggle_allowed = false;
        let r = admit(&composing(), &neural(vec![("泥", 0.9)]), &p);
        assert_eq!(r.internal, InternalEventOutcome::Rejected);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn stale_revision_is_ignored() {
        let mut ev = neural(vec![("泥", 0.9)]);
        if let AsyncResultEvent::NeuralResult { revision, .. } = &mut ev {
            *revision = CompositionRevision(9);
        }
        let r = admit(&composing(), &ev, &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
    }

    #[test]
    fn empty_generative_path_is_not_injected() {
        let ev = AsyncResultEvent::GenerativeResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            text: "你好".into(),
            path_syllables: Vec::new(),
        };
        let r = admit(&composing(), &ev, &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn generative_writes_speculative_only() {
        let state = composing();
        let ev = AsyncResultEvent::GenerativeResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            text: "你好".into(),
            path_syllables: vec!["ni".into(), "hao".into()],
        };
        let r = admit(&state, &ev, &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Applied);
        let out = admission_apply(state.clone(), r.overlay.unwrap());
        assert_eq!(out.speculative_slot().as_ref().unwrap().text, "你好");
        assert!(out.refinement_overlay().is_empty());
        assert_eq!(out.candidates()[0].text, "你");
        assert_eq!(out.epoch, 7);
    }

    #[test]
    fn enhancement_projection_excludes_speculative_slot() {
        let mut state = composing();
        state
            .candidate
            .set_speculative_slot(Some(CandidateEntry::new("泥", AI_SOURCE_ID, 0)));
        state
            .candidate
            .set_refinement_overlay(vec![CandidateEntry::new("尼", AI_SOURCE_ID, 1)]);
        let freeze = enhancement_projection(&state);
        assert_eq!(freeze.len(), 2);
        assert_eq!(freeze[0].text, "你");
        assert_eq!(freeze[1].text, "尼");
        assert!(!freeze.iter().any(|c| c.text == "泥"));
    }

    #[test]
    fn idle_slot_overlay_is_ignored() {
        let r = admit(
            &CompositionState::new(),
            &AsyncResultEvent::NeuralResult {
                intent: IntentToken(0),
                revision: CompositionRevision(0),
                core_epoch: CoreEpoch(0),
                candidates: vec![("你".into(), 1.0)],
            },
            &open_policy(),
        );
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
    }

    fn cloud_l0(cands: Vec<(&str, f32)>) -> AsyncResultEvent {
        AsyncResultEvent::CloudResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            effect_level: Some(EffectLevel::L0CurrentUi),
            candidates: cands.into_iter().map(|(t, s)| (t.to_string(), s)).collect(),
            ttl_ms: None,
        }
    }

    #[test]
    fn runtime_cloud_lifts_to_async_result() {
        let runtime = RuntimeEvent::CloudResult {
            intent: IntentToken(3),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            effect_level: Some(EffectLevel::L0CurrentUi),
            candidates: vec![("泥".into(), 0.9)],
            ttl_ms: Some(1000),
        };
        let lifted = async_from_runtime(&runtime).unwrap();
        match lifted {
            AsyncResultEvent::CloudResult {
                intent,
                revision,
                core_epoch,
                effect_level,
                candidates,
                ttl_ms,
            } => {
                assert_eq!(intent, IntentToken(3));
                assert_eq!(revision, CompositionRevision(2));
                assert_eq!(core_epoch, CoreEpoch(7));
                assert_eq!(effect_level, Some(EffectLevel::L0CurrentUi));
                assert_eq!(candidates, vec![("泥".into(), 0.9)]);
                assert_eq!(ttl_ms, Some(1000));
            }
            other => panic!("expected CloudResult, got {:?}", other),
        }
        assert!(async_from_runtime(&RuntimeEvent::CapabilityChanged).is_none());
    }

    #[test]
    fn cloud_l0_sentence_is_row3_only_and_skips_local_pool_membership() {
        let state = composing();
        // 「你好吗」不在本地池里：云整句不走 speculative_admissible 成员门闩。
        let r = admit(
            &state,
            &cloud_l0(vec![("你好吗", 0.9), ("泥", 0.4)]),
            &open_policy(),
        );
        assert_eq!(r.internal, InternalEventOutcome::Applied);
        let overlay = r.overlay.unwrap();
        assert_eq!(overlay.channel, SuggestionChannel::CloudSentence);
        assert_eq!(overlay.provenance, CandidateProvenance::CLOUD_SENTENCE);
        assert_eq!(overlay.provenance, CandidateProvenance::NeuralCloud);
        assert!(overlay.slot1n.is_empty(), "云整句禁止 slot1n");
        assert_eq!(overlay.speculative.as_ref().unwrap().0, "你好吗");
        let out = admission_apply(state.clone(), overlay);
        assert_eq!(out.candidates()[0].text, "你");
        assert_eq!(out.epoch, state.epoch);
    }

    #[test]
    fn cloud_l0_prime_uses_the_same_sentence_branch() {
        let state = composing();
        let ev = AsyncResultEvent::CloudResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            effect_level: Some(EffectLevel::L0DependencyScoped),
            candidates: vec![("你好吗".into(), 0.9), ("尼".into(), 0.4)],
            ttl_ms: Some(500),
        };
        let r = admit(&state, &ev, &open_policy());
        let overlay = r.overlay.unwrap();
        assert_eq!(overlay.channel, SuggestionChannel::CloudSentence);
        assert_eq!(overlay.ttl_ms, Some(500));
        assert!(overlay.slot1n.is_empty());
    }

    #[test]
    fn cloud_sentence_validation_rejects_short_long_control_and_stable_dup() {
        let state = composing();
        for bad in [
            "书".to_string(),
            "你\u{0007}好".to_string(),
            "好".repeat(CLOUD_SENTENCE_MAX_CHARS + 1),
            "你".to_string(),       // too short + syl cover miss
            "你好世界".to_string(), // 4 Han ≠ 3 typed syllables
        ] {
            let r = admit(&state, &cloud_l0(vec![(bad.as_str(), 0.9)]), &open_policy());
            assert_eq!(r.internal, InternalEventOutcome::Ignored, "{bad:?}");
            assert!(r.overlay.is_none());
        }
        // Stable 相同的整句同样不重复占槽。
        let mut dup = composing();
        dup.candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "你好吗",
                1,
                0,
            )]));
        let r = admit(&dup, &cloud_l0(vec![("你好吗", 0.9)]), &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(cloud_sentence_valid("你好吗"));
        assert!(cloud_sentence_covers_typed(
            "你好吗",
            "nihaoma",
            None,
            true,
            crate::foundation::fuzzy::DEFAULT_FUZZY_PAIRS,
        ));
    }

    #[test]
    fn prediction_does_not_occupy_speculative_slot() {
        let ev = AsyncResultEvent::PredictionResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            text: "续写".into(),
        };
        let r = admit(&composing(), &ev, &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn password_mode_rejects_enhancement() {
        let state = composing().with_password_mode(true);
        let r = admit(&state, &neural(vec![("泥", 0.9)]), &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Rejected);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn cloud_without_capability_is_rejected() {
        let mut p = open_policy();
        p.cloud_allowed = false;
        let r = admit(&composing(), &cloud_l0(vec![("泥", 0.9)]), &p);
        assert_eq!(r.internal, InternalEventOutcome::Rejected);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn cloud_l1_is_not_overlay() {
        let ev = AsyncResultEvent::CloudResult {
            intent: IntentToken(0),
            revision: CompositionRevision(2),
            core_epoch: CoreEpoch(7),
            effect_level: Some(EffectLevel::L1SpeculativeContext),
            candidates: vec![("泥".into(), 0.9)],
            ttl_ms: Some(30_000),
        };
        let r = admit(&composing(), &ev, &open_policy());
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(r.overlay.is_none());
    }

    #[test]
    fn mailbox_drops_oldest_when_full() {
        let box_ = AsyncAdmissionMailbox::new(2);
        box_.push(QueuedNeural {
            candidates: vec![("a".into(), 1.0)],
            epoch: 1,
            stamp: None,
            provenance: CandidateProvenance::NeuralLocal,
        });
        box_.push(QueuedNeural {
            candidates: vec![("b".into(), 1.0)],
            epoch: 2,
            stamp: None,
            provenance: CandidateProvenance::NeuralLocal,
        });
        box_.push(QueuedNeural {
            candidates: vec![("c".into(), 1.0)],
            epoch: 3,
            stamp: None,
            provenance: CandidateProvenance::NeuralCloud,
        });
        let drained = box_.drain();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].epoch, 2);
        assert_eq!(drained[1].epoch, 3);
        assert!(box_.drain().is_empty());
    }

    /// 回归探针：shuru 场景下 NeuralResult 恒 Ignored；即便手动 overlay
    /// 只带首音节单字，也不得抹掉 Stable「输入」。
    #[test]
    fn shuru_ai_single_chars_cannot_wipe_stable_input() {
        let mut state = composing();
        state.preedit = "shuru".chars().collect();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("输入", 1, 0),
            CandidateEntry::new("数如", 1, 1),
            CandidateEntry::new("输", 1, 2),
        ]));
        let r = admit(
            &state,
            &neural(vec![("书", 0.99), ("数", 0.98), ("输", 0.97), ("术", 0.96)]),
            &open_policy(),
        );
        assert_eq!(r.internal, InternalEventOutcome::Ignored);
        assert!(r.overlay.is_none());

        let overlay = RefinementOverlay {
            model_role: SuggestionModelRole::CloudSentence,
            slot1n: vec![
                ("数".into(), 0.98),
                ("输".into(), 0.97),
                ("术".into(), 0.96),
            ],
            speculative: None,
            provenance: CandidateProvenance::NeuralCloud,
            channel: SuggestionChannel::Rerank,
            ttl_ms: None,
        };
        let next = admission_apply(state.clone(), overlay);
        assert_eq!(
            next.candidates()[0].text,
            "输入",
            "admission_apply must not touch StableSlot"
        );
        let freeze = enhancement_projection(&next);
        assert_eq!(freeze[0].text, "输入", "FrameReady Slot0 must remain 输入");
        assert!(next.speculative_slot().is_none());
        assert!(!freeze.iter().any(|c| c.text == "书"));
        assert!(
            freeze.iter().skip(1).all(|c| c.text.chars().count() == 1),
            "Slot1..N overlay may be single chars; Slot0 still 输入: {:?}",
            freeze.iter().map(|c| &c.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn enhancement_projection_keeps_stable_slot() {
        let mut state = composing();
        state
            .candidate
            .set_refinement_overlay(vec![CandidateEntry::new("泥", AI_SOURCE_ID, 1)]);
        let freeze = enhancement_projection(&state);
        assert_eq!(freeze.len(), 2);
        assert_eq!(freeze[0].text, "你");
        assert_eq!(freeze[0].source, CandidateSource::Viterbi);
        assert_eq!(freeze[1].text, "泥");
        assert_eq!(freeze[1].source, CandidateSource::AiRerank);
    }

    #[test]
    fn enhancement_projection_keeps_stable_reading() {
        let mut state = composing();
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "水源", 1, 0,
            )
            .with_reading("shuǐyuán")]));
        let freeze = enhancement_projection(&state);
        assert_eq!(freeze[0].reading.as_deref(), Some("shuǐyuán"));
    }

    #[test]
    fn enhancement_projection_keeps_stable_match_quality() {
        use crate::foundation::candidate::MatchQuality;
        let mut state = composing();
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "随时", 1, 0,
            )
            .with_reading("随(suí)时")
            .with_match_quality(MatchQuality::Fuzzy)]));
        let freeze = enhancement_projection(&state);
        assert_eq!(freeze[0].match_quality, MatchQuality::Fuzzy);
        assert_eq!(freeze[0].reading.as_deref(), Some("随(suí)时"));
    }
}
