//! Live CoreState (A1) — unique fact source for interaction state.
//!
//! Architecture 3.3: Scheduler is the sole writer. This directory owns the
//! implementation used by FactTransition / BaseProjectionApply / StateStore.
//!
//! 统一状态模型架构：
//! - 权威规范状态：[`crate::protocol::state::CoreState`]（五子态协议表示：
//!   输入态 · 文档上下文 · 组合子态 · 候选态 · 选择态）。
//! - 活跃状态写者：[`CompositionState`]（别名 [`LiveCoreState`]），在热路径上由
//!   Session Actor 串行推进，并通过 `to_core_state()` 投影为不可变 [`CoreState`]。
//! - 组合子态：[`crate::protocol::state::CompositionSubstate`]。
//!
//! - [`composition`] — live `CompositionState` / `LiveCoreState` (structure-shared)
//! - [`command`] — Reducer effects (`Command` / `ReduceOutput`)
//! - [`store`] — single-writer `StateStore`
//!
//! Discipline: `state/` has no `use crate::runtime`.

pub mod command;
pub mod composition;
pub mod store;

pub use command::{Command, ReduceOutput};
pub use composition::{
    slice_page, CandidateEntry, CandidateState, CompositionPhase, CompositionState, InputMode,
    LiveCoreState,
};
pub use store::StateStore;
