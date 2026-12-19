use std::cell::RefCell;

use std::collections::{HashMap, HashSet};

use std::time::Instant;

use kernel::foundation::candidate::{CandidateSource, ReplacementKind, SentenceAxis};

use kernel::protocol::pipeline::ScoreVector;

use kernel::protocol::query::{CorrectionKind, CorrectionPolicy};

use crate::channel::{qwerty_physical_distance, ChannelLogLik, PhoneticCostMatrix};

use crate::delta::DeltaLayer;

use crate::ngram::{BigramModel, OOV_LN};

/// ★ 2026-08-19：残键尾终态扣分——末跨度无法被完整音节切分覆盖（如 che|n 的
///   "n"）时扣分，保证用户刚完成的完整音节解释优先（"chen"→陈 > "che|n"→车嗯；
///   标准拼音 IME 尾锚语义）。只在终态排序生效，不参与 Beam 剪枝。
const INCOMPLETE_TAIL_PENALTY: f64 = 2.0;

/// 候选视窗的**桶配额**（Bucket Quota）——候选编排配额的**唯一来源**。
///
/// 编排顺序即优先级（装配点见 `ViterbiDecoder::decode`）：
///
/// | 桶 | 内容 | 判据 | 配额字段 |
/// | --- | --- | --- | --- |
/// | B1 | 槽 0：全长整词或一条全长句（提交锁定） | `consumed_end == len` | 至多 1 条 |
/// | B1b | 全长同音整词 | `consumed_end == len ∧ word_count == 1`，槽 0 之外 | 整词查询时并入同一条序，见 [`FULL_HOMOPHONE_CAP`] |
/// | B1c | 末音节模糊备选 | 仅末音节 Fuzzy 的全长多词句 | 1 条 |
/// | B1d | 残键预测补全备选 | 槽 0 含预测边（`Prefix` / `TailCompletion`）且 `word_count > 1` | [`TAIL_COMPLETION_WORDS_PER_SPAN`] |
/// | B2 | 真词阶梯 | `consumed_end < len ∧ word_count == 1`，按覆盖音节数降序 | [`per_tier`](Self::per_tier) 每档 |
/// | B3 | 首字档 | 首音节单字（`word_count == 1 ∧ num_chars == 1`） | 不限额（`max_results` 兜底） |
///
/// **契约**：全长句 → 真词阶梯 → 首字。多词拼接句**不进入**候选视窗，但 B1c
/// （受控末音节模糊）与 B1d（同一残键的其它补全）例外。
/// B1b 是短输入（`haoshi`→好事/耗时/好使）的必要召回：无前缀阶梯时若只留槽 0，
/// 同码其它整词会被首字档淹没，上下文（如「最大」+`haoshi`→「耗时」）无法点选/Tab。
#[derive(Debug, Clone, Copy)]
struct BucketQuota {
    /// **B1b**：全长同音整词（不含槽 0）条数上限。
    full_alts: usize,
    /// **B2**：每个音节跨度档保留的真词条数。
    ///
    /// 允许同跨度真词竞争（`jiangsu` → 江苏/降速/讲诉），但必须有界：`shi` 这类
    /// 高频音节上同跨度真词可达十几个，无界展开会把首字档挤出候选窗。
    per_tier: usize,
    /// **B3**：首字档条数上限（含词典补充查询）。
    ///
    /// 不限额时会把 `query_layered_exact(..., 64)` 的生僻字全推进视窗，
    /// 物化/IBus 绘制拖垮 16ms 交互预算；翻页池仍可由宿主在已发列表内滑动。
    first_syl: usize,
}

impl Default for BucketQuota {
    fn default() -> Self {
        Self {
            full_alts: 7,
            per_tier: 3,
            first_syl: 36,
        }
    }
}

/// 整词查询的同一条分数序上限：5 页 × 常见最大每页 9 条。
///
/// 槽 0 已是盖住整段的词典词时，精确词和模糊词都从这条序里取。
/// 顺序仍是整词、前缀词、首字。前缀阶梯不因整词查询而取消。
/// 长句（槽 0 是拼接句）走同一套三段。
const FULL_HOMOPHONE_CAP: usize = 45;

/// 原子音节单字档：已见 prefix→字 bigram 的软加成。
///
/// 必须小于同音节高频档的典型词频间距（约 0.05–0.15），只能微调「我→的」
/// 这类搭配，不能让生僻已见对压过「有/又/由」。
const ATOMIC_SEEN_BIGRAM_BOOST: f64 = 0.08;

/// Decoder 侧窗口/上限策略：集中管理简拼、补全和模糊展开的局部窗口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderWindowPolicy {
    pub mixed_abbrev_key_cap: usize,
    pub mixed_abbrev_words_per_key: usize,
    pub max_mixed_abbrev_sites: u8,
    pub tail_max_head_syllables: usize,
    pub tail_words_per_span: usize,
    pub max_prefix_completions: usize,
    pub max_prefix_completion_bytes: usize,
    pub max_fuzzy_span_keys: usize,
}

impl DecoderWindowPolicy {
    pub const DEFAULT: Self = Self {
        mixed_abbrev_key_cap: 64,
        mixed_abbrev_words_per_key: 4,
        max_mixed_abbrev_sites: 4,
        tail_max_head_syllables: 6,
        tail_words_per_span: 8,
        max_prefix_completions: 16,
        max_prefix_completion_bytes: 4,
        max_fuzzy_span_keys: 16,
    };
}

impl Default for DecoderWindowPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

const DECODER_WINDOWS: DecoderWindowPolicy = DecoderWindowPolicy::DEFAULT;

/// 简拼+全拼混输的直接整词通道最多保留的规范拼音假设数。
///
/// 该通道独立于句子 Beam：`nhao` 必须能由 `n`(简拼) + `hao`(全拼)
/// 直接形成 `nihao`，不能依赖「你」先进入单字 Beam 后再碰巧拼回整词。
const MIXED_ABBREV_KEY_CAP: usize = DECODER_WINDOWS.mixed_abbrev_key_cap;

/// 一条混输假设里最多展开几处声母。
///
/// 代价是各处合法音节数的乘积，不是展开后的字节数。超过此数的假设不再继续
/// 展开；64 条假设上限仍然有效。
const MAX_MIXED_ABBREV_SITES: u8 = DECODER_WINDOWS.max_mixed_abbrev_sites;

/// 句尾未闭合音节向前回看的已完成音节数。更长的词靠完整全拼精确命中。
const TAIL_COMPLETION_MAX_HEAD_SYLLABLES: usize = DECODER_WINDOWS.tail_max_head_syllables;

/// 每个句尾跨度保留的补全词条数。长前缀的子树很小，这个窗口够用。
const TAIL_COMPLETION_WORDS_PER_SPAN: usize = DECODER_WINDOWS.tail_words_per_span;

/// Fuzzy 的微小 tie-breaker：Fuzzy 是合法的发音等价输入，不应被 Typo 保护过滤；
/// 仅在 LM 完全打平时让 Exact 略占优。
const FUZZY_TIE_BREAK_NLL: f64 = 0.1;

/// Typo 保护阈值：对词频做逐字长度归一，而不是直接比较原始词频。
///
/// 2 字常用词与 4 字常用词的原始词频分布跨度很大；直接用固定 freq 门槛
/// 会系统性保护短词、放过长词。保护分数 = `ln(freq+1) + 0.5 × 字数`，
/// 只用于“输入是否已经足够像用户意图”的保护判断，不参与 Exact/Correction 排序。
const PROTECTION_MIN_SCORE: f64 = 10.0;

/// Long input typo is enabled per local span, with bounded query/edge work per lattice column.
const CORRECTION_MAX_SPAN_BYTES: usize = kernel::foundation::syllables::MAX_SYLLABLE_LEN;

/// P1: raw ANSI key-distance cutoff for same-length substitutions.
/// 1.15 allows the 1.00 / 1.03 / 1.12 bands and rejects d↔t (2.02).
const CORRECTION_MAX_QWERTY_DISTANCE: f64 = 1.15;

/// P3 PhraseRecovery: one-edit, multi-character phrase lane.
const PHRASE_RECOVERY_MIN_BYTES: usize = 4;

#[inline]
fn correction_span_allowed(span_len: usize) -> bool {
    span_len > 0 && span_len <= CORRECTION_MAX_SPAN_BYTES
}

/// 残键整段 prefix 补全最多保留的边数。`query_layered_prefix` 在多包合并时
/// 可能返回 64 条，全部展开会把 `zho` 这类输入推出 16ms 预算；只取 rank 前 16 条，
/// 面板仍由简拼单字/其它 lane 补足。
const MAX_PREFIX_COMPLETIONS: usize = DECODER_WINDOWS.max_prefix_completions;

/// 整段 prefix 补全最多补多少字节（约 1–2 个音节）。`zh` → `之后`(4) 保留；
/// `zhangjie` 这类长人名补 6 字节，既不可能是首屏意图，也会拖长词打分。
const MAX_PREFIX_COMPLETION_BYTES: usize = DECODER_WINDOWS.max_prefix_completion_bytes;

/// 简拼补全字节税见 [`PhoneticCostMatrix::abbrev_fill_nll`]（T2 `c_abbrev`）。
use crate::types::DictEntry;

use auri_lexical::dict_handle::DictHandle;

use auri_lexical::QueryQuality;

use kernel::foundation::decode_policy::{complete_parse_counts, is_atomic_syllable};

use kernel::foundation::fuzzy::FuzzyMatcher;

use kernel::foundation::syllables::{SyllableTrie, SYLLABLES};

/// 全句替换轴开关（首字轴 × 末词轴）。
///
/// 默认全开；`last_word = false` 时仍允许 `cross` 生成双替换，但不单独
/// 输出 `(identity, alt)` 末词候选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplacementPolicy {
    pub first_char: bool,
    pub last_word: bool,
    pub cross: bool,
}

impl Default for ReplacementPolicy {
    fn default() -> Self {
        Self {
            first_char: true,
            last_word: true,
            cross: true,
        }
    }
}

/// Viterbi 解码配置（引擎内部固化，由 `CoreConfig` 注入）
#[derive(Debug, Clone, Copy)]
pub struct DecodeConfig {
    /// 最大音节跨度（Syllable Limit，默认 12）
    pub max_syllable_beam: usize,
    /// Beam 宽度（每音节位置保留的最优前序路径数，默认 64）。
    ///
    /// 交互预算约 16ms：release 下 `jiangsusheng` 全量 decode 实测
    /// beam32≈10ms / 64≈20ms / 256≈73ms。默认 64 为召回与时延折中；
    /// 更长输入由 [`effective_beam_width`] 按候选边预算再收紧。
    pub beam_width: usize,
    /// 长度归一化指数 LengthNormAlpha（默认 0.75）
    pub length_norm_alpha: f64,
    /// 诊断：在 DP 状态中保留完整词序列（默认 false；生产关闭，避免额外分配）。
    pub capture_words: bool,
    /// 首字替代使用统一 BaseScorer 真分，而不是 legacy `top - 1e-3`。
    /// 需要 `capture_words` 或调用方显式保留 words；默认 false 保持旧行为。
    pub true_alternative_score: bool,
    /// 用户词典规模惩罚 F1。
    /// 格子/单元测试默认 **false**（隔离夹具）；生产由 `CoreConfig`（默认 true）经 decode_service 注入。
    pub user_dict_size_penalty: bool,
}

impl Default for DecodeConfig {
    fn default() -> Self {
        Self {
            max_syllable_beam: 12,
            beam_width: 64,
            length_norm_alpha: 0.75,
            capture_words: false,
            true_alternative_score: false,
            user_dict_size_penalty: false,
        }
    }
}

/// AURI_DEBUG 下的格子阶段计时；关闭时不读时钟。
struct PhaseTimer {
    last: Option<Instant>,
    spans: Vec<(&'static str, u128)>,
}

impl PhaseTimer {
    fn start() -> Self {
        Self {
            last: kernel::diagnostics::debug_timing_enabled().then(Instant::now),
            spans: Vec::new(),
        }
    }

    fn mark(&mut self, name: &'static str) {
        if let Some(last) = self.last {
            let now = Instant::now();
            self.spans
                .push((name, now.duration_since(last).as_micros()));
            self.last = Some(now);
        }
    }

    fn emit(
        &self,
        path: &str,
        input_len: usize,
        cols: usize,
        rebuild_from: usize,
        candidates: &[Vec<LatticeCandidate>],
    ) {
        if self.last.is_none() {
            return;
        }
        let edges: usize = candidates.iter().map(Vec::len).sum();
        let mut line = format!(
            "lattice[{path}]: len={input_len} cols={cols} rebuild_from={rebuild_from} edges={edges}"
        );
        for (name, us) in &self.spans {
            line.push_str(&format!(" {name}={us}us"));
        }
        kernel::diagnostics::emit_timing(&line);
    }
}

/// 按输入长度 / 边界列数收紧 beam，守住按键→候选 ≈16ms。
///
/// `config_beam` 为配置上限；返回值 ∈ `[1, config_beam]`。
/// 短语未见搭配时，用末尾词上见过的搭配。最长的末尾优先。
fn collocation_ln(model: &BigramModel, prev_word: &str, next_word: &str) -> (f64, bool) {
    (
        model.ln_prob(prev_word, next_word),
        model.is_seen(prev_word, next_word),
    )
}

/// 单次解码允许展开的 DP 状态预算（与词典规模无关的硬上限）。
///
/// 模型：第 `j` 列的工作量是 `|C_j| · B_j`，其中 `C_j` 是本列候选边、`B_j` 是
/// 前序 beam。把全串总量钳在 `Σ|C_j| · B ≤ S`，取 `B = ⌊S / Σ|C_j|⌋` 即得
/// 「边多则束窄、边少则束宽」的确定性调度。`S` 由 16ms 交互帧反推：
/// 单状态（展开 + 剪枝摊分）约 0.25µs，`26_000 × 0.25µs ≈ 6.5ms`，留给
/// 词表查询/结果组装约 9ms。词典增长使 `Σ|C_j|` 变大时，束宽自动下降，
/// 不会像固定束宽那样线性拖长尾延迟。
const DP_EXPANSION_BUDGET: usize = 26_000;

/// 预算再紧也保留的最小束宽：低于 6 时多词整句容易被高频单字链挤掉。
const DP_BEAM_FLOOR: usize = 6;

/// Keep typo hypotheses visible when high-frequency exact homophones fill the adaptive beam.
const MAX_CORRECTION_BEAM_RESERVE: usize = 8;

/// 模糊音解码配置（音节级匹配器 + 音位代价矩阵）
///
/// 模糊边（Fuzzy Edge）在**音节切分后**按单音节跨度展开：对同一字节跨度
/// 附加模糊拼音解释，命中词典则附加信道罚分（[`PhoneticCostMatrix`]），
/// 实现「精确优先」且不改写输入（无索引偏移）。
#[derive(Debug, Clone, Copy)]
pub struct FuzzyDecodeConfig<'a> {
    /// 音节级模糊匹配器（构建时预计算变体表）
    pub matcher: &'a FuzzyMatcher,
    /// 音位信道代价矩阵（含温度）
    pub costs: PhoneticCostMatrix,
}

impl<'a> FuzzyDecodeConfig<'a> {
    /// 由历史扁平 `δ_fuzzy` 构造（软声母单步 = `|δ|`）。
    #[inline]
    pub fn from_penalty(matcher: &'a FuzzyMatcher, penalty: f64) -> Self {
        Self {
            matcher,
            costs: PhoneticCostMatrix::from_legacy_penalty(penalty),
        }
    }
}

/// 简拼边解码配置（`TraversalKind::Abbreviation`）
///
/// 简拼不是另一种 Normalizer：在 Lattice 上与全拼跨度并发，单字母（及 zh/ch/sh）
/// 作为声母假设，命中单字完整音节后由 Viterbi/LM 裁决。惩罚分保证精确全拼优先。
/// FullPinyin 默认启用；Shuangpin 不启用。
#[derive(Debug, Clone, Copy)]
pub struct AbbrevDecodeConfig {
    /// 简拼边惩罚分 δ_abbrev（负分；默认 -3.0）。
    /// `with_abbreviation` 将其写入 [`PhoneticCostMatrix::abbrev_nll`]（绝对 NLL）。
    pub penalty: f64,
    /// 每个声母最多取的单字完整音节数（有界，避免 query_initials 全表）
    pub per_initial: usize,
    /// 纯简拼整词种子：每个 abbrev key 最多注入的多字词数
    pub wholes: usize,
}

impl Default for AbbrevDecodeConfig {
    fn default() -> Self {
        Self {
            penalty: -3.0,
            per_initial: 16,
            wholes: 16,
        }
    }
}

/// 纠错边解码配置（§6.1 / §6.7：CorrectionHypothesis 边）
///
/// 纠错边在音节切分后按单音节跨度展开：对同一字节跨度生成**有界编辑变体**
/// （TypoCorrection Levenshtein d≤1 + Transposition 相邻置换 ≤1），命中词典
/// 则附加惩罚分 `δ_correction`（负分）——「精确优先」且不改写输入、无索引偏移。
/// `CorrectionPolicy` 默认全 false（`typo_correction=false`）= 关停 → 与 P2 一致。
#[derive(Debug, Clone, Copy)]
pub struct CorrectionDecodeConfig {
    /// 纠错策略（协议 `CorrectionPolicy`；`typo_correction=false` 即关停）
    pub policy: CorrectionPolicy,
    /// 纠错边惩罚分 δ_correction（负分；默认 -3.0，可由 `CoreConfig` 调整）。
    /// `with_correction` 写入 [`PhoneticCostMatrix::correction_nll`]（绝对 NLL）。
    pub penalty: f64,
}

/// 评分权重（λ）—— 运行时注入（§4.2 ScoreFusion；P3-B λ 运行时化）
///
/// 默认值与 P2 硬编码 const 完全一致 → λ=默认 时解码逐字段一致（A/B 基线）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreWeights {
    /// 词频对数概率权重 λ₁（默认 0.6）
    pub freq: f64,
    /// Bigram 条件概率权重 λ₂（默认 1.2）
    pub bigram: f64,
    /// 上下文命中奖励 λ₄（默认 0.8）
    pub ctx_bonus: f64,
    /// 长度归一化分子中的 UnigramBonus 常数（默认 2.0）
    pub unigram_bonus: f64,
    /// 词边界惩罚 λ_word（每多切一词的归一化扣分；默认 0.5）
    pub word_boundary_penalty: f64,
    /// 语料规模估计 —— 将 `ln(freq)` 折算为负的 log 概率（默认 1_000_000）
    pub corpus_size: f64,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            freq: 0.6,
            bigram: 1.2,
            ctx_bonus: 0.8,
            unigram_bonus: 2.0,
            word_boundary_penalty: 0.5,
            corpus_size: 1_000_000.0,
        }
    }
}

impl ScoreWeights {
    /// 词的对数概率（负值）：`λ₁·ln(freq / CORPUS_SIZE)`
    #[inline]
    pub fn unigram_log_prob(&self, freq: u16) -> f64 {
        self.freq * ((freq.max(1) as f64).ln() - self.corpus_size.ln())
    }
}

/// 本列路径 `raw`（语言分 + 信道）累积质量之外可丢掉的尾部。不是后验误剪上界。
const MASS_PRUNE_EPSILON: f64 = 1e-3;

/// 质量再陡也至少留这么多条，且不超过当列束宽。
const MASS_PRUNE_MIN: usize = 4;

#[derive(Clone, Hash, PartialEq, Eq)]
struct TailCompletionKey {
    typed: String,
    head_len: usize,
    residual: String,
    limit: usize,
}

pub struct ViterbiDecoder<'a> {
    dict: &'a DictHandle,
    delta: Option<&'a DeltaLayer>,
    bigram: Option<&'a BigramModel>,
    trie: &'a SyllableTrie,
    /// 上下文历史（最近上屏的词，用于加权）
    context: &'a [String],
    /// 条件重解码前置词（若指定，作为 DP 初始状态计算首词 Bigram 转移概率）
    prefix_word: Option<&'a str>,
    /// 解码配置（音节上限 / Beam 宽度 / 长度归一化指数）
    config: DecodeConfig,
    /// 首字轴 × 末词轴开关。
    replacement: ReplacementPolicy,
    /// 是否允许本次解码生成“前缀锚定”补全路径（子解码关闭，避免递归）。
    allow_prefix_anchor: bool,
    /// 模糊音解码配置（None = 不启用模糊边）
    fuzzy: Option<FuzzyDecodeConfig<'a>>,
    /// 纠错边解码配置（None = 不展开纠错边）
    correction: Option<CorrectionDecodeConfig>,
    /// P2: same-length substitution raw ANSI key-distance cutoff.
    qwerty_max_distance: f64,
    /// 简拼边解码配置（None = 不展开 Abbreviation 假设）
    abbrev: Option<AbbrevDecodeConfig>,
    /// 音位信道矩阵（Fuzzy Soft/Hard + 绝对 Abbrev/Correction）
    channel_costs: PhoneticCostMatrix,
    /// 评分权重（λ；默认 = P2 硬编码值）
    weights: ScoreWeights,
    /// 用户词典可见 UPSERT 条数（规模惩罚 \(N\)；无 delta 时为 0）
    user_size_penalty_n: usize,
    /// D6 LatencyBudget：解码 deadline（µs；0 = 不设限）
    latency_budget_us: u64,
    /// D6 LatencyBudget：解码开始时点（内部由 decode_* 设置）
    decode_start: RefCell<Option<Instant>>,
    /// 尾部补全查询缓存：同一跨度/head 解析的 filtered 结果复用。
    tail_completion_cache: RefCell<HashMap<TailCompletionKey, Vec<DictEntry>>>,
}

/// 全句替换候选的统一结果：首字轴 × 末词轴。
#[derive(Debug, Default, Clone)]
struct FullSentenceReplacements {
    last_word: Option<SentenceResult>,
    first_char: Vec<SentenceResult>,
    cross: Vec<SentenceResult>,
}

#[derive(Debug, Clone)]
pub struct SentenceResult {
    pub text: String,
    /// 诊断：路径词序列。仅在 `DecodeConfig.capture_words` 开启时非空。
    pub words: Vec<String>,
    pub score: f64,
    /// 该结果覆盖的音节数（consumed syllable count）
    pub syllable_count: usize,
    /// 来源：首词为用户词 → UserDict；否则 Viterbi（多路合并元数据）
    pub source: CandidateSource,
    /// 路径中的词数（1 = 整词命中，≥2 = 多词拼接）
    pub word_count: usize,
    /// Byte offset into `pinyin` covered by this path (ASCII: == char offset).
    pub consumed_end: usize,
    /// 键入串上每个音节的结束字节。组合路径和用户词没有码元读音时，预编辑靠它切分。
    pub syllable_ends: Vec<usize>,
    /// 路径上第一个词的结束字节（相对本次解码输入）。整词路径等于 `consumed_end`。
    pub head_end: usize,
    /// 路径上第一个词的汉字数。会话据此从整句切出默认段。
    pub head_chars: usize,
    /// True if any lattice word on the path has han_len ≥ 2.
    pub has_multi_char_word: bool,
    /// Han length of the longest word on the path (Exact vs ExactAlt).
    pub max_han: usize,
    /// Every word-transition on the path was a Seen Bigram (vacuous if wc≤1).
    pub all_transitions_seen: bool,
    /// Min Seen Bigram ln among path transitions; +∞ if no transitions.
    pub min_seen_bigram_ln: f64,
    /// Stage C ConfidentSingles (Seen→τ or backoff Top-N).
    pub singles_confident: bool,
    /// 显示读音（§6.4 决策 A）：精确整词只在盖住整个输入时填充。
    /// 模糊整词（含词阶前缀）也留下词条原文，面板再标成「江苏省(shěng)」。
    /// 组合/拼接路径、原始拼音兜底、形码产物（无码元表）恒为 `None`。
    pub reading: Option<String>,
    /// 路径含模糊边。模糊候选只保留精确词条（`word_count == 1`），
    /// 含模糊边的组合路径在展开时丢弃。
    pub has_fuzzy_edge: bool,
    /// 路径至少包含一条精确词典边（Exact）。
    pub has_exact_edge: bool,
    /// 路径至少包含一条 TypoCorrection / Transposition 边。
    pub has_correction_edge: bool,
    /// 路径含解码器侧**预测性补全**（`Prefix` / `TailCompletion`）。
    ///
    /// 这类路径的来源仍是 `CandidateSource::Jianpin`（预测性，不参与 Exact
    /// 锚点/救援），但它不是用户输入的简拼假设。长句阶梯的 `jianpin_input`
    /// 判定据此区分“真简拼输入”与“全拼 + 残键补全”，避免后者被跳过阶梯后
    /// 只剩槽 0（`wans` → `完善`，丢掉 `万岁`）。
    pub has_prediction_edge: bool,
    /// 路径上有用户词。候选窗为这样的整句多留一条，供记忆加分。
    pub contains_user_word: bool,
    /// 路径上有最近提交过的词。候选窗同样多留一条，不改槽 0。
    pub contains_recent_word: bool,
    /// 分项分（§4.2 ScoreVector；Stage C 中间产物，P3-B 生产化）——
    /// base_lm = 未归一化 LM 对数似然；fusion = 归一化总分；confidence = sigmoid(fusion)
    pub score_vector: ScoreVector,
    /// 首字 × 末词生成器给整句打的轴标签；默认值表示未归族。
    pub sentence_axis: SentenceAxis,
}

impl SentenceResult {
    /// 边类型优先级：Exact > Fuzzy > Correction；用于同一文本多路径去重。
    pub fn provenance_rank(&self) -> u8 {
        if self.has_correction_edge {
            1
        } else if self.has_fuzzy_edge {
            2
        } else if self.has_exact_edge {
            3
        } else {
            0
        }
    }
}

/// 能否用于增量 decode 的语义身份（不含 writeback revision）
///
/// `same fingerprint ⇒ same prefix decoder semantics`（非全部运行时状态逐位相同）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheValidityIdentity {
    /// Static lexicon base generation
    pub base_generation: u64,
    /// Engine static-delta overlay generation
    pub static_delta_generation: u64,
    /// 用户 `DeltaLayer::mutation_epoch`
    pub user_delta_epoch: u64,
    /// Decoder-visible policy fingerprint（abbrev/fuzzy/correction/beam/weights/…）
    pub policy_fingerprint: u64,
}

/// 写回身份：结果能否写回 Session EditCache（防交错 overwrite）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheWriteGuard {
    pub cache_revision: u64,
}

/// A12：上一轮 decode 的内部状态缓存（尾删 / 字母追加增量复用）
///
/// 索引不变量：`boundary[j] ↔ candidates[j] ↔ best[j]`；列 0 为 synthetic origin
///（`candidates[0]` 恒空）。追加路径见 `decode_append_incremental`。
#[derive(Debug, Clone, Default)]
pub struct EditCache {
    /// 上一轮输入（canonical letter bytes，已剥 `'`）
    pub pinyin: String,
    /// 能否用于 decode（词典世代 + policy）
    pub validity: CacheValidityIdentity,
    /// 写回世代（Session 单写者下单调递增）
    pub write_guard: CacheWriteGuard,
    /// 音节边界（含 0 与 n）
    boundaries: Vec<usize>,
    /// 每边界最少音节数（与 boundaries 对齐）
    min_syl: Vec<usize>,
    /// 标记普通解码边界；false 项是仅供 typo 搜索使用的节点。
    regular_boundaries: Vec<bool>,
    /// 每边界候选表（列 0 恒空）
    candidates: Vec<Vec<LatticeCandidate>>,
    /// 每边界 Beam DP 表（best[pos] 与 boundaries[pos] 对齐）
    best: Vec<Vec<DpState>>,
    /// 生成该缓存时，完整输入是否处于 Typo 保护态。
    protected: bool,
}

impl EditCache {
    /// 边界/列数量（含 origin）
    pub fn column_count(&self) -> usize {
        self.boundaries.len()
    }

    /// 旧末列下标（`boundaries.len() - 1`）；空缓存为 0
    pub fn old_final_column(&self) -> usize {
        self.boundaries.len().saturating_sub(1)
    }

    /// CacheValidityIdentity 是否与当前环境一致（pinyin 另检）
    pub fn validity_matches(&self, expected: &CacheValidityIdentity) -> bool {
        self.validity == *expected
    }

    /// 写入 validity / write_guard（服务层 stamp）
    pub fn stamp(&mut self, validity: CacheValidityIdentity, cache_revision: u64) {
        self.validity = validity;
        self.write_guard = CacheWriteGuard { cache_revision };
    }
}

/// 字母追加增量不可用原因（诊断 / counters）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendFallbackReason {
    NotAnAppend,
    InvalidAppendInput,
    LongInputQualityFloor,
    PrefixNotReusable,
    CacheInvalid,
    /// 完整输入从“非保护”变成“Typo 保护”或反向；缓存列里的 Typo 边已过期。
    ProtectionChanged,
}

/// 字母追加增量尝试结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendAttempt {
    /// `[0, rebuild_from)` 不可变复用；`[rebuild_from, end)` 重建
    Reused {
        rebuild_from: usize,
    },
    Fallback(AppendFallbackReason),
}

/// `certify_append_rebuild_from` 产出：复用起点 + 已收集的边界三元组。
struct AppendRebuildPlan {
    rebuild_from: usize,
    boundaries: Vec<usize>,
    min_syl: Vec<usize>,
    regular_boundaries: Vec<bool>,
}

/// DP 状态（Beam 中的一条路径）
#[derive(Debug, Clone)]
struct DpState {
    /// 未归一化路径分：`language + channel_loglik`（便于束内比较）
    raw: f64,
    /// 信道对数似然 `log P(O|W)`（≤0）；不参与长度归一化
    channel_loglik: f64,
    text: String,
    /// 诊断：完整路径词序列；capture_words=false 时为空。
    words: Vec<String>,
    /// 路径上最后一个词（用于 Bigram 计算）
    last_word: String,
    /// 路径上的多字词，用 `\0` 隔开。同音字替换不改变它，换了一个词才会变。
    content_sig: String,
    /// 路径上的词数（用于同分 tiebreak）
    word_count: usize,
    /// 路径上累计字符数（用于长度归一化）
    num_chars: usize,
    /// 首词是否为用户词（决定结果 source：UserDict / Viterbi）
    head_is_user: bool,
    /// 路径上出现过用户词边。束搜索至少保留一条这样的路径。
    contains_user_word: bool,
    /// 路径上出现过最近提交的词。束搜索至少保留一条这样的路径。
    contains_recent_word: bool,
    /// 路径上是否含简拼边（P0a：简拼边与全拼边可区分，供投影守卫判定）。
    has_abbrev_edge: bool,
    /// 路径是否含**解码器侧预测性补全**（`Prefix` / `TailCompletion`）。
    ///
    /// 与 `has_abbrev_edge` 正交：预测补全也记 Jianpin 来源（不参与 Exact 锚点/
    /// 救援），但它不是用户输入的简拼假设。`finalize_results` 用它区分
    /// “用户真简拼输入”（跳过阶梯）与“全拼 + 残键补全”（保留阶梯）。
    has_prediction_edge: bool,
    /// 路径上是否含**模糊边**。模糊候选只允许精确词条，含模糊边的组合路径不入束。
    has_fuzzy_edge: bool,
    /// 路径上是否含 **Exact** 词典边。
    has_exact_edge: bool,
    /// 路径上是否含 TypoCorrection / Transposition 边。
    has_correction_edge: bool,
    /// 路径上被替换的模糊音节数（诊断；税已在 `channel_loglik`）。
    fuzzy_steps: u8,
    /// 路径边 canonical pinyin 拼接（混输整词提升：`n`+`hao` → `nihao`）。
    joined_pinyin: String,
    /// 路径覆盖的音节数（consumed syllable count）
    syllable_count: usize,
    /// ★ 2026-08-19：末跨度是否完整音节解析（无残键）——残键尾终态扣分
    tail_complete: bool,
    consumed_end: usize,
    /// 键入串上每个音节的结束字节。
    syllable_ends: Vec<usize>,
    /// 路径上第一个词的结束字节。起点边写入本边的 `span_consumed_end`，后续边原样继承。
    head_end: usize,
    /// 路径上第一个词的汉字数。
    head_chars: usize,
    has_multi_char_word: bool,
    max_han: usize,
    /// Vacuous true until the first word-transition; then AND of Seen flags.
    all_transitions_seen: bool,
    /// Min Seen ln; +∞ when no Seen transitions yet.
    min_seen_bigram_ln: f64,
    /// 整词命中（覆盖整个输入跨度）时的显示读音；组合路径恒为 `None`。
    reading: Option<String>,
}

impl DpState {
    fn provenance_rank(&self) -> u8 {
        if self.has_correction_edge {
            1
        } else if self.has_fuzzy_edge {
            2
        } else if self.has_exact_edge {
            3
        } else {
            0
        }
    }

    /// 长度归一化得分：`normalized = raw × (numChars ^ (1 - alpha))`
    ///
    /// 使用乘法而非除法，确保负值 raw 时长短词仍在同一尺度可比较：
    /// - 单字 (n=1): 乘数 = 1.0，不做调整
    /// - 多字 (n>1): 乘数 > 1.0，拉低负值 raw（降低长词得分）
    ///
    /// 与标准 IME 实践一致：长度归一化用于平衡词频与词长，
    /// 不应因 raw 的符号而反转方向。
    ///
    /// ★ 2026-08-19：`unigram_bonus` 逐**路径**叠加一次（在长度归一化因子之外）——
    ///   逐词叠加会系统性偏向多词切分（每多一词 +2.0，如「yongxing」被切成
    ///   「用|行」而非整词「永兴」；「chen」被切成「che|n」而非「陈」）。
    #[inline]
    fn language_raw(&self) -> f64 {
        self.raw - self.channel_loglik
    }

    #[inline]
    fn effective_channel_loglik(&self, max_obs_nll: f64) -> f64 {
        if max_obs_nll <= 0.0 {
            return self.channel_loglik.min(0.0);
        }
        let nll = (-self.channel_loglik).max(0.0).min(max_obs_nll);
        -nll
    }

    #[inline]
    fn normalized_score(
        &self,
        alpha: f64,
        wb_penalty: f64,
        unigram_bonus: f64,
        max_obs_nll: f64,
    ) -> f64 {
        let factor = (self.num_chars as f64).powf(1.0 - alpha);
        let penalty = wb_penalty * (self.word_count.saturating_sub(1) as f64);
        // ★ 多词路径小幅加分：补偿被单字路径排挤的多词组合（如"西安" vs "先"）
        let multi_bonus = if self.word_count > 1 { 0.3 } else { 0.0 };
        // 仅对语言先验做长度归一；信道税按音节累加、受 max_obs 钳制。
        (self.language_raw() - penalty + multi_bonus) * factor
            + unigram_bonus
            + self.effective_channel_loglik(max_obs_nll)
    }

    /// 分项分（§4.2 ScoreVector）—— `base_lm` = 语言先验；`channel_cost` = 钳制后 NLL；
    /// memory/neural = 0（解码路径故意不查记忆；Stage C `score_fusion` 叠加 memory）；
    /// fusion = 归一化总分；confidence = sigmoid(fusion)（运行时策略，非协议语义）
    fn score_vector(
        &self,
        alpha: f64,
        wb_penalty: f64,
        unigram_bonus: f64,
        max_obs_nll: f64,
    ) -> ScoreVector {
        let fusion = self.normalized_score(alpha, wb_penalty, unigram_bonus, max_obs_nll) as f32;
        let channel = self.effective_channel_loglik(max_obs_nll);
        ScoreVector {
            base_lm: self.language_raw() as f32,
            channel_cost: (-channel).max(0.0) as f32,
            memory: 0.0,
            neural: 0.0,
            fusion,
            confidence: 1.0 / (1.0 + (-fusion).exp()),
        }
    }

    fn to_sentence(
        &self,
        score: f64,
        alpha: f64,
        wb_penalty: f64,
        unigram_bonus: f64,
        max_obs_nll: f64,
    ) -> SentenceResult {
        let singles = kernel::foundation::decode_policy::confident_singles(
            &self.text,
            self.word_count,
            self.has_multi_char_word,
            self.all_transitions_seen,
            if self.min_seen_bigram_ln.is_finite() {
                self.min_seen_bigram_ln
            } else {
                f64::INFINITY
            },
        );
        SentenceResult {
            text: self.text.clone(),
            words: self.words.clone(),
            score,
            syllable_count: self.syllable_count,
            source: if self.head_is_user {
                CandidateSource::UserDict
            } else if self.has_abbrev_edge {
                CandidateSource::Jianpin
            } else if self.has_correction_edge {
                CandidateSource::Correction
            } else {
                CandidateSource::Viterbi
            },
            word_count: self.word_count,
            consumed_end: self.consumed_end,
            syllable_ends: self.syllable_ends.clone(),
            head_end: self.head_end,
            head_chars: self.head_chars,
            has_multi_char_word: self.has_multi_char_word,
            max_han: self.max_han,
            all_transitions_seen: self.all_transitions_seen,
            min_seen_bigram_ln: self.min_seen_bigram_ln,
            singles_confident: singles,
            reading: self.reading.clone(),
            has_fuzzy_edge: self.has_fuzzy_edge,
            has_exact_edge: self.has_exact_edge,
            has_correction_edge: self.has_correction_edge,
            has_prediction_edge: self.has_prediction_edge,
            contains_user_word: self.contains_user_word,
            contains_recent_word: self.contains_recent_word,
            sentence_axis: SentenceAxis::default(),
            score_vector: self.score_vector(alpha, wb_penalty, unigram_bonus, max_obs_nll),
        }
    }
}

/// Beam 剪枝：★ 先按文本去重、再保留 Top-`beam_width` 条（评审二修复：
/// 旧「先截断后去重」顺序下同文多态霸坑，去重后有效 beam 坍缩饥饿，
/// 靠后的独有文本态丢席位）。去重保留规则：完整尾优先，次为归一化分。
/// ★ 多样性保障：若剪枝后全为单字，保留一个最佳多词状态。
/// **边缘叹词音节**：不应作为"切分可达性"的合法步长。
///
/// `ng`/`hm`/`hng`/`m`/`n` 在音节表里成立（嗯/呣/哼），但它们不是正常的音节
/// 切分步长。若允许，`sheng` 会被读成 `she|ng`，于是 `jiangsusheng…` 的
/// 第 10 字节变成"合法边界"，`将宿舍`（jiang|su|she）这类越界读法就会进入阶梯，
/// 把用户期望的首屏（江苏省/江苏）顶掉。排除它们后首屏恢复，而 `中古`
/// （靠 `o`）、`上海籍`（靠 `ao`）这类正常歧义仍被保留。
/// 整词命中**且覆盖整个输入跨度**时的显示读音（字节规范 §6.4 决策 A）。
///
/// - 组合路径（`word_count ≥ 2`）、原始拼音兜底、形码产物（`units` 为空）一律 `None`；
/// - 渲染码取**该行自己的 canonical pinyin**：模糊输入（`zongguo` 命中 `zhongguo` 行）
///   显示该词的**正确带调读音**（`zhōngguó`），而不是用户键入串；
/// - 仅在"全长整词"这一小撮候选上渲染（每次解码常数级），DP 热路径零分配。
fn whole_input_reading(entry: &DictEntry, span_end: usize, input_len: usize) -> Option<String> {
    if span_end != input_len {
        return None;
    }
    reading_of_entry(entry)
}

/// 整词行 → 显示读音（`primary + compact + toned`，字节规范 §6）。
///
/// 渲染码取**该行自己的 canonical pinyin**：模糊/简拼输入下显示该词的**正确带调读音**
/// （`zongguo` ⇒ `zhongguo` 行 ⇒ `zhōngguó`），而不是用户键入串。
/// `units` 为空（形码产物 `UNIT_TABLE=0`）或渲染失败 ⇒ `None`。
fn reading_of_entry(entry: &DictEntry) -> Option<String> {
    if entry.units.is_empty() {
        return None;
    }
    kernel::foundation::reading::render_bytes(
        &entry.pinyin,
        &entry.units,
        kernel::foundation::reading::ReadingOptions::PRIMARY_COMPACT_TONED,
    )
    .ok()
}

/// 一条多音节跨度上的模糊键。跳过全精确键（精确边已经查过）。
/// 变体乘积不超过 16 时取全部组合；否则只替换一个音节。
/// 返回 `(key, fuzzy_steps, channel_loglik)`。
const MAX_FUZZY_SPAN_KEYS: usize = DECODER_WINDOWS.max_fuzzy_span_keys;

#[allow(clippy::too_many_arguments)]
fn cartesian_fuzzy_keys<'a>(
    observed: &[String],
    options: &[Vec<(&'a str, bool)>],
    costs: &PhoneticCostMatrix,
    idx: usize,
    buf: &mut String,
    steps: u8,
    channel: ChannelLogLik,
    out: &mut Vec<(String, u8, ChannelLogLik)>,
) {
    if idx == options.len() {
        if steps > 0 {
            out.push((buf.clone(), steps, channel));
        }
        return;
    }
    let mark = buf.len();
    let obs = observed[idx].as_str();
    for &(py, fuzzy) in &options[idx] {
        buf.push_str(py);
        let step_ch = if fuzzy {
            costs.loglik_syllable(obs, py)
        } else {
            ChannelLogLik::exact()
        };
        cartesian_fuzzy_keys(
            observed,
            options,
            costs,
            idx + 1,
            buf,
            steps.saturating_add(u8::from(fuzzy)),
            channel.add(step_ch),
            out,
        );
        buf.truncate(mark);
    }
}

/// 同一起点已有更长合法音节时，单字母 `a`/`o`/`e` 被这条更长音节吸收。
///
/// 只看从 `start` 出发的音节，不看左边更早的起点。`ao` 吸收 `a`，因此
/// `ji|a|o` 没有边；`o` 本身若已是该起点的最长音节（`zhong|gu|o` 的 `o`），
/// 不受这条规则影响。跨过隔音硬切的更长音节不算。
fn bare_vowel_absorbed_at_start(
    trie: &kernel::foundation::syllables::SyllableTrie,
    input: &[u8],
    start: usize,
    end: usize,
    hard_cuts: &[usize],
) -> bool {
    if end != start + 1 || end > input.len() || !matches!(input[start], b'a' | b'o' | b'e') {
        return false;
    }
    trie.find_syllables(input, start)
        .into_iter()
        .any(|syl_end| {
            syl_end > end
                && !kernel::foundation::syllables::span_crosses_hard_cut(start, syl_end, hard_cuts)
        })
}

/// 静态词实际使用的音节边界：前向、后向都能只用非边缘音节走到的位置。
///
/// 整段走不通时返回 `None`（残键、简拼、只能靠 `n`/`ng` 的串），调用方保持原切分。
fn lexicon_segmentation_bounds(
    trie: &kernel::foundation::syllables::SyllableTrie,
    input: &[u8],
    hard_cuts: &[usize],
) -> Option<HashSet<usize>> {
    let n = input.len();
    if n == 0 {
        return None;
    }
    let crosses = |a, b| kernel::foundation::syllables::span_crosses_hard_cut(a, b, hard_cuts);
    let mut fwd = vec![false; n + 1];
    fwd[0] = true;
    for i in 0..n {
        if !fwd[i] {
            continue;
        }
        for e in trie.find_syllables(input, i) {
            if e > i && e <= n && !crosses(i, e) && !is_marginal_syllable(&input[i..e]) {
                fwd[e] = true;
            }
        }
    }
    if !fwd[n] {
        return None;
    }
    let mut bwd = vec![false; n + 1];
    bwd[n] = true;
    for i in (0..n).rev() {
        for e in trie.find_syllables(input, i) {
            if e > i && e <= n && bwd[e] && !crosses(i, e) && !is_marginal_syllable(&input[i..e]) {
                bwd[i] = true;
                break;
            }
        }
    }
    if !bwd[0] {
        return None;
    }
    let mut bounds = HashSet::new();
    bounds.insert(0);
    bounds.insert(n);
    for i in 1..n {
        if fwd[i] && bwd[i] {
            bounds.insert(i);
        }
    }
    Some(bounds)
}

/// 剪枝所需的路径视图（`DpState` 与展开期待定态共用同一剪枝）。
pub(crate) trait BeamState: Clone {
    fn raw(&self) -> f64;
    fn channel_loglik(&self) -> f64;
    fn word_count(&self) -> usize;
    fn num_chars(&self) -> usize;
    fn tail_complete(&self) -> bool;
    /// 路径文本 = `.0` 后接 `.1`。
    fn text_parts(&self) -> (&str, &str);
    /// 路径含用户词。默认没有；剪枝时为这样的路径留一个席位。
    fn keeps_user_edge(&self) -> bool {
        false
    }
    /// 路径含最近提交的词。默认没有；剪枝时另留一个席位。
    fn keeps_recent_edge(&self) -> bool {
        false
    }
    /// Path contains a typo-correction edge; one representative survives beam pruning.
    fn keeps_correction_edge(&self) -> bool {
        false
    }
}

impl BeamState for DpState {
    fn raw(&self) -> f64 {
        self.raw
    }
    fn channel_loglik(&self) -> f64 {
        self.channel_loglik
    }
    fn word_count(&self) -> usize {
        self.word_count
    }
    fn num_chars(&self) -> usize {
        self.num_chars
    }
    fn tail_complete(&self) -> bool {
        self.tail_complete
    }
    fn text_parts(&self) -> (&str, &str) {
        (&self.text, "")
    }
    fn keeps_user_edge(&self) -> bool {
        self.contains_user_word
    }
    fn keeps_recent_edge(&self) -> bool {
        self.contains_recent_word
    }
    fn keeps_correction_edge(&self) -> bool {
        self.has_correction_edge
    }
}

/// 展开期待定态：借用前序态 / 边 / 整词条目，只带剪枝与物化所需的数值。
#[derive(Clone)]
struct PendingState<'a> {
    prev: &'a DpState,
    cand: &'a LatticeCandidate,
    /// 混输整词命中：文本取整词；否则为 `prev.text + cand.text`。
    whole: Option<&'a DictEntry>,
    raw: f64,
    channel_loglik: f64,
    min_seen_bigram_ln: f64,
    word_count: usize,
    num_chars: usize,
    tail_complete: bool,
    all_transitions_seen: bool,
    capture_words: bool,
    /// std 不稳定排序/选择按元素字节数切换分区与小排序实现（阈值 96 / 85）；
    /// 与 `DpState` 同走大元素路径，同分态的相对次序才与逐态物化时一致。
    /// 32 位目标上指针与 usize 减半，需多 3 个 u64 才保持 > 96 字节（与 64 位同为 104B）。
    #[cfg(not(target_pointer_width = "32"))]
    _sort_path_padding: [u64; 4],
    #[cfg(target_pointer_width = "32")]
    _sort_path_padding: [u64; 7],
}

const _: () = assert!(std::mem::size_of::<DpState>() > 96);

const _: () = assert!(std::mem::size_of::<PendingState<'static>>() > 96);

impl<'a> PendingState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        prev: &'a DpState,
        cand: &'a LatticeCandidate,
        whole: Option<&'a DictEntry>,
        raw: f64,
        channel_loglik: f64,
        word_count: usize,
        num_chars: usize,
        tail_complete: bool,
        all_transitions_seen: bool,
        min_seen_bigram_ln: f64,
        capture_words: bool,
    ) -> Self {
        Self {
            prev,
            cand,
            whole,
            raw,
            channel_loglik,
            min_seen_bigram_ln,
            word_count,
            num_chars,
            tail_complete,
            all_transitions_seen,
            capture_words,
            #[cfg(not(target_pointer_width = "32"))]
            _sort_path_padding: [0; 4],
            #[cfg(target_pointer_width = "32")]
            _sort_path_padding: [0; 7],
        }
    }

    fn materialize(self, input: &str) -> DpState {
        let (prev, cand) = (self.prev, self.cand);
        let input_len = input.len();
        let syllable_ends =
            extend_syllable_ends(&prev.syllable_ends, prev.consumed_end, cand, input);
        let mut joined_pinyin =
            String::with_capacity(prev.joined_pinyin.len() + cand.canonical_pinyin.len());
        joined_pinyin.push_str(&prev.joined_pinyin);
        joined_pinyin.push_str(&cand.canonical_pinyin);
        // Prefix / TailCompletion 是预测性补全，与 Abbrev 共用 Jianpin 来源 /
        // Abbreviation 匹配质量，从而不参与 Exact 锚点与超时 Exact 救援；
        // `kind` 本身仍保留以区分边语义。
        let has_abbrev_edge = prev.has_abbrev_edge
            || matches!(
                cand.kind,
                EdgeKind::Abbrev | EdgeKind::Prefix | EdgeKind::TailCompletion
            );
        let has_prediction_edge = prev.has_prediction_edge
            || matches!(cand.kind, EdgeKind::Prefix | EdgeKind::TailCompletion);
        let has_fuzzy_edge = prev.has_fuzzy_edge || cand.kind == EdgeKind::Fuzzy;
        let has_exact_edge = prev.has_exact_edge || cand.kind == EdgeKind::Exact;
        let fuzzy_steps = prev.fuzzy_steps.saturating_add(cand.fuzzy_steps);
        let has_correction_edge = prev.has_correction_edge || cand.kind == EdgeKind::Correction;
        let syllable_count = prev.syllable_count + cand.syllable_count;
        let (head_end, head_chars) = if prev.word_count == 0 {
            let chars = match self.whole {
                Some(w) => w.text.chars().count(),
                None => cand.char_count,
            };
            (cand.span_consumed_end, chars)
        } else {
            (prev.head_end, prev.head_chars)
        };
        match self.whole {
            Some(w) => DpState {
                // 模糊整词即使只盖住前缀也留下词条读音，供词阶标出打错的字。
                // 精确前缀不带读音。
                reading: if has_fuzzy_edge {
                    reading_of_entry(w)
                } else {
                    whole_input_reading(w, cand.span_consumed_end, input_len)
                },
                raw: self.raw,
                channel_loglik: self.channel_loglik,
                text: w.text.clone(),
                words: if self.capture_words {
                    vec![w.text.clone()]
                } else {
                    Vec::new()
                },
                last_word: w.text.clone(),
                content_sig: if w.text.chars().count() >= 2 {
                    w.text.clone()
                } else {
                    String::new()
                },
                word_count: 1,
                num_chars: self.num_chars,
                head_is_user: w.provenance.is_user(),
                contains_user_word: prev.contains_user_word
                    || cand.is_user
                    || w.provenance.is_user(),
                contains_recent_word: prev.contains_recent_word || cand.is_recent,
                has_abbrev_edge,
                has_prediction_edge,
                has_fuzzy_edge,
                has_exact_edge,
                has_correction_edge,
                fuzzy_steps,
                joined_pinyin,
                syllable_count,
                tail_complete: true,
                consumed_end: cand.span_consumed_end,
                syllable_ends: syllable_ends.clone(),
                head_end,
                head_chars,
                has_multi_char_word: true,
                max_han: self.num_chars,
                all_transitions_seen: self.all_transitions_seen,
                min_seen_bigram_ln: self.min_seen_bigram_ln,
            },
            None => {
                let mut text = String::with_capacity(prev.text.len() + cand.text.len());
                text.push_str(&prev.text);
                text.push_str(&cand.text);
                let mut words = prev.words.clone();
                if self.capture_words {
                    words.push(cand.last_word.clone());
                }
                DpState {
                    reading: if prev.word_count == 0 {
                        cand.reading.clone()
                    } else {
                        None
                    },
                    raw: self.raw,
                    channel_loglik: self.channel_loglik,
                    text,
                    words,
                    last_word: cand.last_word.clone(),
                    content_sig: extend_content_sig(&prev.content_sig, &cand.text, cand.char_count),
                    word_count: self.word_count,
                    num_chars: self.num_chars,
                    // 来源：首词决定（多路合并元数据）
                    head_is_user: if prev.word_count == 0 {
                        cand.is_user
                    } else {
                        prev.head_is_user
                    },
                    contains_user_word: prev.contains_user_word || cand.is_user,
                    contains_recent_word: prev.contains_recent_word || cand.is_recent,
                    has_abbrev_edge,
                    has_prediction_edge,
                    has_fuzzy_edge,
                    has_exact_edge,
                    has_correction_edge,
                    fuzzy_steps,
                    joined_pinyin,
                    syllable_count,
                    tail_complete: cand.is_complete_parse,
                    consumed_end: cand.span_consumed_end,
                    syllable_ends,
                    head_end,
                    head_chars,
                    has_multi_char_word: prev.has_multi_char_word || cand.char_count >= 2,
                    max_han: prev.max_han.max(cand.char_count),
                    all_transitions_seen: self.all_transitions_seen,
                    min_seen_bigram_ln: self.min_seen_bigram_ln,
                }
            }
        }
    }
}

impl BeamState for PendingState<'_> {
    fn raw(&self) -> f64 {
        self.raw
    }
    fn channel_loglik(&self) -> f64 {
        self.channel_loglik
    }
    fn word_count(&self) -> usize {
        self.word_count
    }
    fn num_chars(&self) -> usize {
        self.num_chars
    }
    fn tail_complete(&self) -> bool {
        self.tail_complete
    }
    fn text_parts(&self) -> (&str, &str) {
        match self.whole {
            Some(w) => (&w.text, ""),
            None => (&self.prev.text, &self.cand.text),
        }
    }
    fn keeps_user_edge(&self) -> bool {
        self.prev.contains_user_word
            || self.cand.is_user
            || self.whole.is_some_and(|w| w.provenance.is_user())
    }
    fn keeps_recent_edge(&self) -> bool {
        self.prev.contains_recent_word || self.cand.is_recent
    }
    fn keeps_correction_edge(&self) -> bool {
        self.prev.has_correction_edge || self.cand.kind == EdgeKind::Correction
    }
}

/// 两段式文本的 FNV-1a（与切分点无关：只看拼接后的字节流）。
fn text_parts_hash((a, b): (&str, &str)) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in a.as_bytes().iter().chain(b.as_bytes()) {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 路径文本里没有未解出的拉丁字母。整段拼音回退不是句子概率。
fn lexical_path((head, tail): (&str, &str)) -> bool {
    !head.chars().any(|c| c.is_ascii_alphabetic()) && !tail.chars().any(|c| c.is_ascii_alphabetic())
}

/// 两个汉字串逐字比较，长度差也算不同。同音字替换通常是 1，换了一个词则 ≥2。
fn extend_content_sig(prev: &str, word: &str, chars: usize) -> String {
    if chars < 2 {
        return prev.to_string();
    }
    if prev.is_empty() {
        return word.to_string();
    }
    let mut sig = String::with_capacity(prev.len() + 1 + word.len());
    sig.push_str(prev);
    sig.push('\0');
    sig.push_str(word);
    sig
}

/// 多字词签名只在末段不同，且去掉末段后文本前缀相同（滑冰 → 画饼）。
/// 任意另切（领导唉滑冰 / 领导爱华并）不算；同音字替换共享整段签名。
fn is_last_multi_char_swap(top_text: &str, top_sig: &str, cand_text: &str, cand_sig: &str) -> bool {
    if top_sig.is_empty() || cand_sig.is_empty() || top_sig == cand_sig {
        return false;
    }
    let top_parts: Vec<&str> = top_sig.split('\0').collect();
    let cand_parts: Vec<&str> = cand_sig.split('\0').collect();
    if top_parts.len() != cand_parts.len() || top_parts.is_empty() {
        return false;
    }
    let last = top_parts.len() - 1;
    if top_parts[..last] != cand_parts[..last] || top_parts[last] == cand_parts[last] {
        return false;
    }
    match (
        top_text.strip_suffix(top_parts[last]),
        cand_text.strip_suffix(cand_parts[last]),
    ) {
        (Some(a), Some(b)) => a == b && !a.is_empty(),
        _ => false,
    }
}

/// 用末段多字词替换签名末项。
fn replace_content_sig_last(sig: &str, new_last: &str) -> String {
    match sig.rfind('\0') {
        Some(i) => {
            let mut out = String::with_capacity(i + 1 + new_last.len());
            out.push_str(&sig[..=i]);
            out.push_str(new_last);
            out
        }
        None => new_last.to_string(),
    }
}

/// 按路径 `raw`（语言分 + 信道，不含长度归一化和每路径一次的 unigram bonus）
/// 的 softmax 质量从高到低保留，直到累积达到 `1−ε` 且不少于下限。
///
/// 信道留在尺子里：去掉它，模糊路径会在收束时看起来和精确路径一样好。
/// 先减去本列最大值再 `exp`，避免下溢。留下的相对次序不变。
fn truncate_language_mass<S: BeamState>(states: Vec<(f64, S)>, beam_width: usize) -> Vec<(f64, S)> {
    let floor = MASS_PRUNE_MIN.min(beam_width).min(states.len());
    if states.len() <= floor {
        return states;
    }
    let lang: Vec<f64> = states.iter().map(|(_, s)| s.raw()).collect();
    let max_l = lang.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !max_l.is_finite() {
        return states;
    }
    let weight: Vec<f64> = lang.iter().map(|l| (l - max_l).exp()).collect();
    let total: f64 = weight.iter().sum();
    if !(total > 0.0) || !total.is_finite() {
        return states;
    }
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by(|&a, &b| {
        lang[b]
            .partial_cmp(&lang[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut acc = 0.0;
    let mut keep_n = order.len();
    for (n, &idx) in order.iter().enumerate() {
        acc += weight[idx];
        if n + 1 >= floor && acc / total >= 1.0 - MASS_PRUNE_EPSILON {
            keep_n = n + 1;
            break;
        }
    }
    if keep_n >= states.len() {
        return states;
    }
    let mut keep = vec![false; states.len()];
    for &idx in order.iter().take(keep_n) {
        keep[idx] = true;
    }
    states
        .into_iter()
        .enumerate()
        .filter_map(|(i, s)| keep[i].then_some(s))
        .collect()
}

/// 格子双层查询里，静态词典走前缀还是同音块。
#[derive(Clone, Copy, PartialEq, Eq)]
enum LayeredStatic {
    Prefix,
    Exact,
}

/// Lattice 边的遍历类型（P0a：简拼/纠错边与全拼边可区分）。
///
/// 方案 `pinyin-decode.mdc` 裁决「简拼是 QueryAutomaton 多假设，不是第二种
/// Normalizer」。同一 Lattice 内并发挂 Exact / Prefix / Abbrev / Correction / Fuzzy 边，
/// 路径级按本枚举追踪来源，供投影守卫严格判定（无闭合音节时先问简拼/纠错，
/// 没有才 RawPassThrough）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeKind {
    /// 精确全拼边（含 OOV 回退）。
    Exact,
    /// 残键尾的前缀补全边（`zh` → `这`/`这个`/`中`）。
    ///
    /// 不是精确命中：只消费已键入字节，未键入部分收简拼补全税；来源按预测性
    /// 候选记为 Jianpin，不参与 Exact 锚点/超时救援。
    Prefix,
    /// 简拼声母边（单字母 / zh / ch / sh）。
    Abbrev,
    /// 句尾残键的音节补全边（`wans` → `wanshan` / `wansui`）。
    ///
    /// 不是用户输入的简拼假设，而是解码器对未闭合音节的**预测性补全**。
    /// 来源仍记为 Jianpin（预测性候选，不参与 Exact 锚点/超时救援），但长句
    /// 阶梯的 `jianpin_input` 判定不得把它当成用户简拼输入（否则会跳过
    /// 阶梯并把「万岁」这类全长句备选删掉）。见 `DpState::has_prediction_edge`。
    TailCompletion,
    /// 纠错边（TypoCorrection / Transposition）。
    Correction,
    /// 模糊音边。
    Fuzzy,
}

/// Lattice 候选词：从边界 from 到当前边界的候选
#[derive(Debug, Clone)]
pub(crate) struct LatticeCandidate {
    /// 边类型（简拼/纠错可区分，供投影守卫判定）。
    kind: EdgeKind,
    text: String,
    /// 未归一化边分：`language + channel_loglik`
    raw: f64,
    /// 本边信道对数似然（≤0）；Exact = 0
    channel_loglik: f64,
    /// 词内字符数（用于长度归一化）
    char_count: usize,
    /// 起始边界索引
    from: usize,
    /// 该候选词文本（用于 Bigram）
    last_word: String,
    /// 是否来自用户侧（差分层 / 用户词典：`Provenance::is_user`）
    is_user: bool,
    /// 文本落在最近 5 条提交里。
    is_recent: bool,
    /// 该跨度覆盖的音节数
    syllable_count: usize,
    /// Canonical syllable pinyin this edge contributes to joined-pinyin lookup
    /// （Exact=`span`/`e.pinyin`；Abbrev=`e.pinyin` 如 ni；Fuzzy/Correction=变体目标）。
    canonical_pinyin: String,
    /// 整词命中**且覆盖整个输入跨度**时的显示读音（§6.4 决策 A）；
    /// 在列构建期一次性渲染，热路径（逐列/逐边）不再做任何分配。
    reading: Option<String>,
    /// 纠错边元数据（(kind, edit_cost)；None = 精确/模糊/OOV 边）
    /// P3-B ScoreFusion 消费（当前仅写入；已知模式保留，禁删）
    #[allow(dead_code)]
    correction: Option<(CorrectionKind, u8)>,
    /// ★ 2026-08-19：span 串能否被完整音节切分覆盖（无残键）——
    ///   "chen"/"nihao"✓；"n"/"ch"✗。残键尾在终态扣分（尾锚语义）。
    is_complete_parse: bool,
    /// Absolute byte offset in the input covered by this edge.
    span_consumed_end: usize,
    /// 本边替换了几个音节。精确/简拼/纠错/OOV 为 0；单音节模糊边为 1。
    fuzzy_steps: u8,
    /// 精确词条原始码元表（`len:4 | tone:3 | alt:1`）；非精确边或无码元表时为空。
    units: Vec<u8>,
}

/// 短跨度纠错目标已被同源更长精确音节覆盖。
///
/// `jiangsusheng` 在 `shen` 处可纠成 `sheng`，但同起点更长边界已是精确 `sheng`：
/// 再在短跨度上纠错会把尾字母 `g` 留给简拼「高」，叠成「江苏省高」。
fn correction_target_covered_by_longer_exact(
    trie: &SyllableTrie,
    input: &[u8],
    start: usize,
    end: usize,
    target: &str,
) -> bool {
    let target_b = target.as_bytes();
    trie.find_syllables(input, start)
        .iter()
        .any(|&e| e > end && e <= input.len() && input.get(start..e) == Some(target_b))
}

/// 单字母跨度是否是更早起点合法音节的韵尾（如 `sheng` 的末 `g`）。
fn letter_is_coda_of_earlier_syllable(
    trie: &SyllableTrie,
    input: &[u8],
    boundaries: &[usize],
    start: usize,
    end: usize,
) -> bool {
    if end.saturating_sub(start) != 1 || start == 0 {
        return false;
    }
    for &b in boundaries {
        if b >= start {
            break;
        }
        if trie
            .find_syllables(input, b)
            .iter()
            .any(|&e| e == end && !is_marginal_syllable(&input[b..e]))
            && end - b > 1
        {
            return true;
        }
    }
    false
}

/// 音节 Trie 上的未闭合前缀：路径存在，终点还不是合法音节。
fn is_open_syllable_prefix(trie: &SyllableTrie, span: &str) -> bool {
    matches!(trie.walk(span), Some(false))
}

/// 未闭合声母单字档的成员：单字，拼音以已键入串为真前缀，且拼音本身是闭合音节。
fn admit_open_initial_char(
    trie: &SyllableTrie,
    typed: &str,
    entry: DictEntry,
) -> Option<DictEntry> {
    if typed.is_empty() || entry.text.chars().count() != 1 || entry.pinyin.len() <= typed.len() {
        return None;
    }
    if !entry.pinyin.starts_with(typed) {
        return None;
    }
    let bytes = entry.pinyin.as_bytes();
    if !trie.find_syllables(bytes, 0).contains(&bytes.len()) {
        return None;
    }
    Some(entry)
}

/// 这段拼音自己是一条单音节假设，可以做单音节模糊或纠错。
///
/// 闭合音节（`da`、`shan`）直接成立。切不开的错码（`uo`）也成立，长度不超过
/// 一个音节（6）。已经能切成两个及以上合法音节的片段（`nyuan` = `n|yuan`）
/// 不是一条边。未闭合声母前缀留给简拼。
fn is_single_syllable_hypothesis(trie: &SyllableTrie, syl: &str) -> bool {
    const MAX_SYLLABLE_BYTES: usize = 6;
    if syl.is_empty()
        || syl.len() > MAX_SYLLABLE_BYTES
        || !syl.bytes().all(|b| b.is_ascii_lowercase())
        || is_open_syllable_prefix(trie, syl)
    {
        return false;
    }
    if is_atomic_syllable(trie, syl) {
        return true;
    }
    !complete_parse_counts(trie, syl).iter().any(|&k| k >= 2)
}

/// 句尾最长的未闭合音节前缀起点。`neicunc` → `c`，`neicunch` → `ch`。
///
/// 多音节串在音节 Trie 上走不通，所以从左到右第一个走得通的后缀就是最长残键。
/// 已经属于更长音节韵尾的字母不是残键：`zhang` 的 `g` 属于 `zhang`，不能再展开成 `ga`。
fn open_residual_start(trie: &SyllableTrie, pinyin: &str, boundaries: &[usize]) -> Option<usize> {
    let end = *boundaries.last()?;
    if end != pinyin.len() {
        return None;
    }
    let bytes = pinyin.as_bytes();
    boundaries.iter().copied().find(|&b| {
        b < end
            && is_open_syllable_prefix(trie, &pinyin[b..end])
            && !boundaries
                .iter()
                .any(|&start| start < b && trie.find_syllables(bytes, start).contains(&end))
    })
}

/// 词条在已输入的词头之后只多出一个音节，且这个音节以残键开头。
///
/// `neicun` + 残键 `c` 接受 `neicunchi`（`c` + `hi` = `chi`），不接受
/// `neicunchacao`（后面还有另一个音节）。
fn entry_completes_open_syllable(
    trie: &SyllableTrie,
    entry_pinyin: &str,
    head_len: usize,
    residual: &str,
) -> bool {
    if residual.is_empty() || head_len > entry_pinyin.len() {
        return false;
    }
    let syl = &entry_pinyin[head_len..];
    if syl.len() <= residual.len() || !syl.starts_with(residual) {
        return false;
    }
    let bytes = syl.as_bytes();
    trie.find_syllables(bytes, 0).contains(&bytes.len())
}

/// 纠错变体生成（§6.1 / §6.7 / N3）—— 有界编辑展开：
/// - TypoCorrection：与合法音节表（`SYLLABLES`）的 Levenshtein 距离 ≤ max_edit_distance
/// - Transposition（N3）：相邻字母置换（swap），置换后须为合法音节，次数 ≤ max_transpositions
/// 仅返回合法音节目标；精确项（== 输入）跳过。默认 policy（typo_correction=false）→ 空。
fn phrase_edit_variants(input: &str) -> Vec<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Prioritize deletion/substitution (the common typo forms) before the
    // 26-way insertion fan-out, so a tight per-decode query budget does not
    // discard `mihao -> nihao` behind unrelated insertions.
    for i in 0..bytes.len() {
        let mut deleted = Vec::with_capacity(bytes.len() - 1);
        deleted.extend_from_slice(&bytes[..i]);
        deleted.extend_from_slice(&bytes[i + 1..]);
        if let Ok(s) = String::from_utf8(deleted) {
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
        for ch in b'a'..=b'z' {
            if ch == bytes[i] {
                continue;
            }
            if qwerty_physical_distance(bytes[i], ch)
                .is_none_or(|distance| distance > CORRECTION_MAX_QWERTY_DISTANCE)
            {
                continue;
            }
            let mut replaced = bytes.to_vec();
            replaced[i] = ch;
            if let Ok(s) = String::from_utf8(replaced) {
                if seen.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
    }
    if bytes.len() >= 2 {
        for i in 0..bytes.len() - 1 {
            let mut swapped = bytes.to_vec();
            swapped.swap(i, i + 1);
            if let Ok(s) = String::from_utf8(swapped) {
                if seen.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
    }
    for i in 0..=bytes.len() {
        for ch in b'a'..=b'z' {
            let mut inserted = Vec::with_capacity(bytes.len() + 1);
            inserted.extend_from_slice(&bytes[..i]);
            inserted.push(ch);
            inserted.extend_from_slice(&bytes[i..]);
            if let Ok(s) = String::from_utf8(inserted) {
                if seen.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// 简拼跨度：单字母声母，或尚未成音节的 zh/ch/sh 作为一类声母。
fn abbreviation_initial(span: &str) -> Option<&str> {
    match span {
        "zh" | "ch" | "sh" => Some(span),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            (b.is_ascii_lowercase()).then_some(s)
        }
        _ => None,
    }
}

/// 一个规范音节是否属于给定简拼声母。
///
/// `z/c/s` 与 `zh/ch/sh` 必须分开；其它单字母按前缀匹配。该函数只负责
/// Query-Automaton 的符号扩展，不读取词频或候选文本。
fn syllable_has_initial(syllable: &str, initial: &str) -> bool {
    match initial {
        "zh" | "ch" | "sh" => syllable.starts_with(initial),
        "z" => syllable.starts_with('z') && !syllable.starts_with("zh"),
        "c" => syllable.starts_with('c') && !syllable.starts_with("ch"),
        "s" => syllable.starts_with('s') && !syllable.starts_with("sh"),
        _ => syllable.starts_with(initial),
    }
}

/// 纯简拼扫描前缀：首声母单元（字母或 zh/ch/sh）。
fn abbrev_scan_prefix(abbrev: &str) -> Option<&str> {
    let b = abbrev.as_bytes();
    if b.len() >= 2 {
        match &b[..2] {
            b"zh" | b"ch" | b"sh" => return Some(&abbrev[..2]),
            _ => {}
        }
    }
    abbrev.get(..1).filter(|s| {
        let c = s.as_bytes()[0];
        c.is_ascii_lowercase()
    })
}

/// 简拼单元数（zh/ch/sh 计 1；其余每字母 1）。
fn count_abbrev_units(abbrev: &str) -> usize {
    let b = abbrev.as_bytes();
    let mut i = 0;
    let mut n = 0;
    while i < b.len() {
        if i + 1 < b.len() {
            match &b[i..i + 2] {
                b"zh" | b"ch" | b"sh" => {
                    n += 1;
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        n += 1;
        i += 1;
    }
    n
}

#[cfg(test)]
mod tests;

mod char_enumeration;
mod correction;
mod phrase_recovery;
mod ranking_keys;
mod viterbi;

pub(crate) use char_enumeration::*;
pub(crate) use correction::*;
pub(crate) use phrase_recovery::*;
pub(crate) use ranking_keys::*;
