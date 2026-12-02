//! Platform Semantic ABI — v5  — Runtime 实现。
//!
//! 导出 `auri_*` 入口点（Borrow 语义；v5 对齐 Amendment 0002）。
//! 业务逻辑（处置判定、组合、候选、提交、能力降级）属于 kernel。
//!
//! 关键不变量：
//! - 每个入口点以 `catch_unwind` 包裹：任何 Rust panic 不得跨 FFI 边界。
//! - 同步帧与 FrameReady 使用独立 Arena 槽；宿主 MUST NOT 释放返回指针。
//! - OOM 契约：同步入口永不返回 NULL，致命分配失败返回静态保守错误帧
//!   （`PASSED_THROUGH` + `AURI_ERR_NO_MEMORY`）。
//! - 平台 disposition 只发射 `PASSED_THROUGH | CONSUMED`。
//!
//! ## 模块结构
//!
//! ```text
//! src/
//! ├── lib.rs               // 本文件：模块声明 + pub use
//! ├── abi/
//! │   ├── mod.rs           // C-ABI 类型定义（§1–§4）+ 布局断言（§6）
//! │   └── shim/            // 核心适配层：Session、Scheduler、FrameArena 等
//! ├── runtime.rs           // Runtime 结构体与生命周期（create/destroy）
//! ├── frame.rs             // 帧构建：错误帧、dispatch_and_frame、store_and_frame
//! ├── handlers/
//! │   ├── mod.rs           // 事件处理子模块声明
//! │   ├── session.rs       // 会话生命周期（create/destroy/activate/deactivate/reset）
//! │   ├── key.rs           // 物理按键
//! │   ├── text.rs          // 文本输入
//! │   ├── focus.rs         // 焦点
//! │   ├── candidate.rs     // 候选操作（选择/翻页/删除）
//! │   ├── context.rs       // 上下文（surrounding_text/selection/content_type）
//! │   ├── capability.rs    // 能力变更
//! │   ├── ui.rs            // UI 布局（caret/change_cause/repeat_info/available）
//! │   └── ack.rs           // ACK 终结
//! ├── ffi.rs               // 所有 extern "C" 入口点
//! ├── util.rs              // 宏、辅助函数
//! └── tests/               // 白盒测试（仅 #[cfg(test)] 编译；访问 crate 私有实现）
//!     ├── mod.rs           // 测试子模块声明
//!     ├── common.rs        // 共享设施：配置隔离、Runtime 构造
//!     ├── alignment.rs     // ABI v5 对齐 / FFI 契约测试（Amendment 0002）
//!     └── caps_overlay.rs  // Caps Lock / Latin Overlay 合同测试（Amendment 0006）
//! ```

mod abi;
pub mod adapters;
pub mod composition;
mod ffi;
mod frame;
mod handlers;
mod runtime;
pub mod session;
#[cfg(test)]
mod tests;
mod util;

pub use abi::*;
