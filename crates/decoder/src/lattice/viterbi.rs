//! ViterbiDecoder implementation.

use super::*;

/// 多字词签名里的他/她/它/祂并成同一组，避免代词变体被当成另一种切分丢掉。
fn fold_ta_pronoun(sig: &str) -> String {
    sig.chars()
        .map(|c| match c {
            '她' | '它' | '祂' => '他',
            other => other,
        })
        .collect()
}

/// 只替换第一处他/她/它/祂。束里常常只有词法更高的「他们」，
/// 「她们」要靠这条补上，同步 4M 才能把她放到首选。
fn ta_pronoun_variants(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let Some(at) = chars
        .iter()
        .position(|c| matches!(c, '他' | '她' | '它' | '祂'))
    else {
        return Vec::new();
    };
    ['她', '他', '它']
        .into_iter()
        .filter(|pronoun| chars[at] != *pronoun)
        .map(|pronoun| {
            let mut next = chars.clone();
            next[at] = pronoun;
            next.into_iter().collect()
        })
        .collect()
}

impl<'a> ViterbiDecoder<'a> {
    /// 创建解码器（基础版，无 Bigram / Delta / Context）
    pub fn new(dict: &'a DictHandle, trie: &'a SyllableTrie) -> Self {
        Self {
            dict,
            delta: None,
            bigram: None,
            trie,
            context: &[],
            prefix_word: None,
            config: DecodeConfig::default(),
            replacement: ReplacementPolicy::default(),
            allow_prefix_anchor: true,
            fuzzy: None,
            correction: None,
            qwerty_max_distance: CORRECTION_MAX_QWERTY_DISTANCE,
            abbrev: None,
            channel_costs: PhoneticCostMatrix::default(),
            weights: ScoreWeights::default(),
            user_size_penalty_n: 0,
            latency_budget_us: 0,
            decode_start: RefCell::new(None),
            tail_completion_cache: RefCell::new(HashMap::new()),
        }
    }

    /// 覆盖全句替换轴开关（默认全开）。
    pub fn with_replacement_policy(mut self, policy: ReplacementPolicy) -> Self {
        self.replacement = policy;
        self
    }

    /// 覆盖信道矩阵（解码服务在模糊关停时仍可注入 Abbrev/Correction 税）。
    pub fn with_channel_costs(mut self, costs: PhoneticCostMatrix) -> Self {
        self.channel_costs = costs;
        self
    }

    /// 启用模糊边（音节级匹配器 + [`PhoneticCostMatrix`]）
    pub fn with_fuzzy(mut self, fuzzy: FuzzyDecodeConfig<'a>) -> Self {
        self.channel_costs = fuzzy.costs;
        self.fuzzy = Some(fuzzy);
        self
    }

    /// 启用简拼边（声母假设 + 惩罚分 δ_abbrev；FullPinyin / QueryAutomaton::Abbreviation）
    pub fn with_abbreviation(mut self, abbrev: AbbrevDecodeConfig) -> Self {
        // 测试/调用方显式 penalty 仍写入矩阵绝对 NLL，与历史 δ_abbrev 对齐。
        self.channel_costs.abbrev_nll = (-abbrev.penalty).max(0.0);
        self.abbrev = Some(abbrev);
        self
    }

    /// 启用纠错边（TypoCorrection + Transposition；由 `CorrectionPolicy` 门控）
    pub fn with_correction(mut self, correction: CorrectionDecodeConfig) -> Self {
        self.channel_costs.correction_nll = (-correction.penalty).max(0.0);
        self.correction = Some(correction);
        self
    }

    /// P2 A/B: override the raw QWERTY substitution radius (default 1.15).
    pub fn with_qwerty_max_distance(mut self, distance: f64) -> Self {
        self.qwerty_max_distance = distance.max(0.0);
        self
    }

    /// 设置评分权重（λ；默认 = P2 硬编码值，A/B 调参用）
    pub fn with_score_weights(mut self, weights: ScoreWeights) -> Self {
        self.weights = weights;
        self
    }

    /// 设置解码配置（音节上限 / Beam 宽度 / 长度归一化指数）
    pub fn with_config(mut self, config: DecodeConfig) -> Self {
        self.config = config;
        self
    }

    /// 带差分层（用户词典）的解码器
    pub fn with_delta(mut self, delta: &'a DeltaLayer) -> Self {
        self.delta = Some(delta);
        self.user_size_penalty_n = delta.len();
        self
    }

    /// 显式设定规模惩罚用的 \(N\)（测试 / 无 delta 快照时）。
    pub fn with_user_size_penalty_n(mut self, n: usize) -> Self {
        self.user_size_penalty_n = n;
        self
    }

    /// \(\Delta_N=\lambda_1\ln(N+1)\)（当前 weights.freq 与 \(N\)）。
    #[inline]
    pub fn user_size_penalty_delta(&self) -> f64 {
        crate::user_size_penalty::penalty_log(self.weights.freq, self.user_size_penalty_n)
    }

    /// 用户边语言分减 \(\Delta_N\)；静态边不变。受 `config.user_dict_size_penalty` 门控。
    #[inline]
    pub fn apply_user_size_penalty(&self, is_user: bool, language: f64) -> f64 {
        crate::user_size_penalty::adjust_language(
            is_user,
            language,
            self.config.user_dict_size_penalty,
            self.user_size_penalty_delta(),
        )
    }

    /// 频次通道语言分（已含可选规模惩罚）。
    #[inline]
    pub(super) fn lexical_ln(&self, is_user: bool, frequency: u16) -> f64 {
        self.apply_user_size_penalty(is_user, self.weights.unigram_log_prob(frequency))
    }

    /// 带 Bigram 语言模型的解码器
    pub fn with_bigram(mut self, bigram: &'a BigramModel) -> Self {
        self.bigram = Some(bigram);
        self
    }

    /// 带上下文的解码器
    pub fn with_context(mut self, context: &'a [String]) -> Self {
        self.context = context;
        self
    }

    /// 设置显式条件重解码前置词（优先级高于 context）
    pub fn with_prefix_word(mut self, prefix_word: Option<&'a str>) -> Self {
        self.prefix_word = prefix_word;
        self
    }

    /// 获取有效前置词：优先显式 prefix_word，其次从 context 逆序找最近的包含中文字符的词段
    pub(super) fn effective_prefix_word(&self) -> Option<&str> {
        if let Some(pw) = self.prefix_word {
            if !pw.is_empty() {
                return Some(pw);
            }
        }
        for w in self.context.iter().rev() {
            if w.chars()
                .any(|c| !c.is_ascii() && !"，。！？；：、“”‘’（）《》".contains(c))
            {
                return Some(w.as_str());
            }
        }
        None
    }

    /// D6 LatencyBudget：设置延迟预算（µs；0 = 不设限）。
    /// 预算耗尽时 DP 逐列提前截断，利用已生成的 Beam 状态收尾。
    pub fn with_latency_budget(mut self, budget_us: u64) -> Self {
        self.latency_budget_us = budget_us;
        self
    }

    /// 主解码入口：给定连续拼音串，返回最优句子候选
    ///
    /// 使用基于音节边界的 lattice DP + Beam 剪枝：
    /// 1. 找出所有合法音节边界位置，并为每个位置计算"最少音节数"
    /// 2. 对任意跨度 [start, end) 查询词典（支持跨音节词如 "shanghai"→"上海"），
    ///    跨度上限基于**音节数**（`max_syllable_beam`）而非字符数
    /// 3. DP 求解：每个音节位置仅保留 `beam_width` 条最优前序路径（Beam Pruning）
    /// 4. 最终按**长度归一化**得分排序输出 Top-N
    pub fn decode(&self, pinyin: &str, max_results: usize) -> Vec<SentenceResult> {
        self.decode_with_cache(pinyin, max_results).0
    }

    /// A12：全量解码并返回 `EditCache`（供下一轮 Tier2 增量复用）
    pub fn decode_with_cache(
        &self,
        pinyin: &str,
        max_results: usize,
    ) -> (Vec<SentenceResult>, EditCache) {
        // D6 LatencyBudget：记录解码开始时点，供 DP 列级超限检查
        if self.latency_budget_us > 0 {
            *self.decode_start.borrow_mut() = Some(Instant::now());
        }
        // Apostrophe is a hard syllable cut (`pi'ao`); letter-only lattice + forced boundaries.
        let (letters, hard_cuts) = kernel::foundation::syllables::strip_apostrophe_cuts(pinyin);
        let input = letters.as_bytes();
        let n = input.len();
        if n == 0 {
            return (vec![], EditCache::default());
        }

        let mut phases = PhaseTimer::start();
        // 1. 收集所有合法音节边界位置（含 0 与 n），并计算每处的最少音节数
        let (boundaries, min_syl, regular_boundaries) =
            self.collect_boundaries(input, n, &hard_cuts);
        phases.mark("bounds");

        // 2. 构建 lattice：对每个跨度 [boundaries[i], boundaries[j]) 收集候选词
        let candidates = self.build_candidate_table(
            &letters,
            &boundaries,
            &min_syl,
            &regular_boundaries,
            &hard_cuts,
        );
        phases.mark("table");

        // 3. Beam 剪枝 DP：best[pos] = 到达 boundaries[pos] 的 ≤beam_width 条最优前序路径
        let best = self.run_dp(&candidates, &letters);
        phases.mark("dp");

        // 4. 结果组装（去重 + 多样性保障 + 全串回退）
        let mut results = self.finalize_results(
            &letters,
            &boundaries,
            &min_syl,
            &candidates,
            &best,
            max_results,
            &hard_cuts,
        );
        phases.mark("finalize");
        phases.emit("full", n, boundaries.len(), 1, &candidates);

        if pinyin.contains('\'') {
            for r in &mut results {
                r.consumed_end = kernel::foundation::syllables::map_letter_offset_to_pinyin(
                    pinyin,
                    r.consumed_end,
                );
                for end in &mut r.syllable_ends {
                    *end = kernel::foundation::syllables::map_letter_offset_to_pinyin(pinyin, *end);
                }
            }
        }

        let cache = EditCache {
            pinyin: pinyin.to_string(),
            validity: CacheValidityIdentity::default(),
            write_guard: CacheWriteGuard::default(),
            boundaries,
            min_syl,
            regular_boundaries,
            candidates,
            best,
            protected: self.has_protected_whole_input(pinyin),
        };
        (results, cache)
    }

    /// A12 Tier2：尾删增量重解码——新输入必须是上一轮输入的**字节前缀**（退格场景）。
    ///
    /// 保留前缀边界/候选/DP 表，仅重建末边界候选列（is_last_span 语义翻转：
    /// 严格匹配 → 前缀匹配）与末位置 DP。返回 None = 不可增量（调用方回退全量）。
    /// 确定性保证：前缀候选表逐字节复用（同输入必同表），差分测试强制
    /// `decode_incremental == decode_with_cache` 全等。
    pub fn decode_incremental(
        &self,
        pinyin: &str,
        prev: &EditCache,
        max_results: usize,
    ) -> Option<(Vec<SentenceResult>, EditCache)> {
        // D6 LatencyBudget：记录解码开始时点
        if self.latency_budget_us > 0 {
            *self.decode_start.borrow_mut() = Some(Instant::now());
        }
        // 证书（一致性检查）：重算前缀边界集合，与缓存必须一致；不一致 → None
        // 升级 Tier3 全量，绝不复用错缓存。
        let (letters, hard_cuts) = kernel::foundation::syllables::strip_apostrophe_cuts(pinyin);
        let input = letters.as_bytes();
        let n = input.len();
        if n == 0
            || prev.pinyin.contains('\'')
            || !prev.pinyin.as_bytes().starts_with(input)
            || prev.boundaries.len() < 2
        {
            return None;
        }
        // Apostrophe in the request changes cut topology — fall back to full decode.
        if pinyin.contains('\'') {
            return None;
        }
        let protected = self.has_protected_whole_input(&letters);
        if protected != prev.protected {
            return None;
        }

        let (fresh_boundaries, fresh_min, fresh_regular) =
            self.collect_boundaries(input, n, &hard_cuts);
        let b_count = fresh_boundaries.len();
        if b_count < 2 || b_count > prev.boundaries.len() {
            return None;
        }
        // 前缀边界（除末位）必须与缓存一致；末位 = 新输入长度 n（尾删语义）
        for (k, &b) in fresh_boundaries.iter().take(b_count - 1).enumerate() {
            if prev.boundaries.get(k) != Some(&b) {
                return None;
            }
        }
        if fresh_boundaries[b_count - 1] != n {
            return None;
        }
        for (k, &s) in fresh_min.iter().take(b_count - 1).enumerate() {
            if prev.min_syl.get(k) != Some(&s) {
                return None;
            }
        }
        for (k, &regular) in fresh_regular.iter().take(b_count - 1).enumerate() {
            if prev.regular_boundaries.get(k) != Some(&regular) {
                return None;
            }
        }

        // 前缀候选列复用（列 0..b_count-1 不变）；末列重建（is_last_span 语义翻转）
        let mut candidates: Vec<Vec<LatticeCandidate>> =
            prev.candidates[..b_count.saturating_sub(1)].to_vec();
        candidates.push(self.build_candidate_column(
            &letters,
            &fresh_boundaries,
            &fresh_min,
            &fresh_regular,
            b_count - 1,
            &hard_cuts,
            !protected,
            self.full_input_has_exact_lexical(&letters),
        ));
        if let Some(ac) = self.abbrev {
            self.seed_pure_abbrev_wholes(&letters, &fresh_boundaries, ac, &mut candidates);
        }
        self.seed_whole_pinyin_exact(
            &letters,
            &fresh_boundaries,
            &fresh_min,
            &[],
            &mut candidates,
        );

        // 前缀 DP 复用；仅重算末位置。
        let mut best: Vec<Vec<DpState>> = prev.best[..b_count.saturating_sub(1)].to_vec();
        let beam = self.beam_width_for(&candidates, letters.len());
        let last_col = self.dp_column(&candidates[b_count - 1], &best[..], &letters, beam);
        best.push(last_col);
        self.rescue_exact_terminal_if_missing(&candidates, &letters, &mut best);

        let results = self.finalize_results(
            &letters,
            &fresh_boundaries,
            &fresh_min,
            &candidates,
            &best,
            max_results,
            &[],
        );
        let cache = EditCache {
            pinyin: letters,
            validity: prev.validity,
            write_guard: CacheWriteGuard::default(),
            boundaries: fresh_boundaries,
            min_syl: fresh_min,
            regular_boundaries: fresh_regular,
            candidates,
            best,
            protected,
        };
        Some((results, cache))
    }

    /// 字母追加增量：`N` 为 `prev.pinyin` 的严格前缀扩展，suffix 全为 ASCII 字母。
    ///
    /// Correctness contract（Freeze）：
    /// - `rebuild_from = min(certificate.prefix_end, old_final)`（含 OldFinal terminal 翻转）
    /// - `[0, rebuild_from)` 为不可变快照；`[rebuild_from, end)` 重建 candidate + DP
    /// - 观测上必须 ≡ `decode_with_cache(N)`（差分测试）
    ///
    /// 返回 `(attempt, Option<(results, cache)>)`；`Fallback` 时 Option 为 None。
    pub fn decode_append_incremental(
        &self,
        pinyin: &str,
        prev: &EditCache,
        max_results: usize,
    ) -> (AppendAttempt, Option<(Vec<SentenceResult>, EditCache)>) {
        // D6 LatencyBudget：记录解码开始时点
        if self.latency_budget_us > 0 {
            *self.decode_start.borrow_mut() = Some(Instant::now());
        }
        let mut phases = PhaseTimer::start();
        let plan = match self.certify_append_rebuild_from(pinyin, prev) {
            Ok(plan) => plan,
            Err(reason) => {
                kernel::diagnostics::emit_timing(&format!("lattice[append]: fallback={reason:?}"));
                return (AppendAttempt::Fallback(reason), None);
            }
        };
        phases.mark("certify");
        let rebuild_from = plan.rebuild_from;
        // rebuild_from == 0：无稳定前缀，直接回退全量（避免半套路径）
        if rebuild_from == 0 {
            return (
                AppendAttempt::Fallback(AppendFallbackReason::PrefixNotReusable),
                None,
            );
        }

        let (letters, hard_cuts) = kernel::foundation::syllables::strip_apostrophe_cuts(pinyin);
        let n = letters.len();
        let protected = self.has_protected_whole_input(&letters);
        if protected != prev.protected {
            return (
                AppendAttempt::Fallback(AppendFallbackReason::ProtectionChanged),
                None,
            );
        }
        // certify 已收集 boundaries；此处不再二次 collect。
        let fresh_boundaries = plan.boundaries;
        let fresh_min = plan.min_syl;
        let fresh_regular = plan.regular_boundaries;
        let b_count = fresh_boundaries.len();
        if b_count < 2 || rebuild_from >= b_count {
            return (
                AppendAttempt::Fallback(AppendFallbackReason::PrefixNotReusable),
                None,
            );
        }
        if prev.candidates.len() < rebuild_from || prev.best.len() < rebuild_from {
            return (
                AppendAttempt::Fallback(AppendFallbackReason::CacheInvalid),
                None,
            );
        }

        phases.mark("bounds");
        // 不可变前缀快照 + 后缀重建（列 0 不执行 lexical build）
        let mut candidates: Vec<Vec<LatticeCandidate>> = vec![Vec::new(); b_count];
        for j in 1..rebuild_from {
            candidates[j] = prev.candidates[j].clone();
        }
        let mut best: Vec<Vec<DpState>> = vec![Vec::new(); b_count];
        best[0] = prev.best[0].clone();
        for j in 1..rebuild_from {
            best[j] = prev.best[j].clone();
        }
        phases.mark("clone");
        for j in rebuild_from.max(1)..b_count {
            candidates[j] = self.build_candidate_column(
                &letters,
                &fresh_boundaries,
                &fresh_min,
                &fresh_regular,
                j,
                &hard_cuts,
                !protected,
                self.full_input_has_exact_lexical(&letters),
            );
        }
        phases.mark("table");
        if let Some(ac) = self.abbrev {
            self.seed_pure_abbrev_wholes(&letters, &fresh_boundaries, ac, &mut candidates);
        }
        self.seed_whole_pinyin_exact(
            &letters,
            &fresh_boundaries,
            &fresh_min,
            &[],
            &mut candidates,
        );
        phases.mark("seed");

        let beam = self.beam_width_for(&candidates, letters.len());
        for j in rebuild_from.max(1)..b_count {
            best[j] = self.dp_column(&candidates[j], &best[..j], &letters, beam);
        }
        // Release 热路径通常能在 deadline 前完成 append，因此不会经过 `run_dp`
        // 的超时分支；但复用的前缀 Beam 可能早已丢失正确多词路径。若末列没有
        // 全长汉字句，必须应用同一 FR-7a Exact 救援契约。
        self.rescue_exact_terminal_if_missing(&candidates, &letters, &mut best);
        phases.mark("dp");

        let results = self.finalize_results(
            &letters,
            &fresh_boundaries,
            &fresh_min,
            &candidates,
            &best,
            max_results,
            &[],
        );
        phases.mark("finalize");
        phases.emit("append", n, b_count, rebuild_from, &candidates);
        let cache = EditCache {
            pinyin: letters,
            validity: prev.validity,
            write_guard: CacheWriteGuard::default(),
            boundaries: fresh_boundaries,
            min_syl: fresh_min,
            regular_boundaries: fresh_regular,
            candidates,
            best,
            protected,
        };
        debug_assert_eq!(
            b_count - rebuild_from,
            cache.boundaries.len() - rebuild_from,
            "rebuilt_columns structural equality"
        );
        (
            AppendAttempt::Reused { rebuild_from },
            Some((results, cache)),
        )
    }

    /// PrefixReuseCertificate → `rebuild_from = min(prefix_end, old_final)`。
    ///
    /// 同时交出已收集的 boundary 三元组，避免 append 热路径二次 `collect_boundaries`。
    pub(super) fn certify_append_rebuild_from(
        &self,
        pinyin: &str,
        prev: &EditCache,
    ) -> Result<AppendRebuildPlan, AppendFallbackReason> {
        if prev.pinyin.is_empty() || prev.pinyin.contains('\'') || prev.boundaries.len() < 2 {
            return Err(AppendFallbackReason::CacheInvalid);
        }
        if pinyin.contains('\'') {
            return Err(AppendFallbackReason::InvalidAppendInput);
        }
        let (letters, hard_cuts) = kernel::foundation::syllables::strip_apostrophe_cuts(pinyin);
        let p_len = prev.pinyin.len();
        let n = letters.len();
        if n <= p_len || !letters.as_bytes().starts_with(prev.pinyin.as_bytes()) {
            return Err(AppendFallbackReason::NotAnAppend);
        }
        // 长串追加若继续复用历史 Beam，会把早期已剪掉的多词路径永久锁死；
        // 例如最终只能得到「我在北京」，无法恢复「…北京大学附近打球」。
        // 半句就整段重解会和跨度收紧叠在同一键上。刷新放到正常一句：
        // 超过 12 个音节，或超过 40 字节。末列在有预算时仍由 Exact 救援刷新。
        const APPEND_INCREMENTAL_MAX_BYTES: usize = 40;
        const APPEND_INCREMENTAL_MAX_SYLLABLES: usize = 12;
        if n > APPEND_INCREMENTAL_MAX_BYTES {
            return Err(AppendFallbackReason::LongInputQualityFloor);
        }
        let suffix = &letters.as_bytes()[p_len..];
        if !suffix.iter().all(|b| b.is_ascii_alphabetic()) {
            return Err(AppendFallbackReason::InvalidAppendInput);
        }

        let old_final = prev.boundaries.len() - 1;
        if prev.boundaries[old_final] != p_len {
            return Err(AppendFallbackReason::CacheInvalid);
        }
        if prev.candidates.len() != prev.boundaries.len()
            || prev.best.len() != prev.boundaries.len()
            || prev.min_syl.len() != prev.boundaries.len()
            || prev.regular_boundaries.len() != prev.boundaries.len()
        {
            return Err(AppendFallbackReason::CacheInvalid);
        }

        // Policy fingerprint（densify eligibility）：决定 abbrev 切点拓扑
        const ABBREV_CUT_MAX_BYTES: usize = 12;
        let abbrev = self.abbrev.is_some();
        let looks = |s: &[u8]| self.trie.find_syllables(s, 0).iter().any(|&e| e > 1);
        let densify = |len: usize, full: bool| abbrev && len <= ABBREV_CUT_MAX_BYTES && !full;
        if densify(p_len, looks(prev.pinyin.as_bytes())) != densify(n, looks(letters.as_bytes())) {
            return Err(AppendFallbackReason::PrefixNotReusable);
        }

        let (fresh_boundaries, fresh_min, fresh_regular) =
            self.collect_boundaries(letters.as_bytes(), n, &hard_cuts);
        if fresh_boundaries.len() < 2 {
            return Err(AppendFallbackReason::PrefixNotReusable);
        }
        // 音节门在边界算完之后：短音节的一句会先于 40 字节触到质量下限。
        if fresh_min.last().copied().unwrap_or(0) > APPEND_INCREMENTAL_MAX_SYLLABLES {
            return Err(AppendFallbackReason::LongInputQualityFloor);
        }

        // certificate.prefix_end = first topology divergence in column space
        let mut prefix_end = old_final;
        for j in 0..old_final {
            if fresh_boundaries.get(j) != Some(&prev.boundaries[j])
                || fresh_min.get(j) != Some(&prev.min_syl[j])
                || fresh_regular.get(j) != Some(&prev.regular_boundaries[j])
            {
                prefix_end = j;
                break;
            }
        }

        if prefix_end >= old_final {
            // 0..old_final-1 拓扑一致即可复用。即使辅音+元音把 |P| 并进更长音节
            // （k→ku / sh→sha），使 fresh_boundaries[old_final] != p_len，
            // 前缀列也不依赖旧末列边界；old_final 本就要重建。
            prefix_end = old_final;
        }

        // rebuild_from = min(all proven divergences)
        Ok(AppendRebuildPlan {
            rebuild_from: prefix_end.min(old_final),
            boundaries: fresh_boundaries,
            min_syl: fresh_min,
            regular_boundaries: fresh_regular,
        })
    }

    /// P1 structural gate with lexical evidence: a full raw input only
    /// suppresses InvalidRepair when it has both a complete syllable parse and
    /// an exact static word/phrase. Pure parse-only protection would suppress
    /// legitimate typo-only boundary recovery (e.g. `eranai`).
    pub(super) fn full_input_has_exact_lexical(&self, pinyin: &str) -> bool {
        self.is_complete_parse(pinyin)
            && self
                .query_layered_exact(pinyin, 4)
                .iter()
                .any(|entry| !entry.provenance.is_user())
    }

    pub(super) fn full_input_has_protected_exact(&self, pinyin: &str) -> bool {
        if complete_parse_counts(self.trie, pinyin)
            .iter()
            .all(|&count| count < 2)
        {
            return false;
        }
        self.query_layered_exact(pinyin, 4)
            .iter()
            .any(|entry| !entry.provenance.is_user() && Self::entry_is_protective(entry))
    }

    /// 跨度本身已可零残留拆成「受保护多字精确词组 + 精确音节/词组」（如 `jinrumu` = `jinru`「进入」+ `mu`「目」）。
    ///
    /// 用于拦截同长替换（`jinrumu -> jintumu`「金土木」）把已经打对的高置信词组改写成另一个词。
    /// 不拦截增删修复（`danjiahao -> dajiahao` 长度不同，仍正常恢复「大家好」）。
    pub(super) fn span_has_protected_exact_compound(&self, span: &str) -> bool {
        if span.len() < 4
            || complete_parse_counts(self.trie, span)
                .iter()
                .all(|&count| count < 3)
        {
            return false;
        }
        for k in 2..=span.len().saturating_sub(2) {
            let left = &span[..k];
            let right = &span[k..];
            if !self.is_complete_parse(left) || !self.is_complete_parse(right) {
                continue;
            }
            let left_prot = self.full_input_has_protected_exact(left);
            let right_prot = self.full_input_has_protected_exact(right);
            if left_prot && (right_prot || self.span_has_exact_lexical(right)) {
                return true;
            }
            if right_prot && self.span_has_exact_lexical(left) {
                return true;
            }
        }
        false
    }

    pub(super) fn has_legal_pinyin_tail(&self, tail: &str) -> bool {
        !tail.is_empty()
            && kernel::foundation::decode_policy::parse_input(self.trie, tail)
                .unexplained
                .is_empty()
    }

    pub(super) fn span_has_exact_lexical(&self, syllable: &str) -> bool {
        if !is_atomic_syllable(self.trie, syllable) {
            return false;
        }
        self.dict.exact_block_len(syllable) > 0
    }

    /// 当前 Span 是否已有足够可信的多字 Exact/Fuzzy 词条。
    ///
    /// 用于长句中的局部保护：例如 `woqufunanlvyou` 整句未必有精确词条，
    /// 但 `funan` 本身可经 f-h Fuzzy 命中「湖南」，该局部仍应禁止 Typo。
    /// 单字词条不算（`dan`/`单` 不保护，`danjiahao → 大家好` 仍可纠错）。
    pub(super) fn span_has_high_confidence_lexical(
        &self,
        syllable: &str,
        complete_parse: bool,
    ) -> bool {
        if self
            .correction
            .is_none_or(|config| !config.policy.typo_correction)
        {
            return false;
        }
        if self
            .query_layered_exact(syllable, 8)
            .iter()
            .any(Self::entry_is_protective)
        {
            return true;
        }
        if !complete_parse {
            return false;
        }
        let Some(fc) = self.fuzzy else {
            return false;
        };
        let syllables = kernel::foundation::syllables::split_syllables(self.trie, syllable);
        if syllables.len() < 2 || syllables.iter().map(|s| s.len()).sum::<usize>() != syllable.len()
        {
            return false;
        }
        fuzzy_span_keys(fc.matcher, &syllables, &fc.costs)
            .into_iter()
            .any(|(key, _, _)| {
                self.query_layered_exact(&key, 4)
                    .iter()
                    .any(Self::entry_is_protective)
            })
    }

    /// 完整输入是否已有足够可信的 Exact/Fuzzy 词条。
    ///
    /// 这是 Typo 的拓扑保护条件：只保护 Typo，不过滤 Fuzzy；Fuzzy 仍进入 DP，
    /// 由 LM 决定胜负。阈值基于词频，避免低频整词把 `nuhao → 你好` 这类
    /// 合法 typo 也一并封死。
    pub(super) fn protection_score(entry: &DictEntry) -> f64 {
        let chars = entry.text.chars().count();
        if chars < 2 {
            return f64::NEG_INFINITY;
        }
        (f64::from(entry.frequency) + 1.0).ln() + 0.5 * chars as f64
    }

    pub(super) fn entry_is_protective(entry: &DictEntry) -> bool {
        Self::protection_score(entry) >= PROTECTION_MIN_SCORE
    }

    pub(super) fn has_protected_whole_input(&self, pinyin: &str) -> bool {
        if self
            .correction
            .is_none_or(|config| !config.policy.typo_correction)
        {
            return false;
        }
        let normalized: String = pinyin.chars().filter(|c| *c != '\'').collect();
        if self
            .query_layered_exact(&normalized, 8)
            .iter()
            .any(Self::entry_is_protective)
        {
            return true;
        }
        let Some(fc) = self.fuzzy else {
            return false;
        };
        let syllables = kernel::foundation::syllables::split_syllables(self.trie, &normalized);
        if syllables.len() < 2
            || syllables.iter().map(|s| s.len()).sum::<usize>() != normalized.len()
        {
            return false;
        }
        fuzzy_span_keys(fc.matcher, &syllables, &fc.costs)
            .into_iter()
            .any(|(key, _, _)| {
                self.query_layered_exact(&key, 4)
                    .iter()
                    .any(Self::entry_is_protective)
            })
    }

    /// Drop same-length correction hypotheses that consume only a prefix
    /// while leaving a complete legal syllable. Normal exact prefixes remain;
    /// only correction edges that silently ignore a legal trailing syllable
    /// are removed. Deletions (local typo repair) are untouched.
    fn drop_prefix_corrections_with_legal_suffix(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        candidates: &mut [Vec<LatticeCandidate>],
    ) {
        if !kernel::foundation::decode_policy::parse_input(self.trie, pinyin)
            .unexplained
            .is_empty()
        {
            return;
        }
        for column in candidates.iter_mut() {
            column.retain(|candidate| {
                if candidate.kind != EdgeKind::Correction
                    || candidate.from != 0
                    || candidate.span_consumed_end >= pinyin.len()
                {
                    return true;
                }
                let start = boundaries[candidate.from];
                let end = candidate.span_consumed_end;
                if start > end || end > pinyin.len() {
                    return true;
                }
                let span_len = end - start;
                if candidate.canonical_pinyin.len() != span_len {
                    return true;
                }
                !self.has_legal_pinyin_tail(&pinyin[end..])
            });
            column.retain(|candidate| {
                // An exact prefix candidate with a non-prefix same-length
                // pinyin and a complete trailing parse (`jinrumu` -> `jintumu`
                // + `lu`) must not surface.
                if candidate.kind != EdgeKind::Exact
                    || candidate.from != 0
                    || candidate.span_consumed_end >= pinyin.len()
                    || candidate.text.chars().count() < 2
                {
                    return true;
                }
                let start = boundaries[candidate.from];
                let end = candidate.span_consumed_end;
                let span_len = end - start;
                if candidate.canonical_pinyin.len() != span_len {
                    return true;
                }
                let span = &pinyin[start..end];
                if span.starts_with(candidate.canonical_pinyin.as_str()) {
                    return true;
                }
                !self.is_complete_parse(&pinyin[end..])
            });
            column.retain(|candidate| {
                // An exact entry with a shorter, non-prefix pinyin can be
                // attached to the final column of a longer input. For
                // example `jintumu` (金土木) is not a prefix of
                // `jinrumulu`, so the remaining `lu` would be silently
                // ignored. Keep true prefixes such as `jinru` (进入).
                if candidate.kind != EdgeKind::Exact
                    || candidate.from != 0
                    || candidate.span_consumed_end != pinyin.len()
                    || candidate.canonical_pinyin.len() >= pinyin.len()
                    || pinyin.starts_with(candidate.canonical_pinyin.as_str())
                    || candidate.text.chars().count() < 2
                {
                    return true;
                }
                let canonical_len = candidate.canonical_pinyin.len();
                // Only a real syllable boundary can be a safe split point.
                // `jinrumulu` has a boundary at 7 (`jin|ru|mu|lu`), while
                // `danjiahao` does not have one at 8.
                if !boundaries.contains(&canonical_len) {
                    return true;
                }
                !self.is_complete_parse(&pinyin[canonical_len..])
            });
        }
    }

    /// 候选表全量构建（decode 阶段 2；列 0 恒空——DP 起点无候选）
    pub(super) fn build_candidate_table(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        min_syl: &[usize],
        regular_boundaries: &[bool],
        hard_cuts: &[usize],
    ) -> Vec<Vec<LatticeCandidate>> {
        let b_count = boundaries.len();
        let mut candidates: Vec<Vec<LatticeCandidate>> = vec![Vec::new(); b_count];
        // P1 correction noise plan: the legacy blind whole-input deletion lane
        // is intentionally disabled. InvalidRepair / PhraseRecovery own it.
        let protect_typo = self.has_protected_whole_input(pinyin);
        let full_complete_parse = self.full_input_has_exact_lexical(pinyin);
        for j in 1..b_count {
            candidates[j] = self.build_candidate_column(
                pinyin,
                boundaries,
                min_syl,
                regular_boundaries,
                j,
                hard_cuts,
                !protect_typo,
                full_complete_parse,
            );
        }
        if let Some(ac) = self.abbrev {
            self.seed_pure_abbrev_wholes(pinyin, boundaries, ac, &mut candidates);
        }
        self.seed_whole_pinyin_exact(pinyin, boundaries, min_syl, hard_cuts, &mut candidates);
        self.seed_phrase_recovery(pinyin, boundaries, hard_cuts, &mut candidates);
        self.drop_prefix_corrections_with_legal_suffix(pinyin, boundaries, &mut candidates);
        candidates
    }

    /// 纯简拼整词仍作为 Lattice 全跨度边参与排序；混输整词则走 Beam 后的
    /// 独立通道，避免 `nhao` 退化成单字路径偶然拼回。
    pub(super) fn seed_pure_abbrev_wholes(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        ac: AbbrevDecodeConfig,
        candidates: &mut [Vec<LatticeCandidate>],
    ) {
        if ac.wholes == 0 || boundaries.len() < 2 || !self.should_seed_abbrev_wholes(pinyin) {
            return;
        }
        let units = count_abbrev_units(pinyin);
        if units < 2 {
            return;
        }
        let last = boundaries.len() - 1;
        let end = *boundaries.last().unwrap_or(&pinyin.len());
        for e in self.query_abbrev_wholes(pinyin, ac.wholes) {
            let char_count = e.text.chars().count();
            if char_count < 2 {
                continue;
            }
            // 纯简拼整词：无逐音节 initial→full 对齐时收基税（填长由混输通道计）。
            let channel = self.channel_costs.loglik_abbrev();
            let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                + self.context_bonus(&e.text)
                + channel.loglik();
            let canon = if e.pinyin.is_empty() {
                pinyin.to_string()
            } else {
                e.pinyin.clone()
            };
            candidates[last].push(LatticeCandidate {
                kind: EdgeKind::Abbrev,
                text: e.text.clone(),
                raw,
                channel_loglik: channel.loglik(),
                char_count,
                from: 0,
                last_word: e.text.clone(),
                is_user: e.provenance.is_user(),
                is_recent: self.is_recent_word(&e.text),
                syllable_count: if !e.units.is_empty() {
                    e.units.len()
                } else {
                    char_count.max(units)
                },
                canonical_pinyin: canon,
                correction: None,
                is_complete_parse: true,
                reading: whole_input_reading(&e, end, pinyin.len()),
                fuzzy_steps: 0,
                span_consumed_end: end,
                units: Vec::new(),
            });
        }
    }

    /// 独立于句子 Beam 的简拼/混输整词通道。
    ///
    /// 直接向 Stage C 注入全跨度词典候选，既保证 `nhao→你好` 不依赖单字
    /// Top-K/Beam 幸存，也不占用句子 Beam 的槽位。`bj→北京` 一类纯简拼
    /// 仍由 `seed_pure_abbrev_wholes` 进入 Lattice，不走本通道。
    pub(super) fn inject_abbrev_whole_words(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        hard_cuts: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) {
        let Some(ac) = self.abbrev else {
            return;
        };
        if ac.wholes == 0 || !hard_cuts.is_empty() {
            return;
        }

        let words = self.query_mixed_abbrev_wholes(pinyin, boundaries, ac.wholes);

        for (e, units, completion_bytes) in words {
            let char_count = e.text.chars().count();
            if char_count < 2 {
                continue;
            }
            // 混输整词：T2 基税 + 补全字节（`ac.penalty` 已在 with_abbreviation 写入 abbrev_nll）。
            let channel = self
                .channel_costs
                .loglik_abbrev_completion(completion_bytes);
            let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                + self.context_bonus(&e.text)
                + channel.loglik();
            let score = raw * (char_count as f64).powf(1.0 - self.config.length_norm_alpha)
                + self.weights.unigram_bonus;
            let reading = whole_input_reading(&e, pinyin.len(), pinyin.len());
            let source = if e.provenance.is_user() {
                CandidateSource::UserDict
            } else {
                CandidateSource::Jianpin
            };
            let candidate = SentenceResult {
                contains_recent_word: self.is_recent_word(&e.text),
                text: e.text,
                words: Vec::new(),
                score,
                syllable_count: units,
                source,
                word_count: 1,
                consumed_end: pinyin.len(),
                syllable_ends: Vec::new(),
                head_end: pinyin.len(),
                head_chars: char_count,
                has_multi_char_word: true,
                max_han: char_count,
                all_transitions_seen: true,
                min_seen_bigram_ln: f64::INFINITY,
                singles_confident: false,
                reading,
                has_fuzzy_edge: false,
                has_exact_edge: false,
                has_correction_edge: false,
                has_prediction_edge: false,
                contains_user_word: e.provenance.is_user(),
                sentence_axis: SentenceAxis::default(),
                score_vector: ScoreVector {
                    base_lm: raw as f32,
                    channel_cost: 0.0,
                    memory: 0.0,
                    neural: 0.0,
                    fusion: score as f32,
                    confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                },
            };
            if let Some(i) = results.iter().position(|r| r.text == candidate.text) {
                // 同文的组合提升态可能带着路径 bigram 惩罚。lexical lane 的职责
                // 正是给整词一个与路径无关的词典分；只替换简拼/组合态，不覆盖
                // 原生 Exact 或用户词典命中。
                if results[i].word_count > 1
                    || matches!(
                        results[i].source,
                        CandidateSource::Jianpin | CandidateSource::Correction
                    )
                {
                    results[i] = candidate;
                }
                continue;
            }
            seen.insert(candidate.text.clone());
            results.push(candidate);
        }
    }

    /// 简拼 + 全拼混输的直接整词查询。
    ///
    /// 把 raw 编译成有界的规范拼音假设：完整音节原样前进；只有在当前位置
    /// 不存在更长完整音节时，单声母才展开为合法音节。随后对完整假设做精确
    /// 整词查询，返回给独立的 Stage C lexical whole-word lane。
    ///
    /// 这是一条与句子 Beam 正交的 lexical whole-word lane：
    /// `nhao → {nihao,ninhao,...} → 你好/您好`。因此候选不再取决于「你/您」
    /// 是否进入 `per_initial`、DP Beam 或是否在延迟预算触顶前幸存。
    ///
    /// 界是展开了几处声母、留下几条假设，不是展开后的字节数。句尾「只差一个
    /// 音节」的整词补全不走这里，见 [`Self::push_tail_syllable_completions`]。
    pub(super) fn query_mixed_abbrev_wholes(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        limit: usize,
    ) -> Vec<(DictEntry, usize, usize)> {
        #[derive(Clone)]
        struct Hypothesis {
            canonical: String,
            units: usize,
            abbrev_units: u8,
            has_abbrev: bool,
            has_exact: bool,
        }

        if pinyin.len() < 2 || !pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
            return Vec::new();
        }

        fn push_bounded(dst: &mut Vec<Hypothesis>, hyp: Hypothesis) {
            if dst.iter().any(|old| {
                old.canonical == hyp.canonical
                    && old.has_abbrev == hyp.has_abbrev
                    && old.has_exact == hyp.has_exact
            }) {
                return;
            }
            if dst.len() < MIXED_ABBREV_KEY_CAP {
                dst.push(hyp);
            }
        }

        let input = pinyin.as_bytes();
        let mut paths: Vec<Vec<Hypothesis>> = vec![Vec::new(); input.len() + 1];
        paths[0].push(Hypothesis {
            canonical: String::new(),
            units: 0,
            abbrev_units: 0,
            has_abbrev: false,
            has_exact: false,
        });

        for pos in 0..input.len() {
            if paths[pos].is_empty() {
                continue;
            }
            let prefix = paths[pos].clone();
            let exact_ends = self.trie.find_syllables(input, pos);

            // 完整全拼音节通道。
            for &end in &exact_ends {
                if end <= pos || end > input.len() {
                    continue;
                }
                let syl = &pinyin[pos..end];
                for prev in &prefix {
                    let mut canonical = prev.canonical.clone();
                    canonical.push_str(syl);
                    push_bounded(
                        &mut paths[end],
                        Hypothesis {
                            canonical,
                            units: prev.units + 1,
                            abbrev_units: prev.abbrev_units,
                            has_abbrev: prev.has_abbrev,
                            // n/m/ng 等边缘叹词音节不能充当「全拼部分」：
                            // `nh` 的产品语义是纯简拼，不是 n(嗯)+h(哈) 的混输。
                            has_exact: prev.has_exact || !is_marginal_syllable(syl.as_bytes()),
                        },
                    );
                }
            }

            // 声母简拼通道。若当前位置已经形成更长音节，就不把音节内部字母
            // 重新解释为简拼；与 Lattice 边门禁保持一致。
            let initial_end = if pos + 2 <= input.len()
                && matches!(&input[pos..pos + 2], b"zh" | b"ch" | b"sh")
            {
                pos + 2
            } else {
                pos + 1
            };
            if exact_ends.iter().any(|&end| end > initial_end)
                || letter_is_coda_of_earlier_syllable(
                    self.trie,
                    input,
                    boundaries,
                    pos,
                    initial_end,
                )
            {
                continue;
            }
            let initial = &pinyin[pos..initial_end];
            if abbreviation_initial(initial).is_none() {
                continue;
            }
            for canonical_syl in kernel::foundation::syllables::SYLLABLES
                .iter()
                .copied()
                .filter(|syl| syllable_has_initial(syl, initial))
            {
                for prev in &prefix {
                    if prev.abbrev_units >= MAX_MIXED_ABBREV_SITES {
                        continue;
                    }
                    let mut canonical = prev.canonical.clone();
                    canonical.push_str(canonical_syl);
                    push_bounded(
                        &mut paths[initial_end],
                        Hypothesis {
                            canonical,
                            units: prev.units + 1,
                            abbrev_units: prev.abbrev_units.saturating_add(1),
                            has_abbrev: true,
                            has_exact: prev.has_exact,
                        },
                    );
                }
            }
        }

        let mut words: HashMap<String, (DictEntry, usize, usize)> = HashMap::new();
        for hyp in paths[input.len()]
            .iter()
            .filter(|h| h.has_abbrev && h.has_exact && h.units >= 2)
        {
            let completion_bytes = hyp.canonical.len().saturating_sub(pinyin.len());
            for e in self.query_layered_exact(&hyp.canonical, MIXED_ABBREV_WORDS_PER_KEY) {
                if e.text.chars().count() != hyp.units {
                    continue;
                }
                words
                    .entry(e.text.clone())
                    .and_modify(|old| {
                        if completion_bytes < old.2
                            || (completion_bytes == old.2 && e.frequency > old.0.frequency)
                        {
                            *old = (e.clone(), hyp.units, completion_bytes);
                        }
                    })
                    .or_insert((e, hyp.units, completion_bytes));
            }
        }
        let mut words: Vec<(DictEntry, usize, usize)> = words.into_values().collect();
        words.sort_by(|(a, _, a_cost), (b, _, b_cost)| {
            a_cost
                .cmp(b_cost)
                .then_with(|| b.frequency.cmp(&a.frequency))
        });
        words.truncate(limit);
        words
    }

    /// 长句全拼整词/整句种子：若整个输入 [0, n) 在用户词典/静态词典中存在精确全拼匹配条目（多字），
    /// 则向终点列注入从 node 0 到末尾的 Exact 边，确保已学习的长句整词直接可上屏。
    /// 把全长精确整词注入结果集（预算截断 / Beam 挤出后的召回兜底）。
    /// 输入恰好是一个音节时，单字候选以词库精确查询为准。
    ///
    /// 终点束只有 `beam_width` 条，高频字可能被挤掉；只补缺又会留下束里的低分残片。
    /// 这里按词频重写精确单字档；模糊单字附在后面；多字词留给 Stage C。
    ///
    /// 单字 Atomic 主窗的一条结果。
    ///
    /// 静态枚举与用户差分补充共用同一分数量纲：词频一元 + 上下文 +
    /// `unigram_bonus` + 有界 seen 加成；用户边受 `user_dict_size_penalty` 门控。
    fn atomic_char_result(
        &self,
        e: &DictEntry,
        input_len: usize,
        transitions: (bool, f64),
    ) -> SentenceResult {
        let han = e.text.chars().count();
        let raw =
            self.lexical_ln(e.provenance.is_user(), e.frequency) + self.context_bonus(&e.text);
        let seen_boost = match (self.effective_prefix_word(), self.bigram) {
            (Some(pw), Some(model)) if model.is_seen(pw, &e.text) => ATOMIC_SEEN_BIGRAM_BOOST,
            _ => 0.0,
        };
        let score = raw + self.weights.unigram_bonus + seen_boost;
        let reading = whole_input_reading(e, input_len, input_len);
        SentenceResult {
            contains_recent_word: self.is_recent_word(&e.text),
            text: e.text.clone(),
            words: Vec::new(),
            score,
            syllable_count: 1,
            source: e.provenance.source(),
            word_count: 1,
            consumed_end: input_len,
            syllable_ends: Vec::new(),
            head_end: input_len,
            head_chars: han,
            has_multi_char_word: han > 1,
            max_han: han,
            all_transitions_seen: transitions.0,
            min_seen_bigram_ln: transitions.1,
            singles_confident: false,
            reading,
            has_fuzzy_edge: false,
            has_exact_edge: true,
            has_correction_edge: false,
            has_prediction_edge: false,
            contains_user_word: e.provenance.is_user(),
            sentence_axis: SentenceAxis::default(),
            score_vector: ScoreVector {
                base_lm: raw as f32,
                channel_cost: 0.0,
                memory: 0.0,
                neural: 0.0,
                fusion: score as f32,
                confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
            },
        }
    }

    /// **分数量纲（产品契约）**：原子音节的同音单字档以词频为主键。不得把 DP
    /// 路径上的 prefix-bigram 分带进重写结果——否则束内高频字带着
    /// `λ·backoff(prefix,字)` 的惩罚，束外补进的低频字却是纯 unigram，
    /// 会出现「有」被「鄾」挤出首页（上下文「耗时」加上一份已加载的计数模型）。
    /// Seen 转移元数据仍从 DP 继承，供 Stage C τ / ConfidentSingles 使用；
    /// 已见搭配只给**有界软加成**，不得施加 OOV/backoff 惩罚。
    pub(super) fn inject_atomic_syllable_chars(
        &self,
        pinyin: &str,
        max_results: usize,
        hard_cuts: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) {
        // `pi'ao` 去掉撇号后恰好也是原子音节 `piao`；硬切输入必须沿
        // `pi|ao` 解码，不能在收尾阶段重新注入「票」。
        if !hard_cuts.is_empty()
            || !is_atomic_syllable(self.trie, pinyin)
            || matches!(pinyin, "ng" | "hm" | "hng")
        {
            return;
        }
        let cap = max_results
            .max(1)
            .min(kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT);

        // Preserve fuzzy-edge singles from the beam; exact block is rewritten from lexicon.
        let mut exact_chars: HashMap<String, SentenceResult> = HashMap::new();
        let mut fuzzy_chars: Vec<SentenceResult> = Vec::new();
        for r in results.drain(..) {
            let han = r.text.chars().count();
            if han == 1 && r.has_fuzzy_edge {
                fuzzy_chars.push(r);
            } else if han == 1 {
                exact_chars
                    .entry(r.text.clone())
                    .and_modify(|old| {
                        if r.score > old.score {
                            *old = r.clone();
                        }
                    })
                    .or_insert(r);
            }
            // Beam multi-char rows are dropped: Atomic main window = LexicalEnumerationOrder.
        }

        seen.clear();
        // Atomic Complete path: full-block `exact_block_top` (never WM / OVERFETCH).
        let enumeration = self.dict.enumerate_exact_block(pinyin);
        if enumeration.limit_exceeded {
            // 超过产品完整性上限（异常词库）：不能静默返回空档；记录告警并用
            // exact Top-N 降级，保证至少可见一批候选。
            tracing::warn!(
                pinyin = pinyin,
                raw = enumeration.raw_block_count,
                limit = kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT,
                "atomic exact block exceeds enum limit; degrading to exact top-N"
            );
            let mut fallback = Vec::new();
            for entry in self.query_layered_exact(pinyin, cap) {
                if entry.text.chars().count() != 1 || !seen.insert(entry.text.clone()) {
                    continue;
                }
                fallback.push(self.atomic_char_result(&entry, pinyin.len(), (true, f64::INFINITY)));
            }
            *results = fallback;
            return;
        }
        let mut chars: Vec<SentenceResult> =
            Vec::with_capacity(enumeration.candidates.len().min(cap));
        for hot in enumeration.candidates {
            if chars.len() >= cap {
                break;
            }
            if !seen.insert(hot.text.clone()) {
                continue;
            }
            let e = DictEntry::from(hot);
            let han = e.text.chars().count();
            // Atomic 主窗 = 单字同音全集；多字整词（里昂）不得挤占首字档。
            if han != 1 {
                continue;
            }
            let transitions = exact_chars
                .remove(&e.text)
                .map_or((true, f64::INFINITY), |old| {
                    (old.all_transitions_seen, old.min_seen_bigram_ln)
                });
            chars.push(self.atomic_char_result(&e, pinyin.len(), transitions));
        }
        // 用户单字是静态单字档的补充：按同一分数量纲插入，但保留静态相对顺序，
        // 且不抢静态首位（候选 0 只在没有静态单字时才让给用户词）。
        if let Some(delta) = self.delta {
            for e in delta.query_exact(pinyin, self.dict.entry_count()) {
                if e.text.chars().count() != 1 || seen.contains(&e.text) {
                    continue;
                }
                let transitions = exact_chars
                    .remove(&e.text)
                    .map_or((true, f64::INFINITY), |old| {
                        (old.all_transitions_seen, old.min_seen_bigram_ln)
                    });
                let candidate = self.atomic_char_result(&e, pinyin.len(), transitions);
                let start = usize::from(!chars.is_empty());
                let insert_at = chars
                    .iter()
                    .skip(start)
                    .position(|r| candidate.score > r.score)
                    .map(|i| i + start)
                    .unwrap_or(chars.len());
                if chars.len() >= cap {
                    if insert_at >= cap {
                        continue;
                    }
                    chars.pop();
                }
                seen.insert(candidate.text.clone());
                chars.insert(insert_at, candidate);
            }
        }
        for r in fuzzy_chars {
            if chars.len() >= cap {
                break;
            }
            if seen.insert(r.text.clone()) {
                chars.push(r);
            }
        }

        *results = chars;
    }

    /// 整段输入是未闭合声母时，按词频重写单字档。
    ///
    /// 集合在查询时定死，不看束里还剩哪些字：拼音以已键入串为前缀、自身是闭合音节的单字，
    /// 按单字索引的名次取前 [`OPEN_INITIAL_CHAR_CAP`] 个。先过滤再截断。
    ///
    /// **分数量纲与原子音节同音档同一条契约**：主键是词频一元 + 上下文 + 补全字节税
    /// + `unigram_bonus`。不得保留束内的残键尾扣分，也不得套用
    /// `λ·backoff(prefix,字)`——否则束内常用字带着惩罚，后补进来的生僻字却是纯词频，
    /// 顺序会随束宽和上文翻转。已见搭配只加 [`ATOMIC_SEEN_BIGRAM_BOOST`]。
    /// 词组留在原位，仍走自己的路径分。查询是单字索引上的一次 Top-K，不进束。
    pub(super) fn inject_open_initial_chars(
        &self,
        pinyin: &str,
        max_results: usize,
        hard_cuts: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) -> Vec<SentenceResult> {
        const OPEN_INITIAL_CORE_CHARS: usize = 36;
        if self.abbrev.is_none()
            || !hard_cuts.is_empty()
            || pinyin.len() > kernel::foundation::syllables::MAX_SYLLABLE_LEN
            || !is_open_syllable_prefix(self.trie, pinyin)
        {
            return Vec::new();
        }
        let entries = self.query_open_initial_chars(pinyin, max_results);
        if entries.is_empty() {
            return Vec::new();
        }

        let mut beam_chars: HashMap<String, SentenceResult> = HashMap::new();
        let mut rest: Vec<SentenceResult> = Vec::new();
        for r in results.drain(..) {
            if r.text.chars().count() == 1 && !r.has_fuzzy_edge {
                beam_chars
                    .entry(r.text.clone())
                    .and_modify(|old| {
                        if r.score > old.score {
                            *old = r.clone();
                        }
                    })
                    .or_insert(r);
            } else {
                rest.push(r);
            }
        }

        seen.clear();
        for r in &rest {
            seen.insert(r.text.clone());
        }

        let prefix = self.effective_prefix_word();
        let mut chars: Vec<SentenceResult> = Vec::with_capacity(entries.len());
        for e in entries {
            if !seen.insert(e.text.clone()) {
                continue;
            }
            let Some((score, channel_nll, language)) = self.open_initial_char_score(
                e.provenance.is_user(),
                e.frequency,
                &e.text,
                &e.pinyin,
                pinyin,
            ) else {
                continue;
            };
            let seen_boost = match (prefix, self.bigram) {
                (Some(pw), Some(model)) if model.is_seen(pw, &e.text) => ATOMIC_SEEN_BIGRAM_BOOST,
                _ => 0.0,
            };
            let score = score + seen_boost;
            let (all_transitions_seen, min_seen_bigram_ln) = beam_chars
                .remove(&e.text)
                .map_or((true, f64::INFINITY), |old| {
                    (old.all_transitions_seen, old.min_seen_bigram_ln)
                });
            let reading = whole_input_reading(&e, pinyin.len(), pinyin.len());
            chars.push(SentenceResult {
                contains_recent_word: self.is_recent_word(&e.text),
                text: e.text,
                words: Vec::new(),
                score,
                syllable_count: 1,
                source: if e.provenance.is_user() {
                    CandidateSource::UserDict
                } else {
                    CandidateSource::Jianpin
                },
                word_count: 1,
                consumed_end: pinyin.len(),
                syllable_ends: Vec::new(),
                head_end: pinyin.len(),
                head_chars: 1,
                has_multi_char_word: false,
                max_han: 1,
                all_transitions_seen,
                min_seen_bigram_ln,
                singles_confident: false,
                reading,
                has_fuzzy_edge: false,
                has_exact_edge: false,
                has_correction_edge: false,
                has_prediction_edge: false,
                contains_user_word: e.provenance.is_user(),
                sentence_axis: SentenceAxis::default(),
                score_vector: ScoreVector {
                    base_lm: language as f32,
                    channel_cost: channel_nll as f32,
                    memory: 0.0,
                    neural: 0.0,
                    fusion: score as f32,
                    confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                },
            });
        }

        chars.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let tail_chars = if chars.len() > OPEN_INITIAL_CORE_CHARS {
            chars.split_off(OPEN_INITIAL_CORE_CHARS)
        } else {
            Vec::new()
        };
        *results = chars;
        results.extend(rest);
        tail_chars
    }

    /// 未闭合声母/前缀的单字档枚举（与原子音节 `enumerate_exact_block` 对齐，零额外内存缓存）。
    ///
    /// 直接从 mmap 的 `SEC_CHAR_WM` 按 `(!freq, code.len(), text)` 顺序流式取前
    /// `limit` 个闭合音节去重单字（不再逐个枚举全部音节块后再全量排序），合并用户
    /// 差分层后按词频降序去重，保证单声母（`f`、`zh`）与简拼首音节（`fdsf` 的 `f`）
    /// 翻页可直达所需窗口且首击延迟 < 0.3ms。
    pub(super) fn query_open_initial_chars(&self, typed: &str, limit: usize) -> Vec<DictEntry> {
        let enum_cap = kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT;
        // 上下文含单字近期词时 ctx_bonus（0.8）可把低频单字提进首页；无单字上文时
        // bigram seen_boost（0.08）至多翻 ~14% 频差，留 24 条余量即可。
        let has_single_context = self.context.iter().any(|w| w.chars().count() == 1);
        let cap = if has_single_context {
            enum_cap
        } else {
            limit.max(1).saturating_add(24).min(enum_cap)
        };
        let mut results: Vec<DictEntry> = self
            .dict
            .query_single_chars_top_n(typed, cap, |py, _| {
                let bytes = py.as_bytes();
                py.len() > typed.len() && self.trie.find_syllables(bytes, 0).contains(&bytes.len())
            })
            .into_iter()
            .map(DictEntry::from)
            .collect();
        let mut has_delta = false;
        if let Some(delta) = self.delta {
            for e in delta.scan_prefix(typed, self.dict.entry_count()) {
                let Some(entry) = admit_open_initial_char(self.trie, typed, e) else {
                    continue;
                };
                results.push(entry);
                has_delta = true;
            }
        }
        if has_delta {
            results.sort_by(|a, b| {
                b.frequency
                    .cmp(&a.frequency)
                    .then_with(|| a.pinyin.len().cmp(&b.pinyin.len()))
                    .then_with(|| a.text.cmp(&b.text))
            });
            let mut seen_text: HashSet<String> = HashSet::new();
            results.retain(|e| seen_text.insert(e.text.clone()));
            results.truncate(cap);
        }
        results
    }

    fn can_explain_mixed_tail(trie: &SyllableTrie, tail: &str) -> bool {
        const INITIALS: &[u8] = b"bpmfdtnlgkhjqxzcsryw";
        let bytes = tail.as_bytes();
        let n = bytes.len();
        if n == 0 {
            return false;
        }
        let mut fwd = vec![false; n + 1];
        fwd[0] = true;
        for i in 0..n {
            if !fwd[i] {
                continue;
            }
            for e in trie.find_syllables(bytes, i) {
                if e > i && e <= n {
                    fwd[e] = true;
                }
            }
            if i + 2 <= n && matches!(&bytes[i..i + 2], b"zh" | b"ch" | b"sh") {
                fwd[i + 2] = true;
            }
            if INITIALS.contains(&bytes[i]) {
                fwd[i + 1] = true;
            }
        }
        fwd[n]
    }

    /// 简拼前缀档整词查询：直接读取 `SEC_INITIALS`（O(log N)），小词典单测兜底过滤扫描。
    fn query_abbrev_prefix_tier(&self, prefix: &str, limit: usize) -> Vec<DictEntry> {
        if limit == 0 || prefix.len() < 2 {
            return Vec::new();
        }
        let fetch = limit.saturating_mul(4).max(16);
        let trie = self.trie;
        let mut results: Vec<DictEntry> = match self.dict.query_abbrev_wholes_index(prefix, fetch) {
            Some(rows) => rows.into_iter().map(DictEntry::from).collect(),
            None if self.dict.entry_count() <= 4_096 => {
                let Some(scan_prefix) = abbrev_scan_prefix(prefix) else {
                    return Vec::new();
                };
                self.dict
                    .query_prefix_filtered(scan_prefix, fetch, |py, text, _| {
                        text.chars().count() >= 2
                            && kernel::foundation::syllables::split_initials_eq(trie, py, prefix)
                    })
                    .into_iter()
                    .map(DictEntry::from)
                    .collect()
            }
            None => Vec::new(),
        };
        if let Some(delta) = self.delta {
            if let Some(scan_prefix) = abbrev_scan_prefix(prefix) {
                let static_texts: HashSet<String> =
                    results.iter().map(|e| e.text.clone()).collect();
                for e in delta.scan_prefix(scan_prefix, fetch.saturating_mul(4)) {
                    if e.text.chars().count() < 2 {
                        continue;
                    }
                    if e.pinyin == prefix
                        || kernel::foundation::syllables::split_initials_eq(trie, &e.pinyin, prefix)
                    {
                        if let Some(existing) = results.iter_mut().find(|r| r.text == e.text) {
                            existing.frequency = existing.frequency.max(e.frequency);
                            if e.provenance.is_user() {
                                existing.provenance = e.provenance;
                            }
                        } else {
                            results.push(e);
                        }
                    }
                }
                results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
                let mut seen = HashSet::new();
                let mut user_only = 0usize;
                let mut kept = Vec::with_capacity(results.len());
                for e in results {
                    if !seen.insert(e.text.clone()) {
                        continue;
                    }
                    if !static_texts.contains(&e.text) {
                        if user_only >= limit {
                            continue;
                        }
                        user_only += 1;
                    }
                    kept.push(e);
                }
                results = kept;
            }
        }
        results
    }

    fn abbrev_prefix_word_result(
        &self,
        e: DictEntry,
        consumed_end: usize,
        units: usize,
        completion_bytes: Option<usize>,
        input_len: usize,
    ) -> Option<SentenceResult> {
        let char_count = e.text.chars().count();
        if char_count < 2 || consumed_end == 0 || consumed_end >= input_len {
            return None;
        }
        let is_user = e.provenance.is_user();
        let channel = match completion_bytes {
            Some(bytes) => self.channel_costs.loglik_abbrev_completion(bytes),
            None => self.channel_costs.loglik_abbrev(),
        };
        let raw = self.lexical_ln(is_user, e.frequency)
            + self.context_bonus_for_span(&e.text, 0, consumed_end, input_len)
            + channel.loglik();
        let score = raw * (char_count as f64).powf(1.0 - self.config.length_norm_alpha)
            + self.weights.unigram_bonus;
        let syllable_count = if !e.units.is_empty() {
            e.units.len()
        } else {
            char_count.max(units)
        };
        let recent = self.is_recent_word(&e.text);
        Some(SentenceResult {
            contains_recent_word: recent,
            text: e.text,
            words: Vec::new(),
            score,
            syllable_count,
            source: if is_user {
                CandidateSource::UserDict
            } else {
                CandidateSource::Jianpin
            },
            word_count: 1,
            consumed_end,
            syllable_ends: Vec::new(),
            head_end: consumed_end,
            head_chars: char_count,
            has_multi_char_word: true,
            max_han: char_count,
            all_transitions_seen: true,
            min_seen_bigram_ln: f64::INFINITY,
            singles_confident: false,
            reading: None,
            has_fuzzy_edge: false,
            has_exact_edge: false,
            has_correction_edge: false,
            has_prediction_edge: false,
            contains_user_word: is_user,
            sentence_axis: SentenceAxis::default(),
            score_vector: ScoreVector {
                base_lm: raw as f32,
                channel_cost: (-channel.loglik()).max(0.0) as f32,
                memory: 0.0,
                neural: 0.0,
                fusion: score as f32,
                confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
            },
        })
    }

    /// 简拼/混输与全拼桶序对齐：`全长整词 → 音节阶梯（B2） → 首音节/首声母完整单字块（B3）`。
    ///
    /// - 纯简拼 `fdsf`：`fdsf` 全长词 → `fds` 三音节词 → `fd` 双音节词 → `f` 全量单字；
    /// - 混输 `jiangsush` / `fdfa` / `fangdsf`：仅展开 `2 <= 音节数 < 槽 0 音节数` 的真词阶梯，
    ///   保证双单元 `nhao`（2 音节）不会混入 `嗯哈` 等错位切分；
    /// - 首音节单字档走完整块枚举，确保翻页可直达末字。
    pub(super) fn assemble_jianpin_ladder_and_chars(
        &self,
        pinyin: &str,
        hard_cuts: &[usize],
        best: &[Vec<DpState>],
        effective_end: usize,
        results: &mut Vec<SentenceResult>,
        max_results: usize,
    ) {
        if self.abbrev.is_none()
            || results.is_empty()
            || max_results <= 1
            || !hard_cuts.is_empty()
            || is_open_syllable_prefix(self.trie, pinyin)
            || (is_atomic_syllable(self.trie, pinyin) && !matches!(pinyin, "ng" | "hm" | "hng"))
        {
            return;
        }
        let quota = BucketQuota::default();
        let mut seen: HashSet<String> = results.iter().map(|r| r.text.clone()).collect();

        // B2：真词音节阶梯（从长到短，每档最多 quota.per_tier 条）。
        if self.should_seed_abbrev_wholes(pinyin) {
            for m in (2..pinyin.len()).rev() {
                if results.len() >= max_results {
                    break;
                }
                let mut tier_items: Vec<SentenceResult> = self
                    .query_abbrev_prefix_tier(&pinyin[..m], quota.per_tier)
                    .into_iter()
                    .filter_map(|e| self.abbrev_prefix_word_result(e, m, m, None, pinyin.len()))
                    .collect();
                tier_items.sort_by(|a, b| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let mut kept = 0usize;
                for item in tier_items {
                    if results.len() >= max_results || kept >= quota.per_tier {
                        break;
                    }
                    if seen.insert(item.text.clone()) {
                        results.push(item);
                        kept += 1;
                    }
                }
            }
        } else {
            let top_units = results.first().map(|r| r.syllable_count).unwrap_or(0);
            if top_units >= 3 {
                let adjusted = |s: &DpState| {
                    let score = if self.bigram.is_some() {
                        s.raw
                    } else {
                        s.normalized_score(
                            self.config.length_norm_alpha,
                            self.weights.word_boundary_penalty,
                            self.weights.unigram_bonus,
                            self.channel_costs.max_obs_nll,
                        )
                    };
                    if s.tail_complete {
                        score
                    } else {
                        score - INCOMPLETE_TAIL_PENALTY
                    }
                };
                let mut prefix_pool: Vec<SentenceResult> = Vec::new();
                let mut dp_best: HashMap<String, DpState> = HashMap::new();
                for col in 1..effective_end {
                    if let Some(states) = best.get(col) {
                        for s in states {
                            if s.word_count == 1
                                && s.num_chars >= 2
                                && s.tail_complete
                                && (2..top_units).contains(&s.syllable_count)
                                && s.consumed_end > 0
                                && s.consumed_end < pinyin.len()
                                && !s.text.chars().any(|c| c.is_ascii_alphabetic())
                                && Self::can_explain_mixed_tail(
                                    self.trie,
                                    &pinyin[s.consumed_end..],
                                )
                            {
                                dp_best
                                    .entry(s.text.clone())
                                    .and_modify(|prev| {
                                        if adjusted(s) > adjusted(prev) {
                                            *prev = s.clone();
                                        }
                                    })
                                    .or_insert_with(|| s.clone());
                            }
                        }
                    }
                }
                for s in dp_best.into_values() {
                    let score = adjusted(&s);
                    prefix_pool.push(s.to_sentence(
                        score,
                        self.config.length_norm_alpha,
                        self.weights.word_boundary_penalty,
                        self.weights.unigram_bonus,
                        self.channel_costs.max_obs_nll,
                    ));
                }

                let atomic_leads =
                    kernel::foundation::decode_policy::leading_atomic_syllables(self.trie, pinyin);
                if atomic_leads.is_empty() {
                    for m in (2..top_units.min(pinyin.len())).rev() {
                        if !Self::can_explain_mixed_tail(self.trie, &pinyin[m..]) {
                            continue;
                        }
                        for e in self.query_abbrev_prefix_tier(&pinyin[..m], quota.per_tier) {
                            if let Some(item) =
                                self.abbrev_prefix_word_result(e, m, m, None, pinyin.len())
                            {
                                prefix_pool.push(item);
                            }
                        }
                    }
                } else if pinyin.len() <= 16 {
                    for end in (2..pinyin.len()).rev() {
                        if !Self::can_explain_mixed_tail(self.trie, &pinyin[end..])
                            || !kernel::foundation::syllables::split_syllables(
                                self.trie,
                                &pinyin[..end],
                            )
                            .is_empty()
                        {
                            continue;
                        }
                        let sub_bounds: Vec<usize> = (0..=end).collect();
                        for (e, units, completion_bytes) in self.query_mixed_abbrev_wholes(
                            &pinyin[..end],
                            &sub_bounds,
                            quota.per_tier,
                        ) {
                            if !(2..top_units).contains(&units) {
                                continue;
                            }
                            if let Some(item) = self.abbrev_prefix_word_result(
                                e,
                                end,
                                units,
                                Some(completion_bytes),
                                pinyin.len(),
                            ) {
                                prefix_pool.push(item);
                            }
                        }
                    }
                }

                prefix_pool.sort_by(|a, b| {
                    b.syllable_count
                        .cmp(&a.syllable_count)
                        .then_with(|| {
                            b.score
                                .partial_cmp(&a.score)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .then_with(|| b.consumed_end.cmp(&a.consumed_end))
                });
                let mut per_tier: HashMap<usize, usize> = HashMap::new();
                for item in prefix_pool {
                    if results.len() >= max_results {
                        break;
                    }
                    if !seen.insert(item.text.clone()) {
                        continue;
                    }
                    let count = per_tier.entry(item.syllable_count).or_insert(0);
                    if *count >= quota.per_tier {
                        seen.remove(&item.text);
                        continue;
                    }
                    *count += 1;
                    results.push(item);
                }
            }
        }

        // B3：首音节 / 首声母完整单字块（翻页直达末字）。
        if results.len() >= max_results {
            return;
        }
        let mut atomic_leads =
            kernel::foundation::decode_policy::leading_atomic_syllables(self.trie, pinyin);
        if !atomic_leads.is_empty() {
            let primary_len =
                kernel::foundation::decode_policy::leading_syllable(self.trie, pinyin)
                    .map(str::len)
                    .unwrap_or(0);
            atomic_leads.sort_by_key(|s| usize::from(s.len() != primary_len));
            let cap = kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT
                .saturating_mul(atomic_leads.len());
            let mut pushed = 0usize;
            for lead in atomic_leads {
                let lead_len = lead.len();
                let mut push_atomic = |entry: DictEntry| {
                    if results.len() >= max_results || pushed >= cap {
                        return;
                    }
                    if entry.text.chars().count() != 1 || !seen.insert(entry.text.clone()) {
                        return;
                    }
                    let is_user = entry.provenance.is_user();
                    let score =
                        self.exact_homophone_char_score(is_user, entry.frequency, &entry.text);
                    let recent = self.is_recent_word(&entry.text);
                    results.push(SentenceResult {
                        contains_recent_word: recent,
                        text: entry.text,
                        words: Vec::new(),
                        score,
                        consumed_end: lead_len,
                        syllable_ends: Vec::new(),
                        head_end: lead_len,
                        head_chars: 1,
                        word_count: 1,
                        has_multi_char_word: false,
                        max_han: 1,
                        all_transitions_seen: true,
                        min_seen_bigram_ln: f64::INFINITY,
                        singles_confident: false,
                        reading: None,
                        has_fuzzy_edge: false,
                        has_exact_edge: true,
                        has_correction_edge: false,
                        has_prediction_edge: false,
                        contains_user_word: is_user,
                        syllable_count: 1,
                        source: if is_user {
                            entry.provenance.source()
                        } else {
                            CandidateSource::Viterbi
                        },
                        sentence_axis: SentenceAxis::default(),
                        score_vector: ScoreVector {
                            base_lm: score as f32,
                            channel_cost: 0.0,
                            memory: 0.0,
                            neural: 0.0,
                            fusion: score as f32,
                            confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                        },
                    });
                    pushed += 1;
                };
                let enumeration = self.dict.enumerate_exact_block(lead);
                if enumeration.limit_exceeded {
                    for entry in self.query_layered_exact(lead, cap) {
                        push_atomic(entry);
                    }
                } else if enumeration.complete {
                    for hot in enumeration.candidates {
                        push_atomic(DictEntry::from(hot));
                    }
                }
                if let Some(delta) = self.delta {
                    for entry in delta.query_exact(lead, self.dict.entry_count()) {
                        push_atomic(entry);
                    }
                }
            }
            return;
        }

        let Some(lead) = kernel::foundation::decode_policy::leading_open_initial(self.trie, pinyin)
            .filter(|lead| lead.len() < pinyin.len())
        else {
            return;
        };
        let lead_len = lead.len();
        let remaining = max_results.saturating_sub(results.len());
        let mut char_items: Vec<(usize, SentenceResult)> = self
            .query_open_initial_chars(lead, remaining)
            .into_iter()
            .enumerate()
            .filter_map(|(order, e)| {
                if e.text.chars().count() != 1 {
                    return None;
                }
                let (score, channel_nll, language) = self.open_initial_char_score(
                    e.provenance.is_user(),
                    e.frequency,
                    &e.text,
                    &e.pinyin,
                    lead,
                )?;
                let recent = self.is_recent_word(&e.text);
                Some((
                    order,
                    SentenceResult {
                        contains_recent_word: recent,
                        text: e.text,
                        words: Vec::new(),
                        score,
                        syllable_count: 1,
                        source: if e.provenance.is_user() {
                            CandidateSource::UserDict
                        } else {
                            CandidateSource::Jianpin
                        },
                        word_count: 1,
                        consumed_end: lead_len,
                        syllable_ends: Vec::new(),
                        head_end: lead_len,
                        head_chars: 1,
                        has_multi_char_word: false,
                        max_han: 1,
                        all_transitions_seen: true,
                        min_seen_bigram_ln: f64::INFINITY,
                        singles_confident: false,
                        reading: None,
                        has_fuzzy_edge: false,
                        has_exact_edge: false,
                        has_correction_edge: false,
                        has_prediction_edge: false,
                        contains_user_word: e.provenance.is_user(),
                        sentence_axis: SentenceAxis::default(),
                        score_vector: ScoreVector {
                            base_lm: language as f32,
                            channel_cost: channel_nll as f32,
                            memory: 0.0,
                            neural: 0.0,
                            fusion: score as f32,
                            confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                        },
                    },
                ))
            })
            .collect();
        char_items.sort_by(|a, b| {
            b.1.score
                .partial_cmp(&a.1.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        for (_, item) in char_items {
            if results.len() >= max_results {
                break;
            }
            if seen.insert(item.text.clone()) {
                results.push(item);
            }
        }
    }

    /// 未闭合声母单字的分数。返回 `(总分, 信道 NLL, 语言先验)`。
    ///
    /// 有没有计数模型都走这一式。未键入长度为 0 的行不是补全。
    pub(super) fn open_initial_char_score(
        &self,
        is_user: bool,
        frequency: u16,
        text: &str,
        full_pinyin: &str,
        typed: &str,
    ) -> Option<(f64, f64, f64)> {
        let missing = full_pinyin.len().saturating_sub(typed.len());
        if missing == 0 {
            return None;
        }
        // 同一未闭合声母下的单字按词频公平竞争，不按音节拼写长短惩罚（避免 zhi 压掉 zhong「中」、fa 压掉 fang「方」）。
        let channel = self.channel_costs.loglik_abbrev_completion(1).loglik();
        let clamped = if self.channel_costs.max_obs_nll <= 0.0 {
            channel.min(0.0)
        } else {
            let nll = (-channel).max(0.0).min(self.channel_costs.max_obs_nll);
            -nll
        };
        let language = self.lexical_ln(is_user, frequency) + self.context_bonus(text);
        let score = language + self.weights.unigram_bonus + clamped;
        Some((score, (-clamped).max(0.0), language))
    }

    /// 三/四词精确组合补召（全拼音、完整音节边界、各段均为完整词条）。
    ///
    /// 主 Beam 在长输入上可能只保留一条低质量的全长切分，合法组合路径
    /// （如 `wangfangshiwotongshi` → 王芳 | 是我 | 同事、王芳 | 是 | 我 | 同事，
    /// 或 `shoujibaochanwu` → 收集 | 包 | 产物）在 beam 内被整词先验挤掉。
    /// 本方法只做有界的三词（及四词）枚举，不改变 DP 主路径；候选仍由
    /// Stage C 与 4M/策略层排序。任何非完整音节、非精确词条或跨硬切
    /// 组合都不注入。
    ///
    /// 首/末段要求 ≥2 字，避免单字×单字爆炸；**中段允许单字**（完整单音节
    /// 词条，如「包」），否则 `收集|包|产物` 这类 2+1+2 路径永远进不了窗。
    /// 三词先行枚举（保持既有注入顺序与登记次序），四词随后补召并受
    /// 音节数与切分点预算封顶：四词覆盖「姓名 + 是 + 我 + 同事」这类
    /// 首末多字、中段单字的四词路径（无「是我」词条时三词枚举够不着）。
    pub(super) fn inject_exact_composed_sentences(
        &self,
        pinyin: &str,
        min_syl: &[usize],
        boundaries: &[usize],
        hard_cuts: &[usize],
        max_results: usize,
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) -> HashSet<String> {
        const MAX_COMPOSED: usize = 16;
        const WORDS_PER_SPAN: usize = 4;
        /// 四词补召的切分点组合预算（枚举层硬顶，与注入数上限相互独立）。
        const MAX_FOUR_WORD_SPLITS: usize = 1200;
        /// 四词补召只覆盖中短句：姓名句等典型四词路径均 ≤12 音节。
        const MAX_FOUR_WORD_SYLLABLES: usize = 12;
        let mut injected_texts = HashSet::new();
        if boundaries.len() < 4
            || pinyin.len() < 12
            || !pinyin.bytes().all(|b| b.is_ascii_lowercase())
            || !self.is_complete_parse(pinyin)
        {
            return HashSet::new();
        }
        let total_syl = min_syl[boundaries.len() - 1].max(1);
        if total_syl > self.config.max_syllable_beam {
            return HashSet::new();
        }
        // span 精确查询按串缓存：同一跨度在三/四词枚举中反复出现；
        // 缓存未过滤结果，min_chars 过滤仍按段位置逐次进行。
        let mut span_cache: HashMap<String, Vec<DictEntry>> = HashMap::new();
        let mut injected = 0usize;
        // 字典序推进组合下标（在 pool 中选定长递增子集），耗尽返回 false。
        fn advance_pick(pick: &mut [usize], pool_len: usize) -> bool {
            let k = pick.len();
            let mut i = k;
            while i > 0 {
                i -= 1;
                if pick[i] < pool_len - k + i {
                    pick[i] += 1;
                    for j in (i + 1)..k {
                        pick[j] = pick[j - 1] + 1;
                    }
                    return true;
                }
            }
            false
        }
        for word_count in [3usize, 4] {
            if word_count == 4 && total_syl > MAX_FOUR_WORD_SYLLABLES {
                continue;
            }
            // 切点池 = 内部边界下标 1..len-1；枚举与旧三词双层循环同序
            // （首切点升序、次切点升序……），三词注入顺序与登记次序不变。
            let pool: Vec<usize> = (1..boundaries.len() - 1).collect();
            if pool.len() < word_count - 1 {
                continue;
            }
            let mut pick: Vec<usize> = (0..word_count - 1).collect();
            let mut splits_seen = 0usize;
            loop {
                splits_seen += 1;
                if word_count == 4 && splits_seen > MAX_FOUR_WORD_SPLITS {
                    break;
                }
                let cuts: Vec<usize> = pick.iter().map(|&pos| pool[pos]).collect();
                let mut spans: Vec<(&str, usize, usize)> = Vec::with_capacity(word_count);
                let mut prev_byte = 0usize;
                for &cut in cuts.iter().chain(std::iter::once(&(boundaries.len() - 1))) {
                    let byte_end = boundaries[cut];
                    spans.push((&pinyin[prev_byte..byte_end], prev_byte, byte_end));
                    prev_byte = byte_end;
                }
                if !spans.iter().any(|(span, _, _)| span.is_empty()) {
                    let mut words: Vec<Vec<DictEntry>> = Vec::with_capacity(word_count);
                    for (span_i, (span, _, _)) in spans.iter().enumerate() {
                        // 中段允许单字；首/末仍要求多字词条。
                        let min_chars = if span_i == 0 || span_i == word_count - 1 {
                            2
                        } else {
                            1
                        };
                        let span_str = *span;
                        let cached = span_cache
                            .entry(span_str.to_owned())
                            .or_insert_with(|| self.query_layered_exact(span_str, WORDS_PER_SPAN));
                        words.push(
                            cached
                                .iter()
                                .filter(|entry| entry.text.chars().count() >= min_chars)
                                .cloned()
                                .collect(),
                        );
                    }
                    if !words.iter().any(Vec::is_empty) {
                        // 组合枚举：首段最慢、末段最快（与旧三层循环同序）。
                        let mut choice = vec![0usize; word_count];
                        loop {
                            if injected >= MAX_COMPOSED
                                || results.len() >= max_results.saturating_mul(4)
                            {
                                return injected_texts;
                            }
                            let entries: Vec<&DictEntry> = choice
                                .iter()
                                .enumerate()
                                .map(|(i, &c)| &words[i][c])
                                .collect();
                            let text = entries.iter().map(|e| e.text.as_str()).collect::<String>();
                            if !seen.insert(text.clone()) {
                                // Beam 已有同一表面时仍登记为精确组合补召，
                                // 否则安全网会把「非 top/非换词」的拼接整句删掉。
                                injected_texts.insert(text.clone());
                                if let Some(existing) = results.iter_mut().find(|r| r.text == text)
                                {
                                    if existing.consumed_end == pinyin.len()
                                        && existing.word_count >= 3
                                        && existing.sentence_axis.family_key == 0
                                    {
                                        existing.sentence_axis = SentenceAxis {
                                            replacement: ReplacementKind::DifferentSegmentation,
                                            axis_char: Some(0),
                                            family_key: 1000
                                                + (injected_texts.len() as u32).saturating_sub(1),
                                            last_key: 0,
                                            protected: false,
                                            full_sentence: true,
                                        };
                                    }
                                }
                            } else if hard_cuts.is_empty()
                                || !spans.iter().zip(entries.iter()).any(
                                    |((_, start, end), entry)| {
                                        !self.word_aligns_hard_cuts(
                                            pinyin,
                                            *start,
                                            *end,
                                            hard_cuts,
                                            entry.text.chars().count(),
                                        )
                                    },
                                )
                            {
                                let is_user =
                                    entries.iter().any(|entry| entry.provenance.is_user());
                                let language = entries
                                    .iter()
                                    .map(|entry| {
                                        self.lexical_ln(entry.provenance.is_user(), entry.frequency)
                                    })
                                    .sum::<f64>()
                                    + self.context_bonus(&text);
                                let char_count = text.chars().count();
                                let factor =
                                    (char_count as f64).powf(1.0 - self.config.length_norm_alpha);
                                let score = (language
                                    - self.weights.word_boundary_penalty * (word_count - 1) as f64
                                    + 0.3)
                                    * factor
                                    + self.weights.unigram_bonus;
                                let head_chars = entries[0].text.chars().count();
                                let mut syllable_ends = Vec::new();
                                for ((_, start, end), entry) in spans.iter().zip(entries.iter()) {
                                    push_entry_span_syllable_ends(
                                        &mut syllable_ends,
                                        *start,
                                        *end,
                                        &entry.units,
                                        entry.text.chars().count(),
                                        pinyin,
                                    );
                                }
                                injected_texts.insert(text.clone());
                                results.push(SentenceResult {
                                    text,
                                    words: if self.config.capture_words {
                                        entries.iter().map(|entry| entry.text.clone()).collect()
                                    } else {
                                        Vec::new()
                                    },
                                    score,
                                    syllable_count: total_syl,
                                    source: if is_user {
                                        CandidateSource::UserDict
                                    } else {
                                        CandidateSource::Viterbi
                                    },
                                    word_count,
                                    consumed_end: pinyin.len(),
                                    syllable_ends,
                                    head_end: spans[0].2,
                                    head_chars,
                                    has_multi_char_word: true,
                                    max_han: entries
                                        .iter()
                                        .map(|entry| entry.text.chars().count())
                                        .max()
                                        .unwrap_or(1),
                                    all_transitions_seen: false,
                                    min_seen_bigram_ln: f64::INFINITY,
                                    singles_confident: false,
                                    reading: None,
                                    has_fuzzy_edge: false,
                                    has_exact_edge: true,
                                    has_correction_edge: false,
                                    has_prediction_edge: false,
                                    contains_user_word: is_user,
                                    contains_recent_word: entries
                                        .iter()
                                        .any(|entry| self.is_recent_word(&entry.text)),
                                    sentence_axis: SentenceAxis {
                                        replacement: ReplacementKind::DifferentSegmentation,
                                        axis_char: Some(0),
                                        family_key: 1000 + injected as u32,
                                        last_key: 0,
                                        protected: false,
                                        full_sentence: true,
                                    },
                                    score_vector: ScoreVector {
                                        base_lm: language as f32,
                                        channel_cost: 0.0,
                                        memory: 0.0,
                                        neural: 0.0,
                                        fusion: score as f32,
                                        confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                                    },
                                });
                                injected += 1;
                            }
                            // 末段最快推进；耗尽则回到下一组切点。
                            let mut adv = word_count;
                            let advanced = loop {
                                if adv == 0 {
                                    break false;
                                }
                                adv -= 1;
                                choice[adv] += 1;
                                if choice[adv] < words[adv].len() {
                                    break true;
                                }
                                choice[adv] = 0;
                            };
                            if !advanced {
                                break;
                            }
                        }
                    }
                }
                if !advance_pick(&mut pick, pool.len()) {
                    break;
                }
            }
        }
        injected_texts
    }

    pub(super) fn inject_whole_input_exact_words(
        &self,
        pinyin: &str,
        min_syl: &[usize],
        boundaries: &[usize],
        hard_cuts: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) {
        if pinyin.len() < 2 || !pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
            return;
        }
        let total_syl = if boundaries.len() >= 2 {
            min_syl[boundaries.len() - 1].max(1)
        } else {
            1
        };
        if total_syl > self.config.max_syllable_beam {
            return;
        }
        for e in self.query_layered_exact(pinyin, 16) {
            let char_count = e.text.chars().count();
            if char_count < 2 {
                continue;
            }
            if !hard_cuts.is_empty()
                && !self.word_aligns_hard_cuts(pinyin, 0, pinyin.len(), hard_cuts, char_count)
            {
                continue;
            }
            if !seen.insert(e.text.clone()) {
                continue;
            }
            let is_user = e.provenance.is_user();
            let (language, score) = if let Some(ln) = self.whole_word_model_ln(&e.text) {
                let ln = self.apply_user_size_penalty(is_user, ln);
                (ln, ln)
            } else {
                let raw = self.lexical_ln(is_user, e.frequency)
                    + self.context_bonus(&e.text)
                    + self.prefix_collocation_ln(&e.text);
                let score = raw * (char_count as f64).powf(1.0 - self.config.length_norm_alpha)
                    + self.weights.unigram_bonus;
                (raw, score)
            };
            let reading = whole_input_reading(&e, pinyin.len(), pinyin.len());
            let mut syllable_ends = Vec::new();
            push_entry_span_syllable_ends(
                &mut syllable_ends,
                0,
                pinyin.len(),
                &e.units,
                char_count,
                pinyin,
            );
            results.push(SentenceResult {
                contains_recent_word: self.is_recent_word(&e.text),
                text: e.text,
                words: Vec::new(),
                score,
                syllable_count: total_syl.max(char_count),
                source: e.provenance.source(),
                word_count: 1,
                consumed_end: pinyin.len(),
                syllable_ends,
                head_end: pinyin.len(),
                head_chars: char_count,
                has_multi_char_word: true,
                max_han: char_count,
                all_transitions_seen: true,
                min_seen_bigram_ln: f64::INFINITY,
                singles_confident: false,
                reading,
                has_fuzzy_edge: false,
                has_exact_edge: true,
                has_correction_edge: false,
                has_prediction_edge: false,
                contains_user_word: is_user,
                sentence_axis: SentenceAxis::default(),
                score_vector: ScoreVector {
                    base_lm: language as f32,
                    channel_cost: 0.0,
                    memory: 0.0,
                    neural: 0.0,
                    fusion: score as f32,
                    confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                },
            });
        }
    }

    /// 用户词单字前缀补召：`dan` 上的用户词「丹」可能被静态单字档挤掉。
    /// 只在精确音节边界、且用户词 pinyin 完全等于该前缀时注入，不改静态词序。
    pub(super) fn inject_user_word_prefixes(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) {
        let Some(delta) = self.delta else {
            return;
        };
        for &end in boundaries
            .iter()
            .skip(1)
            .take(boundaries.len().saturating_sub(2))
        {
            let prefix = &pinyin[..end];
            for e in delta.scan_prefix(prefix, 8) {
                if e.pinyin != prefix || !seen.insert(e.text.clone()) {
                    continue;
                }
                let chars = e.text.chars().count();
                if chars == 0 {
                    continue;
                }
                let raw = self.lexical_ln(true, e.frequency) + self.context_bonus(&e.text);
                let factor = (chars as f64).powf(1.0 - self.config.length_norm_alpha);
                let score = raw * factor + self.weights.unigram_bonus;
                let mut syllable_ends = Vec::new();
                push_entry_span_syllable_ends(&mut syllable_ends, 0, end, &e.units, chars, pinyin);
                results.push(SentenceResult {
                    text: e.text.clone(),
                    words: Vec::new(),
                    score,
                    syllable_count: 1,
                    source: CandidateSource::UserDict,
                    word_count: 1,
                    consumed_end: end,
                    syllable_ends,
                    head_end: end,
                    head_chars: chars,
                    has_multi_char_word: chars >= 2,
                    max_han: chars,
                    all_transitions_seen: true,
                    min_seen_bigram_ln: f64::INFINITY,
                    singles_confident: false,
                    reading: None,
                    has_fuzzy_edge: false,
                    has_exact_edge: false,
                    has_correction_edge: false,
                    has_prediction_edge: false,
                    contains_user_word: true,
                    contains_recent_word: false,
                    sentence_axis: SentenceAxis::default(),
                    score_vector: ScoreVector {
                        base_lm: raw as f32,
                        channel_cost: 0.0,
                        memory: 0.0,
                        neural: 0.0,
                        fusion: score as f32,
                        confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                    },
                });
            }
        }
    }

    /// 全长输入的模糊音节键 → 精确词条。只补束里没有的多字词。
    pub(super) fn inject_fuzzy_whole_words(
        &self,
        pinyin: &str,
        min_syl: &[usize],
        boundaries: &[usize],
        hard_cuts: &[usize],
        results: &mut Vec<SentenceResult>,
        seen: &mut HashSet<String>,
    ) {
        let Some(fc) = self.fuzzy else {
            return;
        };
        // 用户隔音硬切时，字母流上的贪心切分看不到 `'`；模糊整词会按无撇号
        // 拓扑注入（`xi'an`→`xian`→`xiang`），冲掉手动切分。
        if !hard_cuts.is_empty() {
            return;
        }
        if pinyin.len() < 2 || !pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
            return;
        }
        if !self.is_complete_parse(pinyin) {
            return;
        }
        let syllables = kernel::foundation::syllables::split_syllables(self.trie, pinyin);
        let covered: usize = syllables.iter().map(|s| s.len()).sum();
        if syllables.len() < 2 || covered != pinyin.len() {
            return;
        }
        let total_syl = if boundaries.len() >= 2 {
            min_syl[boundaries.len() - 1].max(syllables.len())
        } else {
            syllables.len()
        };
        if total_syl > self.config.max_syllable_beam {
            return;
        }
        let costs = fc.costs;
        let keys = fuzzy_span_keys(fc.matcher, &syllables, &costs);
        for (key, _steps, channel) in keys {
            for e in self.query_layered_exact(&key, 16) {
                if e.pinyin != key {
                    continue;
                }
                let char_count = e.text.chars().count();
                if char_count < 2 {
                    continue;
                }
                if !seen.insert(e.text.clone()) {
                    continue;
                }
                let is_user = e.provenance.is_user();
                let (language, score) = if let Some(ln) = self.whole_word_model_ln(&e.text) {
                    let ln = self.apply_user_size_penalty(is_user, ln);
                    (ln, ln + channel.loglik())
                } else {
                    let language = self.lexical_ln(is_user, e.frequency)
                        + self.context_bonus(&e.text)
                        + self.prefix_collocation_ln(&e.text);
                    let factor = (char_count as f64).powf(1.0 - self.config.length_norm_alpha);
                    let score = language * factor + self.weights.unigram_bonus + channel.loglik();
                    (language, score)
                };
                let reading = whole_input_reading(&e, pinyin.len(), pinyin.len());
                let mut syllable_ends = Vec::new();
                if char_count == syllables.len() {
                    let mut acc = 0usize;
                    for syl in &syllables {
                        acc += syl.len();
                        syllable_ends.push(acc);
                    }
                } else {
                    push_span_syllable_ends(
                        &mut syllable_ends,
                        0,
                        pinyin.len(),
                        char_count,
                        pinyin,
                    );
                }
                results.push(SentenceResult {
                    contains_recent_word: self.is_recent_word(&e.text),
                    text: e.text,
                    words: Vec::new(),
                    score,
                    syllable_count: total_syl.max(char_count),
                    source: e.provenance.source(),
                    word_count: 1,
                    consumed_end: pinyin.len(),
                    syllable_ends,
                    head_end: pinyin.len(),
                    head_chars: char_count,
                    has_multi_char_word: true,
                    max_han: char_count,
                    all_transitions_seen: true,
                    min_seen_bigram_ln: f64::INFINITY,
                    singles_confident: false,
                    reading,
                    has_fuzzy_edge: true,
                    has_exact_edge: false,
                    has_correction_edge: false,
                    has_prediction_edge: false,
                    contains_user_word: e.provenance.is_user(),
                    sentence_axis: SentenceAxis::default(),
                    score_vector: ScoreVector {
                        base_lm: language as f32,
                        channel_cost: channel.nll() as f32,
                        memory: 0.0,
                        neural: 0.0,
                        fusion: score as f32,
                        confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                    },
                });
            }
        }
    }

    /// P3: bounded one-edit phrase recovery on reachable syllable intervals.
    /// Targets must be multi-character static phrases; UserDict/History are ignored.
    pub(super) fn seed_phrase_recovery(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        hard_cuts: &[usize],
        candidates: &mut [Vec<LatticeCandidate>],
    ) {
        if !self
            .correction
            .is_some_and(|config| config.policy.typo_correction)
            || !hard_cuts.is_empty()
            || boundaries.len() < 2
            || open_residual_start(self.trie, pinyin, boundaries).is_some()
        {
            return;
        }
        let mut reachable = vec![false; boundaries.len()];
        reachable[0] = true;
        for i in 0..boundaries.len() {
            if !reachable[i] {
                continue;
            }
            for j in i + 1..boundaries.len() {
                if self.is_complete_parse(&pinyin[boundaries[i]..boundaries[j]]) {
                    reachable[j] = true;
                }
            }
        }

        let source_protected = self.full_input_has_protected_exact(pinyin);
        let mut accepted = 0usize;
        let mut total_queries = 0usize;
        let last = boundaries.len() - 1;
        // Prefer the shortest reachable suffix first. This reaches
        // `jintianmihao -> [mihao]` without letting long no-target prefixes
        // consume the global candidate budget; full-input cases still work
        // because their only reachable start is index 0.
        let mut start_order: Vec<usize> = (0..boundaries.len()).filter(|&i| reachable[i]).collect();
        start_order
            .sort_by_key(|&i| std::cmp::Reverse(boundaries[last].saturating_sub(boundaries[i])));
        for i in start_order {
            if accepted >= PHRASE_RECOVERY_GLOBAL {
                continue;
            }
            let mut pending: Vec<(usize, LatticeCandidate)> = Vec::new();
            let mut queries = 0usize;
            for j in (i + 1..=last).rev() {
                if !reachable[j] && j != last {
                    continue;
                }
                let start = boundaries[i];
                let end = boundaries[j];
                let span = &pinyin[start..end];
                if !(PHRASE_RECOVERY_MIN_BYTES..=PHRASE_RECOVERY_MAX_BYTES).contains(&span.len()) {
                    continue;
                }
                let mut lazy_span_protected: Option<bool> = None;
                let mut lazy_compound_protected: Option<bool> = None;
                for target in phrase_edit_variants(span) {
                    queries += 1;
                    total_queries += 1;
                    if queries >= PHRASE_RECOVERY_QUERY_LIMIT
                        || total_queries >= PHRASE_RECOVERY_GLOBAL_QUERY_LIMIT
                        || accepted >= PHRASE_RECOVERY_GLOBAL
                        || self.budget_exhausted()
                    {
                        break;
                    }
                    if source_protected && target.len() <= span.len() {
                        continue;
                    }
                    if target == span
                        || complete_parse_counts(self.trie, &target)
                            .iter()
                            .all(|&count| count < 2)
                    {
                        continue;
                    }
                    for entry in self.query_layered_exact(&target, 8) {
                        if entry.provenance.is_user()
                            || entry.text.chars().count() < 2
                            || entry.pinyin_len as usize != target.len()
                        {
                            continue;
                        }
                        if target.len() <= span.len() {
                            let sp = *lazy_span_protected
                                .get_or_insert_with(|| self.full_input_has_protected_exact(span));
                            if sp {
                                break;
                            }
                            if target.len() == span.len() {
                                let cp = *lazy_compound_protected.get_or_insert_with(|| {
                                    self.span_has_protected_exact_compound(span)
                                });
                                if cp {
                                    break;
                                }
                            }
                        }
                        if candidates[j]
                            .iter()
                            .any(|candidate| candidate.text == entry.text && candidate.from == i)
                        {
                            continue;
                        }
                        let char_count = entry.text.chars().count();
                        let channel = ChannelLogLik(-PHRASE_RECOVERY_NLL);
                        let raw = self.lexical_ln(false, entry.frequency)
                            + self.context_bonus_for_span(&entry.text, start, end, pinyin.len())
                            + channel.loglik();
                        pending.push((
                            j,
                            LatticeCandidate {
                                kind: EdgeKind::Correction,
                                text: entry.text.clone(),
                                raw,
                                channel_loglik: channel.loglik(),
                                char_count,
                                from: i,
                                last_word: entry.text.clone(),
                                is_user: false,
                                is_recent: self.is_recent_word(&entry.text),
                                syllable_count: complete_parse_counts(self.trie, &target)
                                    .into_iter()
                                    .max()
                                    .unwrap_or(char_count),
                                canonical_pinyin: target.clone(),
                                reading: whole_input_reading(&entry, end, pinyin.len()),
                                correction: Some((CorrectionKind::TypoCorrection, 1)),
                                is_complete_parse: true,
                                span_consumed_end: end,
                                fuzzy_steps: 0,
                                units: Vec::new(),
                            },
                        ));
                    }
                }
            }
            pending.sort_by(|a, b| b.1.raw.total_cmp(&a.1.raw));
            let mut seen_text = std::collections::HashSet::new();
            for (j, candidate) in pending {
                if accepted >= PHRASE_RECOVERY_GLOBAL {
                    break;
                }
                if !seen_text.insert(candidate.text.clone()) {
                    continue;
                }
                if candidates[j]
                    .iter()
                    .any(|existing| existing.text == candidate.text)
                {
                    continue;
                }
                candidates[j].push(candidate);
                accepted += 1;
                if seen_text.len() >= PHRASE_RECOVERY_PER_START {
                    break;
                }
            }
        }
    }

    pub(super) fn seed_whole_pinyin_exact(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        min_syl: &[usize],
        hard_cuts: &[usize],
        candidates: &mut [Vec<LatticeCandidate>],
    ) {
        if boundaries.len() < 2 || pinyin.len() < 4 {
            return;
        }
        let last = boundaries.len() - 1;
        let end = *boundaries.last().unwrap_or(&pinyin.len());
        if end != pinyin.len() {
            return;
        }
        let total_syl = min_syl[last];
        if total_syl > self.config.max_syllable_beam {
            return;
        }
        let entries = self.query_layered_exact(pinyin, 16);
        for e in entries {
            let char_count = e.text.chars().count();
            if char_count < 2 {
                continue;
            }
            if !hard_cuts.is_empty()
                && !self.word_aligns_hard_cuts(pinyin, 0, pinyin.len(), hard_cuts, char_count)
            {
                continue;
            }
            if candidates[last]
                .iter()
                .any(|c| c.from == 0 && c.text == e.text)
            {
                continue;
            }
            let is_user = e.provenance.is_user();
            // P2-B1: no fixed UserDict/Delta bonus. User provenance is a
            // lexical-supplement/identity fact, not a ranking tier.
            let raw = self.lexical_ln(is_user, e.frequency) + self.context_bonus(&e.text);
            let canon = if e.pinyin.is_empty() {
                pinyin.to_string()
            } else {
                e.pinyin.clone()
            };
            let reading = whole_input_reading(&e, end, pinyin.len());
            candidates[last].push(LatticeCandidate {
                kind: EdgeKind::Exact,
                text: e.text.clone(),
                raw,
                channel_loglik: 0.0,
                char_count,
                from: 0,
                last_word: e.text.clone(),
                is_user,
                is_recent: self.is_recent_word(&e.text),
                syllable_count: total_syl.max(char_count),
                canonical_pinyin: canon,
                correction: None,
                is_complete_parse: true,
                reading,
                fuzzy_steps: 0,
                span_consumed_end: end,
                units: e.units,
            });
        }
    }

    pub(super) fn should_seed_abbrev_wholes(&self, pinyin: &str) -> bool {
        let n = pinyin.len();
        if n < 2 || n > 12 {
            return false;
        }
        if !pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
            return false;
        }
        // 起点已是全拼音节时不做简拼整词种子（nihao 不得被简拼整词挤掉）；
        // 多字母边缘叹词（ng/hm/hng）无通用字，按多声母简拼处理。
        if self
            .trie
            .find_syllables(pinyin.as_bytes(), 0)
            .iter()
            .any(|&e| e > 1 && !is_marginal_syllable(&pinyin.as_bytes()[..e]))
        {
            return false;
        }
        // 起点是简拼、后缀已形成正常全拼音节时属于混输，由独立 Stage C lane
        // 处理。这样 `nhao` 不会再触发 n-h-a-o 的昂贵纯简拼全区扫描。
        !(1..n).any(|split| {
            let suffix = &pinyin[split..];
            !is_marginal_syllable(suffix.as_bytes()) && self.is_complete_parse(suffix)
        })
    }

    /// 候选列构建（j 列 = 以 boundaries[j] 结尾的全部跨度候选）
    /// 精确边音节元数：原子单字=1；parses 含 han 的多字整词=han；连写碰撞丢弃。
    pub(super) fn exact_edge_syllable_count(
        &self,
        syl: &str,
        han: usize,
        span_syllables: usize,
    ) -> Option<usize> {
        let atomic = is_atomic_syllable(self.trie, syl);
        let parses = complete_parse_counts(self.trie, syl);
        if atomic && han == 1 {
            return Some(1);
        }
        if han >= 2 && parses.contains(&han) {
            return Some(han);
        }
        if atomic && han >= 2 && !parses.contains(&han) {
            return None;
        }
        Some(span_syllables.max(1))
    }

    /// 隔音硬切对齐：多字整词能否跨越 `'` 硬切。
    ///
    /// 词典拼音是无撇号连写（`皮袄`→`piao`，2 字；`李阿姨`→`liayi`，3 字）。
    /// 硬切必须落在该词某一组「恰好 `han` 个音节」切分的边界上，切出来的
    /// 每一段本身还要能被完整音节覆盖。用户不必把每个字都隔开：
    /// `lia'yi` 的切点在 `a|yi`，`li|a|yi` 仍对齐「李阿姨」；`pi'ao` 对单字
    /// 「票」对不齐（两段音节数已经是 2）。
    pub(super) fn word_aligns_hard_cuts(
        &self,
        pinyin: &str,
        start: usize,
        end: usize,
        hard_cuts: &[usize],
        han: usize,
    ) -> bool {
        if han == 0 || start >= end {
            return false;
        }
        let mut pieces: Vec<(usize, usize)> = Vec::new();
        let mut p = start;
        for &c in hard_cuts {
            if c > start && c < end {
                if c <= p {
                    return false;
                }
                pieces.push((p, c));
                p = c;
            }
        }
        if p >= end {
            return false;
        }
        pieces.push((p, end));
        let mut reachable = vec![false; han + 1];
        reachable[0] = true;
        for (a, b) in pieces {
            let counts = complete_parse_counts(self.trie, &pinyin[a..b]);
            if counts.is_empty() {
                return false;
            }
            let mut next = vec![false; han + 1];
            for used in 0..=han {
                if !reachable[used] {
                    continue;
                }
                for &count in &counts {
                    let sum = used + count;
                    if sum <= han {
                        next[sum] = true;
                    }
                }
            }
            if !next.iter().any(|hit| *hit) {
                return false;
            }
            reachable = next;
        }
        reachable[han]
    }

    pub(super) fn build_candidate_column(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        min_syl: &[usize],
        regular_boundaries: &[bool],
        j: usize,
        hard_cuts: &[usize],
        allow_local_correction: bool,
        full_complete_parse: bool,
    ) -> Vec<LatticeCandidate> {
        let b_count = boundaries.len();
        // Long inputs use per-column query/candidate caps; short-input recall remains uncapped.
        let correction_allowed = allow_local_correction
            && self
                .correction
                .is_some_and(|config| config.policy.typo_correction);
        let correction_query_limit = if pinyin.len() > CORRECTION_LONG_INPUT_BYTES {
            CORRECTION_MAX_QUERIES_PER_COLUMN
        } else {
            usize::MAX
        };
        let correction_candidate_limit = if pinyin.len() > CORRECTION_LONG_INPUT_BYTES {
            CORRECTION_MAX_CANDIDATES_PER_COLUMN
        } else {
            usize::MAX
        };
        let mut correction_queries = 0;
        let mut correction_candidates = 0;
        let mut column: Vec<LatticeCandidate> = Vec::new();
        // 句尾未闭合前缀起点（`neicunc` → 6，`zh` → 0）。整段 prefix 补全只允许
        // 从残键本身开始；前面已有完整音节时交给 `push_tail_syllable_completions`
        // 只补一个音节，避免把 `neicunc` 直接补成 `neicunchacao`。
        let open_residual_at = if j == b_count - 1 {
            open_residual_start(self.trie, pinyin, boundaries)
        } else {
            None
        };
        for i in 0..j {
            let start = boundaries[i];
            let end = boundaries[j];
            let typo_only_boundary_span = !regular_boundaries[i] || !regular_boundaries[j];
            let ordinary_edges_allowed = regular_boundaries[j] || !regular_boundaries[i];
            // 跨隔音硬切的跨度不再整体跳过：仅允许与硬切对齐的多字整词
            // （皮袄 pi'ao）；单字/模糊/纠错/简拼/OOV 一律不跨硬切。
            let crosses_hard_cut =
                kernel::foundation::syllables::span_crosses_hard_cut(start, end, hard_cuts);
            // ★ 音节数上限（Syllable Limit）—— 取代旧的 18 字符硬限制。
            // 上限只看这一列的终点，不看整句现在有多长。增量会留下早先按短串
            // 建好的列；整段刷新若按当前总长把同一列收到 4，下一键就会拿掉
            // 上一键已经给出的词。终点超过 16 字节的列仍是 4 音节查词预算。
            let column_end = end;
            let syl_cap = if column_end > 16 {
                self.config.max_syllable_beam.min(4)
            } else if column_end > 10 {
                self.config.max_syllable_beam.min(8)
            } else {
                self.config.max_syllable_beam
            };
            let span_syllables = min_syl[j].saturating_sub(min_syl[i]);
            // 对超长跨度（> 16 字节）：仅允许有完整音节切分的多字词精确匹配，且音节数 ≤ 8，
            // 杜绝前缀全表扫描与模糊展开，既能召回诸如「中华人民共和国」(23B) 等长词，又保障热路径延时。
            let is_ultra_long_span = end - start > 16;
            if is_ultra_long_span {
                if span_syllables > 8 || !self.is_complete_parse(&pinyin[start..end]) {
                    continue;
                }
            } else if span_syllables > syl_cap {
                continue;
            }
            let syl = &pinyin[start..end];
            // 同一起点已有更长合法音节时，不为被它吸收的 a/o/e 发边。
            // `ji|a|o` 进不了束；`jiao|zhun` 与 `ji|ao` 仍在。隔音硬切挡住更长音节，强制切开。
            if bare_vowel_absorbed_at_start(self.trie, pinyin.as_bytes(), start, end, hard_cuts) {
                continue;
            }
            let span_len = end - start;
            let mut span_hit = false;
            // ★ 尾完整解析判定（2026-08-19）：span 串能否被完整音节切分覆盖（无残键）
            let span_complete_parse = self.is_complete_parse(syl);

            // ★ 精确边：完整解析跨度 → 精确拼音检索（query-plan §6「Full Pinyin
            //   Exact」首要展开级；2026-08-19 修复「chen 切成 che|en」与「yongxing
            //   查不出永兴」——prefix Top-K 频率窗口被同前缀长词（cheng* 之于 chen、
            //   永兴坊/永兴路 之于 永兴）占满，精确同音字/整词不可见）。
            //   残键前缀（未完整解析）→ 保持 prefix 检索。
            // 单字母残键的 prefix 扫描 = 整表声母段（n*/x*），KeyDown 不可承受。
            // 完整单字母音节（a/e/o）走 exact；残键只靠简拼边 / OOV 回退。
            let (exact_entries, prefix_quality) =
                if !ordinary_edges_allowed || (!regular_boundaries[i] && !span_complete_parse) {
                    (Vec::new(), QueryQuality::Exact)
                } else if is_ultra_long_span {
                    (self.query_layered_exact(syl, 32), QueryQuality::Exact)
                } else if syl.len() == 1 && !span_complete_parse {
                    (Vec::new(), QueryQuality::Exact)
                } else if span_complete_parse {
                    let limit = if pinyin.len() > 16 || typo_only_boundary_span {
                        32
                    } else {
                        128
                    };
                    (self.query_layered_exact(syl, limit), QueryQuality::Exact)
                } else if open_residual_at.is_some_and(|b| b > start) {
                    // 前面已有完整音节、末尾才是残键：整段 prefix 查询即使拿到结果也会
                    // 被 `open_residual_at` 门禁拒绝；直接交给尾补全，省一次昂贵查询。
                    (Vec::new(), QueryQuality::Exact)
                } else {
                    // 整段残键补全本身只保留 MAX_PREFIX_COMPLETIONS（16）条；query_prefix_n
                    // 现在按 n 展开，32 条足够覆盖首屏，继续要 64 只会放大各包 per-engine 归并。
                    let limit = if pinyin.len() > 16 { 16 } else { 32 };
                    let (rows, quality) = self.query_layered_prefix_quality(syl, limit);
                    (rows, quality)
                };
            if prefix_quality != QueryQuality::Exact {
                // 降级窗口不能当精确前缀用：query_layered_prefix_quality 只保留
                // 用户词，静态 prefix 补全在下面被 `prefix_quality == Exact` 门禁关掉。
                tracing::debug!(
                    pinyin = syl,
                    ?prefix_quality,
                    "prefix query degraded; static prefix lane dropped"
                );
            }
            // ★ 音节边界感知过滤（评审四.1 注释纠正：方向为“词条短于跨度”）：
            //   - 非末尾跨度：精确匹配 pinyin_len == span_len
            //     防止 "quan" 匹配到 "quanbu"(6字节) 的条目
            //   - 末尾跨度：
            //     · 精确边允许词条拼音**短于**跨度（如 span "haon" → "hao"(3)≤4），
            //       consumed_end 截断到词条自身末尾（尾残键容忍，不消费未键入字符）
            //     · 残键 prefix 边允许词条拼音**长于**跨度（如 `zh` → `zhong`/`zhege`）。
            //       这是补全，不是精确命中：只消费已键入字节，未键入部分按补全税计分。
            //   句中跨度仍不允许 prefix 补全（会吞掉后续跨度）；句尾只差一个音节的
            //   其它补全见 [`Self::push_tail_syllable_completions`]。
            let is_last_span = j == b_count - 1;
            if !exact_entries.is_empty() {
                span_hit = true;
                let mut prefix_completions = 0usize;
                for e in exact_entries {
                    let pinyin_len = e.canonical_pinyin_len as usize;
                    let prefix_completion = !span_complete_parse
                        && is_last_span
                        && pinyin_len > span_len
                        && pinyin_len - span_len <= MAX_PREFIX_COMPLETION_BYTES
                        && prefix_quality == QueryQuality::Exact
                        && !open_residual_at.is_some_and(|b| b > start);
                    let pinyin_fits = if prefix_completion {
                        true
                    } else if is_last_span {
                        pinyin_len <= span_len
                    } else {
                        pinyin_len == span_len
                    };
                    if !pinyin_fits {
                        continue;
                    }
                    let char_count = e.text.chars().count();
                    // 跨硬切跨度：整词的某一组逐字音节切分必须吃掉这些硬切。
                    if crosses_hard_cut
                        && !self.word_aligns_hard_cuts(pinyin, start, end, hard_cuts, char_count)
                    {
                        continue;
                    }
                    if prefix_completion {
                        if prefix_completions >= MAX_PREFIX_COMPLETIONS {
                            continue;
                        }
                        prefix_completions += 1;
                    }
                    let (syl_n, channel_loglik, kind, is_complete_parse) = if prefix_completion {
                        // 补全后的词是完整词；音节数沿用尾补全的近似（汉字数），
                        // 避免为每条边再做一次切分。未键入字节走已有简拼补全税。
                        (
                            char_count.max(1),
                            self.channel_costs
                                .loglik_abbrev_completion(pinyin_len - span_len)
                                .loglik(),
                            EdgeKind::Prefix,
                            true,
                        )
                    } else {
                        let Some(syl_n) =
                            self.exact_edge_syllable_count(syl, char_count, span_syllables)
                        else {
                            continue;
                        };
                        (syl_n, 0.0, EdgeKind::Exact, span_complete_parse)
                    };
                    let consumed_end = if prefix_completion {
                        end
                    } else if is_last_span && pinyin_len < span_len && pinyin_len > 0 {
                        start + pinyin_len
                    } else {
                        end
                    };
                    let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                        + self.context_bonus_for_span(&e.text, start, end, pinyin.len())
                        + channel_loglik;
                    // Exact: prefer entry pinyin when truncated prefix on last span.
                    let canon = if e.pinyin.is_empty() {
                        syl.to_string()
                    } else {
                        e.pinyin.clone()
                    };
                    let reading = whole_input_reading(&e, consumed_end, pinyin.len());
                    let units = if kind == EdgeKind::Exact {
                        e.units
                    } else {
                        Vec::new()
                    };
                    column.push(LatticeCandidate {
                        kind,
                        text: e.text.clone(),
                        raw,
                        channel_loglik,
                        char_count,
                        from: i,
                        last_word: e.text.clone(),
                        is_user: e.provenance.is_user(),
                        is_recent: self.is_recent_word(&e.text),
                        syllable_count: syl_n,
                        canonical_pinyin: canon,
                        correction: None,
                        is_complete_parse,
                        reading,
                        fuzzy_steps: 0,
                        span_consumed_end: consumed_end,
                        units,
                    });
                }
            }

            // ★ 模糊边扩展（Fuzzy Edge Expansion）
            // 单音节：变体精确查字，信道税走矩阵（per-pair 或 Soft/Hard）。
            // 整词不靠这个单字再进束拼接。多音节见下方，直接用模糊音节键查精确词条。
            // 单音节按这段自己的切分判定，不用整句最少音节数之差。
            //
            // 跨隔音硬切时禁止：`xi'an` 字母跨度是合法单音节 `xian`，模糊
            // `ian→iang` 会把它整段变成「想」，把用户强制的 `xi|an` 冲掉。
            let single_syllable = is_single_syllable_hypothesis(self.trie, syl);
            let covered_by_longer_syllable = single_syllable
                && self
                    .trie
                    .find_syllables(pinyin.as_bytes(), start)
                    .iter()
                    .any(|&matched_end| matched_end > end);
            let segmentation_recovery_span = typo_only_boundary_span
                && span_len <= kernel::foundation::syllables::MAX_SYLLABLE_LEN
                && syl.bytes().all(|byte| byte.is_ascii_lowercase())
                && !is_open_syllable_prefix(self.trie, syl);
            let transposition_recovery_span = !single_syllable
                && correction_span_allowed(span_len)
                && complete_parse_counts(self.trie, syl)
                    .iter()
                    .any(|&count| count >= 2)
                && syl.bytes().all(|byte| byte.is_ascii_lowercase())
                && self.correction.is_some_and(|config| {
                    correction_variants(self.trie, syl, &config.policy)
                        .iter()
                        .any(|(_, kind, _)| *kind == CorrectionKind::Transposition)
                });
            if single_syllable && ordinary_edges_allowed && !crosses_hard_cut {
                if let Some(fc) = self.fuzzy {
                    if let Some(variants) = fc.matcher.variants(syl) {
                        let query_limit = if pinyin.len() > 16 { 16 } else { 48 };
                        for v in variants {
                            if !v.fuzzy {
                                continue; // 精确项已在上面处理
                            }
                            // 变体是完整音节，必须精确查询。prefix Top-K 会被同前缀长词占满
                            // （`sui*` 的虽然/随时挤掉单字「随」）。
                            let f_entries = self.query_layered_exact(&v.pinyin, query_limit);
                            for e in f_entries {
                                // 模糊拼音按自身长度校验（字节长度可与跨度不同，如 zh<->z）
                                if e.pinyin_len as usize > v.pinyin.len() {
                                    continue;
                                }
                                span_hit = true;
                                let char_count = e.text.chars().count();
                                let channel = ChannelLogLik(
                                    fc.costs.loglik_syllable(syl, &v.pinyin).loglik()
                                        - FUZZY_TIE_BREAK_NLL,
                                );
                                let language = self.lexical_ln(e.provenance.is_user(), e.frequency)
                                    + self.context_bonus_for_span(
                                        &e.text,
                                        start,
                                        end,
                                        pinyin.len(),
                                    );
                                let raw = language + channel.loglik();
                                column.push(LatticeCandidate {
                                    kind: EdgeKind::Fuzzy,
                                    text: e.text.clone(),
                                    raw,
                                    channel_loglik: channel.loglik(),
                                    char_count,
                                    from: i,
                                    last_word: e.text.clone(),
                                    // 差分层（用户词典）词条来源 = Provenance::Delta
                                    is_user: e.provenance.is_user(),
                                    is_recent: self.is_recent_word(&e.text),
                                    syllable_count: 1,
                                    canonical_pinyin: v.pinyin.clone(),
                                    correction: None,
                                    is_complete_parse: span_complete_parse,
                                    reading: whole_input_reading(&e, end, pinyin.len()),
                                    fuzzy_steps: 1,
                                    span_consumed_end: end,
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }

            // 多音节完整跨度：按音节做模糊替换，直接精确查词条。
            // 组合路径（随+时）不再作为模糊候选；只有词典里的整词（随时）留下。
            // 键数超过 16 时只做「一次替换一个音节」，避免多对模糊的乘积扫表。
            if ordinary_edges_allowed
                && span_syllables >= 2
                && span_complete_parse
                && !crosses_hard_cut
                && !is_ultra_long_span
            {
                if let Some(fc) = self.fuzzy {
                    let syllables = kernel::foundation::syllables::split_syllables(self.trie, syl);
                    let covered: usize = syllables.iter().map(|s| s.len()).sum();
                    if syllables.len() >= 2 && covered == syl.len() {
                        let query_limit = if pinyin.len() > 16 { 8 } else { 32 };
                        let costs = fc.costs;
                        for (key, steps, channel) in fuzzy_span_keys(fc.matcher, &syllables, &costs)
                        {
                            let f_entries = self.query_layered_exact(&key, query_limit);
                            for e in f_entries {
                                if e.pinyin != key {
                                    continue;
                                }
                                let char_count = e.text.chars().count();
                                if char_count < 2 {
                                    continue;
                                }
                                span_hit = true;
                                let channel = ChannelLogLik(channel.loglik() - FUZZY_TIE_BREAK_NLL);
                                let language = self.lexical_ln(e.provenance.is_user(), e.frequency)
                                    + self.context_bonus_for_span(
                                        &e.text,
                                        start,
                                        end,
                                        pinyin.len(),
                                    );
                                let raw = language + channel.loglik();
                                column.push(LatticeCandidate {
                                    kind: EdgeKind::Fuzzy,
                                    text: e.text.clone(),
                                    raw,
                                    channel_loglik: channel.loglik(),
                                    char_count,
                                    from: i,
                                    last_word: e.text.clone(),
                                    is_user: e.provenance.is_user(),
                                    is_recent: self.is_recent_word(&e.text),
                                    syllable_count: syllables.len(),
                                    canonical_pinyin: key.clone(),
                                    correction: None,
                                    is_complete_parse: true,
                                    reading: reading_of_entry(&e),
                                    fuzzy_steps: steps,
                                    span_consumed_end: end,
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                }
            }

            // ★ 纠错边扩展（Correction Edge Expansion，§6.1 / §6.7 / N3）
            // 仅对单音节假设展开有界编辑变体（TypoCorrection d≤1 +
            // Transposition ≤1），命中词典则附加惩罚分 δ_correction ——
            // 不改写输入、无索引偏移。默认 policy 全 false → 关停（P2 一致）。
            //
            // 精度边界：**整段已有精确词，或该合法音节自身已有精确词条时，
            // 禁止同长替换/相邻对调**。
            // 用户正常输入 `ni` 时，Levenshtein 会把 `ji` 当成 n→j 的邻键替换；
            // 再叠加“爱鸡”的词频，正常输入 `aini` 就可能被改排成 `aiji`。
            // 这不是拼写错误，而是把已经打对的音节改写成另一个合法音节。
            // 没有精确整词、且该音节本身也没有词条的输入仍允许同长纠错；
            // 插入/删除（`dan`→`da`、`shan`→`shang`）始终保留；切不开的
            // 错码（`uo`→`ou`）也仍纠错。
            //
            // 假设来自这段拼音自己的切分，不是整句最少音节数之差。`nyuan` 能切成
            // `n|yuan`，删掉开头的 `n` 会和前面的 `da`→`ta` 拼成「它原」。
            // 未闭合前缀（`c`/`ch`/`zh`）只许简拼延伸。Long-input expansion is
            // capped per column and stops at the decode deadline.
            let span_protected = self.span_has_high_confidence_lexical(syl, span_complete_parse);
            let syllable_is_valid = is_atomic_syllable(self.trie, syl);
            if !span_protected
                && !(full_complete_parse && !syllable_is_valid)
                && (single_syllable || segmentation_recovery_span || transposition_recovery_span)
                && !covered_by_longer_syllable
                && correction_allowed
                && correction_span_allowed(span_len)
                && correction_queries < correction_query_limit
                && correction_candidates < correction_candidate_limit
                && !self.budget_exhausted()
                && !crosses_hard_cut
            {
                if let Some(cc) = self.correction {
                    let span_query_limit = if correction_query_limit == usize::MAX {
                        usize::MAX
                    } else {
                        CORRECTION_MAX_QUERIES_PER_SPAN
                    };
                    let span_candidate_limit = if correction_query_limit == usize::MAX {
                        usize::MAX
                    } else {
                        CORRECTION_MAX_CANDIDATES_PER_SPAN
                    };
                    let mut span_correction_queries = 0;
                    let mut span_correction_candidates = 0;
                    let correction_channel = |target: &str, kind: CorrectionKind, cost| match kind {
                        CorrectionKind::Transposition => self.channel_costs.loglik_transposition(),
                        CorrectionKind::TypoCorrection => {
                            self.channel_costs.loglik_typo_correction(syl, target, cost)
                        }
                        CorrectionKind::PhoneticFuzzy | CorrectionKind::SegmentationRecovery => {
                            self.channel_costs.loglik_correction_edit(cost)
                        }
                    };
                    let mut variants: Vec<_> = correction_variants(self.trie, syl, &cc.policy)
                        .into_iter()
                        .map(|(target, kind, cost)| {
                            let channel = correction_channel(&target, kind, cost);
                            (target, kind, cost, channel)
                        })
                        .collect();
                    variants.sort_by(|a, b| {
                        usize::from(a.1 != CorrectionKind::Transposition)
                            .cmp(&usize::from(b.1 != CorrectionKind::Transposition))
                            .then_with(|| b.3.loglik().total_cmp(&a.3.loglik()))
                    });
                    let syllable_has_exact = syllable_is_valid && self.span_has_exact_lexical(syl);
                    for (target, kind, cost, channel) in variants {
                        // P1: valid complete syllables with any exact static entry
                        // never get TypoCorrection/Transposition variants. Valid
                        // complete syllables also never get insert/delete variants.
                        if syllable_has_exact {
                            continue;
                        }
                        if kind == CorrectionKind::TypoCorrection {
                            if target.len() == syl.len() {
                                if !qwerty_substitution_allowed(
                                    syl,
                                    &target,
                                    self.qwerty_max_distance,
                                ) {
                                    continue;
                                }
                            } else if syllable_is_valid {
                                continue;
                            }
                        }
                        if correction_queries >= correction_query_limit
                            || correction_candidates >= correction_candidate_limit
                            || span_correction_queries >= span_query_limit
                            || span_correction_candidates >= span_candidate_limit
                            || self.budget_exhausted()
                        {
                            break;
                        }
                        // 同源更长精确音节已等于校正目标时，禁止短跨度纠错：
                        // 否则 `shen`(+插 g→`sheng`) 与尾字母 `g`(简拼→高) 叠成
                        // 「江苏省高」，而 g 本已属于精确音节 sheng（用户已键入）。
                        if correction_target_covered_by_longer_exact(
                            self.trie,
                            pinyin.as_bytes(),
                            start,
                            end,
                            &target,
                        ) {
                            continue;
                        }
                        if let Some(residual) = syl.strip_prefix(&target) {
                            if !residual.is_empty() && is_open_syllable_prefix(self.trie, residual)
                            {
                                continue;
                            }
                        }
                        correction_queries += 1;
                        span_correction_queries += 1;
                        let c_entries = self.query_layered_prefix(
                            &target,
                            if correction_query_limit == usize::MAX {
                                50
                            } else {
                                16
                            },
                        );
                        for e in c_entries {
                            if correction_candidates >= correction_candidate_limit
                                || span_correction_candidates >= span_candidate_limit
                                || self.budget_exhausted()
                            {
                                break;
                            }
                            // 校正目标按自身长度校验（与模糊边一致）
                            if e.pinyin_len as usize > target.len() {
                                continue;
                            }
                            span_hit = true;
                            let char_count = e.text.chars().count();
                            let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                                + self.context_bonus_for_span(&e.text, start, end, pinyin.len())
                                + channel.loglik();
                            column.push(LatticeCandidate {
                                kind: EdgeKind::Correction,
                                text: e.text.clone(),
                                raw,
                                channel_loglik: channel.loglik(),
                                char_count,
                                from: i,
                                last_word: e.text.clone(),
                                is_user: e.provenance.is_user(),
                                is_recent: self.is_recent_word(&e.text),
                                syllable_count: 1,
                                canonical_pinyin: target.clone(),
                                correction: Some((kind, cost)),
                                is_complete_parse: span_complete_parse,
                                reading: whole_input_reading(&e, end, pinyin.len()),
                                fuzzy_steps: 0,
                                span_consumed_end: end,
                                units: Vec::new(),
                            });
                            correction_candidates += 1;
                            span_correction_candidates += 1;
                        }
                    }
                }
            }

            // ★ 简拼边扩展（Abbreviation Edge，TraversalKind::Abbreviation）
            // 单字母声母或 zh/ch/sh：查询该声母下的单字完整音节，附加 δ_abbrev。
            // 门控按**跨度起点**判定（评审三修复）：起点处可切出长度 >1 的音节
            // → 该跨度处于全拼流内部，跳过简拼边（保留「xian 内 a/n 残段不得
            // 触发声母扫描」的原始防护）。旧实现误用整输入 offset 0 判定，
            // 把「全拼前缀 + 尾部简拼」混输（hao+n / women+x）整块封死。
            // 另：单字母若是更早起点合法音节的韵尾（`sheng` 的 `g`），也不得简拼，
            // 否则与短跨度纠错叠出「江苏省高」。
            if regular_boundaries[i]
                && ordinary_edges_allowed
                && end - start <= 12
                && !self
                    .trie
                    .find_syllables(pinyin.as_bytes(), start)
                    .iter()
                    .any(|&e| e > start + 1 && !is_marginal_syllable(&pinyin.as_bytes()[start..e]))
                && !letter_is_coda_of_earlier_syllable(
                    self.trie,
                    pinyin.as_bytes(),
                    boundaries,
                    start,
                    end,
                )
            {
                if let Some(ac) = self.abbrev {
                    if let Some(initial) = abbreviation_initial(syl) {
                        let a_entries = self.query_abbrev_initial(initial, ac.per_initial);
                        for e in a_entries {
                            span_hit = true;
                            let char_count = e.text.chars().count();
                            // Abbrev: contribute full syllable pinyin (ni), not the initial (n).
                            let canon = if e.pinyin.is_empty() {
                                initial.to_string()
                            } else {
                                e.pinyin.clone()
                            };
                            let channel = self.channel_costs.loglik_abbrev_expand(initial, &canon);
                            let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                                + self.context_bonus_for_span(&e.text, start, end, pinyin.len())
                                + channel.loglik();
                            column.push(LatticeCandidate {
                                kind: EdgeKind::Abbrev,
                                text: e.text.clone(),
                                raw,
                                channel_loglik: channel.loglik(),
                                char_count,
                                from: i,
                                last_word: e.text.clone(),
                                is_user: e.provenance.is_user(),
                                is_recent: self.is_recent_word(&e.text),
                                syllable_count: 1,
                                canonical_pinyin: canon,
                                correction: None,
                                is_complete_parse: false,
                                reading: whole_input_reading(&e, end, pinyin.len()),
                                fuzzy_steps: 0,
                                span_consumed_end: end,
                                units: Vec::new(),
                            });
                        }
                    }
                }
            }

            // 该跨度完全无候选（精确 + 模糊均无命中）→ OOV 回退。
            // 只允许闭合音节借字母边把 DP 接过去。未闭合残段（`xxx`）不是词，
            // 不得把原文字母拼进中文候选。跨硬切同样不出原样字母。
            if ordinary_edges_allowed && !span_hit && !crosses_hard_cut && span_complete_parse {
                column.push(LatticeCandidate {
                    kind: EdgeKind::Exact,
                    text: syl.to_string(),
                    raw: OOV_LN, // OOV 单字 Prior 保底
                    channel_loglik: 0.0,
                    char_count: syl.chars().count(),
                    from: i,
                    last_word: syl.to_string(),
                    is_user: false,
                    is_recent: false,
                    syllable_count: span_syllables,
                    canonical_pinyin: syl.to_string(),
                    correction: None,
                    is_complete_parse: span_complete_parse,
                    reading: None, // OOV 回退不是词典整词
                    fuzzy_steps: 0,
                    span_consumed_end: end,
                    units: Vec::new(),
                });
            }
        }
        self.push_tail_syllable_completions(
            pinyin,
            boundaries,
            min_syl,
            regular_boundaries,
            j,
            hard_cuts,
            open_residual_at,
            &mut column,
        );
        // 用户词和静态词用同一套音节边界。整段能用不含 n/ng 这类边缘音节切完时，
        // 用户词不得落在这套切分之外，例如把 danyuan 切成 da'n'yuan 去拼「它嗯原」。
        if let Some(bounds) = lexicon_segmentation_bounds(self.trie, pinyin.as_bytes(), hard_cuts) {
            column.retain(|c| {
                if !c.is_user {
                    return true;
                }
                let start = boundaries.get(c.from).copied().unwrap_or(0);
                bounds.contains(&start) && bounds.contains(&c.span_consumed_end)
            });
        }
        column
    }

    /// 句尾未闭合音节补全。
    ///
    /// 跨度里已经有至少一个完整音节，末尾只剩下还没打完的声母（`c`、`ch`、
    /// `zho`）。词条拼音等于这段已输入的字母再加一段，并且「残键 + 这段」恰好
    /// 是一个合法音节（`c` + `hi` = `chi`）时，成为从该词起点到句尾的一条边。
    /// 没打完的字节按简拼补全税计分。
    ///
    /// 单字母残键本身仍只走单字简拼，不扫声母整表。句中跨度不补全，避免
    /// `quan` 吞掉 `quanbu`。查询用已输入的长前缀，不枚举声母下的全部音节。
    pub(super) fn push_tail_syllable_completions(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        min_syl: &[usize],
        regular_boundaries: &[bool],
        j: usize,
        hard_cuts: &[usize],
        open_residual_at: Option<usize>,
        column: &mut Vec<LatticeCandidate>,
    ) {
        if self.abbrev.is_none() || j + 1 != boundaries.len() || !regular_boundaries[j] {
            return;
        }
        let end = boundaries[j];
        if end != pinyin.len() {
            return;
        }
        let Some(residual_at) = open_residual_at else {
            return;
        };
        let Some(residual_bi) = boundaries.iter().position(|&b| b == residual_at) else {
            return;
        };
        let residual = &pinyin[residual_at..end];
        if residual.is_empty() {
            return;
        }
        for i in 0..residual_bi {
            if !regular_boundaries[i] {
                continue;
            }
            let start = boundaries[i];
            if start >= residual_at {
                continue;
            }
            let head_min = min_syl[residual_bi].saturating_sub(min_syl[i]);
            if head_min == 0 || head_min > TAIL_COMPLETION_MAX_HEAD_SYLLABLES {
                continue;
            }
            if kernel::foundation::syllables::span_crosses_hard_cut(start, end, hard_cuts) {
                continue;
            }
            let head = &pinyin[start..residual_at];
            let typed = &pinyin[start..end];
            let parses: Vec<usize> = complete_parse_counts(self.trie, head)
                .into_iter()
                .filter(|&p| (1..=TAIL_COMPLETION_MAX_HEAD_SYLLABLES).contains(&p))
                .collect();
            if parses.is_empty() {
                continue;
            }
            let head_len = head.len();
            let cache_key = TailCompletionKey {
                typed: typed.to_string(),
                head_len,
                residual: residual.to_string(),
                limit: TAIL_COMPLETION_WORDS_PER_SPAN,
            };
            let cached = self.tail_completion_cache.borrow().get(&cache_key).cloned();
            let mut entries = if let Some(entries) = cached {
                entries
            } else {
                let entries = self
                    .dict
                    .query_prefix_filtered(typed, TAIL_COMPLETION_WORDS_PER_SPAN, |py, text, _| {
                        entry_completes_open_syllable(self.trie, py, head_len, residual)
                            && parses.iter().any(|&p| p + 1 == text.chars().count())
                    })
                    .into_iter()
                    .map(DictEntry::from)
                    .collect::<Vec<_>>();
                self.tail_completion_cache
                    .borrow_mut()
                    .insert(cache_key, entries.clone());
                entries
            };
            if let Some(delta) = self.delta {
                for e in delta.scan_prefix(typed, TAIL_COMPLETION_WORDS_PER_SPAN.saturating_mul(4))
                {
                    if entry_completes_open_syllable(self.trie, &e.pinyin, head_len, residual)
                        && parses.iter().any(|&p| p + 1 == e.text.chars().count())
                    {
                        entries.push(e);
                    }
                }
            }
            for e in entries {
                let char_count = e.text.chars().count();
                let syl_len = e.pinyin.len().saturating_sub(head_len);
                let completion_bytes = syl_len.saturating_sub(residual.len());
                let channel = self
                    .channel_costs
                    .loglik_abbrev_completion(completion_bytes);
                let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                    + self.context_bonus_for_span(&e.text, start, end, pinyin.len())
                    + channel.loglik();
                let canon = if e.pinyin.is_empty() {
                    typed.to_string()
                } else {
                    e.pinyin.clone()
                };
                column.push(LatticeCandidate {
                    kind: EdgeKind::TailCompletion,
                    text: e.text.clone(),
                    raw,
                    channel_loglik: channel.loglik(),
                    char_count,
                    from: i,
                    last_word: e.text.clone(),
                    is_user: e.provenance.is_user(),
                    is_recent: self.is_recent_word(&e.text),
                    syllable_count: char_count,
                    canonical_pinyin: canon,
                    correction: None,
                    // 词已经补成完整音节；未键入的字节由补全税支付，不再叠残键尾扣分。
                    is_complete_parse: true,
                    reading: whole_input_reading(&e, end, pinyin.len()),
                    fuzzy_steps: 0,
                    span_consumed_end: end,
                    units: Vec::new(),
                });
            }
        }
    }

    /// 由候选表规模求本次解码的统一束宽（见 [`effective_beam_width`]）。
    pub(super) fn beam_width_for(
        &self,
        candidates: &[Vec<LatticeCandidate>],
        input_len: usize,
    ) -> usize {
        let edges: usize = candidates.iter().map(Vec::len).sum();
        effective_beam_width(self.config.beam_width, candidates.len(), input_len, edges)
    }

    /// Beam 剪枝 DP（decode 阶段 3）：best[pos] = 到达 boundaries[pos] 的最优路径集
    ///
    /// D6 LatencyBudget：当 budget > 0 时，每列展开后检查超时；预算耗尽则截断 DP，
    /// 以当前列作为终点收尾（「预算内找足够好」而非完整搜索）。
    pub(super) fn run_dp(
        &self,
        candidates: &[Vec<LatticeCandidate>],
        input: &str,
    ) -> Vec<Vec<DpState>> {
        let input_len = input.len();
        let b_count = candidates.len();
        let mut best: Vec<Vec<DpState>> = vec![Vec::new(); b_count];
        let init_last_word = self.effective_prefix_word().unwrap_or("").to_string();
        best[0].push(DpState {
            reading: None,
            raw: 0.0,
            channel_loglik: 0.0,
            text: String::new(),
            words: Vec::new(),
            last_word: init_last_word,
            content_sig: String::new(),
            word_count: 0,
            num_chars: 0,
            head_is_user: false,
            contains_user_word: false,
            contains_recent_word: false,
            has_abbrev_edge: false,
            has_prediction_edge: false,
            has_fuzzy_edge: false,
            has_exact_edge: false,
            has_correction_edge: false,
            fuzzy_steps: 0,
            joined_pinyin: String::new(),
            syllable_count: 0,
            tail_complete: true,
            consumed_end: 0,
            syllable_ends: Vec::new(),
            head_end: 0,
            head_chars: 0,
            has_multi_char_word: false,
            max_han: 0,
            all_transitions_seen: true,
            min_seen_bigram_ln: f64::INFINITY,
        });
        let mut ran_deadline_rescue = false;
        let beam = self.beam_width_for(candidates, input_len);
        for pos in 1..b_count {
            best[pos] = self.dp_column(&candidates[pos], &best[..pos], input, beam);
            // D6 LatencyBudget：每 4 列检查。但**不得丢弃末列**：
            // 全长整词种子（`seed_whole_pinyin_exact`，如 jiangsusheng→江苏省）
            // 只挂在最后一列 from=0；旧逻辑 `truncate` 后 finalize 落在半截
            // 终点，槽 0 退化成首字「将」。
            if pos + 1 < b_count
                && self.latency_budget_us > 0
                && pos % 4 == 0
                && self.budget_exhausted()
            {
                let elapsed = self
                    .decode_start
                    .borrow()
                    .map(|start| start.elapsed().as_micros())
                    .unwrap_or(0);
                kernel::diagnostics::emit_timing(&format!(
                    "decode_budget: exhausted col={pos}/{} elapsed={elapsed}us budget={}us",
                    b_count.saturating_sub(1),
                    self.latency_budget_us,
                ));
                // 主 Beam 超时后不能只跳到末列：那只能保住 from=0 的全长**单词**
                // 种子，任何需要多词组合的完整句都会消失。改跑一个有界的 Exact
                // 1-best/小束救援通道；它不做模糊或局部纠错，只消费已构建好的
                // 词典边和完整输入上的单字母删除整词候选，成本与列数线性相关。
                let rescue = self.run_deadline_exact_rescue(candidates, input);
                ran_deadline_rescue = true;
                for tail in pos + 1..b_count {
                    if !rescue[tail].is_empty() {
                        best[tail] = rescue[tail].clone();
                    }
                }
                break;
            }
        }
        // Release 下主 Beam 可能在 deadline 内完成，却仍因长串束宽收紧而只留下
        // 劣质全长切分。生产预算启用时，长输入同样以 Exact 小束刷新质量下限。
        if !ran_deadline_rescue {
            self.rescue_exact_terminal_if_missing(candidates, input, &mut best);
        }
        best
    }

    /// 超时后的全覆盖 Exact + whole-word deletion typo + 预测补全救援通道。
    ///
    /// 主 Beam 的高级召回会做 joined-word 查询、模糊和纠错，不能在 deadline
    /// 之后继续无界运行；但候选表已经构建完成，沿 Exact 词典边、完整输入上的单
    /// 字母删除纠错整词，以及残键预测补全边（如 `...wans` → `完善/万岁`）做一个
    /// 固定小束 Viterbi。该通道从起点独立重算，避免正确前缀已经被主 Beam 剪掉时
    /// 无法恢复。
    ///
    /// 不含 Abbrev/Fuzzy 或局部 Correction：这些是低置信假设，救回来会污染槽 0。
    pub(super) fn run_deadline_exact_rescue(
        &self,
        candidates: &[Vec<LatticeCandidate>],
        input: &str,
    ) -> Vec<Vec<DpState>> {
        const RESCUE_BEAM: usize = 8;

        let mut best: Vec<Vec<DpState>> = vec![Vec::new(); candidates.len()];
        best[0].push(DpState {
            reading: None,
            raw: 0.0,
            channel_loglik: 0.0,
            text: String::new(),
            words: Vec::new(),
            last_word: self.effective_prefix_word().unwrap_or("").to_string(),
            content_sig: String::new(),
            word_count: 0,
            num_chars: 0,
            head_is_user: false,
            contains_user_word: false,
            contains_recent_word: false,
            has_abbrev_edge: false,
            has_prediction_edge: false,
            has_fuzzy_edge: false,
            has_exact_edge: false,
            has_correction_edge: false,
            fuzzy_steps: 0,
            joined_pinyin: String::new(),
            syllable_count: 0,
            tail_complete: true,
            consumed_end: 0,
            syllable_ends: Vec::new(),
            head_end: 0,
            head_chars: 0,
            has_multi_char_word: false,
            max_han: 0,
            all_transitions_seen: true,
            min_seen_bigram_ln: f64::INFINITY,
        });

        for pos in 1..candidates.len() {
            let mut states = Vec::new();
            for cand in candidates[pos].iter().filter(|c| {
                let whole_deletion_correction = c.kind == EdgeKind::Correction
                    && c.from == 0
                    && c.span_consumed_end == input.len()
                    && c.canonical_pinyin.len() + 1 == input.len();
                (matches!(
                    c.kind,
                    EdgeKind::Exact | EdgeKind::TailCompletion | EdgeKind::Prefix
                ) || whole_deletion_correction)
                    && !c.text.is_empty()
                    && !c.text.chars().any(|ch| ch.is_ascii_alphabetic())
            }) {
                for prev in best[cand.from].iter().take(RESCUE_BEAM) {
                    let (_bg, next_seen, next_min_ln, _this_seen) =
                        self.transition(prev, &cand.last_word);
                    let channel = prev.channel_loglik + cand.channel_loglik;
                    let raw = self.extend_raw(prev, &cand.last_word, cand.raw, cand.channel_loglik);
                    states.push(
                        PendingState::new(
                            prev,
                            cand,
                            None,
                            raw,
                            channel,
                            prev.word_count + 1,
                            prev.num_chars + cand.char_count,
                            cand.is_complete_parse,
                            next_seen,
                            next_min_ln,
                            self.config.capture_words,
                        )
                        .materialize(input),
                    );
                }
            }
            best[pos] = prune_beam(
                states,
                RESCUE_BEAM,
                self.config.length_norm_alpha,
                self.weights.word_boundary_penalty,
                self.weights.unigram_bonus,
                self.channel_costs.max_obs_nll,
                true,
                self.bigram.is_some(),
            );
        }
        best
    }

    /// 增量路径的 FR-7a 对齐：末列缺少全长汉字路径时，用 Exact 小束替换末列。
    ///
    /// append/backspace 不调用 `run_dp`，不能依赖其 deadline 分支间接救援。
    pub(super) fn rescue_exact_terminal_if_missing(
        &self,
        candidates: &[Vec<LatticeCandidate>],
        input: &str,
        best: &mut [Vec<DpState>],
    ) {
        let input_len = input.len();
        let Some(last) = best.len().checked_sub(1) else {
            return;
        };
        let has_full_han = best[last].iter().any(|state| {
            state.consumed_end == input_len
                && !state.text.is_empty()
                && !state.text.chars().any(|c| c.is_ascii_alphabetic())
        });
        // 长输入增量 Beam 可能锁住劣质全长切分。生产预算下仅在末列缺少
        // 「多字词全覆盖句」时用 Exact 小束刷新；已有合格句则跳过整格重扫
        // （曾：len>16 每键强制救援，dp 从 ~0.4ms 暴涨到 ~4ms）。
        let has_quality_full = best[last].iter().any(|state| {
            state.consumed_end == input_len
                && !state.text.is_empty()
                && !state.text.chars().any(|c| c.is_ascii_alphabetic())
                && state.has_multi_char_word
                && state.word_count >= 2
        });
        let refresh_long_budgeted =
            self.latency_budget_us > 0 && input_len > 16 && !has_quality_full;
        if has_full_han && !refresh_long_budgeted {
            return;
        }
        let rescue = self.run_deadline_exact_rescue(candidates, input);
        if let Some(states) = rescue.get(last).filter(|states| !states.is_empty()) {
            best[last] = states.clone();
        }
    }

    /// D6 LatencyBudget：检查解码预算是否已耗尽
    pub(super) fn budget_exhausted(&self) -> bool {
        if let Some(start) = *self.decode_start.borrow() {
            return (Instant::now().duration_since(start)).as_micros() as u64
                >= self.latency_budget_us;
        }
        false
    }

    /// 单列 DP：由候选列 × 前序 Beam 展开本位置状态集并剪枝。
    ///
    /// 混输收敛：路径含简拼边时，用边的 canonical_pinyin 拼接后查整词
    /// （`n`→ni + `hao` → `nihao`→你好）。命中则发 word_count=1 整词态，
    /// 不再依赖 decode_service 侧独立混输 DP。
    pub(super) fn dp_column(
        &self,
        cands: &[LatticeCandidate],
        best_prefix: &[Vec<DpState>],
        input: &str,
        beam: usize,
    ) -> Vec<DpState> {
        let input_len = input.len();
        // 整词拼接查询上限（评审一.2）：与全跨度查找同一 16 字节预算
        // （build_candidate_column 的 `end - start > 16` 守卫同源），防止混输
        // 路径下逐 (cand, prev) 对拿句首起算的无界长 joined 发起精确查询。
        const MAX_JOINED_WHOLE_BYTES: usize = 16;
        // 整段输入只有这一列时是单音节同音字，不按句子质量收束。
        let whole_input_column = best_prefix.len() == 1
            && !cands.is_empty()
            && cands
                .iter()
                .all(|c| c.from == 0 && c.span_consumed_end == input_len);
        let apply_mass = !whole_input_column;
        // 软上限：展开中途剪枝，避免 cand×beam 峰值分配（长拼音卡顿主因之一）。
        // 取 max(16B, 256)：每次 prune 的扁平桶表/排序有固定开销，批量大一点可摊薄；
        // 瞬时态仍在单列作用域内释放、零常驻内存。
        let soft_cap = beam.saturating_mul(16).max(256);
        // WI-31 模糊整词化计分：模糊边与简拼边共用**同一套**"拼接查整词"机制
        // （WI-30 实测：模糊路径若按"多词拼接句"计分，整词只能到 pos 33–65，
        //  放宽 δ 亦无效且噪声翻倍 ⇒ 必须让整词以 wc=1 身份同台竞争）。
        // 纠错不得再与模糊/简拼拼成「伪精确」整词键（aini + 纠错/模糊 → tili）。
        // 但纯纠错路径必须允许规范拼音整词召回：`shagnhai` → shang+hai →「上海」；
        // 否则只剩「上+还」字拼，高频「还」会把「海」和整词「上海」一起挤掉。
        let input_explainable = kernel::foundation::decode_policy::parse_input(self.trie, input)
            .unexplained
            .is_empty();
        let legal_tail_at: Vec<bool> = if input_explainable {
            (0..input_len)
                .map(|pos| self.has_legal_pinyin_tail(&input[pos..]))
                .collect()
        } else {
            Vec::new()
        };
        let joins_whole = |prev: &DpState, cand: &LatticeCandidate| {
            let abbrev_mixed = self.abbrev.is_some()
                && (prev.has_abbrev_edge
                    || matches!(cand.kind, EdgeKind::Abbrev | EdgeKind::TailCompletion));
            let fuzzy_mixed =
                self.fuzzy.is_some() && (prev.has_fuzzy_edge || cand.kind == EdgeKind::Fuzzy);
            let path_has_correction = prev.has_correction_edge || cand.kind == EdgeKind::Correction;
            let joined_len = prev.joined_pinyin.len() + cand.canonical_pinyin.len();
            let len_ok = joined_len > 0 && joined_len <= MAX_JOINED_WHOLE_BYTES;
            let abbrev_or_fuzzy = (abbrev_mixed || fuzzy_mixed) && !path_has_correction;
            // 同长纠错前缀若后面跟着合法拼音尾巴（如 jinrumulu 的 lu 或 jinrumul 的 l），禁止提升为整词。
            let same_len_from_start = joined_len == cand.span_consumed_end;
            let prefix_correction_with_legal_suffix = path_has_correction
                && input_explainable
                && cand.span_consumed_end < input_len
                && same_len_from_start
                && legal_tail_at[cand.span_consumed_end];
            let correction_exact = path_has_correction
                && !abbrev_mixed
                && !fuzzy_mixed
                && !prefix_correction_with_legal_suffix;
            (abbrev_or_fuzzy || correction_exact) && len_ok
        };
        let mut joined = String::with_capacity(MAX_JOINED_WHOLE_BYTES);
        let join_into = |buf: &mut String, prev: &DpState, cand: &LatticeCandidate| {
            buf.clear();
            buf.push_str(&prev.joined_pinyin);
            buf.push_str(&cand.canonical_pinyin);
        };
        // 列内整词查询 memo：query_layered_exact 底层是同前缀范围全扫描且
        // exact 结果不进词典 Hot Cache（static_engine query_impl），一列内重复
        // joined 串占比高；列作用域内缓存逐位等价（纯查询，词典本列内不变更）。
        // 先查齐再展开：展开阶段的待定态借用 memo 中的词条。
        let mut word_memo: HashMap<String, (usize, Vec<DictEntry>)> = HashMap::new();
        let mut best_whole_ch: Vec<Vec<[f64; 16]>> = Vec::new();
        let mut protected_compound_memo: HashMap<usize, bool> = HashMap::new();
        for cand in cands {
            for prev in &best_prefix[cand.from] {
                if joins_whole(prev, cand) {
                    join_into(&mut joined, prev, cand);
                    if !word_memo.contains_key(joined.as_str()) {
                        let mut q = self.query_layered_exact(&joined, 8);
                        let path_has_correction =
                            prev.has_correction_edge || cand.kind == EdgeKind::Correction;
                        if path_has_correction
                            && joined.len() == cand.span_consumed_end
                            && q.iter().any(|w| w.text.chars().count() >= 2)
                            && *protected_compound_memo
                                .entry(cand.span_consumed_end)
                                .or_insert_with(|| {
                                    self.span_has_protected_exact_compound(
                                        &input[..cand.span_consumed_end],
                                    )
                                })
                        {
                            q.clear();
                        }
                        let memo_id = best_whole_ch.len();
                        best_whole_ch.push(vec![[f64::NEG_INFINITY; 16]; q.len()]);
                        word_memo.insert(joined.clone(), (memo_id, q));
                    }
                }
            }
        }
        let word_memo = word_memo;

        fn prune<'s>(
            dec: &ViterbiDecoder<'_>,
            states: Vec<PendingState<'s>>,
            beam: usize,
            apply_mass: bool,
        ) -> Vec<PendingState<'s>> {
            prune_beam(
                states,
                beam,
                dec.config.length_norm_alpha,
                dec.weights.word_boundary_penalty,
                dec.weights.unigram_bonus,
                dec.channel_costs.max_obs_nll,
                apply_mass,
                dec.bigram.is_some(),
            )
        }
        // 展开阶段只算分、不建字符串：每对 (cand, prev) 一个借用态，
        // 剪枝后的幸存者才物化为 DpState。
        let mut states: Vec<PendingState<'_>> = Vec::with_capacity(soft_cap.min(4096));
        for cand in cands {
            for prev in &best_prefix[cand.from] {
                if input_len > CORRECTION_LONG_INPUT_BYTES
                    && cand.kind == EdgeKind::Correction
                    && prev.has_correction_edge
                {
                    continue;
                }
                // 混输：拼接拼音命中整词 → 整词态（替代单字拼接，对齐旧 decode_abbreviation）
                let mut emitted_whole = false;
                if joins_whole(prev, cand) {
                    join_into(&mut joined, prev, cand);
                    let (memo_id, words) = word_memo.get(joined.as_str()).expect("queried above");
                    let flag_bucket =
                        usize::from(prev.has_correction_edge || cand.kind == EdgeKind::Correction)
                            | (usize::from(prev.has_fuzzy_edge || cand.kind == EdgeKind::Fuzzy)
                                << 1)
                            | (usize::from(
                                prev.has_abbrev_edge
                                    || matches!(
                                        cand.kind,
                                        EdgeKind::Abbrev | EdgeKind::TailCompletion
                                    ),
                            ) << 2)
                            | (usize::from(cand.span_consumed_end == input_len) << 3);
                    let channel =
                        ChannelLogLik(prev.channel_loglik).add(ChannelLogLik(cand.channel_loglik));
                    let ch = channel.loglik();
                    for (w_idx, w) in words.iter().enumerate() {
                        let han = w.text.chars().count();
                        if han < 2 {
                            continue;
                        }
                        emitted_whole = true;
                        // 同一 (整词, 边属性桶) 下分数随 channel_loglik 单调非减；
                        // 已被更高或相等 channel 覆盖的重复整词在 prune_beam 中必然落败，
                        // 在展开前即跳过（列级临时表，零常驻内存，逐位等价）。
                        let prev_best = &mut best_whole_ch[*memo_id][w_idx][flag_bucket];
                        if ch <= *prev_best {
                            continue;
                        }
                        *prev_best = ch;
                        // Bigram vs prev.last_word（整词替换路径）
                        let (bg, next_seen, next_min_ln, _this_seen) =
                            self.transition(prev, &w.text);
                        // 信道税沿边累加（边创建时已按音位档 / abbrev / correction 计税）。
                        // 不得在 joins_whole 再按扁平 δ×steps 重算，否则丢失 Soft/Hard 分档，
                        // 也会对已含 δ_abbrev 的边双重计税。
                        let is_user = w.provenance.is_user();
                        let language = match self.bigram {
                            Some(model) => {
                                self.apply_user_size_penalty(is_user, model.ln_unigram(&w.text))
                            }
                            None => {
                                self.lexical_ln(is_user, w.frequency)
                                    + self.context_bonus_for_span(
                                        &w.text,
                                        0,
                                        cand.span_consumed_end,
                                        input_len,
                                    )
                                    + self.weights.bigram * bg
                            }
                        };
                        let raw = language + ch;
                        // 整词覆盖从路径起点到当前边末：word_count 重置为 1。
                        // 整词命中即完整解析：不得继承末简拼边的残键标记，
                        // 否则 finalize 的 INCOMPLETE_TAIL_PENALTY 会把「我们/中国」
                        // 压到种子整词（我妈/这个）之下，且 prune 去重会锁死残键版。
                        states.push(PendingState::new(
                            prev,
                            cand,
                            Some(w),
                            raw,
                            ch,
                            1,
                            han,
                            true,
                            next_seen,
                            next_min_ln,
                            self.config.capture_words,
                        ));
                    }
                }
                if emitted_whole {
                    if states.len() >= soft_cap {
                        states = prune(self, std::mem::take(&mut states), beam, false);
                    }
                    continue;
                }
                // 通常只允许词典整词承载模糊边，防止 `随+是` 之类组合噪声。
                // 长句末音节是例外：完整汉字前缀可接一个 terminal fuzzy，支持
                // `nihaoshijiezang → 你好世界张`，且不放开短词或中间模糊拼接。
                if prev.word_count > 0 {
                    let terminal_long_fuzzy = cand.kind == EdgeKind::Fuzzy
                        && cand.span_consumed_end == input_len
                        && input_len > 12
                        && !prev.has_fuzzy_edge
                        && !prev.text.is_empty()
                        && !prev.text.chars().any(|c| c.is_ascii_alphabetic());
                    // 多字 Fuzzy 整词可出现在长句中间（如 woqufunanlvyou 的「湖南」）。
                    // 单字 Fuzzy + 后续单字仍禁止，避免「随+是」噪声。
                    let mid_fuzzy_whole = cand.kind == EdgeKind::Fuzzy
                        && cand.char_count >= 2
                        && !prev.has_fuzzy_edge;
                    let exact_after_fuzzy =
                        prev.has_fuzzy_edge && cand.kind == EdgeKind::Exact && cand.char_count >= 2;
                    if prev.has_fuzzy_edge && !exact_after_fuzzy {
                        continue;
                    }
                    if cand.kind == EdgeKind::Fuzzy && !terminal_long_fuzzy && !mid_fuzzy_whole {
                        continue;
                    }
                }

                // Bigram 概率 + Seen 追踪（Stage C τ）
                let (_bg, next_seen, next_min_ln, _this_seen) =
                    self.transition(prev, &cand.last_word);
                let channel = prev.channel_loglik + cand.channel_loglik;
                let raw = self.extend_raw(prev, &cand.last_word, cand.raw, cand.channel_loglik);
                states.push(PendingState::new(
                    prev,
                    cand,
                    None,
                    raw,
                    channel,
                    prev.word_count + 1,
                    prev.num_chars + cand.char_count,
                    cand.is_complete_parse,
                    next_seen,
                    next_min_ln,
                    self.config.capture_words,
                ));
                if states.len() >= soft_cap {
                    states = prune(self, std::mem::take(&mut states), beam, false);
                }
            }
        }
        // ★ Beam 剪枝：仅保留本位置 Top-beam_width 条路径，再按路径 raw 的质量收束。
        let states = prune(self, states, beam, apply_mass);
        states.into_iter().map(|s| s.materialize(input)).collect()
    }

    /// 模型已加载时这一步是序列对数概率加本边信道。未加载时用边上的词库词频。
    pub(super) fn extend_raw(
        &self,
        prev: &DpState,
        next_word: &str,
        cand_raw: f64,
        cand_channel: f64,
    ) -> f64 {
        if self.bigram.is_some() {
            prev.raw + self.counted_language(prev, next_word) + cand_channel
        } else {
            prev.raw + cand_raw
        }
    }

    pub(super) fn counted_language(&self, prev: &DpState, next_word: &str) -> f64 {
        let Some(model) = self.bigram else {
            return 0.0;
        };
        if prev.last_word.is_empty() {
            model.ln_unigram(next_word)
        } else {
            model.ln_prob(&prev.last_word, next_word)
        }
    }

    /// 前序态 → `next_word` 的精确词对对数概率与 Seen 追踪：
    /// `(bigram_ln, all_transitions_seen, min_seen_bigram_ln, this_step_seen)`。
    ///
    /// 只查这一对词。未见过的词对由模型自己回退，不按前词后缀继承搭配。
    pub(super) fn transition(&self, prev: &DpState, next_word: &str) -> (f64, bool, f64, bool) {
        match self.bigram {
            Some(ref model) if !prev.last_word.is_empty() => {
                let (ln, seen) = collocation_ln(model, &prev.last_word, next_word);
                if seen {
                    (
                        ln,
                        prev.all_transitions_seen,
                        prev.min_seen_bigram_ln.min(ln),
                        true,
                    )
                } else {
                    (ln, false, prev.min_seen_bigram_ln, false)
                }
            }
            Some(_) => (
                0.0,
                prev.all_transitions_seen,
                prev.min_seen_bigram_ln,
                true,
            ),
            // No LM on a transition → not Seen (backoff Top-N in Stage C).
            None if prev.last_word.is_empty() => (0.0, true, f64::INFINITY, true),
            None => (0.0, false, prev.min_seen_bigram_ln, false),
        }
    }

    /// 注入口之后再次按文本合并 provenance：Exact > Fuzzy > Correction。
    ///
    /// DP 内部已做过一次；`inject_*` 只看文本 `seen`，可能因已存在 Correction
    /// 同文本而跳过后续 Exact 注入。这里做最终合并，不删除正确候选，只升级 provenance。
    pub(super) fn merge_result_provenance(results: &mut Vec<SentenceResult>) {
        let mut best: HashMap<String, usize> = HashMap::new();
        let mut merged: Vec<SentenceResult> = Vec::with_capacity(results.len());
        for mut result in results.drain(..) {
            if let Some(&index) = best.get(&result.text) {
                let old = &mut merged[index];
                let same_span = old.consumed_end == result.consumed_end;
                if result.provenance_rank() > old.provenance_rank()
                    || (result.provenance_rank() == old.provenance_rank()
                        && result.score > old.score)
                {
                    if same_span {
                        if result.syllable_ends.is_empty() && !old.syllable_ends.is_empty() {
                            result.syllable_ends = std::mem::take(&mut old.syllable_ends);
                        }
                        if result.reading.is_none()
                            && old.reading.is_some()
                            && result.word_count == old.word_count
                            && result.has_fuzzy_edge == old.has_fuzzy_edge
                        {
                            result.reading = old.reading.take();
                        }
                    }
                    *old = result;
                } else if same_span {
                    if old.syllable_ends.is_empty() && !result.syllable_ends.is_empty() {
                        old.syllable_ends = result.syllable_ends;
                    }
                    if old.reading.is_none()
                        && result.reading.is_some()
                        && old.word_count == result.word_count
                        && old.has_fuzzy_edge == result.has_fuzzy_edge
                    {
                        old.reading = result.reading;
                    }
                }
            } else {
                best.insert(result.text.clone(), merged.len());
                merged.push(result);
            }
        }
        *results = merged;
    }

    /// 结果组装（decode 阶段 4）：终点 Beam → 去重/排序 + 多样性保障 + 全串回退
    pub(super) fn finalize_results(
        &self,
        pinyin: &str,
        boundaries: &[usize],
        min_syl: &[usize],
        lattice_candidates: &[Vec<LatticeCandidate>],
        best: &[Vec<DpState>],
        max_results: usize,
        hard_cuts: &[usize],
    ) -> Vec<SentenceResult> {
        let b_count = boundaries.len();
        // D6 LatencyBudget：best 可能因预算截断而短于 boundaries；取已计算的最后一列为终点
        let effective_end = best.len().min(b_count) - 1;
        // 从终点 Beam 收集结果，按长度归一化得分排序
        // ★ 2026-08-19：终态得分 = 归一化得分 − 残键尾扣分（末跨度非完整音节解析）
        let adjusted = |s: &DpState| {
            let score = if self.bigram.is_some() {
                s.raw
            } else {
                s.normalized_score(
                    self.config.length_norm_alpha,
                    self.weights.word_boundary_penalty,
                    self.weights.unigram_bonus,
                    self.channel_costs.max_obs_nll,
                )
            };
            if s.tail_complete {
                score
            } else {
                score - INCOMPLETE_TAIL_PENALTY
            }
        };
        let mut results: Vec<SentenceResult> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut content_sigs: HashMap<String, String> = HashMap::new();
        for state in &best[effective_end] {
            if state.text.is_empty() {
                continue;
            }
            if let Some(&index) = seen.get(&state.text) {
                let new_rank = state.provenance_rank();
                let old_rank = results[index].provenance_rank();
                let score = adjusted(state);
                if new_rank > old_rank || (new_rank == old_rank && score > results[index].score) {
                    results[index] = state.to_sentence(
                        score,
                        self.config.length_norm_alpha,
                        self.weights.word_boundary_penalty,
                        self.weights.unigram_bonus,
                        self.channel_costs.max_obs_nll,
                    );
                    content_sigs.insert(state.text.clone(), state.content_sig.clone());
                }
                continue;
            }
            seen.insert(state.text.clone(), results.len());
            content_sigs.insert(state.text.clone(), state.content_sig.clone());
            let score = adjusted(state);
            results.push(state.to_sentence(
                score,
                self.config.length_norm_alpha,
                self.weights.word_boundary_penalty,
                self.weights.unigram_bonus,
                self.channel_costs.max_obs_nll,
            ));
        }
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // ★ 多样性保障：若所有结果都是单字拼接（word_count>1），
        //   保留最佳整词命中（word_count=1）避免"西安"被挤出。
        //   反之亦然：全是整词时，保留最佳多词结果。
        let has_multi = results.iter().any(|r| r.word_count > 1);
        let has_single = results.iter().any(|r| r.word_count == 1);
        if results.len() >= max_results && max_results > 1 {
            if !has_multi {
                // 全单字 → 保留一个多词
                if let Some(best_multi) = best[effective_end]
                    .iter()
                    .filter(|s| s.word_count > 1 && !s.text.is_empty())
                    .max_by(|a, b| {
                        adjusted(a)
                            .partial_cmp(&adjusted(b))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                {
                    if !seen.contains_key(&best_multi.text) {
                        let score = adjusted(best_multi);
                        results.push(best_multi.to_sentence(
                            score,
                            self.config.length_norm_alpha,
                            self.weights.word_boundary_penalty,
                            self.weights.unigram_bonus,
                            self.channel_costs.max_obs_nll,
                        ));
                        results.sort_by(|a, b| {
                            b.score
                                .partial_cmp(&a.score)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                    }
                }
            } else if !has_single {
                // 全多词 → 保留一个单字
                if let Some(best_single) = best[effective_end]
                    .iter()
                    .filter(|s| s.word_count == 1 && !s.text.is_empty())
                    .max_by(|a, b| {
                        adjusted(a)
                            .partial_cmp(&adjusted(b))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                {
                    if !seen.contains_key(&best_single.text) {
                        let score = adjusted(best_single);
                        results.push(best_single.to_sentence(
                            score,
                            self.config.length_norm_alpha,
                            self.weights.word_boundary_penalty,
                            self.weights.unigram_bonus,
                            self.channel_costs.max_obs_nll,
                        ));
                        results.sort_by(|a, b| {
                            b.score
                                .partial_cmp(&a.score)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                    }
                }
            }
        }
        // ★ 截断已移至 Stage C 重排之后（评审五.3）：避免高覆盖度但原始分偏低
        //   的优质结果在进入 rank_stage_c 仲裁前就被窗口抛弃。

        // 若没有找到任何结果，回退到全串查询（长度归一化）
        if results.is_empty() {
            let total_syllables = min_syl[effective_end];
            let entries = self.query_layered_prefix(pinyin, max_results);
            results = entries
                .into_iter()
                .map(|e| {
                    let char_count = e.text.chars().count();
                    let raw = self.lexical_ln(e.provenance.is_user(), e.frequency)
                        + self.context_bonus(&e.text);
                    let score = raw * (char_count as f64).powf(1.0 - self.config.length_norm_alpha)
                        + self.weights.unigram_bonus;
                    // 全串回退也是"整词命中"（单行覆盖整个输入）⇒ 携带该行读音。
                    let reading = whole_input_reading(&e, pinyin.len(), pinyin.len());
                    let mut syllable_ends = Vec::new();
                    if e.pinyin.len() == pinyin.len() {
                        push_entry_span_syllable_ends(
                            &mut syllable_ends,
                            0,
                            pinyin.len(),
                            &e.units,
                            char_count,
                            pinyin,
                        );
                    }
                    SentenceResult {
                        contains_recent_word: self.is_recent_word(&e.text),
                        text: e.text,
                        words: Vec::new(),
                        score,
                        syllable_count: total_syllables,
                        source: e.provenance.source(),
                        word_count: 1,
                        consumed_end: pinyin.len(),
                        syllable_ends,
                        head_end: pinyin.len(),
                        head_chars: char_count,
                        has_multi_char_word: char_count >= 2,
                        max_han: char_count,
                        all_transitions_seen: true,
                        min_seen_bigram_ln: f64::INFINITY,
                        singles_confident: false,
                        reading,
                        has_fuzzy_edge: false,
                        has_exact_edge: false,
                        has_correction_edge: false,
                        has_prediction_edge: false,
                        contains_user_word: e.provenance.is_user(),
                        sentence_axis: SentenceAxis::default(),
                        score_vector: ScoreVector {
                            base_lm: raw as f32,
                            channel_cost: 0.0,
                            memory: 0.0,
                            neural: 0.0,
                            fusion: score as f32,
                            confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                        },
                    }
                })
                .collect();
            results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
            results.truncate(max_results);
            for (index, r) in results.iter().enumerate() {
                seen.insert(r.text.clone(), index);
            }
        }
        let mut seen_texts: HashSet<String> = seen.keys().cloned().collect();

        // 延迟预算 / 束宽剪枝后，DP 终点可能不是全长，或全长整词被挤出 Beam。
        // 词典精确命中的全长整词（江苏省 / 上海 / …）必须仍可进 Stage C，
        // 否则交互预算一紧槽 0 会退化成首字「将」。
        self.inject_whole_input_exact_words(
            pinyin,
            min_syl,
            boundaries,
            hard_cuts,
            &mut results,
            &mut seen_texts,
        );
        self.inject_user_word_prefixes(pinyin, boundaries, &mut results, &mut seen_texts);
        // 三/四词精确组合补召：主 Beam 在长句上可能把「王芳 + 是我 + 同事」、
        // 「王芳 + 是 + 我 + 同事」/「收集 + 包 + 产物」挤掉，只留下
        // 「手机包 + 产物」这类整词先验路径。
        // 全拼音、精确音节边界、首末≥2 字 + 中段可单字时补召，交给 Stage C/4M；
        // 不替代 DP，也不引入简拼/模糊假设。
        let injected_composed_texts = self.inject_exact_composed_sentences(
            pinyin,
            min_syl,
            boundaries,
            hard_cuts,
            max_results,
            &mut results,
            &mut seen_texts,
        );
        // 混输整词是独立召回族：在 Beam 之后注入，既不依赖单字路径幸存，
        // 也不挤占句子组合态（纯简拼整词仍走 Lattice 种子）。
        self.inject_abbrev_whole_words(
            pinyin,
            boundaries,
            hard_cuts,
            &mut results,
            &mut seen_texts,
        );
        // 模糊整词同样不依赖单字是否还在束里。终点束常被精确同音词占满，
        // 「shuishi → 随时」这种精确词条要在这里补回，再交给 Stage C 按分排序。
        self.inject_fuzzy_whole_words(
            pinyin,
            min_syl,
            boundaries,
            hard_cuts,
            &mut results,
            &mut seen_texts,
        );
        // 单音节的同音字不经过多音节首字档。束宽和页窗都会把 static store 里的字截掉。
        self.inject_atomic_syllable_chars(
            pinyin,
            max_results,
            hard_cuts,
            &mut results,
            &mut seen_texts,
        );
        // `zh` 不是闭合音节。单字档核心窗与词组补全交由 Stage C 排序，长尾全量单字紧随其后。
        let open_initial_tail = self.inject_open_initial_chars(
            pinyin,
            max_results,
            hard_cuts,
            &mut results,
            &mut seen_texts,
        );
        Self::merge_result_provenance(&mut results);

        // Atomic Complete：主窗序 = LexicalEnumerationOrder；禁止 Stage C 结构档重排
        // （否则多字词条会被 atomic_exact_key 挤到单字之后）。
        if is_atomic_syllable(self.trie, pinyin)
            && !matches!(pinyin, "ng" | "hm" | "hng")
            && hard_cuts.is_empty()
        {
            results.truncate(max_results);
            return results;
        }

        self.rank_stage_c(pinyin, &mut results);
        if !open_initial_tail.is_empty() {
            results.extend(open_initial_tail);
        }
        // 无全长整词时，把第一条全长拼接句提到截断之前，避免 Top-N 把它裁掉。
        // 已有全长整词时不动：整词仍占槽 0（nhao → 你好，不得让「嗯哈哦」插到前面）。
        if min_syl[effective_end] >= 2 && !is_atomic_syllable(self.trie, pinyin) {
            let has_whole = results.iter().any(|r| {
                r.consumed_end == pinyin.len()
                    && r.word_count == 1
                    && !r.text.chars().any(|c| c.is_ascii_alphabetic())
            });
            if !has_whole {
                if let Some(idx) = results.iter().position(|r| {
                    r.consumed_end == pinyin.len()
                        && r.word_count > 1
                        && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                }) {
                    if idx != 0 {
                        let sentence = results.remove(idx);
                        results.insert(0, sentence);
                    }
                }
            }
        }
        // 精确三/四词组合在长句阶梯里只保留 top_full；先把候选留一份，供
        // B1 之后仍能进入同屏替代（否则会被 Stage C 窗口之外的阶梯过滤掉）。
        let composed_sentences: Vec<SentenceResult> = results
            .iter()
            .filter(|r| {
                r.consumed_end == pinyin.len()
                    && r.word_count >= 3
                    && injected_composed_texts.contains(&r.text)
            })
            .take(4)
            .cloned()
            .collect();
        // Stage C 仲裁完成后再取 Top-N 窗口（终点列去重后 ≤ beam_width，代价可忽略）
        results.truncate(max_results);

        // ── WI-27：模糊/简拼整词**读音回填**（仅显示层，不改解码）─────────────────
        // 放宽判定：候选的"文本 + 规范化拼音"恰为某整词行 ⇒ 回填该行读音
        // （多音节模糊词已由跨度精确查询以 wc=1 带出；这里仍服务简拼组合与
        //  旧的「文本 + 规范化拼音恰为整词行」回填）。
        //
        // 三条边界（都为性能/安全而设）：
        //  ① **只在启用了模糊或简拼的解码器上做**——这正是本工单的语义域（精确输入下
        //     若存在整词行，DP 会直接给出 wc=1 的整词命中，无需回填）；
        //  ② 只对 **Stage C 排序 + Top-N 截断之后**的展示窗口尝试（`BACKFILL_TOP_K`）；
        //  ③ 词典查询有**硬预算**并按 `joined_pinyin` 去重（`BACKFILL_QUERY_BUDGET`）——
        //     长句输入下终态 beam 可达 beam_width 条，若逐条查询会把一次解码拖成几十次
        //     前缀扫描（实测长句基准退化 ~10ms）。封顶后代价与输入长度无关。
        // 未命中一律不回填（fail-safe：宁可不显示，也不显示错读音）。
        if self.fuzzy.is_some() || self.abbrev.is_some() {
            const BACKFILL_TOP_K: usize = 64;
            const BACKFILL_QUERY_BUDGET: usize = 8;
            let mut reading_memo: HashMap<String, Vec<DictEntry>> = HashMap::new();
            let mut queries_left = BACKFILL_QUERY_BUDGET;
            for r in results.iter_mut().take(BACKFILL_TOP_K) {
                if r.reading.is_some() || r.word_count < 2 {
                    continue;
                }
                let Some(state) = best[effective_end].iter().find(|s| s.text == r.text) else {
                    continue;
                };
                r.reading = self.backfill_reading(state, &mut reading_memo, &mut queries_left);
            }
        }

        // ★ 长句局部确认阶梯（槽 0 = 一条全长路径，其后 = 真词阶梯 + 首字）：
        //
        // 槽 0 允许是词典整词，也允许是一条全长拼接句（自绘+面板）。
        // 槽 1 起仍是词典里的词，外加至多一条换了词的整句（领导爱滑冰 / 领导爱画饼）。
        // 只换了一个同音字的句子不占这格。部分拼接不得进入阶梯。
        // 带用户词或刚提交词的另一条整句留给记忆打分，不参与槽 0。
        // 已有全长整词时槽 0 仍是整词（nhao → 你好，不得是「嗯哈哦」）。
        let is_multi_syl = min_syl[effective_end] >= 2;
        // **简拼/混输输入不触发前缀阶梯**。
        //
        // 判据是「用户真的用了简拼假设」，不是「候选来源碰巧是 Jianpin」：
        // 句尾残键补全（`Prefix` / `TailCompletion`）为了让 scheduler 的
        // RawPassThrough 守卫与 Exact 锚点/救援保持原语义，来源同样记为
        // Jianpin；若直接拿 `source == Jianpin` 当判据，`...wans` 这种
        // 全拼 + 未闭合尾音节的输入会被误判成简拼输入，整段阶梯被跳过，
        // 安全网随后只留槽 0（`完善`），把同一补全车道生成的「万岁」删掉。
        //
        // 因此这里排除预测性补全边；且只对 `word_count > 1` 的预测句放行：
        // 短输入 `wans` 的补全结果是全长**整词**（wc==1），安全网本来就不会
        // 过滤它们；继续走「简拼保持全长整词、不走阶梯」的路径，避免被
        // B1b 整词窗收窄。只有预测出的多词全长句才需要阶梯与 B1d 补全备选。
        //
        // 作用域仍取**槽 0**（而非"整束任一含简拼边"）：纯全拼长句的路径
        // 不含简拼/预测边，阶梯不受影响；取整束属性会因"存在任一缩写解释"
        // 而整体停用阶梯。
        //
        // 已知代价：该开关仍**耦合排序**——阶梯是否出现取决于第一名是否
        // 为简拼命中。若将来排序策略变化导致简拼整词不再居首，阶梯会重新
        // 出现。见需求文档 §13。
        let jianpin_input = results.first().is_some_and(|r| {
            r.source == CandidateSource::Jianpin && !(r.has_prediction_edge && r.word_count > 1)
        });
        // `zh` 的最少音节数是字节兜底算出来的 2，不是两个闭合音节。
        // 长句阶梯会把全长单字整档丢掉，只留词组。未闭合声母不走这条阶梯。
        let open_initial = is_open_syllable_prefix(self.trie, pinyin);
        let mut reserved_user_sentence: Option<SentenceResult> = None;
        let mut reserved_recent_sentence: Option<SentenceResult> = None;
        let mut replacements = FullSentenceReplacements::default();
        // 末词变体来自同码换词（与槽 0 同族）；回落分支只是另一种切分。
        let mut last_is_swap = false;
        let mut axis_replace_at: Option<usize> = None;
        let mut axis_tags: HashMap<String, SentenceAxis> = HashMap::new();
        // 前缀锚定补全：高置信多音节前缀 + 剩余输入的子解码路径。
        let mut reserved_prefix_sentences: Vec<SentenceResult> = Vec::new();
        // 与槽 0 近分、但多字词序列不同的整句。三词补召盖不住更长的句子。
        let mut near_tie_sentences: Vec<SentenceResult> = Vec::new();
        if !results.is_empty()
            && results[0].consumed_end == pinyin.len()
            && !is_atomic_syllable(self.trie, pinyin)
            && is_multi_syl
            && max_results > 1
            && !jianpin_input
            && !open_initial
        {
            let top_full = results[0].clone();
            if top_full.word_count > 1 {
                let top_sig = content_sigs
                    .get(&top_full.text)
                    .cloned()
                    .unwrap_or_default();
                // 优先：末段多字词同码替换（领导唉滑冰 → 领导唉画饼）。
                replacements.last_word = results
                    .iter()
                    .find(|r| {
                        r.word_count > 1
                            && r.consumed_end == pinyin.len()
                            && r.text != top_full.text
                            && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                            && !top_sig.is_empty()
                            && content_sigs.get(&r.text).is_some_and(|cs| {
                                is_last_multi_char_swap(&top_full.text, &top_sig, &r.text, cs)
                            })
                    })
                    .cloned();
                // 真词库上末段同码词常被束剪掉；从槽 0 路径合成一条换词整句。
                if replacements.last_word.is_none() && !top_sig.is_empty() {
                    if let Some((alt, alt_sig)) =
                        self.synthesize_last_word_alt(&top_full, &top_sig, &best[effective_end])
                    {
                        content_sigs.insert(alt.text.clone(), alt_sig);
                        replacements.last_word = Some(alt);
                    }
                }
                last_is_swap = replacements.last_word.is_some();
                // 回落：任意多字词序列不同的全长句（仍排除只换同音字）。
                if replacements.last_word.is_none() {
                    replacements.last_word = results
                        .iter()
                        .find(|r| {
                            r.word_count > 1
                                && r.consumed_end == pinyin.len()
                                && r.text != top_full.text
                                && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                                && content_sigs
                                    .get(&r.text)
                                    .is_some_and(|sig| !sig.is_empty() && *sig != top_sig)
                        })
                        .cloned();
                }
                // 统一全句替换生成器：首字轴 × 末词轴。
                // 首词必须是单字；多字首词（`领导唉滑冰`）不生成，避免 `另导...`。
                // 首字轴可以落在首词之后：`老板 + 唉滑冰` 替换末尾路径的首字。
                // 单字首词从 0 开始；多字首词从首词结束字节开始。
                if top_full.head_end > 0 && top_full.head_end <= pinyin.len() {
                    // `head_end` 是拼音字节偏移，不能直接切汉字文本；
                    // `head_chars` 才是文本里的前缀字数。
                    let pinyin_replace_at = if top_full.head_chars == 1 {
                        0
                    } else {
                        top_full.head_end
                    };
                    let text_replace_at = if top_full.head_chars == 1 {
                        0
                    } else {
                        top_full
                            .text
                            .char_indices()
                            .nth(top_full.head_chars)
                            .map(|(byte, _)| byte)
                            .unwrap_or(top_full.text.len())
                    };
                    let key_end = if top_full.head_chars == 1 {
                        top_full.head_end
                    } else {
                        top_full
                            .syllable_ends
                            .iter()
                            .copied()
                            .find(|&end| end > pinyin_replace_at)
                            .or_else(|| {
                                self.trie
                                    .find_syllables(pinyin.as_bytes(), pinyin_replace_at)
                                    .first()
                                    .copied()
                            })
                            .unwrap_or(pinyin.len())
                    };
                    let key = &pinyin[pinyin_replace_at..key_end];
                    axis_replace_at = Some(text_replace_at);
                    let last = replacements.last_word.take();
                    replacements = self.build_full_sentence_replacements(
                        &top_full,
                        last,
                        key,
                        text_replace_at,
                        3,
                    );
                    if !self.replacement.last_word {
                        replacements.last_word = None;
                    }
                    if let Some(alt) = &replacements.last_word {
                        content_sigs.insert(alt.text.clone(), top_sig.clone());
                    }
                    for alt in &replacements.first_char {
                        content_sigs.insert(alt.text.clone(), top_sig.clone());
                    }
                    for cross in &replacements.cross {
                        content_sigs.insert(cross.text.clone(), top_sig.clone());
                    }
                }
            }
            let keep_full = |r: &SentenceResult, marked: bool| {
                marked
                    && r.consumed_end == pinyin.len()
                    && r.text != top_full.text
                    && !r.text.chars().any(|c| c.is_ascii_alphabetic())
            };
            reserved_user_sentence = results
                .iter()
                .find(|r| keep_full(r, r.contains_user_word))
                .cloned();
            reserved_recent_sentence = results
                .iter()
                .find(|r| keep_full(r, r.contains_recent_word))
                .cloned();
            let quota = BucketQuota::default();
            let mut prefix_candidates: Vec<SentenceResult> = Vec::new();
            let mut seen_texts: HashSet<String> = HashSet::new();
            seen_texts.insert(top_full.text.clone());

            // 1. 收集**覆盖输入前缀**的全部合法单词状态。
            //
            // 关键：**不得**限定为 `top_full` 的文本前缀。槽 0 的全局最优路径
            // 可能在前几个字上就猜错（N-gram 上下文有限），若阶梯只允许"槽 0 文本
            // 的字面切片"，则同跨度的其它真词（如 `jiangsu` 处的 `讲述`）永远无法
            // 进入阶梯，用户也就丧失了"选前缀词纠错"的能力。
            //
            // 但也不能放开成"任意字节前缀"：那会引入**切分错位**的噪声词——例如
            // `jiangsusheng…` 的前 4 字节 `jian` 能被解成 `即按`（ji+an），而输入的
            // 规范切分 `jiang|su|sheng|…` 里根本不存在 4 这个边界。
            // 因此还要求跨度落在输入的**音节边界**上（边界集合见下）。
            // 这样既容纳同跨度真词竞争（`jiang` 处的 江/将/激昂…），又不产生错位噪声。
            //
            // 边界集合 = **位于至少一条完整音节切分上的字节位置**（前向可达 ∩ 后向可达）。
            // **不得**改用 `split_syllables`：它只返回贪心最长优先的**单条**切分
            // （`dfs` 首解即返回），把它的边界集合当硬过滤器会让阶梯内容依赖贪心
            // tie-break —— 歧义切分下会误杀合法真词（实测：`zhongguorenmin` 的
            // `中古`(end=7，靠 `zhong|gu|o|…`)、`shanghaijiaotongdaxue` 的
            // `上海籍`(end=10，靠 `…ji|ao|…`) 都会被误杀）。
            // 同时排除**边缘叹词音节**：它们不是正常切分步长，否则 `sheng` 会被拆成
            // `she|ng`，让 `将宿舍`(end=10) 之类越界读法进入阶梯（实测首屏会被顶掉）。
            let syl_bounds: HashSet<usize> = {
                let bytes = pinyin.as_bytes();
                let n = bytes.len();
                let mut fwd = vec![false; n + 1];
                fwd[0] = true;
                for i in 0..n {
                    if !fwd[i] {
                        continue;
                    }
                    for &e in self.trie.find_syllables(bytes, i).iter() {
                        if e > i && e <= n && !is_marginal_syllable(&bytes[i..e]) {
                            fwd[e] = true;
                        }
                    }
                }
                let mut bwd = vec![false; n + 1];
                bwd[n] = true;
                for i in (0..n).rev() {
                    for &e in self.trie.find_syllables(bytes, i).iter() {
                        if e > i && e <= n && bwd[e] && !is_marginal_syllable(&bytes[i..e]) {
                            bwd[i] = true;
                            break;
                        }
                    }
                }
                (1..n).filter(|&i| fwd[i] && bwd[i]).collect()
            };
            let mut prefix_map: HashMap<String, DpState> = HashMap::new();
            for col in 1..effective_end {
                if let Some(states) = best.get(col) {
                    for s in states {
                        if (s.num_chars >= 2 || s.contains_user_word)
                            && s.tail_complete
                            && s.consumed_end < pinyin.len()
                            && s.text != top_full.text
                            && (syl_bounds.is_empty() || syl_bounds.contains(&s.consumed_end))
                        {
                            let entry = prefix_map.entry(s.text.clone());
                            entry
                                .and_modify(|prev| {
                                    if adjusted(s) > adjusted(prev) {
                                        *prev = s.clone();
                                    }
                                })
                                .or_insert_with(|| s.clone());
                        }
                    }
                }
            }

            // 2. 只保留**单词**前缀（`word_count == 1`）。
            //
            // 这是「必须是词语，而不是词语组合」的唯一判据：`word_count > 1` 意味着
            // 该跨度由两个及以上词典词拼成（如 江苏省+昆山 → 「江苏省昆山」），
            // 一律剔除。不再设 `num_chars <= 4` 上限——既然已限定是单词，
            // 更长的真词前缀同样应当进入阶梯。
            //
            // 同时剔除**降级回退候选**（文本仍含 ASCII 拼音字母）：那不是词典词，
            // 而是无汉字段可匹配时把原拼音当候选吐出。与 `has_full_coverage` /
            // `is_truncated_prefix` 的判定口径保持一致。
            let input_explainable =
                kernel::foundation::decode_policy::parse_input(self.trie, pinyin)
                    .unexplained
                    .is_empty();
            let mut word_prefixes: Vec<DpState> = prefix_map
                .values()
                .filter(|s| {
                    s.word_count == 1
                        && !s.text.chars().any(|c| c.is_ascii_alphabetic())
                        && !(input_explainable
                            && s.has_correction_edge
                            && s.joined_pinyin.len() == s.consumed_end
                            && self.has_legal_pinyin_tail(&pinyin[s.consumed_end..]))
                })
                .cloned()
                .collect();
            Self::filter_rare_long_prefixes(
                &mut word_prefixes,
                &top_full.text,
                self.bigram.is_some(),
            );
            // 阶梯排序主键 = **覆盖音节数**降序（最长音节 → … → 最短音节）。
            //
            // 不用字节跨度（`consumed_end`）作主键：字节跨度 ≠ 音节跨度
            // （`zhuang`=6B/1 音节，`daan`=4B/2 音节），按字节排会把"拼写更长但
            // 音节更少"的词排到前面，还会让"音节更多但字节更少"的词倒挂。
            // 次键 = 归一化得分降序：同一音节跨度上现在可以有多个真词竞争
            // （如 `jiangsu` 处的 `江苏` / `讲述`），该次键是**可达**的。
            // 三键 = 字节跨度降序，仅用于给完全同分的条目固定顺序（确定性）。
            word_prefixes.sort_by(|a, b| {
                b.syllable_count
                    .cmp(&a.syllable_count)
                    .then_with(|| {
                        adjusted(b)
                            .partial_cmp(&adjusted(a))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| b.consumed_end.cmp(&a.consumed_end))
            });
            // 每档只留 Top-N（已排序，`retain` 保留每档最高分的前 N 个）。
            let mut per_tier: HashMap<usize, usize> = HashMap::new();
            word_prefixes.retain(|w| {
                let seen = per_tier.entry(w.syllable_count).or_insert(0);
                *seen += 1;
                *seen <= quota.per_tier
            });

            // 3. 按阶梯注入全部单词前缀（不设人为条数上限，由 max_results 兜底）
            for w in &word_prefixes {
                if prefix_candidates.len() >= max_results {
                    break;
                }
                if seen_texts.insert(w.text.clone()) {
                    let score = adjusted(w);
                    prefix_candidates.push(w.to_sentence(
                        score,
                        self.config.length_norm_alpha,
                        self.weights.word_boundary_penalty,
                        self.weights.unigram_bonus,
                        self.channel_costs.max_obs_nll,
                    ));
                }
            }

            // 3b. 前缀锚定：`同步 + guolvdelujing` 这种前缀词已在
            // 阶梯里、但完整路径被其他分词压掉的场景，单独解码剩余输入。
            // 只取一条多音节前缀、最多两条尾路径，避免拖慢长句。
            if self.allow_prefix_anchor
                && top_full.consumed_end == pinyin.len()
                && top_full.word_count > 1
                // 只在槽 0 的首词本身是 3+ 字词时启用：此时槽 0 的
                // 长词前缀会压掉其它合法分词（`通不过 / 同步`）。
                // `老板 + ...`、`唉 + ...` 已有前缀轴/槽 0 路径，不重复生成。
                && top_full.head_chars >= 3
            {
                if let Some(prefix) = prefix_candidates.iter().find(|p| {
                    p.word_count == 1
                        && p.syllable_count >= 2
                        && p.consumed_end > 0
                        && p.consumed_end < pinyin.len()
                        && p.text.chars().count() >= 2
                        && !top_full.text.starts_with(&p.text)
                }) {
                    let suffix = &pinyin[prefix.consumed_end..];
                    if !suffix.is_empty() {
                        let tails = if let Some(start_col) = boundaries
                            .iter()
                            .position(|&b| b == prefix.consumed_end)
                            .filter(|&col| col < effective_end)
                        {
                            self.decode_anchored_tail(
                                pinyin,
                                lattice_candidates,
                                start_col,
                                prefix.consumed_end,
                                effective_end,
                                2,
                            )
                        } else {
                            let sub = self.prefix_subdecoder();
                            sub.decode(suffix, 3).into_iter().take(2).collect()
                        };
                        for tail in tails {
                            if tail.consumed_end != suffix.len()
                                || tail.text.is_empty()
                                || tail.text.chars().any(|c| c.is_ascii_alphabetic())
                            {
                                continue;
                            }
                            let combined = Self::splice_prefix_tail(prefix, &tail, pinyin.len());
                            if combined.text != top_full.text
                                && seen_texts.insert(combined.text.clone())
                            {
                                reserved_prefix_sentences.push(combined);
                                break;
                            }
                        }
                    }
                }
            }
            if top_full.consumed_end == pinyin.len() && top_full.word_count > 1 {
                axis_tags = Self::sentence_axis_tags(
                    &top_full,
                    &replacements,
                    last_is_swap,
                    axis_replace_at,
                    &reserved_prefix_sentences,
                );
                near_tie_sentences =
                    Self::near_tie_full_sentences(&results, &top_full, &content_sigs);
                for alt in Self::same_tail_head_alternatives(&results, &top_full, &content_sigs) {
                    if !near_tie_sentences.iter().any(|r| r.text == alt.text) {
                        near_tie_sentences.push(alt);
                    }
                }
            }

            // 4. 收集首音节高频单字候选（如 shi -> 是、时、事、使、式、十、史、诗、市、师...；shan -> 山、善、扇...）
            // 遍历所有中间列，提取所有从 0 开始的完整单字（word_count == 1 && num_chars == 1）
            //
            // **边缘叹词音节不得展开单字档**：简拼/混输下首字母本身就是合法音节
            // （`n` → 嗯/㕶/𠮾），照常展开会让用户输入 `nhao` 时先看到一串方言生僻字，
            // 而真正的全长整词「你好」被压到后面。按音节判定剔除。
            let mut all_syl_states: Vec<&DpState> = Vec::new();
            for col in 1..effective_end {
                if let Some(states) = best.get(col) {
                    for s in states {
                        if s.word_count == 1
                            && s.num_chars == 1
                            && s.tail_complete
                            && !s.text.is_empty()
                            && !is_marginal_syllable(s.joined_pinyin.as_bytes())
                        {
                            all_syl_states.push(s);
                        }
                    }
                }
            }

            // 确定主音节跨度（与 top_full 首字一致的跨度优先，如 shanzhen -> 优先 shan 4 字节而非 sha 3 字节）。
            // 取 **最长** 匹配跨度：纠错/模糊可能在短前缀上挂上同字（爱@1 与 爱@2），
            // 若用 find 先遇到短跨度，会把 B3 整档落到 `a` 而非 `ai`。
            let greedy_first_len = {
                let cuts = kernel::foundation::syllables::split_syllables(self.trie, pinyin);
                cuts.first().map(|s| s.len()).unwrap_or(0)
            };
            let matched_max = all_syl_states
                .iter()
                .filter(|s| top_full.text.starts_with(&s.text) && !s.has_correction_edge)
                .map(|s| s.consumed_end)
                .max()
                .unwrap_or(0);
            let primary_syl_len = if greedy_first_len > 0
                && all_syl_states.iter().any(|s| {
                    s.consumed_end == greedy_first_len
                        && top_full.text.starts_with(&s.text)
                        && !s.has_correction_edge
                }) {
                greedy_first_len
            } else if matched_max > 0 {
                matched_max
            } else {
                greedy_first_len
            };

            all_syl_states.sort_by(|a, b| {
                let a_matches_top = top_full.text.starts_with(&a.text);
                let b_matches_top = top_full.text.starts_with(&b.text);
                b_matches_top
                    .cmp(&a_matches_top)
                    .then_with(|| {
                        let a_is_primary = a.consumed_end == primary_syl_len;
                        let b_is_primary = b.consumed_end == primary_syl_len;
                        b_is_primary.cmp(&a_is_primary)
                    })
                    .then_with(|| {
                        adjusted(b)
                            .partial_cmp(&adjusted(a))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });

            let mut first_syl_chars: Vec<SentenceResult> = Vec::new();
            let mut seen_syl_texts: HashSet<String> = HashSet::new();
            // 边缘叹词音节不得展开单字档（`nhao` → 嗯… 压掉「你好」）。
            let primary_is_marginal = primary_syl_len > 0
                && primary_syl_len <= pinyin.len()
                && is_marginal_syllable(&pinyin.as_bytes()[..primary_syl_len]);
            let primary_key = if primary_syl_len > 0 && primary_syl_len <= pinyin.len() {
                &pinyin[..primary_syl_len]
            } else {
                ""
            };
            // P5-0：歧义左端的所有 Atomic 切分都保留完整单字块。
            // `fangan` → `fang|an`（主）与 `fan|gan`；主切分排在最前，其余按
            // 出现顺序补后，full-coverage 仍整体在前。
            let mut atomic_leads: Vec<&str> =
                kernel::foundation::decode_policy::leading_atomic_syllables(self.trie, pinyin)
                    .into_iter()
                    .filter(|s| !is_marginal_syllable(s.as_bytes()))
                    .collect();
            let full_atomic_leads = !primary_is_marginal && !atomic_leads.is_empty();
            if full_atomic_leads {
                // 主切分优先；其余保持 `leading_atomic_syllables` 的升序。
                atomic_leads.sort_by_key(|s| usize::from(*s != primary_key));
            }
            let first_syl_cap = if full_atomic_leads {
                kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT
                    .saturating_mul(atomic_leads.len())
            } else {
                quota.first_syl
            };

            if full_atomic_leads {
                for lead in atomic_leads {
                    let lead_len = lead.len();
                    // 先保留该切分的束内首字（DP 分/fuzzy/transition）。
                    for s in &all_syl_states {
                        if first_syl_chars.len() >= first_syl_cap {
                            break;
                        }
                        if s.consumed_end == lead_len && seen_syl_texts.insert(s.text.clone()) {
                            let score = adjusted(s);
                            first_syl_chars.push(s.to_sentence(
                                score,
                                self.config.length_norm_alpha,
                                self.weights.word_boundary_penalty,
                                self.weights.unigram_bonus,
                                self.channel_costs.max_obs_nll,
                            ));
                        }
                    }

                    let mut push_entry = |entry: DictEntry, consumed_end: usize| {
                        if first_syl_chars.len() >= first_syl_cap {
                            return;
                        }
                        if entry.text.chars().count() != 1
                            || !seen_syl_texts.insert(entry.text.clone())
                        {
                            return;
                        }
                        let is_user = entry.provenance.is_user();
                        let reading = whole_input_reading(&entry, consumed_end, pinyin.len());
                        let score =
                            self.exact_homophone_char_score(is_user, entry.frequency, &entry.text);
                        let source = if is_user {
                            entry.provenance.source()
                        } else {
                            CandidateSource::Viterbi
                        };
                        first_syl_chars.push(SentenceResult {
                            contains_recent_word: self.is_recent_word(&entry.text),
                            text: entry.text,
                            words: Vec::new(),
                            score,
                            consumed_end,
                            syllable_ends: Vec::new(),
                            head_end: consumed_end,
                            head_chars: 1,
                            word_count: 1,
                            has_multi_char_word: false,
                            max_han: 1,
                            all_transitions_seen: true,
                            min_seen_bigram_ln: f64::INFINITY,
                            singles_confident: false,
                            reading,
                            has_fuzzy_edge: false,
                            has_exact_edge: true,
                            has_correction_edge: false,
                            has_prediction_edge: false,
                            contains_user_word: is_user,
                            syllable_count: 1,
                            source,
                            sentence_axis: SentenceAxis::default(),
                            score_vector: ScoreVector {
                                base_lm: score as f32,
                                channel_cost: 0.0,
                                memory: 0.0,
                                neural: 0.0,
                                fusion: score as f32,
                                confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                            },
                        });
                    };

                    // 再补该切分的静态完整块：保证所有单字可达，最后一页能翻到末字。
                    let enumeration = self.dict.enumerate_exact_block(lead);
                    if enumeration.limit_exceeded {
                        tracing::warn!(
                            pinyin = lead,
                            raw = enumeration.raw_block_count,
                            limit = kernel::foundation::decode_policy::SINGLE_SYLLABLE_ENUM_LIMIT,
                            "leading atomic block exceeds enum limit; degrading to exact top-N"
                        );
                        for entry in self.query_layered_exact(lead, first_syl_cap) {
                            push_entry(entry, lead_len);
                        }
                    } else if enumeration.complete {
                        for hot in enumeration.candidates {
                            push_entry(DictEntry::from(hot), lead_len);
                        }
                    }
                    // 用户单字是该档补充：静态块之后追加，不抢静态顺序/首位。
                    if let Some(delta) = self.delta {
                        for entry in delta.query_exact(lead, self.dict.entry_count()) {
                            push_entry(entry, lead_len);
                        }
                    }
                }
            } else {
                for s in all_syl_states {
                    if first_syl_chars.len() >= first_syl_cap {
                        break;
                    }
                    if s.consumed_end == primary_syl_len && seen_syl_texts.insert(s.text.clone()) {
                        let score = adjusted(s);
                        first_syl_chars.push(s.to_sentence(
                            score,
                            self.config.length_norm_alpha,
                            self.weights.word_boundary_penalty,
                            self.weights.unigram_bonus,
                            self.channel_costs.max_obs_nll,
                        ));
                    }
                }
                // 非 Atomic 主音节：有界补充，避免拖垮 16ms 交互窗。
                if primary_syl_len > 0 && primary_syl_len <= pinyin.len() && !primary_is_marginal {
                    let need = first_syl_cap.saturating_sub(first_syl_chars.len()).min(64);
                    if need > 0 {
                        let exact_entries =
                            self.query_layered_exact(&pinyin[..primary_syl_len], need);
                        for entry in exact_entries {
                            if first_syl_chars.len() >= first_syl_cap {
                                break;
                            }
                            if entry.text.chars().count() == 1
                                && seen_syl_texts.insert(entry.text.clone())
                            {
                                let reading =
                                    whole_input_reading(&entry, primary_syl_len, pinyin.len());
                                let score = self.exact_homophone_char_score(
                                    entry.provenance.is_user(),
                                    entry.frequency,
                                    &entry.text,
                                );
                                first_syl_chars.push(SentenceResult {
                                    contains_recent_word: self.is_recent_word(&entry.text),
                                    text: entry.text,
                                    words: Vec::new(),
                                    score,
                                    consumed_end: primary_syl_len,
                                    syllable_ends: Vec::new(),
                                    head_end: primary_syl_len,
                                    head_chars: 1,
                                    word_count: 1,
                                    has_multi_char_word: false,
                                    max_han: 1,
                                    all_transitions_seen: true,
                                    min_seen_bigram_ln: f64::INFINITY,
                                    singles_confident: false,
                                    reading,
                                    has_fuzzy_edge: false,
                                    has_exact_edge: true,
                                    has_correction_edge: false,
                                    has_prediction_edge: false,
                                    contains_user_word: entry.provenance.is_user(),
                                    syllable_count: 1,
                                    source: CandidateSource::Viterbi,
                                    sentence_axis: SentenceAxis::default(),
                                    score_vector: ScoreVector {
                                        base_lm: score as f32,
                                        channel_cost: 0.0,
                                        memory: 0.0,
                                        neural: 0.0,
                                        fusion: score as f32,
                                        confidence: 1.0 / (1.0 + (-(score as f32)).exp()),
                                    },
                                });
                            }
                        }
                    }
                }
            }
            first_syl_chars.truncate(first_syl_cap);

            // 整词查询：槽 0 自己就是盖住整段的词典词。顺序是整词、前缀词、首字。
            // 给前缀和首字留出名额，避免同音词把阶梯顶出窗口。
            let homophone_query = top_full.word_count == 1
                && top_full.text.chars().count() >= 2
                && !top_full.text.chars().any(|c| c.is_ascii_alphabetic());
            if homophone_query {
                let prefix_n = prefix_candidates
                    .iter()
                    .filter(|p| {
                        p.consumed_end > 0
                            && p.consumed_end < pinyin.len()
                            && p.text.chars().count() >= 2
                    })
                    .count();
                let char_floor = if first_syl_chars.is_empty() {
                    0
                } else if full_atomic_leads {
                    // 完整首字池已含 ENUM，但本窗装配必须先留满长同音整词
                    // （yongxing→永兴、shishi→事实），再填左端首字；不得把
                    // word_cap 收成 1。
                    let word_floor = FULL_HOMOPHONE_CAP.min(max_results.saturating_sub(1)).max(1);
                    first_syl_chars
                        .len()
                        .min(max_results.saturating_sub(word_floor))
                } else {
                    quota
                        .first_syl
                        .min(first_syl_chars.len())
                        .min(max_results / 2)
                };
                let word_cap = max_results
                    .saturating_sub(prefix_n)
                    .saturating_sub(char_floor)
                    .max(1)
                    .min(FULL_HOMOPHONE_CAP);
                let mut hybrid: Vec<SentenceResult> = Vec::with_capacity(max_results);
                let mut seen_final: HashSet<String> = HashSet::new();
                for r in results.iter() {
                    if hybrid.len() >= word_cap {
                        break;
                    }
                    if r.consumed_end == pinyin.len()
                        && r.word_count == 1
                        && r.text.chars().count() >= 2
                        && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                        && seen_final.insert(r.text.clone())
                    {
                        hybrid.push(r.clone());
                    }
                }
                for p in prefix_candidates {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if p.consumed_end > 0
                        && p.consumed_end < pinyin.len()
                        && p.text.chars().count() >= 2
                        && seen_final.insert(p.text.clone())
                    {
                        hybrid.push(p);
                    }
                }
                for c in first_syl_chars {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if c.consumed_end > 0
                        && c.consumed_end < pinyin.len()
                        && c.text.chars().count() == 1
                        && seen_final.insert(c.text.clone())
                    {
                        hybrid.push(c);
                    }
                }
                results = hybrid;
            } else if !prefix_candidates.is_empty() || !first_syl_chars.is_empty() {
                // 长句：槽 0 是拼接句，其后仍是真词阶梯和首字。
                let mut hybrid: Vec<SentenceResult> = Vec::with_capacity(max_results);
                let mut seen_final: HashSet<String> = HashSet::new();

                // B1：一条全长汉字路径。整词或一条拼接句都可以，空格提交这一条。
                if top_full.consumed_end == pinyin.len()
                    && !top_full.text.is_empty()
                    && !top_full.text.chars().any(|c| c.is_ascii_alphabetic())
                {
                    hybrid.push(top_full.clone());
                    seen_final.insert(hybrid[0].text.clone());
                }
                for alt in &near_tie_sentences {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(alt.text.clone()) {
                        hybrid.push(alt.clone());
                    }
                }
                for p in &reserved_prefix_sentences {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(p.text.clone()) {
                        hybrid.push(p.clone());
                    }
                }
                if let Some(alt) = replacements.last_word.clone() {
                    if hybrid.len() < max_results && seen_final.insert(alt.text.clone()) {
                        hybrid.push(alt);
                    }
                }
                // 精确三词组合作为同屏替代：只占 B1 之后的同屏名额，
                // 不改 top_full/Space；由 4M/Stage C 继续判断质量。
                for alt in &composed_sentences {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(alt.text.clone()) {
                        hybrid.push(alt.clone());
                    }
                }
                for alt in &replacements.cross {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(alt.text.clone()) {
                        hybrid.push(alt.clone());
                    }
                }
                for alt in &replacements.first_char {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(alt.text.clone()) {
                        hybrid.push(alt.clone());
                    }
                }

                // B1b：同码全长整词，精确词和模糊词按同一条分数序取，不为模糊词留席。
                let mut alts = 0usize;
                for r in results.iter() {
                    if hybrid.len() >= max_results || alts >= quota.full_alts {
                        break;
                    }
                    if r.consumed_end == pinyin.len()
                        && r.word_count == 1
                        && r.text.chars().count() >= 2
                        && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                        && seen_final.insert(r.text.clone())
                    {
                        hybrid.push(r.clone());
                        alts += 1;
                    }
                }

                // B1c：保留一个长句末音节模糊备选。DP 只允许“完整汉字前缀 +
                // terminal fuzzy”，因此这里不会重新放出短词的模糊组合噪声。
                if hybrid.len() < max_results {
                    if let Some(r) = results.iter().find(|r| {
                        r.consumed_end == pinyin.len()
                            && r.word_count > 1
                            && r.has_fuzzy_edge
                            && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                            && !seen_final.contains(&r.text)
                    }) {
                        seen_final.insert(r.text.clone());
                        hybrid.push(r.clone());
                    }
                }

                // B1d：槽 0 是残键补全的多词全长句时，保留同一未闭合尾音节的其它补全。
                //
                // 这些不是 FR-5 要禁止的任意拼接长尾，而是同一个残键（`s`）的不同
                // 音节解释（完善 / 完事 / 万岁 / 晚上 …）。用户少打了 `ui`，需要能在
                // 面板里选到「万岁」，不能只留分数最高的一条。条数沿用句尾补全窗口。
                //
                // 只收**与槽 0 同一前缀词序列**的补全：排除「打团/结完」这类换了
                // 前段切分的整句；换词整句仍由 `replacements.last_word` 至多留一条。
                if top_full.has_prediction_edge {
                    let top_prediction_prefix = content_sigs
                        .get(&top_full.text)
                        .and_then(|sig| sig.rsplit_once('\0').map(|(head, _)| head.to_string()));
                    let mut preds = 0usize;
                    for r in results.iter() {
                        if hybrid.len() >= max_results || preds >= TAIL_COMPLETION_WORDS_PER_SPAN {
                            break;
                        }
                        if r.consumed_end == pinyin.len()
                            && r.word_count > 1
                            && r.has_prediction_edge
                            && !r.text.chars().any(|c| c.is_ascii_alphabetic())
                            && top_prediction_prefix.as_deref().is_none_or(|head| {
                                content_sigs
                                    .get(&r.text)
                                    .and_then(|sig| sig.rsplit_once('\0').map(|(h, _)| h))
                                    .is_some_and(|h| h == head)
                            })
                            && seen_final.insert(r.text.clone())
                        {
                            hybrid.push(r.clone());
                            preds += 1;
                        }
                    }
                }

                if !prefix_candidates.is_empty() {
                    // B2：真词阶梯（`consumed_end < 全长 ∧ word_count == 1`）
                    for p in prefix_candidates {
                        if hybrid.len() >= max_results {
                            break;
                        }
                        if seen_final.insert(p.text.clone()) {
                            hybrid.push(p);
                        }
                    }
                }
                // B3：首字档（含生僻字，供翻页；`max_results` 兜底）
                for c in first_syl_chars {
                    if hybrid.len() >= max_results {
                        break;
                    }
                    if seen_final.insert(c.text.clone()) {
                        hybrid.push(c);
                    }
                }

                results = hybrid;
            }
        }
        if let Some(user) = reserved_user_sentence {
            let shown = results.iter().any(|r| r.text == user.text)
                || results.first().is_some_and(|r| r.contains_user_word);
            if !shown {
                let pos = usize::from(!results.is_empty());
                results.insert(pos, user);
            }
        }
        if let Some(recent) = reserved_recent_sentence {
            let shown = results.iter().any(|r| r.text == recent.text)
                || results.first().is_some_and(|r| r.contains_recent_word);
            if !shown {
                let pos = if results.get(1).is_some_and(|r| r.contains_user_word) {
                    2
                } else {
                    usize::from(!results.is_empty())
                };
                results.insert(pos.min(results.len()), recent);
            }
        }
        // 精确三/四词组合候选不依赖 hybrid/safety-net 的“只留 top_full”规则；
        // 在安全网前放到槽 0 之后，确保 4M 能看到并按质量决定是否覆盖。
        for alt in &composed_sentences {
            if !results.iter().any(|r| r.text == alt.text) {
                let pos = usize::from(!results.is_empty());
                results.insert(pos.min(results.len()), alt.clone());
            }
        }
        // 安全网：全长拼接句保留槽 0，换词的那一条备选，至多一个末音节模糊备选，
        // 至多一条含用户词的整句，以及至多一条含刚提交词的整句。
        // 只换同音字的句子和更后面的普通拼接句仍丢掉。
        //
        // 例外：槽 0 是残键预测补全时，同一未闭合尾音节的其它全长预测句
        // （完善 / 完事 / 万岁 …）是补全备选，不是普通拼接长尾，按补全窗口保留。
        let alt_text = replacements.last_word.as_ref().map(|r| r.text.clone());
        let first_char_texts: HashSet<String> = replacements
            .first_char
            .iter()
            .chain(&replacements.cross)
            .chain(&reserved_prefix_sentences)
            .map(|r| r.text.clone())
            .collect();
        let top_is_prediction = results
            .first()
            .is_some_and(|r| r.has_prediction_edge && r.word_count > 1);
        let mut index = 0usize;
        let mut kept_fuzzy_full = false;
        let mut kept_user_full = false;
        let mut kept_recent_full = false;
        let mut kept_alt_full = false;
        let mut kept_prediction_full = 0usize;
        let composed_texts: HashSet<String> =
            composed_sentences.iter().map(|r| r.text.clone()).collect();
        let near_tie_texts: HashSet<String> =
            near_tie_sentences.iter().map(|r| r.text.clone()).collect();
        if !axis_tags.is_empty() {
            for r in results.iter_mut() {
                if r.consumed_end == pinyin.len() && r.word_count > 1 {
                    if let Some(axis) = axis_tags.get(&r.text) {
                        r.sentence_axis = *axis;
                    }
                }
            }
        }
        // fallback / beam 整句也必须带 full_sentence 标签，否则会绕过 4M
        // 扫描。未标注的候选（旧载荷/真正独立的 beam 行）保留 family_key = 0，
        // 但 policy 不允许它们当参照去删 StableSlot。
        for r in results.iter_mut() {
            if r.consumed_end == pinyin.len() && r.word_count > 1 {
                r.sentence_axis.full_sentence = true;
            }
        }
        results.retain_mut(|r| {
            let at = index;
            index += 1;
            if r.consumed_end == pinyin.len() && r.word_count > 1 {
                if at == 0 {
                    kept_fuzzy_full = r.has_fuzzy_edge;
                    kept_user_full = r.contains_user_word;
                    kept_recent_full = r.contains_recent_word;
                    kept_prediction_full = usize::from(r.has_prediction_edge);
                    true
                } else if alt_text.as_deref() == Some(r.text.as_str()) && !kept_alt_full {
                    kept_alt_full = true;
                    true
                } else if first_char_texts.contains(&r.text)
                    || composed_texts.contains(&r.text)
                    || near_tie_texts.contains(&r.text)
                {
                    true
                } else if top_is_prediction
                    && r.has_prediction_edge
                    && kept_prediction_full < TAIL_COMPLETION_WORDS_PER_SPAN
                {
                    kept_prediction_full += 1;
                    true
                } else if r.has_fuzzy_edge && !kept_fuzzy_full {
                    kept_fuzzy_full = true;
                    kept_user_full |= r.contains_user_word;
                    kept_recent_full |= r.contains_recent_word;
                    true
                } else if r.contains_user_word && !kept_user_full {
                    kept_user_full = true;
                    kept_recent_full |= r.contains_recent_word;
                    r.sentence_axis.protected = true;
                    true
                } else if r.contains_recent_word && !kept_recent_full {
                    kept_recent_full = true;
                    r.sentence_axis.protected = true;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
        let mut user_prefix_seen: HashSet<String> =
            results.iter().map(|r| r.text.clone()).collect();
        self.inject_user_word_prefixes(pinyin, boundaries, &mut results, &mut user_prefix_seen);
        for alt in &composed_sentences {
            if !results.iter().any(|r| r.text == alt.text) {
                let pos = usize::from(!results.is_empty());
                results.insert(pos.min(results.len()), alt.clone());
            }
        }
        for alt in &near_tie_sentences {
            if !results.iter().any(|r| r.text == alt.text) {
                let pos = usize::from(!results.is_empty());
                results.insert(pos.min(results.len()), alt.clone());
            }
        }
        // 简拼/混输与全拼桶序对齐：全长整词 → 音节阶梯 → 首声母/首音节全量单字。
        if jianpin_input {
            self.assemble_jianpin_ladder_and_chars(
                pinyin,
                hard_cuts,
                best,
                effective_end,
                &mut results,
                max_results,
            );
        }
        results
    }
}

impl<'a> ViterbiDecoder<'a> {
    pub(super) fn rank_stage_c(&self, pinyin: &str, results: &mut [SentenceResult]) {
        use kernel::foundation::decode_policy::{
            atomic_exact_key, coverage_rank_key, is_truncated_prefix,
        };
        let n = pinyin.len();
        let atomic = is_atomic_syllable(self.trie, pinyin);
        // 结构档主键 + 层内软分（language − channel）。Exact 锚点是硬约束：
        // 同档最佳 Exact 占档首；**不**把全部 Exact 排在全部 Fuzzy 之前。
        let beam_top = results
            .iter()
            .map(|r| r.score)
            .fold(f64::NEG_INFINITY, f64::max);
        let beam_has_truncated = results
            .iter()
            .any(|r| is_truncated_prefix(r.consumed_end, n, &r.text));
        // Recompute ConfidentSingles with path evidence (and refresh if missing).
        for r in results.iter_mut() {
            r.singles_confident = kernel::foundation::decode_policy::confident_singles(
                &r.text,
                r.word_count,
                r.has_multi_char_word,
                r.all_transitions_seen,
                if r.min_seen_bigram_ln.is_finite() {
                    r.min_seen_bigram_ln
                } else {
                    f64::INFINITY
                },
            );
        }
        let is_exact_match = |r: &SentenceResult| {
            r.word_count > 0
                && !r.has_fuzzy_edge
                && !matches!(
                    r.source,
                    CandidateSource::Correction | CandidateSource::Jianpin
                )
        };
        let key = |r: &SentenceResult| {
            (
                atomic_exact_key(atomic, r.word_count, r.max_han.max(r.text.chars().count())),
                coverage_rank_key(
                    r.consumed_end,
                    n,
                    &r.text,
                    r.word_count,
                    r.has_multi_char_word,
                    r.singles_confident,
                    r.score,
                    beam_top,
                    beam_has_truncated,
                ),
                // 同覆盖档内**整词优先于多词拼接**（工业级公理：整词匹配 >
                // 前缀/拼接匹配）。`word_count == 1` ⇒ 一次词典命中。
                // 仅在档位相同时生效（元组字典序），故不影响跨档排序。
                u8::from(r.word_count != 1),
            )
        };
        results.sort_by(|a, b| {
            key(a).cmp(&key(b)).then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        // Exact Anchor：同结构档最佳 Exact 固定档首（`fenxi→分析` 不被高频模糊抢槽 0）。
        // 其余候选仍按融合分交错，保留强模糊召回（`shuishi→随时`）可见性。
        // 契约实现见 [`kernel::foundation::decode_policy::promote_exact_anchor_per_tier`]。
        kernel::foundation::decode_policy::promote_exact_anchor_per_tier(
            results,
            |r| key(r),
            is_exact_match,
        );
    }

    /// 收集所有合法音节边界位置（含起始位置 0 和末尾位置 n），
    /// 并返回与边界对齐的"最少音节数"数组。
    ///
    /// 最少音节数通过前向 DP 计算：`min_syl[0] = 0`，
    /// 从每个位置沿合法音节推进 +1，单字符兜底 +1，保证全可达。
    pub(super) fn collect_boundaries(
        &self,
        input: &[u8],
        n: usize,
        hard_cuts: &[usize],
    ) -> (Vec<usize>, Vec<usize>, Vec<bool>) {
        let mut boundaries = vec![0];
        let mut pos = 0;

        while pos < n {
            let mut sorted_ends = self.trie.find_syllables(input, pos);
            sorted_ends.sort_unstable();
            sorted_ends.dedup();
            sorted_ends.retain(|&end| {
                !kernel::foundation::syllables::span_crosses_hard_cut(pos, end, hard_cuts)
            });
            if sorted_ends.is_empty() {
                // 无合法音节：当前字符单独作为一个"边界"
                pos += 1;
                boundaries.push(pos);
                continue;
            }
            // 长输入：每步只保留最短/最长音节终点，抑制边界爆炸（O(b²) 查询）。
            if n > 16 && sorted_ends.len() > 2 {
                let lo = sorted_ends[0];
                let hi = *sorted_ends.last().unwrap();
                sorted_ends = vec![lo, hi];
            }
            for end in &sorted_ends {
                if !boundaries.contains(end) {
                    boundaries.push(*end);
                }
            }
            // 移动到最近的合法边界继续
            pos = sorted_ends[0];
        }

        // 确保末尾位置 n 在边界列表中
        if !boundaries.contains(&n) {
            boundaries.push(n);
        }

        // 隔音硬切必须成为边界
        for &c in hard_cuts {
            if c > 0 && c < n && !boundaries.contains(&c) {
                boundaries.push(c);
            }
        }

        // 简拼并发：仅当起点不像全拼（找不到长度>1 的音节）时追加声母切点。
        // 「xian」等全拼若再切出单字母「x」，会触发整表 x* 扫描（百毫秒级）。
        const ABBREV_CUT_MAX_BYTES: usize = 12;
        let looks_like_full_pinyin = self
            .trie
            .find_syllables(input, 0)
            .iter()
            .any(|&e| e > 1 && !is_marginal_syllable(&input[..e]));
        if self.abbrev.is_some() && n <= ABBREV_CUT_MAX_BYTES && !looks_like_full_pinyin {
            let seeds = boundaries.clone();
            for &i in &seeds {
                if i >= n {
                    continue;
                }
                let rest = &input[i..];
                let cut = if rest.len() >= 2 {
                    match &rest[..2] {
                        b"zh" | b"ch" | b"sh" => Some(i + 2),
                        _ if rest[0].is_ascii_lowercase() => Some(i + 1),
                        _ => None,
                    }
                } else if rest.len() == 1 && rest[0].is_ascii_lowercase() {
                    Some(i + 1)
                } else {
                    None
                };
                if let Some(c) = cut {
                    if c <= n && !boundaries.contains(&c) {
                        boundaries.push(c);
                    }
                }
            }
        }

        boundaries.sort();
        boundaries.dedup();
        let regular_boundaries = boundaries.clone();
        if self
            .correction
            .is_some_and(|config| config.policy.typo_correction)
        {
            boundaries.extend(Self::reachable_syllable_boundaries(
                self.trie, input, hard_cuts,
            ));
            boundaries.sort_unstable();
            boundaries.dedup();
        }

        // 计算到达每个字节位置的最少音节数（前向 DP）
        let mut min_syl = vec![usize::MAX; n + 1];
        min_syl[0] = 0;
        for p in 0..n {
            if min_syl[p] == usize::MAX {
                continue;
            }
            let next = min_syl[p] + 1;
            for e in self.trie.find_syllables(input, p) {
                if e <= n
                    && !kernel::foundation::syllables::span_crosses_hard_cut(p, e, hard_cuts)
                    && min_syl[e] > next
                {
                    min_syl[e] = next;
                }
            }
            // 单字符兜底：保证每个位置可达（用于音节计数）
            if p + 1 <= n
                && !kernel::foundation::syllables::span_crosses_hard_cut(p, p + 1, hard_cuts)
                && min_syl[p + 1] > next
            {
                min_syl[p + 1] = next;
            }
            // Hard cut: always allow stepping to the cut boundary / past via 1-byte
            // when the cut itself is the next forced stop.
            if hard_cuts.contains(&(p + 1)) && min_syl[p + 1] > next {
                min_syl[p + 1] = next;
            }
        }

        let boundary_syl: Vec<usize> = boundaries.iter().map(|&b| min_syl[b].min(n)).collect();

        let regular = boundaries
            .iter()
            .map(|boundary| regular_boundaries.binary_search(boundary).is_ok())
            .collect();
        (boundaries, boundary_syl, regular)
    }

    /// Return every boundary reachable by exact syllable edges or unavoidable raw-byte
    /// fallback. Typo-enabled inputs use this closure so alternative syllable segmentations
    /// are available to compete with correction edges.
    pub(super) fn reachable_syllable_boundaries(
        trie: &SyllableTrie,
        input: &[u8],
        hard_cuts: &[usize],
    ) -> Vec<usize> {
        let n = input.len();
        let mut reachable = vec![false; n + 1];
        let mut pending = vec![0];
        reachable[0] = true;
        for &cut in hard_cuts {
            if cut <= n && !reachable[cut] {
                reachable[cut] = true;
                pending.push(cut);
            }
        }

        while let Some(start) = pending.pop() {
            if start >= n {
                continue;
            }
            let mut ends = trie.find_syllables(input, start);
            ends.sort_unstable();
            ends.dedup();
            ends.retain(|&end| {
                !kernel::foundation::syllables::span_crosses_hard_cut(start, end, hard_cuts)
            });
            if ends.is_empty() {
                ends.push(start + 1);
            }
            for end in ends {
                if end <= n && !reachable[end] {
                    reachable[end] = true;
                    pending.push(end);
                }
            }
        }

        reachable
            .into_iter()
            .enumerate()
            .filter_map(|(offset, is_reachable)| is_reachable.then_some(offset))
            .collect()
    }

    /// 简拼声母查询：该声母下的单字、且拼音本身是完整音节（wo/men，而非 women）。
    pub(super) fn query_abbrev_initial(&self, initial: &str, limit: usize) -> Vec<DictEntry> {
        let mut results: Vec<DictEntry> = Vec::with_capacity(limit);
        let fetch = limit.saturating_mul(4).max(limit);
        // **必须用 `query_prefix_filtered` 绕过 Hot Cache Top-32**：
        // `query_initials` 实为 `query_prefix`（拼音前缀 Top-K，受 Hot Cache 上限约束），
        // 对 `n` 这类高频声母只回 32 条，且被 `你的/内容/哪个` 等多字词占满，
        // 单字窗口里根本没有 `您`（`nin`，在所有 `n` 声母单字中频率排第 12）。
        // 后果：`n` 的简拼边产不出 `您` ⇒ 混输整词提升永远拼不出 `ninhao`
        // ⇒ `nhao`/`nh` 召不回高频整词「您好」。
        // 谓词只做"单字"预筛；音节完整性与去重仍由下方既有检查负责
        // （与 `query_abbrev_wholes` 同一模式）。
        // 走**选择类**查询（层 1）：结果按 `(prefix, SingleChar, k)` 缓存，
        // 既让窗口只含单字（不再被 `你的/内容/哪个` 占满），又免于每次全区间扫描。
        for e in self.dict.query_prefix_class(
            initial,
            fetch,
            auri_lexical::hot_cache::SelectionClass::SingleChar,
        ) {
            if e.text.chars().count() != 1 {
                continue;
            }
            let bytes = e.pinyin.as_bytes();
            if !self.trie.find_syllables(bytes, 0).contains(&bytes.len()) {
                continue;
            }
            results.push(DictEntry::from(e));
            if results.len() >= limit {
                break;
            }
        }
        if let Some(delta) = self.delta {
            // 评审五：用户词典键 = 全拼（"dun"），声母整键精确匹配结构上恒空
            // → 前缀扫描（单字过滤保留；raw 简拼锚键如 "n" 也落在扫描内）。
            for e in delta.scan_prefix(initial, fetch) {
                if e.text.chars().count() == 1 {
                    results.push(e);
                }
            }
        }
        results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
        results.truncate(limit);
        results
    }

    /// 纯简拼整词：拼音音节首字母串 == abbrev 的多字词（绕过 prefix Top-32）。
    ///
    /// **L0**：v4 initials 固化 Top-[`INITIAL_TOP_N`]（首击路径，保延迟）。
    /// 索引未覆盖的键才回退 rank 探针 / 谓词扫描。
    pub(super) fn query_abbrev_wholes(&self, abbrev: &str, limit: usize) -> Vec<DictEntry> {
        if limit == 0 || abbrev.is_empty() {
            return vec![];
        }
        let Some(prefix) = abbrev_scan_prefix(abbrev) else {
            return vec![];
        };
        let trie = self.trie;
        // v4 硬性要求：产物必须带 sidecar；initials 覆盖 2–16 字声母键，
        // 17 字以上才回退 rank 探针。
        let mut results: Vec<DictEntry> = match self.dict.query_abbrev_wholes_index(abbrev, limit) {
            Some(rows) => rows.into_iter().map(DictEntry::from).collect(),
            None => self
                .dict
                .query_prefix_filtered(prefix, limit, |py, text, _| {
                    if text.chars().count() < 2 {
                        return false;
                    }
                    kernel::foundation::syllables::split_initials_eq(trie, py, abbrev)
                })
                .into_iter()
                .map(DictEntry::from)
                .collect(),
        };
        if let Some(delta) = self.delta {
            // 评审五：改前缀扫描（全拼键 "pengyou" 在简拼 "py" 下召回）；
            // `e.pinyin == abbrev` 分支兼顾混输上屏以 raw 简拼锚（"nh"）
            // 入库的用户词——它过不了音节切分过滤，但确实是用户词。
            //
            // 用户权重投影到 u16 后常高于静态词频。若合并后按频截断到
            // `limit`，会把静态 Top-N（如 js→结束）整档挤掉。静态召回必须
            // 保留；用户词只占用额外名额，并抬高同文静态行的有效频次。
            let static_texts: HashSet<String> = results.iter().map(|e| e.text.clone()).collect();
            for e in delta.scan_prefix(prefix, limit.saturating_mul(4)) {
                if e.text.chars().count() < 2 {
                    continue;
                }
                if e.pinyin == abbrev
                    || kernel::foundation::syllables::split_initials_eq(trie, &e.pinyin, abbrev)
                {
                    if let Some(existing) = results.iter_mut().find(|r| r.text == e.text) {
                        existing.frequency = existing.frequency.max(e.frequency);
                        if e.provenance.is_user() {
                            existing.provenance = e.provenance;
                        }
                    } else {
                        results.push(e);
                    }
                }
            }
            results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
            let mut kept = Vec::with_capacity(results.len().min(limit.saturating_mul(2)));
            let mut seen = HashSet::new();
            let mut user_only = 0usize;
            for e in results {
                if !seen.insert(e.text.clone()) {
                    continue;
                }
                let from_static = static_texts.contains(&e.text);
                if !from_static {
                    if user_only >= limit {
                        continue;
                    }
                    user_only += 1;
                }
                kept.push(e);
            }
            results = kept;
        }
        results
    }

    /// **L1**：在 L0 initials Top-N 之外，用谓词过滤前缀再取一批简拼整词。
    ///
    /// 供翻页接近末屏时追加候选；不改 sidecar、不抬 `INITIAL_TOP_N`（避免 RSS）。
    /// `exclude` 为已展示文本；返回至多 `limit` 条新词（按频从高到低）。
    pub fn expand_abbrev_wholes_l1(
        &self,
        abbrev: &str,
        exclude: &HashSet<String>,
        limit: usize,
    ) -> Vec<DictEntry> {
        if limit == 0 || !self.should_seed_abbrev_wholes(abbrev) {
            return vec![];
        }
        let Some(prefix) = abbrev_scan_prefix(abbrev) else {
            return vec![];
        };
        let trie = self.trie;
        // 多取一批再扣掉 exclude：L0 的 Top-N 会落在谓词结果头部。
        let fetch = (auri_lexical::v8_segment_build::INITIAL_TOP_N + limit)
            .saturating_mul(2)
            .min(128)
            .max(limit);
        let mut results: Vec<DictEntry> = self
            .dict
            .query_prefix_filtered(prefix, fetch, |py, text, _| {
                if text.chars().count() < 2 || exclude.contains(text) {
                    return false;
                }
                kernel::foundation::syllables::split_initials_eq(trie, py, abbrev)
            })
            .into_iter()
            .map(DictEntry::from)
            .collect();
        if let Some(delta) = self.delta {
            for e in delta.scan_prefix(prefix, fetch.saturating_mul(2)) {
                if e.text.chars().count() < 2 || exclude.contains(&e.text) {
                    continue;
                }
                if e.pinyin == abbrev
                    || kernel::foundation::syllables::split_initials_eq(trie, &e.pinyin, abbrev)
                {
                    if let Some(existing) = results.iter_mut().find(|r| r.text == e.text) {
                        existing.frequency = existing.frequency.max(e.frequency);
                        if e.provenance.is_user() {
                            existing.provenance = e.provenance;
                        }
                    } else {
                        results.push(e);
                    }
                }
            }
            results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
        }
        results.truncate(limit);
        results
    }

    /// ★ 精确拼音双层查询（`query-plan.md` §6「Full Pinyin Exact」；2026-08-19）
    ///
    /// 完整音节跨度的候选检索走精确拼音（canonical pinyin == span 串）——
    /// prefix Top-K 频率窗口会被同前缀长词占满（"chen" 被 cheng* 挤出 →
    /// 陈/郴不可见，Lattice 切分退化为 che|en），稀有同音字必须精确可达。
    /// **WI-27：组合候选的整词读音回填**（仅显示层，不改解码）。
    ///
    /// 判定从"DP 路径恰好用了单条整词边"放宽为"**候选文本 + 规范化拼音恰好等于某整词行**"：
    /// 模糊输入（`zongguo` ⇒ 中+国 组合）与简拼整词因此也能显示**该词行的正确带调读音**。
    /// 兜底候选（无对应整词行）、无对应整词行的组合、形码产物仍为 `None`
    /// （§6.4 决策 A 的显示意图不变，只是发现途径不再限于单边）。
    ///
    /// 只对**终态 beam 中已浮出的候选**尝试；按 `joined_pinyin` 去重查询
    /// （每次解码常数级；DP 热路径零分配）。查询未命中一律**不回填**（fail-safe，绝不猜读音）。
    pub(super) fn backfill_reading(
        &self,
        state: &DpState,
        memo: &mut HashMap<String, Vec<DictEntry>>,
        queries_left: &mut usize,
    ) -> Option<String> {
        if state.joined_pinyin.is_empty() {
            return None;
        }
        if !memo.contains_key(state.joined_pinyin.as_str()) {
            if *queries_left == 0 {
                return None; // 预算用尽 ⇒ 不回填（fail-safe）
            }
            *queries_left -= 1;
            // 8 条足够：同一 canonical 拼音下按词频降序，整词行极少跌出窗口；
            // 被截断即视为未命中（宁可不显示，也不显示错的读音）。
            let rows = self.query_layered_exact(&state.joined_pinyin, 8);
            memo.insert(state.joined_pinyin.clone(), rows);
        }
        let rows = memo.get(state.joined_pinyin.as_str())?;
        let row = rows.iter().find(|e| {
            e.text == state.text && e.pinyin == state.joined_pinyin && !e.units.is_empty()
        })?;
        reading_of_entry(row)
    }

    /// 完整音节双层查询：静态侧只取同音块。用户词同样按整键查，并丢掉拼音长度对不上的行。
    pub(super) fn query_layered_exact(&self, pinyin: &str, max_results: usize) -> Vec<DictEntry> {
        self.query_user_then_static(pinyin, max_results, LayeredStatic::Exact)
            .0
    }

    /// 前缀双层查询：静态侧带质量位；降级时静态近似窗口不进入候选
    /// （无 sidecar 的 `zh` Top-32 与真实 Top-32 可能完全不相交）。
    pub(super) fn query_layered_prefix_quality(
        &self,
        pinyin: &str,
        max_results: usize,
    ) -> (Vec<DictEntry>, QueryQuality) {
        self.query_user_then_static(pinyin, max_results, LayeredStatic::Prefix)
    }

    pub(super) fn query_layered_prefix(&self, pinyin: &str, max_results: usize) -> Vec<DictEntry> {
        self.query_layered_prefix_quality(pinyin, max_results).0
    }

    /// 用户差分层在前，静态词典补足剩余名额，然后按词频重排并保住一条用户词。
    pub(super) fn query_user_then_static(
        &self,
        pinyin: &str,
        max_results: usize,
        static_side: LayeredStatic,
    ) -> (Vec<DictEntry>, QueryQuality) {
        let mut results = Vec::with_capacity(max_results);
        if let Some(delta) = self.delta {
            let mut rows = delta.query_exact(pinyin, self.dict.entry_count());
            if static_side == LayeredStatic::Exact {
                rows.retain(|e| e.canonical_pinyin_len as usize == pinyin.len());
            }
            results.extend(rows);
        }
        let remaining = max_results.saturating_sub(results.len());
        let mut quality = QueryQuality::Exact;
        if remaining > 0 {
            let static_rows = match static_side {
                LayeredStatic::Prefix => {
                    let (rows, q) = self.dict.query_prefix_quality(pinyin, remaining);
                    quality = q;
                    rows.into_iter().map(DictEntry::from).collect::<Vec<_>>()
                }
                LayeredStatic::Exact => self
                    .dict
                    .query_exact(pinyin, remaining)
                    .into_iter()
                    .map(DictEntry::from)
                    .collect(),
            };
            let static_rows =
                if static_side == LayeredStatic::Prefix && quality != QueryQuality::Exact {
                    // 降级窗口不能当精确前缀用；在截断前丢弃静态近似行，保留 delta 用户词。
                    static_rows
                        .into_iter()
                        .filter(|e| e.provenance.is_user())
                        .collect::<Vec<_>>()
                } else {
                    static_rows
                };
            results.extend(static_rows);
        }
        let best_user = results
            .iter()
            .filter(|e| e.provenance.is_user())
            .max_by_key(|e| e.frequency)
            .cloned();
        results.sort_by_key(|e| std::cmp::Reverse(e.frequency));
        results.truncate(max_results);
        restore_user_entry(&mut results, best_user, max_results);
        (results, quality)
    }

    /// 最近 5 条提交里有这个词。加分和束保底用同一口径。
    pub(super) fn is_recent_word(&self, word: &str) -> bool {
        self.context.iter().rev().take(5).any(|w| w == word)
    }

    /// 上下文命中奖励：若候选词在最近上屏的上下文中出现，给予加成。
    ///
    /// **仅整键命中**（边盖住全部输入）时计入路径分。中间边不得加成，否则
    /// 「北境」会改写「我申请了北京大学…」的槽 0（契约：刚提交词留在窗内、不占槽 0）。
    pub(super) fn context_bonus(&self, word: &str) -> f64 {
        if self.is_recent_word(word) {
            self.weights.ctx_bonus
        } else {
            0.0
        }
    }

    /// 中间跨度边：永不加 ctx_bonus；整键边与 [`context_bonus`] 相同。
    pub(super) fn context_bonus_for_span(
        &self,
        word: &str,
        start: usize,
        end: usize,
        input_len: usize,
    ) -> f64 {
        if start == 0 && end == input_len {
            self.context_bonus(word)
        } else {
            0.0
        }
    }

    /// 路径末段多字词的精确拼音键（`joined_pinyin` 上音节对齐的后缀）。
    pub(super) fn last_word_exact_key(
        &self,
        joined_pinyin: &str,
        last_word: &str,
    ) -> Option<String> {
        if joined_pinyin.is_empty() || last_word.chars().count() < 2 {
            return None;
        }
        let bytes = joined_pinyin.as_bytes();
        let mut reachable = vec![false; bytes.len() + 1];
        reachable[0] = true;
        for i in 0..bytes.len() {
            if !reachable[i] {
                continue;
            }
            for e in self.trie.find_syllables(bytes, i) {
                if e > i {
                    reachable[e] = true;
                }
            }
        }
        if !reachable[bytes.len()] {
            return None;
        }
        // 长后缀优先：末词通常盖住尾部若干音节。
        for start in (0..bytes.len()).rev() {
            if !reachable[start] {
                continue;
            }
            let key = &joined_pinyin[start..];
            if self
                .query_layered_exact(key, 8)
                .iter()
                .any(|e| e.text == last_word && e.pinyin == key)
            {
                return Some(key.to_string());
            }
        }
        None
    }

    /// 复用主格已构建的 `lattice_candidates`，仅对 `[start_col..=effective_end]`
    /// 跑一次窄束后缀 DP 产出口径一致的 `PrefixAnchor` 尾路径，避免每键重复建词表与
    /// 递归执行 `finalize_results`（长句可省 ~4-5ms）。
    pub(super) fn decode_anchored_tail(
        &self,
        pinyin: &str,
        lattice_candidates: &[Vec<LatticeCandidate>],
        start_col: usize,
        start_byte: usize,
        effective_end: usize,
        limit: usize,
    ) -> Vec<SentenceResult> {
        const PREFIX_ANCHOR_TAIL_BEAM: usize = 6;
        if start_col >= effective_end || effective_end >= lattice_candidates.len() || limit == 0 {
            return Vec::new();
        }
        let mut sub_best: Vec<Vec<DpState>> = vec![Vec::new(); effective_end + 1];
        let init_last_word = self.effective_prefix_word().unwrap_or("").to_string();
        sub_best[start_col].push(DpState {
            reading: None,
            raw: 0.0,
            channel_loglik: 0.0,
            text: String::new(),
            words: Vec::new(),
            last_word: init_last_word,
            content_sig: String::new(),
            word_count: 0,
            num_chars: 0,
            head_is_user: false,
            contains_user_word: false,
            contains_recent_word: false,
            has_abbrev_edge: false,
            has_prediction_edge: false,
            has_fuzzy_edge: false,
            has_exact_edge: false,
            has_correction_edge: false,
            fuzzy_steps: 0,
            joined_pinyin: String::new(),
            syllable_count: 0,
            tail_complete: true,
            consumed_end: start_byte,
            syllable_ends: Vec::new(),
            head_end: start_byte,
            head_chars: 0,
            has_multi_char_word: false,
            max_han: 0,
            all_transitions_seen: true,
            min_seen_bigram_ln: f64::INFINITY,
        });
        let tail_beam = self.config.beam_width.clamp(1, PREFIX_ANCHOR_TAIL_BEAM);
        for pos in (start_col + 1)..=effective_end {
            let col_cands = &lattice_candidates[pos];
            if !col_cands
                .iter()
                .any(|c| c.from >= start_col && !sub_best[c.from].is_empty())
            {
                continue;
            }
            sub_best[pos] = self.dp_column(col_cands, &sub_best[..pos], pinyin, tail_beam);
        }
        let adjusted = |s: &DpState| {
            let score = if self.bigram.is_some() {
                s.raw
            } else {
                s.normalized_score(
                    self.config.length_norm_alpha,
                    self.weights.word_boundary_penalty,
                    self.weights.unigram_bonus,
                    self.channel_costs.max_obs_nll,
                )
            };
            if s.tail_complete {
                score
            } else {
                score - INCOMPLETE_TAIL_PENALTY
            }
        };
        let mut ranked: Vec<(&DpState, f64)> = sub_best[effective_end]
            .iter()
            .filter(|s| {
                s.consumed_end == pinyin.len()
                    && !s.text.is_empty()
                    && !s.text.chars().any(|c| c.is_ascii_alphabetic())
            })
            .map(|s| (s, adjusted(s)))
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut out = Vec::with_capacity(limit);
        let mut seen = HashSet::new();
        for (state, score) in ranked {
            if !seen.insert(state.text.as_str()) {
                continue;
            }
            let mut sent = state.to_sentence(
                score,
                self.config.length_norm_alpha,
                self.weights.word_boundary_penalty,
                self.weights.unigram_bonus,
                self.channel_costs.max_obs_nll,
            );
            // 转回相对后缀偏移，与 `splice_prefix_tail` 契约一致。
            sent.consumed_end = sent.consumed_end.saturating_sub(start_byte);
            for end in &mut sent.syllable_ends {
                *end = end.saturating_sub(start_byte);
            }
            out.push(sent);
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// 复制当前解码器配置，用于“前缀锚定”子解码；子解码不允许再锚定。
    pub(super) fn prefix_subdecoder(&self) -> ViterbiDecoder<'a> {
        let mut sub = ViterbiDecoder::new(self.dict, self.trie);
        sub.delta = self.delta;
        sub.bigram = self.bigram;
        sub.context = self.context;
        sub.config = self.config;
        sub.replacement = self.replacement;
        sub.allow_prefix_anchor = false;
        sub.fuzzy = self.fuzzy;
        sub.correction = self.correction;
        sub.abbrev = self.abbrev;
        sub.channel_costs = self.channel_costs;
        sub.weights = self.weights;
        sub.user_size_penalty_n = self.user_size_penalty_n;
        sub
    }

    pub(super) fn splice_prefix_tail(
        prefix: &SentenceResult,
        tail: &SentenceResult,
        total_end: usize,
    ) -> SentenceResult {
        let mut combined = prefix.clone();
        combined.text = format!("{}{}", prefix.text, tail.text);
        combined.score = prefix.score + tail.score;
        combined.syllable_count = prefix.syllable_count + tail.syllable_count;
        combined.consumed_end = total_end;
        let mut ends = prefix.syllable_ends.clone();
        ends.extend(
            tail.syllable_ends
                .iter()
                .map(|end| prefix.consumed_end + end),
        );
        combined.syllable_ends = ends;
        combined.head_end = prefix.head_end;
        combined.head_chars = prefix.head_chars;
        combined.word_count = prefix.word_count + tail.word_count;
        combined.has_multi_char_word = prefix.has_multi_char_word || tail.has_multi_char_word;
        combined.max_han = prefix.max_han.max(tail.max_han);
        combined.all_transitions_seen = prefix.all_transitions_seen && tail.all_transitions_seen;
        combined.min_seen_bigram_ln = prefix.min_seen_bigram_ln.min(tail.min_seen_bigram_ln);
        combined.reading = None;
        combined.contains_user_word = prefix.contains_user_word || tail.contains_user_word;
        combined.contains_recent_word = prefix.contains_recent_word || tail.contains_recent_word;
        if !prefix.words.is_empty() || !tail.words.is_empty() {
            combined.words = prefix.words.clone();
            combined.words.extend(tail.words.clone());
        }
        combined
    }

    /// 两词整句里，词频接近、且共用同一个至少两字的末词。
    ///
    /// `juxingtiyuguan` 的「举行 / 巨型 + 体育馆」、`yibujiagou` 的
    /// 「一步 / 异步 + 架构」词频只差一截，阶梯原先只留一条不同切分。
    /// 这些头词要一起留下，同步 4M 才能按末词接在谁后面来选。
    fn same_tail_head_alternatives(
        results: &[SentenceResult],
        top: &SentenceResult,
        content_sigs: &HashMap<String, String>,
    ) -> Vec<SentenceResult> {
        const MARGIN: f64 = 0.12;
        const CAP: usize = 4;
        let Some(top_sig) = content_sigs.get(&top.text) else {
            return Vec::new();
        };
        let mut parts = top_sig.split('\0');
        let (Some(head), Some(tail)) = (parts.next(), parts.next()) else {
            return Vec::new();
        };
        if parts.next().is_some() || head.chars().count() < 2 || tail.chars().count() < 2 {
            return Vec::new();
        }
        let floor = top.score - MARGIN;
        let mut picked = Vec::new();
        for r in results {
            if r.consumed_end != top.consumed_end
                || r.word_count != 2
                || r.text == top.text
                || r.score < floor
                || r.has_fuzzy_edge
                || r.has_correction_edge
                || r.has_prediction_edge
                || r.text.chars().any(|c| c.is_ascii_alphabetic())
            {
                continue;
            }
            let Some(sig) = content_sigs.get(&r.text) else {
                continue;
            };
            let mut alt_parts = sig.split('\0');
            let (Some(alt_head), Some(alt_tail)) = (alt_parts.next(), alt_parts.next()) else {
                continue;
            };
            if alt_parts.next().is_some() || alt_tail != tail || alt_head == head {
                continue;
            }
            if picked
                .iter()
                .any(|kept: &SentenceResult| kept.text == r.text)
            {
                continue;
            }
            picked.push(r.clone());
        }
        picked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.text.cmp(&b.text))
        });
        picked.truncate(CAP);
        for (i, alt) in picked.iter_mut().enumerate() {
            let axis_char = top
                .text
                .chars()
                .zip(alt.text.chars())
                .position(|(a, b)| a != b)
                .and_then(|at| u16::try_from(at).ok());
            alt.sentence_axis = SentenceAxis {
                replacement: ReplacementKind::DifferentSegmentation,
                axis_char,
                family_key: 2100 + i as u32,
                last_key: 0,
                protected: false,
                full_sentence: true,
            };
        }
        picked
    }

    /// 槽 0 近分、且含至少两个 ≥3 字词的另一条整句。
    ///
    /// 三词精确补召到不了 `李阿姨 | 和 | 刘阿姨 | 她们 | 在 | 跳舞` 这种更长的
    /// 句子。词法分只落后约 0.4 的切分若被阶梯丢掉，同步 4M 就看不到
    /// 「李阿姨和刘阿姨她们在跳舞」。同一多字词签名里的他/她/它变体一起留下，
    /// 由 4M 决定首选。没有两个长词的普通长句不额外放行。
    fn near_tie_full_sentences(
        results: &[SentenceResult],
        top: &SentenceResult,
        content_sigs: &HashMap<String, String>,
    ) -> Vec<SentenceResult> {
        const MARGIN: f64 = 0.55;
        const GROUP_EPS: f64 = 0.15;
        const CAP: usize = 4;
        let Some(top_sig) = content_sigs.get(&top.text) else {
            return Vec::new();
        };
        let top_fold = fold_ta_pronoun(top_sig);
        let floor = top.score - MARGIN;
        struct Group {
            folded: String,
            long_words: usize,
            best: f64,
            members: Vec<SentenceResult>,
        }
        let mut groups: Vec<Group> = Vec::new();
        for r in results {
            if r.consumed_end != top.consumed_end
                || r.word_count <= 1
                || r.text == top.text
                || r.has_fuzzy_edge
                || r.has_correction_edge
                || r.has_prediction_edge
                || r.text.chars().any(|c| c.is_ascii_alphabetic())
                || r.score < floor
            {
                continue;
            }
            let Some(sig) = content_sigs.get(&r.text) else {
                continue;
            };
            if sig.is_empty() {
                continue;
            }
            let folded = fold_ta_pronoun(sig);
            if folded == top_fold {
                continue;
            }
            let long_words = sig.split('\0').filter(|w| w.chars().count() >= 3).count();
            if let Some(group) = groups.iter_mut().find(|g| g.folded == folded) {
                if r.score > group.best {
                    group.best = r.score;
                }
                if !group.members.iter().any(|m| m.text == r.text) {
                    group.members.push(r.clone());
                }
            } else {
                groups.push(Group {
                    folded,
                    long_words,
                    best: r.score,
                    members: vec![r.clone()],
                });
            }
        }
        let best_long = groups.iter().map(|g| g.long_words).max().unwrap_or(0);
        if best_long < 2 {
            return Vec::new();
        }
        let tier_best = groups
            .iter()
            .filter(|g| g.long_words == best_long)
            .map(|g| g.best)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut picked: Vec<SentenceResult> = groups
            .into_iter()
            .filter(|g| g.long_words == best_long && g.best + GROUP_EPS >= tier_best)
            .flat_map(|g| g.members.into_iter())
            .filter(|r| r.score + MARGIN >= top.score)
            .collect();
        picked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.text.cmp(&b.text))
        });
        let mut seen = HashSet::new();
        picked.retain(|r| seen.insert(r.text.clone()));
        picked.truncate(CAP);
        if let Some(best) = picked.first().cloned() {
            for variant in ta_pronoun_variants(&best.text) {
                if variant == top.text || picked.iter().any(|r| r.text == variant) {
                    continue;
                }
                let mut alt = best.clone();
                alt.text = variant;
                alt.score -= 1e-3;
                alt.sentence_axis = SentenceAxis::default();
                picked.push(alt);
            }
        }
        // 预算不够时只打分稳定族和最靠前的一条替代。把「她们」放在这组最前，
        // 截断时被打到的才是 4M 在 ta 上通常更喜欢的那条。
        picked.sort_by(|a, b| {
            let rank = |text: &str| u8::from(!text.contains('她'));
            rank(&a.text)
                .cmp(&rank(&b.text))
                .then_with(|| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.text.cmp(&b.text))
        });
        for (i, alt) in picked.iter_mut().enumerate() {
            if alt.sentence_axis.family_key != 0 {
                alt.sentence_axis.full_sentence = true;
                continue;
            }
            let axis_char = top
                .text
                .chars()
                .zip(alt.text.chars())
                .position(|(a, b)| a != b)
                .and_then(|at| u16::try_from(at).ok());
            alt.sentence_axis = SentenceAxis {
                replacement: ReplacementKind::DifferentSegmentation,
                axis_char,
                family_key: 2000 + i as u32,
                last_key: 0,
                protected: false,
                full_sentence: true,
            };
        }
        picked
    }

    /// 给生成器产物打 Family/Row 标签。
    ///
    /// Family = 首字轴锚点上的同一个字（槽 0 的字为 1）；Row = 末词行
    /// （槽 0 的末词为 0，同码换词为 1）。回落分支的末词变体是另一种切分，
    /// 不归族；它派生的双替换也不归族。前缀锚定句各自成族。
    pub(super) fn sentence_axis_tags(
        top: &SentenceResult,
        replacements: &FullSentenceReplacements,
        last_is_swap: bool,
        replace_at: Option<usize>,
        prefix_sentences: &[SentenceResult],
    ) -> HashMap<String, SentenceAxis> {
        let char_at = |text: &str| {
            replace_at
                .and_then(|at| text.get(at..))
                .and_then(|rest| rest.chars().next())
        };
        let axis_char = replace_at
            .and_then(|at| top.text.get(..at))
            .and_then(|head| u16::try_from(head.chars().count()).ok());
        let mut families: Vec<Option<char>> = vec![char_at(&top.text)];
        let mut family_of = |c: Option<char>| -> u32 {
            let index = match families.iter().position(|f| c.is_some() && *f == c) {
                Some(index) => index,
                None => {
                    families.push(c);
                    families.len() - 1
                }
            };
            index as u32 + 1
        };
        let mut tags = HashMap::new();
        tags.insert(
            top.text.clone(),
            SentenceAxis {
                axis_char,
                family_key: 1,
                ..SentenceAxis::default()
            },
        );
        if let Some(last) = &replacements.last_word {
            if last_is_swap {
                tags.insert(
                    last.text.clone(),
                    SentenceAxis {
                        replacement: ReplacementKind::LastWord,
                        axis_char,
                        family_key: 1,
                        last_key: 1,
                        ..SentenceAxis::default()
                    },
                );
            } else {
                // Fallback：另一种切分，不是末词同码替换。给它自己的
                // Family 和明确类型，避免被当成「未标注独立候选」去和
                // StableSlot 比较（那会用最小的 stable_margin 删槽 0）。
                let seg_axis_char = top
                    .text
                    .chars()
                    .zip(last.text.chars())
                    .position(|(a, b)| a != b)
                    .and_then(|at| u16::try_from(at).ok());
                tags.insert(
                    last.text.clone(),
                    SentenceAxis {
                        replacement: ReplacementKind::DifferentSegmentation,
                        axis_char: seg_axis_char,
                        family_key: family_of(None),
                        ..SentenceAxis::default()
                    },
                );
            }
        }
        for alt in &replacements.first_char {
            let family_key = family_of(char_at(&alt.text));
            tags.entry(alt.text.clone()).or_insert(SentenceAxis {
                replacement: ReplacementKind::FirstChar,
                axis_char,
                family_key,
                ..SentenceAxis::default()
            });
        }
        for cross in &replacements.cross {
            let (family_key, last_key) = if last_is_swap {
                (family_of(char_at(&cross.text)), 1)
            } else {
                // Even the fallback's cross rows must carry a non-zero
                // Family; 0 is reserved for truly untyped candidates.
                (family_of(char_at(&cross.text)), 0)
            };
            tags.entry(cross.text.clone()).or_insert(SentenceAxis {
                replacement: ReplacementKind::Cross,
                axis_char,
                family_key,
                last_key,
                ..SentenceAxis::default()
            });
        }
        for prefix in prefix_sentences {
            let family_key = family_of(None);
            tags.entry(prefix.text.clone()).or_insert(SentenceAxis {
                replacement: ReplacementKind::PrefixAnchor,
                family_key,
                ..SentenceAxis::default()
            });
        }
        tags
    }

    /// 统一全句替换生成器：首字轴 × 末词轴。
    pub(super) fn build_full_sentence_replacements(
        &self,
        base: &SentenceResult,
        last: Option<SentenceResult>,
        first_key: &str,
        replace_at: usize,
        cap: usize,
    ) -> FullSentenceReplacements {
        let first_char = if self.replacement.first_char {
            self.synthesize_first_char_alts(base, first_key, replace_at, cap)
        } else {
            Vec::new()
        };
        let cross = if self.replacement.cross {
            last.as_ref()
                .map(|alt| self.synthesize_first_char_alts(alt, first_key, replace_at, cap))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        FullSentenceReplacements {
            last_word: self.replacement.last_word.then_some(last).flatten(),
            first_char,
            cross,
        }
    }

    /// 槽 0 首词为单字时，生成同码首字替代整句（束外通道）。
    ///
    /// `aihuabing` 的终态束可能只有 `唉滑冰`；`爱滑冰` 与它同切分、只差首字，
    /// 不能因为首字词频略低就被 Beam 完全丢掉。这里最多保留 `cap` 条，
    /// 排序沿用词库频率；`唉` 自身跳过。
    pub(super) fn synthesize_first_char_alts(
        &self,
        top: &SentenceResult,
        first_key: &str,
        replace_at: usize,
        cap: usize,
    ) -> Vec<SentenceResult> {
        if top.word_count <= 1 || first_key.is_empty() || replace_at > top.text.len() {
            return Vec::new();
        }
        let Some(rest) = top.text.get(replace_at..) else {
            return Vec::new();
        };
        let Some(top_char) = rest.chars().next() else {
            return Vec::new();
        };
        let suffix = &rest[top_char.len_utf8()..];
        if suffix.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for e in self.query_layered_exact(first_key, 16) {
            if e.text.chars().count() != 1
                || e.text == top_char.to_string()
                || e.text.chars().any(|c| c.is_ascii_alphabetic())
            {
                continue;
            }
            let mut alt = top.clone();
            alt.text = format!("{}{}{}", &top.text[..replace_at], e.text, suffix);
            if self.config.true_alternative_score {
                if let Some(model) = self.bigram {
                    let mut words = top.words.clone();
                    if let Some(first) = words.first_mut() {
                        *first = e.text.clone();
                        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                        let channel = top.score_vector.channel_cost as f64;
                        if let Some(score) = crate::base_scorer_shadow::score_words(
                            model,
                            self.weights,
                            &refs,
                            channel,
                        ) {
                            alt.words = words;
                            alt.score = score.rank_ln;
                            alt.score_vector.base_lm = score.base_ln as f32;
                            alt.score_vector.channel_cost = score.channel_cost as f32;
                            alt.score_vector.fusion = score.rank_ln as f32;
                            alt.score_vector.confidence =
                                (1.0 / (1.0 + (-score.rank_ln).exp())) as f32;
                            alt.reading = None;
                            alt.contains_user_word =
                                top.contains_user_word || e.provenance.is_user();
                            out.push(alt);
                            if out.len() >= cap.max(1) {
                                break;
                            }
                            continue;
                        }
                    }
                }
            }
            // Legacy path: 略低于槽 0；同批替代保持词库频率序，不抢 StableSlot。
            alt.score = top.score - 1e-3;
            alt.reading = None;
            alt.contains_user_word = top.contains_user_word || e.provenance.is_user();
            out.push(alt);
            if out.len() >= cap.max(1) {
                break;
            }
        }
        out
    }

    /// P2-A shadow: recompute first-char alternatives with the same BaseScorer
    /// shape as the path (unigram + bigram + channel + calibration). No
    /// production ranking is changed. Requires `capture_words` on the decode
    /// config; otherwise the path word sequence is unavailable and no shadow
    /// alternatives are produced.
    pub fn shadow_first_char_alternatives(
        &self,
        top: &SentenceResult,
        first_key: &str,
        replace_at: usize,
        cap: usize,
    ) -> Vec<crate::base_scorer_shadow::ShadowAlternativeScore> {
        let Some(model) = self.bigram else {
            return Vec::new();
        };
        if top.words.is_empty() {
            return Vec::new();
        }
        let Some(top_char) = top.text.chars().next() else {
            return Vec::new();
        };
        self.synthesize_first_char_alts(top, first_key, replace_at, cap)
            .into_iter()
            .filter_map(|alt| {
                let replacement = alt.text.get(replace_at..)?.chars().next()?.to_string();
                if replacement == top_char.to_string() {
                    return None;
                }
                let mut words = top.words.clone();
                *words.first_mut()? = replacement;
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let channel = alt.score_vector.channel_cost as f64;
                let score =
                    crate::base_scorer_shadow::score_words(model, self.weights, &refs, channel)?;
                Some(crate::base_scorer_shadow::ShadowAlternativeScore {
                    text: alt.text,
                    words,
                    legacy_score: alt.score,
                    score,
                })
            })
            .collect()
    }

    /// 槽 0 末段多字词的同码替换整句（束内没有时合成，供 FR-1 换词席）。
    pub(super) fn synthesize_last_word_alt(
        &self,
        top: &SentenceResult,
        top_sig: &str,
        terminal: &[DpState],
    ) -> Option<(SentenceResult, String)> {
        if top_sig.is_empty() || top.word_count <= 1 {
            return None;
        }
        let top_state = terminal.iter().find(|s| s.text == top.text)?;
        let last = top_state.last_word.as_str();
        if last.chars().count() < 2 || !top.text.ends_with(last) {
            return None;
        }
        let key = self.last_word_exact_key(&top_state.joined_pinyin, last)?;
        let prefix = top.text.strip_suffix(last)?;
        if prefix.is_empty() {
            return None;
        }
        for e in self.query_layered_exact(&key, 16) {
            if e.pinyin != key || e.text == last || e.text.chars().count() < 2 {
                continue;
            }
            if e.text.chars().any(|c| c.is_ascii_alphabetic()) {
                continue;
            }
            let alt_text = format!("{prefix}{}", e.text);
            if alt_text == top.text {
                continue;
            }
            let alt_sig = replace_content_sig_last(top_sig, &e.text);
            if alt_sig == top_sig {
                continue;
            }
            let mut alt = top.clone();
            alt.text = alt_text;
            if !top_state.has_fuzzy_edge
                && !top_state.has_abbrev_edge
                && !top_state.has_correction_edge
                && top_state.joined_pinyin.len() == top.consumed_end
                && key.len() <= top.consumed_end
            {
                let word_start = top.consumed_end - key.len();
                if word_start == 0 || top.syllable_ends.contains(&word_start) {
                    alt.syllable_ends.retain(|&end| end <= word_start);
                    push_entry_span_syllable_ends(
                        &mut alt.syllable_ends,
                        word_start,
                        top.consumed_end,
                        &e.units,
                        e.text.chars().count(),
                        &top_state.joined_pinyin,
                    );
                }
            }
            // 略低于槽 0，装配仍靠 reserved 席位而不是分数抢槽。
            alt.score = top.score - 1e-3;
            alt.reading = None;
            alt.contains_user_word = top.contains_user_word || e.provenance.is_user();
            alt.contains_recent_word = top.contains_recent_word || self.is_recent_word(&e.text);
            return Some((alt, alt_sig));
        }
        None
    }

    /// 首音节精确单字的档内分，与束内那条精确边经 `adjusted` 之后的分同一量纲。
    ///
    /// 没有计数模型时，束内单字是 `λ·ln(freq/corpus) + 上下文奖励 + unigram_bonus`。
    /// 有模型时，起点边就是该字的一元（或上文到该字的二元）对数概率，不再加 bonus。
    /// 束外补回必须走这一份，不能另写裸 `ln(freq)`。
    pub(super) fn exact_homophone_char_score(
        &self,
        is_user: bool,
        frequency: u16,
        text: &str,
    ) -> f64 {
        if let Some(model) = self.bigram {
            let ln = match self.effective_prefix_word().filter(|w| !w.is_empty()) {
                Some(prev) => model.ln_prob(prev, text),
                None => model.ln_unigram(text),
            };
            return self.apply_user_size_penalty(is_user, ln);
        }
        self.lexical_ln(is_user, frequency) + self.context_bonus(text) + self.weights.unigram_bonus
    }

    /// 模型已加载时，整词和束内路径用同一份对数概率。
    pub(super) fn whole_word_model_ln(&self, word: &str) -> Option<f64> {
        let model = self.bigram?;
        Some(
            match self.effective_prefix_word().filter(|w| !w.is_empty()) {
                Some(prev) => model.ln_prob(prev, word),
                None => model.ln_unigram(word),
            },
        )
    }

    /// 上文到 `word` 的二元组项，与 DP `transition` 同一口径（含未见回退）。
    ///
    /// 束后补回的整词若只留一元分，就会和已经付过回退分的束内精确词
    /// 处在两个尺度上。上文「开始」之后，`shishi` 的精确同音词落到 -19，
    /// 没付回退分的模糊整词仍在 -1，于是精确词被整页挤到后面。
    pub(super) fn prefix_collocation_ln(&self, word: &str) -> f64 {
        let Some(prev) = self.effective_prefix_word().filter(|w| !w.is_empty()) else {
            return 0.0;
        };
        let Some(model) = self.bigram else {
            return 0.0;
        };
        let (ln, _) = collocation_ln(model, prev, word);
        self.weights.bigram * ln
    }

    /// 过滤前缀阶梯中的离轨冷僻长词（3+ 音节）。
    ///
    /// 阶梯排序主键是 `syllable_count` 降序，若某 3+ 音节档仅命中一条极低频专名或冷僻组合
    /// （如 `gegetamenhuilaile` 里的 `各各他` freq=441），会独占该档并直接排在高频 2 音节
    /// 真词（`各个`/`哥哥`）之前。此处仅剔除**同时满足**以下条件的离轨长前缀：
    /// 1. `syllable_count >= 3`（2 音节真词永不剔除）；
    /// 2. 非用户词、非最近词、且不是 `top_full` 的字面前缀（`刘阿姨`/`今天天气`/`江苏省` 等豁免）；
    /// 3. 存在更短（`>= 2` 音节）精确真词，且其语言先验高出超过对应尺度的阈值：
    ///    - 加载计数 Bigram 时 `language_raw` 为真实 `ln P(w)`，阈值 `4.0`（约 55× 频次落差）；
    ///    - 纯词库模式下 `language_raw` 为 `λ_freq·ln(u16_freq/N)`（`u16_freq` 已对数压缩），
    ///      阈值 `0.30`（约 `u16_freq` 1.65× 落差，与语料规模和 `log-fit` 缩放系数无关）。
    pub(super) fn filter_rare_long_prefixes(
        word_prefixes: &mut Vec<DpState>,
        top_full_text: &str,
        has_bigram: bool,
    ) {
        const RARE_LONG_PREFIX_GAP_BIGRAM: f64 = 4.0;
        const RARE_LONG_PREFIX_GAP_LEXICON: f64 = 0.30;
        const MAX_TRACKED_SYL: usize = 16;

        let max_gap = if has_bigram {
            RARE_LONG_PREFIX_GAP_BIGRAM
        } else {
            RARE_LONG_PREFIX_GAP_LEXICON
        };

        let mut best_exact_by_syl = [f64::NEG_INFINITY; MAX_TRACKED_SYL];
        let mut has_exact = false;
        for s in word_prefixes.iter() {
            if s.syllable_count >= 2
                && s.syllable_count < MAX_TRACKED_SYL
                && !s.has_fuzzy_edge
                && !s.has_correction_edge
            {
                let lang = s.language_raw();
                if lang > best_exact_by_syl[s.syllable_count] {
                    best_exact_by_syl[s.syllable_count] = lang;
                    has_exact = true;
                }
            }
        }
        if !has_exact {
            return;
        }
        let mut shorter_max = [f64::NEG_INFINITY; MAX_TRACKED_SYL];
        let mut running = f64::NEG_INFINITY;
        for k in 2..MAX_TRACKED_SYL {
            shorter_max[k] = running;
            if best_exact_by_syl[k] > running {
                running = best_exact_by_syl[k];
            }
        }
        word_prefixes.retain(|w| {
            if w.syllable_count < 3
                || w.contains_user_word
                || w.contains_recent_word
                || top_full_text.starts_with(&w.text)
            {
                return true;
            }
            let best_shorter = if w.syllable_count < MAX_TRACKED_SYL {
                shorter_max[w.syllable_count]
            } else {
                running
            };
            if !best_shorter.is_finite() {
                return true;
            }
            best_shorter - w.language_raw() <= max_gap
        });
    }

    /// ★ 2026-08-19：span 串是否可被**完整音节切分**覆盖（无残键）——
    ///   "chen"/"nihao"/"che"✓；"n"/"ch"✗。
    ///   贪心最长作快路径；失配不等于不可切分（评审一.2："xiani" 贪心取
    ///   xian 后剩 'i' 判死，但 xia|ni 合法），回退到音节覆盖 DP 保底。
    pub(super) fn is_complete_parse(&self, s: &str) -> bool {
        if s.is_empty() {
            return true;
        }
        let bytes = s.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let ends = self.trie.find_syllables(bytes, pos);
            match ends.last() {
                Some(&e) if e > pos => pos = e,
                _ => break,
            }
        }
        if pos == bytes.len() {
            return true;
        }
        // 完备判定：任一全音节覆盖存在即为真（与 Stage C complete_parse_counts 同源）
        !complete_parse_counts(self.trie, s).is_empty()
    }
}
