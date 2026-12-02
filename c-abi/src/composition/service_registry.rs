//! 服务注册与工厂 —— 构造内核依赖注入的各服务适配器。
//!
//! 规则（P0-3）：
//! 1. 纯工厂职责：仅负责构造实现内核 Stage 契约的服务对象，不参与状态推进与调度。
//! 2. 无状态解耦：不持有任何会话状态、缓存或全局变量。
//!
//! 各 Provider 对应关系：
//!   * `auri-decoder`      → `DecodeEngine`（词法检索 + Viterbi + Bigram）
//!   * `auri-input`        → `InputServiceAdapter`（模式机 + 双拼分段）
//!   * `auri-capabilities` → `CapabilityServiceAdapter`（阶段注册表 + Emoji + 遥测）

use std::sync::Arc;

use auri_capabilities::emoji::EmojiCatalog;
use auri_capabilities::CapabilityServiceAdapter;
use auri_decoder::DecodeEngine;
use auri_input::InputServiceAdapter;
use kernel::protocol::{CapabilityService, InputService};

/// 构造解码服务（L2+L3：词法检索 + Viterbi + 用户词典）
pub fn decode() -> Arc<DecodeEngine> {
    Arc::new(DecodeEngine::new())
}

/// 构造输入/模式服务（L2 Stage A：模式控制 + 分段）
pub fn input() -> Arc<dyn InputService> {
    Arc::new(InputServiceAdapter::new())
}

/// 构造能力服务（P Capability Plane：阶段注册表 + emoji + 延迟遥测）。
///
/// 默认使用内嵌生成目录，供测试/无配置场景；生产会话应使用
/// [`capability_with_catalog`] 注入进程级共享目录。
pub fn capability() -> Arc<dyn CapabilityService> {
    Arc::new(CapabilityServiceAdapter::new())
}

/// 用进程级共享的 Emoji 目录构造能力服务。
pub fn capability_with_catalog(emoji: Arc<EmojiCatalog>) -> Arc<dyn CapabilityService> {
    Arc::new(CapabilityServiceAdapter::with_catalog(emoji))
}
