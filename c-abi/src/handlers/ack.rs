//! ACK / Host Outcome handler.
//!
//! Serial table stays in C-ABI `HostCommand`. After validation, Runtime
//! OutcomeTransition receives Observed / Rejected / Unknown / presented-frame
//! evidence. Unknown is Reconciliation, not a flattened reject.

use crate::abi::{
    auri_host_outcome_t, auri_output_t, auri_presented_frame_t, auri_runtime_t, auri_serial_t,
    auri_session_id_t, auri_status_t, AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG,
    AURI_ERR_INVALID_SESSION, AURI_ERR_STALE, AURI_HOST_OP_OBSERVED, AURI_HOST_OP_REJECTED,
    AURI_SUCCESS,
};
use crate::frame::{alloc_frame, store_and_frame};
use crate::runtime::Runtime;
use kernel::runtime::ingress::{assemble_host_outcome, assemble_presented_frame};

pub(crate) unsafe fn ack_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    serial: auri_serial_t,
    result: auri_status_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    session.dispatch_host_ops_after_frame(sid);
    let state = if result == AURI_SUCCESS {
        AURI_HOST_OP_OBSERVED
    } else {
        AURI_HOST_OP_REJECTED
    };
    let st = session.host_cmd.ack(serial, result);
    if st == AURI_SUCCESS {
        if let Some(event) = assemble_host_outcome(serial as u64, state).into_event() {
            let _ = session.scheduler.on_core_event(event);
        }
    }
    st
}

pub(crate) unsafe fn host_outcome_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    outcome: *const auri_host_outcome_t,
) -> auri_status_t {
    if rt.is_null() || outcome.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let o = &*outcome;
    if (o.size as usize) < core::mem::size_of::<auri_host_outcome_t>() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    if !session.accept_event_id(o.event_id) {
        return AURI_ERR_INVALID_ARG;
    }
    if !session.accept_platform_object_generation(o.platform_object_generation) {
        return AURI_ERR_STALE;
    }
    session.dispatch_host_ops_after_frame(sid);
    let assembled = assemble_host_outcome(o.serial as u64, o.state);
    let st = session.host_cmd.complete(
        o.serial,
        o.expected_composition_generation,
        o.state,
        o.reason,
    );
    if st == AURI_SUCCESS {
        if let Some(event) = assembled.into_event() {
            let _ = session.scheduler.on_core_event(event);
        }
    }
    st
}

pub(crate) unsafe fn presented_frame_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    obs: *const auri_presented_frame_t,
) -> *const auri_output_t {
    if rt.is_null() || obs.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let o = &*obs;
    if (o.size as usize) < core::mem::size_of::<auri_presented_frame_t>() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    if !session.accept_event_id(o.event_id) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    if !session.accept_context_generation(o.context_generation) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_STALE);
    }
    if !session.accept_platform_object_generation(o.platform_object_generation) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_STALE);
    }
    session.dispatch_host_ops_after_frame(sid);
    if let Some(event) = assemble_presented_frame(o.frame_id, o.event_id, o.evidence).into_event() {
        let _ = session.scheduler.on_core_event(event);
    }
    store_and_frame(session, sid)
}
