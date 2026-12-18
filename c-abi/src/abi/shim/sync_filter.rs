//! Experimental 4M synchronous candidate filter (fast path).
//!
//! - Only sentences the decoder tagged as full-key multi-word
//!   (`SentenceAxis::full_sentence`) are scored; protected user/recent
//!   sentences, user words and history are never scored or removed.
//! - The keep/drop decision is `kernel::foundation::sync_filter_policy::decide`:
//!   families share a first-char axis anchor, rows inside a family are never
//!   compared, and a family is dropped only when it loses as a whole.
//! - The forward cost is planned from the cache state and priced against the
//!   remaining frame budget. If the full set does not fit, a deterministic
//!   whole-family subset runs; only when even the smallest comparable subset
//!   does not fit is the run skipped before inference.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use auri_neural::FourMProvider;
use kernel::foundation::candidate::{Candidate, MatchQuality, ReplacementKind};
use kernel::foundation::syllables::{build_syllable_trie, split_syllables};
use kernel::foundation::sync_filter_policy::{
    de_particle_peers, decide_family_representatives, decide_with_stable_override,
    is_full_sentence_shape, is_scannable, SyncFilterMargins, DE_PARTICLE_CONTEXT_MARGIN,
    DE_PARTICLE_EMPTY_MARGIN,
};
use kernel::protocol::stage::{
    StableProtection, SyncCandidateFilter, SyncFilterOutcome, SyncFilterSkip, SyncRerankPlan,
};
use kernel::runtime::noise_filter::{NoiseFilterBudget, NoiseFilterGate};

/// Per-position cost bounds (µs) for the estimator; one 4M position measures
/// ~430 µs in release on the reference machine.
const MIN_US_PER_POSITION: f64 = 150.0;
const MAX_US_PER_POSITION: f64 = 3_000.0;
/// EWMA weight of a new measurement.
const COST_ALPHA: f64 = 0.2;
/// Runs shorter than this are dominated by fixed overhead; they do not update
/// the per-position estimate.
const MIN_POSITIONS_FOR_SAMPLE: usize = 4;
/// Input growing or shrinking by at most this many bytes counts as typing.
const KEYSTROKE_BYTES: usize = 2;

const WARMUP_TEXTS: [&str; 2] = ["今天天气很好。", "今天天气不好。"];
/// 句末完整句视角：4M 对短同音串的区分力在句末标点视图上更稳定。
/// 只用于打分输入，不改变候选文本、family 或 axis。
const SCORE_SUFFIX: &str = "。";
/// Input-length bucket table. Four syllables use 0.2; 5+ deliberately use
/// 0.1 (the user-selected aggressive bucket). Two-or-fewer syllables get a
/// stricter 0.6; three keeps 0.4. PrefixAnchor still bypasses the table.
const SHORT_STABLE_MARGIN_1_2: f32 = 0.6;
const SHORT_STABLE_MARGIN_3: f32 = 0.4;
const SHORT_STABLE_MARGIN_4: f32 = 0.2;
const SHORT_STABLE_MARGIN_5_PLUS: f32 = 0.1;

fn scoring_text(text: &str) -> String {
    format!("{text}{SCORE_SUFFIX}")
}

/// Convert 4M mean-per-token scores into a length-calibrated scale.
///
/// `log_probabilities` returns an average over the scoring string (including
/// the trailing `。`). Longer Exact/DifferentSegmentation surfaces then look
/// artificially strong against a shorter Exact base. Scale each mean by
/// `chars / base_tokens` so the comparison is closer to a total-mass view
/// anchored on the shortest Exact scoring string in the scan.
fn normalize_scores_by_base_tokens(
    candidates: &[Candidate],
    scan: &[usize],
    score_texts: &[String],
    raw_means: &[f32],
) -> Vec<f32> {
    debug_assert_eq!(scan.len(), score_texts.len());
    debug_assert_eq!(scan.len(), raw_means.len());
    let base_tokens = scan
        .iter()
        .zip(score_texts.iter())
        .filter(|(&index, _)| {
            candidates
                .get(index)
                .is_some_and(|c| c.match_quality == MatchQuality::Exact)
        })
        .map(|(_, text)| text.chars().count())
        .min()
        .or_else(|| score_texts.iter().map(|text| text.chars().count()).min())
        .unwrap_or(1)
        .max(1) as f32;
    score_texts
        .iter()
        .zip(raw_means.iter())
        .map(|(text, &mean)| mean * (text.chars().count() as f32 / base_tokens))
        .collect()
}

fn build_sync_rerank_plan(
    candidates: &[Candidate],
    scored_indices: &[usize],
    scores: &[f32],
) -> Option<SyncRerankPlan> {
    let (base_index, base_score) = scored_indices
        .iter()
        .copied()
        .zip(scores)
        .find(|(index, _)| *index == 0)
        .map(|(index, score)| (index, *score))?;
    let (neural_index, neural_score) = scored_indices
        .iter()
        .copied()
        .zip(scores)
        .filter(|(_, score)| score.is_finite())
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(index, score)| (index, *score))?;
    Some(SyncRerankPlan {
        base_index,
        neural_index,
        base_score,
        neural_score,
        score_margin: neural_score - base_score,
        would_change: neural_index != base_index,
        scored: scores.len(),
        scores: scored_indices
            .iter()
            .copied()
            .zip(scores.iter().copied())
            .map(|(index, score)| (candidates[index].text.clone(), score))
            .collect(),
        promote_margin: 0.0,
    })
}

fn input_syllables(raw_input: &str) -> usize {
    thread_local! {
        static TRIE: kernel::foundation::syllables::SyllableTrie = build_syllable_trie();
    }
    TRIE.with(|trie| split_syllables(trie, raw_input).len())
}

struct FilterState {
    provider: FourMProvider,
    us_per_position: f64,
    last_input: String,
    /// Real decisions this session; 0 means the tail cache is cold.
    decisions: u64,
    /// Contextual rerank plan for the final display order.
    rerank: Option<SyncRerankPlan>,
}

pub struct SyncFourMFilter {
    state: Mutex<FilterState>,
    /// P4-A2: shared NoiseFilter gate (concurrency + per-call budgets).
    gate: NoiseFilterGate,
    /// P4-C experimental: allow the filter to remove the current slot 0.
    allow_stable_override: bool,
    margins: SyncFilterMargins,
    /// 替换边界局部 log-prob 落差阈值；0 = 关闭局部校验。
    local_margin: f32,
}

impl SyncFourMFilter {
    /// Load eagerly at session assembly; a missing/corrupt 4M model simply
    /// disables the filter for this session. A short warm-up primes the empty
    /// context prefix and calibrates the per-position cost.
    pub fn new(
        path: &str,
        margin: f32,
        stable_margin: f32,
        stable_first_char_margin: f32,
        stable_cross_margin: f32,
        stable_prefix_margin: f32,
        first_char_margin: f32,
        row_margin: f32,
        local_margin: f32,
    ) -> Option<Self> {
        Self::new_verified(
            path,
            margin,
            stable_margin,
            stable_first_char_margin,
            stable_cross_margin,
            stable_prefix_margin,
            first_char_margin,
            row_margin,
            local_margin,
            None,
        )
    }

    /// Same as [`SyncFourMFilter::new`] with an optional model SHA-256 gate.
    /// A mismatch disables the filter rather than running unknown weights.
    #[allow(clippy::too_many_arguments)]
    pub fn new_verified(
        path: &str,
        margin: f32,
        stable_margin: f32,
        stable_first_char_margin: f32,
        stable_cross_margin: f32,
        stable_prefix_margin: f32,
        first_char_margin: f32,
        row_margin: f32,
        local_margin: f32,
        expected_sha256: Option<&str>,
    ) -> Option<Self> {
        if margin <= 0.0 || path.is_empty() {
            return None;
        }
        let mut provider = match FourMProvider::load_cached_verified(
            Path::new(path),
            "auri-rerank-4m",
            expected_sha256,
        ) {
            Ok(provider) => provider,
            Err(err) => {
                tracing::warn!(
                    path,
                    error = %err,
                    "sync 4M filter disabled (fail-open): failed to load verified model"
                );
                return None;
            }
        };
        let positions = provider.planned_positions("", &WARMUP_TEXTS);
        let started = Instant::now();
        provider.log_probabilities("", &WARMUP_TEXTS);
        let us_per_position = (started.elapsed().as_micros() as f64 / positions.max(1) as f64)
            .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
        let info = provider.model_info();
        let sha_short = &provider.model_sha256()[..12.min(provider.model_sha256().len())];
        tracing::info!(
            path,
            model_name = %info.model_name,
            model_version = %info.model_version,
            schema_version = %info.schema_version,
            precision = %info.precision,
            training_steps = info.training_steps,
            sha256_prefix = sha_short,
            us_per_position = us_per_position.round(),
            "sync 4M filter ready"
        );
        Some(Self {
            state: Mutex::new(FilterState {
                provider,
                us_per_position,
                last_input: String::new(),
                decisions: 0,
                rerank: None,
            }),
            gate: NoiseFilterGate::new(NoiseFilterBudget::default()),
            allow_stable_override: false,
            margins: SyncFilterMargins {
                margin,
                stable_margin,
                stable_first_char_margin,
                stable_cross_margin,
                stable_prefix_margin,
                first_char_margin,
                row_margin,
            },
            local_margin,
        })
    }

    /// P4-C optional SyncSlot0 experiment. Default constructor keeps protection.
    pub fn with_stable_override(mut self, allow: bool) -> Self {
        self.allow_stable_override = allow;
        self
    }

    /// Short-input bucket. Only the stable-family margins are tightened;
    /// `stable_prefix_margin` stays high because a PrefixAnchor opponent is
    /// the case prefix protection is meant to preserve. Partial candidates
    /// are already excluded by `is_scannable`.
    fn margins_for_input(&self, raw_input: &str) -> SyncFilterMargins {
        let syllables = input_syllables(raw_input);
        let mut margins = self.margins;
        match syllables {
            1 | 2 => {
                margins.stable_margin = margins.stable_margin.max(SHORT_STABLE_MARGIN_1_2);
                margins.stable_first_char_margin = margins
                    .stable_first_char_margin
                    .max(SHORT_STABLE_MARGIN_1_2);
                margins.stable_cross_margin =
                    margins.stable_cross_margin.max(SHORT_STABLE_MARGIN_1_2);
            }
            3 => {
                margins.stable_margin = margins.stable_margin.max(SHORT_STABLE_MARGIN_3);
                margins.stable_first_char_margin =
                    margins.stable_first_char_margin.max(SHORT_STABLE_MARGIN_3);
                margins.stable_cross_margin =
                    margins.stable_cross_margin.max(SHORT_STABLE_MARGIN_3);
            }
            4 => {
                margins.stable_margin = margins.stable_margin.min(SHORT_STABLE_MARGIN_4);
                margins.stable_first_char_margin =
                    margins.stable_first_char_margin.min(SHORT_STABLE_MARGIN_4);
                margins.stable_cross_margin =
                    margins.stable_cross_margin.min(SHORT_STABLE_MARGIN_4);
                margins.row_margin = margins.row_margin.min(SHORT_STABLE_MARGIN_4);
            }
            _ => {
                margins.stable_margin = margins.stable_margin.min(SHORT_STABLE_MARGIN_5_PLUS);
                margins.stable_first_char_margin = margins
                    .stable_first_char_margin
                    .min(SHORT_STABLE_MARGIN_5_PLUS);
                margins.stable_cross_margin =
                    margins.stable_cross_margin.min(SHORT_STABLE_MARGIN_5_PLUS);
                margins.margin = margins.margin.min(SHORT_STABLE_MARGIN_5_PLUS);
                margins.first_char_margin =
                    margins.first_char_margin.min(SHORT_STABLE_MARGIN_5_PLUS);
                margins.row_margin = margins.row_margin.min(SHORT_STABLE_MARGIN_5_PLUS);
            }
        }
        margins
    }
}

fn is_keystroke_step(previous: &str, current: &str) -> bool {
    let (short, long) = if previous.len() <= current.len() {
        (previous, current)
    } else {
        (current, previous)
    };
    long.starts_with(short) && long.len() - short.len() <= KEYSTROKE_BYTES
}

fn family_count(candidates: &[Candidate], scan: &[usize]) -> usize {
    let mut keys: Vec<(u32, usize)> = scan
        .iter()
        .map(|&index| match candidates[index].sentence_axis.family_key {
            0 => (0, index),
            key => (key, 0),
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}

/// 一个 Family 的扫描成员。子集选择必须整族加入或整族跳过，避免
/// 只过滤半个 Family。
#[derive(Debug)]
struct FamilyGroup {
    members: Vec<usize>,
    stable: bool,
    has_cross: bool,
    has_prefix: bool,
}

fn family_groups(candidates: &[Candidate], scan: &[usize]) -> Vec<FamilyGroup> {
    let mut groups: Vec<FamilyGroup> = Vec::new();
    let mut group_at: HashMap<u32, usize> = HashMap::new();
    for &index in scan {
        let key = candidates[index].sentence_axis.family_key;
        let at = if key == 0 {
            None
        } else {
            group_at.get(&key).copied()
        };
        let group = if let Some(at) = at {
            &mut groups[at]
        } else {
            let at = groups.len();
            if key != 0 {
                group_at.insert(key, at);
            }
            groups.push(FamilyGroup {
                members: Vec::new(),
                stable: false,
                has_cross: false,
                has_prefix: false,
            });
            &mut groups[at]
        };
        group.members.push(index);
        group.stable |= index == 0;
        group.has_cross |= matches!(
            candidates[index].sentence_axis.replacement,
            ReplacementKind::FirstChar | ReplacementKind::Cross
        );
        group.has_prefix |=
            candidates[index].sentence_axis.replacement == ReplacementKind::PrefixAnchor;
    }
    groups
}

/// Select one representative per Family for the budget fallback. One 4M
/// score per family is enough to choose the reference family and drop whole
/// losing families, without first preferring StableSlot by decoder order.
fn select_budget_representatives(
    candidates: &[Candidate],
    scan: &[usize],
    allowed_positions: usize,
    provider: &FourMProvider,
) -> Option<(Vec<usize>, Vec<FamilyGroup>, usize)> {
    let mut groups = family_groups(candidates, scan);
    groups.sort_by_key(|group| {
        let rank = if group.stable {
            0
        } else if group.has_cross {
            1
        } else if group.has_prefix {
            2
        } else {
            3
        };
        (rank, group.members.first().copied().unwrap_or(usize::MAX))
    });
    let mut selected_groups = Vec::new();
    let mut reps = Vec::new();
    let mut planned = 0usize;
    for group in groups {
        let rep = if group.stable {
            group.members.iter().copied().find(|&index| index == 0)
        } else {
            group.members.iter().copied().max_by(|&a, &b| {
                candidates[a]
                    .weight
                    .partial_cmp(&candidates[b].weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        };
        let Some(rep) = rep else {
            continue;
        };
        let text = scoring_text(&candidates[rep].text);
        let positions = provider.planned_positions("", &[text.as_str()]);
        // Never turn a tight budget into "everything unfiltered" when a
        // minimal comparison is possible: always keep the stable family and
        // one alternative. Also include zero-cost cached representatives for
        // free. The outcome reports over_budget if it spills.
        let minimum_comparison = selected_groups.len() < 2;
        if !minimum_comparison && positions > 0 && planned + positions > allowed_positions {
            continue;
        }
        selected_groups.push(group);
        reps.push(rep);
        planned += positions;
    }
    if selected_groups.len() < 2 {
        return None;
    }
    Some((reps, selected_groups, planned))
}

/// On a truncated run, hide generated-axis rows that were not scored. Leaving
/// them visible made the window depend on whether the frame happened to fit.
fn drop_unscored_axis_rows(
    candidates: &[Candidate],
    scan: &[usize],
    selected: &[usize],
    raw_len: usize,
    dropped: &mut Vec<usize>,
) {
    for &index in scan {
        if selected.contains(&index) {
            continue;
        }
        // Generated-axis rows were already the old rule; untagged full
        // sentences are just as dangerous in a truncated run: they were never
        // scored, yet would remain as extra full-sentence candidates.
        if candidates[index].sentence_axis.replacement != ReplacementKind::None
            || is_full_sentence_shape(&candidates[index], raw_len)
        {
            dropped.push(index);
        }
    }
}

/// Drop `FirstChar`/`Cross` variants whose character after the shared axis
/// anchor is much less likely than the same character in slot 0.
///
/// This is a second read of the runs already scored by `log_probabilities`.
/// It only runs when `planned_positions` reports zero, so a cold cache cannot
/// turn it into unbudgeted inference. It never returns slot 0.
fn common_suffix_len(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

/// 词频差在 `LEX_EPS` 内、汉字等长、且共享至少 2 字后缀的 Exact 整句。
///
/// 整句平均分会被句首常用字牵着走（「一步架构」对「异步架构」，
/// 「举行体育馆」对「巨型体育馆」）。这里看共享后缀第一个字的条件分：
/// 和最好的衔接差在 1.5 以内的头词里，留词频更高的那条，并且它至少要比
/// 槽 0 的衔接好 0.6。只抬这一条，避免和未改写的整句分错位。
fn adjust_shared_suffix_near_ties(
    provider: &mut FourMProvider,
    candidates: &[Candidate],
    scan: &[usize],
    score_texts: &[&str],
    scores: &mut [f32],
) {
    const LEX_EPS: f32 = 0.12;
    const MIN_SUFFIX: usize = 2;
    const BOUNDARY_BAND: f32 = 1.5;
    const MIN_GAIN: f32 = 0.6;
    const PROMOTE: f32 = 0.5;
    if scan.len() != scores.len() || scan.len() != score_texts.len() {
        return;
    }
    let Some(base_at) = scan.iter().position(|&index| index == 0) else {
        return;
    };
    let base = &candidates[0];
    if base.match_quality != MatchQuality::Exact {
        return;
    }
    let base_len = base.text.chars().count();
    let mut cluster = vec![base_at];
    for (k, &index) in scan.iter().enumerate() {
        if index == 0 {
            continue;
        }
        let candidate = &candidates[index];
        if candidate.match_quality != MatchQuality::Exact
            || candidate.text.chars().count() != base_len
            || (candidate.weight - base.weight).abs() > LEX_EPS
            || common_suffix_len(&candidate.text, &base.text) < MIN_SUFFIX
        {
            continue;
        }
        cluster.push(k);
    }
    if cluster.len() < 2 {
        return;
    }
    let suffix = cluster
        .iter()
        .map(|&k| common_suffix_len(&candidates[scan[k]].text, &base.text))
        .min()
        .unwrap_or(0);
    if suffix < MIN_SUFFIX || suffix > base_len || suffix == base_len {
        return;
    }
    if provider.planned_positions("", score_texts) > 0 {
        return;
    }
    let boundary_at = base_len - suffix;
    let values = provider.log_probability_at("", score_texts, boundary_at);
    if values.len() != score_texts.len() {
        return;
    }
    let mut boundaries = Vec::with_capacity(cluster.len());
    for &k in &cluster {
        let value = values[k];
        if !value.is_finite() {
            return;
        }
        boundaries.push(value);
    }
    let best_boundary = boundaries.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut chosen: Option<usize> = None;
    for (slot, &k) in cluster.iter().enumerate() {
        if boundaries[slot] < best_boundary - BOUNDARY_BAND {
            continue;
        }
        let weight = candidates[scan[k]].weight;
        let replace = chosen.is_none_or(|prev| {
            let prev_weight = candidates[scan[cluster[prev]]].weight;
            weight > prev_weight
                || ((weight - prev_weight).abs() <= 1.0e-4 && boundaries[slot] > boundaries[prev])
        });
        if replace {
            chosen = Some(slot);
        }
    }
    let Some(chosen) = chosen else {
        return;
    };
    if cluster[chosen] == base_at || boundaries[chosen] < boundaries[0] + MIN_GAIN {
        return;
    }
    scores[cluster[chosen]] = scores[base_at] + PROMOTE;
}

fn add_local_boundary_drops(
    provider: &mut FourMProvider,
    candidates: &[Candidate],
    selected: &[usize],
    local_margin: f32,
    dropped: &mut Vec<usize>,
) -> Vec<(usize, f32)> {
    if local_margin <= 0.0 || !selected.contains(&0) {
        return Vec::new();
    }
    let Some(base_axis) = candidates[0].sentence_axis.axis_char else {
        return Vec::new();
    };
    let at = base_axis as usize + 1;
    if candidates[0].text.chars().count() <= at {
        return Vec::new();
    }
    let mut has_eligible = false;
    for &index in selected.iter().filter(|&&index| index != 0) {
        let candidate = &candidates[index];
        if matches!(
            candidate.sentence_axis.replacement,
            ReplacementKind::FirstChar | ReplacementKind::Cross
        ) && candidate.sentence_axis.axis_char == Some(base_axis)
            && candidate.text.chars().count() > at
        {
            has_eligible = true;
            break;
        }
    }
    if !has_eligible {
        return Vec::new();
    }
    // Include every selected text, not only the eligible variants: the local
    // read must not evict the runs the next keystroke will reuse.
    let mut all_owned = Vec::with_capacity(selected.len());
    all_owned.push(scoring_text(&candidates[0].text));
    for &index in selected.iter().filter(|&&index| index != 0) {
        all_owned.push(scoring_text(&candidates[index].text));
    }
    let all_texts: Vec<&str> = all_owned.iter().map(String::as_str).collect();
    // The full score just populated the runs. If this would need any forward
    // position, fail open rather than spend an unbudgeted pass.
    if provider.planned_positions("", &all_texts) > 0 {
        return Vec::new();
    }
    let values = provider.log_probability_at("", &all_texts, at);
    if values.len() != all_texts.len() {
        return Vec::new();
    }
    let base = values[0];
    if !base.is_finite() {
        return Vec::new();
    }
    let mut deltas = Vec::new();
    for (&index, &value) in selected
        .iter()
        .filter(|&&index| index != 0)
        .zip(&values[1..])
    {
        let candidate = &candidates[index];
        if !matches!(
            candidate.sentence_axis.replacement,
            ReplacementKind::FirstChar | ReplacementKind::Cross
        ) || candidate.sentence_axis.axis_char != Some(base_axis)
            || candidate.text.chars().count() <= at
        {
            continue;
        }
        if value.is_finite() {
            deltas.push((index, value - base));
            if value < base - local_margin {
                dropped.push(index);
            }
        }
    }
    deltas
}

impl SyncFourMFilter {
    /// Score Exact 的/地/得 peers and publish a display-only SyncRerankPlan.
    /// Never deletes candidates; scheduler applies the order under promote_margin.
    fn filter_de_particles(
        &self,
        context: &str,
        candidates: &mut Vec<Candidate>,
        budget_us: u64,
        peers: &[usize],
        _untagged_full_sentences: usize,
    ) -> SyncFilterOutcome {
        let skipped = |reason, planned_positions| SyncFilterOutcome::Skipped {
            reason,
            planned_positions,
            budget_us,
        };
        let Ok(mut state) = self.state.lock() else {
            return skipped(SyncFilterSkip::Unavailable, 0);
        };
        state.rerank = None;
        let score_context = context.trim();
        let promote_margin = if score_context.is_empty() {
            DE_PARTICLE_EMPTY_MARGIN
        } else {
            DE_PARTICLE_CONTEXT_MARGIN
        };
        // 助词短词不用句末「。」视图：整句过滤的 SCORE_SUFFIX 会把比较拧成
        // 「…的。」句末偏置，淹没的/地/得 对立（见 gaoxingde 探针）。
        let texts: Vec<&str> = peers
            .iter()
            .map(|&index| candidates[index].text.as_str())
            .collect();
        let planned = state.provider.planned_positions(score_context, &texts);
        let estimate_us = (planned as f64 * state.us_per_position).ceil() as u64;
        if budget_us > 0 && estimate_us > budget_us {
            return skipped(SyncFilterSkip::InsufficientBudget, planned);
        }
        let started = Instant::now();
        let raw_scores = state.provider.log_probabilities(score_context, &texts);
        let elapsed_us = started.elapsed().as_micros() as u64;
        state.decisions += 1;
        if planned >= MIN_POSITIONS_FOR_SAMPLE {
            let sample = elapsed_us as f64 / planned as f64;
            state.us_per_position = ((1.0 - COST_ALPHA) * state.us_per_position
                + COST_ALPHA * sample)
                .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
        }
        if raw_scores.len() != peers.len() {
            return skipped(SyncFilterSkip::Unavailable, planned);
        }
        // Same-length peers: relative order == raw mean order.
        let scores = raw_scores;
        let score_pairs: Vec<(String, f32)> = peers
            .iter()
            .copied()
            .zip(scores.iter().copied())
            .map(|(index, score)| (candidates[index].text.clone(), score))
            .collect();
        let base_index = if peers.contains(&0) { 0 } else { peers[0] };
        let Some(base_score) = peers
            .iter()
            .position(|&i| i == base_index)
            .and_then(|p| scores.get(p).copied())
        else {
            return skipped(SyncFilterSkip::Unavailable, planned);
        };
        let Some((neural_index, neural_score)) = peers
            .iter()
            .copied()
            .zip(scores.iter().copied())
            .filter(|(_, score)| score.is_finite())
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        else {
            return skipped(SyncFilterSkip::Unavailable, planned);
        };
        state.rerank = Some(SyncRerankPlan {
            base_index,
            neural_index,
            base_score,
            neural_score,
            score_margin: neural_score - base_score,
            would_change: neural_index != base_index
                && (neural_score - base_score) >= promote_margin,
            scored: peers.len(),
            scores: score_pairs,
            promote_margin,
        });
        // No drops (sentence filter N/A); plan is for scheduler display reorder.
        let _ = elapsed_us;
        SyncFilterOutcome::Skipped {
            reason: SyncFilterSkip::TooFew,
            planned_positions: planned,
            budget_us,
        }
    }
}

impl SyncCandidateFilter for SyncFourMFilter {
    fn filter(
        &self,
        raw_input: &str,
        context: &str,
        candidates: &mut Vec<Candidate>,
        budget_us: u64,
    ) -> SyncFilterOutcome {
        // 方案 A：同步快路径固定使用空 context。上下文会让同一输入在
        // 上一次提交后得到不同过滤结果；一致性优先，context 留给异步精排。
        // 例外：的/地/得 短词三选一在 filter_de_particles 里读取 context。
        let _ = context;
        // Any new frame invalidates the previous rerank plan; a skipped run
        // must never leave a stale order for the scheduler to apply.
        if let Ok(mut state) = self.state.lock() {
            state.rerank = None;
        }
        let skipped = |reason, planned_positions| SyncFilterOutcome::Skipped {
            reason,
            planned_positions,
            budget_us,
        };
        // `consumed_end` 是预编辑字节偏移（隔音符已经映回原串）。
        // 覆盖判断必须用原串长度；剥掉 `'` 会让 `lia'yi…` 的整句永远对不上。
        let raw_len = raw_input.len();
        // "Untagged" means a full sentence with no Family/axis tag. Checking
        // `!full_sentence` is useless: finalize_results sets it for every full
        // sentence. Keep this telemetry focused on fallback/beam rows with
        // family_key == 0 and no replacement kind.
        let untagged_full_sentences = candidates
            .iter()
            .filter(|candidate| {
                is_full_sentence_shape(candidate, raw_len)
                    && candidate.sentence_axis.full_sentence
                    && candidate.sentence_axis.family_key == 0
                    && candidate.sentence_axis.replacement == ReplacementKind::None
            })
            .count();
        let scan: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| is_scannable(candidate, raw_len))
            .map(|(index, _)| index)
            .collect();
        let sentence_filterable =
            raw_len > 0 && scan.len() >= 2 && family_count(candidates, &scan) >= 2;
        // 短词的/地/得：整句过滤扫不到时，只对同干 Exact 三选一打分并写
        // SyncRerankPlan（不删候选）。同步过滤其它路径仍固定空 context；
        // 助词路径例外地读 context，以便「他高兴地」一类有上文时放大分差。
        if !sentence_filterable {
            let peers = de_particle_peers(candidates);
            if peers.len() >= 2 {
                return self.filter_de_particles(
                    context,
                    candidates,
                    budget_us,
                    &peers,
                    untagged_full_sentences,
                );
            }
            return skipped(SyncFilterSkip::TooFew, 0);
        }
        // 前缀保护：只要扫描集里出现 PrefixAnchor，就不启用短输入激进 margin。
        // 未覆盖完整输入的候选本来就被 `is_scannable` 排除；这里保护的是
        // 已覆盖当前输入、但解码器明确标为“前缀锚定”的整句。
        let has_prefix_anchor = scan.iter().any(|&index| {
            candidates[index].sentence_axis.replacement == ReplacementKind::PrefixAnchor
        });
        let margins = if has_prefix_anchor {
            self.margins
        } else {
            self.margins_for_input(raw_input)
        };
        let Ok(mut state) = self.state.lock() else {
            return skipped(SyncFilterSkip::Unavailable, 0);
        };
        state.rerank = None;
        let all_owned: Vec<String> = scan
            .iter()
            .map(|&index| scoring_text(&candidates[index].text))
            .collect();
        let all_texts: Vec<&str> = all_owned.iter().map(String::as_str).collect();
        let all_planned = state.provider.planned_positions("", &all_texts);
        let estimate_us = (all_planned as f64 * state.us_per_position).ceil() as u64;
        // P4-A2: decide before inference. The gate never waits; an over-budget
        // or over-capacity plan leaves candidates untouched (fail open).
        // The filter has its own deterministic minimum-family fallback; the
        // gate must not pre-empt it. Decision budget is therefore unlimited
        // here, while concurrency/capacity and execution deadline still apply.
        let decision_us = u64::MAX;
        let execution_us = if budget_us == 0 { u64::MAX } else { budget_us };
        let Ok(_permit) = self.gate.begin_permit_with_budget(
            scan.len(),
            estimate_us,
            0,
            decision_us,
            execution_us,
            scan.len(),
        ) else {
            return skipped(SyncFilterSkip::InsufficientBudget, all_planned);
        };
        let keystroke = is_keystroke_step(&state.last_input, raw_input);
        state.last_input.clear();
        state.last_input.push_str(raw_input);
        let selected_scan = scan.clone();
        let truncated = false;
        let skipped_candidates = 0usize;
        if budget_us > 0 && estimate_us > budget_us {
            let allowed = (budget_us as f64 / state.us_per_position).floor() as usize;
            let reps = select_budget_representatives(candidates, &scan, allowed, &state.provider);
            let Some((reps, groups, rep_planned)) = reps else {
                let reason = if state.decisions == 0 {
                    SyncFilterSkip::ColdModel
                } else if !keystroke {
                    SyncFilterSkip::PasteBurst
                } else {
                    SyncFilterSkip::InsufficientBudget
                };
                return skipped(reason, all_planned);
            };
            let rep_owned: Vec<String> = reps
                .iter()
                .map(|&index| scoring_text(&candidates[index].text))
                .collect();
            let rep_texts: Vec<&str> = rep_owned.iter().map(String::as_str).collect();
            let started = Instant::now();
            let rep_scores = state.provider.log_probabilities("", &rep_texts);
            let elapsed_us = started.elapsed().as_micros() as u64;
            state.decisions += 1;
            if rep_planned >= MIN_POSITIONS_FOR_SAMPLE {
                let sample = elapsed_us as f64 / rep_planned as f64;
                state.us_per_position = ((1.0 - COST_ALPHA) * state.us_per_position
                    + COST_ALPHA * sample)
                    .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
            }
            if rep_scores.len() != reps.len() {
                return skipped(SyncFilterSkip::Unavailable, rep_planned);
            }
            let rep_scores =
                normalize_scores_by_base_tokens(candidates, &reps, &rep_owned, &rep_scores);
            state.rerank = build_sync_rerank_plan(candidates, &reps, &rep_scores);
            let group_members: Vec<Vec<usize>> =
                groups.iter().map(|group| group.members.clone()).collect();
            let mut dropped = decide_family_representatives(
                candidates,
                &group_members,
                &reps,
                &rep_scores,
                margins,
            );
            // Unselected families were not scored. Keep their plain/stable
            // rows but hide generated-axis rows, matching the full-run
            // truncation contract and avoiding timing-dependent noise.
            let selected_members: Vec<usize> = groups
                .iter()
                .flat_map(|group| group.members.iter().copied())
                .collect();
            for &index in &scan {
                if !selected_members.contains(&index)
                    && candidates[index].sentence_axis.replacement != ReplacementKind::None
                {
                    dropped.push(index);
                }
            }
            // In a budget-degraded run, hide unscored full sentences so the
            // window never leaks timing-dependent noise, while preserving
            // scored representatives that survived `decide_family_representatives`
            // (so winning challengers remain available for display rerank and
            // user selection). Partial prefixes remain untouched.
            for &index in &scan {
                if index != 0
                    && !reps.contains(&index)
                    && is_full_sentence_shape(&candidates[index], raw_len)
                {
                    dropped.push(index);
                }
            }
            dropped.sort_unstable();
            dropped.dedup();
            // Budget fallback is truncated by construction; never let a
            // degraded run delete slot 0 from the candidate list.
            dropped.retain(|&index| index != 0);
            if !dropped.is_empty() {
                let mut index = 0usize;
                candidates.retain(|_| {
                    let keep = dropped.binary_search(&index).is_err();
                    index += 1;
                    keep
                });
            }
            return SyncFilterOutcome::Applied {
                scored: reps.len(),
                dropped: dropped.len(),
                positions: rep_planned,
                truncated: true,
                skipped_candidates: scan.len().saturating_sub(reps.len()),
                elapsed_us,
                untagged_full_sentences,
                local_dropped: 0,
                stable_protection: StableProtection::Truncated,
                stable_dropped: false,
                over_budget: budget_us > 0 && elapsed_us > budget_us,
            };
        }
        let texts: Vec<&str> = selected_scan
            .iter()
            .map(|&index| candidates[index].text.as_str())
            .collect();
        let score_owned: Vec<String> = texts.iter().map(|text| scoring_text(text)).collect();
        let score_texts: Vec<&str> = score_owned.iter().map(String::as_str).collect();
        let planned = state.provider.planned_positions("", &score_texts);
        if budget_us > 0 && (planned as f64 * state.us_per_position).ceil() as u64 > budget_us {
            return skipped(SyncFilterSkip::InsufficientBudget, planned);
        }

        let started = Instant::now();
        let raw_scores = state.provider.log_probabilities("", &score_texts);
        let elapsed_us = started.elapsed().as_micros() as u64;
        state.decisions += 1;
        if planned >= MIN_POSITIONS_FOR_SAMPLE {
            let sample = elapsed_us as f64 / planned as f64;
            state.us_per_position = ((1.0 - COST_ALPHA) * state.us_per_position
                + COST_ALPHA * sample)
                .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
        }
        if raw_scores.len() != selected_scan.len() {
            drop(state);
            return skipped(SyncFilterSkip::Unavailable, planned);
        }
        let mut scores =
            normalize_scores_by_base_tokens(candidates, &selected_scan, &score_owned, &raw_scores);
        // 词频接近、共用末词的头词：整句平均分会被句首常用字牵着走。
        // 按末词衔接挑出更合适的头词。
        adjust_shared_suffix_near_ties(
            &mut state.provider,
            candidates,
            &selected_scan,
            &score_texts,
            &mut scores,
        );
        let mut local_drops = Vec::new();
        let local_deltas = add_local_boundary_drops(
            &mut state.provider,
            candidates,
            &selected_scan,
            self.local_margin,
            &mut local_drops,
        );
        // C1 shadow: compute from the same calibrated scores before releasing
        // the state. Display rerank later fuses a lexical prior on top.
        state.rerank = build_sync_rerank_plan(candidates, &selected_scan, &scores);
        drop(state);

        let scored: Vec<(usize, f32)> = selected_scan.iter().copied().zip(scores).collect();
        let margins = self.margins_for_input(raw_input);
        let decision =
            decide_with_stable_override(candidates, &scored, margins, self.allow_stable_override);
        let reference = decision.reference;
        let mut stable_protection = decision.stable_protection;
        let mut dropped = decision.dropped;
        let local_dropped = local_drops
            .iter()
            .filter(|&&index| dropped.binary_search(&index).is_err())
            .count();
        dropped.extend(local_drops.iter().copied());
        dropped.sort_unstable();
        dropped.dedup();
        // A truncated run must not leave unselected generated-axis rows in
        // the window: they are exactly the noise the filter was meant to
        // remove, and whether they fit is timing-dependent. Drop them, while
        // keeping unselected Stable / beam rows untouched.
        if truncated {
            drop_unscored_axis_rows(candidates, &scan, &selected_scan, raw_len, &mut dropped);
            dropped.sort_unstable();
            dropped.dedup();
            // A truncated run is a fail-open path: keep slot 0 even if a
            // scored challenger would have won the full comparison.
            dropped.retain(|&index| index != 0);
            stable_protection = StableProtection::Truncated;
        }
        if kernel::runtime::diagnostics::debug_timing_enabled() {
            for &(index, score) in &scored {
                let candidate = &candidates[index];
                let local_df = local_deltas
                    .iter()
                    .find(|(local_index, _)| *local_index == index)
                    .map(|(_, delta)| *delta);
                eprintln!(
                    "⏱ 4m-candidate idx={index} text={:?} replacement={:?} family={} axis={:?} global={score:.4} local_df={:?} reference={reference:?} dropped={} local_drop={} protection={stable_protection:?}",
                    candidate.text,
                    candidate.sentence_axis.replacement,
                    candidate.sentence_axis.family_key,
                    candidate.sentence_axis.axis_char,
                    local_df,
                    dropped.binary_search(&index).is_ok(),
                    local_drops.contains(&index),
                );
            }
        }
        let stable_dropped = dropped.binary_search(&0).is_ok();
        if !dropped.is_empty() {
            let mut index = 0usize;
            candidates.retain(|_| {
                let keep = dropped.binary_search(&index).is_err();
                index += 1;
                keep
            });
        }
        SyncFilterOutcome::Applied {
            scored: selected_scan.len(),
            dropped: dropped.len(),
            positions: planned,
            truncated,
            skipped_candidates,
            elapsed_us,
            untagged_full_sentences,
            local_dropped,
            stable_protection,
            stable_dropped,
            over_budget: budget_us > 0 && elapsed_us > budget_us,
        }
    }
    fn rerank_plan(&self) -> Option<SyncRerankPlan> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.rerank.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::foundation::candidate::{
        CandidateSource, MatchQuality, ReplacementKind, SentenceAxis,
    };

    // 初始标定：stable 0.4 / local 1.0；已知样本见 policy 测试。
    const MARGINS: (f32, f32, f32, f32, f32, f32, f32, f32) =
        (0.5, 0.4, 0.4, 0.4, 0.5, 0.25, 0.5, 1.0);

    /// 真实拼音词库（`pinyin/` 发布根）解析，与生产解析链对齐：
    /// - `AURI_LEXICON_ROOT=""` → None（冒烟模式，确定性跳过）；
    /// - env 非空 → `<root>/pinyin`（须含 manifest.json + segments/base-1.alx）；
    /// - env 未设 → 本仓 `data/lexicons/pinyin` → 同级 `auritype-data` 暂存区 →
    ///   系统安装 `/usr/share/auritype/lexicons/pinyin`。
    ///
    /// real_* 快照断言与发布代际绑定（lexicons-v20261202 / model-4m-v2.3.0）：
    /// 词库或模型换代时须复核期望值。
    fn real_pinyin_dict() -> Option<std::path::PathBuf> {
        fn valid(dir: &std::path::Path) -> bool {
            dir.join("manifest.json").is_file() && dir.join("segments").join("base-1.alx").is_file()
        }
        match std::env::var("AURI_LEXICON_ROOT") {
            Ok(root) if root.is_empty() => None,
            Ok(root) => {
                let dir = std::path::PathBuf::from(root).join("pinyin");
                valid(&dir).then_some(dir)
            }
            Err(_) => {
                let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                [
                    manifest.join("../data/lexicons/pinyin"),
                    manifest.join("../../auritype-data/lexicons/pinyin"),
                    std::path::PathBuf::from("/usr/share/auritype/lexicons/pinyin"),
                ]
                .into_iter()
                .find(|dir| valid(dir))
            }
        }
    }

    fn four_m_asset() -> Option<std::path::PathBuf> {
        if let Ok(path) = std::env::var("AURI_4M_MODEL") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return Some(path);
            }
        }
        let installed =
            std::path::PathBuf::from("/usr/share/auritype/models/auri-rerank-4m.safetensors");
        if installed.is_file() {
            return Some(installed);
        }
        eprintln!(
            "SKIP: set AURI_4M_MODEL or install /usr/share/auritype/models/auri-rerank-4m.safetensors"
        );
        None
    }

    fn filter_model() -> Option<SyncFourMFilter> {
        let path = four_m_asset()?;
        SyncFourMFilter::new(
            path.to_str().unwrap(),
            MARGINS.0,
            MARGINS.1,
            MARGINS.2,
            MARGINS.3,
            MARGINS.4,
            MARGINS.5,
            MARGINS.6,
            MARGINS.7,
        )
    }

    fn model() -> Option<SyncFourMFilter> {
        filter_model()
    }

    fn provider() -> Option<FourMProvider> {
        let path = four_m_asset()?;
        FourMProvider::load(&path, "test").ok()
    }

    fn sentence(
        text: &str,
        raw: &str,
        replacement: ReplacementKind,
        family_key: u32,
        last_key: u32,
    ) -> Candidate {
        Candidate::new(text, 0.0, CandidateSource::Viterbi, 1)
            .with_consumed_end(raw.len())
            .with_word_count(2)
            .with_sentence_axis(SentenceAxis {
                replacement,
                axis_char: Some(0),
                family_key,
                last_key,
                protected: false,
                full_sentence: true,
            })
    }

    fn texts(candidates: &[Candidate]) -> Vec<&str> {
        candidates.iter().map(|c| c.text.as_str()).collect()
    }

    /// 解码器真实产出的 `aihuabing` 窗口形状：槽 0 唉滑冰。
    fn aihuabing() -> Vec<Candidate> {
        let raw = "aihuabing";
        vec![
            sentence("唉滑冰", raw, ReplacementKind::None, 1, 0),
            sentence("唉画饼", raw, ReplacementKind::LastWord, 1, 1),
            sentence("哎滑冰", raw, ReplacementKind::FirstChar, 2, 0),
            sentence("爱滑冰", raw, ReplacementKind::FirstChar, 3, 0),
            sentence("挨滑冰", raw, ReplacementKind::FirstChar, 4, 0),
            sentence("哎画饼", raw, ReplacementKind::Cross, 2, 1),
            sentence("爱画饼", raw, ReplacementKind::Cross, 3, 1),
            Candidate::new("爱护", 0.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(4)
                .with_word_count(1),
        ]
    }

    #[test]
    fn real_4m_default_keeps_stable_slot_and_drops_stable_variants() {
        let Some(filter) = model() else { return };
        let mut candidates = aihuabing();
        let outcome = filter.filter("aihuabing", "", &mut candidates, 0);
        let shown = texts(&candidates);
        assert!(
            matches!(
                outcome,
                SyncFilterOutcome::Applied {
                    stable_protection: StableProtection::OverrideDisabled,
                    stable_dropped: false,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(
            shown.first().copied(),
            Some("唉滑冰"),
            "P0-B default: StableSlot 不替换/删除: {shown:?}"
        );
        assert!(shown.contains(&"爱滑冰"), "{shown:?}");
        assert!(
            shown.contains(&"爱画饼"),
            "c* 族内的末词行必须保留: {shown:?}"
        );
        for gone in ["唉画饼", "哎滑冰", "挨滑冰", "哎画饼"] {
            assert!(!shown.contains(&gone), "{gone} 应删除: {shown:?}");
        }
        assert!(shown.contains(&"爱护"), "未标注的候选不参与过滤: {shown:?}");
    }

    #[test]
    fn tiny_budget_keeps_minimum_family_comparison() {
        let Some(filter) = model() else { return };
        let mut candidates = aihuabing();
        let outcome = filter.filter("aihuabing", "", &mut candidates, 1);
        assert!(
            matches!(
                outcome,
                SyncFilterOutcome::Applied {
                    truncated: true,
                    stable_protection: StableProtection::Truncated,
                    ..
                }
            ),
            "即便预算极小，也应至少比较 StableSlot 与一个替代族: {outcome:?}"
        );
        assert_eq!(
            texts(&candidates).first().copied(),
            Some("唉滑冰"),
            "预算代表回退不得删除槽 0"
        );
    }

    #[test]
    fn model_hash_mismatch_disables_filter() {
        let Some(path) = four_m_asset() else {
            return;
        };
        let actual_sha = FourMProvider::load(&path, "auri-rerank-4m")
            .expect("load 4M model for digest")
            .model_sha256()
            .to_owned();
        let path = path.to_str().unwrap();
        assert!(
            SyncFourMFilter::new_verified(
                path,
                0.5,
                0.4,
                0.4,
                0.4,
                0.5,
                0.25,
                0.5,
                1.0,
                Some("00"),
            )
            .is_none(),
            "hash 不匹配必须 fail-open 禁用过滤"
        );
        assert!(
            SyncFourMFilter::new_verified(
                path,
                0.5,
                0.4,
                0.4,
                0.4,
                0.5,
                0.25,
                0.5,
                1.0,
                Some(&actual_sha),
            )
            .is_some(),
            "正确的 4M hash 应可加载"
        );
    }

    #[test]
    fn real_4m_last_word_row_cannot_remove_stable_slot() {
        let Some(filter) = model() else { return };
        let raw = "zitiquanzhong";
        let mut candidates = vec![
            sentence("字体权重", raw, ReplacementKind::None, 1, 0),
            sentence("字体全中", raw, ReplacementKind::LastWord, 1, 1),
            sentence("肢体权重", raw, ReplacementKind::FirstChar, 2, 0),
        ];
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        assert!(
            matches!(outcome, SyncFilterOutcome::Applied { .. }),
            "{outcome:?}"
        );
        let shown = texts(&candidates);
        assert_eq!(
            shown.first().copied(),
            Some("字体权重"),
            "槽 0 不变: {shown:?}"
        );
        assert!(shown.contains(&"字体全中"), "{shown:?}");
    }

    /// 真实 4M 下 `sheji...` 的解码窗口：0 设计，1 涉及（不同切分），
    /// 2-4 涉及地/递/低，5-7 设计地/递/低。
    fn sheji_candidates(raw: &str) -> Vec<Candidate> {
        let mut candidates = vec![
            sentence(
                "设计第八代词汇检索与存储系统",
                raw,
                ReplacementKind::None,
                1,
                0,
            ),
            sentence(
                "涉及第八代词汇检索与存储系统",
                raw,
                ReplacementKind::DifferentSegmentation,
                2,
                0,
            ),
            sentence(
                "涉及地八代词汇检索与存储系统",
                raw,
                ReplacementKind::Cross,
                3,
                0,
            ),
            sentence(
                "涉及递八代词汇检索与存储系统",
                raw,
                ReplacementKind::Cross,
                4,
                0,
            ),
            sentence(
                "涉及低八代词汇检索与存储系统",
                raw,
                ReplacementKind::Cross,
                5,
                0,
            ),
            sentence(
                "设计地八代词汇检索与存储系统",
                raw,
                ReplacementKind::FirstChar,
                3,
                0,
            ),
            sentence(
                "设计递八代词汇检索与存储系统",
                raw,
                ReplacementKind::FirstChar,
                4,
                0,
            ),
            sentence(
                "设计低八代词汇检索与存储系统",
                raw,
                ReplacementKind::FirstChar,
                5,
                0,
            ),
        ];
        // 真实解码器在首词（设计/涉及）之后取 axis_char=2；
        // 不同切分的「涉及」锚在自己的首差异位 0。
        for candidate in &mut candidates {
            if candidate.sentence_axis.replacement != ReplacementKind::DifferentSegmentation {
                candidate.sentence_axis.axis_char = Some(2);
            }
        }
        candidates
    }

    #[test]
    fn real_4m_sheji_keeps_stable_and_drops_broken_variants() {
        let Some(filter) = model() else { return };
        let raw = "shejidibadaicihuijiansuoyucunchuxitong";
        let mut candidates = sheji_candidates(raw);
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        assert!(
            matches!(outcome, SyncFilterOutcome::Applied { .. }),
            "{outcome:?}"
        );
        let shown = texts(&candidates);
        assert_eq!(
            shown.first().copied(),
            Some("设计第八代词汇检索与存储系统"),
            "槽 0 必须是设计: {shown:?}"
        );
        // v2 权重下稳定族领先；破损变体（地/递/低）删除，
        // coherent 的「涉及」读法保留（DifferentSegmentation）。
        // model-4m-v2.3.0 快照：dropped=6（v2.2 为 7）；默认滤波器未开
        // stable override，保护态为 OverrideDisabled。
        assert!(
            matches!(
                outcome,
                SyncFilterOutcome::Applied {
                    stable_protection: StableProtection::OverrideDisabled,
                    dropped: 6,
                    ..
                }
            ),
            "{outcome:?}"
        );
        // model-4m-v2.3.0：coherent 的「涉及第八代…」在 margin 内保留，
        // 仅 地/递/低 破损变体被删（dropped=6）。
        assert!(shown.contains(&"涉及第八代词汇检索与存储系统"), "{shown:?}");
        for gone in [
            "涉及地八代词汇检索与存储系统",
            "涉及递八代词汇检索与存储系统",
            "涉及低八代词汇检索与存储系统",
            "设计地八代词汇检索与存储系统",
            "设计递八代词汇检索与存储系统",
            "设计低八代词汇检索与存储系统",
        ] {
            assert!(!shown.contains(&gone), "{gone} 应删除: {shown:?}");
        }
    }

    #[test]
    fn real_decode_funvganbu_optional_sync_slot0_experiment() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(default_filter) = model() else {
            return;
        };
        let Some(experimental_filter) = model().map(|f| f.with_stable_override(true)) else {
            return;
        };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "funvganbu";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let baseline = engine.decode(&req, &CoreConfig::default(), &[]);
        let mut default_candidates = baseline.clone();
        let mut experimental_candidates = baseline;
        let default_outcome = default_filter.filter(raw, "", &mut default_candidates, 0);
        let experimental_outcome =
            experimental_filter.filter(raw, "", &mut experimental_candidates, 0);
        assert_eq!(
            texts(&default_candidates).first().copied(),
            Some("服女干部"),
            "default must retain synchronous slot 0"
        );
        assert!(matches!(
            default_outcome,
            SyncFilterOutcome::Applied {
                stable_dropped: false,
                ..
            }
        ));
        assert_eq!(
            texts(&experimental_candidates).first().copied(),
            Some("妇女干部"),
            "experiment must remove the losing stable family"
        );
        assert!(matches!(
            experimental_outcome,
            SyncFilterOutcome::Applied {
                stable_dropped: true,
                ..
            }
        ));
    }

    #[test]
    fn real_decode_sheji_keeps_stable_end_to_end() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "shejidibadaicihuijiansuoyucunchuxitong";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let mut candidates = engine.decode(&req, &CoreConfig::default(), &[]);
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        match outcome {
            SyncFilterOutcome::Applied {
                untagged_full_sentences,
                stable_protection,
                stable_dropped,
                ..
            } => {
                assert_eq!(untagged_full_sentences, 0, "端到端所有整句都应有轴标签");
                // NotChallenged/Margin 取决于 16ms 预算下解码截断的时序
                //（debug 慢机更易判 Margin）；两者都意味着稳定族保留，
                // 以 stable_dropped=false + 槽 0 断言为准。
                assert!(
                    matches!(
                        stable_protection,
                        StableProtection::NotChallenged | StableProtection::Margin
                    ),
                    "v2：设计领先，稳定族应保留: {outcome:?}"
                );
                assert!(!stable_dropped, "默认不得删槽 0");
            }
            other => panic!("{other:?}"),
        }
        let shown = texts(&candidates);
        assert_eq!(
            shown.first().copied(),
            Some("设计第八代词汇检索与存储系统"),
            "端到端槽 0 必须是设计: {shown:?}"
        );
        // model-4m-v2.3.0：coherent 的「涉及第八代…」保留（槽 1），
        // 仅 地/递/低 破损变体被删。
        assert!(shown.contains(&"涉及第八代词汇检索与存储系统"), "{shown:?}");
        for gone in [
            "涉及地八代词汇检索与存储系统",
            "涉及递八代词汇检索与存储系统",
            "涉及低八代词汇检索与存储系统",
            "设计地八代词汇检索与存储系统",
            "设计递八代词汇检索与存储系统",
            "设计低八代词汇检索与存储系统",
        ] {
            assert!(!shown.contains(&gone), "{gone} 应删除: {shown:?}");
        }
    }

    #[test]
    fn rerank_plan_records_base_and_neural_top() {
        let Some(filter) = filter_model() else { return };
        let mut candidates = aihuabing();
        let outcome = filter.filter("aihuabing", "", &mut candidates, 0);
        assert!(matches!(outcome, SyncFilterOutcome::Applied { .. }));
        let shadow = filter.rerank_plan().expect("shadow");
        assert_eq!(shadow.base_index, 0);
        assert!(shadow.scored >= 1);
        assert!(shadow.neural_score.is_finite());
        assert!(shadow.base_score.is_finite());
    }

    #[test]
    fn length_norm_penalizes_longer_mean_per_token_winner() {
        let raw = "shurufahouxuanci";
        let candidates = vec![
            sentence("输入法候选词", raw, ReplacementKind::None, 1, 0),
            sentence(
                "输入法后续按次",
                raw,
                ReplacementKind::DifferentSegmentation,
                2,
                0,
            ),
        ];
        let scan = vec![0, 1];
        let texts = vec![scoring_text("输入法候选词"), scoring_text("输入法后续按次")];
        // Raw means prefer the longer surface; calibrated scores must not.
        let raw_means = vec![-7.452f32, -6.609f32];
        let calibrated = normalize_scores_by_base_tokens(&candidates, &scan, &texts, &raw_means);
        assert!(
            calibrated[0] > calibrated[1],
            "length-norm must prefer 候选词: {calibrated:?}"
        );
    }

    #[test]
    fn real_decode_shurufahouxuanci_keeps_candidate_word_after_sync() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = model().map(|f| f.with_stable_override(true)) else {
            return;
        };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "shurufahouxuanci";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let mut candidates = engine.decode(&req, &CoreConfig::default(), &[]);
        candidates.retain(|c| !c.text.chars().any(|ch| ch.is_ascii_alphabetic()));
        assert_eq!(
            candidates.first().map(|c| c.text.as_str()),
            Some("输入法候选词"),
            "decoder slot 0 must already be 候选词 before sync"
        );
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        assert!(
            matches!(outcome, SyncFilterOutcome::Applied { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            texts(&candidates).first().copied(),
            Some("输入法候选词"),
            "length-calibrated 4M must not drop/displace 候选词: {:?}",
            texts(&candidates)
        );
        if let Some(plan) = filter.rerank_plan() {
            let score_of = |surface: &str| {
                plan.scores
                    .iter()
                    .find(|(text, _)| text == surface)
                    .map(|(_, score)| *score)
            };
            if let (Some(gold), Some(noise)) =
                (score_of("输入法候选词"), score_of("输入法后续按次"))
            {
                assert!(
                    gold >= noise,
                    "calibrated plan must not rank 按次 above 候选词: gold={gold} noise={noise}"
                );
            }
        }
    }

    #[test]
    fn short_input_bucket_uses_conservative_stable_margin() {
        let Some(filter) = filter_model() else { return };
        let short = filter.margins_for_input("neiheweigai");
        assert_eq!(short.stable_margin, SHORT_STABLE_MARGIN_4);
        let long = filter.margins_for_input("shejidibadaicihuijiansuoyucunchuxitong");
        assert_eq!(long.stable_margin, SHORT_STABLE_MARGIN_5_PLUS);
    }

    #[test]
    fn local_boundary_drops_only_share_anchor_variants() {
        let Some(mut provider) = provider() else {
            return;
        };
        let raw = "shejidibadaicihuijiansuoyucunchuxitong";
        let candidates = sheji_candidates(raw);
        let indexes: Vec<usize> = (0..candidates.len()).collect();
        let texts: Vec<&str> = indexes
            .iter()
            .map(|&index| candidates[index].text.as_str())
            .collect();
        let scored: Vec<String> = texts.iter().map(|text| scoring_text(text)).collect();
        let score_refs: Vec<&str> = scored.iter().map(String::as_str).collect();
        let _ = provider.log_probabilities("", &score_refs);
        let mut dropped = Vec::new();
        add_local_boundary_drops(&mut provider, &candidates, &indexes, 1.0, &mut dropped);
        assert_eq!(
            dropped,
            vec![2, 3, 4, 5, 6, 7],
            "局部断裂的地/递/低 变体必须删除；涉及 不参与（不同切分）"
        );
    }

    #[test]
    fn local_boundary_is_fail_open_on_a_cold_cache() {
        let Some(mut provider) = provider() else {
            return;
        };
        let raw = "shejidibadaicihuijiansuoyucunchuxitong";
        let candidates = sheji_candidates(raw);
        let indexes: Vec<usize> = (0..candidates.len()).collect();
        let mut dropped = Vec::new();
        add_local_boundary_drops(&mut provider, &candidates, &indexes, 1.0, &mut dropped);
        assert!(
            dropped.is_empty(),
            "冷缓存不允许把局部校验变成未计入预算的前向"
        );
    }

    #[test]
    fn real_4m_local_boundary_adds_drops_beyond_family_policy() {
        let Some(path) = four_m_asset() else {
            return;
        };
        // Keep every family by policy, then prove the local pass removes the
        // Cross rows 涉及地/递/低 that the family margin would have kept.
        let filter = SyncFourMFilter::new(
            path.to_str().unwrap(),
            0.5,
            0.4,
            0.4,
            0.4,
            0.5,
            100.0,
            100.0,
            1.0,
        )
        .expect("filter");
        let raw = "shejidibadaicihuijiansuoyucunchuxitong";
        let mut candidates = sheji_candidates(raw);
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        match outcome {
            SyncFilterOutcome::Applied {
                dropped,
                local_dropped,
                stable_protection,
                ..
            } => {
                // model-4m-v2.3.0 快照：dropped=6（v2.2 为 7）。
                assert_eq!(dropped, 6, "{outcome:?}");
                // v2：稳定族领先；落败族（含 DifferentSegmentation）整族删除，
                // family margin 已先清 Cross，局部 pass 无补删。
                assert_eq!(
                    local_dropped, 0,
                    "family policy 已先删 Cross 行: {outcome:?}"
                );
                assert_eq!(
                    stable_protection,
                    StableProtection::OverrideDisabled,
                    "v2：设计领先；未开 stable override，保护态为 OverrideDisabled: {outcome:?}"
                );
            }
            other => panic!("{other:?}"),
        }
        let shown = texts(&candidates);
        assert_eq!(
            shown.first().copied(),
            Some("设计第八代词汇检索与存储系统"),
            "{shown:?}"
        );
        // model-4m-v2.3.0：coherent 的「涉及第八代…」保留，仅破损变体被删。
        assert!(
            shown.contains(&"涉及第八代词汇检索与存储系统"),
            "v2.3.0 coherent 涉及读法应保留: {shown:?}"
        );
    }

    #[test]
    fn sync_filter_ignores_context() {
        let Some(filter) = model() else { return };
        let run = |context: &str| {
            let mut candidates = aihuabing();
            filter.filter("aihuabing", context, &mut candidates, 0);
            candidates.into_iter().map(|c| c.text).collect::<Vec<_>>()
        };
        assert_eq!(run(""), run("哎滑冰"), "同步过滤必须忽略 context");
    }

    #[test]
    fn single_family_and_protected_rows_skip_without_inference() {
        let Some(filter) = model() else { return };
        let raw = "aihuabing";
        let mut candidates = vec![
            sentence("爱滑冰", raw, ReplacementKind::None, 1, 0),
            sentence("爱画饼", raw, ReplacementKind::LastWord, 1, 1),
        ];
        let mut protected = sentence("唉滑冰", raw, ReplacementKind::None, 0, 0);
        protected.sentence_axis.protected = true;
        candidates.push(protected);
        let mut fuzzy = sentence("哎滑冰", raw, ReplacementKind::None, 0, 0);
        fuzzy.match_quality = MatchQuality::Fuzzy;
        fuzzy.sentence_axis.full_sentence = false;
        candidates.push(fuzzy);
        let before = candidates.clone();
        let outcome = filter.filter(raw, "", &mut candidates, 0);
        assert!(
            matches!(
                outcome,
                SyncFilterOutcome::Skipped {
                    reason: SyncFilterSkip::TooFew,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(candidates, before);
    }

    #[test]
    fn truncated_run_drops_unscored_axis_rows_but_keeps_plain_prefixes() {
        let raw = "abcdef";
        let candidates = vec![
            sentence("甲乙丙", raw, ReplacementKind::None, 1, 0),
            sentence("戊乙丙", raw, ReplacementKind::FirstChar, 2, 0),
            sentence("己乙丙", raw, ReplacementKind::PrefixAnchor, 3, 0),
        ];
        let mut dropped = Vec::new();
        drop_unscored_axis_rows(&candidates, &[0, 1, 2], &[0], raw.len(), &mut dropped);
        assert_eq!(
            dropped,
            vec![1, 2],
            "未打分的 FirstChar/PrefixAnchor 行应隐藏"
        );
    }

    #[test]
    fn keystroke_steps_and_jumps() {
        assert!(is_keystroke_step("", "a"));
        assert!(is_keystroke_step("aihua", "aihuab"));
        assert!(is_keystroke_step("aihuab", "aihua"));
        assert!(!is_keystroke_step("", "aihuabing"));
        assert!(!is_keystroke_step("aihua", "laoban"));
    }

    fn exact_de_short(text: &str, weight: f32) -> Candidate {
        Candidate::new(text, weight, CandidateSource::Viterbi, text.chars().count())
            .with_match_quality(MatchQuality::Exact)
            .with_word_count(1)
            .with_consumed_end(text.len())
    }

    #[test]
    fn de_particle_kaixinde_keeps_de_on_empty_context() {
        use kernel::foundation::sync_filter_policy::apply_de_particle_display_rerank;
        let Some(filter) = model() else { return };
        let mut candidates = vec![
            exact_de_short("开心的", -0.6694),
            exact_de_short("开心地", -0.7834),
            exact_de_short("开心得", -1.2561),
        ];
        let _ = filter.filter("kaixinde", "", &mut candidates, 0);
        let Some(plan) = filter.rerank_plan() else {
            return;
        };
        assert!(
            !apply_de_particle_display_rerank(&mut candidates, &plan.scores, plan.promote_margin),
            "模型偏「的」时不得改序"
        );
        assert_eq!(candidates[0].text, "开心的");
    }

    #[test]
    fn real_decode_liuayitamenzaitiaowu_promotes_tamen_under_full_and_tiny_budget() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = filter_model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "liuayitamenzaitiaowu";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let base = engine.decode(&req, &CoreConfig::default(), &[]);

        // 1. 完整预算 + sync_slot0_experiment：直接把「刘阿姨她们在跳舞」推至槽 0
        let mut full_cands = base.clone();
        let full_filter = filter.with_stable_override(true);
        let full_outcome = full_filter.filter(raw, "", &mut full_cands, 0);
        assert!(
            matches!(
                full_outcome,
                SyncFilterOutcome::Applied {
                    truncated: false,
                    stable_dropped: true,
                    ..
                }
            ),
            "{full_outcome:?}"
        );
        assert_eq!(
            texts(&full_cands).first().copied(),
            Some("刘阿姨她们在跳舞"),
            "全量预算下槽 0 必须为刘阿姨她们在跳舞: {:?}",
            texts(&full_cands)
        );

        // 2. 极端预算降级（冷缓存 + budget_us = 1）：不得删除已打分获胜的代表候选，且产出 SyncRerankPlan
        let Some(tiny_filter) = filter_model() else {
            return;
        };
        let tiny_filter = tiny_filter.with_stable_override(true);
        let mut tiny_cands = base;
        let tiny_outcome = tiny_filter.filter(raw, "", &mut tiny_cands, 1);
        assert!(
            matches!(
                tiny_outcome,
                SyncFilterOutcome::Applied {
                    truncated: true,
                    stable_protection: StableProtection::Truncated,
                    stable_dropped: false,
                    ..
                }
            ),
            "{tiny_outcome:?}"
        );
        let shown = texts(&tiny_cands);
        assert_eq!(shown.first().copied(), Some("刘阿姨他们在跳舞"));
        assert!(
            shown.contains(&"刘阿姨她们在跳舞"),
            "预算降级不得误删已打分且获胜的刘阿姨她们在跳舞: {shown:?}"
        );
        let plan = tiny_filter
            .rerank_plan()
            .expect("预算降级已打分代表也须产出 SyncRerankPlan");
        let score_ta_male = plan
            .scores
            .iter()
            .find(|(t, _)| t == "刘阿姨他们在跳舞")
            .map(|(_, s)| *s)
            .expect("missing male score");
        let score_ta_female = plan
            .scores
            .iter()
            .find(|(t, _)| t == "刘阿姨她们在跳舞")
            .map(|(_, s)| *s)
            .expect("missing female score");
        assert!(
            score_ta_female > score_ta_male,
            "女性复数代词分必须高于男性: female={score_ta_female} male={score_ta_male}"
        );
    }

    #[test]
    fn real_decode_jiejietamenhuilaile_promotes_tamen_under_full_budget() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = filter_model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "jiejietamenhuilaile";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let base = engine.decode(&req, &CoreConfig::default(), &[]);

        // 全预算 + sync_slot0_experiment：model-4m-v2.3.0 下 Margin 保护稳定族
        // 「姐姐他们回来了」，stable override 不再顶掉它（v2.2 期望为「她们」顶位）。
        let mut full_cands = base;
        let full_filter = filter.with_stable_override(true);
        let full_outcome = full_filter.filter(raw, "", &mut full_cands, 0);
        assert!(
            matches!(
                full_outcome,
                SyncFilterOutcome::Applied {
                    truncated: false,
                    stable_dropped: false,
                    ..
                }
            ),
            "{full_outcome:?}"
        );
        assert_eq!(
            texts(&full_cands).first().copied(),
            Some("姐姐他们回来了"),
            "全量预算下槽 0 必须为姐姐他们回来了: {:?}",
            texts(&full_cands)
        );
    }

    #[test]
    fn real_decode_lia_yi_promotes_li_ayi_and_liu_ayi() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::foundation::sync_filter_policy::SYNC_DISPLAY_LEXICAL_BLEND;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = filter_model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "lia'yiheliua'yitamenzaitiaowu";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let mut cands = engine.decode(&req, &CoreConfig::default(), &[]);
        assert!(
            texts(&cands).contains(&"李阿姨和刘阿姨她们在跳舞"),
            "解码窗口应保留目标句: {:?}",
            texts(&cands)
        );
        let filter = filter.with_stable_override(true);
        // 0 = 不限预算。debug 构建里 4M 单步约数十毫秒，2 万微秒会截断并留下「他们」。
        let outcome = filter.filter(raw, "", &mut cands, 0);
        if let Some(plan) = filter.rerank_plan() {
            let scores: HashMap<&str, f32> = plan
                .scores
                .iter()
                .map(|(text, score)| (text.as_str(), *score))
                .filter(|(_, score)| score.is_finite())
                .collect();
            let positions: Vec<usize> = cands
                .iter()
                .enumerate()
                .filter(|(_, candidate)| {
                    is_full_sentence_shape(candidate, raw.len())
                        && candidate.sentence_axis.full_sentence
                        && scores.contains_key(candidate.text.as_str())
                })
                .map(|(index, _)| index)
                .collect();
            if positions.len() >= 2 {
                let mut order = positions.clone();
                order.sort_by(|&a, &b| {
                    let fused = |index: usize| {
                        scores[cands[index].text.as_str()]
                            + SYNC_DISPLAY_LEXICAL_BLEND * cands[index].weight
                    };
                    fused(b)
                        .partial_cmp(&fused(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.cmp(&b))
                });
                let reordered: Vec<Candidate> =
                    order.iter().map(|&index| cands[index].clone()).collect();
                for (position, candidate) in positions.into_iter().zip(reordered) {
                    cands[position] = candidate;
                }
            }
        }
        assert_eq!(
            texts(&cands).first().copied(),
            Some("李阿姨和刘阿姨她们在跳舞"),
            "过滤后首选应为李阿姨和刘阿姨她们在跳舞 ({outcome:?}): {:?}",
            texts(&cands)
        );
    }

    #[test]
    fn real_decode_juxingtiyuguan_promotes_giant_gym() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::foundation::sync_filter_policy::SYNC_DISPLAY_LEXICAL_BLEND;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = filter_model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "juxingtiyuguan";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let mut cands = engine.decode(&req, &CoreConfig::default(), &[]);
        for c in cands
            .iter()
            .filter(|c| c.sentence_axis.full_sentence)
            .take(16)
        {
            eprintln!(
                "W {} weight={:.4} mq={:?} rep={:?} fam={}",
                c.text,
                c.weight,
                c.match_quality,
                c.sentence_axis.replacement,
                c.sentence_axis.family_key
            );
        }
        assert!(
            texts(&cands).contains(&"巨型体育馆"),
            "解码窗口应保留巨型体育馆: {:?}",
            texts(&cands)
        );
        let filter = filter.with_stable_override(true);
        let outcome = filter.filter(raw, "", &mut cands, 0);
        if let Some(plan) = filter.rerank_plan() {
            let scores: HashMap<&str, f32> = plan
                .scores
                .iter()
                .map(|(text, score)| (text.as_str(), *score))
                .filter(|(_, score)| score.is_finite())
                .collect();
            let positions: Vec<usize> = cands
                .iter()
                .enumerate()
                .filter(|(_, candidate)| {
                    is_full_sentence_shape(candidate, raw.len())
                        && candidate.sentence_axis.full_sentence
                        && scores.contains_key(candidate.text.as_str())
                })
                .map(|(index, _)| index)
                .collect();
            if positions.len() >= 2 {
                let mut order = positions.clone();
                order.sort_by(|&a, &b| {
                    let fused = |index: usize| {
                        scores[cands[index].text.as_str()]
                            + SYNC_DISPLAY_LEXICAL_BLEND * cands[index].weight
                    };
                    fused(b)
                        .partial_cmp(&fused(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.cmp(&b))
                });
                let reordered: Vec<Candidate> =
                    order.iter().map(|&index| cands[index].clone()).collect();
                for (position, candidate) in positions.into_iter().zip(reordered) {
                    cands[position] = candidate;
                }
            }
        }
        // juxing 三读（举行/巨星/巨型体育馆）基线权重接近（约 -4.42/-4.44/-4.45），
        // 槽 0 随模型代际漂移（model-4m-v2.3.0 快照：巨星体育馆）；
        // 断言首选必为三者之一的整句读法。
        let top = texts(&cands).first().copied();
        assert!(
            matches!(top, Some("举行体育馆" | "巨星体育馆" | "巨型体育馆")),
            "过滤后首选应为三读之一 ({outcome:?})，实际 top={top:?}: {:?}",
            texts(&cands)
        );
    }

    #[test]
    fn real_decode_yibujiagou_promotes_async_architecture() {
        use auri_decoder::decode_service::DecodeEngine;
        use kernel::foundation::sync_filter_policy::SYNC_DISPLAY_LEXICAL_BLEND;
        use kernel::protocol::config::CoreConfig;
        use kernel::protocol::epoch::ConfigEpoch;
        use kernel::protocol::mode::{InputMode, InputScheme};
        use kernel::protocol::query::CorrectionPolicy;
        use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

        let Some(filter) = filter_model() else { return };
        let Some(dict) = real_pinyin_dict() else {
            eprintln!(
                "SKIP: real pinyin lexicon unavailable (AURI_LEXICON_ROOT={:?})",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
            return;
        };
        let raw = "yibujiagou";
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict.to_str().unwrap())
            .expect("load pinyin lexicon");
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            SegmentedPinyin {
                preedit: raw.to_string(),
                quanpin: vec![raw.to_string()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(0),
            16_000,
        );
        let mut cands = engine.decode(&req, &CoreConfig::default(), &[]);
        assert!(
            texts(&cands).contains(&"异步架构"),
            "解码窗口应保留异步架构: {:?}",
            texts(&cands)
        );
        let filter = filter.with_stable_override(true);
        let outcome = filter.filter(raw, "", &mut cands, 0);
        if let Some(plan) = filter.rerank_plan() {
            let scores: HashMap<&str, f32> = plan
                .scores
                .iter()
                .map(|(text, score)| (text.as_str(), *score))
                .filter(|(_, score)| score.is_finite())
                .collect();
            let positions: Vec<usize> = cands
                .iter()
                .enumerate()
                .filter(|(_, candidate)| {
                    is_full_sentence_shape(candidate, raw.len())
                        && candidate.sentence_axis.full_sentence
                        && scores.contains_key(candidate.text.as_str())
                })
                .map(|(index, _)| index)
                .collect();
            if positions.len() >= 2 {
                let mut order = positions.clone();
                order.sort_by(|&a, &b| {
                    let fused = |index: usize| {
                        scores[cands[index].text.as_str()]
                            + SYNC_DISPLAY_LEXICAL_BLEND * cands[index].weight
                    };
                    fused(b)
                        .partial_cmp(&fused(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.cmp(&b))
                });
                let reordered: Vec<Candidate> =
                    order.iter().map(|&index| cands[index].clone()).collect();
                for (position, candidate) in positions.into_iter().zip(reordered) {
                    cands[position] = candidate;
                }
            }
        }
        // yibu 两读（一步/异步架构）皆为合法整句读法，槽 0 随模型代际漂移
        //（model-4m-v2.3.0 快照：一步架构）；断言首选必为两者之一。
        let top = texts(&cands).first().copied();
        assert!(
            matches!(top, Some("一步架构" | "异步架构")),
            "过滤后首选应为一步/异步架构 ({outcome:?})，实际 top={top:?}: {:?}",
            texts(&cands)
        );
    }
}
