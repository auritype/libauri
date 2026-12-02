//! Presentation / Frame DTOs. No foundation or platform dependency.
//!
//! Render consumes these values. Pixel layout is derived presentation and
//! MUST NOT re-enter CoreState.

use serde::{Deserialize, Serialize};

use crate::identities::{CompositionGeneration, ContextGeneration, FrameId};

/// Synchronous frame execution state. Not a platform disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ExecutionState {
    #[default]
    Complete,
    /// Non-zero mask = still refining named overlay channels.
    Refining(u32),
}

impl ExecutionState {
    pub const fn as_abi_u32(self) -> u32 {
        match self {
            ExecutionState::Complete => 0,
            ExecutionState::Refining(mask) => mask,
        }
    }

    pub const fn from_abi_u32(value: u32) -> Self {
        if value == 0 {
            ExecutionState::Complete
        } else {
            ExecutionState::Refining(value)
        }
    }
}

/// Ghost / prediction channel value. Distinct from ranked candidates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    pub text: String,
    pub confidence: f32,
    pub is_streaming: bool,
    pub accept_phrase: bool,
    pub accept_suffix: bool,
}

/// Foundation-free candidate row for Frame materialization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameCandidate {
    pub text: String,
    pub token: u64,
    pub source_label: Option<String>,
    pub is_slot_locked: bool,
    pub source_priority: u8,
    pub weight: f32,
}

/// Same-revision conservative / base Frame returned on the synchronous path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresentedFrame {
    pub frame_id: FrameId,
    pub composition_generation: CompositionGeneration,
    pub context_generation: ContextGeneration,
    pub execution_state: ExecutionState,
    pub preedit: Option<String>,
    pub preedit_cursor: usize,
    pub candidates: Vec<FrameCandidate>,
    pub commit: Option<String>,
    pub prediction: Option<Prediction>,
}

impl PresentedFrame {
    pub fn empty(frame_id: FrameId, composition_generation: CompositionGeneration) -> Self {
        Self {
            frame_id,
            composition_generation,
            context_generation: ContextGeneration(0),
            execution_state: ExecutionState::Complete,
            preedit: None,
            preedit_cursor: 0,
            candidates: Vec::new(),
            commit: None,
            prediction: None,
        }
    }
}

/// Visual commit focus (所见即所提).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VisualCommitFocus {
    StableSlot,
    SpeculativeSlot,
    GhostAdoption,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualCommitState {
    pub rendered_candidate_generation: u64,
    pub last_presented_frame_id: u64,
    pub animation_complete: bool,
}

impl VisualCommitState {
    pub const fn new(
        rendered_candidate_generation: u64,
        last_presented_frame_id: u64,
        animation_complete: bool,
    ) -> Self {
        Self {
            rendered_candidate_generation,
            last_presented_frame_id,
            animation_complete,
        }
    }

    pub fn commit_focus(&self, speculative_focused: bool) -> VisualCommitFocus {
        if self.animation_complete && speculative_focused {
            VisualCommitFocus::SpeculativeSlot
        } else {
            VisualCommitFocus::StableSlot
        }
    }

    pub fn ghost_commit_focus(&self, ghost_focused: bool) -> VisualCommitFocus {
        if ghost_focused {
            VisualCommitFocus::GhostAdoption
        } else {
            self.commit_focus(false)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct PresentedFrameAck {
    pub last_presented_frame_id: u64,
}

impl PresentedFrameAck {
    pub const fn new(last_presented_frame_id: u64) -> Self {
        Self {
            last_presented_frame_id,
        }
    }

    pub fn is_confirmed(&self) -> bool {
        self.last_presented_frame_id != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AckDecision {
    PresumePresented,
    FallbackPreviousFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct IntentionalFocusAck {
    pub delta_ms: u64,
    pub candidate_frame_is_latest: bool,
    pub has_pending_input: bool,
    pub frame_acked: bool,
    pub is_heuristic: bool,
}

impl IntentionalFocusAck {
    pub fn adjudicate(&self) -> AckDecision {
        if self.delta_ms >= 100 && !self.has_pending_input && self.candidate_frame_is_latest {
            AckDecision::PresumePresented
        } else {
            AckDecision::FallbackPreviousFrame
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct AckBreakdown {
    pub content_affecting: bool,
    pub candidate_navigating: bool,
    pub new_frame_emitted: bool,
}

impl AckBreakdown {
    pub const fn new(
        content_affecting: bool,
        candidate_navigating: bool,
        new_frame_emitted: bool,
    ) -> Self {
        Self {
            content_affecting,
            candidate_navigating,
            new_frame_emitted,
        }
    }

    pub fn is_broken(&self) -> bool {
        self.content_affecting || self.candidate_navigating || self.new_frame_emitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_state_abi_zero_is_complete() {
        assert_eq!(ExecutionState::Complete.as_abi_u32(), 0);
        assert_eq!(ExecutionState::from_abi_u32(0), ExecutionState::Complete);
        assert_eq!(
            ExecutionState::from_abi_u32(0b0011),
            ExecutionState::Refining(0b0011)
        );
    }

    #[test]
    fn g151_commit_focus_animation_boundary() {
        let completed = VisualCommitState::new(1, 1, true);
        assert_eq!(
            completed.commit_focus(true),
            VisualCommitFocus::SpeculativeSlot
        );
        let mid_anim = VisualCommitState::new(1, 1, false);
        assert_eq!(mid_anim.commit_focus(true), VisualCommitFocus::StableSlot);
        assert_eq!(
            mid_anim.ghost_commit_focus(true),
            VisualCommitFocus::GhostAdoption
        );
    }

    #[test]
    fn g153_three_region_adjudication() {
        let presume = IntentionalFocusAck {
            delta_ms: 120,
            candidate_frame_is_latest: true,
            has_pending_input: false,
            frame_acked: false,
            is_heuristic: true,
        };
        assert_eq!(presume.adjudicate(), AckDecision::PresumePresented);
        let blind = IntentionalFocusAck {
            delta_ms: 30,
            ..presume
        };
        assert_eq!(blind.adjudicate(), AckDecision::FallbackPreviousFrame);
    }

    #[test]
    fn empty_frame_is_complete_without_prediction() {
        let f = PresentedFrame::empty(FrameId(7), CompositionGeneration(3));
        assert_eq!(f.frame_id, FrameId(7));
        assert_eq!(f.execution_state, ExecutionState::Complete);
        assert!(f.prediction.is_none());
        assert!(f.candidates.is_empty());
    }
}
