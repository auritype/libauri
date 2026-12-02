//! Session-local identities and timeline tokens.
//!
//! Identity families are not interchangeable:
//! `EventId` ≠ `Serial` ≠ `FrameId` ≠ `Generation` ≠ `Epoch` ≠ timestamp.

use serde::{Deserialize, Serialize};

macro_rules! impl_counter {
    ($ty:ty) => {
        impl $ty {
            /// Monotonic increment (value semantics; does not mutate `self`).
            pub const fn next(self) -> Self {
                Self(self.0.wrapping_add(1))
            }

            pub const fn as_u64(self) -> u64 {
                self.0
            }

            pub const fn eq_u64(self, other: u64) -> bool {
                self.0 == other
            }
        }
    };
}

/// Runtime-issued session identity (create → destroy).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SessionId(pub u64);
impl_counter!(SessionId);

/// Wrapper-issued ingress identity: `(session_uid, frontend_instance_id, monotonic_event_seq)`.
///
/// Scalar `event_id` on the ABI is the session-local sequence. Runtime validates
/// monotonicity with a bounded dedupe window. Not a version, generation, epoch,
/// or host-operation serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct EventId {
    pub session_uid: u64,
    pub frontend_instance_id: u64,
    pub monotonic_event_seq: u64,
}

impl EventId {
    pub const fn new(
        session_uid: u64,
        frontend_instance_id: u64,
        monotonic_event_seq: u64,
    ) -> Self {
        Self {
            session_uid,
            frontend_instance_id,
            monotonic_event_seq,
        }
    }

    pub const fn seq(self) -> u64 {
        self.monotonic_event_seq
    }

    /// Reject a later EventId whose sequence regresses on the same frontend.
    pub const fn rejects_regression(self, later: EventId) -> bool {
        self.session_uid == later.session_uid
            && self.frontend_instance_id == later.frontend_instance_id
            && later.monotonic_event_seq != 0
            && later.monotonic_event_seq < self.monotonic_event_seq
    }
}

/// Per-session ingress bound: how far a new seq may jump ahead of high-water.
/// Matches the Session Actor mailbox capacity.
pub const EVENT_ID_DEDUP_WINDOW: u64 = 64;

/// Bounded EventId deduplication window (Runtime, not Wrapper).
///
/// Zero seq skips validation (reduced profile). Duplicate or regression
/// (`seq <= high-water`) is rejected. A jump larger than
/// [`EVENT_ID_DEDUP_WINDOW`] is rejected. A new `frontend_instance_id`
/// resets the window (Wrapper restart).
#[derive(Debug, Clone, Default)]
pub struct EventIdWindow {
    frontend_instance_id: u64,
    high_water: u64,
}

impl EventIdWindow {
    pub const fn new() -> Self {
        Self {
            frontend_instance_id: 0,
            high_water: 0,
        }
    }

    /// Accept or reject one ingress EventId. Does not allocate.
    pub fn accept(&mut self, id: EventId) -> bool {
        let seq = id.monotonic_event_seq;
        if seq == 0 {
            return true;
        }
        if self.high_water != 0 && id.frontend_instance_id != self.frontend_instance_id {
            *self = Self {
                frontend_instance_id: id.frontend_instance_id,
                high_water: 0,
            };
        }
        if self.high_water == 0 {
            self.frontend_instance_id = id.frontend_instance_id;
            self.high_water = seq;
            return true;
        }
        if seq <= self.high_water {
            return false;
        }
        if seq - self.high_water > EVENT_ID_DEDUP_WINDOW {
            return false;
        }
        self.high_water = seq;
        true
    }
}

/// Runtime-issued host-operation sequence, local to the current Epoch.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Serial(pub u64);
impl_counter!(Serial);

/// Presentation frame identity. Never regresses or reuses values within a Session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct FrameId(pub u64);
impl_counter!(FrameId);

/// Runtime event ordering / replay / diagnostics. Not `CompositionGeneration`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CoreEpoch(pub u64);
impl_counter!(CoreEpoch);

/// Continuous-input intent identity.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct IntentToken(pub u64);
impl_counter!(IntentToken);

/// Semantic edit revision within one Intent. Protocol Fence dimension is u64 (N5).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CompositionRevision(pub u64);
impl_counter!(CompositionRevision);

/// Composition-semantic configuration generation that produced this composition.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CompositionConfigEpoch(pub u64);
impl_counter!(CompositionConfigEpoch);

/// User-preference configuration generation (`ConfigSnapshot`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ConfigEpoch(pub u64);
impl_counter!(ConfigEpoch);

/// Model generation (N-gram / Neural). Cross-generation caches must invalidate.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ModelEpoch(pub u64);
impl_counter!(ModelEpoch);

/// Runtime-issued revision for every accepted ContextMirror publication.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ContextEpoch(pub u64);
impl_counter!(ContextEpoch);

/// Runtime-issued generation after an accepted hard Focus boundary.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct FocusGeneration(pub u64);
impl_counter!(FocusGeneration);

/// ABI-visible composition semantic generation. Issued by Runtime; never `CoreEpoch`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct CompositionGeneration(pub u64);
impl_counter!(CompositionGeneration);

/// Host-context generation observed and issued by the Wrapper. Never decreases.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ContextGeneration(pub u64);
impl_counter!(ContextGeneration);

/// Effective-policy generation captured for Admission comparison.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct EffectivePolicyEpoch(pub u64);
impl_counter!(EffectivePolicyEpoch);

/// Session-local continuation-hold request identity.
///
/// Allocated once per continuation request; a terminal result is accepted only
/// for the currently requesting ticket. Monotonic within one Session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ContinuationRequestId(pub u64);
impl_counter!(ContinuationRequestId);

/// Session-local frame order within one generation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct MonotonicSeq(pub u64);
impl_counter!(MonotonicSeq);

/// Version of transition, guard-priority, and Effect semantics used for replay.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct StateMachineVersion(pub u32);

/// Mandatory data-flow policy. Secret cannot be weakened by Hard Config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PrivacyEnvelope {
    #[default]
    Normal,
    Restricted,
    Secret,
}

impl PrivacyEnvelope {
    pub const fn is_secret(self) -> bool {
        matches!(self, PrivacyEnvelope::Secret)
    }

    pub const fn forbids_network(self) -> bool {
        matches!(self, PrivacyEnvelope::Restricted | PrivacyEnvelope::Secret)
    }

    pub const fn forbids_learning(self) -> bool {
        matches!(self, PrivacyEnvelope::Secret)
    }

    /// Restrictive meet: a stronger envelope always wins.
    pub const fn meet(self, other: Self) -> Self {
        use PrivacyEnvelope::*;
        match (self, other) {
            (Secret, _) | (_, Secret) => Secret,
            (Restricted, _) | (_, Restricted) => Restricted,
            (Normal, Normal) => Normal,
        }
    }

    pub const fn is_at_least_as_restrictive_as(self, other: Self) -> bool {
        self.rank() >= other.rank()
    }

    const fn rank(self) -> u8 {
        match self {
            PrivacyEnvelope::Normal => 0,
            PrivacyEnvelope::Restricted => 1,
            PrivacyEnvelope::Secret => 2,
        }
    }
}

/// Application-context partition. Sessions do not share history across keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppContextKey {
    pub profile_id: u64,
    pub frontend_instance_id: u64,
    pub seat_id: u64,
    pub application_id: String,
    pub field_scope: String,
    pub privacy_envelope: PrivacyEnvelope,
}

impl Default for AppContextKey {
    fn default() -> Self {
        Self {
            profile_id: 0,
            frontend_instance_id: 0,
            seat_id: 0,
            application_id: String::new(),
            field_scope: String::new(),
            privacy_envelope: PrivacyEnvelope::Normal,
        }
    }
}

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
    fn composition_revision_is_u64_not_u16() {
        let big = CompositionRevision(70_000);
        assert_eq!(big.as_u64(), 70_000);
        assert_eq!(big.next(), CompositionRevision(70_001));
    }

    #[test]
    fn event_id_rejects_regression_on_same_frontend() {
        let a = EventId::new(1, 9, 10);
        let regress = EventId::new(1, 9, 9);
        let advance = EventId::new(1, 9, 11);
        let other_fe = EventId::new(1, 8, 1);
        assert!(a.rejects_regression(regress));
        assert!(!a.rejects_regression(advance));
        assert!(!a.rejects_regression(other_fe));
        assert!(!a.rejects_regression(EventId::new(1, 9, 0)));
    }

    #[test]
    fn event_id_window_rejects_duplicate_and_regression() {
        let mut w = EventIdWindow::new();
        assert!(w.accept(EventId::new(1, 9, 10)));
        assert!(!w.accept(EventId::new(1, 9, 10)));
        assert!(!w.accept(EventId::new(1, 9, 9)));
        assert!(w.accept(EventId::new(1, 9, 11)));
        assert!(w.accept(EventId::new(1, 9, 0)));
        assert!(w.accept(EventId::new(1, 9, 0)));
    }

    #[test]
    fn event_id_window_rejects_jump_beyond_bound() {
        let mut w = EventIdWindow::new();
        assert!(w.accept(EventId::new(1, 9, 1)));
        assert!(!w.accept(EventId::new(1, 9, 1 + EVENT_ID_DEDUP_WINDOW + 1)));
        assert!(w.accept(EventId::new(1, 9, 1 + EVENT_ID_DEDUP_WINDOW)));
    }

    #[test]
    fn event_id_window_resets_on_frontend_restart() {
        let mut w = EventIdWindow::new();
        assert!(w.accept(EventId::new(1, 9, 40)));
        assert!(!w.accept(EventId::new(1, 9, 1)));
        assert!(w.accept(EventId::new(1, 10, 1)));
        assert!(w.accept(EventId::new(1, 10, 2)));
    }

    #[test]
    fn privacy_envelope_meet_is_restrictive() {
        assert_eq!(
            PrivacyEnvelope::Normal.meet(PrivacyEnvelope::Secret),
            PrivacyEnvelope::Secret
        );
        assert!(PrivacyEnvelope::Secret.is_at_least_as_restrictive_as(PrivacyEnvelope::Restricted));
        assert!(PrivacyEnvelope::Restricted.forbids_network());
        assert!(!PrivacyEnvelope::Restricted.forbids_learning());
        assert!(PrivacyEnvelope::Secret.forbids_learning());
    }

    #[test]
    fn composition_generation_is_distinct_from_core_epoch() {
        let _gen: CompositionGeneration = CompositionGeneration(1);
        let _epoch: CoreEpoch = CoreEpoch(1);
        assert_eq!(_gen.as_u64(), _epoch.as_u64());
    }
}
