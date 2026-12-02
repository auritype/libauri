//! P4-C CommitIntent state machine.
//!
//! Payload is derived from CommitTarget; callers cannot supply an independent
//! payload. A CommitId is dispatched once. Unknown outcomes are not blindly
//! resent.

use std::collections::HashMap;

use crate::runtime::commit_frame::CommitTarget;
use crate::state::CompositionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CommitId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    Prepared,
    Dispatched,
    Acknowledged,
    Failed,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIntent {
    pub commit_id: CommitId,
    pub frame_id: u64,
    pub composition_revision: u64,
    pub target: CommitTarget,
    pub payload: String,
    pub state: CommitState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitIntentError {
    EmptyTarget,
    NotPrepared,
    AlreadyDispatched,
    UnknownOutcome,
}

/// Payload is a pure function of the target and current candidate list.
pub fn derive_payload(target: CommitTarget, state: &CompositionState) -> Option<String> {
    match target {
        CommitTarget::Full { anchor } | CommitTarget::Focused { index: anchor } => state
            .candidates()
            .get(anchor)
            .map(|candidate| candidate.text.clone())
            .filter(|text| !text.is_empty()),
        CommitTarget::None => None,
    }
}

#[derive(Debug, Default)]
pub struct CommitIntentMachine {
    next_id: u64,
    intents: HashMap<CommitId, CommitState>,
}

impl CommitIntentMachine {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            intents: HashMap::new(),
        }
    }

    pub fn prepare(
        &mut self,
        frame_id: u64,
        composition_revision: u64,
        target: CommitTarget,
        state: &CompositionState,
    ) -> Result<CommitIntent, CommitIntentError> {
        let payload = derive_payload(target, state).ok_or(CommitIntentError::EmptyTarget)?;
        let commit_id = CommitId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.intents.insert(commit_id, CommitState::Prepared);
        Ok(CommitIntent {
            commit_id,
            frame_id,
            composition_revision,
            target,
            payload,
            state: CommitState::Prepared,
        })
    }

    pub fn dispatch(&mut self, intent: &mut CommitIntent) -> Result<(), CommitIntentError> {
        if intent.state != CommitState::Prepared {
            return Err(CommitIntentError::NotPrepared);
        }
        match self.intents.get(&intent.commit_id).copied() {
            Some(CommitState::Prepared) => {}
            Some(CommitState::Dispatched | CommitState::Acknowledged) => {
                return Err(CommitIntentError::AlreadyDispatched)
            }
            Some(CommitState::OutcomeUnknown) => return Err(CommitIntentError::UnknownOutcome),
            Some(CommitState::Failed) | None => return Err(CommitIntentError::NotPrepared),
        }
        self.intents
            .insert(intent.commit_id, CommitState::Dispatched);
        intent.state = CommitState::Dispatched;
        Ok(())
    }

    pub fn acknowledge(&mut self, intent: &mut CommitIntent) -> bool {
        if intent.state != CommitState::Dispatched {
            return false;
        }
        self.intents
            .insert(intent.commit_id, CommitState::Acknowledged);
        intent.state = CommitState::Acknowledged;
        true
    }

    pub fn fail(&mut self, intent: &mut CommitIntent) -> bool {
        if intent.state != CommitState::Dispatched {
            return false;
        }
        self.intents.insert(intent.commit_id, CommitState::Failed);
        intent.state = CommitState::Failed;
        true
    }

    pub fn outcome_unknown(&mut self, intent: &mut CommitIntent) -> bool {
        if intent.state != CommitState::Dispatched {
            return false;
        }
        self.intents
            .insert(intent.commit_id, CommitState::OutcomeUnknown);
        intent.state = CommitState::OutcomeUnknown;
        true
    }

    /// Recover an Unknown outcome locally without resending the host edit.
    /// The caller must reconcile/reobserve separately; this only closes the
    /// intent state so it cannot be dispatched again.
    pub fn recover_unknown(&mut self, intent: &mut CommitIntent) -> bool {
        if intent.state != CommitState::OutcomeUnknown {
            return false;
        }
        self.intents.insert(intent.commit_id, CommitState::Failed);
        intent.state = CommitState::Failed;
        true
    }

    /// Host adapter acknowledgement entry point. It is intentionally separate
    /// from the event loop; a commit without serial cannot be auto-acked.
    pub fn acknowledge_commit(&mut self, commit_id: CommitId) -> bool {
        if self.intents.get(&commit_id) != Some(&CommitState::Dispatched) {
            return false;
        }
        self.intents.insert(commit_id, CommitState::Acknowledged);
        true
    }

    /// Resolve an explicit host outcome, including a previously Unknown result.
    pub fn resolve_commit_outcome(&mut self, commit_id: CommitId, success: bool) -> bool {
        let current = self.intents.get(&commit_id).copied();
        let next = match (current, success) {
            (Some(CommitState::Dispatched | CommitState::OutcomeUnknown), true) => {
                CommitState::Acknowledged
            }
            (Some(CommitState::Dispatched | CommitState::OutcomeUnknown), false) => {
                CommitState::Failed
            }
            _ => return false,
        };
        self.intents.insert(commit_id, next);
        true
    }

    pub fn state(&self, commit_id: CommitId) -> Option<CommitState> {
        self.intents.get(&commit_id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CandidateEntry;

    fn state_with(text: &str) -> CompositionState {
        let mut state = CompositionState::new();
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(text, 1, 0)]));
        state
    }

    #[test]
    fn payload_is_derived_from_target() {
        let state = state_with("爱滑冰");
        assert_eq!(
            derive_payload(CommitTarget::Full { anchor: 0 }, &state).as_deref(),
            Some("爱滑冰")
        );
        assert_eq!(
            derive_payload(CommitTarget::Focused { index: 0 }, &state).as_deref(),
            Some("爱滑冰")
        );
        assert_eq!(
            derive_payload(CommitTarget::Full { anchor: 9 }, &state),
            None
        );
        assert_eq!(derive_payload(CommitTarget::None, &state), None);
    }

    #[test]
    fn same_commit_id_is_dispatched_once() {
        let state = state_with("爱滑冰");
        let mut machine = CommitIntentMachine::new();
        let mut intent = machine
            .prepare(7, 3, CommitTarget::Full { anchor: 0 }, &state)
            .unwrap();
        assert!(machine.dispatch(&mut intent).is_ok());
        assert_eq!(intent.state, CommitState::Dispatched);
        assert_eq!(
            machine.dispatch(&mut intent),
            Err(CommitIntentError::NotPrepared)
        );
    }

    #[test]
    fn unknown_can_be_recovered_locally_without_resend() {
        let state = state_with("爱滑冰");
        let mut machine = CommitIntentMachine::new();
        let mut intent = machine
            .prepare(7, 3, CommitTarget::Full { anchor: 0 }, &state)
            .unwrap();
        assert!(machine.dispatch(&mut intent).is_ok());
        assert!(machine.outcome_unknown(&mut intent));
        assert!(machine.recover_unknown(&mut intent));
        assert_eq!(intent.state, CommitState::Failed);
        assert_eq!(machine.state(intent.commit_id), Some(CommitState::Failed));
        assert!(!machine.recover_unknown(&mut intent));
    }

    #[test]
    fn unknown_is_not_retried_and_ack_requires_dispatch() {
        let state = state_with("爱滑冰");
        let mut machine = CommitIntentMachine::new();
        let mut intent = machine
            .prepare(7, 3, CommitTarget::Full { anchor: 0 }, &state)
            .unwrap();
        assert!(!machine.acknowledge(&mut intent));
        assert!(machine.dispatch(&mut intent).is_ok());
        assert!(machine.outcome_unknown(&mut intent));
        assert_eq!(intent.state, CommitState::OutcomeUnknown);
        assert_eq!(
            machine.dispatch(&mut intent),
            Err(CommitIntentError::NotPrepared)
        );
    }
}
