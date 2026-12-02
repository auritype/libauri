//! 能力变更 handler：`capability_changed_impl`。

use crate::abi::{
    auri_caps_t, auri_event_id_t, auri_output_t, auri_runtime_t, auri_session_id_t,
    AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION,
};
use crate::frame::{alloc_frame, store_and_frame};
use crate::runtime::Runtime;
use auri_capabilities::platform::CapabilitySnapshot;

pub(crate) unsafe fn capability_changed_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    caps: *const auri_caps_t,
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
    if !caps.is_null() {
        let levels = (*caps).levels;
        session.host.caps = levels;
        session.host.cap_revision += 1;
        session.publish_platform_caps(CapabilitySnapshot::from_abi_levels(
            &levels,
            session.host.cap_revision,
        ));
        session.refresh_continuation_host_profile();
    }
    store_and_frame(session, sid)
}
