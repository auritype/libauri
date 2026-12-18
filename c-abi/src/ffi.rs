//! FFI 入口点 —— 所有 `#[no_mangle] pub unsafe extern "C" fn` 导出。
//!
//! 每个入口点以 `no_unwind!` 包裹（§2：panic 不得跨 FFI 边界），
//! 委托给 `handlers::` 或 `runtime::` 的具体实现。

use core::ffi::{c_char, c_void};

use crate::abi::{
    auri_bool_t, auri_caps_t, auri_change_cause_t, auri_event_id_t, auri_event_meta_t,
    auri_focus_reason_t, auri_host_callbacks_t, auri_host_outcome_t, auri_input_hint_t,
    auri_input_purpose_t, auri_len_t, auri_modifier_t, auri_output_t, auri_presented_frame_t,
    auri_rect_t, auri_runtime_t, auri_serial_t, auri_session_id_t, auri_session_params_t,
    auri_status_t, auri_string_t, auri_text_direction_t, AURI_ABI_VERSION, AURI_ERR_INTERNAL,
    AURI_ERR_UNAVAILABLE,
};

// =============================================================================
// Version & ABI Governance
// =============================================================================

/// Return the frozen C-ABI major contract version (`AURI_ABI_VERSION`).
/// Hosts (Python ctypes, Fcitx5 C++, Android JNI, iOS Swift, Windows TSF) should
/// assert equality at load time to detect ABI drift early.
#[no_mangle]
pub extern "C" fn auri_abi_version() -> u32 {
    AURI_ABI_VERSION
}

/// Return a static NUL-terminated UTF-8 library version string (SemVer).
#[no_mangle]
pub extern "C" fn auri_library_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

#[cfg(test)]
mod version_ffi_tests {
    use super::*;
    use core::ffi::CStr;

    #[test]
    fn abi_and_library_version_are_populated() {
        assert_eq!(auri_abi_version(), AURI_ABI_VERSION);
        let cstr = unsafe { CStr::from_ptr(auri_library_version()) };
        assert_eq!(cstr.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    }
}
use crate::frame::oom_frame;
use crate::handlers;
use crate::runtime;
use crate::util::no_unwind;

// =============================================================================
// Credential FFI — empty shells (ADR-0019)
// =============================================================================
//
// `libauri` never touches Secret Service / the network stack. The exported symbols
// stay (single-package constant ABI) but always report `AURI_ERR_UNAVAILABLE`.
// Keys are written by the preference page through the optional
// `auritype-cloud-helper credential …` stdin subcommands.
// TODO(prefs-migrate): preference UI must stop calling these and use the helper.

/// Stub: always `AURI_ERR_UNAVAILABLE` (credentials live in `auritype-cloud-helper`).
#[no_mangle]
pub unsafe extern "C" fn auri_credential_store(
    _provider_data: *const u8,
    _provider_len: auri_len_t,
    _secret_data: *const u8,
    _secret_len: auri_len_t,
) -> auri_status_t {
    AURI_ERR_UNAVAILABLE
}

/// Stub: always `AURI_ERR_UNAVAILABLE`.
#[no_mangle]
pub unsafe extern "C" fn auri_credential_delete(
    _provider_data: *const u8,
    _provider_len: auri_len_t,
) -> auri_status_t {
    AURI_ERR_UNAVAILABLE
}

/// Stub: always `AURI_ERR_UNAVAILABLE`; `out_state` is left untouched.
#[no_mangle]
pub unsafe extern "C" fn auri_credential_status(
    _provider_data: *const u8,
    _provider_len: auri_len_t,
    _out_state: *mut u32,
) -> auri_status_t {
    AURI_ERR_UNAVAILABLE
}

/// Stub: always `AURI_ERR_UNAVAILABLE` (legacy `[llm].api_key` migration moved to the helper).
#[no_mangle]
pub unsafe extern "C" fn auri_credential_migrate_legacy(
    _path_data: *const u8,
    _path_len: auri_len_t,
) -> auri_status_t {
    AURI_ERR_UNAVAILABLE
}

#[cfg(test)]
mod credential_ffi_tests {
    use super::*;

    #[test]
    fn credential_ffi_is_an_unavailable_shell() {
        let mut state = 0xdead_u32;
        let provider = b"deepseek";
        unsafe {
            assert_eq!(
                auri_credential_status(provider.as_ptr(), provider.len() as auri_len_t, &mut state),
                AURI_ERR_UNAVAILABLE
            );
            assert_eq!(state, 0xdead, "stub must not write out_state");
            assert_eq!(
                auri_credential_status(std::ptr::null(), 0, std::ptr::null_mut()),
                AURI_ERR_UNAVAILABLE
            );
            assert_eq!(
                auri_credential_delete(provider.as_ptr(), provider.len() as auri_len_t),
                AURI_ERR_UNAVAILABLE
            );
            assert_eq!(
                auri_credential_store(
                    provider.as_ptr(),
                    provider.len() as auri_len_t,
                    b"k".as_ptr(),
                    1
                ),
                AURI_ERR_UNAVAILABLE
            );
            assert_eq!(
                auri_credential_migrate_legacy(b"/x".as_ptr(), 2),
                AURI_ERR_UNAVAILABLE
            );
        }
    }
}

// =============================================================================
// Runtime 生命周期
// =============================================================================

#[no_mangle]
pub unsafe extern "C" fn auri_create(
    callbacks: *const auri_host_callbacks_t,
    ctx: *mut c_void,
    out_rt: *mut *mut auri_runtime_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        runtime::create_impl(callbacks, ctx, out_rt)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_destroy(rt: *mut auri_runtime_t) {
    no_unwind!((), || unsafe { runtime::destroy_impl(rt) });
}

// =============================================================================
// 会话生命周期
// =============================================================================

#[no_mangle]
pub unsafe extern "C" fn auri_create_session(
    rt: *mut auri_runtime_t,
    out_sid: *mut auri_session_id_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::create_session_impl(rt, out_sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_create_session_ex(
    rt: *mut auri_runtime_t,
    params: *const auri_session_params_t,
    out_sid: *mut auri_session_id_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::create_session_ex_impl(rt, params, out_sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_destroy_session(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::destroy_session_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_activate(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    caps: *const auri_caps_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::activate_impl(rt, sid, caps)
    })
}

/// ADR-0019 §6: inject an already-connected AF_UNIX stream socket as the cloud-helper
/// transport. `raw_fd < 0` clears the cloud plane to Noop; otherwise the fd is
/// duplicated with `F_DUPFD_CLOEXEC` and owned by the runtime (the caller still owns,
/// and must close, its own copy). Process-wide: the single CloudMux connection serves
/// every session; `sid` only has to name a live session.
/// Errors: INVALID_ARG (null rt / fd is not a socket), INVALID_SESSION, INTERNAL (dup failed).
#[no_mangle]
pub unsafe extern "C" fn auri_session_set_cloud_transport_fd(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    raw_fd: i32,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::set_cloud_transport_fd_impl(rt, sid, raw_fd)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_deactivate(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::deactivate_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_reset(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::reset_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_toggle_punct_width(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::toggle_punct_width_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_toggle_output_script(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::toggle_output_script_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_toggle_input_mode(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::toggle_input_mode_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_reload_config(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::reload_config_impl(rt, sid)
    })
}

/// 时间驱动入口：宿主定时器到期后调用，决议 pending Shift Tap 并推进 reconciliation。
/// 返回带当前 mode 的帧；toggle 发生时帧内同时携带 preedit 上屏的 Commit。
#[no_mangle]
pub unsafe extern "C" fn auri_advance(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    now_ms: u64,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::session::advance_impl(rt, sid, now_ms)
    })
}

/// RFC R1：只读续写闸门诊断位图（不含上下文/密钥）。
#[no_mangle]
pub unsafe extern "C" fn auri_continuation_diag(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    out: *mut u64,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::session::continuation_diag_impl(rt, sid, out)
    })
}

/// RFC R1：无输入副作用的 async pump。排空续写终态；Ready 时经 FrameReady 发布
/// `CONTINUATION_HOLD` preedit。没有可发布内容时返回 null。
#[no_mangle]
pub unsafe extern "C" fn auri_pump_async(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    now_ms: u64,
) -> *const auri_output_t {
    no_unwind!(core::ptr::null(), || unsafe {
        handlers::session::pump_async_impl(rt, sid, now_ms)
    })
}

// =============================================================================
// 事件入口
// =============================================================================

#[no_mangle]
pub unsafe extern "C" fn auri_process_key(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    keycode: u32,
    modifiers: auri_modifier_t,
    is_press: auri_bool_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::key::process_key_impl(rt, sid, event_id, keycode, modifiers, is_press)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_process_text(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    text: *const auri_string_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::text::process_text_impl(rt, sid, event_id, text)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_focus(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    focused: auri_bool_t,
    reason: auri_focus_reason_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::focus::focus_impl(rt, sid, event_id, focused, reason)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_candidate_selected(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    index: u32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::candidate::candidate_selected_impl(rt, sid, event_id, index)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_candidate_page(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    direction: i32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::candidate::candidate_page_impl(rt, sid, event_id, direction)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_candidate_deleted(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    index: u32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::candidate::candidate_deleted_impl(rt, sid, event_id, index)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_suggestion_selected(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    slot_index: u32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::candidate::suggestion_selected_impl(rt, sid, event_id, slot_index)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_surrounding_text(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    text: *const auri_string_t,
    cursor: auri_len_t,
    anchor: auri_len_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::context::surrounding_text_impl(rt, sid, event_id, text, cursor, anchor)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_selection(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    start: auri_len_t,
    end: auri_len_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::context::selection_impl(rt, sid, event_id, start, end)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_content_type_changed(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    hint: auri_input_hint_t,
    purpose: auri_input_purpose_t,
    dir: auri_text_direction_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::context::content_type_impl(rt, sid, event_id, hint, purpose, dir)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_caret_bounds(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    rect: *const auri_rect_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::ui::caret_bounds_impl(rt, sid, event_id, rect)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_capability_changed(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    caps: *const auri_caps_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::capability::capability_changed_impl(rt, sid, event_id, caps)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_change_cause(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    cause: auri_change_cause_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::ui::change_cause_impl(rt, sid, event_id, cause)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_repeat_info(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    rate: u32,
    delay: u32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::ui::repeat_info_impl(rt, sid, event_id, rate, delay)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_available(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    event_id: auri_event_id_t,
    available: auri_bool_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::ui::available_impl(rt, sid, event_id, available)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_ack(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    serial: auri_serial_t,
    result: auri_status_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::ack::ack_impl(rt, sid, serial, result)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_focus_ex(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    meta: *const auri_event_meta_t,
    focused: auri_bool_t,
    _reason: auri_focus_reason_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        if meta.is_null() {
            return crate::frame::alloc_frame(
                crate::abi::AURI_DISPO_PASSED_THROUGH,
                crate::abi::AURI_ERR_INVALID_ARG,
            );
        }
        let m = &*meta;
        handlers::focus::focus_ex_impl(
            rt,
            sid,
            m.event_id,
            focused,
            m.context_generation,
            m.platform_object_generation,
        )
    })
}

/// Optional. Null strings leave that field empty. Not calling this leaves
/// identity empty, which is FR-6 and keeps today's shared mode.
#[no_mangle]
pub unsafe extern "C" fn auri_set_app_identity(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    app_id: *const auri_string_t,
    process_name: *const auri_string_t,
    wm_class: *const auri_string_t,
    appimage: *const auri_string_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::focus::set_app_identity_impl(rt, sid, app_id, process_name, wm_class, appimage)
    })
}

/// `0` shared, `1` per application, `2` per input context.
/// A failed framework query must keep calling this with `0`.
#[no_mangle]
pub unsafe extern "C" fn auri_set_mode_scope(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    scope: u32,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::focus::set_mode_scope_impl(rt, sid, scope)
    })
}

/// Re-read `app-identity.d` off the key path. Failure keeps the last snapshot.
#[no_mangle]
pub unsafe extern "C" fn auri_reload_app_identity(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::focus::reload_app_identity_impl(rt, sid)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_content_type_changed_ex(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    meta: *const auri_event_meta_t,
    hint: auri_input_hint_t,
    purpose: auri_input_purpose_t,
    dir: auri_text_direction_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        if meta.is_null() {
            return crate::frame::alloc_frame(
                crate::abi::AURI_DISPO_PASSED_THROUGH,
                crate::abi::AURI_ERR_INVALID_ARG,
            );
        }
        let m = &*meta;
        handlers::context::content_type_ex_impl(
            rt,
            sid,
            m.event_id,
            hint,
            purpose,
            dir,
            m.context_generation,
            m.platform_object_generation,
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_presented_frame(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    obs: *const auri_presented_frame_t,
) -> *const auri_output_t {
    no_unwind!(oom_frame(), || unsafe {
        handlers::ack::presented_frame_impl(rt, sid, obs)
    })
}

#[no_mangle]
pub unsafe extern "C" fn auri_e_host_outcome(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    outcome: *const auri_host_outcome_t,
) -> auri_status_t {
    no_unwind!(AURI_ERR_INTERNAL, || unsafe {
        handlers::ack::host_outcome_impl(rt, sid, outcome)
    })
}
