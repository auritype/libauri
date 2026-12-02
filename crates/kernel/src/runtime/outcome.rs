//! OutcomeTransition — host / presentation evidence → operation/reconciliation state.
//!
//! Distinct from FactTransition (Amendment 0001). This family MUST NOT mutate
//! Composition and MUST NOT invent platform `PassedThrough`.
//!
//! INV-21: Submitted is not success. Only Observed is a success terminal.
//! Unknown MUST enter Reconciliation — it is not flattened into `success=false`.

use crate::protocol::event::{CoreEvent, InternalEventOutcome, OutcomeEvent, ReconciliationEvent};

/// Result of one OutcomeTransition. Never carries a new CompositionState.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeTransitionResult {
    pub internal: InternalEventOutcome,
    pub reconciliation: Option<ReconciliationEvent>,
    pub presented_frame_id: Option<u64>,
}

impl OutcomeTransitionResult {
    fn applied() -> Self {
        Self {
            internal: InternalEventOutcome::Applied,
            reconciliation: None,
            presented_frame_id: None,
        }
    }

    fn rejected() -> Self {
        Self {
            internal: InternalEventOutcome::Rejected,
            reconciliation: None,
            presented_frame_id: None,
        }
    }

    fn ignored() -> Self {
        Self {
            internal: InternalEventOutcome::Ignored,
            reconciliation: None,
            presented_frame_id: None,
        }
    }
}

/// Host / presentation / reconciliation evidence. Pure; no CoreState write.
pub fn outcome_transition(event: &CoreEvent) -> OutcomeTransitionResult {
    match event {
        CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome { success: true, .. }) => {
            OutcomeTransitionResult::applied()
        }
        CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome { success: false, .. }) => {
            OutcomeTransitionResult::rejected()
        }
        CoreEvent::Outcome(OutcomeEvent::PresentedFrameObservation { frame_id, .. }) => {
            OutcomeTransitionResult {
                internal: InternalEventOutcome::Applied,
                reconciliation: None,
                presented_frame_id: Some(frame_id.as_u64()),
            }
        }
        CoreEvent::Outcome(OutcomeEvent::FocusObservation { .. }) => {
            OutcomeTransitionResult::applied()
        }
        CoreEvent::Outcome(OutcomeEvent::CommitIntentOutcome { success: true, .. }) => {
            OutcomeTransitionResult::applied()
        }
        CoreEvent::Outcome(OutcomeEvent::CommitIntentOutcome { success: false, .. }) => {
            OutcomeTransitionResult::rejected()
        }
        CoreEvent::Reconciliation(ev) => OutcomeTransitionResult {
            internal: InternalEventOutcome::Applied,
            reconciliation: Some(ev.clone()),
            presented_frame_id: None,
        },
        _ => OutcomeTransitionResult::ignored(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{FocusGeneration, FrameId, Serial};

    #[test]
    fn observed_is_applied_success_terminal() {
        let r = outcome_transition(&CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
            serial: Serial(7),
            success: true,
        }));
        assert_eq!(r.internal, InternalEventOutcome::Applied);
        assert!(r.reconciliation.is_none());
        assert!(r.presented_frame_id.is_none());
    }

    #[test]
    fn rejected_is_rejected_not_reconciliation() {
        let r = outcome_transition(&CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
            serial: Serial(7),
            success: false,
        }));
        assert_eq!(r.internal, InternalEventOutcome::Rejected);
        assert!(r.reconciliation.is_none());
    }

    #[test]
    fn presented_frame_yields_ack_id() {
        let r = outcome_transition(&CoreEvent::Outcome(
            OutcomeEvent::PresentedFrameObservation {
                frame_id: FrameId(42),
                event_seq: 3,
            },
        ));
        assert_eq!(r.internal, InternalEventOutcome::Applied);
        assert_eq!(r.presented_frame_id, Some(42));
        assert!(r.reconciliation.is_none());
    }

    #[test]
    fn unknown_is_reobserve_not_flattened_reject() {
        let r = outcome_transition(&CoreEvent::Reconciliation(
            ReconciliationEvent::HostReobserveRequested,
        ));
        assert_eq!(r.internal, InternalEventOutcome::Applied);
        assert_eq!(
            r.reconciliation,
            Some(ReconciliationEvent::HostReobserveRequested)
        );
        assert!(r.presented_frame_id.is_none());
    }

    #[test]
    fn focus_observation_is_applied() {
        let r = outcome_transition(&CoreEvent::Outcome(OutcomeEvent::FocusObservation {
            focus_generation: FocusGeneration(1),
        }));
        assert_eq!(r.internal, InternalEventOutcome::Applied);
    }
}
