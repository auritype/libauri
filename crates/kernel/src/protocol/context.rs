//! Context Mirror 协议（§4.6，第八论）：ContextFreshness · HostContext · TextContext ·
//! ContextSnapshot · ContextMirror
//!
//! 正式命名（G1-OS Context）：OS Context 是 Eventually Consistent 的外部观察事实，
//! **绝不能成为按键同步状态转换的必要输入**（Critical Path 只读 last-known 镜像）。
//!
//! 冻结规则（§4.6）：
//! 1. Critical Path MUST NOT 同步获取 surrounding text / 进入同步 OS Edit Session / 向宿主 IPC。
//! 2. ContextMirror 只经异步通道更新（平台事件 / 后台刷新 / 宿主通知）。
//! 3. 每次 InferenceRequest 消费指定 ContextEpoch 的不可变 ContextSnapshot。
//! 4. Soft context 缺失 / stale → 降级为 context-free inference。
//! 5. 安全相关 context（password 等）Unknown / stale → 保守策略（禁 cloud / 禁 memory / 禁个性化）。
//! 6. ContextMirror 更新 MUST NOT 隐式改变 CoreState（观察态，非交互态）。
//! 7. 新 ContextSnapshot 可被下一次推理消费，无需 CoreState transition。
//! 8. Context acquisition 延迟不得计入 Critical Path 预算。
//! 9. Hard Focus Boundary 与 Soft Text Context 分离（G4/G5）。

pub use auri_protocol::snapshots::{
    ContextFreshness, ContextSnapshot, HostContext, KeyboardContext, LockKeyState, TextContext,
};

use crate::protocol::epoch::ContextEpoch;

/// ContextMirror（§4.6，第八论）—— OS/Host 上下文的异步同步镜像（非普通 Cache）
///
/// - 只经**异步通道**更新（纪律 2）；Critical Path 只读 last_known（纪律 1）。
/// - 更新 MUST NOT 隐式改变 CoreState（纪律 6）：本类型与 CoreState 类型层面解耦，
///   无任何指向 CoreState 的引用。
#[derive(Debug, Clone, Default)]
pub struct ContextMirror {
    last_known: Option<ContextSnapshot>,
}

impl ContextMirror {
    pub fn new() -> Self {
        Self::default()
    }

    /// 异步通道更新（平台事件 / 后台刷新 / 宿主通知）
    pub fn update(&mut self, snapshot: ContextSnapshot) {
        self.last_known = Some(snapshot);
    }

    /// Critical Path 只读 last known 镜像（禁止同步向 OS 索要）
    pub fn last_known(&self) -> Option<&ContextSnapshot> {
        self.last_known.as_ref()
    }

    /// 最近已知代次（无镜像 = None）
    pub fn last_epoch(&self) -> Option<ContextEpoch> {
        self.last_known.as_ref().map(|s| s.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::FocusGeneration;

    fn snapshot(freshness: ContextFreshness, focus: FocusGeneration) -> ContextSnapshot {
        ContextSnapshot::new(
            ContextEpoch(1),
            focus,
            1234,
            freshness,
            HostContext {
                privacy_flags: 0,
                ..Default::default()
            },
            TextContext {
                surrounding_before: "你好".into(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn freshness_classification() {
        assert!(ContextFreshness::Fresh.is_usable_soft());
        assert!(ContextFreshness::Acceptable.is_usable_soft());
        assert!(!ContextFreshness::Stale.is_usable_soft());
        assert!(ContextFreshness::Stale.is_fail_closed());
        assert!(ContextFreshness::Unknown.is_fail_closed());
    }

    #[test]
    fn password_field_fail_closed() {
        // 安全相关 context Unknown/Stale → 保守策略（禁 cloud/memory/个性化）
        let mut host = HostContext::default();
        host.privacy_flags = HostContext::PRIVACY_PASSWORD;
        let s = ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Unknown,
            host,
            TextContext::default(),
        );
        assert!(s.requires_fail_closed());
        assert!(!snapshot(ContextFreshness::Fresh, FocusGeneration(0)).requires_fail_closed());
    }

    #[test]
    fn mirror_is_async_only_and_read_only_on_critical_path() {
        let mut mirror = ContextMirror::new();
        assert!(mirror.last_known().is_none());

        mirror.update(snapshot(ContextFreshness::Fresh, FocusGeneration(2)));
        let s = mirror.last_known().unwrap();
        assert_eq!(s.epoch, ContextEpoch(1));
        assert_eq!(s.focus_generation, FocusGeneration(2));
        assert_eq!(mirror.last_epoch(), Some(ContextEpoch(1)));
    }

    #[test]
    fn context_snapshot_serde_roundtrip() {
        let s = snapshot(ContextFreshness::Acceptable, FocusGeneration(1));
        let json = serde_json::to_string(&s).unwrap();
        let back: ContextSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn g5_old_focus_observation_rejected_even_if_epoch_new() {
        // G5：跨 Focus 的旧观察即使 epoch 新也必须拒绝（K6 非阻塞栅栏闭环）
        let old_focus = snapshot(ContextFreshness::Fresh, FocusGeneration(2));
        assert!(old_focus.is_accept_for_focus(FocusGeneration(2)));

        // 当前 focus 已推进到 3 → 旧 focus 观察拒绝（即使 epoch 可能更新）
        let newer_epoch = ContextSnapshot::new(
            ContextEpoch(99),   // epoch 更新
            FocusGeneration(2), // 但 focus 是旧的
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        assert!(!newer_epoch.is_accept_for_focus(FocusGeneration(3)));
    }
}
