//! 物理按键 handler：`process_key_impl`。

use crate::abi::shim::keymap::keysym_to_key_char;
use crate::abi::{
    auri_bool_t, auri_event_id_t, auri_modifier_t, auri_output_t, auri_runtime_t,
    auri_session_id_t, AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION,
    AURI_MOD_ALT, AURI_MOD_CAPS_LOCK, AURI_MOD_CONTROL, AURI_MOD_META, AURI_MOD_SHIFT,
};
use crate::frame::{alloc_frame, dispatch_and_frame, disposition_and_frame};
use crate::runtime::Runtime;
use kernel::protocol::event::{CoreEvent, KeyModifiers};
use kernel::runtime::ingress::assemble_key;
use tracing::debug;

/// process_key：物理键 → CoreEvent::Key → Scheduler → 聚合帧。
///
/// 前置 Focus Stash 窗口检查（§4.6 规则 9）：stashing 期间可语义化无修饰键入
/// 暂存至环形缓冲，其余透传；不在窗口内则走正常归约。
pub(crate) unsafe fn process_key_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    _event_id: auri_event_id_t,
    keycode: u32,
    modifiers: auri_modifier_t,
    is_press: auri_bool_t,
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

    // Runtime 组装 CoreEvent::Key（稀疏 ABI → 协议载体；不导出九族入口）
    let key = assemble_key(
        keysym_to_key_char(keycode),
        keycode,
        keycode,
        KeyModifiers {
            ctrl: modifiers & AURI_MOD_CONTROL != 0,
            alt: modifiers & AURI_MOD_ALT != 0,
            shift: modifiers & AURI_MOD_SHIFT != 0,
            super_key: modifiers & AURI_MOD_META != 0,
            caps_lock: modifiers & AURI_MOD_CAPS_LOCK != 0,
        },
        is_press == 0,
    );

    // ★ Phase 1（Wrapper State Authority）：Focus Stash 窗口由 Core 裁决——
    //   stashing 期间可语义化无修饰键入暂存（STASH），其余透传；
    //   不在窗口内 → 正常归约。
    if let Some(disposition) = session.scheduler.key_stash_window(&key) {
        return disposition_and_frame(session, disposition.as_i32(), sid);
    }

    let before_width = session.scheduler.config().output.punct_width;
    let before_script = session.scheduler.config().output.output_script;
    let before_direct = session.scheduler.store().get().is_direct();
    let out = dispatch_and_frame(session, |s| s.on_core_event(CoreEvent::Key(key)), sid);
    let after_direct = session.scheduler.store().get().is_direct();
    if before_direct != after_direct {
        debug!(
            "[shift-debug] mode toggled: direct={before_direct}→{after_direct} keycode={keycode} is_press={}",
            is_press == 1
        );
    }
    session.persist_output_policy_if_changed(before_width, before_script);
    out
}
