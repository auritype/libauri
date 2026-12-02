//! ModeController FSM（§6.1 / §4.3 G6，P2）—— 协议驱动的输入模式状态机
//!
//! - 持有协议 `InputState { mode, scheme }`（`InputMode` Native|Direct + 三态
//!   `InputScheme`，Amendment 0004 / 0005）与 `IntentStateMachine`（G6 冻结转移表）。
//! - 中英文切换是 `CommandEvent::ToggleInputMode / SetInputMode`，经
//!   `EventClass::ModeSwitch` 机械推进冻结表。
//! - Protocol `InputMode` is Native|Direct only. IME suppression (password/Secret)
//!   is Effective Policy, not a ModeController state.
//!
//! 设计约束：纯值类型 + 冻结表机械转移；无 IO / 无引擎依赖。

use kernel::protocol::intent_table::{EventClass, IntentStateMachine};
use kernel::protocol::mode::{InputMode, InputScheme, InputState, ShuangpinScheme};

/// 输入模式控制器（§6.1 ModeController，非 Detector）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeController {
    /// 当前输入状态（mode · scheme）
    pub input: InputState,
    /// G6 冻结转移表状态机（intent / revision / core_epoch）
    pub fsm: IntentStateMachine,
    /// 双拼键位。仅 `InputScheme::Shuangpin` 时参与 Stage A 归一。
    pub shuangpin_scheme: ShuangpinScheme,
}

impl Default for ModeController {
    fn default() -> Self {
        Self {
            input: InputState::default(), // Native / FullPinyin
            fsm: IntentStateMachine::default(),
            shuangpin_scheme: ShuangpinScheme::Mspy,
        }
    }
}

impl ModeController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Native ↔ Direct. Secret/password must not call this (Scheduler blocks toggle).
    pub fn toggle(&mut self) -> InputMode {
        let new_mode = match self.input.mode {
            InputMode::Native => InputMode::Direct,
            InputMode::Direct => InputMode::Native,
        };
        self.set_mode(new_mode)
    }

    /// 设置输入模式：先推进 `IntentStateMachine::on_event(ModeSwitch)`（G6 冻结表：
    /// Revoke intent / Reset revision / Increment core_epoch），再更新模式。
    pub fn set_mode(&mut self, mode: InputMode) -> InputMode {
        self.fsm.on_event(EventClass::ModeSwitch);
        self.input.mode = mode;
        mode
    }

    /// 设置输入方案（Composition semantics；不触发 ModeSwitch——scheme 变更属
    /// CompositionSemantic 配置域，走 §4.4 迁移裁决，不在此机械推进）
    pub fn set_scheme(&mut self, scheme: InputScheme) -> InputScheme {
        self.input.scheme = scheme;
        scheme
    }

    pub fn set_shuangpin_scheme(&mut self, scheme: ShuangpinScheme) -> ShuangpinScheme {
        self.shuangpin_scheme = scheme;
        scheme
    }

    pub fn shuangpin_scheme(&self) -> ShuangpinScheme {
        self.shuangpin_scheme
    }

    pub fn mode(&self) -> InputMode {
        self.input.mode
    }

    pub fn scheme(&self) -> InputScheme {
        self.input.scheme
    }

    pub fn input_state(&self) -> InputState {
        self.input
    }

    /// Direct: IME on, no composition. Not IME engagement / not ABI PASSTHROUGH.
    pub fn is_direct(&self) -> bool {
        self.input.mode.is_direct()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::protocol::epoch::{CompositionRevision, CoreEpoch, IntentToken};

    #[test]
    fn toggle_switches_native_direct() {
        let mut mc = ModeController::new();
        assert_eq!(mc.mode(), InputMode::Native);
        assert!(!mc.is_direct());

        let m = mc.toggle();
        assert_eq!(m, InputMode::Direct);
        assert!(mc.is_direct());

        let m2 = mc.toggle();
        assert_eq!(m2, InputMode::Native);
        assert!(!mc.is_direct());
    }

    #[test]
    fn set_mode_drives_frozen_transition_table() {
        let mut mc = ModeController::new();
        let f0 = mc.fsm;
        let m = mc.set_mode(InputMode::Direct);
        assert_eq!(m, InputMode::Direct);
        // G6 ModeSwitch 冻结表：intent Revoke（保持原 token，下一键新 Intent）/
        // revision Reset（归零）/ core_epoch Increment
        assert_eq!(
            mc.fsm.intent(),
            IntentToken(0),
            "revoke 不递增 token（下一键新 Intent）"
        );
        assert_eq!(
            mc.fsm.revision(),
            CompositionRevision(0),
            "revision reset 归零"
        );
        assert_eq!(
            mc.fsm.core_epoch(),
            CoreEpoch(f0.core_epoch().as_u64() + 1),
            "core_epoch +1"
        );
    }

    #[test]
    fn set_scheme_is_composition_semantics_not_modeswitch() {
        let mut mc = ModeController::new();
        mc.set_scheme(InputScheme::Shuangpin);
        assert_eq!(mc.scheme(), InputScheme::Shuangpin);
        // scheme 变更不推进冻结表
        assert_eq!(
            mc.fsm.core_epoch().as_u64(),
            0,
            "scheme 变更不触发 ModeSwitch"
        );
    }
}
