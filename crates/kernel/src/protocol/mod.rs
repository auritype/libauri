//! Runtime Protocol — kernel-side contracts + re-export of `auri-protocol`.
//!
//! 协议与状态模型分层体系（Architecture 3.3 收敛版）：
//!
//! ```text
//!                  ┌───────────────────┐
//!                  │  Public Contracts │
//!                  │  (auri-protocol)  │
//!                  │ Snapshot / Event  │
//!                  │ Identity / Frame  │
//!                  └─────────┬─────────┘
//!                            │
//!                            ▼
//!                  ┌───────────────────┐
//!                  │   Kernel Model    │
//!                  │ (kernel::protocol │
//!                  │  & kernel::state) │
//!                  │                   │
//!                  │  Authoritative    │
//!                  │  CoreState        │
//!                  │                   │
//!                  │  Session Actor    │
//!                  │  (LiveCoreState)  │
//!                  └─────────┬─────────┘
//!                            │
//!                            ▼
//!                  ┌───────────────────┐
//!                  │    Projection     │
//!                  │ Frame / Snapshot  │
//!                  └───────────────────┘
//! ```
//!
//! - **Public Contracts (`crates/protocol`)**：纯值叶子 crate，无实现依赖；跨 crate 传递的
//!   Snapshot / Event / Identity / Frame / Config / Render DTO 等契约。
//! - **Kernel Execution Contracts (`kernel::protocol`)**：L1 运行时内部执行契约（Stage 依赖倒置 trait、
//!   Pipeline / QueryPlan、LifecycleFence、ResultStamp、SessionCandidateSlab、五子态 CoreState 协议模型）。
//! - **Authoritative State Model (`kernel::state` + `kernel::protocol::state`)**：
//!   Session Actor 串行单写的 [`crate::state::CompositionState`]（别名 [`crate::state::LiveCoreState`]）
//!   为唯一活跃状态事实源，向规范五子态 [`state::CoreState`] 单向投影；杜绝两套模型分别演进。
//!
//! Historical `G*` / `P2` labels below are trace comments only.
//!
//! **第一批（G2 / G3 / G5 / G6 / G7 生命周期与状态机基础）**：
//! - `epoch`        —— 各时间轴代次（CoreEpoch / IntentToken / CompositionRevision /
//!                      CompositionConfigEpoch / ConfigEpoch / ModelEpoch / ContextEpoch /
//!                      FocusGeneration；全部 u64 单调，禁 u16 截断，N5）
//! - `fence`        —— `LifecycleFence`（G2：六元 u64 POD，仅 Scheduler 统一捕获）
//! - `snapshot`     —— `LexicalSnapshot`（G3：三源 + tombstone 代次 pin 同代）
//! - `intent_table` —— Intent Transition Table（G6：9 事件 × 三时间轴机械转移表）
//! - `quiescent`    —— `QuiescentState`（G7：Slot 0 解锁五条件合取谓词）
//!
//! **P2（Memory Layer，§6.4 / Config 热更新，§4.4）**：
//! - `memory`        —— re-export of `auri-protocol` Memory Layer values
//!                      (`MemoryEntry` / `DenseVector` / `cosine_i8` …)；P2 后无 MemoryService
//! - `config` / `config_binding` / `config_reload` —— re-export of `auri-protocol`
//!                      engine-config values and hot-reload decisions
//! - `composition_edit` —— Caret 漫游 / Clause Commit / K2 Topology Check（§4.5 + L7 纯函数；
//!                        `editing.rs` 已落 EditDispatch）
//!
//! 设计约束：
//! - 全部为**纯值类型**：无 IO / 无异步 / 无锁 / 无全局状态；
//! - 本批**不触碰既有行为**（protocol-preserving，仅新增类型 + 单测）。

pub use auri_protocol::lexical;

pub mod async_contract;
pub mod calibration;
pub mod candidate;
pub mod capability;
pub mod certificate;
pub mod composition_edit;
pub mod config;
pub mod config_binding;
pub mod config_reload;
pub mod container;
pub mod context;
pub mod dispatch;
/// G8 文档一致性交叉断言（仅测试）
#[cfg(test)]
mod doc_consistency;
pub mod editing;
pub mod entry;
pub mod epoch;
pub mod event;
pub mod fence;
pub mod frame;
pub mod generative;
pub mod hardware;
pub mod inference;
pub mod intent_table;
pub mod memory;
pub mod mode;
pub mod neural;
pub mod pipeline;
pub mod plan;
pub mod query;
pub mod quiescent;
pub mod refinement_cache;
pub mod render_dto;
pub mod runtime;
pub mod score_fusion;
pub mod segment;
pub mod slab;
pub mod snapshot;
pub mod speculative;
pub mod speculative_kv;
pub mod stage;
pub mod stamp;
pub mod stash;
pub mod state;
pub mod table;
pub mod traversal;

pub use async_contract::*;
pub use calibration::*;
pub use candidate::*;
pub use certificate::*;
pub use composition_edit::*;
pub use config::*;
pub use config_binding::*;
pub use config_reload::*;
pub use container::*;
pub use context::*;
pub use dispatch::*;
pub use editing::*;
pub use entry::*;
pub use epoch::*;
pub use event::*;
pub use fence::*;
pub use frame::*;
pub use generative::*;
pub use hardware::*;
pub use inference::*;
pub use intent_table::*;
pub use memory::*;
pub use mode::*;
pub use pipeline::*;
pub use plan::*;
pub use query::*;
pub use quiescent::*;
pub use refinement_cache::*;
pub use render_dto::*;
pub use runtime::*;
pub use score_fusion::*;
pub use segment::*;
pub use slab::*;
pub use snapshot::*;
pub use speculative::*;
pub use speculative_kv::*;
pub use stage::*;
pub use stamp::*;
pub use stash::*;
pub use state::*;
pub use table::*;
pub use traversal::*;
