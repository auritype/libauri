//! Composition Root — 服务创建、Profile 绑定与会话装配引导。
//!
//! 核心架构规则（P0-3）：
//! 1. 唯一装配职责：负责内核外部实现组件的创建与组装，绝不负责会话业务状态推进。
//! 2. 单一生命周期所有权：由 [`profile_registry`] 集中统一管理个性化与远端连接资源生命周期。
//! 3. 依赖注入清晰化：内核仅依赖 trait，所有 concrete providers 由本层注入。

pub mod bootstrap;
pub mod profile_registry;
pub mod service_registry;

pub use profile_registry::*;
pub use service_registry::*;
