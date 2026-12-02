use std::sync::Arc;

use crate::latency::LatencyTracker;
use kernel::protocol::hardware::{HardwareGateSnapshot, HardwareSensor};

/// 能力注册表 —— 系统能力自注册，Policy 引擎据此过滤
pub struct CapabilityRegistry {
    capabilities: Vec<Arc<CapabilityMeta>>,
    /// E4-A：硬件传感器（Thermal/Battery；None = 无传感器不额外限制，N6 Hard Gate 输入）
    sensor: std::sync::RwLock<Option<Arc<dyn HardwareSensor>>>,
}

/// 能力元数据
pub struct CapabilityMeta {
    /// 唯一标识
    pub id: &'static str,
    /// 动态延迟追踪器
    pub tracker: Arc<LatencyTracker>,
    /// 是否需要网络
    pub requires_network: bool,
    /// 是否需要 GPU
    pub requires_gpu: bool,
    /// 隐私级别
    pub privacy_level: PrivacyLevel,
    /// 是否为同步能力（Fast Path）
    pub is_sync: bool,
    /// 排序优先级（越小越靠前）
    pub priority: u8,
}

/// 隐私级别
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrivacyLevel {
    /// 完全本地，无网络
    Local = 0,
    /// 本地但可能读取用户数据
    LocalSensitive = 1,
    /// 可访问网络（非隐私数据）
    Network = 2,
    /// 云端处理
    Cloud = 3,
}

/// Policy 引擎输出的约束条件 —— G0.11c 收编进 `kernel/protocol/capability.rs`
/// （控制面契约类型，A11）；本 crate 保留 re-export 兼容旧路径。
pub use kernel::protocol::capability::Constraints;

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self {
            capabilities: Vec::new(),
            sensor: std::sync::RwLock::new(None),
        }
    }

    /// E4-A：注入硬件传感器（None = 无传感器；只影响 Hard Gate / 资源可用性，不影响同步管线）
    pub fn set_sensor(&self, sensor: Option<Arc<dyn HardwareSensor>>) {
        *self.sensor.write().unwrap() = sensor;
    }

    /// E4-A：硬件观察快照（无传感器 → `HardwareGateSnapshot::unknown()`）
    pub fn hardware_snapshot(&self) -> HardwareGateSnapshot {
        match self.sensor.read().unwrap().as_ref() {
            Some(s) => s.snapshot(),
            None => HardwareGateSnapshot::unknown(),
        }
    }

    /// 注册一个能力
    pub fn register(&mut self, meta: CapabilityMeta) {
        self.capabilities.push(Arc::new(meta));
    }

    /// 根据约束条件过滤 + 按 P95 延迟排序
    ///
    /// 本地同步阶段（Trie / Emoji）不得因 P95 被拿掉：一次慢解码会把
    /// P95 抬过预算，之后不再跑 Trie 就再也录不到快样本，候选词会永久消失。
    /// 延迟预算只裁异步/网络能力；同步路径用 DecodeRequest.latency_budget_us 限时。
    pub fn filter(&self, constraints: &Constraints) -> Vec<Arc<CapabilityMeta>> {
        let mut candidates: Vec<Arc<CapabilityMeta>> = self
            .capabilities
            .iter()
            .filter(|meta| {
                if meta.is_sync && !meta.requires_network {
                    return true;
                }
                meta.tracker.p95() <= constraints.max_latency_ms
            })
            .filter(|meta| {
                // 网络约束
                if !constraints.allow_network && meta.requires_network {
                    return false;
                }
                // GPU 约束
                if !constraints.allow_gpu && meta.requires_gpu {
                    return false;
                }
                // 隐私模式：仅本地
                if constraints.privacy_mode && meta.privacy_level > PrivacyLevel::Local {
                    return false;
                }
                true
            })
            .cloned()
            .collect();

        // 同步阶段按注册优先级固定（Trie 先于 Emoji）。P95 只排序异步阶段。
        // Emoji 已不进入 ROW2 候选，但仍保持同步阶段序，确保建议生成时机稳定，
        // 不会因延迟采样把 Emoji 提前到 Trie 之前。
        candidates.sort_by(|a, b| {
            b.is_sync.cmp(&a.is_sync).then_with(|| {
                if a.is_sync && b.is_sync {
                    a.priority.cmp(&b.priority)
                } else {
                    a.tracker
                        .p95()
                        .cmp(&b.tracker.p95())
                        .then_with(|| a.priority.cmp(&b.priority))
                }
            })
        });

        candidates
    }

    /// 按 ID 查找能力
    pub fn find(&self, id: &str) -> Option<Arc<CapabilityMeta>> {
        self.capabilities.iter().find(|c| c.id == id).cloned()
    }

    /// 所有已注册能力
    pub fn all(&self) -> &[Arc<CapabilityMeta>] {
        &self.capabilities
    }
}

impl Default for CapabilityRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 初始化默认能力注册表（Trie / Emoji / AI 三能力，P95 预热）
///
/// G0.11c 自 auri-scheduler/scheduler.rs 迁入（组装语义属 Capability Plane；
/// 能力过滤由 `CapabilityRegistry::filter` 执行）。
pub fn init_capability_registry() -> Arc<CapabilityRegistry> {
    let mut registry = CapabilityRegistry::new();

    let trie_tracker = Arc::new(LatencyTracker::new());
    for _ in 0..128 {
        trie_tracker.record(1);
    }

    registry.register(CapabilityMeta {
        id: "Trie",
        tracker: trie_tracker,
        requires_network: false,
        requires_gpu: false,
        privacy_level: PrivacyLevel::Local,
        is_sync: true,
        priority: 1,
    });

    let emoji_tracker = Arc::new(LatencyTracker::new());
    for _ in 0..128 {
        emoji_tracker.record(1);
    }

    registry.register(CapabilityMeta {
        id: "Emoji",
        tracker: emoji_tracker,
        requires_network: false,
        requires_gpu: false,
        privacy_level: PrivacyLevel::Local,
        is_sync: true,
        priority: 2,
    });

    let ai_tracker = Arc::new(LatencyTracker::new());
    for _ in 0..128 {
        ai_tracker.record(150);
    }

    registry.register(CapabilityMeta {
        id: "AI",
        tracker: ai_tracker,
        requires_network: false,
        requires_gpu: true,
        privacy_level: PrivacyLevel::Local,
        is_sync: false,
        priority: 10,
    });

    Arc::new(registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_meta(id: &'static str, p95: u16, is_sync: bool) -> CapabilityMeta {
        make_meta_with_priority(id, p95, is_sync, 0)
    }

    fn make_meta_with_priority(
        id: &'static str,
        p95: u16,
        is_sync: bool,
        priority: u8,
    ) -> CapabilityMeta {
        let tracker = Arc::new(LatencyTracker::new());
        for _ in 0..128 {
            tracker.record(p95);
        }
        CapabilityMeta {
            id,
            tracker,
            requires_network: false,
            requires_gpu: false,
            privacy_level: PrivacyLevel::Local,
            is_sync,
            priority,
        }
    }

    #[test]
    fn test_filter_by_latency() {
        let mut registry = CapabilityRegistry::new();
        registry.register(make_meta("fast", 5, true));
        registry.register(make_meta("slow", 200, false));

        let constraints = Constraints {
            max_latency_ms: 50,
            ..Default::default()
        };

        let filtered = registry.filter(&constraints);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "fast");
    }

    #[test]
    fn local_sync_stages_are_never_dropped_for_latency() {
        let mut registry = CapabilityRegistry::new();
        registry.register(make_meta("Trie", 200, true));
        registry.register(make_meta("AI", 200, false));

        let constraints = Constraints {
            max_latency_ms: 50,
            ..Default::default()
        };
        let filtered = registry.filter(&constraints);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "Trie");
    }

    #[test]
    fn slow_trie_stays_ahead_of_fast_emoji() {
        let mut registry = CapabilityRegistry::new();
        registry.register(make_meta_with_priority("Trie", 200, true, 1));
        registry.register(make_meta_with_priority("Emoji", 1, true, 2));

        let ids: Vec<&str> = registry
            .filter(&Constraints::default())
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["Trie", "Emoji"]);
    }

    #[test]
    fn test_sync_priority_before_async() {
        let mut registry = CapabilityRegistry::new();
        registry.register(make_meta("async_fast", 8, false));
        registry.register(make_meta("sync_medium", 10, true));

        let filtered = registry.filter(&Constraints::default());
        assert_eq!(filtered[0].id, "sync_medium");
        assert_eq!(filtered[1].id, "async_fast");
    }
}
