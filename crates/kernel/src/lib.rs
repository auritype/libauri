//! kernel — L1 Runtime protocol boundary and CoreState writer.
//!
//! Architecture 3.3 layering (`foundation ↓ protocol ↓ state ↓ runtime`):
//!
//! - `foundation/` — language / interaction primitives (no protocol/state/runtime)
//! - `protocol/`   — `auri-protocol` re-exports plus kernel contracts
//!                   (fence / plan / stamp / five-substate CoreState target)
//! - `state/`      — live CoreState writer (`CompositionState` + store + effects)
//! - `runtime/`    — Session Actor: ingress / FactTransition / BaseProjectionApply /
//!                   Scheduler / Reducer / admission / compensation
//!
//! L2 / L3 / plane crates may use `foundation` and `protocol` only.
//! `state` and `runtime` are crate-private unless feature `assembly` is on
//! (C-ABI Session Actor). This track does not extract `crates/state`.
//!
//! Kernel does not depend on Plane or pipeline crates. Snapshot / Event /
//! Identity / Frame types belong to `auri-protocol` and are re-exported here.
//!
//! 统一状态模型：
//! - [`crate::protocol::state::CoreState`] 为唯一权威规范状态契约（五子态：输入 · 文档 · 组合 · 候选 · 选区）。
//! - [`crate::state::CompositionState`]（别名 `LiveCoreState`）为 Session Actor 在热路径上单写的结构共享执行态，
//!   通过 `to_core_state()` 投影至规范 `CoreState`。组合子态定义为 [`crate::protocol::state::CompositionSubstate`]。

pub mod foundation;
pub mod protocol;

// 未开 assembly 时 state/runtime 只给本 crate 的测试用。C-ABI 入口在包外，
// rustc 会把公开接口报成未使用。开了 assembly 之后它们是公开接口，私有死代码仍会告警。
#[cfg(feature = "assembly")]
pub mod state;
#[cfg(not(feature = "assembly"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod state;

#[cfg(feature = "assembly")]
pub mod runtime;
#[cfg(not(feature = "assembly"))]
#[allow(dead_code, unused_imports)]
pub(crate) mod runtime;

/// INV-17 formatters (defined in `auri-protocol`; re-exported for old paths).
pub use runtime::diagnostics;
pub use runtime::release_gate;

#[cfg(test)]
mod l2_visibility;

/// V-B §2.5：foundation `normalize_pinyin` 与 protocol `canonicalize_surface_code` 对拍。
#[cfg(test)]
mod surface_code_parity {
    use auri_protocol::identity::{
        canonicalize_surface_code, SURFACE_CODE_NORMALIZATION_ID, SURFACE_CODE_TEST_VECTORS,
    };

    use crate::foundation::canonical_pinyin::normalize_pinyin;

    #[test]
    fn protocol_and_kernel_agree_on_shared_vectors() {
        assert_eq!(SURFACE_CODE_NORMALIZATION_ID, "pinyin_surface_v1");
        for &(raw, expect) in SURFACE_CODE_TEST_VECTORS {
            assert_eq!(
                normalize_pinyin(raw),
                expect,
                "kernel normalize_pinyin drift on {raw:?}"
            );
            assert_eq!(
                canonicalize_surface_code(raw),
                expect,
                "protocol canonicalize_surface_code drift on {raw:?}"
            );
            assert_eq!(
                normalize_pinyin(raw),
                canonicalize_surface_code(raw),
                "kernel ≠ protocol on {raw:?}"
            );
        }
    }
}
