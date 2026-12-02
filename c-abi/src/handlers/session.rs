//! 会话生命周期 handler：create / destroy / activate / deactivate / reset。

use crate::abi::{
    auri_caps_t, auri_runtime_t, auri_session_id_t, auri_session_params_t, auri_status_t,
    AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION, AURI_INPUT_METHOD_PINYIN,
    AURI_INPUT_METHOD_WUBI, AURI_SUCCESS,
};
use crate::frame::{alloc_frame, dispatch_and_frame};
use crate::runtime::Runtime;
use auri_capabilities::platform::CapabilitySnapshot;
use kernel::protocol::event::{CommandEvent, CoreEvent};

pub(crate) unsafe fn create_session_impl(
    rt: *mut auri_runtime_t,
    out_sid: *mut auri_session_id_t,
) -> auri_status_t {
    if rt.is_null() || out_sid.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let (cb, ctx) = (r.callbacks, r.ctx);
    *out_sid = r.session_table.create_session(cb, ctx);
    AURI_SUCCESS
}

pub(crate) unsafe fn create_session_ex_impl(
    rt: *mut auri_runtime_t,
    params: *const auri_session_params_t,
    out_sid: *mut auri_session_id_t,
) -> auri_status_t {
    if rt.is_null() || params.is_null() || out_sid.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let p = &*params;
    if (p.size as usize) < core::mem::size_of::<auri_session_params_t>()
        || p.frontend_instance_id == 0
    {
        return AURI_ERR_INVALID_ARG;
    }
    if !matches!(
        p.input_method,
        AURI_INPUT_METHOD_PINYIN | AURI_INPUT_METHOD_WUBI
    ) {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let (cb, ctx) = (r.callbacks, r.ctx);
    *out_sid = r.session_table.create_session_with_identity(
        cb,
        ctx,
        p.frontend_instance_id,
        p.seat_or_display_id,
        p.input_method,
    );
    AURI_SUCCESS
}

pub(crate) unsafe fn destroy_session_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    if r.session_table.remove(sid).is_some() {
        AURI_SUCCESS
    } else {
        AURI_ERR_INVALID_SESSION
    }
}

/// ADR-0019 §6：宿主注入已连接的云端 transport fd。
///
/// `raw_fd < 0` 清除为 Noop；否则 `F_DUPFD_CLOEXEC` 后由 runtime 自持（调用方保留并自行关闭
/// 原 fd）。CloudMux 进程级单连接：该 fd 对所有会话生效，`sid` 仅用于校验调用方持有有效会话。
pub(crate) unsafe fn set_cloud_transport_fd_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    raw_fd: i32,
) -> auri_status_t {
    use crate::abi::shim::cloud_mux::{inject_transport_fd, InjectError};
    use crate::abi::AURI_ERR_INTERNAL;
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    if r.session_table.get(sid).is_none() {
        return AURI_ERR_INVALID_SESSION;
    }
    match inject_transport_fd(raw_fd) {
        Ok(()) => AURI_SUCCESS,
        Err(InjectError::InvalidFd) => AURI_ERR_INVALID_ARG,
        Err(InjectError::DupFailed) => AURI_ERR_INTERNAL,
    }
}

pub(crate) unsafe fn activate_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    caps: *const auri_caps_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    // 发布能力快照（SEM-CAP-01，原子发布到会话宿主态）
    if !caps.is_null() {
        let levels = (*caps).levels;
        session.host.caps = levels;
        session.host.cap_revision = 1;
        session.publish_platform_caps(CapabilitySnapshot::from_abi_levels(&levels, 1));
        session.refresh_continuation_host_profile();
    }
    session.reload_config_if_changed();
    // 切换输入法/激活时采用 `[ui].init_chinese`（默认 Native/中文）。
    // 活跃组合中不重写模式；Shift/面板切换只影响当前会话，不写回配置。
    session.scheduler.apply_init_input_mode();
    AURI_SUCCESS
}

pub(crate) unsafe fn deactivate_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> auri_status_t {
    if rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    // §31A IMEDisable ≈ FocusOut Revoke (Learn Revoke; no Staging / no Commit).
    session.scheduler.focus_out();
    AURI_SUCCESS
}

pub(crate) unsafe fn reset_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    session.reset_availability_reconnect();
    // 路由 Clear 到调度器，返回聚合帧（§7.7 成功必返有效帧）
    let frame = dispatch_and_frame(
        session,
        |s| s.on_core_event(CoreEvent::Command(CommandEvent::Clear)),
        sid,
    );
    session.discard_field_integrity();
    frame
}

pub(crate) unsafe fn toggle_punct_width_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    session.toggle_punct_width();
    dispatch_and_frame(
        session,
        |s| {
            s.rerender_output_projection();
            true
        },
        sid,
    )
}

pub(crate) unsafe fn toggle_output_script_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    session.toggle_output_script();
    dispatch_and_frame(
        session,
        |s| {
            s.rerender_output_projection();
            true
        },
        sid,
    )
}

pub(crate) unsafe fn toggle_input_mode_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    // transition 必须在 dispatch 闭包内执行：其 Commit 副作用才落在本帧
    // 累加器里（dispatch_and_frame 的 begin_frame 在 dispatch 之前，先执行会被冲掉）。
    dispatch_and_frame(
        session,
        |s| {
            s.toggle_input_mode();
            true
        },
        sid,
    )
}

/// 时间驱动入口：宿主定时器到期 → 决议 pending Shift Tap 到期 + reconciliation。
/// 返回带当前 mode 的帧；toggle 发生时帧内同时携带 preedit 上屏的 Commit。
pub(crate) unsafe fn advance_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    now_ms: u64,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    // advance 必须作为 dispatch 闭包执行：transition 产生的 Commit / mode
    // 才落在本帧累加器里（begin_frame 在 dispatch 之前，先 advance 会被冲掉）。
    dispatch_and_frame(session, |s| s.advance(now_ms), sid)
}

/// RFC R1：只读续写闸门诊断（不包含上下文/密钥）。
pub(crate) unsafe fn continuation_diag_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    out: *mut u64,
) -> auri_status_t {
    if rt.is_null() || out.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return AURI_ERR_INVALID_SESSION;
    };
    *out = session.scheduler.continuation_diagnostics();
    AURI_SUCCESS
}

/// RFC R1：无输入副作用的 async pump（宿主 timer 调用）。
pub(crate) unsafe fn pump_async_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    now_ms: u64,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    session.pump_async(sid, now_ms)
}

pub(crate) unsafe fn reload_config_impl(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
) -> *const crate::abi::auri_output_t {
    if rt.is_null() {
        return alloc_frame(crate::abi::AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG);
    }
    let r = &mut *(rt as *mut Runtime);
    let Some(session) = r.session_table.get_mut(sid) else {
        return alloc_frame(
            crate::abi::AURI_DISPO_PASSED_THROUGH,
            AURI_ERR_INVALID_SESSION,
        );
    };
    session.reload_config();
    dispatch_and_frame(
        session,
        |s| {
            s.rerender_output_projection();
            true
        },
        sid,
    )
}
