//! Decode / commit projection policy (input-decode-lexical Stage C).
//!
//! Pure predicates: no clocks, no dictionary, no CoreState writes.
//!
//! # Stage C coverage contract (P3)
//!
//! Two distinct gates — never conflate them:
//!
//! | Gate | Purpose | Rule |
//! | --- | --- | --- |
//! | **Commit eligibility** (`eligible_for_commit`) | Space may CommitFull / skip PerChar | WholeWord, LexicalTiling, or **ConfidentSingles** |
//! | **Promotion** (`coverage_rank_key`) | Full-cover may outrank TruncatedPrefix | Commit-eligible, **or** relative Floor vs `beam_top` |
//!
//! **ConfidentSingles**:
//! - All path transitions **Seen** Bigram → `min ln P(wᵢ|wᵢ₋₁) > BIGRAM_TAU`
//! - Otherwise (backoff / cold / no LM) → every han ∈ Unigram Top-N surface (`COMMON_HAN`)
//!
//! Relative `COVERAGE_FLOOR` alone never proves commit eligibility (condition-3
//! tautology when `beam_top` is itself all-singles).

use super::candidate::{Candidate, MatchQuality};
use super::syllables::{split_syllables, SyllableTrie};

/// Homogeneous candidate projection. Not InputMode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionMode {
    FullPhrase,
    PerCharFirstSlot,
    RawPassThrough,
}

/// Absolute Seen-Bigram gate (natural log). Only **Seen** counts apply;
/// backoff / continuation ln_prob must not be compared to τ.
pub const BIGRAM_TAU: f64 = -4.0;

/// Relative promotion margin: full-cover weak path may outrank a truncated
/// prefix only when `score ≥ beam_top − COVERAGE_FLOOR`. Not a commit proof.
pub const COVERAGE_FLOOR: f64 = 8.0;

/// Frequent-character backoff set for ConfidentSingles when no Seen Bigram.
/// This is the Unigram Top-N surface used at cold start / backoff.
pub const COMMON_HAN: &str = "的一是不了在人有我他这个们中来上大为和国地到以说时要就出会可也你对生能而子那得于着下自之年过发后作里用道行所然家种事成方多经么去法学如都同现当没动面起看定天分还进好小部其些主样理心她本前开但因只从想实日军者意无力它与长把机十民第公此已工使情明性知全三又关点正业外将两高间由问很最重并物手应向头文体政美相见被利什二等产或新己制身果加西斯月话合回特代内信表化老给世位次度门任常先海通教儿原东声提立及比员解水各任";

/// Cardinality of [`COMMON_HAN`] (char count; keep in sync — tested).
pub const COMMON_HAN_TOP_N: usize = 203;

/// Coverage uses raw byte/char span (ASCII pinyin: bytes == chars).
pub fn has_full_coverage(consumed_end: usize, raw_len: usize, text: &str) -> bool {
    consumed_end == raw_len && raw_len > 0 && !text.chars().any(|c| c.is_ascii_alphabetic())
}

/// 原子查找完整枚举产品上限（LexicalEnumerationOrder 全量）。
///
/// 与普通 Top-N 的 `EXACT_DIRECT_MAX_ROWS`（lexical）独立：数值可同可不同，
/// **禁止**互相赋值引用。Phrase 路径不用此常量。
/// 详见 `docs/architecture/atomic-enumeration.md`。
pub const SINGLE_SYLLABLE_ENUM_LIMIT: usize = 4096;

/// 旧名；等同 [`SINGLE_SYLLABLE_ENUM_LIMIT`]。新代码请用 ENUM_LIMIT。
#[deprecated(note = "renamed to SINGLE_SYLLABLE_ENUM_LIMIT")]
pub const SINGLE_SYLLABLE_CHAR_CAP: usize = SINGLE_SYLLABLE_ENUM_LIMIT;

/// 非单音节（Phrase）候选池上限，**与 `page_size` 无关**。
///
/// `page_size` 只负责展示切片 / 页数，不得改变生成和排序的候选集合；否则同一输入
/// 在 5/7/10 条每页下会得到不同的候选池。`max_candidates` 可以调小池子，但不能
/// 超过本上限；下限保留 20，避免用户把小池子配成 0/1 后无法翻页。
///
/// **仅约束 Phrase**；Atomic 完整枚举可超过 `max_candidates`。
pub const NON_SINGLE_CANDIDATE_CAP: usize = 80;
pub const NON_SINGLE_CANDIDATE_FLOOR: usize = 20;

/// Decoder 判定的候选任务语义（≠ 枚举完备性）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateScope {
    /// 唯一、完整、规范化的单音节查找键 → Atomic 管道。
    AtomicSyllable { canonical_key: String },
    /// 多音节 / 歧义 / 残键 / 硬切 → 短语有限预算管道。
    Phrase,
}

impl CandidateScope {
    pub fn is_atomic(&self) -> bool {
        matches!(self, Self::AtomicSyllable { .. })
    }
}

/// Lexical 枚举执行结果事实（仅 Atomic 有意义；Phrase = NotApplicable）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumerationCompleteness {
    Complete,
    Truncated,
    Unavailable,
    NotApplicable,
}

/// 候选窗口策略：把候选池的上下限收敛到一个显式值对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateWindowPolicy {
    pub single_syllable_cap: usize,
    pub non_single_floor: usize,
    pub non_single_cap: usize,
}

impl CandidateWindowPolicy {
    pub const DEFAULT: Self = Self {
        single_syllable_cap: SINGLE_SYLLABLE_ENUM_LIMIT,
        non_single_floor: NON_SINGLE_CANDIDATE_FLOOR,
        non_single_cap: NON_SINGLE_CANDIDATE_CAP,
    };

    pub fn pool_limit(&self, single_syllable: bool, max_candidates: usize) -> usize {
        if single_syllable {
            self.single_syllable_cap
        } else {
            max_candidates
                .max(self.non_single_floor)
                .min(self.non_single_cap)
        }
    }
}

impl Default for CandidateWindowPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Phrase：按 `max_candidates` 收敛；Atomic：返回 [`SINGLE_SYLLABLE_ENUM_LIMIT`]。
///
/// 只接受 `single_syllable` 与 `max_candidates`，**不接收 `page_size`**——这是
/// 「展示分页」与「候选生成」解耦的单一入口。
/// `single_syllable` 应由 [`resolve_candidate_scope`] 得出，禁止仅凭 preedit 长度猜测。
pub fn candidate_pool_limit(single_syllable: bool, max_candidates: usize) -> usize {
    CandidateWindowPolicy::DEFAULT.pool_limit(single_syllable, max_candidates)
}

pub fn is_atomic_syllable(trie: &SyllableTrie, s: &str) -> bool {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    trie.find_syllables(s.as_bytes(), 0).contains(&s.len())
}

/// Decoder 出口：是否走 Atomic 完整枚举任务。
///
/// 须同时满足：唯一完整规范键、无硬切撇号、无残键。Completeness 由 Lexical 回填，
/// **不得**在此宣称 Complete。
pub fn resolve_candidate_scope(trie: &SyllableTrie, s: &str) -> CandidateScope {
    if s.is_empty() || s.as_bytes().contains(&b'\'') {
        return CandidateScope::Phrase;
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase()) {
        return CandidateScope::Phrase;
    }
    if !is_atomic_syllable(trie, s) || matches!(s, "ng" | "hm" | "hng") {
        return CandidateScope::Phrase;
    }
    CandidateScope::AtomicSyllable {
        canonical_key: s.to_string(),
    }
}

/// 输入左端最长完整音节（无硬切时）。`yixiu` → `yi`；`y` → `None`。
pub fn leading_syllable<'a>(trie: &SyllableTrie, s: &'a str) -> Option<&'a str> {
    if s.is_empty() || s.as_bytes().contains(&b'\'') {
        return None;
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let end = trie.find_syllables(s.as_bytes(), 0).into_iter().max()?;
    if end == 0 || end > s.len() {
        return None;
    }
    Some(&s[..end])
}

/// 左端音节若本身构成 Atomic 查找键则返回该键（`yixiu` → `yi`）。
pub fn leading_atomic_syllable<'a>(trie: &SyllableTrie, s: &'a str) -> Option<&'a str> {
    let syl = leading_syllable(trie, s)?;
    match resolve_candidate_scope(trie, syl) {
        CandidateScope::AtomicSyllable { .. } => Some(syl),
        CandidateScope::Phrase => None,
    }
}

/// 边缘叹词音节：可以成立，但不得展开完整单字档/占用 LeadingChars 预算。
/// 与 decoder `char_enumeration::is_marginal_syllable` 保持同一集合。
fn is_marginal_leading(s: &str) -> bool {
    matches!(s, "ng" | "hm" | "hng" | "m" | "n")
}

/// 所有 offset 0 的合法 Atomic 音节，按字节长度升序去重；排除边缘叹词。
///
/// `fangan` → `["fa", "fan", "fang"]`；`yixiu` → `["yi"]`。
/// P5-0 的 LeadingChars 完整块必须覆盖这里的每一个切分。
pub fn leading_atomic_syllables<'a>(trie: &SyllableTrie, s: &'a str) -> Vec<&'a str> {
    if s.is_empty() || s.as_bytes().contains(&b'\'') {
        return Vec::new();
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase()) {
        return Vec::new();
    }
    let mut ends: Vec<usize> = trie.find_syllables(s.as_bytes(), 0);
    ends.sort_unstable();
    ends.dedup();
    let mut out = Vec::new();
    for end in ends {
        if end == 0 || end > s.len() {
            continue;
        }
        let syl = &s[..end];
        if !is_marginal_leading(syl)
            && matches!(
                resolve_candidate_scope(trie, syl),
                CandidateScope::AtomicSyllable { .. }
            )
        {
            out.push(syl);
        }
    }
    out
}

/// 左端未闭合声母/音节前缀（用于简拼与单声母完整单字块枚举）。
///
/// - 左端已有非边缘闭合音节（`nihao`→`ni`、`fangan`→`fa/fan/fang`）时返回 `None`，
///   交由 [`leading_atomic_syllables`] 处理；
/// - 整段本身是未闭合音节前缀（`f`、`zh`、`bia`）时返回整段；
/// - 多单元简拼/混输（`fdsf`→`f`、`nhao`→`n`、`zhrm`→`z`、`zhren`→`zh`）返回首单元声母。
pub fn leading_open_initial<'a>(trie: &SyllableTrie, s: &'a str) -> Option<&'a str> {
    if s.is_empty() || s.as_bytes().contains(&b'\'') {
        return None;
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if matches!(
        resolve_candidate_scope(trie, s),
        CandidateScope::AtomicSyllable { .. }
    ) {
        return None;
    }
    if !leading_atomic_syllables(trie, s).is_empty() {
        return None;
    }
    if trie.walk(s) == Some(false) {
        return Some(s);
    }
    let bytes = s.as_bytes();
    if bytes.len() > 2
        && matches!(&bytes[..2], b"zh" | b"ch" | b"sh")
        && !is_marginal_leading(&s[2..])
        && !split_syllables(trie, &s[2..]).is_empty()
    {
        return Some(&s[..2]);
    }
    let first = &s[..1];
    // 20 个声母（含边音/鼻音 n、m 作简拼声母）均在音节表中拥有长度 >1 的闭合音节；
    // i/u/v 在 walk 下为 None，a/e/o 已被上方 leading_atomic_syllables 接管。
    match trie.walk(first) {
        Some(false) => Some(first),
        Some(true) if matches!(bytes[0], b'n' | b'm') => Some(first),
        _ => None,
    }
}

/// 历史兼容判定：仅双音节且左端为 Atomic（`yixiu` = yi|xiu）。
/// P5-0 起生产改用 [`leading_atomic_syllable`]：任意长度输入都保留完整首字块；
/// 本函数保留给旧对照测试，不再作为候选池预算依据。
pub fn leading_atomic_short_phrase<'a>(trie: &SyllableTrie, s: &'a str) -> Option<&'a str> {
    let lead = leading_atomic_syllable(trie, s)?;
    let rest = &s[lead.len()..];
    if rest.is_empty() {
        return None;
    }
    // 恰好两音节：余部本身也是一个完整音节。
    if is_atomic_syllable(trie, rest) {
        Some(lead)
    } else {
        None
    }
}

/// 解码池上限：整键 Atomic → ENUM；左端 Atomic 或未闭合声母 → 短语帽 + ENUM；
/// 其它 Phrase → 仅短语帽。
pub fn candidate_pool_limit_for_input(
    trie: &SyllableTrie,
    input: &str,
    max_candidates: usize,
) -> usize {
    let scope = resolve_candidate_scope(trie, input);
    if scope.is_atomic() {
        return candidate_pool_limit(true, max_candidates);
    }
    let phrase = candidate_pool_limit(false, max_candidates);
    // P5-0：左端 Atomic 与简拼首声母都保留完整单字块，翻页必须能到末字。
    // 歧义切分（fangan = fan|gan / fang|an）每个切分各留一份完整块预算。
    let leads = leading_atomic_syllables(trie, input);
    if !leads.is_empty() {
        phrase.saturating_add(SINGLE_SYLLABLE_ENUM_LIMIT.saturating_mul(leads.len()))
    } else if leading_open_initial(trie, input).is_some() {
        phrase.saturating_add(SINGLE_SYLLABLE_ENUM_LIMIT)
    } else {
        phrase
    }
}

/// All complete-cover syllable counts (liang → {1,2}).
pub fn complete_parse_counts(trie: &SyllableTrie, s: &str) -> Vec<usize> {
    let bytes = s.as_bytes();
    let n = bytes.len();
    if n == 0 {
        return vec![0];
    }
    let mut ways: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    ways[0].push(0);
    for i in 0..n {
        if ways[i].is_empty() {
            continue;
        }
        for end in trie.find_syllables(bytes, i) {
            let ks = ways[i].clone();
            for k in ks {
                let next = k + 1;
                if !ways[end].contains(&next) {
                    ways[end].push(next);
                }
            }
        }
    }
    ways[n].sort_unstable();
    ways[n].dedup();
    ways[n].clone()
}

/// 残部是否仍含至少一颗完整音节（可继续行内组合）。
///
/// 完整贪心切分成功 → true。切分因**尾部残键**失败时（`anzhenpiaol` 的 `l`），
/// 只要从左侧能取出合法音节仍算闭合——否则选「西」会把 `xi'anzhenpiaol`
/// 误判成 CommitClause，前缀直接上屏、长句冻结路径被拆掉。
/// 纯残键（`y` / `l`）左侧取不出音节 → false → CommitClause。
pub fn tail_has_closed_syllable(trie: &SyllableTrie, tail: &str) -> bool {
    let mut s = tail;
    while let Some(rest) = s.strip_prefix('\'') {
        s = rest;
    }
    if s.is_empty() {
        return false;
    }
    if !split_syllables(trie, s).is_empty() {
        return true;
    }
    // 全串切不开时，看起点是否仍是合法音节（允许未闭合尾巴）。
    let bytes = s.as_bytes();
    trie.find_syllables(bytes, 0)
        .into_iter()
        .any(|end| end > 0 && end <= bytes.len())
}

pub fn common_han_char(c: char) -> bool {
    COMMON_HAN.contains(c)
}

pub fn all_common_han(text: &str) -> bool {
    let mut n = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            return false;
        }
        if !common_han_char(c) {
            return false;
        }
        n += 1;
    }
    n > 0
}

/// Relative Floor gate (promotion only).
#[inline]
pub fn passes_relative_floor(score: f64, beam_top: f64, floor: f64) -> bool {
    score >= beam_top - floor
}

/// ConfidentSingles: Seen→τ; backoff/cold→Unigram Top-N surface.
///
/// Not applicable to whole words (`word_count ≤ 1`) or LexicalTiling paths.
pub fn confident_singles(
    text: &str,
    word_count: usize,
    has_multi_char_word: bool,
    all_transitions_seen: bool,
    min_seen_bigram_ln: f64,
) -> bool {
    if word_count <= 1 || has_multi_char_word {
        return false;
    }
    if all_transitions_seen {
        return min_seen_bigram_ln > BIGRAM_TAU;
    }
    all_common_han(text)
}

/// Space / projection: may CommitFull (免于逐字).
pub fn eligible_for_commit(
    consumed_end: usize,
    raw_len: usize,
    text: &str,
    word_count: usize,
    has_multi_char_word: bool,
    singles_confident: bool,
) -> bool {
    has_full_coverage(consumed_end, raw_len, text)
        && (word_count == 1 || has_multi_char_word || singles_confident)
}

/// Truncated dictionary prefix (not full cover).
pub fn is_truncated_prefix(consumed_end: usize, raw_len: usize, text: &str) -> bool {
    consumed_end > 0 && consumed_end < raw_len && !text.chars().any(|c| c.is_ascii_alphabetic())
}

/// Stage C sort key (lower is better):
/// 0 commit-eligible full cover · 1 Floor-promoted full cover ·
/// 2 truncated prefix · 3 degraded / weak full cover.
pub fn coverage_rank_key(
    consumed_end: usize,
    raw_len: usize,
    text: &str,
    word_count: usize,
    has_multi_char_word: bool,
    singles_confident: bool,
    score: f64,
    beam_top: f64,
    beam_has_truncated: bool,
) -> u8 {
    let full = has_full_coverage(consumed_end, raw_len, text);
    if full && (word_count == 1 || has_multi_char_word || singles_confident) {
        return 0;
    }
    if full && beam_has_truncated && passes_relative_floor(score, beam_top, COVERAGE_FLOOR) {
        return 1;
    }
    if is_truncated_prefix(consumed_end, raw_len, text) {
        return 2;
    }
    3
}

/// Exact Anchor 排序契约（同档硬约束，非全列表 Exact≺Fuzzy）。
///
/// 前置：`items` 已按「结构档主键 → 融合分降序」排好，且同档元素连续。
/// 对每个结构档：将该档内**第一条** Exact（分数降序下即该档最佳 Exact）移到档首；
/// 档内其余候选保持相对序，因而 Fuzzy 仍可紧贴锚点之后（强召回可见）。
///
/// 实现上用 `rotate_right` 完成「档首插入」，语义是排序契约而非事后补丁。
pub fn promote_exact_anchor_per_tier<T, K: PartialEq>(
    items: &mut [T],
    mut tier_key: impl FnMut(&T) -> K,
    mut is_exact: impl FnMut(&T) -> bool,
) {
    let n = items.len();
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && tier_key(&items[j]) == tier_key(&items[i]) {
            j += 1;
        }
        if let Some(off) = (i..j).position(|k| is_exact(&items[k])) {
            let k = i + off;
            if k > i {
                items[i..=k].rotate_right(1);
            }
        }
        i = j;
    }
}

/// `rerank_preserving_coverage` 的共享排序上下文。
///
/// 由候选集一次性计算；eager 排序与 parity 测试必须使用同一份上下文。
#[derive(Debug, Clone, Copy)]
pub struct CandidateRankContext {
    pub raw_len: usize,
    pub beam_top: f64,
    pub beam_has_truncated: bool,
}

impl CandidateRankContext {
    pub fn from_candidates(candidates: &[Candidate], raw_len: usize) -> Self {
        let beam_top = candidates
            .iter()
            .map(|c| c.weight as f64)
            .fold(f64::NEG_INFINITY, f64::max);
        let beam_has_truncated = candidates.iter().any(|c| {
            let end = effective_end(c, raw_len);
            is_truncated_prefix(end, raw_len, &c.text)
        });
        Self {
            raw_len,
            beam_top,
            beam_has_truncated,
        }
    }

    fn effective_end(&self, candidate: &Candidate) -> usize {
        effective_end(candidate, self.raw_len)
    }
}

fn effective_end(candidate: &Candidate, raw_len: usize) -> usize {
    if candidate.consumed_end == 0 {
        raw_len
    } else {
        candidate.consumed_end.min(raw_len)
    }
}

/// 结构档主键（lower is better），字段顺序即比较顺序。
///
/// 与 R1 之前的元组键逐字段一致：
/// `full_rank` → `coverage` → `word_rank` → `truncated_tier` → `syllable_rank`。
/// 权重与原始下标仍是主键相等时的次键，不进入本类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CandidateOrderKey {
    /// 0 = 全长覆盖；1 = 截断/非全长。
    pub full_rank: u8,
    /// [`coverage_rank_key`] 的结构档。
    pub coverage: u8,
    /// 0 = 整词（`word_count == 1`）；1 = 多词拼接/未知。
    pub word_rank: u8,
    /// 截断时：0 = 多字真词阶梯（B2）；1 = 首字档（B3）。
    pub truncated_tier: u8,
    /// 截断多字真词内按音节数降序（无音节元数据时退回汉字数）。
    pub syllable_rank: usize,
}

impl CandidateOrderKey {
    pub fn from_candidate(candidate: &Candidate, ctx: &CandidateRankContext) -> Self {
        let end = ctx.effective_end(candidate);
        let trunc = is_truncated_prefix(end, ctx.raw_len, &candidate.text);
        let han = candidate.text.chars().count();
        // REQ-4 B2/B3：截断多字真词（阶梯）必须整体位于首字档之前。
        // 非截断（全长）用 0，不参与此细分。
        let truncated_tier: u8 = if !trunc {
            0
        } else if han >= 2 {
            0 // B2 真词阶梯
        } else {
            1 // B3 首字档
        };
        // B2 内：音节数降序（无音节元数据时退回汉字数）。
        let syl = if candidate.consumed_syllable_count > 0 {
            candidate.consumed_syllable_count
        } else {
            han
        };
        let syllable_rank: usize = if trunc && han >= 2 {
            usize::MAX - syl
        } else {
            0
        };
        Self {
            // 全长汉字路径先于任何截断。否则记忆分会把首字抬到拼接句前面，
            // 投影再把窗口收成首音节单字。
            full_rank: u8::from(!has_full_coverage(end, ctx.raw_len, &candidate.text)),
            coverage: coverage_rank_key(
                end,
                ctx.raw_len,
                &candidate.text,
                candidate.word_count,
                candidate.has_multi_char_word,
                candidate.singles_confident,
                candidate.weight as f64,
                ctx.beam_top,
                ctx.beam_has_truncated,
            ),
            word_rank: u8::from(candidate.word_count != 1),
            truncated_tier,
            syllable_rank,
        }
    }

    pub fn as_tuple(self) -> (u8, u8, u8, u8, usize) {
        (
            self.full_rank,
            self.coverage,
            self.word_rank,
            self.truncated_tier,
            self.syllable_rank,
        )
    }
}

/// Memory 融合后的覆盖档保护重排。
///
/// `fuse_memory` 只按 `weight` 降序，会把高分**截断首字**（如「输」`end=3`）抬到
/// 全长整词（「输入」`end=5`）之前。槽 0 一旦变成非 eligible，投影会掉进
/// [`ProjectionMode::PerCharFirstSlot`]，候选窗只剩首音节单字——表现为
/// 「刚切换输入法还能打词，用一会就只能逐字选」。
///
/// 本函数在融合之后重新施加与 Lattice Stage C / REQ-4 桶序一致的主键：
/// [`coverage_rank_key`] → 整词优先 → [`promote_exact_anchor_per_tier`] →
/// **截断真词阶梯先于首字档** →
/// 同阶梯内音节数降序；记忆分只在同档内竞争。精确锚点保证每个结构档的最佳
/// Exact 不会被记忆加权后的 Fuzzy/Correction 抢走档首，但不会压低其余强召回词。
///
/// 反例：`jiangsusheng` 上「将」权重大于「江苏」，若截断档不细分，
/// 「江苏」会被挤进首字档中间。
pub fn rerank_preserving_coverage(candidates: Vec<Candidate>, raw_len: usize) -> Vec<Candidate> {
    if candidates.len() <= 1 || raw_len == 0 {
        return candidates;
    }
    let ctx = CandidateRankContext::from_candidates(&candidates, raw_len);
    let mut indexed: Vec<(CandidateOrderKey, usize, Candidate)> = candidates
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| {
            (
                CandidateOrderKey::from_candidate(&candidate, &ctx),
                index,
                candidate,
            )
        })
        .collect();
    indexed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| {
                b.2.weight
                    .partial_cmp(&a.2.weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.1.cmp(&b.1))
    });
    promote_exact_anchor_per_tier(
        &mut indexed,
        |(key, _, _)| *key,
        |(_, _, candidate)| candidate.match_quality == MatchQuality::Exact,
    );
    indexed.into_iter().map(|(_, _, c)| c).collect()
}

/// Legacy bucket helper (commit-eligible → 0, truncated → 1, else → 2).
/// Prefer [`coverage_rank_key`] for Stage C sorting.
pub fn coverage_bucket(
    consumed_end: usize,
    raw_len: usize,
    text: &str,
    word_count: usize,
    has_multi_char_word: bool,
    singles_confident: bool,
) -> u8 {
    if eligible_for_commit(
        consumed_end,
        raw_len,
        text,
        word_count,
        has_multi_char_word,
        singles_confident,
    ) {
        return 0;
    }
    if is_truncated_prefix(consumed_end, raw_len, text) {
        return 1;
    }
    2
}

/// Atomic input: Exact han=1 before ExactAlt han≥2.
pub fn atomic_exact_key(is_atomic_input: bool, word_count: usize, han: usize) -> u8 {
    if is_atomic_input && word_count == 1 && han == 1 {
        0
    } else if is_atomic_input && word_count == 1 && han >= 2 {
        1
    } else {
        2
    }
}

/// 整串输入能不能被当前拼音方案解释。不是「是不是乱敲」的猜测。
///
/// 大写混排由调度器在此之前走独立路径，不进这个判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDisposition {
    /// 整串（含用户 `'` 硬切的每一段）都有闭合音节切分。
    DecodeEligible,
    /// 除末尾一个未闭合音节前缀外，其余都已闭合（`zh`、`…piaol`）。
    PrefixPending,
    /// 不是全拼，但是 2–12 键的声母序列（`jsj`、`wm`），简拼通道可以解释。
    AbbrevEligible,
    /// 没有覆盖整串的允许路径。只保留原文，不进词网格。
    LiteralFallback,
}

/// 一份切分报告。投影、进不进词网格、开不开纠错都只读它。
///
/// `explained` / `unexplained` 是原始输入上的字节区间。用户键入的 `'` 是硬边界，
/// 不算未解释残段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputParseReport {
    pub disposition: InputDisposition,
    pub explained: Vec<(usize, usize)>,
    pub unexplained: Vec<(usize, usize)>,
    /// 短输入上值得展开纠错：整串已经能解释，或未解释字节很少。
    /// 纯简拼和大段残段都不值得。
    pub correction_worthwhile: bool,
}

impl InputParseReport {
    /// 残段太大，纠错也补不上。投影必须原文直通。
    pub fn raw_only(&self) -> bool {
        self.disposition == InputDisposition::LiteralFallback && !self.correction_worthwhile
    }

    /// 调度器是否跳过词网格。纠错关着时，差一点的残段同样跳过。
    pub fn skip_lattice(&self, correction_enabled: bool) -> bool {
        self.disposition == InputDisposition::LiteralFallback
            && !(correction_enabled && self.correction_worthwhile)
    }
}

/// 与 lattice 纠错展开上限对齐：更长的输入不靠纠错补洞。
const CORRECTION_WORTH_MAX_INPUT: usize = 16;
/// 未解释字节超过这个数，就不是「差一点」，纠错补不上。
const CORRECTION_WORTH_MAX_UNEXPLAINED: usize = 2;

/// 2–12 个声母，`zh`/`ch`/`sh` 算一个。`'` 只是硬边界，不占声母名额。
fn is_abbrev_key(raw: &str) -> bool {
    const SINGLE: &[u8] = b"bpmfdtnlgkhjqxzcsryw";
    let b = raw.as_bytes();
    let mut i = 0usize;
    let mut units = 0usize;
    while i < b.len() {
        if b[i] == b'\'' {
            i += 1;
            continue;
        }
        if i + 1 < b.len() && b[i + 1] != b'\'' && matches!(&b[i..i + 2], b"zh" | b"ch" | b"sh") {
            i += 2;
            units += 1;
            continue;
        }
        if !SINGLE.contains(&b[i]) {
            return false;
        }
        i += 1;
        units += 1;
    }
    (2..=12).contains(&units)
}

fn push_span(spans: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start < end {
        spans.push((start, end));
    }
}

/// 相邻残段并成一段，方便按「差几个字节」判断值不值得纠错。
fn push_coalesced(spans: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.1 == start {
            last.1 = end;
            return;
        }
    }
    spans.push((start, end));
}

/// 末段切点：`[0, k)` 是闭合音节，`[k, len)` 是未闭合前缀。`k == 0` 表示整段就是 `zh`。
fn trailing_open_cut(trie: &SyllableTrie, part: &str) -> Option<usize> {
    let n = part.len();
    let max_tail = crate::foundation::syllables::MAX_SYLLABLE_LEN.min(n);
    for tail_len in 1..=max_tail {
        let k = n - tail_len;
        if trie.walk(&part[k..]) != Some(false) {
            continue;
        }
        if k == 0 || !split_syllables(trie, &part[..k]).is_empty() {
            return Some(k);
        }
    }
    None
}

fn push_closed_syllables(explained: &mut Vec<(usize, usize)>, base: usize, syllables: &[String]) {
    let mut at = 0usize;
    for syl in syllables {
        let end = at + syl.len();
        push_span(explained, base + at, base + end);
        at = end;
    }
}

/// 整段切不开时，尽量标出闭合音节，剩下的记成未解释字节。
///
/// 未闭合前缀只在外层「闭合音节 + 一个尾前缀」成立时算已解释。
/// 这里再吞尾部字母会把 `nihaoxxx` 的最后一个 `x` 算成 `zh` 那种前缀。
fn explain_broken_segment(
    trie: &SyllableTrie,
    explained: &mut Vec<(usize, usize)>,
    unexplained: &mut Vec<(usize, usize)>,
    base: usize,
    part: &str,
) {
    let mut p = 0usize;
    let mut ends = [0usize; crate::foundation::syllables::MAX_SYLLABLE_LEN];
    while p < part.len() {
        let n = trie.syllable_ends(part.as_bytes(), p, &mut ends);
        if n > 0 {
            let end = ends[n - 1];
            push_span(explained, base + p, base + end);
            p = end;
            continue;
        }
        push_coalesced(unexplained, base + p, base + p + 1);
        p += 1;
    }
}

pub fn parse_input(trie: &SyllableTrie, raw: &str) -> InputParseReport {
    if raw.is_empty() {
        return InputParseReport {
            disposition: InputDisposition::DecodeEligible,
            explained: Vec::new(),
            unexplained: Vec::new(),
            correction_worthwhile: false,
        };
    }
    if !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'') {
        return InputParseReport {
            disposition: InputDisposition::LiteralFallback,
            explained: Vec::new(),
            unexplained: vec![(0, raw.len())],
            correction_worthwhile: false,
        };
    }

    let mut explained = Vec::new();
    let mut unexplained = Vec::new();
    let mut saw_open_tail = false;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'\'' {
            i += 1;
        }
        let part = &raw[start..i];
        let at_end = bytes[i..].iter().all(|&b| b == b'\'');
        let closed = split_syllables(trie, part);
        let open_cut = if at_end && closed.is_empty() {
            trailing_open_cut(trie, part)
        } else {
            None
        };
        if !closed.is_empty() {
            push_closed_syllables(&mut explained, start, &closed);
        } else if let Some(k) = open_cut {
            if k > 0 {
                let head = split_syllables(trie, &part[..k]);
                push_closed_syllables(&mut explained, start, &head);
            }
            push_span(&mut explained, start + k, start + part.len());
            saw_open_tail = true;
        } else {
            explain_broken_segment(trie, &mut explained, &mut unexplained, start, part);
        }
    }

    let abbrev = is_abbrev_key(raw);
    let disposition = if abbrev && !unexplained.is_empty() {
        InputDisposition::AbbrevEligible
    } else if unexplained.is_empty() && saw_open_tail {
        InputDisposition::PrefixPending
    } else if unexplained.is_empty() {
        InputDisposition::DecodeEligible
    } else {
        InputDisposition::LiteralFallback
    };
    let unexplained_bytes: usize = unexplained.iter().map(|(a, b)| b - a).sum();
    let unexplained_spans = unexplained.len();
    if disposition == InputDisposition::AbbrevEligible {
        explained.clear();
        unexplained.clear();
        push_span(&mut explained, 0, raw.len());
    }

    let correction_worthwhile = raw.len() <= CORRECTION_WORTH_MAX_INPUT
        && match disposition {
            InputDisposition::DecodeEligible | InputDisposition::PrefixPending => true,
            InputDisposition::AbbrevEligible => false,
            InputDisposition::LiteralFallback => {
                unexplained_bytes > 0
                    && unexplained_bytes <= CORRECTION_WORTH_MAX_UNEXPLAINED
                    && unexplained_spans <= CORRECTION_WORTH_MAX_UNEXPLAINED
            }
        };

    InputParseReport {
        disposition,
        explained,
        unexplained,
        correction_worthwhile,
    }
}

pub fn input_disposition(trie: &SyllableTrie, raw: &str) -> InputDisposition {
    parse_input(trie, raw).disposition
}

pub fn projection_mode(
    trie: &SyllableTrie,
    raw: &str,
    has_abbrev_or_phrase: bool,
    best_full_eligible: bool,
    best_prefix_residue_only: bool,
) -> ProjectionMode {
    let report = parse_input(trie, raw);
    // 大段无法解释时，简拼/纠错候选泄漏也不能把窗口留在短语态。
    if report.raw_only() {
        return ProjectionMode::RawPassThrough;
    }
    let closed = split_syllables(trie, raw);
    if closed.is_empty() {
        // 尾部残键会把整串切空。简拼、纠错、预测边，以及已经覆盖前缀的汉字
        // （全长句或残键前的前缀句）都留在短语窗。三者都没有才原文直通。
        if has_abbrev_or_phrase || best_full_eligible || best_prefix_residue_only {
            return ProjectionMode::FullPhrase;
        }
        return ProjectionMode::RawPassThrough;
    }
    if best_full_eligible || best_prefix_residue_only {
        return ProjectionMode::FullPhrase;
    }
    ProjectionMode::PerCharFirstSlot
}

/// 短语窗里是否还有可用的整句 / 多字截断阶梯。
///
/// 槽 0 若被高频单字占住，旧逻辑会只看槽 0 就掉进 [`ProjectionMode::PerCharFirstSlot`]，
/// 把整表换成首音节单字——`shurufahouxuan` 上「输入法候选 / 输入法 / 输入」全部消失，
/// 只剩「输/数/书」。只要列表里还有全覆盖或 ≥2 字截断真词，就必须留在短语窗。
pub fn has_phrase_or_ladder(candidates: &[Candidate], raw_len: usize) -> bool {
    if raw_len == 0 {
        return false;
    }
    candidates.iter().any(|candidate| {
        if candidate.text.is_empty()
            || candidate
                .text
                .chars()
                .any(|ch| ch.is_ascii_alphabetic())
        {
            return false;
        }
        let end = if candidate.consumed_end == 0 {
            raw_len
        } else {
            candidate.consumed_end
        };
        if has_full_coverage(end, raw_len, &candidate.text) {
            return true;
        }
        is_truncated_prefix(end, raw_len, &candidate.text)
            && candidate.text.chars().count() > 1
    })
}

/// User-visible / PerChar syllable queue: **maximal atomic** (greedy longest).
/// Never finest-split (kuai stays kuai, not ku|ai). Stage A DAG may still
/// keep overlapping edges for Lattice; this projection is for the queue only.
pub fn visible_cut_maximal(trie: &SyllableTrie, raw: &str) -> Vec<String> {
    split_syllables(trie, raw)
}

/// Align a display cut to Lattice best-path syllable end offsets when present.
/// `ends` are exclusive byte offsets into `raw` (ASCII pinyin). Empty/`ends`
/// that do not cover `raw` fall back to [`visible_cut_maximal`].
pub fn visible_cut_from_path_ends(trie: &SyllableTrie, raw: &str, ends: &[usize]) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    // Atomic input (kuai/piao/xian) must not display as finest multi-cut.
    if is_atomic_syllable(trie, raw) {
        return vec![raw.to_string()];
    }
    if ends.is_empty() || *ends.last().unwrap_or(&0) != raw.len() {
        return visible_cut_maximal(trie, raw);
    }
    let mut out = Vec::with_capacity(ends.len());
    let mut start = 0usize;
    for &end in ends {
        if end <= start || end > raw.len() {
            return visible_cut_maximal(trie, raw);
        }
        let piece = &raw[start..end];
        if !is_atomic_syllable(trie, piece) {
            return visible_cut_maximal(trie, raw);
        }
        out.push(piece.to_string());
        start = end;
    }
    if start != raw.len() {
        return visible_cut_maximal(trie, raw);
    }
    out
}

/// Space disposition after Stage C presentation (Scheduler reads Slot 0 only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceAction {
    /// Slot 0 covers raw fully — Commit whole phrase.
    CommitFull,
    /// Slot 0 is a dictionary prefix; remainder is residue-only — CommitClause.
    CommitClause { consumed_end: usize },
    /// Homogeneous first-syllable char list — freeze only, no host Commit.
    EnterPerCharFreeze,
    /// Prefix phrase frozen inline — freeze only, no host Commit (Path B).
    FreezeSpan { consumed_end: usize },
    /// No closed syllable and no abbrev — Commit raw ASCII.
    CommitRawAscii,
}

/// Classify Slot 0 for Space. `slot_consumed_end==0` means unknown → treat as full raw.
pub fn space_action(
    trie: &SyllableTrie,
    raw: &str,
    slot_text: &str,
    slot_consumed_end: usize,
    slot_word_count: usize,
    slot_has_multi_char_word: bool,
    singles_confident: bool,
    has_abbrev_hit: bool,
) -> SpaceAction {
    if raw.is_empty() {
        return SpaceAction::CommitRawAscii;
    }
    let end = if slot_consumed_end == 0 {
        raw.len()
    } else {
        slot_consumed_end.min(raw.len())
    };
    let eligible = eligible_for_commit(
        end,
        raw.len(),
        slot_text,
        slot_word_count,
        slot_has_multi_char_word,
        singles_confident,
    );
    let latin_only = slot_text
        .chars()
        .all(|c| c.is_ascii_alphabetic() || c.is_ascii_digit());
    let closed = split_syllables(trie, raw);
    if closed.is_empty() {
        // 焦点只盖住前缀（fdsf 翻到「反对」或「发」）时，残部与全拼对齐：
        // 多声母简拼残部（dsf / sf）走行内冻结；单字母残键（ceshiy 之 y / f）走分段回推。
        if !latin_only && end > 0 && end < raw.len() {
            let tail = &raw[end..];
            if tail_has_closed_syllable(trie, tail) || is_abbrev_key(tail) {
                return SpaceAction::FreezeSpan { consumed_end: end };
            }
            return SpaceAction::CommitClause { consumed_end: end };
        }
        if has_abbrev_hit && !latin_only {
            return SpaceAction::CommitFull;
        }
        return SpaceAction::CommitRawAscii;
    }
    if eligible || has_full_coverage(end, raw.len(), slot_text) {
        return SpaceAction::CommitFull;
    }
    if !latin_only && end > 0 && end < raw.len() {
        let tail = &raw[end..];
        if tail_has_closed_syllable(trie, tail) || is_abbrev_key(tail) {
            // 与 selection_commit_action 对齐：残部可继续组合 → 行内冻结。
            return SpaceAction::FreezeSpan { consumed_end: end };
        }
        return SpaceAction::CommitClause { consumed_end: end };
    }
    if latin_only {
        return SpaceAction::CommitRawAscii;
    }
    SpaceAction::EnterPerCharFreeze
}

/// 显式候选激活（SelectionActivate，如数字键选择或鼠标点击）判定。
/// 与 Space 自动判定区分：
/// - 若选中的候选消费了部分拼音（0 < consumed_end < raw.len()）：
///   - 若残部拼音包含合法闭合音节或多声母简拼（如 jiangsusheng + kunshanshi… / fdsf 选「发」余 dsf），
///     按现代工业标准视为行内冻结（Path B FrozenSpan）：返回 FreezeSpan，残部继续留在组合区内联呈现。
///   - 若残部拼音为单字母残键（如 ceshiy 之 y），视为尾部截断：返回 CommitClause，前缀词提交至宿主。
/// - 若选中的候选覆盖了全部拼音（consumed_end >= raw.len()），返回 CommitFull。
/// - 若纯 Latin 无音节映射，返回 CommitRawAscii。
pub fn selection_commit_action(
    raw: &str,
    slot_text: &str,
    slot_consumed_end: usize,
) -> SpaceAction {
    let trie = crate::foundation::syllables::build_syllable_trie();
    selection_commit_action_with_trie(&trie, raw, slot_text, slot_consumed_end)
}

pub fn selection_commit_action_with_trie(
    trie: &SyllableTrie,
    raw: &str,
    slot_text: &str,
    slot_consumed_end: usize,
) -> SpaceAction {
    if raw.is_empty() {
        return SpaceAction::CommitRawAscii;
    }
    let end = if slot_consumed_end == 0 {
        raw.len()
    } else {
        slot_consumed_end.min(raw.len())
    };
    let latin_only = slot_text
        .chars()
        .all(|c| c.is_ascii_alphabetic() || c.is_ascii_digit());
    if latin_only && end == raw.len() {
        return SpaceAction::CommitRawAscii;
    }
    if end > 0 && end < raw.len() {
        let remainder = &raw[end..];
        if tail_has_closed_syllable(trie, remainder) || is_abbrev_key(remainder) {
            SpaceAction::FreezeSpan { consumed_end: end }
        } else {
            SpaceAction::CommitClause { consumed_end: end }
        }
    } else {
        SpaceAction::CommitFull
    }
}

/// Spec §22B: Runtime-computed leave eligibility (never Candidate-intrinsic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitAuthorization {
    None,
    FreezeOnly,
    Clause,
    Final,
    Verbatim,
}

/// Spec §34A LearningTransaction effects for conformance vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearningEffect {
    None,
    Open,
    AppendDraft,
    Finalize,
    Revoke,
}

/// Spec §2A DecisionAction (Space path subset used by conformance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionAction {
    NoOp,
    SelectionActivate,
    Freeze,
    Unfreeze,
    CommitClause,
    FinalCommit,
    VerbatimCommit,
    Discard,
    Revoke,
    PassThrough,
}

/// Map SpaceAction → CommitAuthorization (Runtime decision helper).
pub fn commit_authorization_from_space(action: SpaceAction) -> CommitAuthorization {
    match action {
        SpaceAction::CommitFull => CommitAuthorization::Final,
        SpaceAction::CommitClause { .. } => CommitAuthorization::Clause,
        SpaceAction::EnterPerCharFreeze | SpaceAction::FreezeSpan { .. } => {
            CommitAuthorization::FreezeOnly
        }
        SpaceAction::CommitRawAscii => CommitAuthorization::Verbatim,
    }
}

/// Map SpaceAction → DecisionAction for Space events after SelectionResolution.
pub fn decision_action_from_space(action: SpaceAction) -> DecisionAction {
    match action {
        SpaceAction::CommitFull => DecisionAction::FinalCommit,
        SpaceAction::CommitClause { .. } => DecisionAction::CommitClause,
        SpaceAction::EnterPerCharFreeze | SpaceAction::FreezeSpan { .. } => DecisionAction::Freeze,
        SpaceAction::CommitRawAscii => DecisionAction::VerbatimCommit,
    }
}

/// After Number SelectionActivate, Auth follows the same Space map (§31A).
/// Returns (SelectionActivate, Auth) — SA is real for Number, unlike Enter.
pub fn decision_after_number_selection(
    action: SpaceAction,
) -> (DecisionAction, CommitAuthorization) {
    (
        DecisionAction::SelectionActivate,
        commit_authorization_from_space(action),
    )
}

/// Enter ResolveActiveSelection is NOT a SelectionActivation event (§31A / CASE-INT-ENTER-001).
pub fn decision_after_enter_resolve(action: SpaceAction) -> DecisionAction {
    decision_action_from_space(action)
}

/// Default Learning effect for a Space commit path (spec §34A).
pub fn learning_effect_from_space(action: SpaceAction) -> LearningEffect {
    match action {
        SpaceAction::CommitFull | SpaceAction::CommitRawAscii => LearningEffect::Finalize,
        SpaceAction::CommitClause { .. } => LearningEffect::AppendDraft,
        SpaceAction::EnterPerCharFreeze | SpaceAction::FreezeSpan { .. } => LearningEffect::None,
    }
}

/// Host output order for CommitClause + punctuation (spec §31A I22).
/// Returns ordered host strings: clause text, then punctuation.
pub fn host_order_clause_then_punct(clause: &str, punct: &str) -> Vec<String> {
    vec![clause.to_string(), punct.to_string()]
}

/// Spec §31B — composition-plane capability support (not ABI enum dump).
///
/// `Unknown` MUST degrade like `Unsupported` (SEM-CAPDEG-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapSupport {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

impl CapSupport {
    /// Optimistic editing is forbidden for Unknown/Unsupported.
    pub fn is_supported(self) -> bool {
        matches!(self, CapSupport::Supported)
    }
}

/// Composition-plane capability bundle (§31B.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositionEditingCaps {
    pub composition_editing: CapSupport,
    pub composition_cursor: CapSupport,
    pub range_replacement: CapSupport,
}

impl Default for CompositionEditingCaps {
    fn default() -> Self {
        // Conservative: UNKNOWN → append-only / no RangeReplace.
        Self {
            composition_editing: CapSupport::Unknown,
            composition_cursor: CapSupport::Unknown,
            range_replacement: CapSupport::Unknown,
        }
    }
}

impl CompositionEditingCaps {
    pub const fn unsupported() -> Self {
        Self {
            composition_editing: CapSupport::Unsupported,
            composition_cursor: CapSupport::Unsupported,
            range_replacement: CapSupport::Unsupported,
        }
    }

    pub const fn supported() -> Self {
        Self {
            composition_editing: CapSupport::Supported,
            composition_cursor: CapSupport::Supported,
            range_replacement: CapSupport::Supported,
        }
    }

    /// Internal caret / non-append edits allowed only when Supported.
    pub fn editing_enabled(self) -> bool {
        self.composition_editing.is_supported()
    }
}

/// Configuration when COMPOSITION_EDITING is not Supported (§31B.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorMoveConfig {
    /// Consume without melt / without relocating caret.
    #[default]
    ConsumeNoOp,
    /// Pass through to Host.
    PassThrough,
}

/// CursorMove disposition after Capability → Editing Policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorMoveDisposition {
    Relocate,
    NoOpConsumed,
    PassThrough,
}

/// §31B.2 / CASE-CAP-001 — CursorMove under editing capability.
pub fn cursor_move_disposition(
    caps: CompositionEditingCaps,
    config: CursorMoveConfig,
) -> CursorMoveDisposition {
    if caps.editing_enabled() || caps.composition_cursor.is_supported() {
        CursorMoveDisposition::Relocate
    } else {
        match config {
            CursorMoveConfig::ConsumeNoOp => CursorMoveDisposition::NoOpConsumed,
            CursorMoveConfig::PassThrough => CursorMoveDisposition::PassThrough,
        }
    }
}

/// Why RangeReplace is denied (§31B.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeReplaceDenied {
    EditingUnsupported,
    RangeReplacementUnsupported,
    TouchesFrozenSpan,
    TouchesCommittedClause,
}

/// Admit RangeReplace: COMPOSITION_EDITING ∧ RANGE_REPLACEMENT Supported,
/// and the range must not pretend Host-committed / Frozen Host-leave is reversible.
pub fn admit_range_replace(
    caps: CompositionEditingCaps,
    intersects_frozen: bool,
    pretends_committed_reversible: bool,
) -> Result<(), RangeReplaceDenied> {
    if !caps.composition_editing.is_supported() {
        return Err(RangeReplaceDenied::EditingUnsupported);
    }
    if !caps.range_replacement.is_supported() {
        return Err(RangeReplaceDenied::RangeReplacementUnsupported);
    }
    if pretends_committed_reversible {
        return Err(RangeReplaceDenied::TouchesCommittedClause);
    }
    if intersects_frozen {
        // Spec: forbidden when Auth would require Host mutate of Frozen first.
        return Err(RangeReplaceDenied::TouchesFrozenSpan);
    }
    Ok(())
}

/// FocusOut LearningTransaction effect (§38 / I14 / CASE-INT-FOCUS-001).
pub fn learning_effect_on_focus_out() -> LearningEffect {
    learning_effect_on_interrupt(InterruptRevokeKind::FocusOut)
}

/// §31A interruption kinds that force Learning = Revoke (no Staging).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptRevokeKind {
    /// Esc → Discard Composition.
    Esc,
    /// Command Clear / equivalent discard.
    Clear,
    /// FocusOut → Revoke unfinished Composition.
    FocusOut,
    /// IMEDisable → same Revoke ladder as FocusOut.
    ImeDisable,
    /// ModeSwitch away from Native composition → Revoke (not Commit raw).
    ModeSwitchAway,
}

/// Esc / FocusOut / IMEDisable / ModeSwitch away → Learning Revoke (§31A matrix).
pub fn learning_effect_on_interrupt(kind: InterruptRevokeKind) -> LearningEffect {
    let _ = kind;
    LearningEffect::Revoke
}

/// Derive composition-plane caps from already-decoded support levels.
/// Callers map platform Feature → CapSupport without embedding ABI enum names.
pub fn composition_editing_caps_from_levels(
    composition_editing: CapSupport,
    composition_cursor: CapSupport,
    range_replacement: CapSupport,
) -> CompositionEditingCaps {
    CompositionEditingCaps {
        composition_editing,
        composition_cursor,
        range_replacement,
    }
}

/// Spec §2A.7 — Lattice bound to the Composition revision it was decoded for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatticeSnapshot {
    pub revision: u64,
}

impl LatticeSnapshot {
    pub const fn bound(revision: u64) -> Self {
        Self { revision }
    }
}

/// Rejected when lattice.revision < composition revision (§2A.7 / CASE-STALE-LATTICE-001).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleLattice {
    pub lattice_revision: u64,
    pub composition_revision: u64,
}

/// Admit a LatticeSnapshot for InteractionDecision (Projection / Auth).
///
/// Older lattice MUST NOT yield a valid ProjectionDecision or CommitAuthorization.
pub fn admit_lattice(
    lattice: LatticeSnapshot,
    composition_revision: u64,
) -> Result<LatticeSnapshot, StaleLattice> {
    if lattice.revision < composition_revision {
        Err(StaleLattice {
            lattice_revision: lattice.revision,
            composition_revision,
        })
    } else {
        Ok(lattice)
    }
}

/// Projection evaluate gated by §2A.7. `None` = MUST NOT emit ProjectionDecision.
pub fn projection_mode_admitted(
    lattice: LatticeSnapshot,
    composition_revision: u64,
    trie: &SyllableTrie,
    raw: &str,
    has_abbrev_or_phrase: bool,
    best_full_eligible: bool,
    best_prefix_residue_only: bool,
) -> Option<ProjectionMode> {
    admit_lattice(lattice, composition_revision).ok()?;
    Some(projection_mode(
        trie,
        raw,
        has_abbrev_or_phrase,
        best_full_eligible,
        best_prefix_residue_only,
    ))
}

/// CommitAuthorization evaluate gated by §2A.7. `None` = MUST NOT emit Auth.
pub fn commit_authorization_admitted(
    lattice: LatticeSnapshot,
    composition_revision: u64,
    action: SpaceAction,
) -> Option<CommitAuthorization> {
    admit_lattice(lattice, composition_revision).ok()?;
    Some(commit_authorization_from_space(action))
}

/// 1-based SelectionActivate index validation (I21).
pub fn selection_activate_1based(index: usize, stream_len: usize) -> Option<usize> {
    if index == 0 || index > stream_len {
        return None;
    }
    Some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::syllables::build_syllable_trie;

    #[test]
    fn liang_parses_one_and_two() {
        let t = build_syllable_trie();
        let mut c = complete_parse_counts(&t, "liang");
        c.sort();
        // "liang" (1), "li"+"ang" (2), "li"+"a"+"ng" (3, 因 ng 为合法音节)
        assert_eq!(c, vec![1, 2, 3]);
        assert!(is_atomic_syllable(&t, "liang"));
        assert!(is_atomic_syllable(&t, "kuai"));
        assert!(!is_atomic_syllable(&t, "nihao"));
    }

    #[test]
    fn wm_has_no_closed_syllable() {
        let t = build_syllable_trie();
        assert!(split_syllables(&t, "wm").is_empty());
        assert_eq!(
            projection_mode(&t, "wm", true, false, false),
            ProjectionMode::FullPhrase
        );
        assert_eq!(
            projection_mode(&t, "wm", false, false, false),
            ProjectionMode::RawPassThrough
        );
    }

    /// 尾残键把闭合切分清空时，前缀汉字句不能被换成整段拼音。
    #[test]
    fn open_tail_with_prefix_han_stays_full_phrase() {
        let t = build_syllable_trie();
        let raw = "xuexiqiongkurendekuail";
        assert!(split_syllables(&t, raw).is_empty());
        assert_eq!(input_disposition(&t, raw), InputDisposition::PrefixPending);
        assert_eq!(
            projection_mode(&t, raw, false, false, true),
            ProjectionMode::FullPhrase
        );
        assert_eq!(
            projection_mode(&t, raw, false, true, false),
            ProjectionMode::FullPhrase
        );
        assert_eq!(
            projection_mode(&t, raw, false, false, false),
            ProjectionMode::RawPassThrough
        );
    }

    /// 回归（shenme 无候选）：轻声音节 me（么）须在表中——否则
    /// `shen|me` 不闭合，projection_mode 落 RawPassThrough 整批丢弃短语候选。
    #[test]
    fn shenme_closes_with_neutral_me() {
        let t = build_syllable_trie();
        assert_eq!(
            split_syllables(&t, "shenme"),
            vec!["shen".to_string(), "me".to_string()]
        );
    }

    #[test]
    fn kuaileni_without_eligible_is_per_char() {
        let t = build_syllable_trie();
        assert_eq!(
            projection_mode(&t, "kuaileni", false, false, false),
            ProjectionMode::PerCharFirstSlot
        );
    }

    #[test]
    fn phrase_or_ladder_keeps_shurufahouxuan_style_window() {
        use crate::foundation::candidate::CandidateSource;
        let raw_len = "shurufahouxuan".len();
        let ladder = vec![
            Candidate::new("输", 0.2, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(3),
            Candidate::new("输入法", -0.7, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(7)
                .with_multi_char_word(true),
            Candidate::new("输入", -0.3, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(true),
            Candidate::new("输入法候选", -4.5, CandidateSource::Viterbi, 2)
                .with_word_count(2)
                .with_consumed_end(raw_len)
                .with_multi_char_word(true),
        ];
        assert!(
            has_phrase_or_ladder(&ladder, raw_len),
            "槽 0 虽是单字，列表里仍有整句/阶梯"
        );
        let only_singles = vec![
            Candidate::new("输", 0.2, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(3),
            Candidate::new("数", 0.1, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(3),
        ];
        assert!(!has_phrase_or_ladder(&only_singles, raw_len));
    }

    #[test]
    fn input_disposition_keeps_closed_pinyin_and_rejects_unexplained_residue() {
        let t = build_syllable_trie();
        use InputDisposition::*;
        assert_eq!(input_disposition(&t, "nihao"), DecodeEligible);
        assert_eq!(input_disposition(&t, "xixixixixi"), DecodeEligible);
        assert_eq!(input_disposition(&t, "xi'anzhenpiaol"), PrefixPending);
        assert_eq!(input_disposition(&t, "zh"), PrefixPending);
        assert_eq!(input_disposition(&t, "piaol"), PrefixPending);
        assert_eq!(input_disposition(&t, "jsj"), AbbrevEligible);
        assert_eq!(input_disposition(&t, "wm"), AbbrevEligible);
        assert_eq!(input_disposition(&t, "uuuuuuuuuu"), LiteralFallback);
        assert_eq!(input_disposition(&t, "nihaoxxx"), LiteralFallback);
        assert_eq!(
            input_disposition(&t, "ewriuuuuuuuuuuxixixixixiixixxxxxx"),
            LiteralFallback
        );
    }

    #[test]
    fn parse_report_is_the_only_coverage_fact() {
        let t = build_syllable_trie();
        let nihao = parse_input(&t, "nihao");
        assert_eq!(nihao.disposition, InputDisposition::DecodeEligible);
        assert!(nihao.unexplained.is_empty());
        assert!(nihao.correction_worthwhile);
        assert_eq!(nihao.explained, vec![(0, 2), (2, 5)]);

        let cut = parse_input(&t, "xi'an");
        assert_eq!(cut.disposition, InputDisposition::DecodeEligible);
        assert_eq!(cut.explained, vec![(0, 2), (3, 5)]);

        let shan = parse_input(&t, "shanhai");
        assert_eq!(shan.disposition, InputDisposition::DecodeEligible);
        assert!(shan.correction_worthwhile);

        let long_ok = parse_input(&t, "nihaonihaonihaonihao");
        assert_eq!(long_ok.disposition, InputDisposition::DecodeEligible);
        assert!(
            !long_ok.correction_worthwhile,
            "超过纠错展开上限的合法全拼不再靠纠错补洞"
        );

        let pending = parse_input(&t, "xi'anzhenpiaol");
        assert_eq!(pending.disposition, InputDisposition::PrefixPending);
        assert!(pending.unexplained.is_empty());
        assert!(pending.correction_worthwhile);

        let abbrev = parse_input(&t, "jsj");
        assert_eq!(abbrev.disposition, InputDisposition::AbbrevEligible);
        assert!(abbrev.unexplained.is_empty());
        assert!(!abbrev.correction_worthwhile, "简拼不靠纠错补成全拼");

        let junk = parse_input(&t, "nihaoxxx");
        assert_eq!(junk.disposition, InputDisposition::LiteralFallback);
        assert_eq!(junk.unexplained, vec![(5, 8)]);
        assert!(!junk.correction_worthwhile, "三字节残段不是差一点");
        assert_eq!(
            projection_mode(&t, "nihaoxxx", true, false, false),
            ProjectionMode::RawPassThrough,
            "泄漏的简拼候选也不能把无法解释的整串留在短语窗"
        );

        let near = parse_input(&t, "nihoa");
        assert_eq!(near.disposition, InputDisposition::LiteralFallback);
        assert_eq!(near.unexplained, vec![(2, 3)]);
        assert!(near.correction_worthwhile, "只差一个字节时才允许纠错进网格");

        let long = parse_input(&t, "ewriuuuuuuuuuuxixixixixiixixxxxxx");
        assert!(!long.correction_worthwhile);
        assert!(!long.unexplained.is_empty());
    }

    #[test]
    fn residue_y_is_not_closed() {
        let t = build_syllable_trie();
        assert!(!tail_has_closed_syllable(&t, "y"));
        assert!(!tail_has_closed_syllable(&t, "l"));
        assert!(tail_has_closed_syllable(&t, "ku"));
        // 尾部残键不得抹掉前面的闭合音节。
        assert!(tail_has_closed_syllable(&t, "anzhenpiaol"));
        assert!(tail_has_closed_syllable(&t, "'anzhenpiaol"));
        assert!(tail_has_closed_syllable(&t, "piaol"));
    }

    #[test]
    fn selection_incomplete_tail_still_freezes_prefix() {
        let t = build_syllable_trie();
        let raw = "xi'anzhenpiaol";
        // 「西」盖住 xi（含紧随的用户隔音）→ 残部仍有 an|zhen|piao + 残键 l。
        let act = selection_commit_action_with_trie(&t, raw, "西", 3);
        assert_eq!(
            act,
            SpaceAction::FreezeSpan { consumed_end: 3 },
            "残键尾巴不得把前缀选词降成 CommitClause"
        );
        // 纯残键尾巴仍是 Clause。
        assert_eq!(
            selection_commit_action_with_trie(&t, "ceshiy", "测试", 5),
            SpaceAction::CommitClause { consumed_end: 5 }
        );
    }

    #[test]
    fn atomic_exact_orders_liang() {
        assert!(atomic_exact_key(true, 1, 1) < atomic_exact_key(true, 1, 2));
    }

    #[test]
    fn resolve_candidate_scope_atomic_vs_phrase() {
        let t = build_syllable_trie();
        assert!(matches!(
            resolve_candidate_scope(&t, "yi"),
            CandidateScope::AtomicSyllable { .. }
        ));
        assert!(matches!(
            resolve_candidate_scope(&t, "xian"),
            CandidateScope::AtomicSyllable { .. }
        ));
        assert!(matches!(
            resolve_candidate_scope(&t, "y"),
            CandidateScope::Phrase
        ));
        assert!(matches!(
            resolve_candidate_scope(&t, "xi'an"),
            CandidateScope::Phrase
        ));
        assert!(matches!(
            resolve_candidate_scope(&t, "nihao"),
            CandidateScope::Phrase
        ));
    }

    #[test]
    fn leading_atomic_yixiu_and_pool_budget() {
        let t = build_syllable_trie();
        assert_eq!(leading_syllable(&t, "yixiu"), Some("yi"));
        assert_eq!(leading_atomic_syllable(&t, "yixiu"), Some("yi"));
        assert_eq!(leading_atomic_short_phrase(&t, "yixiu"), Some("yi"));
        assert_eq!(leading_atomic_syllable(&t, "y"), None);
        assert_eq!(leading_atomic_syllable(&t, "yi"), Some("yi"));
        // P5-0：长句左端 Atomic 也抬完整枚举预算（完整单字必须可翻完）。
        assert!(leading_atomic_syllable(&t, "lingdaoaihuabing").is_some());
        assert_eq!(leading_atomic_short_phrase(&t, "lingdaoaihuabing"), None);
        assert_eq!(
            candidate_pool_limit_for_input(&t, "yixiu", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT
        );
        assert_eq!(
            candidate_pool_limit_for_input(&t, "yi", 200),
            SINGLE_SYLLABLE_ENUM_LIMIT
        );
        let nihao_leads = leading_atomic_syllables(&t, "nihao");
        assert_eq!(nihao_leads, vec!["ni"], "边缘「n」不得进入完整块");
        assert_eq!(
            candidate_pool_limit_for_input(&t, "nihao", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT
        );
        let ling_leads = leading_atomic_syllables(&t, "lingdaoaihuabing");
        assert!(ling_leads.len() >= 2, "lingdao 应有 li/ling 等歧义切分");
        assert_eq!(
            candidate_pool_limit_for_input(&t, "lingdaoaihuabing", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT * ling_leads.len()
        );
        assert_eq!(
            candidate_pool_limit_for_input(&t, "yixinyiyi", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT
        );
        assert_eq!(
            leading_atomic_syllables(&t, "fangan"),
            vec!["fa", "fan", "fang"]
        );
        assert_eq!(
            candidate_pool_limit_for_input(&t, "fangan", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT * 3
        );
    }

    /// 候选池只由输入形态与 max_candidates 决定；page_size 不参与。
    #[test]
    fn candidate_pool_is_independent_of_page_size() {
        // 非单音节：默认 200 → 固定池上限 80；小配置保留 20 下限。
        assert_eq!(candidate_pool_limit(false, 200), 80);
        assert_eq!(candidate_pool_limit(false, 80), 80);
        assert_eq!(candidate_pool_limit(false, 9), 20);
        assert_eq!(candidate_pool_limit(false, 20), 20);
        assert_eq!(candidate_pool_limit(false, 1_000), 80);
        // 单音节仍走同音字全集，不受 max_candidates/page_size 影响。
        assert_eq!(candidate_pool_limit(true, 9), SINGLE_SYLLABLE_ENUM_LIMIT);
        assert_eq!(candidate_pool_limit(true, 200), SINGLE_SYLLABLE_ENUM_LIMIT);
        // 同一 max_candidates 下，任何 page_size（本函数没有该入参）都不会改变结果。
        //
        // 回归：禁止再引入 `present_cap = page_size×6`（page_size=7 → 42 = 6 页）。
        // 展示分页不得改写生成池；池上限恒为 NON_SINGLE_CANDIDATE_CAP。
        for page_size in 5usize..=10 {
            let old_present_cap = page_size.saturating_mul(6).max(40).min(80);
            let pool = candidate_pool_limit(false, 200);
            assert_eq!(pool, NON_SINGLE_CANDIDATE_CAP);
            assert!(
                pool > old_present_cap || page_size >= 14,
                "page_size={page_size}: 池 {pool} 不得退回旧 present_cap {old_present_cap}"
            );
        }
    }

    #[test]
    fn candidate_window_policy_wraps_limits() {
        let p = CandidateWindowPolicy {
            single_syllable_cap: 600,
            non_single_floor: 10,
            non_single_cap: 40,
        };
        assert_eq!(p.pool_limit(true, 1), 600);
        assert_eq!(p.pool_limit(false, 1), 10);
        assert_eq!(p.pool_limit(false, 100), 40);
        assert_eq!(
            CandidateWindowPolicy::default().pool_limit(false, 200),
            NON_SINGLE_CANDIDATE_CAP
        );
    }

    #[test]
    fn space_action_kuaileni_weak_enters_freeze() {
        let t = build_syllable_trie();
        // Prefix 快了 with closed remainder ni → FreezeSpan，与数字键同幅。
        assert_eq!(
            space_action(&t, "kuaileni", "快了", 6, 1, true, false, false),
            SpaceAction::FreezeSpan { consumed_end: 6 }
        );
    }

    #[test]
    fn space_action_ceshiy_clause() {
        let t = build_syllable_trie();
        assert_eq!(
            space_action(&t, "ceshiy", "测试", 5, 1, true, false, false),
            SpaceAction::CommitClause { consumed_end: 5 }
        );
    }

    #[test]
    fn space_action_abbrev_prefix_char_keeps_the_tail() {
        let t = build_syllable_trie();
        // 多声母简拼残部（dsf / sf）与全拼对齐走行内冻结；单字母残部（f）走 CommitClause。
        assert_eq!(
            space_action(&t, "fdsf", "发", 1, 1, false, false, true),
            SpaceAction::FreezeSpan { consumed_end: 1 }
        );
        assert_eq!(
            space_action(&t, "fdsf", "反对", 2, 1, true, false, true),
            SpaceAction::FreezeSpan { consumed_end: 2 }
        );
        assert_eq!(
            space_action(&t, "fdsf", "发大水", 3, 1, true, false, true),
            SpaceAction::CommitClause { consumed_end: 3 }
        );
        assert_eq!(
            space_action(&t, "fdsf", "房地产开发", 4, 1, true, false, true),
            SpaceAction::CommitFull
        );
        assert_eq!(
            leading_open_initial(&t, "fdsf"),
            Some("f")
        );
        assert_eq!(
            leading_open_initial(&t, "zhrm"),
            Some("z")
        );
        assert_eq!(
            leading_open_initial(&t, "zhren"),
            Some("zh")
        );
        assert_eq!(
            candidate_pool_limit_for_input(&t, "fdsf", 200),
            NON_SINGLE_CANDIDATE_CAP + SINGLE_SYLLABLE_ENUM_LIMIT
        );
    }

    #[test]
    fn space_action_wm_abbrev_commits() {
        let t = build_syllable_trie();
        assert_eq!(
            space_action(&t, "wm", "我们", 2, 1, true, false, true),
            SpaceAction::CommitFull
        );
        assert_eq!(
            space_action(&t, "wm", "wm", 2, 0, false, false, false),
            SpaceAction::CommitRawAscii
        );
    }

    #[test]
    fn space_action_full_phrase() {
        let t = build_syllable_trie();
        assert_eq!(
            space_action(&t, "nihao", "你好", 5, 1, true, false, false),
            SpaceAction::CommitFull
        );
    }

    #[test]
    fn visible_cut_never_finest_splits_kuai() {
        let t = build_syllable_trie();
        assert_eq!(
            visible_cut_maximal(&t, "kuaileni"),
            vec!["kuai", "le", "ni"]
        );
        assert_eq!(visible_cut_maximal(&t, "tianqi"), vec!["tian", "qi"]);
        // Best-path ends may refine display, but must stay atomic syllables.
        assert_eq!(
            visible_cut_from_path_ends(&t, "nihao", &[2, 5]),
            vec!["ni", "hao"]
        );
        // Illegal finest path falls back to maximal.
        assert_eq!(
            visible_cut_from_path_ends(&t, "kuai", &[2, 4]),
            vec!["kuai"]
        );
    }

    #[test]
    fn stage_c_tau_floor_topn_contract() {
        assert_eq!(COMMON_HAN.chars().count(), COMMON_HAN_TOP_N);
        // Relative Floor alone never proves commit on all-singles.
        assert!(passes_relative_floor(-1.0, -1.0, COVERAGE_FLOOR));
        assert!(!confident_singles("策湿衣", 3, false, false, 0.0));
        // Seen path must clear τ.
        assert!(confident_singles(
            "中国人",
            3,
            false,
            true,
            BIGRAM_TAU + 0.1
        ));
        assert!(!confident_singles("中国人", 3, false, true, BIGRAM_TAU));
        // Backoff: common-han surface.
        assert!(confident_singles("他很好", 3, false, false, 0.0));
        // Floor promotes weak full cover over truncated; does not grant commit.
        let beam_top = -0.8;
        let weak_full = -20.0; // ≪ beam_top − Floor
        assert_eq!(
            coverage_rank_key(6, 6, "策湿衣", 3, false, false, weak_full, beam_top, true),
            3,
            "far below Floor → degraded; truncated stays preferred"
        );
        let near_full = -2.0;
        assert_eq!(
            coverage_rank_key(6, 6, "他很好", 3, false, false, near_full, beam_top, true),
            1,
            "within Floor → promote over truncated"
        );
        assert!(!eligible_for_commit(6, 6, "他很好", 3, false, false));
        assert_eq!(
            coverage_rank_key(5, 5, "你好", 1, true, false, -1.0, -1.0, false),
            0
        );
        assert_eq!(
            coverage_rank_key(4, 6, "测试", 1, true, false, -0.8, -0.8, true),
            2
        );
    }

    #[test]
    fn rerank_preserving_coverage_keeps_full_phrase_above_first_char() {
        use crate::foundation::candidate::{Candidate, CandidateSource};
        // 模拟记忆融合后：「输」权重更高但仍是截断前缀。
        let cands = vec![
            Candidate::new("输", 10.5, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(3)
                .with_multi_char_word(false),
            Candidate::new("输入", 8.0, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(true),
        ];
        let out = rerank_preserving_coverage(cands, 5);
        assert_eq!(out[0].text, "输入");
        assert_eq!(out[1].text, "输");
    }

    #[test]
    fn memory_rerank_keeps_best_exact_anchor_without_hiding_strong_fuzzy() {
        use crate::foundation::candidate::{Candidate, CandidateSource, MatchQuality};
        // 模拟记忆融合后，模糊词获得极高权重；三者都是全长整词。
        // 最佳 Exact 必须锚定槽 0，但冷门 Exact 不应把强 Fuzzy 挤到后面。
        let cands = vec![
            Candidate::new("枫溪", 100.0, CandidateSource::Viterbi, 2)
                .with_match_quality(MatchQuality::Fuzzy)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(true),
            Candidate::new("分析", -10.0, CandidateSource::Viterbi, 2)
                .with_match_quality(MatchQuality::Exact)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(true),
            Candidate::new("分希", -20.0, CandidateSource::Viterbi, 2)
                .with_match_quality(MatchQuality::Exact)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(true),
        ];
        let out = rerank_preserving_coverage(cands, 5);
        assert_eq!(out[0].text, "分析");
        assert_eq!(out[1].text, "枫溪");
        assert_eq!(out[2].text, "分希");
    }

    #[test]
    fn promote_exact_anchor_applies_per_tier_not_global_only() {
        // 两档各有 Fuzzy 压 Exact：每档都应锚定，而非只修全局第一条 Exact 所在档。
        #[derive(Debug, PartialEq)]
        struct Row {
            tier: u8,
            exact: bool,
            text: &'static str,
        }
        let mut rows = vec![
            Row {
                tier: 0,
                exact: false,
                text: "fuzzy0",
            },
            Row {
                tier: 0,
                exact: true,
                text: "exact0",
            },
            Row {
                tier: 1,
                exact: false,
                text: "fuzzy1",
            },
            Row {
                tier: 1,
                exact: true,
                text: "exact1",
            },
        ];
        promote_exact_anchor_per_tier(&mut rows, |r| r.tier, |r| r.exact);
        assert_eq!(rows[0].text, "exact0");
        assert_eq!(rows[1].text, "fuzzy0");
        assert_eq!(rows[2].text, "exact1");
        assert_eq!(rows[3].text, "fuzzy1");
    }

    #[test]
    fn weak_full_sentence_stays_slot0_and_space_commits() {
        use crate::foundation::candidate::{Candidate, CandidateSource};
        let t = build_syllable_trie();
        // 未达整词 / ConfidentSingles。全长拼接句仍占槽 0，空格提交它。
        let cands = vec![
            Candidate::new("字", 9.0, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(2)
                .with_multi_char_word(false),
            Candidate::new("自绘面板", 0.1, CandidateSource::Viterbi, 4)
                .with_word_count(2)
                .with_consumed_end(12)
                .with_multi_char_word(true),
        ];
        let out = rerank_preserving_coverage(cands, 12);
        assert_eq!(out[0].text, "自绘面板");
        assert_eq!(out[1].text, "字");
        assert_eq!(
            space_action(&t, "zihuimianban", "自绘面板", 12, 2, true, false, false),
            SpaceAction::CommitFull
        );
        // 前缀且残部仍是闭合音节：行内冻结，不得整段提交后丢掉残部。
        assert_eq!(
            space_action(&t, "zihuimianban", "自", 2, 1, false, false, false),
            SpaceAction::FreezeSpan { consumed_end: 2 }
        );
    }

    /// REQ-4：截断真词阶梯不得被高频首字按 weight 插队。
    /// `jiangsusheng`：将(weight高) 不得压到 江苏 之前。
    #[test]
    fn rerank_preserving_coverage_keeps_ladder_words_above_first_chars() {
        use crate::foundation::candidate::{Candidate, CandidateSource};
        let cands = vec![
            Candidate::new("江苏省", -0.7, CandidateSource::Viterbi, 3)
                .with_word_count(1)
                .with_consumed_end(12)
                .with_multi_char_word(true),
            // 故意打乱：高频首字在前、真词阶梯在后（模拟 fuse_memory 后）
            Candidate::new("将", 0.22, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(false),
            Candidate::new("江", -0.08, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(5)
                .with_multi_char_word(false),
            Candidate::new("江苏", -0.37, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(7)
                .with_multi_char_word(true),
            Candidate::new("降速", -0.59, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(7)
                .with_multi_char_word(true),
        ];
        let out = rerank_preserving_coverage(cands, 12);
        let texts: Vec<&str> = out.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts[0], "江苏省", "槽 0 全长: {texts:?}");
        let jiangsu = texts.iter().position(|t| *t == "江苏").expect("有江苏");
        let jiang = texts.iter().position(|t| *t == "江").expect("有江");
        let jiang_jiang = texts.iter().position(|t| *t == "将").expect("有将");
        assert!(
            jiangsu < jiang && jiangsu < jiang_jiang,
            "真词「江苏」必须位于首字档之前: {texts:?}"
        );
        let jiangsu_su = texts.iter().position(|t| *t == "降速").expect("有降速");
        assert!(
            jiangsu_su < jiang,
            "真词阶梯「降速」必须位于首字档之前: {texts:?}"
        );
    }

    #[test]
    fn case_auth_001_runtime_maps_space_not_candidate_intrinsic() {
        let t = build_syllable_trie();
        let act = space_action(&t, "ceshiy", "测试", 5, 1, true, false, false);
        assert!(matches!(act, SpaceAction::CommitClause { .. }));
        assert_eq!(
            commit_authorization_from_space(act),
            CommitAuthorization::Clause
        );
        assert_eq!(
            decision_action_from_space(act),
            DecisionAction::CommitClause
        );
        assert_eq!(learning_effect_from_space(act), LearningEffect::AppendDraft);
    }

    #[test]
    fn case_proj_unique_whole_beats_prefix_flags() {
        let t = build_syllable_trie();
        // When whole eligible, projection_mode chooses FullPhrase even if
        // prefix_residue flag is also conceptually true — unique winner.
        assert_eq!(
            projection_mode(&t, "nihaoku", false, true, true),
            ProjectionMode::FullPhrase
        );
    }

    #[test]
    fn case_verbatim_not_when_abbrev_or_closed() {
        let t = build_syllable_trie();
        assert_ne!(
            projection_mode(&t, "wm", true, false, false),
            ProjectionMode::RawPassThrough
        );
        assert_ne!(
            projection_mode(&t, "nihao", false, false, false),
            ProjectionMode::RawPassThrough
        );
    }

    /// CASE-RAW-001 policy shape (paired with conformance_runner + reducer Host).
    #[test]
    fn case_raw_001_y_verbatim_auth() {
        let t = build_syllable_trie();
        assert_eq!(
            projection_mode(&t, "y", false, false, false),
            ProjectionMode::RawPassThrough
        );
        let act = space_action(&t, "y", "y", 1, 0, false, false, false);
        assert_eq!(act, SpaceAction::CommitRawAscii);
        assert_eq!(
            commit_authorization_from_space(act),
            CommitAuthorization::Verbatim
        );
        assert_eq!(
            decision_action_from_space(act),
            DecisionAction::VerbatimCommit
        );
        assert_eq!(learning_effect_from_space(act), LearningEffect::Finalize);
    }

    #[test]
    fn case_selection_normalize_1based() {
        assert_eq!(selection_activate_1based(1, 5), Some(1));
        assert_eq!(selection_activate_1based(0, 5), None);
        assert_eq!(selection_activate_1based(6, 5), None);
    }

    #[test]
    fn case_int_punct_002_host_order() {
        assert_eq!(
            host_order_clause_then_punct("测试", ","),
            vec!["测试".to_string(), ",".to_string()]
        );
    }

    #[test]
    fn case_det_001_space_action_deterministic() {
        let t = build_syllable_trie();
        let a = space_action(&t, "nihao", "你好", 5, 1, true, false, false);
        let b = space_action(&t, "nihao", "你好", 5, 1, true, false, false);
        assert_eq!(a, b);
        assert_eq!(
            commit_authorization_from_space(a),
            commit_authorization_from_space(b)
        );
    }

    #[test]
    fn case_stale_lattice_001_rejects_projection_and_auth() {
        let t = build_syllable_trie();
        let stale = LatticeSnapshot::bound(1);
        let fresh = LatticeSnapshot::bound(3);
        assert!(matches!(
            admit_lattice(stale, 3),
            Err(StaleLattice {
                lattice_revision: 1,
                composition_revision: 3
            })
        ));
        assert!(admit_lattice(fresh, 3).is_ok());
        assert!(admit_lattice(LatticeSnapshot::bound(4), 3).is_ok());

        assert_eq!(
            projection_mode_admitted(stale, 3, &t, "nihao", false, true, false),
            None,
            "stale lattice MUST NOT produce ProjectionDecision"
        );
        assert_eq!(
            projection_mode_admitted(fresh, 3, &t, "nihao", false, true, false),
            Some(ProjectionMode::FullPhrase)
        );

        let act = space_action(&t, "nihao", "你好", 5, 1, true, false, false);
        assert_eq!(commit_authorization_admitted(stale, 3, act), None);
        assert_eq!(
            commit_authorization_admitted(fresh, 3, act),
            Some(CommitAuthorization::Final)
        );
    }

    #[test]
    fn case_cap_001_editing_unsupported_cursor_and_range() {
        let unknown = CompositionEditingCaps::default();
        let unsupported = CompositionEditingCaps::unsupported();
        let supported = CompositionEditingCaps::supported();

        assert_eq!(
            cursor_move_disposition(unknown, CursorMoveConfig::ConsumeNoOp),
            CursorMoveDisposition::NoOpConsumed
        );
        assert_eq!(
            cursor_move_disposition(unsupported, CursorMoveConfig::PassThrough),
            CursorMoveDisposition::PassThrough
        );
        assert_eq!(
            cursor_move_disposition(supported, CursorMoveConfig::ConsumeNoOp),
            CursorMoveDisposition::Relocate
        );

        assert_eq!(
            admit_range_replace(unsupported, false, false),
            Err(RangeReplaceDenied::EditingUnsupported)
        );
        assert_eq!(
            admit_range_replace(
                CompositionEditingCaps {
                    composition_editing: CapSupport::Supported,
                    composition_cursor: CapSupport::Supported,
                    range_replacement: CapSupport::Unknown,
                },
                false,
                false
            ),
            Err(RangeReplaceDenied::RangeReplacementUnsupported)
        );
        assert_eq!(
            admit_range_replace(supported, true, false),
            Err(RangeReplaceDenied::TouchesFrozenSpan)
        );
        assert_eq!(
            admit_range_replace(supported, false, true),
            Err(RangeReplaceDenied::TouchesCommittedClause)
        );
        assert!(admit_range_replace(supported, false, false).is_ok());
    }

    #[test]
    fn case_int_focus_001_learning_revoke() {
        assert_eq!(learning_effect_on_focus_out(), LearningEffect::Revoke);
    }

    #[test]
    fn case_int_esc_ime_modeswitch_learning_revoke() {
        use super::InterruptRevokeKind;
        for kind in [
            InterruptRevokeKind::Esc,
            InterruptRevokeKind::Clear,
            InterruptRevokeKind::FocusOut,
            InterruptRevokeKind::ImeDisable,
            InterruptRevokeKind::ModeSwitchAway,
        ] {
            assert_eq!(
                learning_effect_on_interrupt(kind),
                LearningEffect::Revoke,
                "{kind:?} must Learn Revoke"
            );
        }
    }

    // R1-B parity: the pre-extraction tuple key, kept test-local as the oracle.
    fn legacy_order_key(
        c: &Candidate,
        raw_len: usize,
        beam_top: f64,
        beam_has_truncated: bool,
    ) -> (u8, u8, u8, u8, usize) {
        let end = if c.consumed_end == 0 {
            raw_len
        } else {
            c.consumed_end.min(raw_len)
        };
        let trunc = is_truncated_prefix(end, raw_len, &c.text);
        let han = c.text.chars().count();
        let trunc_tier: u8 = if !trunc {
            0
        } else if han >= 2 {
            0
        } else {
            1
        };
        let syl = if c.consumed_syllable_count > 0 {
            c.consumed_syllable_count
        } else {
            han
        };
        let syl_rank = if trunc && han >= 2 {
            usize::MAX - syl
        } else {
            0
        };
        (
            u8::from(!has_full_coverage(end, raw_len, &c.text)),
            coverage_rank_key(
                end,
                raw_len,
                &c.text,
                c.word_count,
                c.has_multi_char_word,
                c.singles_confident,
                c.weight as f64,
                beam_top,
                beam_has_truncated,
            ),
            u8::from(c.word_count != 1),
            trunc_tier,
            syl_rank,
        )
    }

    fn legacy_rerank(mut candidates: Vec<Candidate>, raw_len: usize) -> Vec<Candidate> {
        if candidates.len() <= 1 || raw_len == 0 {
            return candidates;
        }
        let end_of = |c: &Candidate| -> usize {
            if c.consumed_end == 0 {
                raw_len
            } else {
                c.consumed_end.min(raw_len)
            }
        };
        let beam_top = candidates
            .iter()
            .map(|c| c.weight as f64)
            .fold(f64::NEG_INFINITY, f64::max);
        let beam_has_truncated = candidates
            .iter()
            .any(|c| is_truncated_prefix(end_of(c), raw_len, &c.text));
        let mut indexed: Vec<(usize, Candidate)> = candidates.drain(..).enumerate().collect();
        let key = |c: &Candidate| legacy_order_key(c, raw_len, beam_top, beam_has_truncated);
        indexed.sort_by(|a, b| {
            key(&a.1)
                .cmp(&key(&b.1))
                .then_with(|| {
                    b.1.weight
                        .partial_cmp(&a.1.weight)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.0.cmp(&b.0))
        });
        promote_exact_anchor_per_tier(
            &mut indexed,
            |(_, c)| key(c),
            |(_, c)| c.match_quality == MatchQuality::Exact,
        );
        indexed.into_iter().map(|(_, c)| c).collect()
    }

    #[test]
    fn candidate_order_key_parity() {
        use crate::foundation::candidate::{Candidate, CandidateSource, MatchQuality};

        let raw_len = 12;
        let candidates = vec![
            Candidate::new("江苏省昆山市", 1.2, CandidateSource::Viterbi, 6)
                .with_word_count(2)
                .with_consumed_end(12)
                .with_multi_char_word(true),
            Candidate::new("江苏省", 2.0, CandidateSource::Viterbi, 3)
                .with_word_count(1)
                .with_consumed_end(9)
                .with_multi_char_word(true),
            Candidate::new("江苏", 3.0, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(6)
                .with_multi_char_word(true)
                .with_match_quality(MatchQuality::Fuzzy),
            Candidate::new("江", 9.0, CandidateSource::Viterbi, 1)
                .with_word_count(1)
                .with_consumed_end(3)
                .with_multi_char_word(false),
            Candidate::new("讲", 8.0, CandidateSource::Viterbi, 1)
                .with_word_count(0)
                .with_consumed_end(3)
                .with_match_quality(MatchQuality::Fuzzy),
            Candidate::new("江苏省昆山石", 0.5, CandidateSource::Viterbi, 6)
                .with_word_count(2)
                .with_consumed_end(12)
                .with_multi_char_word(true)
                .with_match_quality(MatchQuality::Fuzzy),
            Candidate::new("降速", 4.0, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(6)
                .with_multi_char_word(true)
                .with_match_quality(MatchQuality::Exact),
            Candidate::new("江苏", 3.0, CandidateSource::Viterbi, 2)
                .with_word_count(1)
                .with_consumed_end(6)
                .with_multi_char_word(true),
        ];

        let ctx = CandidateRankContext::from_candidates(&candidates, raw_len);
        for candidate in &candidates {
            let key = CandidateOrderKey::from_candidate(candidate, &ctx);
            let legacy = legacy_order_key(candidate, raw_len, ctx.beam_top, ctx.beam_has_truncated);
            assert_eq!(key.as_tuple(), legacy, "key parity for {}", candidate.text);
        }

        let got = rerank_preserving_coverage(candidates.clone(), raw_len);
        let want = legacy_rerank(candidates, raw_len);
        assert_eq!(got, want, "eager sort + exact-anchor parity");
    }
}
