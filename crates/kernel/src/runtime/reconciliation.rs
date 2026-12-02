//! Reconciliation — bounded Host/Runtime consistency protocol (INV-21 / F-25).
//!
//! Distinct from FactTransition and Compensation replay. This family MUST NOT
//! invent platform `PassedThrough`. FailClosedReset revokes Composition
//! (clear UI, no Commit).
//!
//! Time is an input (`now_ms`); the machine does not read the wall clock.

use crate::protocol::event::ReconciliationEvent;

/// Hard upper bound. Timeout enters FailClosedReset (F-25).
pub const HARD_BOUND_MS: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReconciliationState {
    #[default]
    Synchronized,
    ReconciliationRequired,
    ReconciliationPending,
    SplitBrainDetected,
    Resynchronized,
    FailClosedReset,
}

impl ReconciliationState {
    /// Barrier: no new Enhancement and no new Host Mutation.
    pub fn barrier_active(self) -> bool {
        matches!(
            self,
            Self::ReconciliationRequired | Self::ReconciliationPending | Self::SplitBrainDetected
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationStep {
    None,
    /// Session Actor must revoke Composition (no Commit) and cancel Enhancement.
    FailClosedReset,
}

/// Q-acquired host facts for post-frame adjudication (INV-21 step 3).
///
/// ABI v5 has no `get_focus` Q. Focus and platform generation are E-mirrored.
/// Missing facts do not fail; a present contradiction is FieldMismatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostFactSample {
    pub has_content_type: bool,
    /// True when Q did not contradict the last known field (or either side is missing).
    pub field_matches: bool,
    pub has_selection: bool,
    pub has_caret: bool,
    pub has_surrounding: bool,
    pub has_focus: bool,
    pub focus_matches: bool,
    pub has_generation: bool,
    pub generation_matches: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReobserveVerdict {
    /// Too little host evidence. Stay pending until timeout or later E.
    Inconclusive,
    /// Focus/field still match. Clear the barrier; keep Composition.
    Consistent,
    /// Host field disagrees. Revoke Composition (FailClosedReset).
    FieldMismatch,
}

/// Compare Runtime field identity with Q host facts.
/// Surrounding alone cannot prove consistency (INV-06 / cannot reconstruct keys).
/// Preserve Composition only when present focus, field, and generation still match.
pub fn adjudicate_reobserve(sample: HostFactSample) -> ReobserveVerdict {
    if sample.has_content_type && !sample.field_matches {
        return ReobserveVerdict::FieldMismatch;
    }
    if sample.has_focus && !sample.focus_matches {
        return ReobserveVerdict::FieldMismatch;
    }
    if sample.has_generation && !sample.generation_matches {
        return ReobserveVerdict::FieldMismatch;
    }
    if sample.has_content_type {
        return ReobserveVerdict::Consistent;
    }
    ReobserveVerdict::Inconclusive
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconciliationMachine {
    state: ReconciliationState,
    opened_at_ms: Option<u64>,
}

impl Default for ReconciliationMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ReconciliationMachine {
    pub fn new() -> Self {
        Self {
            state: ReconciliationState::Synchronized,
            opened_at_ms: None,
        }
    }

    pub fn state(&self) -> ReconciliationState {
        self.state
    }

    pub fn barrier_active(&self) -> bool {
        self.state.barrier_active()
    }

    /// Drive the machine from a ReconciliationEvent. Ticks the deadline first.
    pub fn on_event(&mut self, event: &ReconciliationEvent, now_ms: u64) -> ReconciliationStep {
        let timeout = self.tick(now_ms);
        if timeout != ReconciliationStep::None {
            return timeout;
        }
        match event {
            ReconciliationEvent::HostReobserveRequested => {
                if self.barrier_active() {
                    if self.state == ReconciliationState::ReconciliationRequired {
                        self.state = ReconciliationState::ReconciliationPending;
                    }
                } else {
                    self.enter(now_ms, ReconciliationState::ReconciliationRequired);
                }
                ReconciliationStep::None
            }
            ReconciliationEvent::SplitBrainDetected => {
                if self.opened_at_ms.is_none() {
                    self.opened_at_ms = Some(now_ms);
                }
                self.state = ReconciliationState::SplitBrainDetected;
                ReconciliationStep::None
            }
            ReconciliationEvent::Resynchronized => {
                self.state = ReconciliationState::Synchronized;
                self.opened_at_ms = None;
                ReconciliationStep::None
            }
        }
    }

    /// Same-generation Observed success may leave Unknown without a reset.
    pub fn on_observed_success(&mut self, now_ms: u64) -> ReconciliationStep {
        let timeout = self.tick(now_ms);
        if timeout != ReconciliationStep::None {
            return timeout;
        }
        if self.barrier_active() {
            self.state = ReconciliationState::Synchronized;
            self.opened_at_ms = None;
        }
        ReconciliationStep::None
    }

    pub fn tick(&mut self, now_ms: u64) -> ReconciliationStep {
        let Some(opened) = self.opened_at_ms else {
            return ReconciliationStep::None;
        };
        if !self.barrier_active() {
            return ReconciliationStep::None;
        }
        if now_ms.saturating_sub(opened) >= HARD_BOUND_MS {
            self.state = ReconciliationState::FailClosedReset;
            self.opened_at_ms = None;
            return ReconciliationStep::FailClosedReset;
        }
        if self.state == ReconciliationState::ReconciliationRequired {
            self.state = ReconciliationState::ReconciliationPending;
        }
        ReconciliationStep::None
    }

    fn enter(&mut self, now_ms: u64, state: ReconciliationState) {
        self.state = state;
        self.opened_at_ms = Some(now_ms);
    }

    /// Q FieldMismatch / explicit reset. Terminal; barrier is not held.
    pub fn enter_fail_closed(&mut self) {
        self.state = ReconciliationState::FailClosedReset;
        self.opened_at_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_enters_required_barrier() {
        let mut m = ReconciliationMachine::new();
        let step = m.on_event(&ReconciliationEvent::HostReobserveRequested, 10);
        assert_eq!(step, ReconciliationStep::None);
        assert_eq!(m.state(), ReconciliationState::ReconciliationRequired);
        assert!(m.barrier_active());
    }

    #[test]
    fn deadline_is_not_reset_by_a_second_reobserve() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 0);
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 50);
        assert_eq!(m.tick(199), ReconciliationStep::None);
        assert!(m.barrier_active());
        assert_eq!(m.tick(200), ReconciliationStep::FailClosedReset);
        assert_eq!(m.state(), ReconciliationState::FailClosedReset);
        assert!(!m.barrier_active());
    }

    #[test]
    fn timeout_is_fail_closed_reset() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 1000);
        assert_eq!(m.tick(1199), ReconciliationStep::None);
        assert_eq!(m.tick(1200), ReconciliationStep::FailClosedReset);
    }

    #[test]
    fn resynchronized_clears_barrier() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 0);
        m.on_event(&ReconciliationEvent::Resynchronized, 20);
        assert!(!m.barrier_active());
        assert_eq!(m.state(), ReconciliationState::Synchronized);
        assert_eq!(m.tick(500), ReconciliationStep::None);
    }

    #[test]
    fn split_brain_keeps_barrier_until_timeout() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::SplitBrainDetected, 0);
        assert_eq!(m.state(), ReconciliationState::SplitBrainDetected);
        assert!(m.barrier_active());
        assert_eq!(m.tick(200), ReconciliationStep::FailClosedReset);
    }

    #[test]
    fn observed_success_leaves_unknown_without_reset() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 0);
        assert_eq!(m.on_observed_success(30), ReconciliationStep::None);
        assert!(!m.barrier_active());
        assert_eq!(m.state(), ReconciliationState::Synchronized);
    }

    #[test]
    fn content_type_match_is_consistent() {
        let v = adjudicate_reobserve(HostFactSample {
            has_content_type: true,
            field_matches: true,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::Consistent);
    }

    #[test]
    fn content_type_mismatch_is_field_mismatch() {
        let v = adjudicate_reobserve(HostFactSample {
            has_content_type: true,
            field_matches: false,
            has_selection: true,
            has_caret: true,
            has_surrounding: true,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::FieldMismatch);
    }

    #[test]
    fn surrounding_alone_is_inconclusive() {
        let v = adjudicate_reobserve(HostFactSample {
            field_matches: true,
            has_surrounding: true,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::Inconclusive);
    }

    #[test]
    fn empty_sample_is_inconclusive() {
        assert_eq!(
            adjudicate_reobserve(HostFactSample::default()),
            ReobserveVerdict::Inconclusive
        );
    }

    #[test]
    fn focus_mismatch_is_field_mismatch() {
        let v = adjudicate_reobserve(HostFactSample {
            has_content_type: true,
            field_matches: true,
            has_focus: true,
            focus_matches: false,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::FieldMismatch);
    }

    #[test]
    fn generation_mismatch_is_field_mismatch() {
        let v = adjudicate_reobserve(HostFactSample {
            has_content_type: true,
            field_matches: true,
            has_generation: true,
            generation_matches: false,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::FieldMismatch);
    }

    #[test]
    fn focus_and_generation_match_without_content_type_is_inconclusive() {
        let v = adjudicate_reobserve(HostFactSample {
            has_focus: true,
            focus_matches: true,
            has_generation: true,
            generation_matches: true,
            ..HostFactSample::default()
        });
        assert_eq!(v, ReobserveVerdict::Inconclusive);
    }

    #[test]
    fn enter_fail_closed_drops_barrier() {
        let mut m = ReconciliationMachine::new();
        m.on_event(&ReconciliationEvent::HostReobserveRequested, 0);
        m.enter_fail_closed();
        assert_eq!(m.state(), ReconciliationState::FailClosedReset);
        assert!(!m.barrier_active());
    }
}
