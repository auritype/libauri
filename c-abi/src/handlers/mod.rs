//! 事件处理入口 —— 所有 handler 子模块声明与 re-export。
//!
//! 每个子模块实现一类 `*_impl` 函数，由 `ffi.rs` 的 `extern "C"` 入口调用。

pub mod ack;
pub mod candidate;
pub mod capability;
pub mod context;
pub mod focus;
pub mod key;
pub mod session;
pub mod text;
pub mod ui;
