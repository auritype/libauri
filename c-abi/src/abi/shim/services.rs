//! 服务提供：构造真服务适配（替代 Noop 桩）。
//!
//! 架构收敛（P0-3 依赖治理）：
//! - 服务注册与构造已下沉至 [`crate::composition::service_registry`]。
//! - Profile 与个性化生命周期已下沉至 [`crate::composition::profile_registry`]。
//! - 本模块保持透明 re-export 以保证既有内部路径完全向后兼容。

pub use crate::composition::profile_registry::*;
pub use crate::composition::service_registry::*;
