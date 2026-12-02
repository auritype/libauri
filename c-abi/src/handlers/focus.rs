//! 焦点 handler：`focus_impl` / `focus_ex_impl`。

use crate::abi::{
    auri_bool_t, auri_event_id_t, auri_focus_reason_t, auri_generation_t, auri_output_t,
    auri_runtime_t, auri_session_id_t, auri_status_t, auri_string_t, AURI_DISPO_CONSUMED,
    AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION, AURI_ERR_STALE,
    AURI_SUCCESS,
};
use crate::frame::{alloc_frame, read_auri_string, store_and_frame};
use crate::runtime::Runtime;
use kernel::foundation::trace::TraceId;

pub(crate) unsafe fn focus_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    focused: auri_bool_t,
    _reason: auri_focus_reason_t,
) -> *const auri_output_t {
    focus_impl_inner(rt, sid, event_id, focused, 0, 0)
}

pub(crate) unsafe fn focus_ex_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    focused: auri_bool_t,
    context_generation: auri_generation_t,
    platform_object_generation: auri_generation_t,
) -> *const auri_output_t {
    focus_impl_inner(
        rt,
        sid,
        event_id,
        focused,
        context_generation,
        platform_object_generation,
    )
}

unsafe fn focus_impl_inner(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    focused: auri_bool_t,
    context_generation: auri_generation_t,
    platform_object_generation: auri_generation_t,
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
    session.dispatch_host_ops_after_frame(sid);
    if focused != 0 {
        session.reload_config_if_changed();
        session.reset_availability_reconnect();
        // Runtime assembles ContextEvent::FocusIn (FocusGeneration is internal).
        // Frames paint Wrapper ContextGeneration. Drain stays on Session Actor.
        let gen = session.scheduler.focus_in().0;
        session.focus_generation = gen;
        let (stashed, _resync) = session.scheduler.stash_drain();
        if stashed.is_empty() {
            store_and_frame(session, sid)
        } else {
            session.accumulator.begin_frame();
            for se in stashed {
                session.scheduler.on_semantic_event(se, TraceId::new());
            }
            session.render_current(AURI_DISPO_CONSUMED, sid)
        }
    } else {
        session.scheduler.focus_out();
        session.discard_field_integrity();
        store_and_frame(session, sid)
    }
}

/// Optional identity for the next focus. Null fields are absent. Does not
/// change `auri_e_focus_ex`. An empty identity stays on FR-6.
pub(crate) unsafe fn set_app_identity_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    app_id: *const auri_string_t,
    process_name: *const auri_string_t,
    wm_class: *const auri_string_t,
    appimage: *const auri_string_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    let app_id = match optional_identity(app_id) {
        Ok(value) => value,
        Err(()) => return AURI_ERR_INVALID_ARG,
    };
    let process_name = match optional_identity(process_name) {
        Ok(value) => value,
        Err(()) => return AURI_ERR_INVALID_ARG,
    };
    let wm_class = match optional_identity(wm_class) {
        Ok(value) => value,
        Err(()) => return AURI_ERR_INVALID_ARG,
    };
    let appimage = match optional_identity(appimage) {
        Ok(value) => value,
        Err(()) => return AURI_ERR_INVALID_ARG,
    };
    session
        .scheduler
        .set_raw_app_identity_parts(app_id, process_name, wm_class, appimage);
    AURI_SUCCESS
}

pub(crate) unsafe fn set_mode_scope_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    scope: u32,
) -> *const auri_output_t {
    if rt.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    session.accumulator.begin_frame();
    if !session.scheduler.set_mode_scope_code(scope) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    session.render_passthrough(sid)
}

pub(crate) unsafe fn reload_app_identity_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    session.reload_app_identity();
    AURI_SUCCESS
}

fn optional_identity(value: *const auri_string_t) -> Result<Option<String>, ()> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = (unsafe { read_auri_string(value) }) else {
        return Err(());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}
