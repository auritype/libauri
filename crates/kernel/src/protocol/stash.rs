//! 非阻塞语义事件暂存协议（G4 + G12，§4.6 规则 9）：SemanticStashEvent · EventStash ·
//! FocusContextCache
//!
//! - **K6 铁律**：Platform 挂起派发不得阻塞 OS 消息泵 / 乱序吞键——Focus 切换信号到达时
//!   原子切换 Stashing 状态，后续按键先翻译为 **Semantic InputEvent**（InsertText /
//!   DeleteBackward / MoveCaret / Commit 等，非裸物理 KeyEvent）再 push 进本地无锁
//!   RingBuffer<SemanticInputEvent, 32>——语义化显著提高溢出后可恢复性（resync 只需对齐
//!   语义事件流）。
//! - **G4（Focus Stash Overflow）**：RingBuffer<32> 满 → `ResyncRequired = true` → Drain 时
//!   确定性 resync；非阻塞 > 完整保留（**拒绝**「绝不丢键」恢复平台线程阻塞）。
//! - **G12（分级 Drain）**：75% 水位 → Platform 侧发起优先 Drain（不等待 10ms 超时）；
//!   100% 满 → ResyncRequired，丢弃 stale buffered 序列（保持 Stashing，仅记录溢出位）；
//!   `stash_overflow_rate` 必须作为 P99 遥测指标持续观测。

use serde::{Deserialize, Serialize};

use crate::protocol::context::ContextSnapshot;
use crate::protocol::event::CoreEvent;

/// 语义暂存事件（协议语义事件；Platform Adapter 翻译后入 stash）
pub type SemanticStashEvent = CoreEvent;

/// push 结果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PushOutcome {
    /// 已缓冲
    Buffered,
    /// 环形满 → 溢出（保持 Stashing，记录溢出位 + ResyncRequired）
    Overflow,
}

/// EventStash（G4 + G12）—— 语义事件无锁环形暂存（容量 32；协议层值语义，无锁实现归
/// Platform Adapter）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventStash {
    entries: Vec<SemanticStashEvent>,
    overflow_count: u64,
    total_pushed: u64,
    resync_required: bool,
}

impl EventStash {
    /// 容量 32（G12：8 → 32 升级）
    pub const CAPACITY: usize = 32;
    /// 75% 水位（优先 Drain 阈值）
    pub const HIGH_WATERMARK: usize = 24;

    pub fn new() -> Self {
        Self {
            entries: Vec::with_capacity(Self::CAPACITY),
            overflow_count: 0,
            total_pushed: 0,
            resync_required: false,
        }
    }

    /// 语义事件入暂存（G4：满 → Overflow，非阻塞，绝不阻塞 OS 线程）
    pub fn push(&mut self, ev: SemanticStashEvent) -> PushOutcome {
        self.total_pushed += 1;
        if self.entries.len() < Self::CAPACITY {
            self.entries.push(ev);
            PushOutcome::Buffered
        } else {
            self.overflow_count += 1;
            self.resync_required = true; // 100% 满 → ResyncRequired
            PushOutcome::Overflow
        }
    }

    /// 是否达 75% 水位（Platform 侧发起优先 Drain，不等待 10ms 超时）
    pub fn is_high_watermark(&self) -> bool {
        (self.entries.len() * 100) / Self::CAPACITY >= 75
    }

    /// 是否 100% 满
    pub fn is_full(&self) -> bool {
        self.entries.len() >= Self::CAPACITY
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Drain：取走缓冲事件；返回 (事件序列, resync_required)——
    /// ResyncRequired 时由 Core 向宿主发起确定性 resync（对齐语义事件流）
    pub fn drain(&mut self) -> (Vec<SemanticStashEvent>, bool) {
        let evs = std::mem::take(&mut self.entries);
        let r = self.resync_required;
        self.resync_required = false;
        (evs, r)
    }

    /// G12：stash_overflow_rate P99 遥测指标
    pub fn overflow_rate(&self) -> f64 {
        if self.total_pushed == 0 {
            0.0
        } else {
            self.overflow_count as f64 / self.total_pushed as f64
        }
    }

    pub fn resync_required(&self) -> bool {
        self.resync_required
    }
}

impl Default for EventStash {
    fn default() -> Self {
        Self::new()
    }
}

/// FocusContextCache（G12 / L9）—— 按 application_id 预热的「上次已知 HostContext + 保守
/// Policy」注册表——FocusIn 常见情形（A→B→A 快速切换 / 大型 IDE 瞬间 CPU 冲高）命中缓存时
/// 无需 IPC，µs 级完成状态切换，Stash 存留时间坍缩 1–2 个数量级。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FocusContextCache {
    /// application_id → 上次已知 ContextSnapshot
    entries: Vec<(String, ContextSnapshot)>,
}

impl FocusContextCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, application_id: impl Into<String>, snapshot: ContextSnapshot) {
        let id = application_id.into();
        if let Some(e) = self.entries.iter_mut().find(|(k, _)| *k == id) {
            e.1 = snapshot;
        } else {
            self.entries.push((id, snapshot));
        }
    }

    pub fn get(&self, application_id: &str) -> Option<&ContextSnapshot> {
        self.entries
            .iter()
            .find(|(k, _)| k == application_id)
            .map(|(_, s)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::context::{ContextFreshness, ContextSnapshot, HostContext, TextContext};
    use crate::protocol::epoch::ContextEpoch;
    use crate::protocol::epoch::FocusGeneration;
    use crate::protocol::event::InputEvent;

    fn sem_event() -> SemanticStashEvent {
        CoreEvent::Input(InputEvent::InsertText { text: "a".into() })
    }

    #[test]
    fn g4_stash_overflow_sets_resync_required() {
        let mut stash = EventStash::new();
        for _ in 0..EventStash::CAPACITY {
            assert_eq!(stash.push(sem_event()), PushOutcome::Buffered);
        }
        // 第 33 个 → 溢出（100% 满 → ResyncRequired；非阻塞 > 完整保留）
        assert_eq!(stash.push(sem_event()), PushOutcome::Overflow);
        assert!(stash.is_full());
        assert!(stash.resync_required());
        assert_eq!(stash.overflow_rate(), 1.0 / 33.0);
    }

    #[test]
    fn g12_watermark_and_drain_resync() {
        let mut stash = EventStash::new();
        // 75% 水位（24/32）→ 优先 Drain
        for _ in 0..EventStash::HIGH_WATERMARK {
            stash.push(sem_event());
        }
        assert!(stash.is_high_watermark());

        // 溢出一词后 Drain → 返回 resync_required=true
        stash.push(sem_event()); // 25
        for _ in 25..EventStash::CAPACITY {
            stash.push(sem_event());
        }
        stash.push(sem_event()); // 溢出
        let (evs, resync) = stash.drain();
        assert_eq!(evs.len(), EventStash::CAPACITY);
        assert!(resync); // 确定性 resync（对齐语义事件流）
        assert!(!stash.resync_required()); // 已消费
        assert_eq!(stash.len(), 0);
    }

    #[test]
    fn g12_focus_context_cache_prewarm() {
        let mut cache = FocusContextCache::new();
        let snap = ContextSnapshot::new(
            ContextEpoch(1),
            FocusGeneration(3),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        cache.put("org.ide", snap.clone());
        // 命中缓存 → 无需 IPC，µs 级完成状态切换
        assert_eq!(cache.get("org.ide"), Some(&snap));
        assert!(cache.get("unknown.app").is_none());
    }
}
