//! 帧构建与错误帧管理。

use core::mem;

use crate::abi::auri_string_t;
use crate::abi::shim::session::Session;
use crate::abi::{
    auri_disposition_t, auri_output_t, auri_status_t, platform_disposition, AURI_DISPO_CONSUMED,
    AURI_DISPO_PASSED_THROUGH, AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION, AURI_ERR_NO_MEMORY,
    AURI_ERR_STALE, AURI_EXEC_COMPLETE, AURI_MODE_PASSTHROUGH,
};

const fn empty_error_frame(error: auri_status_t) -> auri_output_t {
    auri_output_t {
        size: mem::size_of::<auri_output_t>() as u32,
        disposition: AURI_DISPO_PASSED_THROUGH,
        preedit: core::ptr::null(),
        candidates: core::ptr::null(),
        commit: core::ptr::null(),
        epoch: core::ptr::null(),
        mode: AURI_MODE_PASSTHROUGH,
        error,
        frame_id: 0,
        execution_state: AURI_EXEC_COMPLETE,
        lock_obs: 0,
        prediction: core::ptr::null(),
        suggestions: core::ptr::null(),
        suggestion_count: 0,
        _pad_suggestions: 0,
    }
}

static ERR_FRAME_INVALID_ARG: auri_output_t = empty_error_frame(AURI_ERR_INVALID_ARG);
static ERR_FRAME_INVALID_SESSION: auri_output_t = empty_error_frame(AURI_ERR_INVALID_SESSION);
static ERR_FRAME_NO_MEMORY: auri_output_t = empty_error_frame(AURI_ERR_NO_MEMORY);
static ERR_FRAME_STALE: auri_output_t = empty_error_frame(AURI_ERR_STALE);

/// Fatal and non-fatal errors both return a non-null static conservative frame.
pub(crate) fn oom_frame() -> *const auri_output_t {
    &ERR_FRAME_NO_MEMORY as *const auri_output_t
}

pub(crate) unsafe fn alloc_frame(
    _disposition: auri_disposition_t,
    error: auri_status_t,
) -> *const auri_output_t {
    match error {
        AURI_ERR_INVALID_SESSION => &ERR_FRAME_INVALID_SESSION as *const auri_output_t,
        AURI_ERR_STALE => &ERR_FRAME_STALE as *const auri_output_t,
        AURI_ERR_NO_MEMORY => oom_frame(),
        _ => &ERR_FRAME_INVALID_ARG as *const auri_output_t,
    }
}

pub(crate) unsafe fn read_auri_string(s: *const auri_string_t) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let s = &*s;
    if s.len == 0 {
        // Spec: len == 0 时 data 可为空。
        return Some(String::new());
    }
    if s.data.is_null() {
        return None;
    }
    let bytes = core::slice::from_raw_parts(s.data, s.len as usize);
    if bytes.contains(&0) {
        // CT-PRIM-007: NUL-containing semantic text MUST be rejected.
        return None;
    }
    // CT-PRIM-006: invalid UTF-8 → InvalidArgument; no lossy repair.
    match core::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod string_tests {
    use super::*;
    use crate::abi::auri_string_t;
    use core::mem;

    unsafe fn mk(data: *const u8, len: u32) -> auri_string_t {
        auri_string_t {
            size: mem::size_of::<auri_string_t>() as u32,
            _reserved0: 0,
            data,
            len,
            _pad_tail: 0,
        }
    }

    #[test]
    fn empty_null_data_ok() {
        let s = unsafe { mk(core::ptr::null(), 0) };
        let got = unsafe { read_auri_string(&s) };
        assert_eq!(got.as_deref(), Some(""));
    }

    #[test]
    fn valid_utf8_ok() {
        let bytes = b"nihao";
        let s = unsafe { mk(bytes.as_ptr(), bytes.len() as u32) };
        let got = unsafe { read_auri_string(&s) };
        assert_eq!(got.as_deref(), Some("nihao"));
    }

    #[test]
    fn embedded_nul_rejected() {
        let bytes = b"a\0b";
        let s = unsafe { mk(bytes.as_ptr(), bytes.len() as u32) };
        assert!(unsafe { read_auri_string(&s) }.is_none());
    }

    #[test]
    fn invalid_utf8_rejected() {
        let bytes = [0xff, 0xfe, 0xfd];
        let s = unsafe { mk(bytes.as_ptr(), bytes.len() as u32) };
        assert!(unsafe { read_auri_string(&s) }.is_none());
    }
}

pub(crate) unsafe fn dispatch_and_frame(
    session: &mut Session,
    dispatch: impl FnOnce(&kernel::runtime::Scheduler) -> bool,
    sid: u64,
) -> *const auri_output_t {
    let t0 = std::time::Instant::now();
    session.dispatch_host_ops_after_frame(sid);
    let t1 = t0.elapsed();
    session.accumulator.begin_frame();
    // RFC R1：begin_frame 会清 preedit，Ready 必须从规范状态重新投影。
    session.scheduler.publish_continuation_projection();
    let consumed = dispatch(&session.scheduler);
    // REQ-2：把组合内逻辑光标写进本帧，供适配层画行内高亮。
    // 必须在 dispatch 之后读取（本次按键可能已移动 caret / 插入 / 删除）。
    // 下发 = display_preedit 上的 UTF-8 字节偏移（ABI-CONV-01），不是 raw 字符下标。
    let core = session.scheduler.store().get();
    session
        .accumulator
        .set_preedit_caret(core.display_caret_utf8_offset());
    session
        .accumulator
        .set_preedit_spans(&core.display_preedit_spans());
    let t2 = t0.elapsed();
    let disposition = if consumed {
        AURI_DISPO_CONSUMED
    } else {
        AURI_DISPO_PASSED_THROUGH
    };
    let frame = session.render_current(disposition, sid);
    let t3 = t0.elapsed();
    let host_ops_us = t1.as_micros();
    let key_us = t2.saturating_sub(t1).as_micros();
    let render_us = t3.saturating_sub(t2).as_micros();
    let total_us = t3.as_micros();
    let timing =
        kernel::diagnostics::format_process_key_timing(host_ops_us, key_us, render_us, total_us);
    if kernel::diagnostics::debug_timing_enabled() {
        kernel::diagnostics::emit_timing_if_slow(total_us, 1_000, &timing);
    } else if total_us >= kernel::diagnostics::FRAME_BUDGET_US {
        // 未开 AURI_DEBUG 时也留下超时键。这一行只有耗时，没有 preedit。
        eprintln!("⏱ {timing}");
    }
    // AURI_DEBUG 帧节点：每键一行 host_ops/key/render + preedit（secret 整行静默）。
    if kernel::diagnostics::debug_timing_enabled()
        && kernel::diagnostics::text_diagnostics_allowed(&session.scheduler.effective_policy())
    {
        let preedit = session.scheduler.store().get().preedit_str();
        kernel::diagnostics::emit_timing(&kernel::diagnostics::format_process_key_text_timing(
            host_ops_us,
            key_us,
            render_us,
            t3.as_micros(),
            &preedit,
        ));
    }
    frame
}

pub(crate) unsafe fn store_and_frame(session: &mut Session, sid: u64) -> *const auri_output_t {
    session.accumulator.begin_frame();
    session.scheduler.publish_continuation_projection();
    session.render_passthrough(sid)
}

pub(crate) unsafe fn render_frame(
    session: &mut Session,
    sid: u64,
    disposition: auri_disposition_t,
) -> *const auri_output_t {
    session.render_current(platform_disposition(disposition), sid)
}

/// Intermediate views never emit reserved DEFERRED/STASHED values.
pub(crate) unsafe fn disposition_and_frame(
    session: &mut Session,
    disposition: auri_disposition_t,
    sid: u64,
) -> *const auri_output_t {
    session.dispatch_host_ops_after_frame(sid);
    session.accumulator.begin_frame();
    render_frame(session, sid, disposition)
}
