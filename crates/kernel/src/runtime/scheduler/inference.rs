//! Scheduler sub-module: Inference Orchestration & Stage Pipelines (BasePipeline, Case View, Sync Stages).

use super::*;

/// Emoji 内联建议最多用几条词面去查关键词（按解码序取前 N 个词级候选）。
pub(super) const EMOJI_QUERY_WORDS: usize = 4;
/// 参与 Emoji 关键词匹配的词面长度上限（字）。
pub(super) const EMOJI_QUERY_MAX_CHARS: usize = 8;
/// 参与 Emoji 匹配的键入串长度上限（字节）；超长整句不做关键词匹配。
pub(super) const EMOJI_QUERY_MAX_BYTES: usize = 48;
/// 神经候选池相对首选的允许分差。超过即视为不同档，不进神经（防底线分生僻字）。
pub(super) const NEURAL_POOL_MAX_SCORE_DROP: f32 = 1.0;

/// 神经池候选：有限分、不落后首选超过阈值、表面不含 4M 基本不覆盖的非 BMP 表意字。
///
/// 只过滤**神经输入**；基础候选窗仍保留这些词，用户翻页仍能看到。
pub(super) fn neural_pool_candidate(candidate: &Candidate, leader_weight: f32) -> bool {
    candidate.weight.is_finite()
        && candidate.weight >= leader_weight - NEURAL_POOL_MAX_SCORE_DROP
        && !candidate
            .text
            .chars()
            .any(crate::foundation::candidate::is_rare_ideograph)
}

/// 同步过滤之后还要跑合并、精排、冻结和首帧投影；给它们留的余量。
pub(super) const SYNC_FILTER_RESERVE_US: u64 = 1_500;

/// 同步过滤可花的预算：本帧剩余（扣掉已花的解码与余量）与配置上限取小。
///
/// 两者都为 0（不设限）时返回 0；否则至少 1，让过滤器在预算耗尽时整次跳过。
pub(super) fn sync_filter_budget_us(frame_us: u64, spent_us: u64, cap_us: u64) -> u64 {
    let frame_left = (frame_us > 0).then(|| {
        frame_us
            .saturating_sub(spent_us)
            .saturating_sub(SYNC_FILTER_RESERVE_US)
    });
    let cap = (cap_us > 0).then_some(cap_us);
    match (frame_left, cap) {
        (None, None) => 0,
        (Some(left), None) => left.max(1),
        (None, Some(cap)) => cap,
        (Some(left), Some(cap)) => left.min(cap).max(1),
    }
}

#[cfg(test)]
mod sync_filter_budget_tests {
    use super::*;

    #[test]
    fn budget_is_the_frame_remainder_after_decode() {
        assert_eq!(sync_filter_budget_us(16_000, 4_000, 20_000), 10_500);
        assert_eq!(sync_filter_budget_us(16_000, 4_000, 6_000), 6_000);
        assert_eq!(
            sync_filter_budget_us(16_000, 15_000, 20_000),
            1,
            "耗尽仍非 0"
        );
        assert_eq!(sync_filter_budget_us(16_000, 0, 0), 14_500);
        assert_eq!(sync_filter_budget_us(0, 9_000, 0), 0, "都不设限");
    }
}

/// Table surface rerank uses the same interactive frame as pinyin control plane
/// (16 ms). `DecodeRequest.latency_budget_us` stays 0 for table decode itself.
pub(super) const TABLE_SURFACE_FRAME_US: u64 = 16_000;

/// Reorder lexicon exact multi-char rows by character-surface scores.
///
/// Writes only into the eligible slots. History / user-dict / singles / prefix
/// stay put. Fail-open on missing scorer, zero deadband, traditional output,
/// empty context, wildcard code, under two eligible rows, or over budget.
pub(super) fn apply_table_surface_rerank(
    merged: &mut [Candidate],
    preedit: &str,
    context: &str,
    wildcard: bool,
    output_script: crate::protocol::config::OutputScript,
    budget_us: u64,
    scorer: Option<&dyn crate::protocol::stage::TableSurfaceScorer>,
) {
    let Some(scorer) = scorer else {
        return;
    };
    let deadband = scorer.score_deadband();
    if deadband <= 0.0
        || wildcard
        || context.is_empty()
        || output_script == crate::protocol::config::OutputScript::Traditional
        || preedit.is_empty()
    {
        return;
    }
    let eligible: Vec<usize> = merged
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate.is_table_exact()
                && candidate.has_multi_char_word
                && scorer.knows_all(&candidate.text)
        })
        .map(|(index, _)| index)
        .collect();
    if eligible.len() < 2 {
        return;
    }
    let texts: Vec<&str> = eligible
        .iter()
        .map(|&index| merged[index].text.as_str())
        .collect();
    if scorer.estimate_us(context, &texts) > budget_us {
        return;
    }
    let scores = scorer.log_probabilities(context, &texts);
    if scores.len() != eligible.len() {
        return;
    }
    reorder_table_exact_slots(merged, &eligible, &scores, deadband);
}

/// Stable write-back: sort eligible indices by score descending, treating gaps
/// within `deadband` as ties so the original relative order is kept.
pub(super) fn reorder_table_exact_slots(
    merged: &mut [Candidate],
    eligible: &[usize],
    scores: &[f32],
    deadband: f32,
) {
    debug_assert_eq!(eligible.len(), scores.len());
    if eligible.len() < 2 {
        return;
    }
    let mut order: Vec<(usize, f32)> = eligible
        .iter()
        .copied()
        .zip(scores.iter().copied())
        .collect();
    order.sort_by(|a, b| {
        if (a.1 - b.1).abs() <= deadband {
            std::cmp::Ordering::Equal
        } else {
            b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
        }
    });
    let taken: Vec<Candidate> = order
        .iter()
        .map(|&(index, _)| merged[index].clone())
        .collect();
    for (slot, candidate) in eligible.iter().zip(taken) {
        merged[*slot] = candidate;
    }
}

/// Apply the contextual rerank plan to the final ranked full-sentence group.
///
/// This is display order only: partial prefixes keep their base positions and
/// the commit anchor is still selected afterwards by `CommitAnchorSelector`.
fn apply_sync_rerank(
    merged: &mut [Candidate],
    plan: &crate::protocol::stage::SyncRerankPlan,
    raw_len: usize,
) -> bool {
    use crate::foundation::sync_filter_policy::SYNC_DISPLAY_LEXICAL_BLEND;
    use std::collections::HashMap;
    let scores: HashMap<&str, f32> = plan
        .scores
        .iter()
        .map(|(text, score)| (text.as_str(), *score))
        .filter(|(_, score)| score.is_finite())
        .collect();
    let mut positions: Vec<usize> = merged
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            crate::foundation::sync_filter_policy::is_full_sentence_shape(candidate, raw_len)
                && candidate.sentence_axis.full_sentence
                && scores.contains_key(candidate.text.as_str())
        })
        .map(|(index, _)| index)
        .collect();
    if positions.len() < 2 {
        return false;
    }
    positions.sort_unstable();
    let fused = |index: usize| -> f32 {
        scores[merged[index].text.as_str()] + SYNC_DISPLAY_LEXICAL_BLEND * merged[index].weight
    };
    let mut order = positions.clone();
    order.sort_by(|&a, &b| {
        fused(b)
            .partial_cmp(&fused(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    let reordered: Vec<Candidate> = order.iter().map(|&index| merged[index].clone()).collect();
    let changed = order != positions;
    for (position, candidate) in positions.into_iter().zip(reordered) {
        merged[position] = candidate;
    }
    changed
}

fn debug_candidate_summary(candidates: &[Candidate]) -> String {
    let body = candidates
        .iter()
        .take(24)
        .enumerate()
        .map(|(index, candidate)| {
            format!(
                "{index}:{}({:?},ce={},wc={},full={},fam={},rep={:?})",
                candidate.text,
                candidate.source,
                candidate.consumed_end,
                candidate.word_count,
                candidate.sentence_axis.full_sentence,
                candidate.sentence_axis.family_key,
                candidate.sentence_axis.replacement,
            )
        })
        .collect::<Vec<_>>()
        .join(" | ");
    format!("n={} | {body}", candidates.len())
}

impl Scheduler {
    /// A13 §6.3：控制面入口——Scheduler 在 EffectivePolicy 下收窄出 InferencePlan；
    /// 不得把 PolicyEvaluator 当成计划构建器，也不得重新打开策略禁止的能力。
    ///
    /// ★ D3（2026-08-19）：ContextSnapshot 进入 PolicyEvaluator——G5 过滤后的
    /// 当前焦点上下文若 fail-closed（password / Stale / Unknown 安全上下文，
    /// §4.6 纪律 5）→ EffectivePolicy 禁 cloud / 禁 memory / 禁个性化（神经重排）。
    pub fn inference_plan(&self) -> InferencePlan {
        self.inference_plan_under(&self.effective_policy())
    }

    pub(super) fn inference_plan_under(&self, policy: &EffectivePolicySnapshot) -> InferencePlan {
        let cfg = self.config.read().unwrap().clone();
        let input = self.input.input_state();
        let barrier = self.reconciliation_barrier();
        // CompositionState.password_mode 与 PrivacyEnvelope::Secret 同为禁增强事实；
        // 计划收窄须二者合取（平台可只写 password_mode 而不经 ContextMirror）。
        let password = self.store.get().password_mode;
        InferencePlan {
            mode: input.mode,
            scheme: input.scheme,
            segmentation: true,
            phonetic_fuzzy: cfg.fuzzy_enabled,
            typo_correction: cfg.correction_enabled,
            lexical_sources: vec![
                LexicalSource::Static,
                LexicalSource::Delta,
                LexicalSource::UserLexicon,
            ],
            decoder: DecoderKind::BeamSearch,
            base_lm: None,
            neural_rerank: if barrier || !policy.neural_allowed || password {
                NeuralPolicy::default()
            } else {
                cfg.neural_rerank
            },
            cloud_sentence: if !barrier && policy.cloud_allowed && !password && cfg.llm.is_ready() {
                CloudSentence::Enabled { provider_id: 0 }
            } else {
                CloudSentence::Disabled
            },
            // 同步 Critical Path：交互帧 16ms；异步能力门仍用 policy.max_latency_ms。
            latency_budget_us: 16_000,
        }
    }

    /// A13：最近一次控制面产出的 InferencePlan（None = 尚未按键）
    pub fn last_inference_plan(&self) -> Option<InferencePlan> {
        self.last_plan.read().unwrap().clone()
    }

    /// ★ D5 §4.2：最近一次 Stage C 产出的 InferenceResult（None = 尚未冻结候选）
    pub fn last_inference_result(&self) -> Option<InferenceResult> {
        self.last_inference.read().unwrap().clone()
    }

    /// A12：最近一次编辑路径分派 Tier（None = 尚未分派）
    pub fn edit_path_tier(&self) -> Option<EditPathTier> {
        match self.last_edit_tier.load(Ordering::Relaxed) {
            0 => Some(EditPathTier::Tier1FullRedecode),
            1 => Some(EditPathTier::Tier2MarkovHorizon),
            2 => Some(EditPathTier::Tier3Resegment),
            _ => None,
        }
    }

    /// Paint-only preedit. CoreState keeps raw keys.
    pub(super) fn paint_preedit(&self, raw: &str) -> String {
        let show_raw = self.config.read().unwrap().shuangpin_show_raw;
        self.input.display_preedit(raw, show_raw)
    }

    /// 构造 Stage A QueryPlan（§4.5 / §4.2，P2）—— scheme/mode 来自 InputService 单一事实源
    ///
    /// 统一入口：后续 Stage A 执行器接线（FullPinyin / Abbreviation / Shuangpin 语义下发）都从
    /// 本方法取 scheme，杜绝多份 scheme 状态。Shuangpin 的键序→全拼归一在 Stage A 分段层完成
    /// （auri-input `shuangpin::normalize_with`，经 `InputService::segment` 产出归一流）。
    pub fn query_plan_for<'a>(&self, preedit: &'a str) -> QueryPlan<'a> {
        let input = self.input.input_state();
        let pinyin = PinyinQuery::new(preedit.as_bytes(), input.scheme);
        let mut plan = QueryPlan::new(pinyin, CorrectionPolicy::default());
        plan.mode = input.mode;
        plan
    }

    /// 本地 1–4 token 生成。只在草稿带稳定音节路径时写入建议位，不写用户记忆。
    pub fn offer_local_generative(
        &self,
        surface: &str,
        extension_raw: &str,
        lexical_hit: bool,
        score_ar: f32,
        score_lm: f32,
        timed_out: bool,
    ) -> bool {
        let state = self.store.get();
        let LocalDraftFate::Admit(draft) = prepare_local_draft(
            surface,
            &state.preedit_str(),
            extension_raw,
            lexical_hit,
            score_ar,
            score_lm,
            timed_out,
            IntentToken(self.intent_token.load(Ordering::Relaxed)),
            CompositionRevision(state.revision),
            CoreEpoch(state.epoch),
        ) else {
            return false;
        };
        let path_syllables: Vec<String> = draft
            .generating_path
            .syllable_sequence
            .iter()
            .filter_map(|atom| match atom {
                crate::protocol::query::SyllableAtom::SyllableId(id) => {
                    crate::foundation::syllables::SYLLABLES
                        .get(*id as usize)
                        .map(|syllable| (*syllable).to_string())
                }
                _ => None,
            })
            .collect();
        if path_syllables.len() != draft.generating_path.syllable_sequence.len() {
            return false;
        }
        self.apply_async_result(
            AsyncResultEvent::GenerativeResult {
                intent: draft.intent,
                revision: draft.revision,
                core_epoch: draft.core_epoch,
                text: draft.realization,
                path_syllables,
            },
            None,
        )
    }

    pub(super) fn decode_trie(&self) -> crate::foundation::syllables::SyllableTrie {
        crate::foundation::syllables::build_syllable_trie()
    }

    /// 大小写混排投影：组合区保留用户敲的大小写，解码用小写视图。
    ///
    /// 候选族（按输入形态）：
    /// - 混排：字面前缀 + 拼音尾巴（`Agu` → A股），或拼音前缀 + 全大写/数字
    ///   尾巴（`fenxiAI` → 分析AI）；
    /// - 原文：用户实际敲的 raw，回车/原文候选保证输入保真；
    /// - 纯拼音：整串小写视图的汉字候选（`niHao` → 你好）。
    ///
    /// 整串 camelCase（`macOS` / `iPhone` / `eBay`）没有可解析拼音，只给原文；
    /// 不硬造 `马cOS`、`鄂Bay` 这类伪混排。
    ///
    /// 这是**两段式候选适配器**，不是通用多段分段器。多段混排
    /// （`AguETF`、`fenxiAIjishu`、`macOS系统`）目前回落原文；产品若要做
    /// 中英混输，正确做法是把 literal 作为现有 decoder/lattice 的 edge，
    /// 统一 tokenization / span / commit，而不是在这里继续加规则。
    pub(super) fn project_case_mixed(&self, fact: CompositionState) -> BasePipelineOutput {
        use crate::runtime::latin_word::{
            has_uppercase_run, is_known_mixed, known_mixed_first, split_two_segment,
            TwoSegmentSplit,
        };

        let raw = fact.preedit_str();
        let raw_len = raw.len();
        let lower = raw.to_ascii_lowercase();
        let scheme = self.current_input_scheme();
        let context: Vec<String> = fact.context.to_vec();

        fn push_unique(out: &mut Vec<String>, text: &str) {
            if !text.is_empty() && !out.iter().any(|t| t == text) {
                out.push(text.to_string());
            }
        }

        // 只有全拼能做“拼音段 ↔ 字面段”的结构切分；双拼/简拼/Wubi 的键序
        // 不是全拼音节，仍走整串小写解码 + 原文，避免误切。
        let split = if scheme == InputScheme::FullPinyin {
            split_two_segment(&raw)
        } else {
            TwoSegmentSplit::NoSplit
        };

        let starts_upper = raw
            .chars()
            .next()
            .map(|c| c.is_ascii_uppercase())
            .unwrap_or(false);
        let has_lower = raw.chars().any(|c| c.is_ascii_lowercase());
        // 单字母前缀的 camelCase（`eBay`、`iPhone`、`aGu`）也是字面 token；
        // 两字母以上的小写前缀才可能是拼音（`niHao`）。
        let one_letter_prefix = raw
            .char_indices()
            .find(|(_, c)| c.is_ascii_uppercase())
            .is_some_and(|(idx, _)| idx == 1);
        // 全大写/数字的开头（`H`、`CPU`、`H264`）是纯字面 token：只给原文。
        // 否则 `H` 会多出「哈/和」等纯拼音候选，数字键就会去选词而不是续写 H264。
        // `macOS` 这类含连续大写的 camelCase 也只给原文，避免 `macos` 被
        // 小写解码成「马超是」后抢占空格。
        let literal_only = !matches!(scheme, InputScheme::Table(_))
            && ((starts_upper && !has_lower) || has_uppercase_run(&raw) || one_letter_prefix);

        let (mixed, strong) = match &split {
            TwoSegmentSplit::LiteralPrefix { prefix, pinyin } => {
                let han = self.decode_case_view(pinyin, &context);
                let mut texts: Vec<String> =
                    han.into_iter().map(|h| format!("{prefix}{h}")).collect();
                known_mixed_first(&mut texts);
                let strong = texts.iter().any(|t| is_known_mixed(t));
                (texts, strong)
            }
            TwoSegmentSplit::PinyinPrefix { pinyin, suffix } => {
                let han = self.decode_case_view(pinyin, &context);
                let top_is_word = han.first().map(|h| h.chars().count() >= 2).unwrap_or(false);
                let prefix_is_long = pinyin.chars().count() >= 4;
                let mut texts: Vec<String> =
                    han.into_iter().map(|h| format!("{h}{suffix}")).collect();
                known_mixed_first(&mut texts);
                let strong =
                    top_is_word || prefix_is_long || texts.iter().any(|t| is_known_mixed(t));
                (texts, strong)
            }
            TwoSegmentSplit::NoSplit => (Vec::new(), false),
        };

        // 纯拼音是兜底解释，不是每次都要付一次解码：
        // - 纯字面 token（H/CPU/H264/macOS/eBay）不需要；
        // - 有强混排搭配的字面前缀（A股/AI分析）也不需要，混排+原文已经够；
        // - 弱字面前缀（Zhong）和拼音前缀（niHao/fenxiAI）保留。
        let skip_pure = match &split {
            TwoSegmentSplit::NoSplit => literal_only,
            TwoSegmentSplit::LiteralPrefix { .. } => strong,
            TwoSegmentSplit::PinyinPrefix { .. } => false,
        };
        let pure = if skip_pure {
            Vec::new()
        } else {
            self.decode_case_view(&lower, &context)
        };

        let mut ordered: Vec<String> = Vec::new();
        match &split {
            TwoSegmentSplit::LiteralPrefix { .. } => {
                if strong {
                    if let Some(top) = mixed.first() {
                        push_unique(&mut ordered, top);
                    }
                    push_unique(&mut ordered, &raw);
                    for text in mixed.iter().skip(1) {
                        push_unique(&mut ordered, text);
                    }
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                } else {
                    push_unique(&mut ordered, &raw);
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                    for text in &mixed {
                        push_unique(&mut ordered, text);
                    }
                }
            }
            TwoSegmentSplit::PinyinPrefix { .. } => {
                if strong {
                    if let Some(top) = mixed.first() {
                        push_unique(&mut ordered, top);
                    }
                    push_unique(&mut ordered, &raw);
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                    for text in mixed.iter().skip(1) {
                        push_unique(&mut ordered, text);
                    }
                } else {
                    push_unique(&mut ordered, &raw);
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                    for text in &mixed {
                        push_unique(&mut ordered, text);
                    }
                }
            }
            TwoSegmentSplit::NoSplit => {
                if matches!(scheme, InputScheme::Table(_)) {
                    // 码表的码不是拼音；大写保留在原文，但汉字候选仍按小写码查，
                    // 否则用户误按 Shift 就只剩原文。
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                    push_unique(&mut ordered, &raw);
                } else if literal_only {
                    push_unique(&mut ordered, &raw);
                } else if starts_upper {
                    // 小写开头且整串能按拼音解（`niHao`）时，汉字优先；否则原文优先。
                    push_unique(&mut ordered, &raw);
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                } else {
                    for text in &pure {
                        push_unique(&mut ordered, text);
                    }
                    push_unique(&mut ordered, &raw);
                }
            }
        }
        ordered.truncate(9);

        let freeze_candidates: Vec<Candidate> = ordered
            .iter()
            .enumerate()
            .map(|(i, text)| {
                Candidate::new(
                    text.clone(),
                    (ordered.len() - i) as f32,
                    CandidateSource::Viterbi,
                    0,
                )
                .with_word_count(1)
                .with_consumed_end(raw_len)
                .with_multi_char_word(text.chars().count() > 1)
            })
            .collect();
        let entries: Vec<CandidateEntry> = freeze_candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| CandidateEntry::from_candidate(c, idx))
            .collect();
        let mut state = base_projection_apply(
            fact,
            BaseProjection {
                candidates: entries,
            },
        );
        state.remaining_syllables.clear();
        state.candidate.set_char_candidates(std::sync::Arc::new([]));
        state.sentence.clear();
        state.segment_adjusted = false;
        state.segment_end = 0;
        state.segment_surface.clear();
        state.candidate.set_current_page(0);
        let display_preedit = state.display_preedit_str();
        BasePipelineOutput {
            state,
            freeze_candidates,
            preedit: display_preedit,
            local_pool: Vec::new(),
            plan: InferencePlan::default(),
        }
    }

    /// 小写视图解码：只返回覆盖整段、且不含 ASCII 字母的候选。
    ///
    /// `consumed_end` 是字节数；ASCII 大小写转换不改变字节长度，所以候选跨度
    /// 仍能对回原始 preedit。
    pub(super) fn decode_case_view(&self, text: &str, context: &[String]) -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        let policy = self.effective_policy();
        let plan = self.inference_plan_under(&policy);
        let constraints = self.policy.project_constraints(
            &policy,
            &self.hardware_snapshot(),
            &self.runtime_snapshot(),
        );
        let pipeline = if policy.candidates_allowed {
            self.capability.filter(&constraints)
        } else {
            Vec::new()
        };
        if pipeline.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for c in self.run_sync_stages(&pipeline, text, plan.latency_budget_us, context) {
            if decode_policy::has_full_coverage(c.consumed_end, text.len(), &c.text)
                && !out.iter().any(|t| t == &c.text)
            {
                out.push(c.text);
            }
        }
        out.truncate(8);
        out
    }

    /// Bounded Base Pipeline + BaseProjectionApply. Does not publish.
    /// Empty capability filter still applies an empty current-revision projection (INV-05).
    /// Local sync stages stay in `filter` even after a slow P95 sample; over-budget
    /// decode degrades this frame only (INV-05), it does not drop Trie from later keys.
    /// P5 table pipeline: history, then exact user-dict rows, then the table
    /// lexicon. No pinyin segmentation, neural pool, or post-frame work.
    pub(super) fn execute_table_pipeline(&self, fact: CompositionState) -> BasePipelineOutput {
        let pipeline_started = Instant::now();
        let preedit = fact.preedit_str();
        let scheme = self.current_input_scheme();
        let cfg = self.config.read().unwrap();
        let req = DecodeRequest {
            scheme,
            mode: fact.mode,
            preedit: preedit.clone(),
            quanpin: vec![preedit.clone()],
            jianpin: false,
            correction_policy: crate::protocol::query::CorrectionPolicy::default(),
            candidate_limit: 0,
            config_epoch: ConfigEpoch(self.config_epoch()),
            latency_budget_us: 0,
        };
        let mut static_candidates = self.decode.decode(&req, &cfg, &[]);
        let fast_filter_budget_us = cfg.fast_filter_budget_us;
        let output_script = cfg.output.output_script;
        drop(cfg);
        let mut history = self.input_history.retrieve_scoped(scheme, &preedit);
        for c in &mut history {
            c.consumed_end = preedit.len();
            c.reading = None;
            c.syllable_ends.clear();
            c.word_count = 1;
            c.table_tier = Some(1);
        }
        let user_words = self.user_words_exact(&preedit);
        let user_candidates: Vec<Candidate> = user_words
            .into_iter()
            .map(|(text, weight)| {
                Candidate::new(text, weight as f32, CandidateSource::UserDict, 0)
                    .with_consumed_end(preedit.len())
                    .with_word_count(1)
                    .with_multi_char_word(true)
            })
            .collect();
        let mut merged =
            Vec::with_capacity(history.len() + user_candidates.len() + static_candidates.len());
        let mut seen = std::collections::HashSet::new();
        for c in history
            .into_iter()
            .chain(user_candidates)
            .chain(static_candidates.drain(..))
        {
            if seen.insert(c.text.clone()) {
                merged.push(c);
            }
        }
        // Surface rerank of lexicon exact multi-char rows, before traditional
        // projection. Traditional output skips the whole slice so collapse
        // survivors stay first-arrival under the pre-rerank order.
        let spent_us = pipeline_started.elapsed().as_micros() as u64;
        apply_table_surface_rerank(
            &mut merged,
            &preedit,
            &fact.context.join(""),
            self.table_wildcard_in_str(&preedit),
            output_script,
            sync_filter_budget_us(TABLE_SURFACE_FRAME_US, spent_us, fast_filter_budget_us),
            self.table_surface_scorer.as_deref(),
        );
        // Output script is a presentation projection, but duplicate surfaces
        // must be collapsed before page/order/highlight are computed. The ABI
        // arena converts as well; converting here makes its paint idempotent
        // and keeps candidate_total consistent with the visible rows.
        let script = output_script;
        if script == crate::protocol::config::OutputScript::Traditional {
            for candidate in &mut merged {
                candidate.text = auri_protocol::script::convert_script(&candidate.text, script);
            }
            let mut projected = std::collections::HashSet::new();
            merged.retain(|candidate| projected.insert(candidate.text.clone()));
        }
        let entries: Vec<CandidateEntry> = merged
            .iter()
            .enumerate()
            .map(|(idx, c)| CandidateEntry::from_candidate(c, idx))
            .collect();
        let mut state = base_projection_apply(
            fact,
            BaseProjection {
                candidates: entries,
            },
        );
        state.remaining_syllables.clear();
        state.candidate.set_char_candidates(std::sync::Arc::new([]));
        state.sentence.clear();
        state.segment_adjusted = false;
        state.segment_end = 0;
        state.segment_surface.clear();
        state.candidate.set_current_page(0);
        state.preedit_layout = crate::state::composition::PreeditLayout::Raw;
        let display_preedit = state.display_preedit_str();
        BasePipelineOutput {
            state,
            freeze_candidates: merged,
            preedit: display_preedit,
            local_pool: Vec::new(),
            plan: InferencePlan::default(),
        }
    }

    /// Dispatch to the pinyin or table pipeline selected at assembly.
    pub(super) fn execute_pipeline(&self, fact: CompositionState) -> BasePipelineOutput {
        if self.is_table() {
            self.execute_table_pipeline(fact)
        } else {
            self.execute_base_pipeline(fact)
        }
    }

    pub(super) fn execute_base_pipeline(&self, fact: CompositionState) -> BasePipelineOutput {
        let pipeline_started = Instant::now();
        self.invalidate_enhancement();
        // 任何大写都走大小写混排投影：组合区保留 raw 大小写，解码统一走小写
        // 视图。这样 `niHao` 仍能出「你好」，`macOS` 只出原文，`Agu`/`fenxiAI`
        // 同时出混排候选；不会再出现“同一 chord 在空组合/拼音中两种含义”。
        if fact.preedit_str().chars().any(|c| c.is_ascii_uppercase()) {
            return self.project_case_mixed(fact);
        }
        let policy = self.effective_policy();
        let plan = self.inference_plan_under(&policy);
        *self.last_plan.write().unwrap() = Some(plan.clone());
        let constraints = self.policy.project_constraints(
            &policy,
            &self.hardware_snapshot(),
            &self.runtime_snapshot(),
        );
        let pipeline = if policy.candidates_allowed {
            self.capability.filter(&constraints)
        } else {
            Vec::new()
        };
        let preedit = fact.preedit_str();
        let frozen_end = fact
            .segment_model
            .constraints
            .iter()
            .filter(|c| {
                c.mode == crate::protocol::segment::SpanMode::Frozen
                    && c.source == crate::protocol::segment::SpanSource::UserSelection
            })
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        let composition_raw = if frozen_end > 0 && frozen_end < preedit.len() {
            preedit[frozen_end..].to_string()
        } else {
            preedit.clone()
        };
        let scoped = fact.segment_adjusted
            && fact.segment_end > frozen_end
            && fact.segment_end < preedit.len();
        let decode_input = if scoped {
            preedit[frozen_end..fact.segment_end].to_string()
        } else {
            composition_raw.clone()
        };
        let mut context: Vec<String> = fact.context.to_vec();
        // 宿主前文在前。刚局部上屏的词放在最后，残部解码用它做紧邻上文。
        for w in surrounding_prefix_words(
            self.context_snapshot()
                .as_ref()
                .map(|s| s.text.surrounding_before.as_str())
                .unwrap_or(""),
        ) {
            if !context.iter().any(|c| c == &w) {
                context.push(w);
            }
        }
        for acc in &fact.accumulated_chars {
            context.retain(|c| c != acc);
            context.push(acc.clone());
        }

        let decode_trie = self.decode_trie();
        let report = decode_policy::parse_input(&decode_trie, &decode_input);
        let correction_on = self.config.read().unwrap().correction_enabled;
        let literal_fallback = report.skip_lattice(correction_on);
        let mut sync_candidates = if pipeline.is_empty() || literal_fallback {
            if pipeline.is_empty() {
                debug!("No capabilities available under current constraints");
            }
            Vec::new()
        } else {
            self.run_sync_stages(&pipeline, &decode_input, plan.latency_budget_us, &context)
                .into_iter()
                .filter(|c| !c.text.chars().any(|ch| ch.is_ascii_alphabetic()))
                .collect()
        };
        let debug_pre_filter =
            crate::runtime::diagnostics::debug_timing_enabled().then(|| sync_candidates.clone());
        // P2-B3c: read Pinned/Preferred evidence before the sync filter so a
        // pinned surface is availability-protected. No score is changed here.
        let preference_evidence = {
            let (habit_enabled, history_enabled) = {
                let cfg = self.config.read().unwrap();
                (cfg.segment_habit_enabled, cfg.input_history_enabled)
            };
            if habit_enabled || history_enabled {
                let surfaces: Vec<&str> = sync_candidates
                    .iter()
                    .map(|candidate| candidate.text.as_str())
                    .collect();
                crate::runtime::preference::PreferenceEvidenceResolver {
                    habit: &*self.segment_habit,
                    history: &*self.input_history,
                }
                .resolve(
                    self.current_input_scheme(),
                    &decode_input,
                    &surfaces,
                    now_ms(),
                )
            } else {
                Vec::new()
            }
        };
        if !preference_evidence.is_empty() {
            for candidate in &mut sync_candidates {
                if preference_evidence.iter().any(|evidence| {
                    evidence.preference_kind
                        == crate::protocol::lexical::preference::PreferenceKind::Pinned
                        && evidence.surface == candidate.text
                }) {
                    candidate.sentence_axis.protected = true;
                }
            }
        }
        let experimental_unfiltered = self.config.read().unwrap().neural_experimental_unfiltered;
        let pre_filter_pool: Option<Vec<(String, f32)>> = self.sync_filter.as_ref().map(|_| {
            let leader_weight = sync_candidates.first().map(|c| c.weight).unwrap_or(0.0);
            sync_candidates
                .iter()
                .filter(|c| experimental_unfiltered || neural_pool_candidate(c, leader_weight))
                .take(NEURAL_POOL_TOP_N)
                .map(|c| (c.text.clone(), c.weight))
                .collect()
        });
        let mut sync_filter_truncated = false;
        if let Some(filter) = &self.sync_filter {
            let spent_us = pipeline_started.elapsed().as_micros() as u64;
            let budget_us = sync_filter_budget_us(
                u64::from(plan.latency_budget_us),
                spent_us,
                self.config.read().unwrap().fast_filter_budget_us,
            );
            let outcome = filter.filter(
                &decode_input,
                &context.join(""),
                &mut sync_candidates,
                budget_us,
            );
            sync_filter_truncated = matches!(
                outcome,
                crate::protocol::stage::SyncFilterOutcome::Applied {
                    truncated: true,
                    ..
                }
            );
            if crate::runtime::diagnostics::debug_timing_enabled() {
                eprintln!(
                    "⏱ 4m-filter input={decode_input} spent={spent_us}us budget={budget_us}us {outcome:?}"
                );
            }
            let shadow = filter.rerank_plan();
            *self.last_sync_rerank_plan.write().unwrap() = shadow;
            *self.last_sync_filter_outcome.write().unwrap() = Some(outcome);
        }
        let scoped_sentence = if scoped && !pipeline.is_empty() && !literal_fallback {
            let full = self.run_sync_stages(
                &pipeline,
                &composition_raw,
                plan.latency_budget_us,
                &context,
            );
            conversion_sentence(&full, composition_raw.len())
        } else {
            String::new()
        };
        // 局部上屏切走了整句前缀时，槽 0 用这句剩下的部分，不用残部从零解码的结果。
        let continuation = if !fact.accumulated_chars.is_empty() && !fact.sentence.is_empty() {
            Some(fact.sentence.clone())
        } else {
            None
        };
        // 未改段的长句：槽 0 保留整段最佳结果。默认段仍记路径上的第一个词，
        // 供 Shift 改段；候选不再收成只解码这一段。
        let mut default_head: Option<(usize, String)> = None;
        let mut sentence_slot: Option<Candidate> = None;
        if continuation.is_none() && !scoped && !fact.segment_adjusted && !pipeline.is_empty() {
            if let Some(top) = sync_candidates.first() {
                if let Some((head_end, head_text)) = default_segment_head(top, decode_input.len()) {
                    default_head = Some((head_end, head_text));
                    sentence_slot = Some(top.clone());
                }
            }
        }
        let leader_weight = sync_candidates.first().map(|c| c.weight).unwrap_or(0.0);
        let mut local_pool: Vec<(String, f32)> = sync_candidates
            .iter()
            .filter(|c| experimental_unfiltered || neural_pool_candidate(c, leader_weight))
            .take(NEURAL_POOL_TOP_N)
            .map(|c| (c.text.clone(), c.weight))
            .collect();
        if sync_filter_truncated {
            if let Some(pre) = pre_filter_pool {
                for (text, weight) in pre {
                    if local_pool.len() >= NEURAL_POOL_TOP_N {
                        break;
                    }
                    if !local_pool.iter().any(|(existing, _)| existing == &text) {
                        local_pool.push((text, weight));
                    }
                }
            }
        }
        let merged = merge_candidates(sync_candidates, self.current_input_scheme(), &decode_input);
        // Stage C：个性化特征顺序（Memory 已删除）：
        // coverage rerank → RecentUsage soft boost → Habit hard reorder → 统一 tier。
        // History/UserDict retrieval 已在 ranker 前完成；改顺序必须同步 RFC/测试。
        let fused = merged;
        let scheme = self.current_input_scheme();
        let (_, history_enabled) = {
            let cfg = self.config.read().unwrap();
            (cfg.segment_habit_enabled, cfg.input_history_enabled)
        };
        let history_candidates = if history_enabled {
            self.input_history.retrieve_scoped(scheme, &decode_input)
        } else {
            Vec::new()
        };
        let userdict: Vec<Candidate> = self
            .user_words_exact(&decode_input)
            .into_iter()
            .map(|(text, weight)| {
                let ends = if scheme == crate::protocol::mode::InputScheme::FullPinyin {
                    crate::foundation::syllables::han_aligned_syllable_ends(&decode_input, &text)
                } else {
                    Vec::new()
                };
                Candidate::new(text, weight as f32, CandidateSource::UserDict, 0)
                    .with_consumed_end(decode_input.len())
                    .with_word_count(1)
                    .with_multi_char_word(true)
                    .with_syllable_ends(ends)
            })
            .collect();
        // P2：近期使用是 History 的派生特征；History 关闭时同样不参与排序。
        let recent_usage = if history_enabled {
            let surfaces: Vec<&str> = fused.iter().map(|c| c.text.as_str()).collect();
            self.input_history
                .recent_usage_for_scoped(scheme, now_ms(), &surfaces)
        } else {
            Vec::new()
        };
        self.replay
            .observe_rank(scheme, &decode_input, &fused, &recent_usage);
        // Atomic+Complete: LexicalEnumerationOrder 贯穿；禁止 Ranker/habit 改主窗序。
        let atomic_complete = matches!(
            (
                self.decode.last_candidate_scope(),
                self.decode.last_enumeration_completeness()
            ),
            (
                crate::foundation::decode_policy::CandidateScope::AtomicSyllable { .. },
                crate::foundation::decode_policy::EnumerationCompleteness::Complete
            )
        );
        // P5-0：任意长度输入左端 Atomic（yixiu→yi / yixinyiyi→yi）与简拼首声母
        // （fdsf→f / zh→zh）都保留完整单字块；歧义切分（fangan→fang/fan）保序挂后。
        let trie_for_lead = self.decode_trie();
        let leading_atomic_lens: Vec<usize> =
            crate::foundation::decode_policy::leading_atomic_syllables(
                &trie_for_lead,
                &decode_input,
            )
            .into_iter()
            .map(str::len)
            .collect();
        let leading_open_len: Option<usize> = if leading_atomic_lens.is_empty() {
            crate::foundation::decode_policy::leading_open_initial(&trie_for_lead, &decode_input)
                .map(str::len)
        } else {
            None
        };
        let keep_full_snapshot =
            atomic_complete || !leading_atomic_lens.is_empty() || leading_open_len.is_some();
        let truncated_char_lens: Vec<usize> = if !leading_atomic_lens.is_empty() {
            leading_atomic_lens
        } else if let Some(len) = leading_open_len.filter(|&len| len < decode_input.len()) {
            vec![len]
        } else {
            Vec::new()
        };
        let (mut merged, rank_trace) = if atomic_complete {
            (
                fused,
                crate::runtime::candidate_rank::RankTrace {
                    policy_version: 0,
                    raw_len: decode_input.len(),
                    entries: Vec::new(),
                },
            )
        } else if !truncated_char_lens.is_empty() {
            let (phrase_part, first_syl_part): (Vec<_>, Vec<_>) =
                fused.into_iter().partition(|c| {
                    !(truncated_char_lens.contains(&c.consumed_end)
                        && c.word_count == 1
                        && c.text.chars().count() == 1
                        && c.consumed_end > 0
                        && c.consumed_end < decode_input.len())
                });
            let (ranked, trace) = CandidateRanker::rank_with_trace(CandidateRankRequest {
                candidates: phrase_part,
                raw: &decode_input,
                scheme,
                // P2-B3c: production ordering uses the unified evidence path;
                // the legacy hard habit reorder remains only for old tests.
                habit: None,
                history_candidates,
                recent_usage,
                userdict,
                sentence_slot,
                continuation: continuation.as_deref(),
            });
            let mut out = ranked;
            out.extend(first_syl_part);
            (out, trace)
        } else {
            CandidateRanker::rank_with_trace(CandidateRankRequest {
                candidates: fused,
                raw: &decode_input,
                scheme,
                // P2-B3c: production ordering uses the unified evidence path;
                // the legacy hard habit reorder remains only for old tests.
                habit: None,
                history_candidates,
                recent_usage,
                userdict,
                sentence_slot,
                continuation: continuation.as_deref(),
            })
        };
        *self.last_rank_trace.write().unwrap() = Some(rank_trace);
        // C2：4M contextual display order for eligible full sentences, plus
        // the narrow 的/地/得 Exact short-word peer reorder when the filter
        // produced a promote_margin plan.
        if let Some(plan) = self.last_sync_rerank_plan.read().unwrap().clone() {
            let mut canary = self.sync_rerank_canary.lock().unwrap();
            canary.frames += 1;
            canary.plans += 1;
            canary.would_change += u64::from(plan.would_change);
            let applied = if plan.promote_margin > 0.0 {
                crate::foundation::sync_filter_policy::apply_de_particle_display_rerank(
                    &mut merged,
                    &plan.scores,
                    plan.promote_margin,
                )
            } else {
                apply_sync_rerank(&mut merged, &plan, decode_input.len())
            };
            if applied {
                canary.applied += 1;
            }
        }
        // P2-B3c: history/userdict candidates are added after the pre-filter
        // evidence snapshot. Re-resolve on the full ranked set so a Preferred
        // surface that only exists in History/UserDict is not missed.
        let order_evidence = {
            let cfg = self.config.read().unwrap();
            let enabled = cfg.segment_habit_enabled || cfg.input_history_enabled;
            drop(cfg);
            if enabled {
                let surfaces: Vec<&str> = merged
                    .iter()
                    .map(|candidate| candidate.text.as_str())
                    .collect();
                crate::runtime::preference::PreferenceEvidenceResolver {
                    habit: &*self.segment_habit,
                    history: &*self.input_history,
                }
                .resolve(
                    self.current_input_scheme(),
                    &decode_input,
                    &surfaces,
                    now_ms(),
                )
            } else {
                Vec::new()
            }
        };
        crate::runtime::candidate_rank::apply_preference_within_coverage(
            &mut merged,
            decode_input.len(),
            &order_evidence,
        );
        // P3：标出默认提交锚点。Selector 只看合并/排序后的候选资格，不看来源
        // 身份；候选集合与提交锚点必须在同一位置。
        let anchor = crate::runtime::commit_frame::select_commit_anchor(
            &merged,
            decode_input.len(),
            fact.segment_adjusted,
            continuation.is_some(),
            scoped,
        );
        if let Some(index) = anchor.index {
            if index != 0 {
                merged.swap(0, index);
            }
            if let Some((head_end, head_text)) =
                default_segment_head(&merged[0], decode_input.len())
            {
                default_head = Some((head_end, head_text));
            }
        }
        // P5：CandidateRanker 已拥有最终顺序；调用方只能读取，不能再 place/promote。
        // P3：空格在焦点仍为第 1 条时上屏的是显式 anchor，不能取同步阶段的原始队首。
        let sentence = if let Some(tail) = &continuation {
            tail.clone()
        } else if scoped {
            scoped_sentence
        } else if anchor.index.is_some() {
            merged[0].text.clone()
        } else {
            conversion_sentence(&merged, decode_input.len())
        };
        let generation = fact.candidate_generation().saturating_add(1);
        let debug_merged =
            crate::runtime::diagnostics::debug_timing_enabled().then(|| merged.clone());
        let (inference_result, mut freeze_candidates) =
            inference_result_from_limited(merged, generation, !keep_full_snapshot);
        *self.last_inference.write().unwrap() = Some(inference_result);

        // Frozen prefix: decode view is suffix only; commit prepends assembled chars.
        let decode_raw = decode_input.clone();

        // P0c: homogeneous projection from Slot-0 eligibility.
        let trie = trie_for_lead;
        let syllables = self.split_syllables(&decode_raw);
        let slot0 = freeze_candidates.first();
        let best_full = slot0
            .map(|c| {
                let end = if c.consumed_end == 0 {
                    decode_raw.len()
                } else {
                    c.consumed_end
                };
                let singles = c.singles_confident;
                decode_policy::eligible_for_commit(
                    end,
                    decode_raw.len(),
                    &c.text,
                    c.word_count,
                    c.has_multi_char_word,
                    singles,
                )
            })
            .unwrap_or(false);
        let slot0_prefix_residue = slot0
            .map(|c| {
                let end = c.consumed_end;
                end > 0
                    && end < decode_raw.len()
                    && !c.text.chars().any(|ch| ch.is_ascii_alphabetic())
                    && !decode_policy::tail_has_closed_syllable(&trie, &decode_raw[end..])
            })
            .unwrap_or(false);
        // 尾残键把整串切空时，预测边被剪掉也要留下前缀句和首字，不能整表换成拼音。
        // 只对 PrefixPending 放宽：`wm` 这类简拼缺席、以及纯残键 `y`，仍原文直通。
        let has_han_prefix = freeze_candidates
            .iter()
            .any(|c| !c.text.is_empty() && !c.text.chars().any(|ch| ch.is_ascii_alphabetic()));
        let open_tail_pending = syllables.is_empty()
            && decode_policy::parse_input(&trie, &decode_raw).disposition
                == decode_policy::InputDisposition::PrefixPending;
        let best_prefix_residue = slot0_prefix_residue || (open_tail_pending && has_han_prefix);
        // 严格判定：简拼或纠错假设边（Lattice EdgeKind::Abbrev/Correction →
        // CandidateSource::Jianpin/Correction；混输整词兜底亦产出 Jianpin）。
        // 无闭合音节时，这两种、全长汉字或前缀句都留在短语窗，否则原文直通。
        let has_abbrev = freeze_candidates
            .iter()
            .any(|c| c.source.is_abbrev_or_correction());
        // Sync decode is stamped to current Composition revision (§2A.7).
        let lattice = decode_policy::LatticeSnapshot::bound(fact.revision);
        // 槽 0 已经是全长汉字时保持短语窗。未达整词资格也不得改写成首音节单字。
        let slot0_full_han = slot0
            .map(|c| {
                let end = if c.consumed_end == 0 {
                    decode_raw.len()
                } else {
                    c.consumed_end
                };
                decode_policy::has_full_coverage(end, decode_raw.len(), &c.text)
            })
            .unwrap_or(false);
        // 列表里仍有整句/多字阶梯时，禁止因槽 0 是单字就 PerCharFirstSlot 清窗。
        let phrase_or_ladder =
            decode_policy::has_phrase_or_ladder(&freeze_candidates, decode_raw.len());
        let mode = if literal_fallback {
            decode_policy::ProjectionMode::RawPassThrough
        } else {
            decode_policy::projection_mode_admitted(
                lattice,
                fact.revision,
                &trie,
                &decode_raw,
                has_abbrev,
                best_full || slot0_full_han || phrase_or_ladder,
                best_prefix_residue,
            )
            .expect("fresh lattice at fact.revision must admit ProjectionDecision")
        };

        let mut projected = fact.clone();
        // 逐字投影仅在真正切出首音节并填充 char_candidates 后生效；否则本帧
        // 降级为普通词候选投影，保证 freeze_candidates 与 state.candidates 同幅。
        let mut admitted_per_char = false;
        match mode {
            decode_policy::ProjectionMode::PerCharFirstSlot if !syllables.is_empty() => {
                let cuts = decode_policy::visible_cut_maximal(&trie, &decode_raw);
                let first = cuts.first().cloned().unwrap_or_default();
                if !first.is_empty() {
                    let entries = self.query_char(&first);
                    if !entries.is_empty() {
                        freeze_candidates = entries
                            .iter()
                            .map(|e| {
                                Candidate::new(
                                    e.text.clone(),
                                    e.weight,
                                    CandidateSource::Jianpin,
                                    1,
                                )
                                .with_word_count(1)
                                .with_consumed_end(first.len())
                                .with_multi_char_word(false)
                            })
                            .collect();
                        // Remaining queue is suffix syllables only when frozen prefix exists.
                        projected.remaining_syllables = cuts;
                        projected
                            .candidate
                            .set_char_candidates(std::sync::Arc::from(
                                freeze_candidates
                                    .iter()
                                    .enumerate()
                                    .map(|(i, c)| CandidateEntry::from_char_candidate(c, i))
                                    .collect::<Vec<_>>(),
                            ));
                        projected.candidate.set_candidates(std::sync::Arc::new([]));
                        admitted_per_char = true;
                    }
                }
                if !admitted_per_char && freeze_candidates.is_empty() {
                    freeze_candidates =
                        vec![
                            Candidate::new(decode_raw.clone(), 0.0, CandidateSource::Viterbi, 0)
                                .with_word_count(0)
                                .with_consumed_end(decode_raw.len()),
                        ];
                }
            }
            decode_policy::ProjectionMode::RawPassThrough => {
                // Invalid/residual pinyin only — no content-guessed URL/Email/domain.
                freeze_candidates =
                    vec![
                        Candidate::new(decode_raw.clone(), 0.0, CandidateSource::Viterbi, 0)
                            .with_word_count(0)
                            .with_consumed_end(decode_raw.len()),
                    ];
            }
            _ => {}
        }

        let frozen_entries: Vec<CandidateEntry> = freeze_candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| CandidateEntry::from_candidate(c, idx))
            .collect();
        // ★ 仅当真正成功切出首音节并填充 char_candidates 时才按逐字模式封装状态；
        //   否则走 base_projection_apply，避免候选集与界面 freeze 错位脱节。
        let mut state = if admitted_per_char {
            let mut s = projected;
            s.candidate.set_generation(generation);
            s.candidate.set_candidates(std::sync::Arc::new([]));
            // Phrase flip can leave current_page > 0; char list is a new set — show page 0.
            // (handle_enter/next_per_char already reset; projection must match.)
            s.candidate.set_current_page(0);
            s
        } else {
            let mut s = base_projection_apply(
                projected,
                BaseProjection {
                    candidates: frozen_entries,
                },
            );
            s.remaining_syllables.clear();
            s.candidate.set_char_candidates(std::sync::Arc::new([]));
            s
        };
        state.sentence = sentence;
        if crate::runtime::diagnostics::debug_timing_enabled()
            && crate::runtime::diagnostics::text_diagnostics_allowed(&self.effective_policy())
        {
            eprintln!(
                "⏱ candidates input={:?} pre={} merged={} final={}",
                decode_raw,
                debug_pre_filter
                    .as_deref()
                    .map(debug_candidate_summary)
                    .unwrap_or_else(|| "<none>".to_string()),
                debug_merged
                    .as_deref()
                    .map(debug_candidate_summary)
                    .unwrap_or_else(|| "<none>".to_string()),
                debug_candidate_summary(&freeze_candidates),
            );
        }
        if scoped {
            state.segment_surface = state
                .active_candidates()
                .first()
                .map(|c| c.text.clone())
                .unwrap_or_default();
        } else if let Some((head_end, head_text)) = default_head {
            state.segment_adjusted = false;
            state.segment_end = frozen_end + head_end;
            state.segment_surface = head_text;
        } else if !fact.segment_adjusted {
            state.segment_end = 0;
            state.segment_surface.clear();
        } else {
            state.segment_surface.clear();
        }
        // 上下文搭配 → Ghost（Tab 采纳）：如 surrounding「最大」+ haoshi →「耗时」。
        // 不改 StableSlot / Space；仅当搭配词已在全长整词候选中时激活。
        if !admitted_per_char {
            self.maybe_activate_context_ghost(&freeze_candidates, &context, decode_input.len());
        }
        let display_preedit = state.display_preedit_str();
        BasePipelineOutput {
            state,
            freeze_candidates,
            preedit: display_preedit,
            local_pool,
            plan,
        }
    }

    /// 上文搭配命中候选窗内全长整词时，激活 Ghost 供 Tab 采纳（不换槽 0）。
    pub(super) fn maybe_activate_context_ghost(
        &self,
        candidates: &[Candidate],
        context: &[String],
        raw_len: usize,
    ) {
        if candidates.is_empty() || raw_len == 0 {
            return;
        }
        let Some(bm) = self.bigram_fallback() else {
            return;
        };
        // 从最近前置词逆序试：先末二字「最大」再更长短语，命中候选即停。
        let suggestion = context.iter().rev().find_map(|prefix| {
            if prefix.is_ascii() {
                return None;
            }
            let nexts: Vec<String> = bm
                .predict_next(prefix, 8)
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            if nexts.is_empty() {
                return None;
            }
            candidates.iter().find_map(|c| {
                let end = if c.consumed_end == 0 {
                    raw_len
                } else {
                    c.consumed_end
                };
                if end == raw_len
                    && c.word_count == 1
                    && c.text.chars().count() >= 2
                    && nexts.iter().any(|n| n == &c.text)
                {
                    Some(c.text.clone())
                } else {
                    None
                }
            })
        });
        let Some(text) = suggestion else {
            return;
        };
        // 已与槽 0 相同则仍激活：ROW3 数字可采纳，避免只能空格上屏。
        let epoch = self.store.get().epoch;
        const CONF: f32 = 0.72;
        self.activate_ghost(&text, CONF, false, epoch);
    }

    /// 从可见页的词级候选里选出**最多一个**高置信 Emoji。
    ///
    /// 自动内联只接受两种强匹配：
    /// - 关键词完全匹配（`EmojiMatch.score == 3`）；
    /// - 描述完全等于词面（例如「微笑」→ 😊，即使多个 Emoji 共享该关键词）。
    ///
    /// 不做包含/前缀匹配，避免「微笑」把「微笑天使」「微笑猫」「微笑的月亮」
    /// 等大量近似项一起带进内联入口。描述完全匹配优先于仅关键词匹配。
    fn best_emoji_for_candidates(
        &self,
        preedit: &str,
        decoded: &[CandidateEntry],
    ) -> Option<String> {
        if preedit.is_empty() || preedit.len() > EMOJI_QUERY_MAX_BYTES {
            return None;
        }
        if preedit.chars().any(|c| c.is_ascii_uppercase()) {
            return None;
        }

        let mut queries: Vec<&str> = Vec::new();
        for candidate in decoded {
            if candidate.word_count != 1 {
                continue;
            }
            let chars = candidate.text.chars().count();
            if !(2..=EMOJI_QUERY_MAX_CHARS).contains(&chars) {
                continue;
            }
            if candidate.text.chars().any(|c| c.is_ascii()) {
                continue;
            }
            if queries.contains(&candidate.text.as_str()) {
                continue;
            }
            queries.push(candidate.text.as_str());
            if queries.len() >= EMOJI_QUERY_WORDS {
                break;
            }
        }

        let mut best: Option<(u8, String)> = None;
        for query in queries {
            for hit in self.capability.search_emoji(query) {
                let description_exact = hit.description == query;
                let keyword_exact = hit.score == 3;
                if !description_exact && !keyword_exact {
                    continue;
                }
                let rank = if description_exact { 2 } else { 1 };
                if best.as_ref().is_none_or(|(current, _)| rank > *current) {
                    best = Some((rank, hit.emoji));
                    if rank == 2 {
                        break;
                    }
                }
            }
        }
        best.map(|(_, emoji)| emoji)
    }

    /// 把高置信 Emoji 写入 ROW3 建议银行（与其它建议共用到达序槽位）。
    ///
    /// 只占 **一个** 槽；银行已满则自然丢弃。Emoji 不进入 ROW2 候选页，
    /// 因此不会挤占正常字词候选。建议区槽位先到先得，不做固定槽位预留。
    pub(super) fn sync_post_frame_emoji_suggestion(&self, current: &CompositionState) {
        let epoch = current.epoch;
        let enabled = if current.password_mode || !current.is_native() {
            false
        } else {
            let policy = self.effective_policy();
            if !policy.candidates_allowed {
                false
            } else {
                let constraints = self.policy.project_constraints(
                    &policy,
                    &self.hardware_snapshot(),
                    &self.runtime_snapshot(),
                );
                self.capability
                    .filter(&constraints)
                    .iter()
                    .any(|stage| stage.is_sync && stage.id == "Emoji")
            }
        };
        let started = Instant::now();
        let text = if enabled {
            self.best_emoji_for_candidates(&current.preedit_str(), current.page_candidates())
        } else {
            None
        };
        if enabled {
            let elapsed_us = started.elapsed().as_micros() as u64;
            self.capability
                .record_latency("Emoji", (elapsed_us / 1000).max(1));
        }

        let changed = {
            let mut bank = self.ghost_state.lock().unwrap();
            match text {
                Some(text) => bank.replace_channel_inplace(
                    crate::runtime::admission::SuggestionChannel::Emoji,
                    &[text],
                    epoch,
                ),
                None => bank.replace_channel_inplace(
                    crate::runtime::admission::SuggestionChannel::Emoji,
                    &[],
                    epoch,
                ),
            }
        };
        if changed {
            self.publish_suggestion_bank(epoch);
        }
    }

    /// 运行同步 Fast Path 阶段（依赖倒置：capability.filter 阶段序 → decode / search_emoji）
    ///
    /// ★ D6：`latency_budget_us` 为 InferencePlan 控制面产出的 Critical Path 预算，
    ///   随 DecodeRequest 下发解码执行面（预算触顶停止展开，§4.2）。
    pub(super) fn run_sync_stages(
        &self,
        pipeline: &[CapabilityStage],
        preedit: &str,
        latency_budget_us: u32,
        context: &[String],
    ) -> Vec<Candidate> {
        let mut results = Vec::new();

        for meta in pipeline.iter().filter(|m| m.is_sync) {
            let start = std::time::Instant::now();

            match meta.id {
                "Trie" => {
                    // 统一解码管道（分段 + 长度归一化 + Beam 剪枝 Viterbi + 模糊/纠错边 +
                    // 简拼兜底）由 DecodeService 承担；配置经 CoreConfig 传入。
                    // ★ D2（2026-08-19）：Stage A QueryPlan 进入执行链——
                    //   query_plan_for 产出协议 QueryPlan（§4.2 Stage A 输出：scheme/mode/
                    //   纠错策略），经 owned 物化 DecodeRequest（QueryPlan<'a> 借用生命周期
                    //   无法穿越 Arc<dyn DecodeService> trait 对象；物化边界见 stage.rs）
                    //   下发 decode。候选上限/配置代次/延迟预算由控制面补全。
                    // Hot path: borrow the current config instead of cloning
                    // every String/Vec in CoreConfig on each keystroke. The
                    // read guard is scoped to one synchronous decode.
                    let cfg = self.config.read().unwrap();
                    let mut plan = self.query_plan_for(preedit);
                    // 候选池：整键 Atomic → ENUM；Phrase+左端 Atomic（如 yixiu 的 yi）
                    // → 短语帽 + ENUM，保证首音节可完整枚举。page_size 不参与。
                    let trie = crate::foundation::syllables::shared_syllable_trie();
                    plan.candidate_limit =
                        crate::foundation::decode_policy::candidate_pool_limit_for_input(
                            trie,
                            preedit,
                            cfg.max_candidates,
                        ) as u32;
                    plan.config_epoch = ConfigEpoch(self.config_epoch());
                    let seg = self.input.segment(preedit);
                    let req = DecodeRequest::new(
                        plan.scheme,
                        plan.mode,
                        seg,
                        plan.correction_policy,
                        plan.candidate_limit,
                        plan.config_epoch,
                        latency_budget_us,
                    );
                    let context: Vec<String> = context.to_vec();
                    results.extend(self.decode.decode(&req, &cfg, &context));
                }
                "Emoji" => {
                    // Emoji 不进入同步候选流水线，也不插入 ROW2。
                    // 高置信内联入口在按键后处理阶段写入 ROW3 建议银行；
                    // 这里保留阶段身份仅供能力过滤/延迟遥测。
                }
                _ => {}
            }

            let elapsed = start.elapsed().as_micros() as u64;
            // 微秒级延迟：record 接收 ms，做单位转换
            self.capability
                .record_latency(meta.id, (elapsed / 1000).max(1));
            let stage_line =
                crate::runtime::diagnostics::format_sync_stage_timing(meta.id, elapsed as u128);
            if crate::runtime::diagnostics::debug_timing_enabled() {
                crate::runtime::diagnostics::emit_timing_if_slow(elapsed as u128, 500, &stage_line);
            } else if (elapsed as u128) >= crate::runtime::diagnostics::FRAME_BUDGET_US {
                eprintln!("⏱ {stage_line}");
            }
        }

        results
    }

    pub(super) fn cloud_rerank_context(&self, committed: &[String]) -> (String, String) {
        let snap = self.context_snapshot();
        let before = snap
            .as_ref()
            .map(|s| s.text.surrounding_before.as_str())
            .unwrap_or("");
        let after = snap
            .as_ref()
            .map(|s| s.text.surrounding_after.as_str())
            .unwrap_or("");
        cloud_rerank_windows(committed, before, after)
    }
}

#[cfg(test)]
mod neural_pool_tests {
    use super::*;
    use crate::foundation::candidate::{CandidateSource, SentenceAxis};
    use crate::protocol::stage::SyncRerankPlan;

    fn cand(text: &str, weight: f32) -> Candidate {
        Candidate::new(text, weight, CandidateSource::Viterbi, 1)
    }

    fn full_sentence(text: &str, weight: f32, raw_len: usize) -> Candidate {
        Candidate::new(text, weight, CandidateSource::Viterbi, 1)
            .with_consumed_end(raw_len)
            .with_word_count(3)
            .with_sentence_axis(SentenceAxis {
                replacement: crate::foundation::candidate::ReplacementKind::None,
                axis_char: Some(0),
                family_key: 1,
                last_key: 0,
                protected: false,
                full_sentence: true,
            })
    }

    #[test]
    fn sync_rerank_lexical_blend_keeps_strong_exact_over_longer_noise() {
        // Length-calibrated plan already has 候选词 slightly ahead; a strong
        // lexical gap must not let a longer surface reclaim slot 0.
        let raw = "shurufahouxuanci";
        let mut merged = vec![
            full_sentence("输入法候选词", -5.5, raw.len()),
            full_sentence("输入法后续按次", -9.3, raw.len()),
        ];
        let plan = SyncRerankPlan {
            base_index: 0,
            neural_index: 0,
            base_score: -7.45,
            neural_score: -7.45,
            score_margin: 0.0,
            would_change: false,
            scored: 2,
            scores: vec![
                ("输入法候选词".into(), -7.45),
                ("输入法后续按次".into(), -7.55),
            ],
            promote_margin: 0.0,
        };
        assert!(!apply_sync_rerank(&mut merged, &plan, raw.len()));
        assert_eq!(merged[0].text, "输入法候选词");
    }

    #[test]
    fn sync_rerank_lexical_blend_blocks_weak_neural_flip() {
        // Raw plan prefers the longer noise surface; fused lexical prior must
        // keep the Exact whole phrase in slot 0.
        let raw = "shurufahouxuanci";
        let mut merged = vec![
            full_sentence("输入法候选词", -5.5, raw.len()),
            full_sentence("输入法后续按次", -9.3, raw.len()),
        ];
        let plan = SyncRerankPlan {
            base_index: 0,
            neural_index: 1,
            base_score: -7.45,
            neural_score: -6.61,
            score_margin: 0.84,
            would_change: true,
            scored: 2,
            scores: vec![
                ("输入法候选词".into(), -7.45),
                ("输入法后续按次".into(), -6.61),
            ],
            promote_margin: 0.0,
        };
        assert!(!apply_sync_rerank(&mut merged, &plan, raw.len()));
        assert_eq!(merged[0].text, "输入法候选词");
    }

    #[test]
    fn zai_rare_ideograph_is_dropped() {
        let leader = 0.291;
        assert!(neural_pool_candidate(&cand("在", 0.278), leader));
        assert!(
            !neural_pool_candidate(&cand("𠕅", -1.579), leader),
            "底线分 + 非 BMP 生僻字不得进神经池"
        );
        assert!(
            !neural_pool_candidate(&cand("𠕅", 0.28), leader),
            "即使分数接近，4M 不覆盖的非 BMP 表意字也不进神经池"
        );
    }

    #[test]
    fn score_floor_drops_far_tail() {
        let leader = 0.5;
        assert!(neural_pool_candidate(
            &cand("甲", 0.5 - NEURAL_POOL_MAX_SCORE_DROP),
            leader
        ));
        assert!(!neural_pool_candidate(
            &cand("乙", 0.5 - NEURAL_POOL_MAX_SCORE_DROP - 0.001),
            leader
        ));
        assert!(!neural_pool_candidate(&cand("丙", f32::NAN), leader));
    }
}

#[cfg(test)]
mod table_surface_rerank_tests {
    use super::*;
    use crate::foundation::candidate::CandidateSource;
    use crate::protocol::config::OutputScript;
    use crate::protocol::stage::TableSurfaceScorer;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn exact_multi(text: &str, weight: f32) -> Candidate {
        Candidate::new(text, weight, CandidateSource::Viterbi, 0)
            .with_multi_char_word(true)
            .with_word_count(1)
    }

    fn prefix_multi(text: &str, weight: f32) -> Candidate {
        exact_multi(text, weight).with_table_tier(1)
    }

    struct FakeScorer {
        scores: Mutex<HashMap<String, f32>>,
        unknown: Mutex<Vec<String>>,
        deadband: f32,
        estimate_us: u64,
    }

    impl FakeScorer {
        fn new(pairs: &[(&str, f32)], deadband: f32) -> Self {
            let scores = pairs
                .iter()
                .map(|(text, score)| ((*text).to_string(), *score))
                .collect();
            Self {
                scores: Mutex::new(scores),
                unknown: Mutex::new(Vec::new()),
                deadband,
                estimate_us: 1,
            }
        }

        fn with_unknown(self, texts: &[&str]) -> Self {
            *self.unknown.lock().unwrap() = texts.iter().map(|text| (*text).to_string()).collect();
            self
        }

        fn with_estimate(mut self, estimate_us: u64) -> Self {
            self.estimate_us = estimate_us;
            self
        }
    }

    impl TableSurfaceScorer for FakeScorer {
        fn knows_all(&self, text: &str) -> bool {
            !self.unknown.lock().unwrap().iter().any(|u| u == text)
        }

        fn planned_positions(&self, _context: &str, texts: &[&str]) -> usize {
            texts.len()
        }

        fn estimate_us(&self, _context: &str, _texts: &[&str]) -> u64 {
            self.estimate_us
        }

        fn log_probabilities(&self, _context: &str, texts: &[&str]) -> Vec<f32> {
            let scores = self.scores.lock().unwrap();
            texts
                .iter()
                .map(|text| scores.get(*text).copied().unwrap_or(f32::NEG_INFINITY))
                .collect()
        }

        fn score_deadband(&self) -> f32 {
            self.deadband
        }
    }

    #[test]
    fn deadband_blocks_small_gap_and_allows_large_gap() {
        let mut merged = vec![exact_multi("甲乙", 2.0), exact_multi("丙丁", 1.0)];
        reorder_table_exact_slots(&mut merged, &[0, 1], &[1.0, 1.05], 0.1);
        assert_eq!(merged[0].text, "甲乙");
        assert_eq!(merged[1].text, "丙丁");

        reorder_table_exact_slots(&mut merged, &[0, 1], &[1.0, 1.2], 0.1);
        assert_eq!(merged[0].text, "丙丁");
        assert_eq!(merged[1].text, "甲乙");
    }

    #[test]
    fn history_user_prefix_and_singles_stay_put() {
        let scorer = FakeScorer::new(&[("花花草草", 2.0), ("劳斯莱斯", 1.0)], 0.05);
        let mut merged = vec![
            Candidate::new("历史", 9.0, CandidateSource::History, 0)
                .with_table_tier(1)
                .with_multi_char_word(true),
            Candidate::new("用户", 8.0, CandidateSource::UserDict, 0).with_multi_char_word(true),
            exact_multi("劳斯莱斯", 3.0),
            exact_multi("花花草草", 2.0),
            Candidate::new("工", 1.0, CandidateSource::Viterbi, 0).with_word_count(1),
            prefix_multi("式戒", 0.5),
        ];
        let before: Vec<_> = merged.iter().map(|c| c.text.clone()).collect();
        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "上文",
            false,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "历史");
        assert_eq!(merged[1].text, "用户");
        assert_eq!(merged[2].text, "花花草草");
        assert_eq!(merged[3].text, "劳斯莱斯");
        assert_eq!(merged[4].text, "工");
        assert_eq!(merged[5].text, "式戒");
        assert_ne!(before[2], merged[2].text);
    }

    #[test]
    fn skips_when_deadband_zero_budget_traditional_wildcard_or_empty_context() {
        let scorer = FakeScorer::new(&[("花花草草", 2.0), ("劳斯莱斯", 1.0)], 0.0);
        let mut merged = vec![exact_multi("劳斯莱斯", 3.0), exact_multi("花花草草", 2.0)];
        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "上文",
            false,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "劳斯莱斯");

        let scorer =
            FakeScorer::new(&[("花花草草", 2.0), ("劳斯莱斯", 1.0)], 0.05).with_estimate(u64::MAX);
        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "上文",
            false,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "劳斯莱斯");

        let scorer = FakeScorer::new(&[("花花草草", 2.0), ("劳斯莱斯", 1.0)], 0.05);
        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "上文",
            false,
            OutputScript::Traditional,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "劳斯莱斯");

        apply_table_surface_rerank(
            &mut merged,
            "azzz",
            "上文",
            true,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "劳斯莱斯");

        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "",
            false,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "劳斯莱斯");
    }

    #[test]
    fn unknown_surface_stays_while_known_pair_can_swap() {
        let scorer = FakeScorer::new(&[("花花草草", 2.0), ("劳斯莱斯", 1.0)], 0.05)
            .with_unknown(&["生僻词组"]);
        let mut merged = vec![
            exact_multi("劳斯莱斯", 3.0),
            exact_multi("生僻词组", 2.5),
            exact_multi("花花草草", 2.0),
        ];
        apply_table_surface_rerank(
            &mut merged,
            "aaaa",
            "上文",
            false,
            OutputScript::Simplified,
            20_000,
            Some(&scorer),
        );
        assert_eq!(merged[0].text, "花花草草");
        assert_eq!(merged[1].text, "生僻词组");
        assert_eq!(merged[2].text, "劳斯莱斯");
    }
}
