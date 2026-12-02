//! 平台与宿主适配层 —— 隔离平台特定回调与命令派发。
//!
//! 规则（P0-3）：
//! 1. 负责宿主回调（H / Q）与观察（E）的转换与派发。
//! 2. 不参与任何输入法业务决策。

pub mod callbacks;
pub mod host;

pub use callbacks::HostState;
pub use host::*;
