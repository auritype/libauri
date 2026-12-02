//! 文本输入 handler：`process_text_impl`。

use crate::abi::{
    auri_event_id_t, auri_output_t, auri_runtime_t, auri_session_id_t, auri_string_t,
    AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION,
};
use crate::frame::{alloc_frame, dispatch_and_frame, disposition_and_frame, read_auri_string};
use crate::runtime::Runtime;
use kernel::protocol::event::{CoreEvent, InputEvent};

pub(crate) unsafe fn process_text_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    _event_id: auri_event_id_t,
    text: *const auri_string_t,
) -> *const auri_output_t {
    if rt.is_null() {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.sessions.get_mut(&sid) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_SESSION);
    };
    if !session.accept_event_id(_event_id) {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let Some(text) = read_auri_string(text) else {
        return alloc_frame(AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    };
    let event = InputEvent::InsertText { text };

    // ★ Phase 1（Wrapper State Authority）：语义事件 Stash 窗口——
    //   stashing 期间 InsertText/DeleteBackward 入暂存，其余透传。
    if let Some(disposition) = session.scheduler.semantic_stash_window(&event) {
        return disposition_and_frame(session, disposition.as_i32(), sid);
    }

    dispatch_and_frame(session, |s| s.on_core_event(CoreEvent::Input(event)), sid)
}
