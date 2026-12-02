//! 运行时/配置快照协议（§4.2）：ConfigSnapshot · CapabilitiesSnapshot · ModelSnapshot ·
//! LatencyBudget · ResourceBudget · RuntimeSnapshot
//!
//! 三种 Snapshot 各回答一问（§4.2）：
//! - `CoreStateSnapshot`：用户现在输入到哪了？（见 protocol::state::CoreState）
//! - `ConfigSnapshot`：用户希望系统怎么工作？
//! - `RuntimeSnapshot`：系统现在具备什么能力？
//!
//! `ModelState / RuntimeState` 已从 CoreState 移出（五子态收缩）——模型加载/配置修改/
//! 能力变化不改变 CoreState（不变式 5），运行时事实归本模块的 RuntimeContext 组合。

use serde::{Deserialize, Serialize};

pub use auri_protocol::snapshots::{
    CapabilitiesSnapshot, ConfigSnapshot, EffectivePolicySnapshot, ModelSnapshot,
    ObservationModelKind, TemporalSnapshot,
};

/// LatencyBudget（§4.2 / §7）—— 双延迟预算
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyBudget {
    /// Critical Path（<2ms = 2000µs）
    pub critical_us: u32,
    /// Enhancement Path（异步，不阻塞按键）
    pub enhancement_us: u32,
}

impl Default for LatencyBudget {
    fn default() -> Self {
        Self {
            critical_us: 2000,
            enhancement_us: 5000,
        }
    }
}

/// ResourceBudget（§4.2）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    pub max_async_tasks: u8,
    pub allow_gpu: bool,
    pub allow_network: bool,
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self {
            max_async_tasks: 2,
            allow_gpu: false,
            allow_network: true,
        }
    }
}

/// RuntimeSnapshot（§4.2）—— Capabilities + Config + Model + LatencyBudget + ResourceBudget
/// 的组合观察点（会话级；RuntimeContext 组装）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    pub capabilities: CapabilitiesSnapshot,
    pub config: ConfigSnapshot,
    pub model: ModelSnapshot,
    pub latency_budget: LatencyBudget,
    pub resource_budget: ResourceBudget,
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        Self {
            capabilities: CapabilitiesSnapshot::default(),
            config: ConfigSnapshot::default(),
            model: ModelSnapshot::default(),
            latency_budget: LatencyBudget::default(),
            resource_budget: ResourceBudget::default(),
        }
    }
}

impl RuntimeSnapshot {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{CompositionConfigEpoch, ConfigEpoch, ModelEpoch};

    #[test]
    fn config_snapshot_has_domain_epochs() {
        let mut c = ConfigSnapshot::default();
        c.epoch = ConfigEpoch(5);
        c.composition_semantics_epoch = CompositionConfigEpoch(2);
        c.inference_epoch = 3;
        c.output_epoch = 4;

        assert_eq!(c.epoch, ConfigEpoch(5));
        assert_eq!(c.composition_semantics_epoch, CompositionConfigEpoch(2));
        assert_eq!(c.inference_epoch, 3);
        assert_eq!(c.output_epoch, 4);

        let json = serde_json::to_string(&c).unwrap();
        let back: ConfigSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn runtime_snapshot_composes_five_components() {
        let mut r = RuntimeSnapshot::new();
        r.capabilities.has_neural = true;
        r.capabilities.has_cloud = true;
        r.model.model_epoch = ModelEpoch(7);
        r.model.neural_version = Some("v2-int8".into());
        r.latency_budget.critical_us = 1800;

        assert!(r.capabilities.has_neural);
        assert!(r.capabilities.has_cloud);
        assert_eq!(r.model.model_epoch, ModelEpoch(7));
        assert_eq!(r.model.neural_version.as_deref(), Some("v2-int8"));
        assert_eq!(r.latency_budget.critical_us, 1800);
    }

    #[test]
    fn runtime_snapshot_serde_roundtrip() {
        let r = RuntimeSnapshot::default();
        let json = serde_json::to_string(&r).unwrap();
        let back: RuntimeSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn default_budgets_match_spec() {
        let lb = LatencyBudget::default();
        assert_eq!(lb.critical_us, 2000); // <2ms
        let rb = ResourceBudget::default();
        assert_eq!(rb.max_async_tasks, 2);
    }
}
