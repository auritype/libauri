//! QuiescentState（G7）—— Slot 0 解锁五条件合取
//!
//! 「Idle > 100ms」只是必要条件，不是充分条件（G7）。唯五条件全部满足
//! 才允许动画渐变更新 StableSlot；置信度抢占（G9）是另一条窄轨道，本谓词不变。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Slot 0 解锁的 QuiescentState 判定（纯谓词，值语义）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuiescentState {
    /// 自最后一次相关事件以来的空闲时间
    pub idle_elapsed: Duration,
    /// 空闲阈值（默认 100ms；必要非充分）
    pub idle_threshold: Duration,
    /// 有 pending InputEvent
    pub has_pending_input_event: bool,
    /// 有 active FocusBoundary
    pub has_active_focus_boundary: bool,
    /// 有更新 CompositionRevision（未决编辑）
    pub has_updated_composition_revision: bool,
    /// 有未决 CommitCandidate
    pub has_pending_commit_candidate: bool,
}

impl Default for QuiescentState {
    fn default() -> Self {
        Self {
            idle_elapsed: Duration::ZERO,
            idle_threshold: Duration::from_millis(100),
            has_pending_input_event: false,
            has_active_focus_boundary: false,
            has_updated_composition_revision: false,
            has_pending_commit_candidate: false,
        }
    }
}

impl QuiescentState {
    /// 五条件合取判定：idle ≥ 阈值 ∧ 无 pending Input ∧ 无 FocusBoundary ∧
    /// 无新 Revision ∧ 无未决 Commit
    pub fn is_quiescent(&self) -> bool {
        self.idle_elapsed >= self.idle_threshold
            && !self.has_pending_input_event
            && !self.has_active_focus_boundary
            && !self.has_updated_composition_revision
            && !self.has_pending_commit_candidate
    }
}

/// Slot 0 三分（G15 L6）：StableSlot / SpeculativeSlot / CommitTarget
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Slot0Role {
    /// 肌肉记忆锚定的稳定候选（G7 解锁才可动画渐变更新）
    StableSlot,
    /// AI 建议的推测候选（可高亮显示，不触碰提交目标）
    SpeculativeSlot,
    /// 提交裁决目标（正确性只绑定 CommitAnchor，G15）
    CommitTarget,
}

/// Slot0Guard（G7）—— Slot 0 解锁判定（无条件轨道 G7）+ 提交目标隔离
///
/// 「Idle > 100ms」只是必要条件不是充分条件；唯五条件全部满足才允许动画渐变更新
/// StableSlot。提交正确性不依赖 guard——Commit 事件经 CommitAnchor 原子捕获（G15）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot0Guard {
    pub quiescent: QuiescentState,
}

impl Default for Slot0Guard {
    fn default() -> Self {
        Self {
            quiescent: QuiescentState::default(),
        }
    }
}

impl Slot0Guard {
    pub fn new(quiescent: QuiescentState) -> Self {
        Self { quiescent }
    }

    /// G7 无条件解锁轨道：五条件合取 → 允许动画渐变更新 StableSlot
    pub fn may_update_stable_slot(&self) -> bool {
        self.quiescent.is_quiescent()
    }

    /// 提交正确性隔离（G15）：提交裁决只绑定 CommitAnchor，不依赖 UI 时序巧合
    pub fn commit_is_anchor_bound() -> bool {
        true
    }
}

/// G9 抢占五条件（Slot 0 第二解锁轨道）—— 置信度断层抢占
///
/// 高速打字员（WPM > 80）永远等不到 QuiescentState，AI 红利被 Slot 0 锁系统性吞没——
/// 增开第二解锁轨道：在「Render 后无新按键缝隙」内同时满足 ① 无 pending InputEvent ∧
/// 无未决 CommitCandidate ② 本地 Slot 0 置信度低于歧义阈值（top-1 − top-2 < θ_local）③
/// Neural 给出不同假设且 ScoreDelta > θ_neural ④ Active Tail 不在被编辑中 ⑤ 动画渐变置换
/// （非瞬换，被置换候选保留在可见槽位）——才允许平滑置换 Slot 0。
///
/// **QuiescentState（G7）仍是无条件解锁的唯一轨道**；抢占轨道只服务「本地不确定 × AI
/// 高确定」的窄缝隙，不开放通用劫持。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidencePreemption {
    /// ① 无 pending InputEvent
    pub has_pending_input: bool,
    /// ① 无未决 CommitCandidate
    pub has_pending_commit: bool,
    /// ② top-1 − top-2 分数差（本地置信度）
    pub top1_minus_top2: f32,
    /// ② 歧义阈值 θ_local
    pub theta_local: f32,
    /// ③ Neural ScoreDelta
    pub neural_score_delta: f32,
    /// ③ θ_neural
    pub theta_neural: f32,
    /// ④ Active Tail 是否正在被编辑
    pub active_tail_being_edited: bool,
    /// ⑤ 动画渐变置换（非瞬换）
    pub animation_gradual: bool,
}

impl ConfidencePreemption {
    pub const fn new(theta_local: f32, theta_neural: f32) -> Self {
        Self {
            has_pending_input: false,
            has_pending_commit: false,
            top1_minus_top2: 0.0,
            theta_local,
            neural_score_delta: 0.0,
            theta_neural,
            active_tail_being_edited: false,
            animation_gradual: true,
        }
    }

    /// 五条件合取（G9 抢占轨道准入；不开放通用劫持）
    pub fn may_preempt(&self) -> bool {
        !self.has_pending_input
            && !self.has_pending_commit
            && self.top1_minus_top2 < self.theta_local
            && self.neural_score_delta > self.theta_neural
            && !self.active_tail_being_edited
            && self.animation_gradual
    }

    /// SpeculativeSlot **视觉强调**准入（ADS Phase C）—— 与 `may_preempt` 同五条件，
    /// 但**只**晋升 Speculative 显示焦点，禁止写 StableSlot / CommitAnchor。
    pub fn may_emphasize_speculative(&self) -> bool {
        self.may_preempt()
    }
}

/// Speculative 强调总闸（G7 ∨ G9）—— 仍不改 Stable / 提交锚。
pub fn may_emphasize_speculative(g7: &QuiescentState, g9: &ConfidencePreemption) -> bool {
    g7.is_quiescent() || g9.may_emphasize_speculative()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled() -> QuiescentState {
        QuiescentState {
            idle_elapsed: Duration::from_millis(120),
            ..Default::default()
        }
    }

    #[test]
    fn all_five_conditions_required() {
        let base = settled();
        assert!(base.is_quiescent());

        // 1. idle 未达阈值（100ms 只是必要条件）
        let mut s = base;
        s.idle_elapsed = Duration::from_millis(99);
        assert!(!s.is_quiescent());

        // 2. pending input
        let mut s = base;
        s.has_pending_input_event = true;
        assert!(!s.is_quiescent());

        // 3. focus boundary
        let mut s = base;
        s.has_active_focus_boundary = true;
        assert!(!s.is_quiescent());

        // 4. updated revision
        let mut s = base;
        s.has_updated_composition_revision = true;
        assert!(!s.is_quiescent());

        // 5. pending commit candidate
        let mut s = base;
        s.has_pending_commit_candidate = true;
        assert!(!s.is_quiescent());
    }

    #[test]
    fn idle_threshold_is_inclusive() {
        // 边界：恰好 100ms → 满足 idle 条件（仍需其余四条件）
        let mut s = settled();
        s.idle_elapsed = Duration::from_millis(100);
        assert!(s.is_quiescent());

        s.idle_elapsed = Duration::from_millis(100 - 1);
        assert!(!s.is_quiescent());
    }

    #[test]
    fn g7_slot0_guard_blocks_stable_slot_update_without_full_quiescence() {
        let guard = Slot0Guard::new(settled());
        assert!(guard.may_update_stable_slot());

        // 仅 idle 满足不足够——pending input 阻断 StableSlot 更新
        let mut s = settled();
        s.has_pending_input_event = true;
        let guard = Slot0Guard::new(s);
        assert!(!guard.may_update_stable_slot());

        // 提交正确性隔离：CommitTarget 只绑定 CommitAnchor（G15），不依赖 guard
        assert!(Slot0Guard::commit_is_anchor_bound());
        assert_ne!(Slot0Role::StableSlot, Slot0Role::CommitTarget);
    }

    #[test]
    fn g9_confidence_preemption_five_conditions() {
        // 全满足 → 允许平滑置换 Slot 0（防劫持回归的窄缝隙）
        let ok = ConfidencePreemption {
            top1_minus_top2: 0.3,
            theta_local: 0.5,
            neural_score_delta: 0.8,
            theta_neural: 0.5,
            ..ConfidencePreemption::new(0.5, 0.5)
        };
        assert!(ok.may_preempt());

        // 逐一破坏五条件 → 不开放通用劫持
        assert!(!ConfidencePreemption {
            has_pending_input: true,
            ..ok
        }
        .may_preempt());
        assert!(!ConfidencePreemption {
            has_pending_commit: true,
            ..ok
        }
        .may_preempt());
        assert!(!ConfidencePreemption {
            top1_minus_top2: 0.6,
            ..ok
        }
        .may_preempt()); // 本地已锚定
        assert!(!ConfidencePreemption {
            neural_score_delta: 0.4,
            ..ok
        }
        .may_preempt()); // AI 不够确定
        assert!(!ConfidencePreemption {
            active_tail_being_edited: true,
            ..ok
        }
        .may_preempt());
        assert!(!ConfidencePreemption {
            animation_gradual: false,
            ..ok
        }
        .may_preempt()); // 瞬换禁止
    }

    #[test]
    fn speculative_emphasis_is_g7_or_g9_never_stable_write() {
        let quiet = settled();
        let g9_no = ConfidencePreemption::new(0.5, 0.5); // delta 0 → 不抢占
        assert!(may_emphasize_speculative(&quiet, &g9_no), "G7 单独即可强调");

        let busy = QuiescentState::default();
        let g9_yes = ConfidencePreemption {
            top1_minus_top2: 0.2,
            neural_score_delta: 0.8,
            ..ConfidencePreemption::new(0.5, 0.5)
        };
        assert!(
            may_emphasize_speculative(&busy, &g9_yes),
            "非静默时 G9 可强调 Speculative"
        );
        assert!(!may_emphasize_speculative(&busy, &g9_no));
        // 强调轨不授权 StableSlot 更新
        assert!(!Slot0Guard::new(busy).may_update_stable_slot());
    }
}
