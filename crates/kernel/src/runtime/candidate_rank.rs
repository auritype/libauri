//! P5 CandidateRanker：普通词汇候选的唯一最终排序入口。
//!
//! P3-C：不按来源做硬 Tier 排序。base 候选先做 coverage 资格重排和段习惯
//! （full/prefix）；History/UserDict/Sentence 作为 supplement 按自身 coverage
//! 稳定插入，UserDict/History 不再跳到 Base 之前。continuation 是显式组合结构
//! （残部结构位），不是来源 tier。`auri-memory` 已删除；近期使用由 History 派生
//! 的 RecentUsageFeature 在 Base 内提供软加分。

use std::collections::{HashMap, HashSet};

use auri_protocol::identity::canonicalize_input_text;

use crate::foundation::candidate::{Candidate, CandidateProvenance, CandidateSource};
use crate::foundation::decode_policy;
use crate::protocol::mode::InputScheme;
use crate::protocol::stage::{RecentUsageSample, SegmentHabitService};

pub(crate) struct CandidateRankRequest<'a> {
    pub candidates: Vec<Candidate>,
    pub raw: &'a str,
    pub scheme: InputScheme,
    pub habit: Option<&'a dyn SegmentHabitService>,
    /// 统一 retrieval：History 候选在 ranker 之前取好，不再由 ranker 调 inject。
    pub history_candidates: Vec<Candidate>,
    /// P2 近期使用：History store 已按 scheme 过滤并衰减；只影响 Base 内排序。
    pub recent_usage: Vec<RecentUsageSample>,
    /// 统一 retrieval：UserDict 候选已带来源/provenance。
    pub userdict: Vec<Candidate>,
    pub sentence_slot: Option<Candidate>,
    pub continuation: Option<&'a str>,
}

/// Trace classification only. It is not used as the final sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RankTier {
    UserDict = 0,
    Continuation = 1,
    History = 2,
    Sentence = 3,
    Base = 4,
}

/// P2：RecentUsageFeature 参数。
///
/// 2026-11-01 真实 replay 校准（498 cases / 225 条含 recent）：
/// 取 holdout 平台下沿，β=0.9、U_max=0.65；证据见
/// `docs/governance/personalization-calibration.md`。
pub(crate) const RECENT_USAGE_BETA: f32 = 0.9;
pub(crate) const RECENT_USAGE_U_MAX: f32 = 0.65;
/// 历史候选进入独立 History tier 的最低提交次数。
///
/// 一次选择只表示“曾经点过”，不足以压过当前解码；两次及以上才是重复偏好。
/// 低于门槛的历史 surface 只有在当前 Base 里已经存在时才保留（由 Base 排序），
/// 不再单独注入到候选窗顶部。
pub(crate) const HISTORY_MIN_COMMIT_COUNT: f32 = 2.0;

pub(crate) const RANK_POLICY_VERSION: u16 = 4;

/// Run-time / offline calibration parameters. Production uses [`Default`];
/// `kernel::runtime::calibration` can evaluate alternatives without changing
/// the shipped constants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RecentUsageParams {
    pub beta: f32,
    pub u_max: f32,
}

impl Default for RecentUsageParams {
    fn default() -> Self {
        Self {
            beta: RECENT_USAGE_BETA,
            u_max: RECENT_USAGE_U_MAX,
        }
    }
}

/// P3-D evidence calibration. Evidence is a bounded tie-breaker **inside the
/// same coverage rank**, never a source tier: it cannot lift a partial candidate
/// over a full one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CandidatePolicy {
    pub userdict_cap: f32,
    pub history_cap: f32,
}

impl Default for CandidatePolicy {
    fn default() -> Self {
        Self {
            userdict_cap: 0.10,
            history_cap: 0.10,
        }
    }
}

impl CandidatePolicy {
    fn evidence(self, candidate: &Candidate, tier: RankTier) -> f32 {
        match tier {
            RankTier::UserDict => (candidate.weight / 100.0).clamp(0.0, 1.0) * self.userdict_cap,
            RankTier::History => (candidate.weight / 10.0).clamp(0.0, 1.0) * self.history_cap,
            // Sentence is already represented by the anchor selector; it must
            // not gain a source preference here.
            RankTier::Sentence => 0.0,
            RankTier::Continuation => f32::MAX,
            RankTier::Base => 0.0,
        }
    }
}

/// ADR-0012 §5.4：`U = min(U_max, β·ln(1+u_eff))`。
fn recent_usage_boost_with(u_eff: f32, params: RecentUsageParams) -> f32 {
    (params.beta * (1.0 + u_eff.max(0.0)).ln()).min(params.u_max)
}

/// 在 Base 候选上叠加近期使用 boost，并稳定重排（相等权重保持原相对序）。
/// 返回 `surface → boost` 供 trace。只匹配 canonical key；History 候选不在这里。
fn apply_recent_usage_with(
    base: &mut Vec<Candidate>,
    raw: &str,
    samples: &[RecentUsageSample],
    params: RecentUsageParams,
) -> HashMap<String, f32> {
    let mut boosts = HashMap::new();
    if base.is_empty() || samples.is_empty() {
        return boosts;
    }
    let key = canonicalize_input_text(raw);
    for sample in samples {
        if sample.key != key || sample.score <= 0.0 {
            continue;
        }
        let boost = recent_usage_boost_with(sample.score, params);
        if boost > 0.0 {
            boosts.insert(sample.surface.clone(), boost);
        }
    }
    if boosts.is_empty() {
        return boosts;
    }
    for candidate in base.iter_mut() {
        if let Some(boost) = boosts.get(&candidate.text) {
            candidate.weight += *boost;
        }
    }
    // 近期使用是 Base 内的软特征：重排必须回到 coverage 资格排序，而不是按融合分
    // 全局倒序。否则高频首字（如「在」）加软分后会压过全长整词（「再次」），投影层
    // 据此把候选窗收成首音节单字（PerCharFirstSlot），整词候选全部消失。
    let boosted = std::mem::replace(base, Vec::new());
    *base = decode_policy::rerank_preserving_coverage(boosted, raw.len());
    boosts
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RankFeatures {
    pub history_available: bool,
    pub userdict: bool,
    pub sentence: bool,
    pub continuation: bool,
    pub recent_usage: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct RankTraceEntry {
    pub text: String,
    pub tier: RankTier,
    pub source: CandidateSource,
    pub provenance: CandidateProvenance,
    pub base_rank: Option<usize>,
    pub base_score: f32,
    pub final_rank: usize,
    /// P2：该候选实际获得的 RecentUsage boost（0 = 未命中）。
    pub recent_usage_boost: f32,
    /// P3-D bounded within-coverage evidence (not a source tier).
    pub candidate_evidence: f32,
    pub features: RankFeatures,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct RankTrace {
    pub policy_version: u16,
    pub raw_len: usize,
    pub entries: Vec<RankTraceEntry>,
}

/// P2-B3c: apply Pinned/Preferred evidence only within the same coverage
/// bucket. Learned remains represented by the existing recent_usage soft boost;
/// it is deliberately not applied twice here.
pub(crate) fn apply_preference_within_coverage(
    candidates: &mut [Candidate],
    raw_len: usize,
    evidence: &[crate::protocol::lexical::preference::UserPreferenceEvidence],
) {
    use std::collections::HashMap;
    let mut ranks: HashMap<&str, (u8, f32)> = HashMap::new();
    for item in evidence {
        let rank = match item.preference_kind {
            crate::protocol::lexical::preference::PreferenceKind::Pinned => 2u8,
            crate::protocol::lexical::preference::PreferenceKind::Preferred => 1u8,
            crate::protocol::lexical::preference::PreferenceKind::Learned => continue,
        };
        let slot = ranks.entry(item.surface.as_str()).or_insert((0, 0.0));
        *slot = (slot.0.max(rank), slot.1.max(item.score));
    }
    if ranks.is_empty() || candidates.len() < 2 {
        return;
    }
    let mut start = 0usize;
    while start < candidates.len() {
        let coverage = coverage_key(&candidates[start], raw_len);
        let mut end = start + 1;
        while end < candidates.len() && coverage_key(&candidates[end], raw_len) == coverage {
            end += 1;
        }
        candidates[start..end].sort_by(|a, b| {
            let left = ranks.get(a.text.as_str()).copied().unwrap_or((0, 0.0));
            let right = ranks.get(b.text.as_str()).copied().unwrap_or((0, 0.0));
            right.0.cmp(&left.0).then(
                right
                    .1
                    .partial_cmp(&left.1)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
        });
        start = end;
    }
}

fn coverage_key(candidate: &Candidate, raw_len: usize) -> u8 {
    let end = if candidate.consumed_end == 0 {
        raw_len
    } else {
        candidate.consumed_end
    };
    decode_policy::coverage_rank_key(
        end,
        raw_len,
        &candidate.text,
        candidate.word_count,
        candidate.has_multi_char_word,
        candidate.singles_confident,
        candidate.weight as f64,
        0.0,
        false,
    )
}

pub(crate) struct CandidateRanker;

impl CandidateRanker {
    #[cfg(test)]
    pub(crate) fn rank(request: CandidateRankRequest<'_>) -> Vec<Candidate> {
        Self::rank_with_trace(request).0
    }

    pub(crate) fn rank_with_trace(
        request: CandidateRankRequest<'_>,
    ) -> (Vec<Candidate>, RankTrace) {
        Self::rank_with_trace_params(request, RecentUsageParams::default())
    }

    pub(crate) fn rank_with_trace_params(
        request: CandidateRankRequest<'_>,
        recent_params: RecentUsageParams,
    ) -> (Vec<Candidate>, RankTrace) {
        let CandidateRankRequest {
            candidates,
            raw,
            scheme,
            habit,
            history_candidates,
            recent_usage,
            userdict,
            sentence_slot,
            continuation,
        } = request;

        let history_texts: HashSet<String> =
            history_candidates.iter().map(|c| c.text.clone()).collect();
        let userdict_texts: HashSet<String> = userdict.iter().map(|c| c.text.clone()).collect();
        let sentence_text = sentence_slot.as_ref().map(|c| c.text.clone());
        let continuation_text = continuation.map(|tail| continuation_slot(tail, raw.len()).text);

        let mut base = decode_policy::rerank_preserving_coverage(candidates, raw.len());
        // P2：近期使用是 Base 内的软特征；先于 habit（显式改选）应用，
        // 与旧 Memory 在管线中的位置一致，避免近期特征盖过用户显式纠正。
        let recent_boosts = apply_recent_usage_with(&mut base, raw, &recent_usage, recent_params);
        if let Some(habit) = habit {
            // 全单字候选页：ROW2 保持词库基础序；习惯偏好改走建议区（到达序）。
            let all_single_char =
                !base.is_empty() && base.iter().all(|c| c.text.chars().count() == 1);
            if !all_single_char {
                habit.reorder_scoped(scheme, raw, &mut base);
            }
            habit.reorder_prefixes_scoped(scheme, raw, &mut base);
        }

        let base_ranks: HashMap<String, usize> = base
            .iter()
            .enumerate()
            .map(|(i, c)| (c.text.clone(), i))
            .collect();
        let base_scores: HashMap<String, f32> =
            base.iter().map(|c| (c.text.clone(), c.weight)).collect();

        struct Ranked {
            candidate: Candidate,
            tier: RankTier,
            coverage: u8,
            evidence: f32,
        }
        let policy = CandidatePolicy::default();
        let base_len = base.len().max(1);
        let insert_supplement = |ranked: &mut Vec<Ranked>, candidate: Candidate, tier: RankTier| {
            let coverage = coverage_key(&candidate, raw.len());
            let evidence = policy.evidence(&candidate, tier);
            let position = ranked
                .iter()
                .position(|existing| {
                    existing.coverage > coverage
                        || (existing.coverage == coverage && existing.evidence < evidence)
                })
                .unwrap_or(ranked.len());
            ranked.insert(
                position,
                Ranked {
                    candidate,
                    tier,
                    coverage,
                    evidence,
                },
            );
        };
        let mut ranked: Vec<Ranked> = base
            .into_iter()
            .enumerate()
            .map(|(order, candidate)| Ranked {
                coverage: coverage_key(&candidate, raw.len()),
                evidence: 1.0 - order as f32 / base_len as f32,
                candidate,
                tier: RankTier::Base,
            })
            .collect();

        if let Some(mut slot) = sentence_slot {
            if scheme == InputScheme::FullPinyin
                && slot.syllable_ends.is_empty()
                && (slot.consumed_end == 0 || slot.consumed_end == raw.len())
            {
                slot.syllable_ends =
                    crate::foundation::syllables::han_aligned_syllable_ends(raw, &slot.text);
            }
            if let Some(existing) = ranked.iter_mut().find(|r| r.candidate.text == slot.text) {
                existing.tier = RankTier::Sentence;
                if existing.candidate.syllable_ends.is_empty() && !slot.syllable_ends.is_empty() {
                    existing.candidate.syllable_ends = slot.syllable_ends;
                }
            } else {
                insert_supplement(&mut ranked, slot, RankTier::Sentence);
            }
        }

        for (order, mut candidate) in history_candidates.into_iter().enumerate() {
            if let Some(existing) = ranked
                .iter_mut()
                .find(|r| r.candidate.text == candidate.text)
            {
                if existing.candidate.syllable_ends.is_empty()
                    && !candidate.syllable_ends.is_empty()
                {
                    existing.candidate.syllable_ends = candidate.syllable_ends;
                }
                continue;
            }
            // 单次选择不单独占 History tier；低权重历史不能压过当前解码。
            if candidate.weight < HISTORY_MIN_COMMIT_COUNT {
                continue;
            }
            let _ = order;
            if scheme == InputScheme::FullPinyin
                && candidate.syllable_ends.is_empty()
                && (candidate.consumed_end == 0 || candidate.consumed_end == raw.len())
            {
                candidate.syllable_ends =
                    crate::foundation::syllables::han_aligned_syllable_ends(raw, &candidate.text);
            }
            insert_supplement(&mut ranked, candidate, RankTier::History);
        }

        if let Some(tail) = continuation {
            let mut slot = continuation_slot(tail, raw.len());
            if scheme == InputScheme::FullPinyin {
                slot.syllable_ends =
                    crate::foundation::syllables::han_aligned_syllable_ends(raw, tail);
            }
            if let Some(existing) = ranked.iter_mut().find(|r| r.candidate.text == slot.text) {
                existing.tier = RankTier::Continuation;
                if existing.candidate.syllable_ends.is_empty() && !slot.syllable_ends.is_empty() {
                    existing.candidate.syllable_ends = slot.syllable_ends;
                }
            } else {
                // Continuation is explicit composition structure (the residual
                // tail after a clause commit), not a source tier. Keep it as the
                // structural first slot so the panel and Space target agree.
                ranked.insert(
                    0,
                    Ranked {
                        candidate: slot,
                        tier: RankTier::Continuation,
                        coverage: 0,
                        evidence: f32::MAX,
                    },
                );
            }
        }

        for (order, mut candidate) in userdict.into_iter().enumerate() {
            if scheme == InputScheme::FullPinyin
                && candidate.syllable_ends.is_empty()
                && (candidate.consumed_end == 0 || candidate.consumed_end == raw.len())
            {
                candidate.syllable_ends =
                    crate::foundation::syllables::han_aligned_syllable_ends(raw, &candidate.text);
            }
            if let Some(existing) = ranked
                .iter_mut()
                .find(|r| r.candidate.text == candidate.text)
            {
                existing.tier = RankTier::UserDict;
                let _ = order;
                existing.candidate.source = CandidateSource::UserDict;
                existing.candidate.provenance = candidate.provenance;
                if existing.candidate.syllable_ends.is_empty()
                    && !candidate.syllable_ends.is_empty()
                {
                    existing.candidate.syllable_ends = candidate.syllable_ends;
                }
            } else {
                let _ = order;
                insert_supplement(&mut ranked, candidate, RankTier::UserDict);
            }
        }

        let trace = RankTrace {
            policy_version: RANK_POLICY_VERSION,
            raw_len: raw.len(),
            entries: ranked
                .iter()
                .enumerate()
                .map(|(final_rank, r)| RankTraceEntry {
                    text: r.candidate.text.clone(),
                    tier: r.tier,
                    source: r.candidate.source,
                    provenance: r.candidate.provenance,
                    base_rank: base_ranks.get(&r.candidate.text).copied(),
                    base_score: base_scores
                        .get(&r.candidate.text)
                        .copied()
                        .unwrap_or(r.candidate.weight),
                    final_rank,
                    recent_usage_boost: recent_boosts
                        .get(&r.candidate.text)
                        .copied()
                        .unwrap_or(0.0),
                    candidate_evidence: r.evidence,
                    features: RankFeatures {
                        history_available: history_texts.contains(&r.candidate.text),
                        userdict: userdict_texts.contains(&r.candidate.text),
                        sentence: sentence_text.as_deref() == Some(r.candidate.text.as_str()),
                        continuation: continuation_text.as_deref()
                            == Some(r.candidate.text.as_str()),
                        recent_usage: recent_boosts.contains_key(&r.candidate.text),
                    },
                })
                .collect(),
        };
        (ranked.into_iter().map(|r| r.candidate).collect(), trace)
    }
}

pub(crate) fn continuation_slot(text: &str, raw_len: usize) -> Candidate {
    let chars = text.chars().count();
    Candidate::new(text, f32::MAX, CandidateSource::Viterbi, chars)
        .with_word_count(if chars <= 1 { 1 } else { 2 })
        .with_consumed_end(raw_len)
        .with_multi_char_word(chars >= 2)
        .with_head(raw_len, chars)
}

#[cfg(test)]
pub(crate) fn place_at_front(cands: &mut Vec<Candidate>, slot: Candidate) {
    if slot.text.is_empty() {
        return;
    }
    if let Some(i) = cands.iter().position(|c| c.text == slot.text) {
        if i > 0 {
            let chosen = cands.remove(i);
            cands.insert(0, chosen);
        }
        return;
    }
    cands.insert(0, slot);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::Candidate;

    struct Habit(&'static str);
    impl SegmentHabitService for Habit {
        fn record(&self, _key: &str, _surface: &str, _now_ms: u64) {}
        fn reorder(&self, _key: &str, candidates: &mut Vec<Candidate>) {
            if let Some(pos) = candidates.iter().position(|c| c.text == self.0) {
                let c = candidates.remove(pos);
                candidates.insert(0, c);
            }
        }
    }

    fn candidate(text: &str) -> Candidate {
        Candidate::new(text.to_string(), 1.0, CandidateSource::Viterbi, 2).with_consumed_end(2)
    }

    fn golden(request: CandidateRankRequest<'_>) -> String {
        let (_, trace) = CandidateRanker::rank_with_trace(request);
        let mut out = format!(
            "policy={} raw_len={}\n",
            trace.policy_version, trace.raw_len
        );
        for e in &trace.entries {
            let score = if e.base_score > 1e30 {
                "MAX".to_string()
            } else {
                format!("{:.2}", e.base_score)
            };
            out.push_str(&format!(
                "{} {} {:?} {:?} {:?} base_rank={:?} score={} H{}U{}S{}C{}\n",
                e.final_rank,
                e.text,
                e.tier,
                e.source,
                e.provenance,
                e.base_rank,
                score,
                u8::from(e.features.history_available),
                u8::from(e.features.userdict),
                u8::from(e.features.sentence),
                u8::from(e.features.continuation),
            ));
        }
        out
    }

    #[test]
    fn golden_base_only() {
        let out = golden(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            out,
            "policy=4 raw_len=2\n\
             0 甲 Base Viterbi Lexical base_rank=Some(0) score=1.00 H0U0S0C0\n\
             1 乙 Base Viterbi Lexical base_rank=Some(1) score=1.00 H0U0S0C0\n"
        );
    }

    fn full_candidate(text: &str, weight: f32, source: CandidateSource) -> Candidate {
        Candidate::new(text.to_string(), weight, source, 2)
            .with_consumed_end(2)
            .with_word_count(2)
            .with_multi_char_word(true)
    }

    fn request_with_supplements(
        candidates: Vec<Candidate>,
        history: Vec<Candidate>,
        userdict: Vec<Candidate>,
        sentence: Option<Candidate>,
    ) -> CandidateRankRequest<'static> {
        CandidateRankRequest {
            candidates,
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: history,
            recent_usage: Vec::new(),
            userdict,
            sentence_slot: sentence,
            continuation: None,
        }
    }

    #[test]
    fn preference_reorders_only_within_same_coverage() {
        use crate::protocol::lexical::preference::{
            PreferenceKind, PreferenceScope, PreferenceSource, UserPreferenceEvidence,
        };
        let mut candidates = vec![
            Candidate::new("甲", 3.0, CandidateSource::Viterbi, 2).with_consumed_end(2),
            Candidate::new("乙", 2.0, CandidateSource::Viterbi, 2).with_consumed_end(2),
            Candidate::new("丙", 1.0, CandidateSource::Viterbi, 1).with_consumed_end(1),
        ];
        let evidence = vec![UserPreferenceEvidence {
            lexical_identity: "ni#乙".into(),
            preference_kind: PreferenceKind::Preferred,
            scope: PreferenceScope::Key {
                scheme: InputScheme::FullPinyin,
                canonical_key: "ni".into(),
            },
            surface: "乙".into(),
            score: 9.0,
            source: PreferenceSource::ExplicitPrefer,
            updated_at_ms: 1,
        }];
        apply_preference_within_coverage(&mut candidates, 2, &evidence);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["乙", "甲", "丙"],
            "preferred 只能在同 coverage 内重排"
        );
    }

    #[test]
    fn pinned_reorders_within_its_coverage_group() {
        use crate::protocol::lexical::preference::{
            PreferenceKind, PreferenceScope, PreferenceSource, UserPreferenceEvidence,
        };
        let mut candidates = vec![
            Candidate::new("甲", 3.0, CandidateSource::Viterbi, 2).with_consumed_end(2),
            Candidate::new("乙", 2.0, CandidateSource::Viterbi, 2).with_consumed_end(2),
            Candidate::new("丙", 1.0, CandidateSource::Viterbi, 1).with_consumed_end(1),
        ];
        let evidence = vec![UserPreferenceEvidence {
            lexical_identity: "ni#乙".into(),
            preference_kind: PreferenceKind::Pinned,
            scope: PreferenceScope::Key {
                scheme: InputScheme::FullPinyin,
                canonical_key: "ni".into(),
            },
            surface: "乙".into(),
            score: 1.0,
            source: PreferenceSource::ExplicitPin,
            updated_at_ms: 1,
        }];
        apply_preference_within_coverage(&mut candidates, 2, &evidence);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["乙", "甲", "丙"],
            "pinned 同 coverage 内优先，不跨 partial 组"
        );
    }

    #[test]
    fn protected_is_availability_not_ranking_boost() {
        let plain = candidate("甲");
        let mut protected = candidate("乙");
        protected.sentence_axis.protected = true;
        let ranked = CandidateRanker::rank(CandidateRankRequest {
            candidates: vec![plain, protected],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            ranked.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["甲", "乙"],
            "protected 只保护过滤，不得改变排序"
        );
    }

    #[test]
    fn candidate_policy_userdict_is_supplement_not_top_tier() {
        let out = CandidateRanker::rank(request_with_supplements(
            vec![
                full_candidate("甲", 2.0, CandidateSource::Viterbi),
                full_candidate("乙", 1.0, CandidateSource::Viterbi),
            ],
            Vec::new(),
            vec![full_candidate("用户词", 50.0, CandidateSource::UserDict)],
            None,
        ));
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["甲", "乙", "用户词"],
            "UserDict 是词法补充，不得跳过硬词序"
        );
    }

    #[test]
    fn candidate_policy_history_is_recalled_without_hard_tier() {
        let out = CandidateRanker::rank(request_with_supplements(
            vec![full_candidate("甲", 2.0, CandidateSource::Viterbi)],
            vec![full_candidate("历史", 2.0, CandidateSource::History)],
            Vec::new(),
            None,
        ));
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["甲", "历史"],
            "History 仍召回，但不得抢 Base 首槽"
        );
    }

    #[test]
    fn candidate_policy_sentence_does_not_steal_existing_order() {
        let out = CandidateRanker::rank(request_with_supplements(
            vec![
                full_candidate("乙", 2.0, CandidateSource::Viterbi),
                full_candidate("甲", 1.0, CandidateSource::Viterbi),
            ],
            Vec::new(),
            Vec::new(),
            Some(full_candidate("甲", 1.0, CandidateSource::Viterbi)),
        ));
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["乙", "甲"],
            "Sentence supplement 不得把已有候选挪到首槽"
        );
    }

    #[test]
    fn candidate_policy_supplement_coverage_can_precede_partial_base() {
        let mut partial = Candidate::new("己".to_string(), 1.0, CandidateSource::Viterbi, 1);
        partial = partial.with_consumed_end(1).with_word_count(1);
        let out = CandidateRanker::rank(request_with_supplements(
            vec![partial],
            Vec::new(),
            vec![full_candidate("用户词", 50.0, CandidateSource::UserDict)],
            None,
        ));
        assert_eq!(
            out.first().map(|c| c.text.as_str()),
            Some("用户词"),
            "supplement 按自身 coverage 插入，只允许覆盖更差的 partial Base"
        );
    }

    #[test]
    fn golden_tier_order() {
        let out = golden(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: Some(&Habit("乙")),
            history_candidates: vec![Candidate::new(
                "历史".to_string(),
                2.0,
                CandidateSource::History,
                2,
            )
            .with_consumed_end(2)],
            recent_usage: Vec::new(),
            userdict: vec![Candidate::new(
                "用户词".to_string(),
                50.0,
                CandidateSource::UserDict,
                2,
            )
            .with_consumed_end(2)],
            sentence_slot: Some(candidate("甲")),
            continuation: Some("续"),
        });
        // 全单字页不再被 habit 重排：甲保持 base_rank=0；乙仍在 Base。
        assert_eq!(
            out,
            "policy=4 raw_len=2\n\
             0 续 Continuation Viterbi Lexical base_rank=None score=MAX H0U0S0C1\n\
             1 甲 Sentence Viterbi Lexical base_rank=Some(0) score=1.00 H0U0S1C0\n\
             2 乙 Base Viterbi Lexical base_rank=Some(1) score=1.00 H0U0S0C0\n\
             3 用户词 UserDict UserDict Lexical base_rank=None score=50.00 H0U1S0C0\n\
             4 历史 History History Lexical base_rank=None score=2.00 H1U0S0C0\n"
        );
    }

    #[test]
    fn single_commit_history_is_not_promoted() {
        let out = golden(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: vec![Candidate::new(
                "历史".to_string(),
                1.0,
                CandidateSource::History,
                2,
            )
            .with_consumed_end(2)],
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert!(
            !out.contains("历史 History"),
            "单次历史不得进入 History tier: {out}"
        );
    }

    #[test]
    fn golden_habit_only() {
        // 多字候选仍接受段习惯重排；单字页改走建议区，见 single_char_page_skips_habit_reorder。
        let out = golden(CandidateRankRequest {
            candidates: vec![candidate("你好"), candidate("泥壕")],
            raw: "nihao",
            scheme: InputScheme::FullPinyin,
            habit: Some(&Habit("泥壕")),
            history_candidates: Vec::new(),
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            out,
            "policy=4 raw_len=5\n\
             0 泥壕 Base Viterbi Lexical base_rank=Some(0) score=1.00 H0U0S0C0\n\
             1 你好 Base Viterbi Lexical base_rank=Some(1) score=1.00 H0U0S0C0\n"
        );
    }

    #[test]
    fn single_char_page_skips_habit_reorder() {
        let out = golden(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: Some(&Habit("乙")),
            history_candidates: Vec::new(),
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            out,
            "policy=4 raw_len=2\n\
             0 甲 Base Viterbi Lexical base_rank=Some(0) score=1.00 H0U0S0C0\n\
             1 乙 Base Viterbi Lexical base_rank=Some(1) score=1.00 H0U0S0C0\n",
            "全单字页保持词库序；习惯偏好不改 ROW2"
        );
    }

    #[test]
    fn ranker_owns_explicit_final_order() {
        let userdict =
            vec![
                Candidate::new("用户词".to_string(), 50.0, CandidateSource::UserDict, 2)
                    .with_consumed_end(2),
            ];
        let (out, trace) = CandidateRanker::rank_with_trace(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "ni",
            scheme: InputScheme::FullPinyin,
            habit: Some(&Habit("乙")),
            history_candidates: vec![Candidate::new(
                "历史".to_string(),
                2.0,
                CandidateSource::History,
                2,
            )
            .with_consumed_end(2)],
            recent_usage: Vec::new(),
            userdict,
            sentence_slot: Some(candidate("甲")),
            continuation: Some("续"),
        });
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["续", "甲", "乙", "用户词", "历史"],
            "P3-C：base/coverage 先于 supplement，来源不再跳队"
        );
        assert_eq!(out[3].source, CandidateSource::UserDict);
        assert_eq!(out[4].source, CandidateSource::History);
        assert_eq!(
            trace.entries.iter().map(|e| e.tier).collect::<Vec<_>>(),
            vec![
                RankTier::Continuation,
                RankTier::Sentence,
                RankTier::Base,
                RankTier::UserDict,
                RankTier::History,
            ]
        );
        assert_eq!(trace.policy_version, RANK_POLICY_VERSION);
        assert_eq!(trace.raw_len, 2);
        assert!(trace.entries[3].features.userdict);
        assert!(trace.entries[3].userdict_provenance_is_lexical());
        assert!(trace.entries[0].features.continuation);
        assert!(trace.entries[4].features.history_available);
        assert!(trace.entries[1].features.sentence);
        assert_eq!(trace.entries[1].final_rank, 1);
        // 全单字页跳过 habit 重排：甲仍为 base_rank 0。
        assert_eq!(trace.entries[1].base_rank, Some(0));
    }

    impl RankTraceEntry {
        fn userdict_provenance_is_lexical(&self) -> bool {
            self.provenance == CandidateProvenance::Lexical
        }
    }

    fn recent_sample(key: &str, surface: &str, score: f32) -> RecentUsageSample {
        RecentUsageSample {
            key: key.to_string(),
            surface: surface.to_string(),
            score,
        }
    }

    #[test]
    fn recent_usage_boosts_base_and_is_traced() {
        let (out, trace) = CandidateRanker::rank_with_trace(CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw: "Ni",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage: vec![recent_sample("ni", "乙", 1.0)],
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["乙", "甲"],
            "近期使用可重排 Base 候选"
        );
        let entry = trace
            .entries
            .iter()
            .find(|e| e.text == "乙")
            .expect("乙 in trace");
        assert!(entry.features.recent_usage);
        assert_eq!(entry.final_rank, 0);
        assert!(
            (entry.recent_usage_boost - RECENT_USAGE_BETA * 2.0_f32.ln()).abs() < 1e-5,
            "β·ln(1+u_eff)"
        );
        assert_eq!(trace.policy_version, RANK_POLICY_VERSION);
    }

    #[test]
    fn recent_usage_is_canonical_key_scoped_and_capped() {
        let request = |samples: Vec<RecentUsageSample>, raw: &'static str| CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙")],
            raw,
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage: samples,
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        };
        // 不同 key 不生效（即便 surface 相同）。
        let (_, trace) = CandidateRanker::rank_with_trace(request(
            vec![recent_sample("nihao", "乙", 1.0)],
            "ni",
        ));
        assert!(trace
            .entries
            .iter()
            .all(|e| e.recent_usage_boost == 0.0 && !e.features.recent_usage));

        // 大 u_eff 截断到 U_max。
        let (_, trace) = CandidateRanker::rank_with_trace(request(
            vec![recent_sample("ni", "乙", 1_000.0)],
            "ni",
        ));
        let entry = trace.entries.iter().find(|e| e.text == "乙").unwrap();
        assert!((entry.recent_usage_boost - RECENT_USAGE_U_MAX).abs() < 1e-6);
    }

    #[test]
    fn habit_preference_wins_over_recent_usage() {
        let (out, trace) = CandidateRanker::rank_with_trace(CandidateRankRequest {
            candidates: vec![candidate("你好"), candidate("泥壕")],
            raw: "nihao",
            scheme: InputScheme::FullPinyin,
            habit: Some(&Habit("你好")),
            history_candidates: Vec::new(),
            recent_usage: vec![recent_sample("nihao", "泥壕", 10.0)],
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["你好", "泥壕"],
            "多字页：显式改选（Habit）必须压过近期使用"
        );
        let entry = trace.entries.iter().find(|e| e.text == "泥壕").unwrap();
        assert!(entry.recent_usage_boost > 0.0, "trace 保留被压过的 boost");
    }

    #[test]
    fn recent_usage_does_not_break_coverage_ordering() {
        use crate::foundation::candidate::CandidateSource;
        // 「zaici」：全长整词「再次」覆盖 5 字节；「在/再」只覆盖首音节 3 字节。
        // 近期使用给「在」加软分，但不得把全长整词挤下槽 0——否则投影层会退化到
        // PerCharFirstSlot，整个候选窗只剩「zai」单字（排查：zaici 只剩首音节候选字）。
        let full = Candidate::new("再次", -0.24, CandidateSource::Viterbi, 2)
            .with_word_count(1)
            .with_consumed_end(5)
            .with_multi_char_word(true);
        let zai = Candidate::new("在", 0.28, CandidateSource::Viterbi, 1)
            .with_word_count(1)
            .with_consumed_end(3);
        let zai_2 = Candidate::new("再", 0.28, CandidateSource::Viterbi, 1)
            .with_word_count(1)
            .with_consumed_end(3);
        let (out, _trace) = CandidateRanker::rank_with_trace(CandidateRankRequest {
            candidates: vec![full, zai, zai_2],
            raw: "zaici",
            scheme: InputScheme::FullPinyin,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage: vec![recent_sample("zaici", "在", 1.0)],
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        });
        let texts: Vec<&str> = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts[0], "再次",
            "全长整词不得被近期使用挤下槽 0: {texts:?}"
        );
    }

    #[test]
    fn rank_is_deterministic_across_schemes_without_habit() {
        let request = |scheme| CandidateRankRequest {
            candidates: vec![candidate("甲"), candidate("乙"), candidate("丙")],
            raw: "ni",
            scheme,
            habit: None,
            history_candidates: vec![Candidate::new(
                "历史".to_string(),
                2.0,
                CandidateSource::History,
                2,
            )
            .with_consumed_end(2)],
            recent_usage: Vec::new(),
            userdict: Vec::new(),
            sentence_slot: Some(candidate("甲")),
            continuation: None,
        };
        let full = CandidateRanker::rank(request(InputScheme::FullPinyin));
        let abbrev = CandidateRanker::rank(request(InputScheme::Abbreviation));
        let full_again = CandidateRanker::rank(request(InputScheme::FullPinyin));
        let texts = |v: &[Candidate]| v.iter().map(|c| c.text.clone()).collect::<Vec<_>>();
        assert_eq!(
            texts(&full),
            texts(&abbrev),
            "无 habit 时 scheme 不应改变顺序"
        );
        assert_eq!(texts(&full), texts(&full_again), "同一策略/输入必须确定");
    }
}
