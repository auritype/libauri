//! F0 Foundation —— 纯语言 / 交互原语（2026-08-18 自 `crates/common` 收编进 kernel）
//!
//! 新架构（`repository-layout.md`）不再保留独立 `crates/common`（F0 crate）；
//! 纯原语并入 L1 `kernel` 的 `foundation/` 子模块。内部单向分层保持
//! `foundation ↓ protocol ↓ state ↓ runtime`（A11：foundation 不得依赖
//! protocol/state/runtime，后者可消费 foundation 纯原语）。
//!
//! 纪律：本模块为纯原语（F0），不依赖任何 Plane / L2 / L3 crate；仅依赖
//! serde / tracing / unicode-normalization。
//! Input scheme lives in `protocol::mode`, not a foundation pinyin enum.

pub mod candidate;
pub mod canonical_pinyin;
pub mod decode_policy;
pub mod fuzzy;
pub mod phonotactic;
pub mod privacy;
pub mod reading;
pub mod syllables;
pub mod sync_filter_policy;
pub mod token;
pub mod trace;
