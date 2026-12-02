//! G15 呈现裁决类型 — canonical definitions live in `auri-protocol`.

pub use auri_protocol::frames::{
    AckBreakdown, AckDecision, ExecutionState, FrameCandidate, IntentionalFocusAck, Prediction,
    PresentedFrame, PresentedFrameAck, VisualCommitFocus, VisualCommitState,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g151_commit_focus_animation_boundary() {
        let completed = VisualCommitState::new(1, 1, true);
        assert_eq!(
            completed.commit_focus(true),
            VisualCommitFocus::SpeculativeSlot
        );
        let mid_anim = VisualCommitState::new(1, 1, false);
        assert_eq!(mid_anim.commit_focus(true), VisualCommitFocus::StableSlot);
    }

    #[test]
    fn p5_ghost_commit_focus_adoption() {
        let vc = VisualCommitState::new(1, 1, false);
        assert_eq!(
            vc.ghost_commit_focus(true),
            VisualCommitFocus::GhostAdoption,
            "Ghost 采纳 → GhostAdoption（动画未完成亦然）"
        );
        assert_eq!(
            vc.ghost_commit_focus(false),
            VisualCommitFocus::StableSlot,
            "未采纳 → StableSlot"
        );
    }

    #[test]
    fn g152_no_ack_falls_back_conservatively() {
        assert!(!PresentedFrameAck::new(0).is_confirmed());
        assert!(PresentedFrameAck::new(42).is_confirmed());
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
            candidate_frame_is_latest: true,
            has_pending_input: false,
            frame_acked: false,
            is_heuristic: true,
        };
        assert_eq!(blind.adjudicate(), AckDecision::FallbackPreviousFrame);

        let mid = IntentionalFocusAck {
            delta_ms: 75,
            candidate_frame_is_latest: true,
            has_pending_input: false,
            frame_acked: false,
            is_heuristic: true,
        };
        assert_eq!(mid.adjudicate(), AckDecision::FallbackPreviousFrame);

        let inflight = IntentionalFocusAck {
            candidate_frame_is_latest: false,
            ..presume
        };
        assert_eq!(inflight.adjudicate(), AckDecision::FallbackPreviousFrame);
        assert!(presume.is_heuristic);
    }

    #[test]
    fn g154_g155_breakdown_mask() {
        assert!(!AckBreakdown::new(false, false, false).is_broken());
        assert!(AckBreakdown::new(true, false, false).is_broken());
        assert!(AckBreakdown::new(false, true, false).is_broken());
        assert!(AckBreakdown::new(false, false, true).is_broken());
    }
}
