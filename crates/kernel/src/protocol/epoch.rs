//! Timeline tokens — canonical definitions live in `auri-protocol`.

pub use auri_protocol::identities::{
    AppContextKey, CompositionConfigEpoch, CompositionGeneration, CompositionRevision, ConfigEpoch,
    ContextEpoch, ContextGeneration, ContinuationRequestId, CoreEpoch, EffectivePolicyEpoch,
    EventId, EventIdWindow, FocusGeneration, FrameId, IntentToken, ModelEpoch, MonotonicSeq,
    PrivacyEnvelope, Serial, SessionId, StateMachineVersion, EVENT_ID_DEDUP_WINDOW,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epochs_are_monotonic_and_value_semantics() {
        let core = CoreEpoch(41);
        assert_eq!(core.next(), CoreEpoch(42));
        assert_eq!(core, CoreEpoch(41));
        assert_eq!(core.as_u64(), 41);
        assert!(core < core.next());
    }

    #[test]
    fn all_time_axes_are_distinct_types() {
        let _core: CoreEpoch = CoreEpoch(0);
        let _intent: IntentToken = IntentToken(0);
        let _revision: CompositionRevision = CompositionRevision(0);
        let _cfg: ConfigEpoch = ConfigEpoch(0);
        let _model: ModelEpoch = ModelEpoch(0);
        let _ctx: ContextEpoch = ContextEpoch(0);
        let _focus: FocusGeneration = FocusGeneration(0);
        assert_eq!(
            _core.as_u64()
                + _intent.as_u64()
                + _revision.as_u64()
                + _cfg.as_u64()
                + _model.as_u64()
                + _ctx.as_u64()
                + _focus.as_u64(),
            0
        );
    }

    #[test]
    fn focus_generation_advances_independently() {
        let g = FocusGeneration(3);
        assert_eq!(g.next(), FocusGeneration(4));
    }

    #[test]
    fn composition_revision_is_u64_not_u16() {
        let big = CompositionRevision(70_000);
        assert_eq!(big.as_u64(), 70_000);
        assert_eq!(big.next(), CompositionRevision(70_001));
    }
}
