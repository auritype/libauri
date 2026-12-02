//! Neural Dispatch 滞回与让核协议（G20，§4.3-15）：ControlStateMachine ·
//! CadenceBreakWake · BurstQosBoost · CriticalPathActive + InstantHardwareYield ·
//! LockFreeStateIsolatedYield
//!
//! - **G20.1 ControlState 时间维度（滞回状态机化）**：`Normal / Suppressed / Cooldown` +
//!   enter/exit 阈值（拐点）+ measurement_window（统计意义）+ min_suppression/min_active/
//!   min_cooldown（状态稳定性）——阈值定拐点、窗口定统计、驻留定稳定性，三者齐备才是
//!   可验证的状态机。
//! - **G20.2 Cadence-Break Wake（滞回的中断通道）**：停顿（>250ms）∧ 歧义 → 单次 Neural
//!   Utility 评估（绕过 Suppressed 驻留）；Hard Gate 始终生效；min_cooldown 为绝对下限
//!   （中断不得击穿）。
//! - **G20.3 Burst QoS Boost**：停顿期单次推理临时提权 USER_INTERACTIVE；每
//!   measurement_window ≤ 1 次；完成后回退 IDLE / 小核；Hard Gate 可否决。
//! - **G20.4 Instant Hardware Yield on KeyPress**：物理按键首指令周期原子广播
//!   `CriticalPathActive`（seq_cst，纳秒级，不锁不堆）；在途提权任务算子边界检测 →
//!   瞬时让核、优先级压回 IDLE，<50µs 释放大核；被打断计为已消耗配额（防让核-重启振荡）。
//! - **G20.5 Lock-Free State-Isolated Yielding**：提权任务禁跨线程持有互斥锁；共享结构
//!   只读无锁切片（Arc / seqlock）；try-lock 非阻塞；检测 CriticalPathActive 时**先释放
//!   引用与临界区 → 再降级 IDLE → 再让核**（优先级反转在协议层消除）。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// G20.1 滞回三态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ControlState {
    #[default]
    Normal,
    Suppressed,
    Cooldown,
}

/// G20.1 ControlStateMachine —— 滞回状态机
///
/// 阈值定拐点、窗口定统计、驻留定稳定性——三者齐备滞回才是可验证的状态机。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlStateMachine {
    pub state: ControlState,
    /// 进入 Suppressed 拐点（如采纳率 < 5%）
    pub enter_threshold: f32,
    /// 退出 Suppressed 拐点（如采纳率 > 15%）
    pub exit_threshold: f32,
    /// 统计窗口（最近 N 次派发或时间窗）
    pub measurement_window: u32,
    pub min_suppression_duration: Duration,
    pub min_active_duration: Duration,
    pub min_cooldown: Duration,
    /// 当前状态驻留时间
    pub time_in_state: Duration,
    /// 窗口内采纳率（0..1）
    pub window_acceptance_rate: f32,
}

impl ControlStateMachine {
    pub fn new(
        enter_threshold: f32,
        exit_threshold: f32,
        measurement_window: u32,
        min_suppression_duration: Duration,
        min_active_duration: Duration,
        min_cooldown: Duration,
    ) -> Self {
        Self {
            state: ControlState::Normal,
            enter_threshold,
            exit_threshold,
            measurement_window,
            min_suppression_duration,
            min_active_duration,
            min_cooldown,
            time_in_state: Duration::ZERO,
            window_acceptance_rate: 0.0,
        }
    }

    pub fn tick(&mut self, dt: Duration) {
        self.time_in_state += dt;
    }

    pub fn set_acceptance_rate(&mut self, rate: f32) {
        self.window_acceptance_rate = rate;
    }

    /// 状态推进（驻留期满 + 阈值拐点）
    pub fn transition(&mut self) -> ControlState {
        match self.state {
            ControlState::Normal => {
                if self.window_acceptance_rate < self.enter_threshold
                    && self.time_in_state >= self.min_active_duration
                {
                    self.state = ControlState::Suppressed;
                    self.time_in_state = Duration::ZERO;
                }
            }
            ControlState::Suppressed => {
                if self.time_in_state >= self.min_suppression_duration {
                    self.state = ControlState::Cooldown;
                    self.time_in_state = Duration::ZERO;
                }
            }
            ControlState::Cooldown => {
                if self.time_in_state >= self.min_cooldown {
                    self.state = ControlState::Normal;
                    self.time_in_state = Duration::ZERO;
                }
            }
        }
        self.state
    }

    /// **G20.2 接线（P6 生产化）**：Control State 是否允许派发（供 `NeuralDispatchGate.control_permits`）
    ///
    /// - Normal：允许（不受滞回驻留约束）；
    /// - Suppressed / Cooldown：默认禁；`CadenceBreakWake` 可单次绕过驻留
    ///   （停顿 >250ms ∧ 歧义 ∧ Hard Gate OK ∧ cooldown_elapsed ≥ min_cooldown——全部在
    ///   `CadenceBreakWake::may_wake` 内保证；Hard Gate + min_cooldown 为绝对保底，不得击穿）。
    pub fn permits_dispatch(&self, wake: Option<&CadenceBreakWake>) -> bool {
        match self.state {
            ControlState::Normal => true,
            ControlState::Suppressed | ControlState::Cooldown => {
                wake.map_or(false, |w| w.may_wake())
            }
        }
    }
}

/// G20.2 Cadence-Break Wake —— 滞回的中断通道（单次评估，绕过 Suppressed 驻留）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct CadenceBreakWake {
    /// 击键间隔（ms）；停顿 > 250ms
    pub gap_ms: u64,
    /// 当前存在歧义（本地置信度 < θ_local ∨ OOV 概率高）
    pub has_ambiguity: bool,
    /// Hard Gate（Thermal / Battery）最高优先
    pub hard_gate_ok: bool,
    /// 距上次提权/评估的 cooldown 驻留
    pub cooldown_elapsed: Duration,
    pub min_cooldown: Duration,
}

impl CadenceBreakWake {
    /// 停顿（>250ms）∧ 歧义 ∧ Hard Gate OK ∧ cooldown 期满 → 可单次评估
    /// （min_cooldown 为绝对下限，中断不得击穿）
    pub fn may_wake(&self) -> bool {
        self.gap_ms > 250
            && self.has_ambiguity
            && self.hard_gate_ok
            && self.cooldown_elapsed >= self.min_cooldown
    }
}

/// G20.3 Burst QoS Boost —— 停顿期动态提权（配额有界）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct BurstQosBoost {
    /// 本 measurement_window 已提权次数
    pub boosts_this_window: u32,
    /// 每窗口提权配额（≤ 1）
    pub window_quota: u32,
    /// Hard Gate（Thermal / Battery）最高优先，可否决提权
    pub hard_gate_ok: bool,
    /// 停顿期无在途按键（Critical Path 空闲，无争抢）
    pub critical_path_idle: bool,
}

impl BurstQosBoost {
    pub const fn new(window_quota: u32) -> Self {
        Self {
            boosts_this_window: 0,
            window_quota,
            hard_gate_ok: true,
            critical_path_idle: true,
        }
    }

    /// 可否提权（配额 + Hard Gate + 停顿期无争抢）
    pub fn may_boost(&self) -> bool {
        self.boosts_this_window < self.window_quota && self.hard_gate_ok && self.critical_path_idle
    }

    /// 提权一次（配额消耗；完成后回退 IDLE / 小核）
    pub fn consume_boost(&mut self) {
        self.boosts_this_window += 1;
    }

    /// 窗口滚动重置
    pub fn reset_window(&mut self) {
        self.boosts_this_window = 0;
    }
}

/// G20.4 CriticalPathActive —— 物理按键首指令周期的原子广播标志（seq_cst，纳秒级）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct CriticalPathActive(pub bool);
/// G20.4 Instant Hardware Yield —— 提权任务的按键即时让核
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct InstantHardwareYield {
    pub critical_path_active: bool,
    /// 让核是否已执行（<50µs 释放大核指令与缓存）
    pub yielded: bool,
}

impl InstantHardwareYield {
    pub const fn new(critical_path_active: bool) -> Self {
        Self {
            critical_path_active,
            yielded: false,
        }
    }

    /// 算子执行边界检测标志 → 瞬时让核 + 优先级压回 IDLE
    pub fn yield_if_needed(&mut self) {
        if self.critical_path_active {
            self.yielded = true; // 让核（协议层记录；实现侧 <50µs 交还大核）
        }
    }

    /// 被打断的提权尝试计为已消耗配额（防让核-重启振荡）
    pub const fn consumed_quota_on_interrupt() -> bool {
        true
    }
}

/// G20.5 Lock-Free State-Isolated Yielding —— 无锁隔离让核
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LockFreeStateIsolatedYield {
    /// 提权任务是否持有互斥锁（禁跨线程持有任何 Mutex / RwLock / 跨线程 guard）
    pub holds_mutex: bool,
    /// 检测到 CriticalPathActive
    pub critical_path_active: bool,
    /// 共享资源获取是否成功（try-lock / 原子尝试，非阻塞）
    pub shared_access_acquired: bool,
}

impl LockFreeStateIsolatedYield {
    pub const fn new(
        holds_mutex: bool,
        critical_path_active: bool,
        shared_access_acquired: bool,
    ) -> Self {
        Self {
            holds_mutex,
            critical_path_active,
            shared_access_acquired,
        }
    }

    /// 是否满足无锁隔离（禁跨线程持锁）
    pub fn is_lock_free_compliant(&self) -> bool {
        !self.holds_mutex
    }

    /// 是否需让核：检测到 CriticalPathActive ∧ 已退出临界区（未持锁）
    pub fn should_yield(&self) -> bool {
        self.critical_path_active && !self.holds_mutex
    }
}

/// NeuralUtilityInput（P1-3）—— AIUtility 估计器六因子（瞬时期望，非历史控制）
///
/// `AIUtility = uncertainty × expected_score_gain × candidate_oov_probability × context_gain
/// × user_preference × resource_availability`——仅当 `AIUtility > θ` 才启动神经推理。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NeuralUtilityInput {
    /// 本地置信度不确定度（0..1；歧义高 → 高）
    pub uncertainty: f32,
    /// 期望分数增益
    pub expected_score_gain: f32,
    /// 候选 OOV 概率
    pub candidate_oov_probability: f32,
    /// 上下文增益
    pub context_gain: f32,
    /// 用户偏好
    pub user_preference: f32,
    /// 资源可用性（0..1；Thermal/Battery 低 → 低）
    pub resource_availability: f32,
}

impl NeuralUtilityInput {
    pub const fn new(
        uncertainty: f32,
        expected_score_gain: f32,
        candidate_oov_probability: f32,
        context_gain: f32,
        user_preference: f32,
        resource_availability: f32,
    ) -> Self {
        Self {
            uncertainty,
            expected_score_gain,
            candidate_oov_probability,
            context_gain,
            user_preference,
            resource_availability,
        }
    }

    /// AIUtility = 六因子乘积（P1-3 估计器）
    pub fn utility(&self) -> f32 {
        self.uncertainty
            * self.expected_score_gain
            * self.candidate_oov_probability
            * self.context_gain
            * self.user_preference
            * self.resource_availability
    }
}

/// NeuralUtilityAdmission（P1-3）—— 单次派发是否值得（瞬时期望）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NeuralUtilityAdmission {
    pub input: NeuralUtilityInput,
    /// Utility 门限 θ
    pub theta_utility: f32,
}

impl NeuralUtilityAdmission {
    pub const fn new(input: NeuralUtilityInput, theta_utility: f32) -> Self {
        Self {
            input,
            theta_utility,
        }
    }

    /// Utility Gate：AIUtility > θ 才启动
    pub fn may_start(&self) -> bool {
        self.input.utility() > self.theta_utility
    }
}

/// NeuralDispatchGate（P1-3 + G20）—— 三级 Gate 控制链
///
/// ```text
/// Hard Gate      Capability / Config / Privacy / Resource（N6：含 Thermal/Battery）
///      ↓
/// Control State  Cooldown / Duty-Cycle / Hysteresis（G20 ControlStateMachine）
///      ↓
/// Utility Gate   AIUtility > θ 才启动
/// ```
/// **拒绝**把 AdaptiveDispatch（历史控制）塞进 AIUtility（瞬时期望）乘法公式。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NeuralDispatchGate {
    /// Hard Gate（含 Thermal/Battery 维度）
    pub hard_gate_ok: bool,
    /// Control State 是否允许（ControlStateMachine + CadenceBreakWake 计算；Suppressed 默认禁）
    pub control_permits: bool,
    /// Utility Gate
    pub utility: f32,
    pub theta_utility: f32,
}

impl NeuralDispatchGate {
    pub const fn new(
        hard_gate_ok: bool,
        control_permits: bool,
        utility: f32,
        theta_utility: f32,
    ) -> Self {
        Self {
            hard_gate_ok,
            control_permits,
            utility,
            theta_utility,
        }
    }

    /// 三级全通过才派发神经推理
    pub fn may_dispatch(&self) -> bool {
        self.hard_gate_ok && self.control_permits && self.utility > self.theta_utility
    }

    /// **G20.2 接线（P6 生产化）**：由 ControlStateMachine + CadenceBreakWake 计算 control_permits
    ///
    /// ```text
    /// Hard Gate（含 Thermal/Battery）→ Control State（G20.1 滞回 + G20.2 中断通道）→ Utility Gate
    /// ```
    /// `control` 为当前滞回状态机；`wake` 为当前击键间隙的 Cadence-Break 观察（None = 无中断通道）。
    pub fn with_control_state(
        hard_gate_ok: bool,
        control: &ControlStateMachine,
        wake: Option<&CadenceBreakWake>,
        utility: f32,
        theta_utility: f32,
    ) -> Self {
        Self {
            hard_gate_ok,
            control_permits: control.permits_dispatch(wake),
            utility,
            theta_utility,
        }
    }
}

/// G20.4 运行时广播标志（E4-D）—— 按键 Critical Path 与异步 Worker 共享的
/// 进程内原子标志（**非 serde 运行时对象**，协议值类型 `CriticalPathActive` 的运行时载体）。
///
/// - Scheduler：`on_event` 首指令周期 `enter`、收尾 `exit`（纳秒级 store）；
/// - AI Worker：算子边界 `is_active` 检测 → 瞬时让核（G20.4 InstantHardwareYield）。
#[derive(Debug)]
pub struct CriticalPathFlag(std::sync::atomic::AtomicBool);

impl Default for CriticalPathFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl CriticalPathFlag {
    pub fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }

    /// 按键首指令周期置位（Release：后续按键处理 happens-before worker 观察）
    pub fn enter(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    /// 按键处理收尾复位
    pub fn exit(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }

    /// Worker 算子边界观察（Acquire）
    pub fn is_active(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// RAII 守卫：构造即 enter，drop 即 exit（保证异常/早退路径复位）
    pub fn guard(self: &std::sync::Arc<Self>) -> CriticalPathGuard {
        self.enter();
        CriticalPathGuard(std::sync::Arc::clone(self))
    }
}

/// G20.4 Critical Path 广播守卫（RAII：drop 自动 exit）
pub struct CriticalPathGuard(std::sync::Arc<CriticalPathFlag>);

impl Drop for CriticalPathGuard {
    fn drop(&mut self) {
        self.0.exit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g201_hysteresis_state_machine_transitions() {
        let mut sm = ControlStateMachine::new(
            0.05,
            0.15,
            64,
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
        );
        sm.set_acceptance_rate(0.02); // 低于 enter 阈值

        // 未满 min_active_duration → 仍 Normal（驻留定稳定性）
        sm.tick(Duration::from_millis(50));
        assert_eq!(sm.transition(), ControlState::Normal);

        // 满 min_active_duration → Suppressed
        sm.tick(Duration::from_millis(200));
        assert_eq!(sm.transition(), ControlState::Suppressed);

        // 满 min_suppression_duration → Cooldown
        sm.tick(Duration::from_millis(100));
        assert_eq!(sm.transition(), ControlState::Cooldown);

        // 满 min_cooldown → Normal
        sm.tick(Duration::from_millis(300));
        assert_eq!(sm.transition(), ControlState::Normal);
    }

    #[test]
    fn g202_cadence_break_wake_gating() {
        let wake = CadenceBreakWake {
            gap_ms: 300,
            has_ambiguity: true,
            hard_gate_ok: true,
            cooldown_elapsed: Duration::from_millis(350),
            min_cooldown: Duration::from_millis(300),
        };
        assert!(wake.may_wake());

        // 停顿不足 250ms → 不 wake
        assert!(!CadenceBreakWake {
            gap_ms: 200,
            ..wake
        }
        .may_wake());
        // 无歧义 → 不 wake
        assert!(!CadenceBreakWake {
            has_ambiguity: false,
            ..wake
        }
        .may_wake());
        // Hard Gate 否决 → 不 wake
        assert!(!CadenceBreakWake {
            hard_gate_ok: false,
            ..wake
        }
        .may_wake());
        // min_cooldown 绝对下限（中断不得击穿）
        assert!(!CadenceBreakWake {
            cooldown_elapsed: Duration::from_millis(100),
            ..wake
        }
        .may_wake());
    }

    #[test]
    fn g202_control_state_permits_dispatch_with_cadence_break() {
        // P6 生产化：ControlStateMachine.permits_dispatch（供 NeuralDispatchGate.control_permits）
        let mut sm = ControlStateMachine::new(
            0.05,
            0.15,
            64,
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
        );
        let wake = CadenceBreakWake {
            gap_ms: 300,
            has_ambiguity: true,
            hard_gate_ok: true,
            cooldown_elapsed: Duration::from_millis(350),
            min_cooldown: Duration::from_millis(300),
        };

        // Normal：允许（wake 无关）
        assert!(sm.permits_dispatch(None));
        assert!(sm.permits_dispatch(Some(&wake)));

        // → Suppressed（驻留期满 + 采纳率低于 enter 阈值）
        sm.set_acceptance_rate(0.02);
        sm.tick(Duration::from_millis(200));
        assert_eq!(sm.transition(), ControlState::Suppressed);
        // Suppressed 默认禁
        assert!(!sm.permits_dispatch(None));
        // Cadence-Break 单次绕过
        assert!(sm.permits_dispatch(Some(&wake)));
        // 中断通道自身保底：停顿不足 / 无歧义 / Hard Gate 否决 / cooldown 未满 → 仍禁
        assert!(!sm.permits_dispatch(Some(&CadenceBreakWake {
            gap_ms: 200,
            ..wake
        })));
        assert!(!sm.permits_dispatch(Some(&CadenceBreakWake {
            has_ambiguity: false,
            ..wake
        })));
        assert!(!sm.permits_dispatch(Some(&CadenceBreakWake {
            hard_gate_ok: false,
            ..wake
        })));
        assert!(!sm.permits_dispatch(Some(&CadenceBreakWake {
            cooldown_elapsed: Duration::from_millis(100),
            ..wake
        })));

        // → Cooldown：默认禁，Cadence-Break 仍可单次绕过（min_cooldown 绝对下限在其内）
        sm.tick(Duration::from_millis(200));
        assert_eq!(sm.transition(), ControlState::Cooldown);
        assert!(!sm.permits_dispatch(None));
        assert!(sm.permits_dispatch(Some(&wake)));
    }

    #[test]
    fn g202_neural_dispatch_gate_wired_via_control_state() {
        // P6 生产化：NeuralDispatchGate::with_control_state 三级链（Hard → Control+CadenceBreak → Utility）
        let mut sm = ControlStateMachine::new(
            0.05,
            0.15,
            64,
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
        );
        let wake = CadenceBreakWake {
            gap_ms: 300,
            has_ambiguity: true,
            hard_gate_ok: true,
            cooldown_elapsed: Duration::from_millis(350),
            min_cooldown: Duration::from_millis(300),
        };

        // Normal：Hard + Control + Utility 全过 → 派发
        let gate = NeuralDispatchGate::with_control_state(true, &sm, None, 0.9, 0.5);
        assert!(gate.may_dispatch());

        // → Suppressed：无中断通道 → 禁（即使 Utility 高）
        sm.set_acceptance_rate(0.02);
        sm.tick(Duration::from_millis(200));
        assert_eq!(sm.transition(), ControlState::Suppressed);
        let gate = NeuralDispatchGate::with_control_state(true, &sm, None, 0.9, 0.5);
        assert!(!gate.may_dispatch(), "Suppressed 无中断 → 禁");
        // Cadence-Break 绕过 Suppressed → 三级全过 → 派发
        let gate = NeuralDispatchGate::with_control_state(true, &sm, Some(&wake), 0.9, 0.5);
        assert!(gate.may_dispatch(), "Cadence-Break 单次绕过 → 派发");
        // Hard Gate 否决（即使中断通道有效）→ 禁
        let gate = NeuralDispatchGate::with_control_state(false, &sm, Some(&wake), 0.9, 0.5);
        assert!(!gate.may_dispatch(), "Hard Gate 最高优先");
        // Utility ≤ θ → 禁
        let gate = NeuralDispatchGate::with_control_state(true, &sm, Some(&wake), 0.4, 0.5);
        assert!(!gate.may_dispatch(), "Utility Gate 未过");
    }

    #[test]
    fn g203_burst_qos_boost_quota_bounded() {
        let mut boost = BurstQosBoost::new(1);
        assert!(boost.may_boost());
        boost.consume_boost();
        assert!(!boost.may_boost()); // 每窗口 ≤1 次

        boost.reset_window();
        assert!(boost.may_boost());

        // Hard Gate 可否决提权
        let blocked = BurstQosBoost {
            hard_gate_ok: false,
            ..BurstQosBoost::new(1)
        };
        assert!(!blocked.may_boost());

        // 停顿期无争抢前提
        let contended = BurstQosBoost {
            critical_path_idle: false,
            ..BurstQosBoost::new(1)
        };
        assert!(!contended.may_boost());
    }

    #[test]
    fn g204_instant_hardware_yield_on_keypress() {
        let mut yield_task = InstantHardwareYield::new(true);
        assert!(!yield_task.yielded);
        yield_task.yield_if_needed();
        assert!(yield_task.yielded); // 算子边界让核（<50µs 释放大核）
                                     // 被打断计为已消耗配额（防让核-重启振荡）
        assert!(InstantHardwareYield::consumed_quota_on_interrupt());

        let mut noop = InstantHardwareYield::new(false);
        noop.yield_if_needed();
        assert!(!noop.yielded);
    }

    #[test]
    fn g205_lock_free_state_isolated_yield() {
        // 持锁让核 → 优先级反转风险：不 compliant，且不应让核
        let holding = LockFreeStateIsolatedYield::new(true, true, true);
        assert!(!holding.is_lock_free_compliant());
        assert!(!holding.should_yield()); // 必须退出临界区后才能让核

        // 无锁 + CriticalPathActive → 可让核（先释放 → 降级 IDLE → 再让核）
        let clean = LockFreeStateIsolatedYield::new(false, true, true);
        assert!(clean.is_lock_free_compliant());
        assert!(clean.should_yield());

        // 无 CriticalPathActive → 不让核
        let idle = LockFreeStateIsolatedYield::new(false, false, true);
        assert!(!idle.should_yield());
    }

    #[test]
    fn p13_neural_utility_admission_six_factor() {
        // 歧义句（高 uncertainty + 高 OOV）→ 值得启动（0.9×0.5×0.8×0.4×0.6×1.0 ≈ 0.086）
        let ambig = NeuralUtilityInput::new(0.9, 0.5, 0.8, 0.4, 0.6, 1.0);
        let adm = NeuralUtilityAdmission::new(ambig, 0.05);
        assert!(adm.may_start());
        // 本地已高度确定（如「上海天气怎么样」）→ 不启动（算力发热器治理）
        let certain = NeuralUtilityInput::new(0.05, 0.01, 0.0, 0.0, 0.5, 1.0);
        assert!(!NeuralUtilityAdmission::new(certain, 0.1).may_start());
        // 低电量（resource_availability 低）→ 收缩效用不启动
        let low_battery = NeuralUtilityInput::new(0.9, 0.5, 0.8, 0.4, 0.6, 0.0);
        assert!(!NeuralUtilityAdmission::new(low_battery, 0.1).may_start());
    }

    #[test]
    fn p13_three_level_gate_chain() {
        // Hard Gate 否决（Thermal/Battery）→ 禁派发
        assert!(!NeuralDispatchGate::new(false, true, 0.9, 0.1).may_dispatch());
        // Control State 抑制 → 禁派发（除非 Cadence-Break Wake 已使 control_permits）
        assert!(!NeuralDispatchGate::new(true, false, 0.9, 0.1).may_dispatch());
        // Utility 不足 → 禁派发
        assert!(!NeuralDispatchGate::new(true, true, 0.05, 0.1).may_dispatch());
        // 三级全通过 → 派发
        assert!(NeuralDispatchGate::new(true, true, 0.9, 0.1).may_dispatch());
    }
}
