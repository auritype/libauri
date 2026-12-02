//! CapabilityService 契约适配（G0-Rev1 §4.7 依赖倒置；Phase C 2026-08-18）
//!
//! 包装 `CapabilityRegistry`（filter → 阶段序）+ `EmojiCatalog`（检索）+ 延迟遥测
//! （record_latency → 各能力 tracker）。Scheduler 依 `filter` 返回的阶段序调用
//! `DecodeService::decode` / `search_emoji`，并记录阶段延迟供策略排序。

use std::sync::Arc;

use kernel::protocol::capability::Constraints;
use kernel::protocol::hardware::{HardwareGateSnapshot, HardwareSensor};
use kernel::protocol::stage::{CapabilityService, CapabilityStage, EmojiHit};

use crate::emoji::{embedded_catalog, EmojiCatalog};
use crate::registry::{init_capability_registry, CapabilityRegistry};

/// CapabilityService 契约适配
pub struct CapabilityServiceAdapter {
    registry: Arc<CapabilityRegistry>,
    emoji: Arc<EmojiCatalog>,
}

impl CapabilityServiceAdapter {
    /// Test/compatibility constructor with the in-tree generated catalog.
    pub fn new() -> Self {
        Self::with_catalog(Arc::new(embedded_catalog()))
    }

    /// Production constructor: all sessions share one process-level catalog.
    pub fn with_catalog(emoji: Arc<EmojiCatalog>) -> Self {
        Self {
            registry: init_capability_registry(),
            emoji,
        }
    }

    pub fn catalog(&self) -> &Arc<EmojiCatalog> {
        &self.emoji
    }
}

impl Default for CapabilityServiceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityService for CapabilityServiceAdapter {
    fn filter(&self, constraints: &Constraints) -> Vec<CapabilityStage> {
        self.registry
            .filter(constraints)
            .into_iter()
            .map(|m| CapabilityStage {
                id: m.id,
                is_sync: m.is_sync,
                priority: m.priority,
            })
            .collect()
    }

    fn search_emoji(&self, query: &str) -> Vec<EmojiHit> {
        self.emoji
            .search(query)
            .into_iter()
            .map(|m| EmojiHit {
                emoji: m.emoji.to_string(),
                description: m.description.to_string(),
                score: m.score,
            })
            .collect()
    }

    fn record_latency(&self, stage_id: &str, latency_ms: u64) {
        if let Some(meta) = self.registry.find(stage_id) {
            meta.tracker.record(latency_ms.min(u16::MAX as u64) as u16);
        }
    }

    fn ai_tracker(&self) -> Option<std::sync::Arc<dyn kernel::protocol::stage::LatencySink>> {
        self.registry
            .find("AI")
            .map(|m| m.tracker.clone() as std::sync::Arc<dyn kernel::protocol::stage::LatencySink>)
    }

    fn set_hardware_sensor(&self, sensor: Option<Arc<dyn HardwareSensor>>) {
        self.registry.set_sensor(sensor);
    }

    fn hardware_snapshot(&self) -> Option<HardwareGateSnapshot> {
        Some(self.registry.hardware_snapshot())
    }
}
