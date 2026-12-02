//! Compensation — Host Mutation failure only (not key/Enhancement rollback).
//!
//! Amendment 0001 / INV-21: compensation applies solely to Host effects.
//! It MUST NOT invent `PassedThrough`, rewrite established Composition facts,
//! or blindly resend a non-idempotent commit.
//!
//! `retry_attempt ≤ 1`. If idempotence, non-application, or context equality
//! cannot be proven → FailClosedReset.
//!
//! Platform Protocol Binding default-hard-limit is 32 in-flight H per Session.

use crate::protocol::event::CompensationEvent;
use crate::state::Command;

/// Default-hard-limit: in-flight Host Mutations per Session (INV-10).
/// At the limit, Runtime stops issuing H and reconciles. It MUST NOT evict
/// an unfinished binding and report success.
pub const PROTOCOL_BINDING_LIMIT: usize = 32;

/// Host Mutation hard timeout (INV-21). No terminal evidence → Unknown.
/// Same bound as Reconciliation; the machines are sequential, not concurrent.
pub const HOST_OP_TIMEOUT_MS: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOpKind {
    /// delete_surrounding / set_selection / set_composing_region
    Idempotent,
    /// Frame-contained commit. Never blindly resent. Not an H serial.
    Commit,
}

/// Payload for a post-return H callback. Exact retry uses this record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMutation {
    DeleteSurrounding { before: u32, after: u32 },
    SetSelection { start: u32, end: u32 },
    SetComposingRegion { start: u32, end: u32 },
}

impl HostMutation {
    pub fn from_command(cmd: &Command) -> Option<Self> {
        match cmd {
            Command::DeleteSurrounding { before, after } => Some(Self::DeleteSurrounding {
                before: *before,
                after: *after,
            }),
            Command::SetSelection { start, end } => Some(Self::SetSelection {
                start: *start,
                end: *end,
            }),
            Command::SetComposingRegion { start, end } => Some(Self::SetComposingRegion {
                start: *start,
                end: *end,
            }),
            _ => None,
        }
    }

    /// SetSelection needs mutable selection; SetComposingRegion has no ABI domain.
    /// UNKNOWN ≠ issue (SEM-CAP-01). DeleteSurrounding is the IBus-ready H.
    pub fn requires_optional_host_capability(self) -> bool {
        matches!(
            self,
            Self::SetSelection { .. } | Self::SetComposingRegion { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingHostOp {
    pub serial: u64,
    pub mutation: HostMutation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostOperationRecord {
    pub serial: u64,
    pub captured_epoch: u64,
    pub kind: HostOpKind,
    pub retry_attempt: u8,
    pub secret: bool,
    pub mutation: Option<HostMutation>,
    /// Wall-ms when the H callback returned Submitted. None = not yet issued.
    pub issued_at_ms: Option<u64>,
}

/// Submitted idempotent H with no Observed/Rejected within the hard bound.
pub fn host_op_timed_out(record: &HostOperationRecord, now_ms: u64) -> bool {
    if record.kind != HostOpKind::Idempotent {
        return false;
    }
    let Some(issued) = record.issued_at_ms else {
        return false;
    };
    now_ms.saturating_sub(issued) >= HOST_OP_TIMEOUT_MS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompensationDecision {
    /// Retry the exact same serial once. Kernel does not resend H here.
    RetrySameSerial,
    /// Enter Reconciliation reobserve. No Composition write.
    Reobserve,
    /// Diagnostic drop. No Composition write.
    Drop,
    /// Cannot prove a safe alternative → FailClosedReset.
    FailClosedReset,
    Ignore,
}

/// Decide compensation. Does not write CoreState and does not call the Reducer.
pub fn compensate(
    record: Option<&HostOperationRecord>,
    event: &CompensationEvent,
    session_secret: bool,
) -> CompensationDecision {
    match event {
        CompensationEvent::DropDiagnosed { .. } => CompensationDecision::Drop,
        CompensationEvent::DirectInsertRequested { .. } => {
            // Alternative insertion requires proven Host context equality.
            CompensationDecision::FailClosedReset
        }
        CompensationEvent::ReplayRequested => replay(record, session_secret),
    }
}

fn replay(record: Option<&HostOperationRecord>, session_secret: bool) -> CompensationDecision {
    if session_secret {
        return CompensationDecision::FailClosedReset;
    }
    let Some(record) = record else {
        return CompensationDecision::FailClosedReset;
    };
    if record.secret {
        return CompensationDecision::FailClosedReset;
    }
    if record.kind != HostOpKind::Idempotent {
        return CompensationDecision::FailClosedReset;
    }
    if record.retry_attempt >= 1 {
        return CompensationDecision::FailClosedReset;
    }
    CompensationDecision::RetrySameSerial
}

/// H callback non-SUCCESS or `HostOperationOutcome { success: false }`.
/// Unknown serial is Ignore — never FailClosedReset a session on a stray reject.
pub fn compensate_host_rejection(
    record: Option<&HostOperationRecord>,
    serial: u64,
    session_secret: bool,
) -> CompensationDecision {
    match record {
        Some(r) if r.serial == serial => {
            compensate(Some(r), &CompensationEvent::ReplayRequested, session_secret)
        }
        _ => CompensationDecision::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idempotent() -> HostOperationRecord {
        HostOperationRecord {
            serial: 3,
            captured_epoch: 8,
            kind: HostOpKind::Idempotent,
            retry_attempt: 0,
            secret: false,
            mutation: Some(HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            }),
            issued_at_ms: None,
        }
    }

    #[test]
    fn drop_diagnosed_does_not_reset() {
        let d = compensate(
            Some(&idempotent()),
            &CompensationEvent::DropDiagnosed {
                reason: "gap".into(),
            },
            false,
        );
        assert_eq!(d, CompensationDecision::Drop);
    }

    #[test]
    fn direct_insert_without_proof_is_fail_closed() {
        let d = compensate(
            Some(&idempotent()),
            &CompensationEvent::DirectInsertRequested {
                text: "你好".into(),
            },
            false,
        );
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn replay_without_record_is_fail_closed() {
        let d = compensate(None, &CompensationEvent::ReplayRequested, false);
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn replay_commit_is_never_blindly_resent() {
        let mut rec = idempotent();
        rec.kind = HostOpKind::Commit;
        let d = compensate(Some(&rec), &CompensationEvent::ReplayRequested, false);
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn replay_idempotent_once() {
        let rec = idempotent();
        let d = compensate(Some(&rec), &CompensationEvent::ReplayRequested, false);
        assert_eq!(d, CompensationDecision::RetrySameSerial);
        let mut rec = rec;
        rec.retry_attempt = 1;
        let d = compensate(Some(&rec), &CompensationEvent::ReplayRequested, false);
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn secret_is_non_retryable() {
        let d = compensate(
            Some(&idempotent()),
            &CompensationEvent::ReplayRequested,
            true,
        );
        assert_eq!(d, CompensationDecision::FailClosedReset);
        let mut rec = idempotent();
        rec.secret = true;
        let d = compensate(Some(&rec), &CompensationEvent::ReplayRequested, false);
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn rejection_matching_serial_retries_once() {
        let rec = idempotent();
        let d = compensate_host_rejection(Some(&rec), 3, false);
        assert_eq!(d, CompensationDecision::RetrySameSerial);
        let mut rec = rec;
        rec.retry_attempt = 1;
        let d = compensate_host_rejection(Some(&rec), 3, false);
        assert_eq!(d, CompensationDecision::FailClosedReset);
    }

    #[test]
    fn rejection_unknown_serial_is_ignore() {
        let rec = idempotent();
        assert_eq!(
            compensate_host_rejection(Some(&rec), 99, false),
            CompensationDecision::Ignore
        );
        assert_eq!(
            compensate_host_rejection(None, 3, false),
            CompensationDecision::Ignore
        );
    }

    #[test]
    fn protocol_binding_limit_is_thirty_two() {
        assert_eq!(PROTOCOL_BINDING_LIMIT, 32);
    }

    #[test]
    fn selection_and_region_require_optional_capability() {
        assert!(!HostMutation::DeleteSurrounding {
            before: 1,
            after: 0
        }
        .requires_optional_host_capability());
        assert!(HostMutation::SetSelection { start: 0, end: 1 }.requires_optional_host_capability());
        assert!(HostMutation::SetComposingRegion { start: 0, end: 1 }
            .requires_optional_host_capability());
    }

    #[test]
    fn unissued_or_commit_does_not_time_out() {
        let rec = idempotent();
        assert!(!host_op_timed_out(&rec, 1_000));
        let mut commit = rec;
        commit.kind = HostOpKind::Commit;
        commit.issued_at_ms = Some(0);
        assert!(!host_op_timed_out(&commit, HOST_OP_TIMEOUT_MS));
    }

    #[test]
    fn submitted_h_times_out_at_hard_bound() {
        let mut rec = idempotent();
        rec.issued_at_ms = Some(1_000);
        assert!(!host_op_timed_out(&rec, 1_199));
        assert!(host_op_timed_out(&rec, 1_200));
    }
}
