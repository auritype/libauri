//! 候选操作 handler：selected / page / deleted。

use crate::abi::{
    auri_event_id_t, auri_output_t, auri_runtime_t, auri_session_id_t, AURI_DISPO_PASSED_THROUGH,
    AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION,
};
use crate::frame::{alloc_frame, dispatch_and_frame};
use crate::runtime::Runtime;
use kernel::protocol::event::{CommandEvent, CoreEvent};

pub(crate) unsafe fn candidate_selected_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    index: u32,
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
    session.host.candidate_action = Some((0, index as i32));
    // SEM-CAND-01：按绝对索引选择候选 → CommandEvent → reduce_select → Commit
    dispatch_and_frame(
        session,
        |s| {
            s.on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                index: index as usize,
            }))
        },
        sid,
    )
}

pub(crate) unsafe fn candidate_page_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    direction: i32,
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
    session.host.candidate_action = Some((1, direction));
    // §4 不变量：direction == 0 非法 → AURI_ERR_INVALID_ARG
    if direction == 0 {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    dispatch_and_frame(
        session,
        |s| {
            s.on_core_event(CoreEvent::Command(CommandEvent::FlipCandidatePage {
                delta: direction,
            }))
        },
        sid,
    )
}

pub(crate) unsafe fn candidate_deleted_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    index: u32,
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
    session.host.candidate_action = Some((2, index as i32));
    // SEM-CAND-01：删除用户词（remove_user_word；删除后不重解码，候选窗口随后刷新）
    dispatch_and_frame(
        session,
        |s| {
            s.on_core_event(CoreEvent::Command(CommandEvent::DeleteCandidate {
                index: index as usize,
            }))
        },
        sid,
    )
}

pub(crate) unsafe fn suggestion_selected_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    slot_index: u32,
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
    if slot_index >= 5 {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    dispatch_and_frame(
        session,
        |s| {
            s.on_core_event(CoreEvent::Command(CommandEvent::SelectSuggestion {
                index: slot_index as usize,
            }))
        },
        sid,
    )
}
