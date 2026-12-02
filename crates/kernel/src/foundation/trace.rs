use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// 全链路追踪 ID —— 每次按键生成一个唯一 TraceId
/// 用于关联按键/语义事件 → 候选生成 → UI 渲染 的完整生命周期
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TraceId(pub u64);

static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);

impl TraceId {
    pub fn new() -> Self {
        Self(NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

impl Default for TraceId {
    fn default() -> Self {
        Self::new()
    }
}
