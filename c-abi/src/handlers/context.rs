//! 上下文/环境 handler：surrounding_text / selection / content_type。

use crate::abi::{
    auri_event_id_t, auri_input_hint_t, auri_input_purpose_t, auri_len_t, auri_output_t,
    auri_runtime_t, auri_session_id_t, auri_string_t, auri_text_direction_t, AURI_DISPO_CONSUMED,
    AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION, AURI_ERR_STALE,
};
use crate::frame::{alloc_frame, dispatch_and_frame, read_auri_string, store_and_frame};
use crate::runtime::Runtime;
use kernel::foundation::trace::TraceId;
use kernel::protocol::event::InputEvent;

pub(crate) unsafe fn surrounding_text_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    text: *const auri_string_t,
    cursor: auri_len_t,
    anchor: auri_len_t,
) -> *const auri_output_t {
    if rt.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    if !session.accept_event_id(event_id) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    session.dispatch_host_ops_after_frame(sid);
    let Some(text) = read_auri_string(text) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    };
    session.apply_surrounding_observation(text, cursor, anchor);
    store_and_frame(session, sid)
}

pub(crate) unsafe fn selection_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    start: auri_len_t,
    end: auri_len_t,
) -> *const auri_output_t {
    if rt.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    if start > end {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    if !session.accept_event_id(event_id) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    session.dispatch_host_ops_after_frame(sid);
    if session.apply_selection_observation(start, end) {
        return store_and_frame(session, sid);
    }
    session.accumulator.begin_frame();
    let consumed = session.scheduler.on_semantic_event(
        InputEvent::SelectRange {
            start: start as usize,
            end: end as usize,
        },
        TraceId::new(),
    );
    let disposition = if consumed {
        AURI_DISPO_CONSUMED
    } else {
        AURI_DISPO_PASSED_THROUGH
    };
    session.render_current(disposition, sid)
}

pub(crate) unsafe fn content_type_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    hint: auri_input_hint_t,
    purpose: auri_input_purpose_t,
    dir: auri_text_direction_t,
) -> *const auri_output_t {
    content_type_inner(rt, sid, event_id, hint, purpose, dir, 0, 0)
}

pub(crate) unsafe fn content_type_ex_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    hint: auri_input_hint_t,
    purpose: auri_input_purpose_t,
    dir: auri_text_direction_t,
    context_generation: crate::abi::auri_generation_t,
    platform_object_generation: crate::abi::auri_generation_t,
) -> *const auri_output_t {
    content_type_inner(
        rt,
        sid,
        event_id,
        hint,
        purpose,
        dir,
        context_generation,
        platform_object_generation,
    )
}

unsafe fn content_type_inner(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    hint: auri_input_hint_t,
    purpose: auri_input_purpose_t,
    dir: auri_text_direction_t,
    context_generation: crate::abi::auri_generation_t,
    platform_object_generation: crate::abi::auri_generation_t,
) -> *const auri_output_t {
    if rt.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    if !session.accept_event_id(event_id) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    if !session.accept_context_generation(context_generation) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_STALE);
    }
    if !session.accept_platform_object_generation(platform_object_generation) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_STALE);
    }
    session.host.content_type = Some((hint, purpose, dir));
    let safety = kernel::runtime::ingress::assemble_platform_safety(hint);
    let event = kernel::runtime::ingress::assemble_content_type(hint, purpose);
    let _ = session
        .scheduler
        .on_core_event(kernel::protocol::event::CoreEvent::Context(safety));
    dispatch_and_frame(
        session,
        |s| s.on_core_event(kernel::protocol::event::CoreEvent::Context(event)),
        sid,
    )
}
