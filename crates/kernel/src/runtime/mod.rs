//! Runtime 推进者（A2：唯一状态推进者）
//!
//! Session Actor: ingress → FactTransition → BaseProjectionApply → one store.set.
//! Scheduler owns write-back. PolicyEvaluator, admission, compensation, and
//! reconciliation stay in this layer.
//!
//! Discipline: `runtime/` must not depend on input / decoder / ranking crates.

/// Sparse ABI → CoreEvent assembly (Runtime, not Wrapper).
pub mod ingress;

/// X11 / GDK keyval constants (shared by ingress, scheduler, lifecycle).
pub mod keyval;

/// Caps Lock lamp / Latin overlay classification (Amendment 0006 / INV-24).
pub mod caps_overlay;

/// Native 内的词级拉丁组合（Shift+字母不切换模式、不立刻上屏）。
pub mod latin_word;

/// Consumed-key lifecycle suppress (SEM-KEY-LIFECYCLE) — Scheduler-ephemeral.
pub mod consumed_key_lifecycle;

/// Continuation pending-composition hold (`Idle / Requesting / Ready`).
pub mod continuation;

/// Fold raw continuation model output into one terminal delta.
pub mod continuation_terminal;

/// FactTransition — first synchronous phase of one Session Actor transaction.
pub mod transaction;

/// BaseProjectionApply — second synchronous phase of one Session Actor transaction.
pub mod projection;

/// OutcomeTransition — host / presentation evidence (distinct from FactTransition).
pub mod outcome;

/// AdmissionApply — admitted async result → permitted refinement overlay only.
pub mod admission;

/// Reconciliation — bounded Host/Runtime consistency (INV-21 / F-25).
pub mod reconciliation;

/// Compensation — Host Mutation failure only (not key rollback).
pub mod compensation;

/// Pure reducer over live `CompositionState`.
pub mod reducer;

/// REQ-4 中/英记忆。纯内存，不读文件，不进 CoreConfig。
pub mod mode_memory;

/// PolicyEvaluator —— 控制面约束产出（G0.11c 收编自 auri-scheduler/policy.rs）
pub mod policy;

/// INV-17 diagnostic construction (operational counters only by default).
pub mod diagnostics;

/// G20 运行时化（E4-D）—— DispatchController（滞回状态机 + Cadence Burst 真实调度面）
pub mod dispatch_runtime;
pub use dispatch_runtime::DispatchController;

/// Scheduler —— 核心编排器（G0.11 收编自 auri-scheduler；2026-08-18 依赖倒置化：
/// 只依赖 protocol::stage 契约，具体服务由 platform/abi 注入）
pub mod scheduler;
pub use scheduler::Scheduler;

/// Session-local generation mapping (CompositionGeneration ≠ CoreEpoch)
pub mod generation;

/// ★ 无锁环形事件暂存（G4/G12，PG-G12 触发实现）——SPSC 原子索引 + 槽位移交；
/// 协议层 `EventStash`（值语义）的运行时无锁载体
pub(crate) mod event_stash;

pub mod candidate_rank;

/// P3-A explicit commit frame selectors (no scheduler wiring yet).
pub mod commit_frame;

/// P2-B3a read-only UserPreferenceEvidence resolver.
pub mod preference;

/// P4-C CommitIntent state machine (payload derivation + dispatch-once).
pub mod commit_intent;

/// P0-A shadow frame projection and old-behavior replay (not wired to production).
pub mod frame_shadow;

/// P4-A NoiseFilter decision/execution/resource gate.
pub mod noise_filter;

/// P5-C release-gate report (invariants + privacy/license).
pub mod release_gate;

/// P2：统一 LearningEvent 与 Habit/History 投影分发（ADR-0012 §6）
pub mod learning;

pub mod calibration;
