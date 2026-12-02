//! shim —— c-abi 边界与 kernel 之间的适配层。
//!
//! 铁律（copilot-instructions §1）：`kernel` 保持纯净、不感知 ABI；所有
//! 「v2 ABI 类型 ↔ 旧协议类型」映射、会话表、PresentSink→帧聚合都在**本层**完成。
//!
//! 本阶段先立骨架：`frame` 聚合器 + `services` Noop 桩，打通
//! create_session → 构造 Scheduler → process_key → 读帧 的链路。

pub mod arena;
pub mod cloud_mux;
pub mod frame;
pub mod host;
pub mod keymap;
pub mod ondevice_worker;
#[cfg(all(unix, feature = "uds-ipc"))]
pub mod remote;
pub mod services;
pub mod session;
pub mod session_registry;
pub mod sync_filter;
pub mod table_surface;
