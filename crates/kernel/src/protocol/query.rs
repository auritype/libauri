//! Stage A 查询协议（§6.1 / §6.7 / §4.2）：PinyinQuery · CorrectionPolicy ·
//! CorrectionHypothesis · TraversalConstraint · QueryAutomaton
//!
//! 纪律：
//! - `Vec<Vec<String>>` **禁止进入热路径协议**：`zg` 的多假设在符号空间
//!   （SyllableId / FuzzyClass / PhoneticId）展开，由 Query Automaton 消费。
//! - 纠错是**生成候选路径，不是覆盖用户输入**（`"shagn" → shang cost=1` 是 Lattice 附加边）。
//! - 业务层（Correction Engine）决定「允许什么错误」（QueryAutomaton + CorrectionPolicy）；
//!   Storage/L2 不内含自动机执行器；L3 只执行编译后的 TraversalProgram（铁律 1 边界）。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::protocol::mode::InputScheme;

/// 音节符号空间（§6.1：SyllableId / FuzzyClass / PhoneticId）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SyllableAtom {
    /// 精确音节（SYLLABLES 表内合法音节，SyllableId）
    SyllableId(u16),
    /// 模糊音类（z/zh · c/ch · s/sh · n/l · an/ang …）
    FuzzyClass(u8),
    /// 音位（Phonetic）类
    PhoneticId(u8),
}

/// PinyinQuery（§6.1：借用 + SmallVec，非 owning DTO）
///
/// 第十论：raw 为借用（来自 RawInputBuffer），syllables 在符号空间展开；
/// 简拼（`zg`）不是「另一种 Normalizer」，而是多假设查询，进入 Lattice 由 LM 裁决。
/// 本类型为单键 scratch（借用生命周期，不持久化、不 serde）。
#[derive(Debug, Clone, PartialEq)]
pub struct PinyinQuery<'a> {
    /// borrowed（来自 RawInputBuffer）
    pub raw: &'a [u8],
    /// 符号空间：SyllableId / FuzzyClass / PhoneticId（≤8 内联）
    pub syllables: SmallVec<[SyllableAtom; 8]>,
    /// 解释语义（FullPinyin / Abbreviation / Shuangpin）
    pub scheme: InputScheme,
    /// 输入置信度
    pub confidence: f32,
    /// 歧义度（多假设不确定性的量化）
    pub ambiguity: f32,
}

impl<'a> PinyinQuery<'a> {
    pub fn new(raw: &'a [u8], scheme: InputScheme) -> Self {
        Self {
            raw,
            syllables: SmallVec::new(),
            scheme,
            confidence: 1.0,
            ambiguity: 0.0,
        }
    }

    /// 是否为空查询（无音节、无原始输入）
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty() && self.syllables.is_empty()
    }
}

/// 纠错类型（音系模糊 ≠ 拼写纠错，必须拆开；§6.1）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CorrectionKind {
    /// 音系模糊（z/zh · n/l · an/ang …，FuzzyMatcher 上收）
    PhoneticFuzzy,
    /// 拼写纠错（insertion · deletion · substitution · transposition，Levenshtein）
    TypoCorrection,
    /// 切分边界恢复（SegmentationRecovery）
    SegmentationRecovery,
    /// 显式置换 transition（N3：Bounded Transposition，max_transpositions ≤ 1）
    Transposition,
}

/// CorrectionHypothesis（§6.1）—— 生成候选路径，不是覆盖用户输入；
/// 进入 Lattice 作为附加边（带 cost），与 N-gram + Memory 联合裁决。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectionHypothesis {
    pub kind: CorrectionKind,
    /// 编辑代价（Levenshtein d；cost_edit 组成之一）
    pub edit_cost: u8,
    /// 被纠错的源片段跨度 [start, end)
    pub source_span: (usize, usize),
    /// 目标音节序列（符号空间，≤4 内联）
    pub target: SmallVec<[SyllableAtom; 4]>,
}

impl CorrectionHypothesis {
    pub fn new(
        kind: CorrectionKind,
        edit_cost: u8,
        source_span: (usize, usize),
        target: SmallVec<[SyllableAtom; 4]>,
    ) -> Self {
        Self {
            kind,
            edit_cost,
            source_span,
            target,
        }
    }
}

/// 求交循环的结构约束类型（§4.2 J4：L2 侧）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TraversalKind {
    /// 精确前缀（Exact Prefix）
    ExactPrefix,
    /// 音系模糊
    Phonetic,
    /// 拼写编辑（Levenshtein）
    Edit,
    /// 简拼（Abbreviation）
    Abbreviation,
    /// 切分搜索（Segmentation）
    Segmentation,
}

impl TraversalKind {
    /// 符号空间 id（编译产物编码；L3 不解释语义，仅按序机械执行）—— SG-04 下沉自
    /// `crates/decoder/constrained_traversal.rs`（kind_code，2026-08-17）
    pub fn code(self) -> u16 {
        match self {
            TraversalKind::ExactPrefix => 0,
            TraversalKind::Phonetic => 1,
            TraversalKind::Edit => 2,
            TraversalKind::Abbreviation => 3,
            TraversalKind::Segmentation => 4,
        }
    }

    /// 符号空间 id → TraversalKind（未知码按 Segmentation 兜底；L3 只读不解释）
    pub fn from_code(code: u16) -> TraversalKind {
        match code {
            0 => TraversalKind::ExactPrefix,
            1 => TraversalKind::Phonetic,
            2 => TraversalKind::Edit,
            3 => TraversalKind::Abbreviation,
            _ => TraversalKind::Segmentation,
        }
    }
}

/// TraversalConstraint（§4.2 / §6.7）—— 求交循环的结构约束（业务层决定允许什么错误）；
/// 携带 automaton state + distance state，驱动 L3 Cursor 求交。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraversalConstraint {
    pub kind: TraversalKind,
    /// 编辑距离状态（Edit / Transposition 用）
    pub edit_distance: u8,
    /// 置换预算（N3：max_transpositions ≤ 1，独立计数）
    pub max_transpositions: u8,
    /// 音节合法性与模糊类 guard（SyllableId / FuzzyClass 掩码语义；L2 持有音节模型）
    pub guard: SmallVec<[SyllableAtom; 4]>,
}

impl TraversalConstraint {
    pub fn exact() -> Self {
        Self {
            kind: TraversalKind::ExactPrefix,
            edit_distance: 0,
            max_transpositions: 0,
            guard: SmallVec::new(),
        }
    }

    /// 该约束是否仍处于编辑预算内（触顶 → 停止展开并降级）
    pub fn within_budget(&self, max_edit_distance: u8) -> bool {
        self.edit_distance <= max_edit_distance
    }
}

/// CorrectionPolicy（§6.7）—— 写入 QueryPlan，不物化 hypothesis 字符串；
/// 任何预算项触顶 → 停止展开并降级（预算内找「足够好」而非完整搜索）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectionPolicy {
    pub phonetic_fuzzy: bool,
    pub typo_correction: bool,
    /// Levenshtein 编辑距离上界（默认 1）
    pub max_edit_distance: u8,
    /// 置换预算上界（默认 1）
    pub max_transpositions: u8,
    pub max_fuzzy_variants: u8,
    pub max_automaton_states: u32,
    /// 默认 32
    pub max_lexical_branches: u32,
    pub max_pages_touched: u32,
    pub max_candidates: u32,
    /// 默认 300µs（Lexical hard budget）
    pub deadline_us: u32,
}

impl Default for CorrectionPolicy {
    fn default() -> Self {
        Self {
            phonetic_fuzzy: false,
            typo_correction: false,
            max_edit_distance: 1,
            max_transpositions: 1,
            max_fuzzy_variants: 0,
            max_automaton_states: 0,
            max_lexical_branches: 32,
            max_pages_touched: 0,
            max_candidates: 0,
            deadline_us: 300,
        }
    }
}

/// Weighted Query Automaton（§6.7，第十五论 L3：Boolean → Budgeted Weighted）
///
/// transition('h', cost=1.71) 而非 accept/reject——连续概率只作为 Edit transition 的
/// **边权**进入 cost_edit = w_obs·(−log P) + w_lev·d + w_phon·phonetic_cost，自动机拓扑
/// 仍为 Levenshtein d ≤ 2（防状态爆炸铁律：max_automaton_states 上界不变）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryAutomaton {
    /// 启用的 transition 类型（由 CorrectionPolicy + InputScheme 编译；≤5）
    pub enabled: SmallVec<[TraversalKind; 5]>,
    /// Levenshtein 编辑距离拓扑上界（d ≤ 2）
    pub max_edit_distance: u8,
    /// 置换预算（N3：max_transpositions ≤ 1）
    pub max_transpositions: u8,
    /// 音节合法性 guard（Phonotactic Guard M2：Pinyin Syllable DFA/Trie 掩码内嵌，
    /// 不是绕过 QueryAutomaton 的独立 Filter 模块）
    pub syllable_legality_guard: bool,
    /// 活跃状态数上界（防状态爆炸铁律）
    pub max_automaton_states: u32,
}

impl Default for QueryAutomaton {
    fn default() -> Self {
        Self {
            enabled: SmallVec::from_slice(&[TraversalKind::ExactPrefix]),
            max_edit_distance: 2,
            max_transpositions: 1,
            syllable_legality_guard: true,
            max_automaton_states: 0,
        }
    }
}

impl QueryAutomaton {
    /// 按输入方案编译启用的 transition：全拼/简拼方案打开 Abbreviation 假设；
    /// 双拼只走 ExactPrefix（Stage A 已归一为全拼流，不再把原键当声母）。
    ///
    /// Abbreviation 不是另一种 Normalizer，也不由用户开关门控——FullPinyin 默认启用。
    pub fn for_input_scheme(scheme: InputScheme) -> Self {
        let mut a = Self::default();
        match scheme {
            InputScheme::Shuangpin => {}
            InputScheme::FullPinyin | InputScheme::Abbreviation => {
                if !a.enabled.contains(&TraversalKind::Abbreviation) {
                    a.enabled.push(TraversalKind::Abbreviation);
                }
            }
            InputScheme::Table(_) => {}
        }
        a
    }

    /// 是否允许向某类 transition 展开（progressive widening 顺序由展开循环负责）
    pub fn allows(&self, kind: TraversalKind) -> bool {
        self.enabled.contains(&kind)
    }

    /// 状态数上界内是否仍可展开（预算触顶 → 停止展开并降级）
    pub fn can_grow(&self, active_states: usize) -> bool {
        (active_states as u32) < self.max_automaton_states
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syl(id: u16) -> SyllableAtom {
        SyllableAtom::SyllableId(id)
    }

    #[test]
    fn pinyin_query_is_borrowed_scratch() {
        let raw = b"zg";
        let mut q = PinyinQuery::new(raw, InputScheme::Abbreviation);
        q.syllables.push(SyllableAtom::FuzzyClass(0));
        q.syllables.push(SyllableAtom::FuzzyClass(1));
        q.ambiguity = 0.7;

        assert_eq!(q.raw, b"zg");
        assert_eq!(q.scheme, InputScheme::Abbreviation);
        assert_eq!(q.syllables.len(), 2);
        assert!(!q.is_empty());
        assert!(PinyinQuery::new(b"", InputScheme::FullPinyin).is_empty());
    }

    #[test]
    fn correction_policy_defaults_match_section_6_7() {
        let p = CorrectionPolicy::default();
        assert_eq!(p.max_edit_distance, 1);
        assert_eq!(p.max_transpositions, 1); // N3
        assert_eq!(p.max_lexical_branches, 32);
        assert_eq!(p.deadline_us, 300); // Lexical hard budget
    }

    #[test]
    fn correction_hypothesis_is_edge_not_override() {
        // "shagn" → shang cost=1：纠错是生成候选路径（Lattice 附加边），不覆盖输入
        let h = CorrectionHypothesis::new(
            CorrectionKind::TypoCorrection,
            1,
            (0, 5),
            SmallVec::from_slice(&[syl(1), syl(2), syl(3), syl(4), syl(5)]),
        );
        assert_eq!(h.kind, CorrectionKind::TypoCorrection);
        assert_eq!(h.edit_cost, 1);
        assert_eq!(h.source_span, (0, 5));
        assert_eq!(h.target.len(), 5);

        let json = serde_json::to_string(&h).unwrap();
        let back: CorrectionHypothesis = serde_json::from_str(&json).unwrap();
        assert_eq!(h, back);
    }

    #[test]
    fn traversal_constraint_budget_is_explicit() {
        let exact = TraversalConstraint::exact();
        assert!(exact.within_budget(1));
        assert_eq!(exact.kind, TraversalKind::ExactPrefix);

        let mut edit = exact;
        edit.kind = TraversalKind::Edit;
        edit.edit_distance = 2;
        assert!(edit.within_budget(2));
        assert!(!edit.within_budget(1)); // d=2 超出 max_edit_distance=1 → 停止展开
    }

    #[test]
    fn query_automaton_gating_and_state_explosion_bound() {
        let mut a = QueryAutomaton::default();
        a.enabled.push(TraversalKind::Phonetic);
        a.max_automaton_states = 32;

        assert!(a.allows(TraversalKind::ExactPrefix));
        assert!(a.allows(TraversalKind::Phonetic));
        assert!(!a.allows(TraversalKind::Segmentation));
        assert!(a.can_grow(31));
        assert!(!a.can_grow(32)); // 触顶 → 停止展开并降级
    }

    #[test]
    fn query_automaton_full_pinyin_enables_abbreviation() {
        let full = QueryAutomaton::for_input_scheme(InputScheme::FullPinyin);
        assert!(full.allows(TraversalKind::ExactPrefix));
        assert!(full.allows(TraversalKind::Abbreviation));

        let abbrev = QueryAutomaton::for_input_scheme(InputScheme::Abbreviation);
        assert!(abbrev.allows(TraversalKind::Abbreviation));

        let shuangpin = QueryAutomaton::for_input_scheme(InputScheme::Shuangpin);
        assert!(shuangpin.allows(TraversalKind::ExactPrefix));
        assert!(!shuangpin.allows(TraversalKind::Abbreviation));

        // default 保持 ExactPrefix-only，避免测试/L3 求交意外展开简拼
        assert!(!QueryAutomaton::default().allows(TraversalKind::Abbreviation));
    }

    #[test]
    fn correction_policy_serde_roundtrip() {
        let p = CorrectionPolicy::default();
        let json = serde_json::to_string(&p).unwrap();
        let back: CorrectionPolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(p, back);
    }
}
