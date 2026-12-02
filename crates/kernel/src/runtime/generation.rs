//! Session-local generation mapping (P1-10).
//!
//! ```text
//! CompositionGeneration  Runtime-issued; composition-semantic change only
//! ContextGeneration      Wrapper-issued; hard host-context boundary
//! FocusGeneration        Runtime-issued; accepted hard Focus boundary
//! CoreEpoch / state.epoch  event ordering — never painted as composition_generation
//! ```

use std::sync::atomic::{AtomicU64, Ordering};

use crate::protocol::epoch::{
    CompositionGeneration, CompositionRevision, ContextEpoch, ContextGeneration, CoreEpoch,
    FocusGeneration, FrameId, IntentToken, Serial,
};
use crate::protocol::runtime::TemporalSnapshot;
use crate::state::CompositionState;

/// Session Actor FrameId clock. Sole allocator for Base Frame and FrameReady.
///
/// FactTransition peeks `next` and may reserve it. C-ABI must paint with
/// `take_paint` / `allocate` — it must not mint a second counter.
pub struct FrameIdClock {
    next: AtomicU64,
    /// Reserved by FactTransition for the Base Frame. 0 = none.
    pending_paint: AtomicU64,
}

impl FrameIdClock {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
            pending_paint: AtomicU64::new(0),
        }
    }

    pub fn peek(&self) -> FrameId {
        FrameId(self.next.load(Ordering::Relaxed))
    }

    /// Consume the identity FactTransition already assigned. Does not emit.
    pub fn reserve(&self, assigned: FrameId) {
        self.pending_paint
            .store(assigned.as_u64(), Ordering::Relaxed);
        self.next.fetch_add(1, Ordering::Relaxed);
    }

    /// Base Frame paint: reserved identity, or a new id for passthrough.
    pub fn take_paint(&self) -> u64 {
        let pending = self.pending_paint.swap(0, Ordering::Relaxed);
        if pending != 0 {
            pending
        } else {
            self.next.fetch_add(1, Ordering::Relaxed)
        }
    }

    /// FrameReady / extra presentation. Never steals a reserved Base Frame id.
    pub fn allocate(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

/// Composition-semantic fact change. Caret, page, and candidate projection do not qualify.
pub fn composition_semantic_changed(old: &CompositionState, new: &CompositionState) -> bool {
    old.preedit != new.preedit
        || old.mode != new.mode
        || old.revision != new.revision
        || old.accumulated_chars != new.accumulated_chars
        || old.remaining_syllables != new.remaining_syllables
        || old.password_mode != new.password_mode
}

pub fn temporal_snapshot(
    state: &CompositionState,
    composition_generation: CompositionGeneration,
    context_generation: ContextGeneration,
    context_epoch: ContextEpoch,
    focus_generation: FocusGeneration,
    intent_token: IntentToken,
    next_serial: Serial,
    next_frame_id: FrameId,
) -> TemporalSnapshot {
    TemporalSnapshot {
        state_machine_version: crate::protocol::epoch::StateMachineVersion(1),
        core_epoch: CoreEpoch(state.epoch),
        intent_token,
        composition_revision: CompositionRevision(state.revision),
        composition_generation,
        context_generation,
        context_epoch,
        focus_generation,
        next_serial,
        next_frame_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::{CaretCoordinateSpace, CaretPosition};
    use crate::state::InputMode;

    fn base() -> CompositionState {
        let mut s = CompositionState::default();
        s.preedit.push_back('n');
        s.mode = InputMode::Native;
        s.revision = 1;
        s.epoch = 4;
        s
    }

    #[test]
    fn insert_is_composition_semantic() {
        let old = base();
        let mut new = old.clone();
        new.preedit.push_back('i');
        new.revision = 2;
        new.epoch = 5;
        assert!(composition_semantic_changed(&old, &new));
    }

    #[test]
    fn caret_only_is_not_composition_semantic() {
        let old = base();
        let mut new = old.clone();
        new.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 0);
        new.epoch = old.epoch + 1;
        assert!(
            !composition_semantic_changed(&old, &new),
            "MoveCaret increments epoch but must not advance CompositionGeneration"
        );
    }

    #[test]
    fn page_and_candidate_projection_are_not_composition_semantic() {
        let old = base();
        let mut new = old.clone();
        new.candidate.set_current_page(1);
        new.candidate.advance_generation();
        new.candidate.advance_set_revision();
        new.epoch = old.epoch + 1;
        assert!(!composition_semantic_changed(&old, &new));
    }

    #[test]
    fn mode_switch_is_composition_semantic() {
        let old = base();
        let mut new = old.clone();
        new.mode = InputMode::Direct;
        new.preedit.clear();
        assert!(composition_semantic_changed(&old, &new));
    }

    #[test]
    fn temporal_snapshot_does_not_alias_epoch_as_composition_generation() {
        let state = base();
        let snap = temporal_snapshot(
            &state,
            CompositionGeneration(2),
            ContextGeneration(9),
            ContextEpoch(3),
            FocusGeneration(4),
            IntentToken(7),
            crate::protocol::epoch::Serial(3),
            crate::protocol::epoch::FrameId(5),
        );
        assert_eq!(snap.core_epoch, CoreEpoch(4));
        assert_eq!(snap.composition_generation, CompositionGeneration(2));
        assert_eq!(snap.context_generation, ContextGeneration(9));
        assert_eq!(snap.focus_generation, FocusGeneration(4));
        assert_eq!(snap.intent_token, IntentToken(7));
        assert_eq!(snap.next_serial, crate::protocol::epoch::Serial(3));
        assert_eq!(snap.next_frame_id, crate::protocol::epoch::FrameId(5));
        assert_ne!(
            snap.composition_generation.as_u64(),
            snap.core_epoch.as_u64()
        );
        assert_ne!(
            snap.context_generation.as_u64(),
            snap.focus_generation.as_u64()
        );
    }

    #[test]
    fn reserved_paint_reuses_fact_transition_id() {
        let clock = FrameIdClock::new();
        assert_eq!(clock.peek(), FrameId(1));
        clock.reserve(FrameId(1));
        assert_eq!(clock.peek(), FrameId(2));
        assert_eq!(clock.take_paint(), 1);
        assert_eq!(clock.take_paint(), 2);
    }

    #[test]
    fn frame_ready_does_not_steal_reserved_base_id() {
        let clock = FrameIdClock::new();
        clock.reserve(FrameId(1));
        assert_eq!(clock.allocate(), 2);
        assert_eq!(clock.take_paint(), 1);
        assert_eq!(clock.take_paint(), 3);
    }

    #[test]
    fn passthrough_paint_allocates_without_reserve() {
        let clock = FrameIdClock::new();
        assert_eq!(clock.take_paint(), 1);
        assert_eq!(clock.peek(), FrameId(2));
    }
}
