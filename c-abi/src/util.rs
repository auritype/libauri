//! 基础设施：宏、unsafe 安全保证、辅助函数。
//!
//! 本模块为 `crate` 内部提供零依赖的编译期/运行时基础设施，不感知业务逻辑。

use crate::abi::auri_output_t;

// =============================================================================
// panic 隔离：catch_unwind（§2：栈展开不得跨 FFI）
// =============================================================================

macro_rules! no_unwind {
    ($fallback:expr, $body:expr) => {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe($body)) {
            Ok(v) => v,
            Err(_) => $fallback,
        }
    };
}

// =============================================================================
// 静态错误帧 Sync 安全保证
// =============================================================================

// auri_output_t 含裸指针，Rust 默认 !Sync。下列 static 永不修改、嵌套指针恒为 null、
// 仅作「无会话可用」时的只读空错误帧被引用，手动声明 Sync 是安全的。
unsafe impl Sync for auri_output_t {}

pub(crate) use no_unwind;
