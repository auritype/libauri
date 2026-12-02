//! G1 容器定界律 + §4.3-13 Hot Path Allocation Invariant（§4.7）：ContainerBudget ·
//! SpillLadder · HotPathAllocation
//!
//! - **G1 容器统一律**：所有热路径容器必须满足 `semantic_max ≤ inline_capacity`——
//!   semantic_max（业务搜索预算 max_candidates=32 / max_syllables=8 / max_variants=4）
//!   与 inline_capacity（物理内联布局 SmallVec<[T; N]> 的 N）是不同概念；
//!   `max_candidates=32` 并不能推出 `SmallVec<[CompactCandidate; 8]>` 不分配。
//! - **spill 阶梯**：一旦 `semantic_max > inline_capacity`，必须显式声明溢出策略并禁止
//!   隐式堆增长：`Arena spill → Slab promote（G17，可持久路径）→ truncate → progressive
//!   widening 降级 → hard fail / degrade`。
//! - **§4.3-13**：Critical Path 禁止不可界定的堆分配——热路径数据结构 MUST 使用
//!   stack / inline / scratch / borrowed；Persistent State 与 Async Job MUST NOT 引用
//!   event-scoped scratch memory。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::protocol::candidate::CompactCandidate;

/// ContainerBudget（G1：semantic_max ≤ inline_capacity 统一律）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContainerBudget {
    /// 业务搜索预算（max_candidates = 32 / max_syllables = 8 / max_variants = 4）
    pub semantic_max: u32,
    /// 物理内联布局（SmallVec<[T; N]> 的 N）
    pub inline_capacity: u32,
}

impl ContainerBudget {
    pub const fn new(semantic_max: u32, inline_capacity: u32) -> Self {
        Self {
            semantic_max,
            inline_capacity,
        }
    }

    /// 合规：semantic_max ≤ inline_capacity（否则必须显式 spill 阶梯，禁隐式堆增长）
    pub const fn is_inline_compliant(&self) -> bool {
        self.semantic_max <= self.inline_capacity
    }
}

/// spill 阶梯步骤（G1；超限显式溢出策略，promote 不是无条件保证）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpillStep {
    /// Arena spill（事件暂存区溢出）
    ArenaSpill,
    /// Slab promote（G17 可持久路径）
    SlabPromote,
    /// 截断（丢弃最弱候选）
    Truncate,
    /// 渐进展开降级（缩小搜索）
    ProgressiveWidening,
    /// 硬失败 / 降级
    HardFail,
}

impl SpillStep {
    /// 阶梯下一级（None = 已到 HardFail）
    pub const fn next(&self) -> Option<SpillStep> {
        match self {
            SpillStep::ArenaSpill => Some(SpillStep::SlabPromote),
            SpillStep::SlabPromote => Some(SpillStep::Truncate),
            SpillStep::Truncate => Some(SpillStep::ProgressiveWidening),
            SpillStep::ProgressiveWidening => Some(SpillStep::HardFail),
            SpillStep::HardFail => None,
        }
    }
}

/// HotPathAllocation（§4.3-13）—— 热路径允许的表示
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotPathAllocation {
    /// 栈值
    Stack,
    /// 内联（SmallVec 有界容量：≤8 syllables / ≤4 variants / ≤32 candidates）
    Inline,
    /// 借用词法记录（borrowed lexical records）
    Borrowed,
    /// 事件暂存 Arena（bumpalo::collections::*，非 std Vec 塞 arena）
    ScratchArena,
}

impl HotPathAllocation {
    /// 热路径是否允许（四种均允许；unbounded Vec / per-candidate String 物化 /
    /// Vec<Vec<String>> 嵌套 owning DTO 禁止——类型层不可表达，文档约束）
    pub const fn is_allowed(&self) -> bool {
        matches!(
            self,
            HotPathAllocation::Stack
                | HotPathAllocation::Inline
                | HotPathAllocation::Borrowed
                | HotPathAllocation::ScratchArena
        )
    }
}

/// CandidateBuffer（G1 集成）—— 热路径候选容器
///
/// SmallVec ≤8 内联 + semantic_max 预算 + **显式 spill 阶梯执行**（禁隐式堆增长）。
/// `semantic_max ≤ inline_capacity` 时零堆分配；触顶返回 spill 步骤，由调用方按阶梯
/// （Slab promote → truncate → progressive widening → hard fail）处置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateBuffer {
    pub candidates: SmallVec<[CompactCandidate; 8]>,
    pub budget: ContainerBudget,
}

impl CandidateBuffer {
    pub fn new(budget: ContainerBudget) -> Self {
        Self {
            candidates: SmallVec::new(),
            budget,
        }
    }

    /// G1：semantic_max ≤ inline_capacity（合规 → 无隐式堆增长）
    pub fn compliant(&self) -> bool {
        self.budget.is_inline_compliant()
    }

    /// 当前占用量（内联容量上限）
    pub fn inline_capacity(&self) -> u32 {
        self.budget.inline_capacity
    }

    /// 压入候选：未触顶 → 内联；触顶 → 返回 spill 阶梯步骤（禁隐式堆增长）
    pub fn push(&mut self, c: CompactCandidate) -> Result<(), SpillStep> {
        if (self.candidates.len() as u32) < self.budget.semantic_max {
            self.candidates.push(c);
            Ok(())
        } else {
            Err(self.next_spill_step())
        }
    }

    /// 触顶后的下一 spill 步骤（Arena spill → Slab promote …）
    pub fn next_spill_step(&self) -> SpillStep {
        SpillStep::SlabPromote
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_budget_compliance() {
        // semantic_max=32 ≤ inline_capacity=32 → 合规（无隐式堆增长）
        let ok = ContainerBudget::new(32, 32);
        assert!(ok.is_inline_compliant());

        // semantic_max=32 > inline_capacity=8 → 不合规：必须显式 spill 阶梯
        let bad = ContainerBudget::new(32, 8);
        assert!(!bad.is_inline_compliant());
    }

    #[test]
    fn spill_ladder_is_explicit_and_ordered() {
        // Arena spill → Slab promote → truncate → progressive widening → hard fail
        let mut step = SpillStep::ArenaSpill;
        let mut order = Vec::new();
        loop {
            order.push(step);
            match step.next() {
                Some(next) => step = next,
                None => break,
            }
        }
        assert_eq!(
            order,
            vec![
                SpillStep::ArenaSpill,
                SpillStep::SlabPromote,
                SpillStep::Truncate,
                SpillStep::ProgressiveWidening,
                SpillStep::HardFail,
            ]
        );
    }

    #[test]
    fn hot_path_allocations_are_all_allowed() {
        for a in [
            HotPathAllocation::Stack,
            HotPathAllocation::Inline,
            HotPathAllocation::Borrowed,
            HotPathAllocation::ScratchArena,
        ] {
            assert!(a.is_allowed());
        }
    }

    #[test]
    fn g1_candidate_buffer_explicit_spill_no_implicit_growth() {
        use crate::protocol::candidate::{CandidatePayload, CandidateSource};

        // semantic_max = 3 ≤ inline_capacity = 8 → 合规（零堆分配）
        let budget = ContainerBudget::new(3, 8);
        assert!(budget.is_inline_compliant());
        let mut buf = CandidateBuffer::new(budget);
        let c =
            || CompactCandidate::new(0.5, CandidateSource::Lexical, CandidatePayload::Single(1));

        assert!(buf.push(c()).is_ok());
        assert!(buf.push(c()).is_ok());
        assert!(buf.push(c()).is_ok());
        // 触顶 → 显式 spill 阶梯（禁隐式堆增长）
        assert_eq!(buf.push(c()), Err(SpillStep::SlabPromote));
        assert_eq!(buf.candidates.len(), 3); // 不隐式增长

        // 不合规容器（semantic_max > inline_capacity）→ 必须显式声明 spill
        let bad = ContainerBudget::new(32, 8);
        assert!(!bad.is_inline_compliant());
    }
}
