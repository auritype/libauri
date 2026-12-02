//! LifecycleFence —— 六元生命周期栅栏（G2，第十三轮）
//!
//! 规则（冻结）：
//! - **只能由 Scheduler** 在 StateTransition 完成后的统一观察点原子捕获（G2）；
//!   业务模块自行拼装即协议违反（可能构造出从未在任何时刻真实存在的六元组 →
//!   跨观察点撕裂 → 隐蔽 stale-result bug）。
//! - **POD 结构**：六元 u64（48B），严格全等可用单次比较完成（N5）；
//!   字段宽度不得缩减（禁 u16 截断）。

use serde::{Deserialize, Serialize};

use crate::protocol::epoch::{
    CompositionConfigEpoch, CompositionRevision, ConfigEpoch, CoreEpoch, IntentToken, ModelEpoch,
};

/// 六元生命周期栅栏（值语义，随 Task 移动；Scheduler → 后台执行器）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct LifecycleFence {
    /// 系统事件代次
    pub core_epoch: CoreEpoch,
    /// 输入意图标识
    pub intent_token: IntentToken,
    /// 意图内语义性编辑代次
    pub composition_revision: CompositionRevision,
    /// 组合语义配置代次
    pub composition_config_epoch: CompositionConfigEpoch,
    /// 用户配置代次
    pub config_epoch: ConfigEpoch,
    /// 模型代次
    pub model_epoch: ModelEpoch,
}

impl LifecycleFence {
    /// 统一观察点捕获（G2）—— **仅 Scheduler 调用**；业务模块禁拼装。
    pub const fn capture(
        core_epoch: CoreEpoch,
        intent_token: IntentToken,
        composition_revision: CompositionRevision,
        composition_config_epoch: CompositionConfigEpoch,
        config_epoch: ConfigEpoch,
        model_epoch: ModelEpoch,
    ) -> Self {
        Self {
            core_epoch,
            intent_token,
            composition_revision,
            composition_config_epoch,
            config_epoch,
            model_epoch,
        }
    }

    /// 六元严格全等（StrictFence，默认最严格安全模式：
    /// Slot 0 写入 / L1 / L2 与一切状态变更仍走 StrictFence）。
    pub const fn strict_eq(&self, other: &Self) -> bool {
        // POD 六元 u64 —— 语义上等价于对 48B 作单次比较（N5）
        self.core_epoch.0 == other.core_epoch.0
            && self.intent_token.0 == other.intent_token.0
            && self.composition_revision.0 == other.composition_revision.0
            && self.composition_config_epoch.0 == other.composition_config_epoch.0
            && self.config_epoch.0 == other.config_epoch.0
            && self.model_epoch.0 == other.model_epoch.0
    }
}

/// FenceView —— 当前可观察代次元组（G2 统一观察点的读取视图）
///
/// Scheduler 在 StateTransition 完成后的统一观察点从 FenceView 捕获六元栅栏；
/// 业务模块只能经 `FenceView::capture()` 从**同一观察点**构造六元组——禁止从分散时刻
/// 的值手工拼装（跨观察点撕裂 → 隐蔽 stale-result bug）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct FenceView {
    pub core_epoch: CoreEpoch,
    pub intent_token: IntentToken,
    pub composition_revision: CompositionRevision,
    pub composition_config_epoch: CompositionConfigEpoch,
    pub config_epoch: ConfigEpoch,
    pub model_epoch: ModelEpoch,
}

impl FenceView {
    pub const fn from_parts(
        core_epoch: CoreEpoch,
        intent_token: IntentToken,
        composition_revision: CompositionRevision,
        composition_config_epoch: CompositionConfigEpoch,
        config_epoch: ConfigEpoch,
        model_epoch: ModelEpoch,
    ) -> Self {
        Self {
            core_epoch,
            intent_token,
            composition_revision,
            composition_config_epoch,
            config_epoch,
            model_epoch,
        }
    }

    /// G2 捕获：从本观察点构造六元栅栏（六元真实共存，防跨观察点撕裂）
    pub fn capture(&self) -> LifecycleFence {
        LifecycleFence::capture(
            self.core_epoch,
            self.intent_token,
            self.composition_revision,
            self.composition_config_epoch,
            self.config_epoch,
            self.model_epoch,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fence() -> LifecycleFence {
        LifecycleFence::capture(
            CoreEpoch(10),
            IntentToken(3),
            CompositionRevision(2),
            CompositionConfigEpoch(1),
            ConfigEpoch(7),
            ModelEpoch(5),
        )
    }

    #[test]
    fn strict_eq_is_all_six_fields() {
        let f = sample_fence();
        assert!(f.strict_eq(&f));

        // 任一维度不等 → 严格全等失败
        let mut g = f;
        g.core_epoch = CoreEpoch(11);
        assert!(!f.strict_eq(&g));

        let mut g = f;
        g.intent_token = IntentToken(4);
        assert!(!f.strict_eq(&g));

        let mut g = f;
        g.composition_revision = CompositionRevision(3);
        assert!(!f.strict_eq(&g));

        let mut g = f;
        g.composition_config_epoch = CompositionConfigEpoch(2);
        assert!(!f.strict_eq(&g));

        let mut g = f;
        g.config_epoch = ConfigEpoch(8);
        assert!(!f.strict_eq(&g));

        let mut g = f;
        g.model_epoch = ModelEpoch(6);
        assert!(!f.strict_eq(&g));
    }

    #[test]
    fn fence_is_pod_48_bytes() {
        use std::mem::size_of;
        // 六元 u64 POD —— 布局固定，可作极速栈值复制（≤2 cache line）
        assert_eq!(size_of::<LifecycleFence>(), 48);
    }

    #[test]
    fn fence_derives_default_and_serde() {
        let d = LifecycleFence::default();
        assert_eq!(d.core_epoch.as_u64(), 0);

        let json = serde_json::to_string(&sample_fence()).unwrap();
        let back: LifecycleFence = serde_json::from_str(&json).unwrap();
        assert!(sample_fence().strict_eq(&back));
    }

    #[test]
    fn g2_capture_from_single_observation_point() {
        // 统一观察点捕获：同一 FenceView → 六元真实共存
        let view = FenceView::from_parts(
            CoreEpoch(10),
            IntentToken(3),
            CompositionRevision(2),
            CompositionConfigEpoch(1),
            ConfigEpoch(7),
            ModelEpoch(5),
        );
        let f = view.capture();
        assert!(f.strict_eq(&sample_fence()));

        // 跨观察点：MoveCaret 仅 core_epoch++ → 捕获到的栅栏不与旧栅栏全等
        // （非内容事件仅 core_epoch++，见 G10 can_apply 掩码——但六元全等严格模式下拒绝）
        let view2 = FenceView {
            core_epoch: CoreEpoch(11),
            ..view
        };
        assert!(!view.capture().strict_eq(&view2.capture()));
    }
}
