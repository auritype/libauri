//! G20 运行时化（E4-D）—— DispatchController：滞回状态机 + Cadence Burst 真实调度面
//!
//! 协议类型（`protocol/dispatch.rs`：`ControlStateMachine` / `CadenceBreakWake` /
//! `BurstQosBoost` / `NeuralDispatchGate`）的**运行时挂载**：
//! - Scheduler 每键持有实例；派发前 `decide(...)` 产出 `NeuralDispatchGate`（三级链）；
//! - Cadence-Break 观察（E4-C）：击键间隔 gap + 歧义 + Hard Gate + cooldown 驻留；
//! - Burst QoS（G20.3）：停顿期单次提权配额（每测量窗 ≤1），Hard Gate 可否决；
//! - 采纳率反馈（G20.1 滞回输入）：`record_outcome` 更新窗口统计并推进状态机；
//!   无反馈（未接线采纳观察）时保持 Normal → 与 P3-C 派发行为一致（关停零差异）。
//!
//! 纪律：本模块只挂载冻结协议语义，不改协议行为；`boost 值`/`utility 因子` 为运行时策略。

use std::time::Duration;

use crate::protocol::dispatch::{
    BurstQosBoost, CadenceBreakWake, ControlState, ControlStateMachine, NeuralDispatchGate,
};

/// Utility Gate 门限（运行时策略；默认宽松，任何非零 utility 均放行）
pub const DEFAULT_THETA_UTILITY: f32 = 0.01;

/// G20 运行时调度控制器
#[derive(Debug, Clone)]
pub struct DispatchController {
    pub control: ControlStateMachine,
    pub burst: BurstQosBoost,
    /// 最近一次 Cadence-Break 提权时刻（ms；cooldown 驻留计算）
    pub last_wake_ms: u64,
    /// 窗口内派发计数 / 采纳计数（G20.1 acceptance rate 输入）
    window_dispatch: u32,
    window_accepted: u32,
    /// 最近一次裁决结果（测试观察）
    pub last_gate: Option<NeuralDispatchGate>,
}

impl Default for DispatchController {
    fn default() -> Self {
        Self::new()
    }
}

impl DispatchController {
    /// 默认参数（G20.1 阈值定拐点、窗口定统计、驻留定稳定性）
    pub fn new() -> Self {
        Self {
            control: ControlStateMachine::new(
                0.05,                   // enter：采纳率 < 5% 进入 Suppressed
                0.15,                   // exit：> 15% 退出
                64,                     // 统计窗口
                Duration::from_secs(2), // min_suppression
                Duration::from_secs(5), // min_active
                Duration::from_secs(5), // min_cooldown
            ),
            burst: BurstQosBoost::new(1),
            last_wake_ms: 0,
            window_dispatch: 0,
            window_accepted: 0,
            last_gate: None,
        }
    }

    /// **三级派发裁决（G20.2 P6 生产化 + E4-D 运行时化）**
    ///
    /// `Hard Gate（含 Thermal/Battery）→ Control State（滞回 + Cadence-Break）→ Utility`；
    /// 返回的 `NeuralDispatchGate::may_dispatch()` 即是否派发神经推理。
    pub fn decide(
        &mut self,
        hard_gate_ok: bool,
        utility: f32,
        wake: Option<&CadenceBreakWake>,
        now_ms: u64,
    ) -> NeuralDispatchGate {
        // 击键间隙推进驻留时钟（运行时时间轴）
        if self.last_wake_ms > 0 && now_ms > self.last_wake_ms {
            self.control
                .tick(Duration::from_millis(now_ms - self.last_wake_ms));
        }
        self.control.transition();
        let gate = NeuralDispatchGate::with_control_state(
            hard_gate_ok,
            &self.control,
            wake,
            utility,
            DEFAULT_THETA_UTILITY,
        );
        self.last_gate = Some(gate);
        gate
    }

    /// 派发结果反馈（G20.1 滞回输入；采纳 = 用户后续 Commit/Select 命中该轮结果）
    pub fn record_outcome(&mut self, accepted: bool) {
        self.window_dispatch = self.window_dispatch.saturating_add(1);
        if accepted {
            self.window_accepted = self.window_accepted.saturating_add(1);
        }
        // 窗口滚动：满 64 归一
        if self.window_dispatch >= self.control.measurement_window {
            let rate = self.window_accepted as f32 / self.window_dispatch as f32;
            self.control.set_acceptance_rate(rate);
            self.window_dispatch = 0;
            self.window_accepted = 0;
        }
        self.control.transition();
    }

    /// Cadence-Break 观察构造（E4-C）：停顿 >250ms ∧ 歧义 ∧ Hard Gate OK ∧ cooldown 期满
    pub fn wake_observation(
        &self,
        gap_ms: u64,
        has_ambiguity: bool,
        hard_gate_ok: bool,
        now_ms: u64,
    ) -> CadenceBreakWake {
        CadenceBreakWake {
            gap_ms,
            has_ambiguity,
            hard_gate_ok,
            cooldown_elapsed: if self.last_wake_ms == 0 {
                Duration::from_secs(60) // 首击：视为冷却已满
            } else {
                Duration::from_millis(now_ms.saturating_sub(self.last_wake_ms))
            },
            min_cooldown: self.control.min_cooldown,
        }
    }

    /// 记一次 Cadence-Break 提权时刻（G20.2：单次评估，绕过驻留后回写）
    pub fn mark_wake(&mut self, now_ms: u64) {
        self.last_wake_ms = now_ms;
    }

    /// G20.3 Burst QoS：停顿期单次提权（配额 ≤1/窗口 + Hard Gate 可否决 + 无争抢前提）
    pub fn burst_attempt(&mut self, hard_gate_ok: bool, critical_path_idle: bool) -> bool {
        self.burst.hard_gate_ok = hard_gate_ok;
        self.burst.critical_path_idle = critical_path_idle;
        if self.burst.may_boost() {
            self.burst.consume_boost();
            true
        } else {
            false
        }
    }

    /// 窗口滚动（新测量周期；E6-B 遥测可消费）
    pub fn reset_burst_window(&mut self) {
        self.burst.reset_window();
    }

    /// 当前滞回状态（测试/观察）
    pub fn state(&self) -> ControlState {
        self.control.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_normal_permits_dispatch() {
        // 关停零差异：默认 Normal + Hard OK + utility > θ → 允许（P3-C 行为一致）
        let mut dc = DispatchController::new();
        let gate = dc.decide(true, 0.5, None, 0);
        assert!(gate.may_dispatch());
        assert_eq!(dc.state(), ControlState::Normal);
    }

    #[test]
    fn hard_gate_vetoes_even_with_cadence_wake() {
        // Hard Gate 最高优先：Critical 热/低电量即使 Cadence-Break 也禁
        let mut dc = DispatchController::new();
        let wake = dc.wake_observation(300, true, false, 0);
        let gate = dc.decide(false, 0.9, Some(&wake), 0);
        assert!(!gate.may_dispatch(), "Hard Gate 可否决中断通道");
    }

    #[test]
    fn suppressed_blocks_until_cadence_break() {
        let mut dc = DispatchController::new();
        // 采纳率 0.02 < enter 0.05 → Suppressed（驻留期满）
        dc.control.set_acceptance_rate(0.02);
        dc.control.time_in_state = dc.control.min_active_duration;
        dc.control.transition();
        assert_eq!(dc.state(), ControlState::Suppressed);
        // 无 Cadence-Break → 禁
        let gate = dc.decide(true, 0.9, None, 0);
        assert!(!gate.may_dispatch(), "Suppressed 默认禁");
        // Cadence-Break（停顿>250ms ∧ 歧义 ∧ Hard OK ∧ cooldown 满）→ 单次绕过
        let wake = dc.wake_observation(300, true, true, 10_000);
        let gate2 = dc.decide(true, 0.9, Some(&wake), 10_000);
        assert!(gate2.may_dispatch(), "Cadence-Break 单次绕过驻留");
    }

    #[test]
    fn burst_quota_bounded_per_window() {
        let mut dc = DispatchController::new();
        assert!(dc.burst_attempt(true, true), "第一次提权（配额 1）");
        assert!(!dc.burst_attempt(true, true), "同窗口第二次被配额否决");
        dc.reset_burst_window();
        assert!(dc.burst_attempt(true, true), "窗口滚动后配额恢复");
        assert!(!dc.burst_attempt(false, true), "Hard Gate 否决提权");
    }

    #[test]
    fn outcome_feedback_drives_hysteresis() {
        let mut dc = DispatchController::new();
        for _ in 0..64 {
            dc.record_outcome(false); // 全弃 → 采纳率 0 < enter 0.05
        }
        dc.control.time_in_state = dc.control.min_active_duration;
        dc.control.transition();
        assert_eq!(
            dc.state(),
            ControlState::Suppressed,
            "低采纳率 → 滞回进入 Suppressed"
        );
    }
}
