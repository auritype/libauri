//! DecodeService 契约实现（G0-Rev1 §4.7 依赖倒置；Phase C 2026-08-18）
//!
//! 实现 `kernel::protocol::stage::DecodeService`——Scheduler（kernel/runtime）
//! 经此契约驱动 L2+L3 解码管线，无需依赖本 crate 具体类型。
//! 持有：`DictHandle` / `DeltaLayer` / `UserDictStore`（L3 lexical）+
//! `SyllableTrie` / `FuzzyMatcher`（F0 common）+ `BigramModel`（本 crate）。
//!
//! 铁律：不依赖 auri-input（L2 平级不互依）——Stage A 分段经协议
//! `SegmentedPinyin` 输入（`InputService::segment` 产出）。
//! 逻辑来源：自 `crates/scheduler` 下沉（run_sync_stages「Trie」分支 /
//! query_char_candidates / estimate_syllables / 用户词典四项），行为不变。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use auri_lexical::dict_handle::DictHandle;
#[cfg(test)]
use auri_lexical::userdict::UserDictStore;
use kernel::foundation::candidate::{Candidate, CandidateSource, MatchQuality};
use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};
use kernel::protocol::certificate::{
    G182Decision, G182MeasurementGate, G182Metrics, G182Thresholds,
};
use kernel::protocol::config::CoreConfig;
use kernel::protocol::mode::{InputScheme, TableId};
use kernel::protocol::query::{CorrectionPolicy, QueryAutomaton, TraversalKind};
use kernel::protocol::stage::{
    DecodeRequest, DecodeService, PersonalSuggestion, PhoneticOps, PrefixCompletion,
    PrefixCompletionSource,
};
use tracing::{info, warn};

#[cfg(test)]
use crate::user_dict_runtime::finish_user_dict_reload;
use crate::user_dict_runtime::UserDictRuntime;

use crate::delta::DeltaLayer;
use crate::lattice::{
    AbbrevDecodeConfig, AppendAttempt, CacheValidityIdentity, CorrectionDecodeConfig, DecodeConfig,
    EditCache, FuzzyDecodeConfig, ReplacementPolicy, ScoreWeights, ViterbiDecoder,
};
use crate::ngram::BigramModel;

/// 由引擎配置构建音节级模糊匹配器（随配置热更新重建）
fn build_fuzzy_matcher(cfg: &CoreConfig) -> FuzzyMatcher {
    if !cfg.fuzzy_enabled {
        return FuzzyMatcher::new(&[]);
    }
    let pairs: Vec<_> = cfg
        .fuzzy_pairs
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    FuzzyMatcher::new(&pairs)
}

/// L2+L3 解码管线引擎（`DecodeService` 契约实现）
pub struct DecodeEngine {
    /// 拼音静态词库（AURILEX 段 mmap）。FullPinyin / Abbreviation / Shuangpin 共用；
    /// 其它方案无静态词库。
    dict: RwLock<Option<Arc<DictHandle>>>,
    /// 用户词典（拼音分区）。差分层与持久化都在这里。
    userdict: UserDictRuntime,
    /// 汉语音节 Trie（一次性构建，只读）
    trie: SyllableTrie,
    /// 模糊音匹配器（音节级变体表；随配置热更新重建）
    fuzzy: RwLock<FuzzyMatcher>,
    /// 内存二元（默认 None；单元测试可注入 `from_counts`）。槽 0 无模型时走词频加信道。
    bigram: RwLock<Option<BigramModel>>,
    /// 诊断：最近一次 decode 的 path words（text → words）；capture_words=false 时为空。
    last_path_words: RwLock<HashMap<String, Vec<String>>>,
    /// 已加载的音位信道代价矩阵（路径, 矩阵）。空表示用 CoreConfig 内建标定。
    channel_cost: RwLock<Option<(String, crate::channel::PhoneticCostMatrix)>>,
    /// A12：上一轮全量/增量解码缓存
    edit_cache: Arc<RwLock<Option<EditCache>>>,
    /// EditCache 写回 revision（CacheWriteGuard；非 decoder semantic input）
    cache_revision: AtomicU64,
    /// A12 G18.2：五元实测门（默认 KeepObserving → 全量路径，零行为差异）
    g182_gate: RwLock<G182MeasurementGate>,
    /// 当前输入方案（由 `decode()` 按 `DecodeRequest.scheme` 更新；`query_char` /
    /// `entry_count` 等无 scheme 入参的接口据此选择对应词典槽位）。
    active_scheme: RwLock<InputScheme>,
    /// 最近一次 decode 的 CandidateScope（Decoder 任务语义）。
    last_scope: RwLock<kernel::foundation::decode_policy::CandidateScope>,
    /// 最近一次 Atomic 枚举完备性。
    last_completeness: RwLock<kernel::foundation::decode_policy::EnumerationCompleteness>,
}

impl Default for DecodeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeEngine {
    pub fn new() -> Self {
        let edit_cache = Arc::new(RwLock::new(None));
        Self {
            dict: RwLock::new(None),
            userdict: UserDictRuntime::new(Some(Arc::clone(&edit_cache))),
            trie: build_syllable_trie(),
            fuzzy: RwLock::new(build_fuzzy_matcher(&CoreConfig::default())),
            bigram: RwLock::new(None),
            last_path_words: RwLock::new(HashMap::new()),
            channel_cost: RwLock::new(None),
            edit_cache,
            cache_revision: AtomicU64::new(1),
            g182_gate: RwLock::new(G182MeasurementGate::new(G182Thresholds::default())),
            active_scheme: RwLock::new(InputScheme::FullPinyin),
            last_scope: RwLock::new(kernel::foundation::decode_policy::CandidateScope::Phrase),
            last_completeness: RwLock::new(
                kernel::foundation::decode_policy::EnumerationCompleteness::NotApplicable,
            ),
        }
    }

    /// 获取 `scheme` 对应的词典句柄（拼音族共用拼音词库；其它方案无静态词库）。
    pub fn resolve_dict(&self, scheme: InputScheme) -> Option<Arc<DictHandle>> {
        match scheme {
            InputScheme::FullPinyin | InputScheme::Abbreviation | InputScheme::Shuangpin => {
                self.dict.read().unwrap().clone()
            }
            InputScheme::Table(_) => None,
        }
    }

    /// 注入内存词库（仅测试：词频下限/音节边界等需要可控数据）。
    #[cfg(test)]
    pub(crate) fn install_dict_for_test(&self, dict: Arc<DictHandle>) {
        *self.dict.write().unwrap() = Some(dict);
        self.invalidate_edit_cache();
    }

    pub fn invalidate_edit_cache(&self) {
        *self.edit_cache.write().unwrap() = None;
    }

    /// 路径为空时卸下矩阵（回退 CoreConfig 标定）。路径未变则保持已加载内容。
    pub fn sync_channel_cost(&self, cfg: &CoreConfig) {
        if cfg.channel_cost_path.is_empty() {
            let loaded = self.channel_cost.read().unwrap().is_some();
            if loaded {
                *self.channel_cost.write().unwrap() = None;
                self.invalidate_edit_cache();
            }
            return;
        }
        let path = cfg.channel_cost_path.clone();
        {
            let slot = self.channel_cost.read().unwrap();
            if slot.as_ref().is_some_and(|(loaded, _)| loaded == &path) {
                return;
            }
        }
        match crate::channel::PhoneticCostMatrix::load(&path) {
            Ok(matrix) => {
                info!(
                    "信道代价矩阵已加载: {path} soft_i={:.3} soft_f={:.3} hard={:.3} T={:.3}",
                    matrix.soft_initial_nll,
                    matrix.soft_final_nll,
                    matrix.hard_step_nll,
                    matrix.temperature
                );
                *self.channel_cost.write().unwrap() = Some((path, matrix));
                self.invalidate_edit_cache();
            }
            Err(e) => {
                warn!("信道代价矩阵 {path} 未加载，回退内建标定: {e}");
                *self.channel_cost.write().unwrap() = None;
                self.invalidate_edit_cache();
            }
        }
    }

    /// 已加载文件优先；否则按 `fuzzy_penalty` / `channel_*_nll` 标定（兼容回退）。
    /// `max_obs_penalty > 0` 时覆盖矩阵钳制上限。
    pub fn resolve_channel_costs(&self, cfg: &CoreConfig) -> crate::channel::PhoneticCostMatrix {
        self.sync_channel_cost(cfg);
        let mut matrix = if let Some((_, matrix)) = self.channel_cost.read().unwrap().as_ref() {
            *matrix
        } else {
            crate::channel::PhoneticCostMatrix::from_config(
                cfg.fuzzy_penalty,
                cfg.channel_soft_initial_nll,
                cfg.channel_soft_final_nll,
                cfg.channel_hard_step_nll,
            )
        };
        if cfg.max_obs_penalty > 0.0 {
            matrix.max_obs_nll = cfg.max_obs_penalty;
        }
        matrix
    }
}

impl DecodeEngine {
    /// 当前拼音词库的**词法世代**（段身份；诊断 / 缓存失效观察）。
    pub fn lexicon_generation(&self) -> u64 {
        self.resolve_dict(InputScheme::FullPinyin)
            .map(|d| d.base_generation())
            .unwrap_or(0)
    }

    /// 精确拼音可达性探针（诊断 / 测试）。
    ///
    /// 与 [`PhoneticOps::query_char`] 不同：不限定单字（多字词可达性）。
    pub fn query_exact_texts(&self, pinyin: &str) -> Vec<String> {
        self.resolve_dict(InputScheme::FullPinyin)
            .map(|d| {
                d.query_exact(pinyin, 32)
                    .into_iter()
                    .map(|e| e.text)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 诊断：最近一次 decode 的 text → 路径词序列。capture_words=false 时为空。
    pub fn path_words(&self) -> HashMap<String, Vec<String>> {
        self.last_path_words.read().unwrap().clone()
    }
}

impl DecodeEngine {
    pub fn load_dict(&self, path: &str) -> Result<(), String> {
        let dict = DictHandle::open(path).map_err(|e| e.to_string())?;
        info!(
            "AURILEX lexicon loaded: {} entries ({path})",
            dict.entry_count()
        );
        *self.dict.write().unwrap() = Some(dict);
        self.invalidate_edit_cache();
        Ok(())
    }

    pub fn load_lexicons(&self, root: &str) -> Result<(), String> {
        let root = std::path::Path::new(root);
        if !root.is_dir() {
            return Err(format!("lexicon_root 不是目录: {}", root.display()));
        }
        let pinyin = root.join("pinyin");
        if !auri_lexical::is_release_root(&pinyin) {
            return Err(format!(
                "未找到拼音词库发布（{}/manifest.json）",
                pinyin.display()
            ));
        }
        let dict = DictHandle::open(&pinyin)
            .map_err(|e| format!("拼音词库加载失败 ({}): {e}", pinyin.display()))?;
        info!(
            "lexicon pinyin loaded: {} entries ({})",
            dict.entry_count(),
            dict.lexicon().path().unwrap_or(&pinyin).display()
        );
        *self.dict.write().unwrap() = Some(dict);
        self.invalidate_edit_cache();
        Ok(())
    }

    pub fn entry_count(&self) -> usize {
        self.resolve_dict(*self.active_scheme.read().unwrap())
            .map(|d| d.entry_count())
            .unwrap_or(0)
    }

    pub fn query_char(&self, syl: &str) -> Vec<Candidate> {
        let scheme = *self.active_scheme.read().unwrap();
        self.resolve_dict(scheme)
            .map(|d| {
                // 逐字 / 首音节选取：Atomic 音节走完整枚举（永不 WM/512 帽）。
                // 相位只要单字；多字词条留给整键 Atomic 主窗。
                let enumeration = d.enumerate_exact_block(syl);
                let mut entries: Vec<_> = if enumeration.complete && !enumeration.limit_exceeded {
                    enumeration
                        .candidates
                        .into_iter()
                        .filter(|e| e.text.chars().count() == 1)
                        .collect()
                } else {
                    Vec::new()
                };
                if entries.is_empty() {
                    entries = d
                        .query_initials(syl, 64)
                        .into_iter()
                        .filter(|e| e.text.chars().count() == 1)
                        .collect();
                }
                entries
                    .into_iter()
                    .map(|e| Candidate::new(e.text, e.freq as f32, CandidateSource::Jianpin, 1))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn expand_abbrev_wholes(
        &self,
        abbrev: &str,
        exclude: &[String],
        limit: usize,
    ) -> Vec<Candidate> {
        if limit == 0 || abbrev.is_empty() {
            return Vec::new();
        }
        let scheme = *self.active_scheme.read().unwrap();
        let Some(dict) = self.resolve_dict(scheme) else {
            return Vec::new();
        };
        let delta_guard = self.userdict.delta().read().unwrap();
        let decoder = ViterbiDecoder::new(dict.as_ref(), &self.trie).with_delta(&*delta_guard);
        let exclude_set: std::collections::HashSet<String> = exclude.iter().cloned().collect();
        let consumed = abbrev.len();
        decoder
            .expand_abbrev_wholes_l1(abbrev, &exclude_set, limit)
            .into_iter()
            .map(|e| {
                Candidate::new(
                    e.text,
                    e.frequency as f32,
                    CandidateSource::Jianpin,
                    abbrev.len().max(1),
                )
                .with_word_count(1)
                .with_consumed_end(consumed)
                .with_multi_char_word(true)
            })
            .collect()
    }

    pub fn query_pinyin_prefix_completions(
        &self,
        prefix: &str,
        n: usize,
        exclude: &[String],
        personal: &[PersonalSuggestion],
        context: &[String],
    ) -> Vec<PrefixCompletion> {
        /// Side-car visit soft-cap; never raises main-path FILTERED_SCAN_ROW_BUDGET.
        const PREFIX_COMPLETION_SCAN_CAP: usize = 1024;
        /// Max extra pinyin bytes beyond typed prefix (noise control).
        const MAX_CODE_EXTENSION: usize = 12;
        /// Max Han characters in a completion surface.
        const MAX_TEXT_CHARS: usize = 8;

        if n == 0 {
            return Vec::new();
        }
        // 先校验/归一（撇号只用于边界，不进词库码）。
        let mut normalized = String::with_capacity(prefix.len());
        for b in prefix.bytes() {
            if b == b'\'' {
                continue;
            }
            if !b.is_ascii_lowercase() {
                return Vec::new();
            }
            normalized.push(b as char);
        }
        if normalized.is_empty() {
            return Vec::new();
        }
        // 用户显式撇号是音节边界：**必须**用它切音节，不能先删撇号再贪心重切
        // （`xi'an` 会退化成 `xian` 单音节，`zhonggu` 会误配 `zhong|guo`）。
        let typed = self.split_syllables(prefix);
        if typed.len() < 2 {
            return Vec::new();
        }
        let scheme = *self.active_scheme.read().unwrap();
        let Some(dict) = self.resolve_dict(scheme) else {
            return Vec::new();
        };
        let exclude_set: std::collections::HashSet<&str> =
            exclude.iter().map(|s| s.as_str()).collect();
        let prefix_len = normalized.len();
        let mut out: Vec<PrefixCompletion> = Vec::with_capacity(n);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // 个人层 1：输入历史（调用方已按近期使用/次数降序，原序保留）。
        for (rank, hint) in personal.iter().enumerate() {
            let code = normalize_prefix_code(&hint.key);
            if code.is_empty() {
                continue;
            }
            let syl = self.split_syllables(&hint.key);
            if syl.is_empty() || !syllable_prefix_extension_split(&syl, &typed) {
                continue;
            }
            if push_prefix_completion(
                &mut out,
                &mut seen,
                &exclude_set,
                hint.surface.clone(),
                code,
                PREFIX_TIER_HISTORY - rank as f32,
                PrefixCompletionSource::History,
                n,
                MAX_TEXT_CHARS,
            ) {
                return out;
            }
        }

        // 个人层 2：用户词典（同权重降序；键 = 用户造词时的完整拼音）。
        for (key, text, weight) in
            self.user_words_prefix(&normalized, PREFIX_COMPLETION_PERSONAL_FETCH)
        {
            let code = normalize_prefix_code(&key);
            if code.is_empty() {
                continue;
            }
            let syl = self.split_syllables(&key);
            if syl.is_empty() || !syllable_prefix_extension_split(&syl, &typed) {
                continue;
            }
            if push_prefix_completion(
                &mut out,
                &mut seen,
                &exclude_set,
                text,
                code,
                // 权重上夹：个人层 2 永远不得越过个人层 1（层间距 1 000 000）。
                PREFIX_TIER_USER_DICT + weight.min(PREFIX_TIER_GAP as u32 - 1) as f32,
                PrefixCompletionSource::UserDict,
                n,
                MAX_TEXT_CHARS,
            ) {
                return out;
            }
        }

        // 静态层：词频下限 + 词库行真实切分（units）的音节边界 + 上文搭配加权。
        //
        // 取回条数放宽到 `n` 的若干倍：搭配加权只能把**已取回的**行向上浮，
        // 若仍只取回 `n` 行，上文加权就等于无效（尾部候选根本没机会进池）。
        // 放宽只增加物理取行，不缩短 `query_prefix_filtered_capped` 的 WM 秩预算。
        let static_fetch = n.saturating_mul(PREFIX_STATIC_FETCH_FACTOR).max(n);
        let rows = dict.query_prefix_filtered_capped(
            &normalized,
            static_fetch,
            PREFIX_COMPLETION_SCAN_CAP,
            |py, text, units| {
                if py.len() <= prefix_len || !py.starts_with(&normalized) {
                    return false;
                }
                if py.len() - prefix_len > MAX_CODE_EXTENSION {
                    return false;
                }
                if text.chars().count() > MAX_TEXT_CHARS {
                    return false;
                }
                if exclude_set.contains(text) {
                    return false;
                }
                syllable_prefix_extension(py, units, &typed)
            },
        );
        let successors = {
            let guard = self.bigram.read().unwrap();
            prefix_context_successors(guard.as_ref(), context)
        };
        let mut static_items: Vec<(String, String, f32)> = Vec::with_capacity(rows.len());
        for row in rows {
            if row.freq < PREFIX_COMPLETION_MIN_FREQ {
                continue;
            }
            // 搭配命中只提高本行在**静态层内**的名次：加权值大于任何 u16 词频、
            // 小于层间距，因此永远爬不到个人层之上。
            let boost = if successors.iter().any(|s| s == &row.text) {
                PREFIX_CONTEXT_BOOST
            } else {
                0.0
            };
            static_items.push((row.text, row.pinyin, row.freq as f32 + boost));
        }
        // WM 秩（词频降序）是基线；稳定排序保证同分不被打乱。
        static_items.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        for (text, code, score) in static_items {
            if push_prefix_completion(
                &mut out,
                &mut seen,
                &exclude_set,
                text,
                code,
                score,
                PrefixCompletionSource::Lexicon,
                n,
                MAX_TEXT_CHARS,
            ) {
                break;
            }
        }
        out
    }

    pub fn decode(
        &self,
        req: &DecodeRequest,
        cfg: &CoreConfig,
        context: &[String],
    ) -> Vec<Candidate> {
        // A13：scheme 语义下发入口。FullPinyin / Abbreviation 经 QueryAutomaton
        // 启用 TraversalKind::Abbreviation，Lattice 与全拼跨度并发展开简拼边；
        // Shuangpin 已由 Stage A（auri-input shuangpin::normalize_with）
        // 按 ShuangpinScheme 归一为全拼流——req.quanpin 即归一结果，本层不再把原键当声母。
        let mut results = Vec::new();
        if cfg.capture_words {
            self.last_path_words.write().unwrap().clear();
        }
        // ★ D7 当前活跃输入方案记录：query_char / entry_count 等无 scheme 入参
        //   的接口依此选择词典。
        *self.active_scheme.write().unwrap() = req.scheme;
        // Scope from the primary quanpin stream (Decoder task); Completeness filled after enum.
        let primary = req.quanpin.first().map(|s| s.as_str()).unwrap_or("");
        let scope = kernel::foundation::decode_policy::resolve_candidate_scope(&self.trie, primary);
        *self.last_scope.write().unwrap() = scope.clone();
        *self.last_completeness.write().unwrap() = if scope.is_atomic() {
            // Until enum runs; overwritten below.
            kernel::foundation::decode_policy::EnumerationCompleteness::Unavailable
        } else {
            kernel::foundation::decode_policy::EnumerationCompleteness::NotApplicable
        };
        // 按 scheme 解析对应词典（拼音族 → 拼音词库）
        let dict = self.resolve_dict(req.scheme);
        let delta_guard = self.userdict.delta().read().unwrap();
        let bigram_guard = self.bigram.read().unwrap();
        // ★ D6（2026-08-19）：LatencyBudget 执行面——Critical Path 预算触顶停止展开
        //   （「预算内找足够好」而非完整搜索，§4.2 CorrectionPolicy.deadline_us 同源
        //   语义；0 = 不设限。逐全拼流检查，超预算的剩余流不展开）。
        let decode_start = std::time::Instant::now();

        if let Some(ref dict) = dict {
            // 1. 长度归一化 + Beam 剪枝解码配置
            let decode_cfg = DecodeConfig {
                max_syllable_beam: cfg.max_syllable_beam,
                beam_width: cfg.beam_width,
                length_norm_alpha: cfg.length_norm_alpha,
                capture_words: cfg.capture_words,
                true_alternative_score: cfg.true_alternative_score,
                user_dict_size_penalty: cfg.user_dict_size_penalty,
            };
            // A13：候选上限优先取 DecodeRequest.candidate_limit（0 = CoreConfig 派生）
            let budget = if req.candidate_limit > 0 {
                req.candidate_limit as usize
            } else {
                cfg.max_candidates.saturating_mul(2).max(20)
            };
            let mut collected: Vec<Candidate> = Vec::new();

            // 模糊音匹配器（音节级变体表，随配置热更新重建）
            let fuzzy_guard = self.fuzzy.read().unwrap();
            let automaton = QueryAutomaton::for_input_scheme(req.scheme);
            let enable_abbrev = automaton.allows(TraversalKind::Abbreviation);

            // 全拼流（不含模糊变体）：逐条解码，携带元数据（权重/来源/覆盖音节数）。
            for (stream, qp) in req.quanpin.iter().enumerate() {
                // D6：预算触顶 → 停止展开剩余流（已有结果保留）；
                // ★ 评审缺陷二.3：逐流传入的是**剩余**预算（decode_start 起算），
                //   而非全额，否则每条流各自计时一个完整预算 → 延时穿透 N×。
                let remaining_us = remaining_latency_us(
                    req.latency_budget_us,
                    decode_start.elapsed().as_micros() as u64,
                );
                if req.latency_budget_us > 0 && remaining_us == 0 {
                    break;
                }
                let mut decoder = ViterbiDecoder::new(dict, &self.trie)
                    .with_config(decode_cfg)
                    .with_score_weights(ScoreWeights {
                        freq: cfg.score_weight_freq,
                        bigram: cfg.score_weight_bigram,
                        ctx_bonus: cfg.score_weight_ctx_bonus,
                        unigram_bonus: cfg.score_weight_unigram_bonus,
                        word_boundary_penalty: cfg.score_word_boundary_penalty,
                        ..ScoreWeights::default()
                    })
                    .with_replacement_policy(ReplacementPolicy {
                        first_char: cfg.replacement_first_char,
                        last_word: cfg.replacement_last_word,
                        cross: cfg.replacement_cross,
                    })
                    .with_delta(&delta_guard)
                    .with_latency_budget(remaining_us);

                let mut channel_costs = self.resolve_channel_costs(cfg);
                // 纠错边和它的信道税一起开关：整串已可解释，或只差很少字节，才展开。
                let correction_ok = cfg.correction_enabled
                    && kernel::foundation::decode_policy::parse_input(&self.trie, qp)
                        .correction_worthwhile;
                if correction_ok {
                    channel_costs.correction_nll = (-cfg.correction_penalty).max(0.0);
                }
                decoder = decoder.with_channel_costs(channel_costs);
                if fuzzy_guard.is_active() {
                    decoder = decoder.with_fuzzy(FuzzyDecodeConfig {
                        matcher: &fuzzy_guard,
                        costs: channel_costs,
                    });
                }

                if correction_ok {
                    decoder = decoder.with_correction(CorrectionDecodeConfig {
                        policy: CorrectionPolicy {
                            typo_correction: true,
                            max_edit_distance: cfg.correction_max_edit_distance,
                            max_transpositions: cfg.correction_max_transpositions,
                            ..CorrectionPolicy::default()
                        },
                        penalty: cfg.correction_penalty,
                    });
                }

                // FullPinyin：Lattice Abbreviation 假设；信道税取矩阵 abbrev_nll
                if enable_abbrev {
                    decoder = decoder.with_abbreviation(AbbrevDecodeConfig {
                        penalty: -channel_costs.abbrev_nll.max(0.0),
                        ..AbbrevDecodeConfig::default()
                    });
                }

                if let Some(ref bg) = *bigram_guard {
                    decoder = decoder.with_bigram(bg);
                }

                if !context.is_empty() {
                    decoder = decoder.with_context(context);
                }

                // A12：字母追加增量（默认开）+ G18.2 门控尾删 Tier2
                let validity = self.current_validity(
                    dict,
                    &delta_guard,
                    cfg,
                    req.scheme,
                    enable_abbrev,
                    fuzzy_guard.is_active(),
                    bigram_guard.is_some(),
                    context,
                );
                let sentences = self.decode_with_tier2(&decoder, qp, budget, validity);
                for s in sentences {
                    if cfg.capture_words {
                        self.last_path_words
                            .write()
                            .unwrap()
                            .insert(s.text.clone(), s.words.clone());
                    }
                    // 显示读音（§6.4 决策 A）：精确读音只填全长整词。
                    // 模糊整词：单错字后嵌（随(suí)时）；多错整词括号（随时(suí shí)，v7）。
                    // 比较用该词盖住的键入前缀，不用整句。词条原文仍留在解码结果里。
                    let reading = match s.reading {
                        Some(r) if s.has_fuzzy_edge && !r.is_empty() => Some(
                            fuzzy_display_reading(&s.text, typed_span(qp, s.consumed_end), &r),
                        ),
                        other => other,
                    };
                    let match_quality = if s.word_count == 0 {
                        MatchQuality::Raw
                    } else if s.source == CandidateSource::Jianpin {
                        MatchQuality::Abbreviation
                    } else if s.source == CandidateSource::Correction {
                        MatchQuality::Correction
                    } else if s.has_fuzzy_edge {
                        MatchQuality::Fuzzy
                    } else {
                        MatchQuality::Exact
                    };
                    // Family 只在同一条全拼流内成立；不同流的族号不能撞在一起。
                    let mut axis = s.sentence_axis;
                    if axis.family_key != 0 {
                        axis.family_key |= (stream as u32) << 16;
                    }
                    axis.full_sentence = s.consumed_end == qp.len() && s.word_count > 1;
                    let syllable_ends = if qp == &req.preedit {
                        s.syllable_ends
                    } else {
                        Vec::new()
                    };
                    let mut cand =
                        Candidate::new(s.text, s.score as f32, s.source, s.syllable_count)
                            .with_sentence_axis(axis)
                            .with_match_quality(match_quality)
                            .with_word_count(s.word_count)
                            .with_consumed_end(s.consumed_end)
                            .with_head(s.head_end, s.head_chars)
                            .with_multi_char_word(s.has_multi_char_word)
                            .with_singles_confident(s.singles_confident)
                            .with_syllable_ends(syllable_ends);
                    if let Some(r) = reading {
                        cand = cand.with_reading(r);
                    }
                    collected.push(cand);
                }
            }

            // 简拼兜底：仅在 Viterbi 无结果时对单字符做首字母查询
            if req.jianpin && collected.is_empty() {
                let jp_syl = req.preedit.chars().count();
                for e in dict.query_initials(&req.preedit, budget) {
                    collected.push(
                        Candidate::new(e.text, e.freq as f32, CandidateSource::Jianpin, jp_syl)
                            .with_match_quality(MatchQuality::Abbreviation)
                            .with_word_count(1),
                    );
                }
            }

            // 多字符简拼/混输已收敛进 Lattice（Abbreviation 边 + joined-pinyin
            // 整词提升）；不再跑独立 decode_abbreviation DP。

            results.extend(collected);
        }
        // Completeness is a Lexical fact — never claimed from parse alone.
        if let kernel::foundation::decode_policy::CandidateScope::AtomicSyllable { canonical_key } =
            &*self.last_scope.read().unwrap()
        {
            let completeness = match dict.as_ref() {
                Some(d) => {
                    let block = d.exact_block_len(canonical_key);
                    if block > auri_lexical::SINGLE_SYLLABLE_ENUM_LIMIT {
                        kernel::foundation::decode_policy::EnumerationCompleteness::Truncated
                    } else if results.is_empty() && block > 0 {
                        kernel::foundation::decode_policy::EnumerationCompleteness::Unavailable
                    } else {
                        kernel::foundation::decode_policy::EnumerationCompleteness::Complete
                    }
                }
                None => kernel::foundation::decode_policy::EnumerationCompleteness::Unavailable,
            };
            *self.last_completeness.write().unwrap() = completeness;
            // Truncated/Unavailable must not present a fake-complete pageable set.
            if completeness != kernel::foundation::decode_policy::EnumerationCompleteness::Complete
            {
                results.clear();
            }
        }
        let elapsed = decode_start.elapsed().as_micros();
        let line = kernel::diagnostics::format_decode_timing(elapsed, results.len());
        if kernel::diagnostics::debug_timing_enabled() {
            kernel::diagnostics::emit_timing_if_slow(elapsed, 500, &line);
        } else if elapsed >= kernel::diagnostics::FRAME_BUDGET_US {
            eprintln!("⏱ {line}");
        }
        results
    }

    pub fn last_candidate_scope(&self) -> kernel::foundation::decode_policy::CandidateScope {
        self.last_scope.read().unwrap().clone()
    }

    pub fn last_enumeration_completeness(
        &self,
    ) -> kernel::foundation::decode_policy::EnumerationCompleteness {
        *self.last_completeness.read().unwrap()
    }

    pub fn estimate_syllables(&self, input: &str) -> usize {
        let bytes = input.as_bytes();
        let n = bytes.len();
        if n == 0 {
            return 0;
        }
        let mut min_syl = vec![usize::MAX; n + 1];
        min_syl[0] = 0;
        for p in 0..n {
            if min_syl[p] == usize::MAX {
                continue;
            }
            let next = min_syl[p] + 1;
            for e in self.trie.find_syllables(bytes, p) {
                if e <= n && min_syl[e] > next {
                    min_syl[e] = next;
                }
            }
            if p + 1 <= n && min_syl[p + 1] > next {
                min_syl[p + 1] = next;
            }
        }
        min_syl[n].min(n)
    }

    pub fn bigram_fallback(&self) -> Option<Arc<dyn kernel::protocol::stage::NgramFallback>> {
        self.bigram
            .read()
            .unwrap()
            .clone()
            .map(|b| Arc::new(b) as Arc<dyn kernel::protocol::stage::NgramFallback>)
    }

    pub fn split_syllables(&self, input: &str) -> Vec<String> {
        kernel::foundation::syllables::split_syllables(&self.trie, input)
    }

    pub fn apply_config(&self, cfg: &CoreConfig) {
        // 模糊音配置变更 → 重建音节级匹配器（随配置热更新，行为与旧 Scheduler 一致）
        *self.fuzzy.write().unwrap() = build_fuzzy_matcher(cfg);
        self.sync_channel_cost(cfg);
        self.invalidate_edit_cache();
    }

    pub fn set_user_dict_path(&self, dir: &str) {
        self.userdict.bind(dir, auri_protocol::CodeSpace::Pinyin);
    }

    pub fn flush_user_dict(&self) -> Result<(), String> {
        self.userdict.flush()
    }

    pub fn add_user_word(&self, pinyin: &str, text: &str, freq: u32) {
        self.userdict.add(pinyin, text, freq);
    }

    pub fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        self.userdict.exact(pinyin)
    }

    pub fn user_words_prefix(&self, prefix: &str, limit: usize) -> Vec<(String, String, u32)> {
        self.userdict.prefix(prefix, limit)
    }

    pub fn remove_user_word(&self, text: &str) -> bool {
        self.userdict.remove(text)
    }
}

impl DecodeService for DecodeEngine {
    fn load_dict(&self, path: &str) -> Result<(), String> {
        DecodeEngine::load_dict(self, path)
    }

    fn load_lexicons(&self, root: &str) -> Result<(), String> {
        DecodeEngine::load_lexicons(self, root)
    }

    fn entry_count(&self) -> usize {
        DecodeEngine::entry_count(self)
    }

    fn decode(&self, req: &DecodeRequest, cfg: &CoreConfig, context: &[String]) -> Vec<Candidate> {
        DecodeEngine::decode(self, req, cfg, context)
    }

    fn apply_config(&self, cfg: &CoreConfig) {
        DecodeEngine::apply_config(self, cfg)
    }

    fn last_candidate_scope(&self) -> kernel::foundation::decode_policy::CandidateScope {
        DecodeEngine::last_candidate_scope(self)
    }

    fn last_enumeration_completeness(
        &self,
    ) -> kernel::foundation::decode_policy::EnumerationCompleteness {
        DecodeEngine::last_enumeration_completeness(self)
    }

    fn set_user_dict_path(&self, dir: &str) {
        DecodeEngine::set_user_dict_path(self, dir)
    }

    fn bind_user_dict(&self, root: &str, space: kernel::protocol::mode::CodeSpace) {
        let _ = space;
        DecodeEngine::set_user_dict_path(self, root);
    }

    fn user_words_exact(&self, key: &str) -> Vec<(String, u32)> {
        DecodeEngine::user_words_exact(self, key)
    }

    fn flush_user_dict(&self) -> Result<(), String> {
        DecodeEngine::flush_user_dict(self)
    }
}

impl PhoneticOps for DecodeEngine {
    fn query_char(&self, syl: &str) -> Vec<Candidate> {
        DecodeEngine::query_char(self, syl)
    }

    fn expand_abbrev_wholes(
        &self,
        abbrev: &str,
        exclude: &[String],
        limit: usize,
    ) -> Vec<Candidate> {
        DecodeEngine::expand_abbrev_wholes(self, abbrev, exclude, limit)
    }

    fn query_pinyin_prefix_completions(
        &self,
        prefix: &str,
        n: usize,
        exclude: &[String],
        personal: &[PersonalSuggestion],
        context: &[String],
    ) -> Vec<PrefixCompletion> {
        DecodeEngine::query_pinyin_prefix_completions(self, prefix, n, exclude, personal, context)
    }

    fn user_words_prefix(&self, prefix: &str, limit: usize) -> Vec<(String, String, u32)> {
        DecodeEngine::user_words_prefix(self, prefix, limit)
    }

    fn estimate_syllables(&self, input: &str) -> usize {
        DecodeEngine::estimate_syllables(self, input)
    }

    fn bigram_fallback(&self) -> Option<Arc<dyn kernel::protocol::stage::NgramFallback>> {
        DecodeEngine::bigram_fallback(self)
    }

    fn split_syllables(&self, input: &str) -> Vec<String> {
        DecodeEngine::split_syllables(self, input)
    }

    fn add_user_word(&self, pinyin: &str, text: &str, freq: u32) {
        DecodeEngine::add_user_word(self, pinyin, text, freq)
    }

    fn remove_user_word(&self, text: &str) -> bool {
        DecodeEngine::remove_user_word(self, text)
    }

    fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        DecodeEngine::user_words_exact(self, pinyin)
    }
}

impl DecodeEngine {
    /// 当前 CacheValidityIdentity（能否用于增量；不含 write revision）
    fn current_validity(
        &self,
        dict: &DictHandle,
        delta: &DeltaLayer,
        cfg: &CoreConfig,
        scheme: InputScheme,
        enable_abbrev: bool,
        fuzzy_active: bool,
        has_bigram: bool,
        context: &[String],
    ) -> CacheValidityIdentity {
        CacheValidityIdentity {
            base_generation: dict.base_generation(),
            static_delta_generation: dict.delta_generation(),
            user_delta_epoch: delta.mutation_epoch(),
            policy_fingerprint: policy_fingerprint(
                cfg,
                scheme,
                enable_abbrev,
                fuzzy_active,
                has_bigram,
                context,
            ),
        }
    }

    /// 写回 EditCache：仅当 take 后槽位仍空（单写者 / 防交错 overwrite）
    fn writeback_edit_cache(&self, mut cache: EditCache, validity: CacheValidityIdentity) {
        let rev = self.cache_revision.fetch_add(1, Ordering::Relaxed);
        cache.stamp(validity, rev);
        let mut guard = self.edit_cache.write().unwrap();
        if guard.is_none() {
            *guard = Some(cache);
        }
        // else：另一写者已填入更新缓存，丢弃本结果写回
    }

    /// A12：字母追加增量（默认启用，**不**受 G18.2 门控）+ G18.2 门控的尾删 Tier2。
    ///
    /// - 字母 append：validity 匹配后 `decode_append_incremental`；失败 → 全量。**无** shadow full。
    /// - 尾删：`EnableTier2` → `decode_incremental`；否则全量（可影子测增量供门禁）。
    fn decode_with_tier2(
        &self,
        decoder: &ViterbiDecoder,
        qp: &str,
        budget: usize,
        validity: CacheValidityIdentity,
    ) -> Vec<crate::lattice::SentenceResult> {
        let prev = self.edit_cache.write().unwrap().take();
        let cache_valid = prev
            .as_ref()
            .map(|c| c.validity_matches(&validity))
            .unwrap_or(false);

        // Append always-on；必须 CacheValidityIdentity 一致
        if cache_valid {
            if let Some(ref prev_cache) = prev {
                let (attempt, append_out) =
                    decoder.decode_append_incremental(qp, prev_cache, budget);
                if let (AppendAttempt::Reused { .. }, Some((sentences, new_cache))) =
                    (attempt, append_out)
                {
                    self.writeback_edit_cache(new_cache, validity);
                    return sentences;
                }
            }
        }

        let prefix_edit = cache_valid
            && prev
                .as_ref()
                .map(|c| {
                    qp.len() < c.pinyin.len() && c.pinyin.as_bytes().starts_with(qp.as_bytes())
                })
                .unwrap_or(false);

        // EnableTier2 且为尾删编辑 → 增量路径（证书失败/不可增量 → 回退全量）
        if prefix_edit && self.tier2_ready() {
            if let Some(prev_cache) = prev {
                let t_inc = std::time::Instant::now();
                let inc = decoder.decode_incremental(qp, &prev_cache, budget);
                let inc_us = t_inc.elapsed().as_micros() as f64;
                let (sentences, new_cache) = match inc {
                    Some((s, c)) => {
                        self.record_g182(inc_us, 0.0, 0.0);
                        (s, Some(c))
                    }
                    None => {
                        let t_full = std::time::Instant::now();
                        let (s, c) = decoder.decode_with_cache(qp, budget);
                        let full_us = t_full.elapsed().as_micros() as f64;
                        self.record_g182(inc_us, 0.0, full_us);
                        (s, Some(c))
                    }
                };
                if let Some(c) = new_cache {
                    self.writeback_edit_cache(c, validity);
                }
                return sentences;
            }
        }

        // 全量路径；尾删编辑时做影子测量（增量代价实测供门禁决策，结果丢弃）
        let t_full = std::time::Instant::now();
        let (sentences, cache) = decoder.decode_with_cache(qp, budget);
        let full_us = t_full.elapsed().as_micros() as f64;
        if prefix_edit {
            if let Some(ref prev_cache) = prev {
                let t_inc = std::time::Instant::now();
                if decoder.decode_incremental(qp, prev_cache, budget).is_some() {
                    let inc_us = t_inc.elapsed().as_micros() as f64;
                    self.record_g182(0.0, inc_us, full_us);
                } else {
                    let inc_us = t_inc.elapsed().as_micros() as f64;
                    self.record_g182(inc_us, 0.0, full_us);
                }
            }
        }
        self.writeback_edit_cache(cache, validity);
        sentences
    }

    /// A12 G18.2：门禁决策（EnableTier2 → 启用增量；否则全量路径）
    fn tier2_ready(&self) -> bool {
        self.g182_gate.read().unwrap().evaluate() == G182Decision::EnableTier2
    }

    /// A12 G18.2：五元样本采集（certificate / tier2 / tier1；率与枚举为确定性构造 → 0）
    fn record_g182(&self, certificate_us: f64, tier2_us: f64, tier1_us: f64) {
        let m = G182Metrics {
            certificate_compute_us: certificate_us,
            tier2_redecode_us: tier2_us,
            tier1_full_us: tier1_us,
            pruned_frontier_enum_us: 0.0,
            unknown_rate: 0.0,
            false_valid_rate: 0.0,
        };
        self.g182_gate.write().unwrap().record(m);
    }
}

/// 候选码的音节序列必须以「键入的音节序列」逐音节完全相等开头，且**多出音节**。
///
/// 判据只认词库行自带的真实切分 `units`（每字节 `len | tone << 4 | alt << 7`），
/// **不得**对 `code` 重新做贪心切分：`jingang` 的真实切分是 `jin|gang`，贪心会
/// 得到 `jing|ang`，正是 `jingan → 金刚` 误报的来源。
///
/// `units` 为空（无读音行）或 `Σlen != code.len()` 时一律拒绝：边界不可确认即不补全。
fn syllable_prefix_extension(code: &str, units: &[u8], typed: &[String]) -> bool {
    if typed.is_empty() || units.len() <= typed.len() {
        return false;
    }
    let code = code.as_bytes();
    let mut pos = 0usize;
    for (i, unit) in units.iter().enumerate() {
        let len = (unit & 0x0F) as usize;
        if len == 0 || pos + len > code.len() {
            return false;
        }
        if let Some(syl) = typed.get(i) {
            if syl.len() != len || &code[pos..pos + len] != syl.as_bytes() {
                return false;
            }
        }
        pos += len;
    }
    pos == code.len()
}

/// 静态词库补全的**词频下限**。
///
/// 与 `v8_segment_build::INITIAL_LONG_UNIQUE_MIN_FREQ`（11 000）同量级：真实词库里
/// 词频尾部会掉到 4 000–10 000 的噪声层（`wuliao` 尾 0、`jiaju` 尾 8184…），
/// 低于该值的行只在冷僻前缀下才会冒头。个人层不受此限（用户证据优先）。
pub const PREFIX_COMPLETION_MIN_FREQ: u16 = 10_000;

/// 个人层 1（输入历史）分数基准：传入序即名次，相邻名次差 1 分。
pub const PREFIX_TIER_HISTORY: f32 = 3_000_000.0;

/// 个人层 2（用户词典）分数基准：其上叠加用户权重（`u32`）。
pub const PREFIX_TIER_USER_DICT: f32 = 2_000_000.0;

/// 静态层的上文搭配加权。
///
/// 必须 **大于** 任何 `u16` 词频（65 535）、**小于** 层间距（1 000 000）：
/// 搭配只改变静态层内部名次，永远爬不到个人层之上。
pub const PREFIX_CONTEXT_BOOST: f32 = 1_000_000.0;

/// 相邻层的分数间距（个人层 1 ↔ 个人层 2 ↔ 静态层）。
const PREFIX_TIER_GAP: f32 = PREFIX_TIER_HISTORY - PREFIX_TIER_USER_DICT;

/// 静态层取回条数相对 `n` 的倍数（给搭配加权留出可上浮的尾部）。
const PREFIX_STATIC_FETCH_FACTOR: usize = 4;

/// 用户词库前缀扫描取回条数（排序前）。
pub const PREFIX_COMPLETION_PERSONAL_FETCH: usize = 16;

/// 上文后继词条数上限（去重后）。
const PREFIX_CONTEXT_SUCCESSOR_CAP: usize = 16;

/// 上文后继词（远 → 近逐词累加，去重）。
///
/// 只取中文词喂 bigram：`predict_next` 的词汇表是中文词表，ASCII 上文必空。
/// 无 bigram 模型（默认 None；仅测试注入）时返回空 → 静态层退回纯词频序，
/// 即行为与未接入上下文完全一致。
fn prefix_context_successors(bigram: Option<&BigramModel>, context: &[String]) -> Vec<String> {
    if context.is_empty() {
        return Vec::new();
    }
    let Some(model) = bigram else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    // 近邻上文更有预测力：从最后一个词逆序试。
    for word in context.iter().rev() {
        if word.is_empty() || word.is_ascii() {
            continue;
        }
        for (next, _) in model.predict_next(word, 8) {
            if !out.iter().any(|s| s == &next) {
                out.push(next);
            }
        }
        if out.len() >= PREFIX_CONTEXT_SUCCESSOR_CAP {
            break;
        }
    }
    out.truncate(PREFIX_CONTEXT_SUCCESSOR_CAP);
    out
}

/// 去撇号并大小写归一；含非小写字母时返回空串（调用方据此跳过）。
fn normalize_prefix_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b == b'\'' {
            continue;
        }
        if !b.is_ascii_lowercase() {
            return String::new();
        }
        out.push(b as char);
    }
    out
}

/// 个人层音节边界：`key` 的切分（调用方用同一 trie 得到）必须逐音节等于键入，
/// 且**多出音节**。
///
/// 历史/用户词只存拼音串，没有词库行那样的 `units`；这里用同一份 trie 切分。
/// 方向性很重要：切分**失败即拒绝**（宁可少补也不给错位候选）。
fn syllable_prefix_extension_split(key_syllables: &[String], typed: &[String]) -> bool {
    if typed.is_empty() || key_syllables.len() <= typed.len() {
        return false;
    }
    key_syllables.iter().zip(typed.iter()).all(|(k, t)| k == t)
}

/// 尝试写入一条补全；返回 `true` 表示已达到 `n`（调用方应停止）。
///
/// 统一节流：空文本、超长 surface、排除集、重复 text 一律丢弃。
#[allow(clippy::too_many_arguments)]
fn push_prefix_completion(
    out: &mut Vec<PrefixCompletion>,
    seen: &mut std::collections::HashSet<String>,
    exclude: &std::collections::HashSet<&str>,
    text: String,
    code: String,
    score: f32,
    source: PrefixCompletionSource,
    n: usize,
    max_text_chars: usize,
) -> bool {
    if text.is_empty() || text.chars().count() > max_text_chars {
        return false;
    }
    if exclude.contains(text.as_str()) {
        return false;
    }
    if !seen.insert(text.clone()) {
        return false;
    }
    out.push(PrefixCompletion {
        text,
        code,
        score,
        source,
    });
    out.len() >= n
}

/// 词阶前缀只拿它盖住的键入串去对齐。全长整词仍用整段。
fn typed_span(qp: &str, consumed_end: usize) -> &str {
    if consumed_end > 0 && consumed_end < qp.len() && qp.is_char_boundary(consumed_end) {
        &qp[..consumed_end]
    } else {
        qp
    }
}

/// 模糊整词的面板读音（见 [`annotate_fuzzy_reading`]）。
/// 对不齐时退回 `词(空格读音)`，与多音节打错的 v7 形态一致。
fn fuzzy_display_reading(text: &str, typed: &str, compact: &str) -> String {
    use kernel::foundation::reading::{
        annotate_fuzzy_reading, space_compact_reading, FuzzyReadingMark,
    };
    match annotate_fuzzy_reading(text, typed, compact) {
        FuzzyReadingMark::Inline(label) => label,
        FuzzyReadingMark::Exact => compact.to_string(),
        FuzzyReadingMark::Unaligned => {
            format!("{text}({})", space_compact_reading(compact))
        }
    }
}

/// D6：Critical Path 剩余预算（µs）。0 = 未设限（budget=0）或已耗尽（调用方须停止
/// 展开）；逐流下传而非全额，防止每条全拼流各自重置一个完整预算（评审缺陷二.3）。
fn remaining_latency_us(budget_us: u32, consumed_us: u64) -> u64 {
    if budget_us == 0 {
        0
    } else {
        (budget_us as u64).saturating_sub(consumed_us)
    }
}

/// Stable numeric identity for the decoder policy fingerprint.
const fn scheme_fingerprint(scheme: InputScheme) -> u64 {
    match scheme {
        InputScheme::FullPinyin => 0,
        InputScheme::Abbreviation => 1,
        InputScheme::Shuangpin => 2,
        InputScheme::Table(TableId::Wubi86) => 3,
        InputScheme::Table(TableId::Wubi98) => 4,
    }
}

/// Decoder-visible policy fingerprint（禁止 timestamp / request id）
fn policy_fingerprint(
    cfg: &CoreConfig,
    scheme: InputScheme,
    enable_abbrev: bool,
    fuzzy_active: bool,
    has_bigram: bool,
    context: &[String],
) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    let mix = |h: &mut u64, x: u64| {
        *h ^= x;
        *h = h.wrapping_mul(0x100000001b3);
    };
    // 方案维度（评审缺陷三.2）：Wubi / Shuangpin 的 enable_abbrev 同为 false，
    // 而不同槽位词典的 段 generation 可能同号，必须显式区分 scheme。
    // budget 维度不另入：生产 candidate_limit 由
    // `decode_policy::candidate_pool_limit(max_candidates)` 派生，
    // cfg 变更经 apply_config → invalidate_edit_cache 全量失效，已覆盖。
    mix(&mut h, scheme_fingerprint(scheme));
    mix(&mut h, u64::from(enable_abbrev));
    mix(&mut h, u64::from(fuzzy_active));
    mix(&mut h, u64::from(cfg.correction_enabled));
    mix(&mut h, u64::from(has_bigram));
    mix(&mut h, cfg.max_syllable_beam as u64);
    mix(&mut h, cfg.beam_width as u64);
    mix(&mut h, cfg.length_norm_alpha.to_bits());
    mix(&mut h, cfg.fuzzy_penalty.to_bits());
    mix(&mut h, cfg.max_obs_penalty.to_bits());
    mix(&mut h, cfg.channel_soft_initial_nll.to_bits());
    mix(&mut h, cfg.channel_soft_final_nll.to_bits());
    mix(&mut h, cfg.channel_hard_step_nll.to_bits());
    for b in cfg.channel_cost_path.as_bytes() {
        mix(&mut h, u64::from(*b));
    }
    mix(&mut h, 0xfe);
    mix(&mut h, cfg.correction_penalty.to_bits());
    mix(&mut h, cfg.correction_max_edit_distance as u64);
    mix(&mut h, cfg.correction_max_transpositions as u64);
    mix(&mut h, cfg.score_weight_freq.to_bits());
    mix(&mut h, cfg.score_weight_bigram.to_bits());
    mix(&mut h, cfg.score_weight_ctx_bonus.to_bits());
    mix(&mut h, cfg.score_weight_unigram_bonus.to_bits());
    mix(&mut h, cfg.score_word_boundary_penalty.to_bits());
    for c in context {
        for b in c.as_bytes() {
            mix(&mut h, u64::from(*b));
        }
        mix(&mut h, 0xff);
    }
    h
}

/// `NgramFallback` 契约实现（AI Worker 续写本地兜底；f64 → f32 分数映射）
impl kernel::protocol::stage::NgramFallback for BigramModel {
    fn predict_next(&self, context: &str, top_n: usize) -> Vec<(String, f32)> {
        self.predict_next(context, top_n)
            .into_iter()
            .map(|(w, p)| (w, p as f32))
            .collect()
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use kernel::protocol::stage::NgramFallback;

    #[test]
    fn phrase_recovery_recalls_dajiahao() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let input = "danjiahao";
        let seg = kernel::protocol::stage::SegmentedPinyin {
            preedit: input.into(),
            quanpin: vec![input.into()],
            jianpin: false,
        };
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            seg,
            CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            16_667,
        );
        let mut cfg = CoreConfig::default();
        cfg.correction_enabled = true;
        let candidates = kernel::protocol::stage::DecodeService::decode(&engine, &req, &cfg, &[]);
        let visible: Vec<_> = candidates
            .iter()
            .take(9)
            .map(|candidate| candidate.text.as_str())
            .collect();
        assert!(
            visible.contains(&"大家好"),
            "P3 PhraseRecovery should recall 大家好 for {input}: {visible:?}"
        );
    }

    /// 轮询等待后台 store 发布（有限超时，替代 sleep 盲等）
    pub(super) fn wait_published_store(engine: &DecodeEngine) -> Option<Arc<UserDictStore>> {
        for _ in 0..400 {
            if let Some(s) = engine.userdict.store_slot().read().unwrap().clone() {
                return Some(s);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }

    /// 丙方案（微软拼音/Mozc/搜狗一致）：**首次显式选择即学习**，无需二次确认。
    ///
    /// 断言：一次写入即落 WAL/镜像并进入候选；重复使用累加权重；重启后仍可召回。
    #[test]
    fn learned_oov_word_is_stored_on_first_selection_and_survives_restart() {
        let Some(dict_dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            // 无词库（CI 未拉取 / 冒烟模式）时跳过而非 panic：本用例验证词库
            // 之上的学习行为，词库可用性由 lexicon-gate 以 env 形式提供。
            eprintln!("SKIP: built pinyin lexicon unavailable (set AURI_LEXICON_ROOT to run)");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let engine = DecodeEngine::new();
        engine
            .load_dict(dict_dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let store = Arc::new(UserDictStore::open(dir.path()).unwrap());
        *engine.userdict.store_slot().write().unwrap() = Some(Arc::clone(&store));

        let input = "xiangmendou";
        let request = DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            kernel::protocol::stage::SegmentedPinyin {
                preedit: input.into(),
                quanpin: vec![input.into()],
                jianpin: false,
            },
            CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            0,
        );
        let decode = |engine: &DecodeEngine| {
            DecodeService::decode(engine, &request, &CoreConfig::default(), &[])
                .into_iter()
                .map(|candidate| candidate.text)
                .collect::<Vec<_>>()
        };
        assert!(!decode(&engine).iter().any(|text| text == "祥门陡"));

        PhoneticOps::add_user_word(&engine, input, "祥门陡", 50);
        assert_eq!(
            store.query_prefix(input)[0].text,
            "祥门陡",
            "首次显式选择必须立刻持久化（无需第二次确认）"
        );
        assert_eq!(
            store.entries()[0].weight,
            50,
            "首次权重 = 50（低于常用词频）"
        );
        assert!(
            decode(&engine).iter().any(|text| text == "祥门陡"),
            "学到即可召回"
        );

        let mirror_path = dir
            .path()
            .join(auri_lexical::userdict::TEXT_MIRROR_FILENAME);
        for _ in 0..100 {
            if std::fs::read_to_string(&mirror_path)
                .is_ok_and(|contents| contents.contains("xiangmendou\t祥门陡\t50"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            std::fs::read_to_string(&mirror_path)
                .unwrap()
                .contains("xiangmendou\t祥门陡\t50"),
            "设置页/导出镜像必须立刻反映学到的词"
        );

        // 重复使用 → 权重累加（这就是"越用越靠前"的强度机制）。
        PhoneticOps::add_user_word(&engine, input, "祥门陡", 50);
        assert_eq!(store.entries()[0].weight, 100, "重复使用按次累加");

        drop(engine);
        drop(store);
        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(reopened.query_prefix(input)[0].text, "祥门陡");
        assert_eq!(reopened.entries()[0].weight, 100);

        let restarted = DecodeEngine::new();
        restarted
            .load_dict(dict_dir.to_str().expect("utf8 dict path"))
            .expect("reload dict");
        finish_user_dict_reload(
            restarted.userdict.delta(),
            restarted.userdict.store_slot(),
            Some(&restarted.edit_cache),
            reopened,
        )
        .expect("publish reopened user dictionary");
        assert!(
            decode(&restarted).iter().any(|text| text == "祥门陡"),
            "重启后仍能召回"
        );
    }

    #[test]
    fn shuiyuan_fuzzy_reading_marks_only_the_mistyped_char() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let seg = kernel::protocol::stage::SegmentedPinyin {
            preedit: "shuiyuan".into(),
            quanpin: vec!["shuiyuan".into()],
            jianpin: false,
        };
        let req = kernel::protocol::stage::DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            seg,
            kernel::protocol::query::CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            0,
        );
        let cands = kernel::protocol::stage::DecodeService::decode(
            &engine,
            &req,
            &CoreConfig::default(),
            &[],
        );
        let hit = cands.iter().find(|c| c.text == "随缘");
        let preview: Vec<_> = cands
            .iter()
            .take(8)
            .map(|c| format!("{} {:?}", c.text, c.reading))
            .collect();
        let hit = hit.unwrap_or_else(|| panic!("随缘 不在候选里: {preview:?}"));
        assert_eq!(
            hit.reading.as_deref(),
            Some("随(suí)缘"),
            "面板用这份字符串当候选文本，实际 {:?}",
            hit.reading
        );
    }

    #[test]
    fn shuishi_fuzzy_reading_marks_only_the_mistyped_char() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let seg = kernel::protocol::stage::SegmentedPinyin {
            preedit: "shuishi".into(),
            quanpin: vec!["shuishi".into()],
            jianpin: false,
        };
        let req = kernel::protocol::stage::DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            seg,
            kernel::protocol::query::CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            0,
        );
        let cands = kernel::protocol::stage::DecodeService::decode(
            &engine,
            &req,
            &CoreConfig::default(),
            &[],
        );
        let preview: Vec<_> = cands
            .iter()
            .take(12)
            .map(|c| {
                format!(
                    "{} mq={:?} reading={:?}",
                    c.text, c.match_quality, c.reading
                )
            })
            .collect();
        let hit = cands
            .iter()
            .find(|c| c.text == "随时")
            .unwrap_or_else(|| panic!("随时 不在候选里: {preview:?}"));
        assert_eq!(
            hit.match_quality,
            kernel::foundation::candidate::MatchQuality::Fuzzy,
            "preview={preview:?}"
        );
        assert_eq!(
            hit.reading.as_deref(),
            Some("随(suí)时"),
            "面板用这份字符串当候选文本，实际 {:?} preview={preview:?}",
            hit.reading
        );
    }

    #[test]
    fn prefix_ladder_fuzzy_word_marks_only_the_mistyped_syllable() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let input = "jiangsushenkunshanshi";
        let seg = kernel::protocol::stage::SegmentedPinyin {
            preedit: input.into(),
            quanpin: vec![input.into()],
            jianpin: false,
        };
        let req = kernel::protocol::stage::DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            seg,
            kernel::protocol::query::CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            0,
        );
        let cands = kernel::protocol::stage::DecodeService::decode(
            &engine,
            &req,
            &CoreConfig::default(),
            &[],
        );
        let preview: Vec<_> = cands
            .iter()
            .take(12)
            .map(|c| format!("{} {:?}", c.text, c.reading))
            .collect();
        let jiangsu = cands.iter().find(|c| c.text == "江苏");
        if let Some(exact) = jiangsu {
            assert!(
                exact.reading.as_deref().unwrap_or("").is_empty()
                    || !exact.reading.as_deref().unwrap_or("").contains('('),
                "精确词阶不标拼音，实际 {:?}",
                exact.reading
            );
        }
        let hit = cands
            .iter()
            .find(|c| c.text == "江苏省")
            .unwrap_or_else(|| panic!("江苏省 不在词阶里: {preview:?}"));
        assert!(
            hit.consumed_end < input.len(),
            "江苏省 应是前缀词，consumed_end={} 输入长={}",
            hit.consumed_end,
            input.len()
        );
        assert_eq!(
            hit.reading.as_deref(),
            Some("江苏省(shěng)"),
            "只标打错的字，实际 {:?}",
            hit.reading
        );
    }

    #[test]
    fn hunan_prefix_keeps_changsha_composable() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let input = "hunanshengchangshashi";
        let seg = kernel::protocol::stage::SegmentedPinyin {
            preedit: input.into(),
            quanpin: vec![input.into()],
            jianpin: false,
        };
        let req = kernel::protocol::stage::DecodeRequest::new(
            InputScheme::FullPinyin,
            kernel::protocol::mode::InputMode::Native,
            seg,
            kernel::protocol::query::CorrectionPolicy::default(),
            90,
            kernel::protocol::epoch::ConfigEpoch(0),
            0,
        );
        let cands = kernel::protocol::stage::DecodeService::decode(
            &engine,
            &req,
            &CoreConfig::default(),
            &[],
        );
        let preview: Vec<_> = cands
            .iter()
            .take(16)
            .map(|c| {
                format!(
                    "{} end={} wc={} syl={}",
                    c.text, c.consumed_end, c.word_count, c.consumed_syllable_count
                )
            })
            .collect();
        let hit = cands.iter().find(|c| c.text == "湖南省");
        assert!(hit.is_some(), "湖南省 不在候选里: {preview:?}");
        let hit = hit.unwrap();
        assert!(
            hit.consumed_end > 0 && hit.consumed_end < input.len(),
            "湖南省 应只盖住前缀，consumed_end={} 输入长={} 列表={preview:?}",
            hit.consumed_end,
            input.len()
        );
        let act = kernel::foundation::decode_policy::selection_commit_action(
            input,
            &hit.text,
            hit.consumed_end,
        );
        assert!(
            matches!(
                act,
                kernel::foundation::decode_policy::SpaceAction::FreezeSpan { .. }
            ),
            "数字选择湖南省后残部应继续组合，实际 {act:?}"
        );
    }

    #[test]
    fn ngram_fallback_trait_ranks_by_count() {
        let counts = vec![("我", "是", 100u32), ("我", "爱", 50), ("我", "想", 30)];
        let m = BigramModel::from_counts(&counts);
        let preds = NgramFallback::predict_next(&m, "今天我", 3);
        assert_eq!(preds[0].0, "是");
        assert!(preds[0].1 >= preds[1].1);
    }

    #[test]
    fn policy_fingerprint_stable_and_sensitive() {
        let cfg = CoreConfig::default();
        let a = policy_fingerprint(&cfg, InputScheme::FullPinyin, true, false, false, &[]);
        let b = policy_fingerprint(&cfg, InputScheme::FullPinyin, true, false, false, &[]);
        assert_eq!(a, b);
        let c = policy_fingerprint(&cfg, InputScheme::FullPinyin, false, false, false, &[]);
        assert_ne!(a, c);
        let d = policy_fingerprint(&cfg, InputScheme::FullPinyin, true, true, false, &[]);
        assert_ne!(a, d);
        // ★ 方案维度：Wubi 与 Shuangpin 的 enable_abbrev 同为 false，仅靠各自词典槽
        //   区分；两份 artifact 的 段 generation 可能同号 → 必须混入 scheme，
        //   否则 EditCache 跨方案串用（评审缺陷三.2）。
        let w = policy_fingerprint(
            &cfg,
            InputScheme::Table(TableId::Wubi86),
            true,
            false,
            false,
            &[],
        );
        assert_ne!(a, w);
        let s = policy_fingerprint(&cfg, InputScheme::Shuangpin, true, false, false, &[]);
        assert_ne!(a, s);
        assert_ne!(w, s);
    }

    /// D6：逐全拼流下发给 decoder 的必须是 Critical Path **剩余**预算而非全额
    /// （评审缺陷二.3：预算穿透——每条流各自计时一个全额预算，总耗时可达 N×）。
    #[test]
    fn remaining_latency_us_is_relaxation_aware() {
        assert_eq!(remaining_latency_us(0, 0), 0); // 0 = 不设限
        assert_eq!(remaining_latency_us(10_000, 9_000), 1_000);
        assert_eq!(remaining_latency_us(10_000, 12_000), 0); // 耗尽 → 0（调用方停止展开）
    }

    #[test]
    fn cache_validity_mismatch_skips_stale_reuse() {
        // 构造：validity 不一致时不得走 append（EditCache 被当作无效）
        let mut cache = EditCache::default();
        cache.pinyin = "ni".into();
        cache.stamp(
            CacheValidityIdentity {
                base_generation: 1,
                static_delta_generation: 0,
                user_delta_epoch: 0,
                policy_fingerprint: 42,
            },
            1,
        );
        let other = CacheValidityIdentity {
            base_generation: 1,
            static_delta_generation: 0,
            user_delta_epoch: 1, // 用户词变更
            policy_fingerprint: 42,
        };
        assert!(!cache.validity_matches(&other));
    }

    /// 重载窗口内落地的 add_user_word（delta 已写、store 未发布）必须被补持久化到
    /// Store；否则该词条仅存内存，重启即丢（评审缺陷一.2）。
    #[test]
    fn reload_window_add_is_persisted_to_store() {
        let engine = DecodeEngine::new();
        let dir = tempfile::tempdir().unwrap();
        // 模拟窗口内 add：先写入 delta，再触发后台重载
        engine
            .userdict
            .delta()
            .write()
            .unwrap()
            .insert("ceping", "测试", 50);
        engine.set_user_dict_path(dir.path().to_str().unwrap());
        let store = wait_published_store(&engine).expect("后台应发布 store");
        assert!(
            store
                .entries()
                .iter()
                .any(|e| e.text == "测试" && e.pinyin == "ceping"),
            "窗口内新增词条必须补持久化到 store（当前仅存于内存 delta，重启即丢）"
        );
    }

    /// 学习写入代价（提交路径，不是逐击键路径）。默认忽略，手动跑：
    /// `cargo test -p auri-decoder --release -- --ignored learning_write_cost`
    #[test]
    #[ignore = "perf: cargo test -p auri-decoder --release -- --ignored learning_write_cost --nocapture"]
    fn learning_write_cost_and_storage_growth() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(UserDictStore::open(dir.path()).unwrap());
        let engine = DecodeEngine::new();
        *engine.userdict.store_slot().write().unwrap() = Some(Arc::clone(&store));

        const N: u32 = 500;
        // 用户词库拼音键只接受小写字母与隔音符（数字键在持久层会被拒绝）。
        let key = |i: u32| -> (String, String) {
            let mut value = i;
            let suffix: String = (0..4)
                .map(|_| {
                    let digit = (value % 26) as u8;
                    value /= 26;
                    (b'a' + digit) as char
                })
                .collect();
            (format!("cepy{suffix}"), format!("测词{suffix}"))
        };
        let started = std::time::Instant::now();
        for i in 0..N {
            let (pinyin, text) = key(i);
            PhoneticOps::add_user_word(&engine, &pinyin, &text, 50);
        }
        let first_confirm = started.elapsed();
        let started = std::time::Instant::now();
        for i in 0..N {
            let (pinyin, text) = key(i);
            PhoneticOps::add_user_word(&engine, &pinyin, &text, 50);
        }
        let promote = started.elapsed();
        let wal_bytes = std::fs::metadata(dir.path().join(auri_lexical::userdict::WAL_FILENAME))
            .map(|m| m.len())
            .unwrap_or(0);
        let started = std::time::Instant::now();
        store.flush().unwrap();
        let flush = started.elapsed();

        eprintln!(
            "learning cost: first-confirm {:.1}us/次, promote {:.1}us/次, flush {} 条 {:.1}ms, WAL {} B ({:.0} B/条)",
            first_confirm.as_secs_f64() * 1e6 / f64::from(N),
            promote.as_secs_f64() * 1e6 / f64::from(N),
            N,
            flush.as_secs_f64() * 1e3,
            wal_bytes,
            wal_bytes as f64 / f64::from(N)
        );
        assert!(
            first_confirm.as_secs_f64() * 1e6 / f64::from(N) < 2000.0,
            "单次首次确认学习写入必须远低于一次按键预算"
        );
        assert_eq!(store.entries().len() as u32, N);
    }

    #[test]
    fn queue_replace_request_is_applied_by_inbox_worker() {
        let engine = DecodeEngine::new();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(UserDictStore::open(dir.path()).unwrap());
        *engine.userdict.store_slot().write().unwrap() = Some(Arc::clone(&store));
        engine.add_user_word("old", "旧词", 100);

        let queue = dir.path().join(auri_lexical::userdict::INBOX_DIR_NAME);
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::write(queue.join("replace.tsv"), "#@replace\nnew\t新词\t300\n").unwrap();
        engine.set_user_dict_path(dir.path().to_str().unwrap());

        let mut applied = false;
        for _ in 0..400 {
            let current_store = engine.userdict.store_slot().read().unwrap().clone();
            let store_ok = current_store.as_ref().is_some_and(|current| {
                current.query_prefix("old").is_empty()
                    && current
                        .query_prefix("new")
                        .iter()
                        .any(|entry| entry.text == "新词")
            });
            let delta_ok = engine
                .userdict
                .delta()
                .read()
                .unwrap()
                .query_exact("new", 0)
                .iter()
                .any(|entry| entry.text == "新词");
            if store_ok && delta_ok {
                applied = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(applied, "queue 替换请求必须被 worker 应用并同步到 delta");
        assert!(
            engine
                .userdict
                .delta()
                .read()
                .unwrap()
                .query_exact("old", 0)
                .iter()
                .all(|entry| entry.text != "旧词"),
            "替换后旧词不得留在 delta"
        );
    }

    #[test]
    fn inbox_forget_is_not_resurrected_by_delta_reload_merge() {
        let engine = DecodeEngine::new();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(UserDictStore::open(dir.path()).unwrap());
        *engine.userdict.store_slot().write().unwrap() = Some(Arc::clone(&store));
        engine.add_user_word("xiangmendou", "祥门陡", 300);
        assert!(engine
            .userdict
            .delta()
            .read()
            .unwrap()
            .query_exact("xiangmendou", 0)
            .iter()
            .any(|e| e.text == "祥门陡"));

        std::fs::write(
            dir.path().join(auri_lexical::userdict::INBOX_FILENAME),
            "#@forget\t祥门陡\n",
        )
        .unwrap();
        engine.set_user_dict_path(dir.path().to_str().unwrap());

        let mut removed_after_reload = false;
        for _ in 0..400 {
            let current_store = engine.userdict.store_slot().read().unwrap().clone();
            let store_is_empty = current_store
                .as_ref()
                .is_some_and(|current| current.query_prefix("xiangmendou").is_empty());
            let delta_is_empty = !engine
                .userdict
                .delta()
                .read()
                .unwrap()
                .query_exact("xiangmendou", 0)
                .iter()
                .any(|e| e.text == "祥门陡");
            if store_is_empty && delta_is_empty {
                removed_after_reload = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            removed_after_reload,
            "reload must apply the permanent deletion without absorbing stale delta state"
        );
        // The inbox worker still holds the gate while it compacts; reopening mid-flush races it.
        let _worker_done = engine.userdict.learning_gate().lock().unwrap();
        let reopened = UserDictStore::open(auri_lexical::userdict::user_dict_partition(
            dir.path(),
            auri_protocol::CodeSpace::Pinyin,
        ))
        .unwrap();
        assert!(reopened.query_prefix("xiangmendou").is_empty());
    }

    // ── 音节边界：完整音节序列前缀匹配 ─────────────────────────────────

    fn syl(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn syllable_prefix_extension_requires_exact_syllable_alignment() {
        // 允许：真正的更长音节序列。
        assert!(syllable_prefix_extension(
            "gaoxingdi",
            &[3, 4, 2],
            &syl(&["gao", "xing"])
        ));
        assert!(syllable_prefix_extension(
            "xiande",
            &[2, 2, 2],
            &syl(&["xi", "an"])
        ));
        assert!(syllable_prefix_extension(
            "zhongguoren",
            &[5, 3, 3],
            &syl(&["zhong", "guo"])
        ));
        // zhong|gu 的真实补全是 zhong|gu|…（如 中古汉语），而不是 zhong|guo。
        assert!(syllable_prefix_extension(
            "zhongguhanyu",
            &[5, 2, 3, 2],
            &syl(&["zhong", "gu"])
        ));

        // 拒绝：同音节数不是补全。
        assert!(!syllable_prefix_extension(
            "gaoxing",
            &[3, 4],
            &syl(&["gao", "xing"])
        ));

        // 拒绝：jin|gang ≠ jing|an（`jingan → 金刚` 的真实误报来源）。
        assert!(!syllable_prefix_extension(
            "jingang",
            &[3, 4],
            &syl(&["jing", "an"])
        ));
        // 拒绝：jing|a|ni 第二音节是 a，不是 an。
        assert!(!syllable_prefix_extension(
            "jingani",
            &[4, 1, 2],
            &syl(&["jing", "an"])
        ));
        // 拒绝：zhong|guo ≠ zhong|gu。
        assert!(!syllable_prefix_extension(
            "zhongguo",
            &[5, 3],
            &syl(&["zhong", "gu"])
        ));
        // 拒绝：xian|zai 首音节是 xian，不是 xi。
        assert!(!syllable_prefix_extension(
            "xianzai",
            &[4, 3],
            &syl(&["xi", "an"])
        ));

        // 拒绝：无读音行（边界不可确认）。
        assert!(!syllable_prefix_extension(
            "gaoxingdi",
            &[],
            &syl(&["gao", "xing"])
        ));
        // 拒绝：Σlen 与码长不一致的残缺行。
        assert!(!syllable_prefix_extension(
            "gaoxingdi",
            &[3, 4],
            &syl(&["gao", "xing"])
        ));
        // 拒绝：len=0 的坏码元。
        assert!(!syllable_prefix_extension(
            "gaoxingdi",
            &[3, 4, 0, 2],
            &syl(&["gao", "xing"])
        ));
        // 拒绝：空键入音节序列。
        assert!(!syllable_prefix_extension("gaoxingdi", &[3, 4, 2], &[]));
    }

    fn texts(items: &[PrefixCompletion]) -> Vec<&str> {
        items.iter().map(|c| c.text.as_str()).collect()
    }

    #[test]
    fn syllable_prefix_extension_split_requires_exact_syllables() {
        let syl = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_string()).collect() };
        // 允许：真正更长的音节序列。
        assert!(syllable_prefix_extension_split(
            &syl(&["zhong", "gu", "han", "yu"]),
            &syl(&["zhong", "gu"])
        ));
        // 拒绝：同音节数不是补全。
        assert!(!syllable_prefix_extension_split(
            &syl(&["zhong", "guo"]),
            &syl(&["zhong", "guo"])
        ));
        // 拒绝：zhong|guo ≠ zhong|gu（P1 误报的历史键版本）。
        assert!(!syllable_prefix_extension_split(
            &syl(&["zhong", "guo"]),
            &syl(&["zhong", "gu"])
        ));
        // 拒绝：jing|ang ≠ jing|an。
        assert!(!syllable_prefix_extension_split(
            &syl(&["jing", "ang"]),
            &syl(&["jing", "an"])
        ));
        // 拒绝：xian|zai ≠ xi|an。
        assert!(!syllable_prefix_extension_split(
            &syl(&["xian", "zai"]),
            &syl(&["xi", "an"])
        ));
        // 拒绝：空键入。
        assert!(!syllable_prefix_extension_split(&syl(&["zhong"]), &[]));
    }

    #[test]
    fn push_prefix_completion_dedupes_excludes_and_caps() {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let excluded: std::collections::HashSet<&str> = ["排除词"].into_iter().collect();
        assert!(!push_prefix_completion(
            &mut out,
            &mut seen,
            &excluded,
            "甲乙".into(),
            "jiayi".into(),
            1.0,
            PrefixCompletionSource::Lexicon,
            2,
            8,
        ));
        // 重复 text 不得占第二个槽。
        assert!(!push_prefix_completion(
            &mut out,
            &mut seen,
            &excluded,
            "甲乙".into(),
            "jiayi".into(),
            1.0,
            PrefixCompletionSource::Lexicon,
            2,
            8,
        ));
        // 排除集与超长 surface 直接丢弃。
        assert!(!push_prefix_completion(
            &mut out,
            &mut seen,
            &excluded,
            "排除词".into(),
            "paichuci".into(),
            1.0,
            PrefixCompletionSource::Lexicon,
            2,
            8,
        ));
        assert!(!push_prefix_completion(
            &mut out,
            &mut seen,
            &excluded,
            "一二三四五六七八九".into(),
            "yiersan".into(),
            1.0,
            PrefixCompletionSource::Lexicon,
            2,
            8,
        ));
        assert_eq!(out.len(), 1);
        // 达到 n 时返回 true。
        assert!(push_prefix_completion(
            &mut out,
            &mut seen,
            &excluded,
            "丙丁".into(),
            "bingding".into(),
            1.0,
            PrefixCompletionSource::Lexicon,
            2,
            8,
        ));
        assert_eq!(texts(&out), vec!["甲乙", "丙丁"]);
    }

    #[test]
    fn query_pinyin_prefix_completions_respects_syllable_boundaries() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");

        // jing|an：不得给出金刚（jin|gang）、京阿尼（jing|a|ni），
        // 且仍能补出 [jing, an, …] 的「静安…」。
        let jingan =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "jingan", 8, &[], &[], &[]);
        let jingan_texts = texts(&jingan);
        assert!(
            !jingan_texts.contains(&"金刚") && !jingan_texts.contains(&"京阿尼"),
            "音节边界错误: {jingan_texts:?}"
        );
        assert!(
            !jingan_texts.is_empty(),
            "jing|an 应仍能补出静安…: {jingan_texts:?}"
        );

        // zhong|gu 不是 zhong|guo 的前缀；只允许 [zhong, gu, …]（如 中古汉语）。
        let zhonggu =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "zhonggu", 8, &[], &[], &[]);
        let zhonggu_texts = texts(&zhonggu);
        assert!(
            !zhonggu_texts.contains(&"中国"),
            "zhonggu 不得补成中国: {zhonggu_texts:?}"
        );
        assert!(
            !zhonggu_texts.is_empty(),
            "zhong|gu 应仍能补出中古…: {zhonggu_texts:?}"
        );

        // xi'an（显式撇号 → xi|an）：不得给出 xian|zai 这类 xian 音节词。
        let xian = PhoneticOps::query_pinyin_prefix_completions(&engine, "xi'an", 8, &[], &[], &[]);
        let xian_texts = texts(&xian);
        for bad in ["现在", "项目", "想", "想要", "相对"] {
            assert!(
                !xian_texts.contains(&bad),
                "xi'an 不得给出 {bad}: {xian_texts:?}"
            );
        }
        assert!(
            xian_texts.iter().any(|t| t.starts_with("西安")),
            "xi|an 应补出西安市/西安的: {xian_texts:?}"
        );

        // 空白不是拼音：整体拒绝（撇号是唯一允许的分隔符）。
        let spaced =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "xi an", 8, &[], &[], &[]);
        assert!(spaced.is_empty(), "非拼音字符必须整体拒绝: {spaced:?}");
    }

    #[test]
    fn query_pinyin_prefix_completions_gaoxing_longer_code_and_exclude() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");
        let plain =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "gaoxing", 2, &[], &[], &[]);
        let apostrophe =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "gao'xing", 2, &[], &[], &[]);
        assert_eq!(plain, apostrophe, "gao'xing 与 gaoxing 前缀补全须一致");
        assert!(
            !plain.is_empty(),
            "实库应对 gaoxing 给出更长码扩展（库无则本断言失败）"
        );
        for item in &plain {
            assert!(
                item.text.chars().count() >= 2,
                "补全文案宜为词级: {}",
                item.text
            );
            assert_eq!(
                item.source,
                PrefixCompletionSource::Lexicon,
                "没有个人线索时只能来自静态词库"
            );
            assert!(
                item.score >= f32::from(PREFIX_COMPLETION_MIN_FREQ),
                "静态补全必须过词频下限: {} / {}",
                item.text,
                item.score
            );
            assert!(
                item.code.starts_with("gaoxing") && item.code.len() > "gaoxing".len(),
                "code 必须是完整更长的拼音码: {}",
                item.code
            );
        }
        let excluded = plain[0].text.clone();
        let filtered = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "gaoxing",
            2,
            &[excluded.clone()],
            &[],
            &[],
        );
        assert!(
            texts(&filtered).iter().all(|t| *t != excluded),
            "exclude 文案不得再出现: {filtered:?}"
        );
    }

    #[test]
    fn query_pinyin_prefix_completions_prefers_personal_layer() {
        let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
            eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
            return;
        };
        let engine = DecodeEngine::new();
        engine
            .load_dict(dir.to_str().expect("utf8 dict path"))
            .expect("load dict");

        // 音节边界正确 + 完整码更长 → 必须压过静态高频「中国人」排第一。
        let personal = vec![PersonalSuggestion {
            key: "zhongguorenminyinhang".into(),
            surface: "中国人民银行".into(),
        }];
        let items = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhongguo",
            2,
            &[],
            &personal,
            &[],
        );
        assert_eq!(items[0].text, "中国人民银行", "个人层必须优先: {items:?}");
        assert_eq!(items[0].source, PrefixCompletionSource::History);
        assert!(items[0].score > f32::from(u16::MAX));
        assert_eq!(items[0].code, "zhongguorenminyinhang");

        // 音节边界错误（zhong|guo ≠ zhong|gu）→ 个人层也不得放行。
        let mismatched = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhonggu",
            2,
            &[],
            &personal,
            &[],
        );
        assert!(
            texts(&mismatched).iter().all(|t| *t != "中国人民银行"),
            "个人层同样要过节流: {mismatched:?}"
        );

        // 排除集对个人层同样生效。
        let excluded = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhongguo",
            2,
            &["中国人民银行".to_string()],
            &personal,
            &[],
        );
        assert!(
            texts(&excluded).iter().all(|t| *t != "中国人民银行"),
            "个人层不得绕过 exclude: {excluded:?}"
        );
    }

    #[test]
    fn query_pinyin_prefix_completions_applies_frequency_floor() {
        // 受控词库：同前缀下同时有高频长词、低频长词、以及同音节数（非补全）的词。
        let trie = build_syllable_trie();
        let rows = [
            ("zhongguo", "中国", 30_000_u16),
            ("zhongguoren", "中国人", 40_000),
            ("zhongguoyinhang", "中国银行", 25_000),
            // 低于下限的长词：词频证据不足，不得占建议槽。
            ("zhongguorenmin", "中国人民", 900),
        ];
        let entries: Vec<auri_lexical::LexEntry> = rows
            .iter()
            .map(|(pinyin, text, freq)| {
                let lens: Vec<usize> =
                    kernel::foundation::syllables::split_syllables(&trie, pinyin)
                        .iter()
                        .map(|s| s.len())
                        .collect();
                auri_lexical::LexEntry::new(*pinyin, *text, *freq).with_syllables(&lens)
            })
            .collect();
        let engine = DecodeEngine::new();
        engine.install_dict_for_test(DictHandle::from_entries(entries).unwrap());

        let items =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "zhongguo", 3, &[], &[], &[]);
        let got = texts(&items);
        assert!(!got.contains(&"中国"), "同音节数不是补全: {got:?}");
        assert!(
            !got.contains(&"中国人民"),
            "低于词频下限的长词必须过滤（PREFIX_COMPLETION_MIN_FREQ）: {got:?}"
        );
        assert_eq!(got, vec!["中国人", "中国银行"], "静态层按词频降序: {got:?}");

        // 个人层不受下限约束：用户自己用过就有效。
        let personal = vec![PersonalSuggestion {
            key: "zhongguorenmin".into(),
            surface: "中国人民".into(),
        }];
        let with_personal = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhongguo",
            3,
            &[],
            &personal,
            &[],
        );
        assert_eq!(
            with_personal[0].text, "中国人民",
            "个人层必须排在静态层之前: {with_personal:?}"
        );
        assert_eq!(with_personal[0].source, PrefixCompletionSource::History);
    }

    #[test]
    fn query_pinyin_prefix_completions_uses_context_but_never_overrides_personal() {
        // 受控词库：两条都过词频下限，「中国人」词频更高（WM 秩基线在前）。
        let trie = build_syllable_trie();
        let rows = [
            ("zhongguoren", "中国人", 40_000_u16),
            ("zhongguoyinhang", "中国银行", 25_000),
        ];
        let entries: Vec<auri_lexical::LexEntry> = rows
            .iter()
            .map(|(pinyin, text, freq)| {
                let lens: Vec<usize> =
                    kernel::foundation::syllables::split_syllables(&trie, pinyin)
                        .iter()
                        .map(|s| s.len())
                        .collect();
                auri_lexical::LexEntry::new(*pinyin, *text, *freq).with_syllables(&lens)
            })
            .collect();
        let engine = DecodeEngine::new();
        engine.install_dict_for_test(DictHandle::from_entries(entries).unwrap());

        // 无上文（或无 bigram 模型）：纯词频序。
        let plain =
            PhoneticOps::query_pinyin_prefix_completions(&engine, "zhongguo", 2, &[], &[], &[]);
        assert_eq!(
            texts(&plain),
            vec!["中国人", "中国银行"],
            "无上文时必须保持 WM 秩（词频降序）"
        );

        // 上文「最大」的后继含「中国银行」→ 静态层内按搭配加权上浮到首位。
        let bigram = BigramModel::from_counts(&[("最大", "中国银行", 5)]);
        assert_eq!(
            bigram
                .predict_next("最大", 8)
                .into_iter()
                .next()
                .map(|(t, _)| t),
            Some("中国银行".to_string()),
            "受控 bigram 必须给出该后继"
        );
        *engine.bigram.write().unwrap() = Some(bigram);

        let context = vec!["最大".to_string()];
        let boosted = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhongguo",
            2,
            &[],
            &[],
            &context,
        );
        assert_eq!(
            texts(&boosted),
            vec!["中国银行", "中国人"],
            "上文搭配命中必须把该词抬到静态层首位: {boosted:?}"
        );

        // 个人层仍压过被上浮的静态候选（层间距 > 搭配加权）。
        let personal = vec![PersonalSuggestion {
            key: "zhongguorenmin".into(),
            surface: "中国人民".into(),
        }];
        let with_personal = PhoneticOps::query_pinyin_prefix_completions(
            &engine,
            "zhongguo",
            3,
            &[],
            &personal,
            &context,
        );
        assert_eq!(
            with_personal[0].text, "中国人民",
            "上文加权不得翻转个人层优先: {with_personal:?}"
        );
        assert_eq!(with_personal[0].source, PrefixCompletionSource::History);
    }

    #[test]
    fn prefix_context_successors_skips_ascii_and_dedupes() {
        let bigram = BigramModel::from_counts(&[
            ("最大", "中国银行", 5),
            ("最大", "中国人", 3),
            ("峰值", "中国人", 4),
        ]);
        // ASCII 上文不进 bigram 词表查询；中文词去重且远→近累加。
        let ctx = vec!["最大".to_string(), "abc".to_string(), "峰值".to_string()];
        let out = prefix_context_successors(Some(&bigram), &ctx);
        assert_eq!(
            out.iter().filter(|s| *s == "中国人").count(),
            1,
            "去重: {out:?}"
        );
        assert!(out.iter().any(|s| s == "中国银行"), "{out:?}");
        // 无模型 / 无上文 → 空（排序退回纯词频）。
        assert!(prefix_context_successors(None, &ctx).is_empty());
        assert!(prefix_context_successors(Some(&bigram), &[]).is_empty());
    }

    #[test]
    fn query_pinyin_prefix_completions_rejects_non_ascii_query() {
        let engine = DecodeEngine::new();
        let empty = PhoneticOps::query_pinyin_prefix_completions(&engine, "高兴", 2, &[], &[], &[]);
        assert!(empty.is_empty());
    }

    /// 用户权重全链路 u32：>65535 的权重必须**原值**落进 Store 并能在重启后读回。
    ///
    /// 历史缺陷（评审四.3）：持久化层为 u16，70000 要么被裸 `as` 回绕成 4464，
    /// 要么被 `min` 饱和到 65535 —— 两者都会在重启后丢掉增量。
    #[test]
    fn add_user_word_freq_over_u16_is_preserved() {
        let engine = DecodeEngine::new();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(UserDictStore::open(dir.path()).unwrap());
        *engine.userdict.store_slot().write().unwrap() = Some(Arc::clone(&store));
        engine.add_user_word("ce", "测", 70_000);
        let e = store
            .entries()
            .into_iter()
            .find(|e| e.text == "测")
            .expect("词条应存在");
        assert_eq!(e.weight, 70_000, ">65535 的用户权重不得被截断");

        // 关闭重开（快照 + WAL 走真实持久化路径）后仍须是 70_000。
        store.flush().unwrap();
        drop(store);
        drop(engine);
        let reopened = UserDictStore::open(dir.path()).unwrap();
        let e = reopened
            .entries()
            .into_iter()
            .find(|e| e.text == "测")
            .expect("重启后词条应存在");
        assert_eq!(e.weight, 70_000, "重启后权重不得被压回 u16 上限");
    }
}
