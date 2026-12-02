//! L2 受约束遍历编译器 + 编辑距离原语
//!
//! 依据：`docs/protocol/storage-protocol.md` §4（L2 编译 TraversalProgram）。
//! 本模块保留 **L2 编译器**（`compile_traversal_program` + `stage_cost`：语义决策编译期落定）
//! 与 lattice 纠错边使用的有界编辑距离 [`edit_distance_leq`]。

pub use auri_lexical::{LexicalBatch, LexicalPrefixQuery, LexicalRow};
// 音节合法性与模糊原语（F0）
pub use kernel::foundation::phonotactic::PhonotacticGuard;

/// 遍历预算（与协议 `CorrectionPolicy` 对齐；编译进 `TraversalProgram`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntersectionBudget {
    /// Levenshtein 编辑距离上界（默认 1）
    pub max_edit_distance: u8,
    /// 词法分支上界（默认 32）
    pub max_lexical_branches: u32,
    /// 页预算（默认 4）
    pub max_pages_touched: u32,
    /// 触发编辑展开的候选不足阈值
    pub min_candidates: usize,
}

impl Default for IntersectionBudget {
    fn default() -> Self {
        Self {
            max_edit_distance: 1,
            max_lexical_branches: 32,
            max_pages_touched: 4,
            min_candidates: 4,
        }
    }
}

/// Levenshtein distance of `a` and `b` if it is `<= max`, else `None` (early exit per row).
pub fn edit_distance_leq(a: &[u8], b: &[u8], max: u8) -> Option<u8> {
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > max as usize {
        return None;
    }
    let mut prev: Vec<u8> = (0..=m).map(|x| x as u8).collect();
    for i in 1..=n {
        let mut cur: Vec<u8> = vec![i as u8; m + 1];
        let mut row_min = cur[0];
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(cur[j]);
        }
        if row_min > max {
            return None;
        }
        prev = cur;
    }
    (prev[m] <= max).then_some(prev[m])
}

use kernel::protocol::query::{QueryAutomaton, TraversalConstraint, TraversalKind};
use kernel::protocol::traversal::{TraversalProgram, TraversalTransition, Q1616};

/// 阶段默认边权（Q16.16，编译进 cost_table）：
/// Exact=0；Edit=每单位 1.0 log-odds × max_edit（与 `IntersectionHit` 编辑惩罚对齐）；
/// Phonetic/Segmentation=0.5（模糊展开占位）；Abbreviation=0。
///
/// 语义注记：Edit 的 `1.0 × max_edit` 是该阶段**最坏情况编辑惩罚上界**（悲观剪枝余量），
/// 非逐命中代价——排名实际消费 `IntersectionHit::estimated_cost`（按真实 edit 距离计罚）；
/// `cost_table` / transition cost 当前仅被协议层 `ExecutionTrace` 参照解释器（G11 差分）消费，
/// 生产执行器（`intersect_program`）不按阶段代价做展开/剪枝决策。
///
/// **与 Lattice 信道双轨**：生产排序权威是 `PhoneticCostMatrix` →
/// `ScoreVector.channel_cost`；本表是遍历阶段占位权，**不**自动同步校准资产。
fn stage_cost(kind: TraversalKind, max_edit: u8) -> Q1616 {
    match kind {
        TraversalKind::ExactPrefix => Q1616::from_f64(0.0),
        TraversalKind::Edit => Q1616::from_f64(1.0 * max_edit as f64),
        TraversalKind::Phonetic => Q1616::from_f64(0.5),
        TraversalKind::Abbreviation => Q1616::from_f64(0.0),
        TraversalKind::Segmentation => Q1616::from_f64(0.5),
    }
}

/// **L2 编译器**：`QueryAutomaton + TraversalConstraint + 预算` → 不可变 `TraversalProgram`（G11/L5）
///
/// - transition_table：机械展开序（progressive widening）下每个启用的 TraversalKind 一条
///   transition（from=0 基态 → to=阶段态；symbol=符号 id；cost=阶段默认边权）；
/// - accept_mask：state 0（基态入口，不产出）+ 每阶段是否接受（= automaton.allows）；
/// - cost_table：每阶段默认边权（state 对齐索引，Q16.16 唯一标度，G11.1）；
/// - branch_budget / page_budget / deadline_us：由预算 + 入参拷入程序（L3 只读）。
/// 语义决策（允许什么错误、边权）全部在编译期落定——L3 执行器不再持有语义。
///
/// `_constraint` 现状：协议签名占位，本编译器不解释。`TraversalConstraint` 是求交循环体的
/// 单阶段结构状态（kind + 距离态 + guard，见 terminology-and-diagrams.md 规范条目），
/// 不是 kind 许可集合；“允许哪些错误”的裁决权在 `QueryAutomaton`（由 InputScheme /
/// CorrectionPolicy 生成 enabled），约束本身在执行期由 `ProgramExecParams` 落地。
pub fn compile_traversal_program(
    automaton: &QueryAutomaton,
    _constraint: &TraversalConstraint,
    budget: &IntersectionBudget,
    deadline_us: u32,
) -> TraversalProgram {
    const STAGES: [TraversalKind; 5] = [
        TraversalKind::ExactPrefix,
        TraversalKind::Phonetic,
        TraversalKind::Edit,
        TraversalKind::Abbreviation,
        TraversalKind::Segmentation,
    ];
    let mut transitions = Vec::new();
    let mut accept_mask = vec![false]; // state 0 = 基态入口（不产出）
    let mut cost_table = vec![Q1616::default()];
    for (i, kind) in STAGES.iter().copied().enumerate() {
        let state = (i + 1) as u16;
        let enabled = automaton.allows(kind);
        let cost = stage_cost(kind, budget.max_edit_distance);
        accept_mask.push(enabled);
        cost_table.push(cost);
        if enabled {
            transitions.push(TraversalTransition {
                from_state: 0,
                to_state: state,
                symbol: kind.code(),
                cost,
            });
        }
    }
    TraversalProgram::new(
        transitions,
        accept_mask,
        cost_table,
        budget.max_lexical_branches,
        budget.max_pages_touched,
        deadline_us,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn automaton_with(kinds: &[TraversalKind]) -> QueryAutomaton {
        let mut a = QueryAutomaton::default();
        a.enabled.extend_from_slice(kinds);
        a
    }

    #[test]
    fn compile_budget_and_accept_mask() {
        let a = automaton_with(&[TraversalKind::ExactPrefix, TraversalKind::Edit]);
        let b = IntersectionBudget {
            max_edit_distance: 1,
            max_lexical_branches: 16,
            ..Default::default()
        };
        let c = TraversalConstraint {
            kind: TraversalKind::Edit,
            edit_distance: 1,
            max_transpositions: 0,
            guard: Default::default(),
        };
        let p = compile_traversal_program(&a, &c, &b, 500);
        // 5 阶段 → accept_mask 6 项（state0 + 5）；Exact 与 Edit 启用
        assert_eq!(p.accept_mask.len(), 6);
        assert!(p.accept_mask[1]); // ExactPrefix
        assert!(!p.accept_mask[2]); // Phonetic 未启用
        assert!(p.accept_mask[3]); // Edit 启用
        assert_eq!(p.branch_budget, 16);
        assert_eq!(p.page_budget, b.max_pages_touched);
        assert_eq!(p.deadline_us, 500);
        // transition_table：每个启用 kind 一条（Exact + Edit = 2）
        assert_eq!(p.transition_table.len(), 2);
        assert_eq!(
            p.transition_table[0].symbol,
            TraversalKind::ExactPrefix.code()
        );
        assert_eq!(p.transition_table[1].symbol, TraversalKind::Edit.code());
    }

    #[test]
    fn compile_cost_table_maps_stages() {
        let a = automaton_with(&[TraversalKind::ExactPrefix, TraversalKind::Edit]);
        let b = IntersectionBudget {
            max_edit_distance: 2,
            ..Default::default()
        };
        let c = TraversalConstraint {
            kind: TraversalKind::Edit,
            edit_distance: 2,
            max_transpositions: 0,
            guard: Default::default(),
        };
        let p = compile_traversal_program(&a, &c, &b, 0);
        // cost_table[0] = 基态默认；[1] Exact=0；[3] Edit = 1.0*2 = 2.0 log-odds
        assert_eq!(p.cost_table[1], Q1616::from_f64(0.0));
        assert_eq!(p.cost_table[3], Q1616::from_f64(2.0));
    }

    #[test]
    fn compile_full_pinyin_accepts_abbreviation() {
        let a = QueryAutomaton::for_input_scheme(kernel::protocol::mode::InputScheme::FullPinyin);
        let b = IntersectionBudget::default();
        let p = compile_traversal_program(&a, &TraversalConstraint::exact(), &b, 0);
        assert!(p.accept_mask[1]); // ExactPrefix
        assert!(p.accept_mask[4]); // Abbreviation（STAGES 序：Exact, Phonetic, Edit, Abbreviation, Segmentation）
        assert!(!p.accept_mask[3]); // Edit 未启用
    }

    #[test]
    fn edit_distance_leq_bounds() {
        assert_eq!(edit_distance_leq(b"zhong", b"zhong", 1), Some(0));
        assert_eq!(edit_distance_leq(b"zhong", b"zong", 1), Some(1));
        assert_eq!(edit_distance_leq(b"zhong", b"zang", 1), None);
        assert_eq!(edit_distance_leq(b"ab", b"abcd", 1), None);
    }

    #[test]
    fn traversal_kind_codec_roundtrip() {
        for k in [
            TraversalKind::ExactPrefix,
            TraversalKind::Phonetic,
            TraversalKind::Edit,
            TraversalKind::Abbreviation,
            TraversalKind::Segmentation,
        ] {
            assert_eq!(TraversalKind::from_code(k.code()), k);
        }
        // 未知码兜底 Segmentation
        assert_eq!(TraversalKind::from_code(99), TraversalKind::Segmentation);
    }
}
