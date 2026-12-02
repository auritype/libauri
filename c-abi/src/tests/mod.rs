//! C-ABI 白盒测试模块（仅 `cargo test` 编译，见 `lib.rs` 模块结构）。
//!
//! 测试直接访问 crate 私有模块（`abi` / `ffi` / `frame` / `abi::shim`），
//! 因此必须位于 crate 内部，而不是 `tests/` 集成测试目录。
//!
//! - `alignment`：ABI v5 对齐与 FFI 契约测试（Amendment 0002）
//! - `caps_overlay`：Caps Lock / Latin Overlay 合同测试 1–22（Amendment 0006）
//! - `host_direct`：宿主 URL/Email 临时 Direct（CONTENT_TYPE Capability 门禁）
//! - `fidelity`：词典解析链单测 + 全保真哨兵（防"缺词典静默降级假绿"）
//! - `reading_e2e`：候选读音端到端验收（整词命中带调、组合/兜底为空）
//! - `state_convergence`：状态模型与协议收敛验收（ABI ↔ Protocol ↔ CoreState ↔ Frame）

mod alignment;
mod caps_overlay;
mod common;
mod fidelity;
mod host_direct;
mod reading_e2e;
mod service_boundaries;
mod state_convergence;
mod wubi;
