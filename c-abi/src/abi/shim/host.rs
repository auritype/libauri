//! 宿主突变命令派发（H 回调）+ serial 生命周期 —— 冻结 spec §10 / §10.1 / §7.5 / §9。
//!
//! 输出通道主从分工（§10）：IME 状态输出唯一经 `auri_output_t` 帧；带 serial 的
//! H 回调仅承载帧无法表达的宿主文档突变（`delete_surrounding` / `set_selection` /
//! `set_composing_region`）。回调 `SUCCESS` = Submitted；终端证据经
//! `auri_e_host_outcome`，缩减剖面为 `auri_e_ack`。`set_candidate_window` 是
//! presentation-only fire-and-forget，无 serial、无 Outcome。
//!
//! 本模块维护 serial → 在途事务 登记表，供 `e_ack` 校验（未知/已终结 serial →
//! `AURI_ERR_INVALID_ARG`）。
//!
//! CONV-05 会剥离与 Frame Commit 同事件的 `DeleteSurrounding`，禁止 Delete+Insert
//! 假重转换。H 在同步 Base Frame 返回之后、下一次 ABI 进入时发出。回调 `SUCCESS` = Submitted；
//! `UNSUPPORTED` = 能力降级跳过（不登记、不 Rejected）；其它非 SUCCESS 即刻
//! Rejected。回调 NULL 仍是降级跳过。`set_selection` 需要可变选区能力；
//! `set_composing_region` 无 ABI 域，UNKNOWN 不得签发。在途绑定默认上限
//! 32：到顶停发并 Reconciliation，不得驱逐未完成绑定。Q 只来自 Reconciliation
//! 重观察（非 Input Critical）。`set_candidate_window` 在 H/Q/FrameReady 之后发出。
//!
//! Host Operation Serial 的唯一分配者是 Session Actor
//!（`TemporalSnapshot.next_serial`）。本模块只登记在途、按给定 serial 派发，
//! 不得再铸第二套号。

use core::ffi::c_void;
use core::mem::size_of;
use std::collections::HashMap;

use crate::abi::{
    auri_bool_t, auri_generation_t, auri_host_callbacks_t, auri_host_op_state_t, auri_input_hint_t,
    auri_input_purpose_t, auri_len_t, auri_output_t, auri_range_t, auri_rect_t, auri_serial_t,
    auri_session_id_t, auri_status_t, auri_string_t, auri_text_direction_t, AURI_ERR_INVALID_ARG,
    AURI_ERR_STALE, AURI_ERR_UNSUPPORTED, AURI_HOST_CALLBACKS_V4_SIZE, AURI_HOST_OP_OBSERVED,
    AURI_HOST_OP_REJECTED, AURI_HOST_OP_SUBMITTED, AURI_HOST_OP_UNKNOWN, AURI_SUCCESS,
};
use crate::frame::read_auri_string;

#[derive(Clone, Copy)]
struct InFlight {
    expected_composition_generation: auri_generation_t,
}

/// Result of issuing a serialled H callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostDispatchResult {
    /// Callback pointer NULL: degrade, no serial table, no Outcome.
    Skipped,
    /// `AURI_SUCCESS`: Submitted, registered in-flight.
    Submitted,
    /// Callback returned non-SUCCESS: not in-flight, immediate Rejected.
    Rejected,
    /// In-flight bindings already at `PROTOCOL_BINDING_LIMIT`. Not issued.
    BindingLimit,
}

/// serial 化 H 突变回调的函数指针类型（delete_surrounding / set_selection /
/// set_composing_region 三者签名一致，见 §10）。
type SerialMutationFn = unsafe extern "C" fn(
    *mut c_void,
    auri_session_id_t,
    auri_serial_t,
    auri_len_t,
    auri_len_t,
) -> auri_status_t;

/// 宿主突变命令派发器（每会话一份在途表；共享宿主回调表）。
/// Serial 由 Session Actor 签发，本结构不分配。
pub struct HostCommand {
    callbacks: *const auri_host_callbacks_t,
    ctx: *mut c_void,
    in_flight: HashMap<auri_serial_t, InFlight>,
}

impl HostCommand {
    pub fn new(callbacks: *const auri_host_callbacks_t, ctx: *mut c_void) -> Self {
        Self {
            callbacks,
            ctx,
            in_flight: HashMap::new(),
        }
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn at_binding_limit(&self) -> bool {
        self.in_flight.len() >= kernel::runtime::compensation::PROTOCOL_BINDING_LIMIT
    }

    /// Reduced-profile ack: SUCCESS → Observed, otherwise Rejected.
    pub fn ack(&mut self, serial: auri_serial_t, result: auri_status_t) -> auri_status_t {
        let state = if result == AURI_SUCCESS {
            AURI_HOST_OP_OBSERVED
        } else {
            AURI_HOST_OP_REJECTED
        };
        self.complete(serial, 0, state, result)
    }

    pub fn complete(
        &mut self,
        serial: auri_serial_t,
        expected_composition_generation: auri_generation_t,
        state: auri_host_op_state_t,
        _reason: auri_status_t,
    ) -> auri_status_t {
        let Some(flight) = self.in_flight.get(&serial) else {
            return AURI_ERR_INVALID_ARG;
        };
        if expected_composition_generation != 0
            && flight.expected_composition_generation != 0
            && expected_composition_generation != flight.expected_composition_generation
        {
            return AURI_ERR_STALE;
        }
        if state == AURI_HOST_OP_UNKNOWN || state == AURI_HOST_OP_SUBMITTED {
            return AURI_SUCCESS;
        }
        if state != AURI_HOST_OP_OBSERVED && state != AURI_HOST_OP_REJECTED {
            return AURI_ERR_INVALID_ARG;
        }
        self.in_flight.remove(&serial);
        AURI_SUCCESS
    }

    /// SEM-SESSINT-01 / INV-22: FocusOut or reset drops unfinished bindings.
    pub fn discard_in_flight(&mut self) {
        self.in_flight.clear();
    }

    // Internal FFI shim: `frame` originates from validated session state and is
    // only forwarded to the host callback; the unsafe contract lives at the
    // extern "C" entry points that construct these bridges.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn invoke_frame_ready(
        &self,
        sid: auri_session_id_t,
        frame_id: u64,
        frame: *const auri_output_t,
    ) {
        if !self.has_frame_ready() {
            return;
        }
        unsafe {
            let cb = &*self.callbacks;
            if let Some(ready) = cb.frame_ready {
                ready(self.ctx, sid, frame_id, frame);
            }
        }
    }

    /// v5 `frame_ready` is optional; v4 callback tables are a reduced profile.
    pub fn has_frame_ready(&self) -> bool {
        if self.callbacks.is_null() {
            return false;
        }
        unsafe {
            let cb = &*self.callbacks;
            cb.size >= AURI_HOST_CALLBACKS_V4_SIZE + core::mem::size_of::<*const ()>() as u32
                && cb.frame_ready.is_some()
        }
    }

    /// §10.3.2：回调指针 NULL / callbacks 表缺失 → UNSUPPORTED 降级（跳过，不报错）。
    fn cb_delete(&self) -> Option<SerialMutationFn> {
        if self.callbacks.is_null() {
            None
        } else {
            unsafe { (*self.callbacks).delete_surrounding }
        }
    }

    fn cb_set_selection(&self) -> Option<SerialMutationFn> {
        if self.callbacks.is_null() {
            None
        } else {
            unsafe { (*self.callbacks).set_selection }
        }
    }

    fn cb_set_composing_region(&self) -> Option<SerialMutationFn> {
        if self.callbacks.is_null() {
            None
        } else {
            unsafe { (*self.callbacks).set_composing_region }
        }
    }

    fn cb_set_candidate_window(
        &self,
    ) -> Option<
        unsafe extern "C" fn(
            *mut c_void,
            auri_session_id_t,
            auri_bool_t,
            *const auri_rect_t,
        ) -> auri_status_t,
    > {
        if self.callbacks.is_null() {
            None
        } else {
            unsafe { (*self.callbacks).set_candidate_window }
        }
    }

    /// Dispatch an H callback with a Session Actor-issued serial.
    /// Does not allocate. Non-`AURI_SUCCESS` → Rejected (not registered);
    /// `AURI_SUCCESS` → Submitted (in-flight). Terminal evidence is host_outcome / ack.
    fn dispatch_serial_at(
        &mut self,
        cb: Option<SerialMutationFn>,
        sid: auri_session_id_t,
        serial: auri_serial_t,
        a: auri_len_t,
        b: auri_len_t,
        expected_composition_generation: auri_generation_t,
    ) -> HostDispatchResult {
        let Some(cb) = cb else {
            return HostDispatchResult::Skipped;
        };
        if self.at_binding_limit() {
            return HostDispatchResult::BindingLimit;
        }
        let status = unsafe { cb(self.ctx, sid, serial, a, b) };
        if status == AURI_SUCCESS {
            self.in_flight.insert(
                serial,
                InFlight {
                    expected_composition_generation,
                },
            );
            HostDispatchResult::Submitted
        } else if status == AURI_ERR_UNSUPPORTED {
            HostDispatchResult::Skipped
        } else {
            HostDispatchResult::Rejected
        }
    }

    /// 删除环绕文本（SEM-SURR / RECONV）。`serial` 来自 Session Actor。
    pub fn delete_surrounding_at(
        &mut self,
        sid: auri_session_id_t,
        serial: auri_serial_t,
        before: auri_len_t,
        after: auri_len_t,
        expected_composition_generation: auri_generation_t,
    ) -> HostDispatchResult {
        let cb = self.cb_delete();
        self.dispatch_serial_at(
            cb,
            sid,
            serial,
            before,
            after,
            expected_composition_generation,
        )
    }

    /// 设置宿主选区（SEM-SEL）。`serial` 来自 Session Actor。
    pub fn set_selection_at(
        &mut self,
        sid: auri_session_id_t,
        serial: auri_serial_t,
        start: auri_len_t,
        end: auri_len_t,
        expected_composition_generation: auri_generation_t,
    ) -> HostDispatchResult {
        let cb = self.cb_set_selection();
        self.dispatch_serial_at(cb, sid, serial, start, end, expected_composition_generation)
    }

    /// 设置组合区域（SEM-COMP / TSF）。`serial` 来自 Session Actor。
    pub fn set_composing_region_at(
        &mut self,
        sid: auri_session_id_t,
        serial: auri_serial_t,
        start: auri_len_t,
        end: auri_len_t,
        expected_composition_generation: auri_generation_t,
    ) -> HostDispatchResult {
        let cb = self.cb_set_composing_region();
        self.dispatch_serial_at(cb, sid, serial, start, end, expected_composition_generation)
    }

    /// 显示/隐藏候选窗：presentation-only fire-and-forget，无 serial、无 Outcome。
    // Internal FFI shim: see invoke_frame_ready for the pointer contract.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn set_candidate_window(
        &mut self,
        sid: auri_session_id_t,
        show: auri_bool_t,
        rect: *const auri_rect_t,
    ) {
        let Some(cb) = self.cb_set_candidate_window() else {
            return;
        };
        unsafe { cb(self.ctx, sid, show, rect) };
    }
}

/// CONV-06: partitioned surrounding fetch, anti-OOM.
///
/// Per side, in UTF-8 bytes. Must cover the largest `[continuation]`
/// `context_window_chars` window (800 chars × 4 bytes) and the rerank
/// left window (50 chars); 64 bytes left only ~21 Han characters.
const SURROUNDING_BUDGET: auri_len_t = 4096;

#[derive(Debug, Default, Clone)]
pub struct HostQuerySnapshot {
    pub content_type: Option<(
        auri_input_hint_t,
        auri_input_purpose_t,
        auri_text_direction_t,
    )>,
    pub selection: Option<(auri_len_t, auri_len_t)>,
    pub caret: Option<(i32, i32, i32, i32)>,
    pub surrounding: Option<(String, auri_len_t, auri_len_t)>,
}

impl HostCommand {
    /// Reconciliation Q queries. Not on the input Critical Path. Missing callbacks skip.
    pub fn query_reobserve(
        &self,
        sid: auri_session_id_t,
        allow_surrounding: bool,
    ) -> HostQuerySnapshot {
        let mut snap = HostQuerySnapshot::default();
        if self.callbacks.is_null() {
            return snap;
        }
        unsafe {
            let cb = &*self.callbacks;
            if let Some(q) = cb.get_content_type {
                let mut hint = 0;
                let mut purpose = 0;
                let mut dir = 0;
                if q(self.ctx, sid, &mut hint, &mut purpose, &mut dir) == AURI_SUCCESS {
                    snap.content_type = Some((hint, purpose, dir));
                }
            }
            if let Some(q) = cb.get_selection {
                let mut range = auri_range_t {
                    size: size_of::<auri_range_t>() as u32,
                    start: 0,
                    end: 0,
                };
                if q(self.ctx, sid, &mut range) == AURI_SUCCESS {
                    snap.selection = Some((range.start, range.end));
                }
            }
            if let Some(q) = cb.get_caret_bounds {
                let mut rect = auri_rect_t {
                    size: size_of::<auri_rect_t>() as u32,
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    scale: 1.0,
                };
                if q(self.ctx, sid, &mut rect) == AURI_SUCCESS {
                    snap.caret = Some((rect.x, rect.y, rect.width, rect.height));
                }
            }
            if allow_surrounding {
                if let Some(q) = cb.get_surrounding_text {
                    let mut text = auri_string_t {
                        size: size_of::<auri_string_t>() as u32,
                        _reserved0: 0,
                        data: core::ptr::null(),
                        len: 0,
                        _pad_tail: 0,
                    };
                    let mut cursor = 0;
                    let mut anchor = 0;
                    if q(
                        self.ctx,
                        sid,
                        SURROUNDING_BUDGET,
                        SURROUNDING_BUDGET,
                        &mut text,
                        &mut cursor,
                        &mut anchor,
                    ) == AURI_SUCCESS
                    {
                        if let Some(s) = read_auri_string(&text) {
                            snap.surrounding = Some((s, cursor, anchor));
                        }
                    }
                }
            }
        }
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::size_of;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, MutexGuard};

    use crate::abi::{AURI_ERR_INTERNAL, AURI_ERR_UNSUPPORTED};

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static CALL_COUNT: AtomicU32 = AtomicU32::new(0);
    static LAST_SERIAL: AtomicU32 = AtomicU32::new(0);

    fn lock_host() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    unsafe extern "C" fn fake_delete(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        serial: auri_serial_t,
        _before: auri_len_t,
        _after: auri_len_t,
    ) -> auri_status_t {
        CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        LAST_SERIAL.store(serial, Ordering::SeqCst);
        AURI_SUCCESS
    }

    unsafe extern "C" fn fake_delete_reject(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        serial: auri_serial_t,
        _before: auri_len_t,
        _after: auri_len_t,
    ) -> auri_status_t {
        CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        LAST_SERIAL.store(serial, Ordering::SeqCst);
        AURI_ERR_INTERNAL
    }

    unsafe extern "C" fn fake_delete_unsupported(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        serial: auri_serial_t,
        _before: auri_len_t,
        _after: auri_len_t,
    ) -> auri_status_t {
        CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        LAST_SERIAL.store(serial, Ordering::SeqCst);
        AURI_ERR_UNSUPPORTED
    }

    fn empty_callbacks() -> auri_host_callbacks_t {
        auri_host_callbacks_t {
            size: size_of::<auri_host_callbacks_t>() as u32,
            _reserved0: 0,
            delete_surrounding: None,
            set_selection: None,
            set_composing_region: None,
            set_candidate_window: None,
            get_surrounding_text: None,
            get_text_range: None,
            get_caret_bounds: None,
            get_selection: None,
            get_content_type: None,
            get_capability: None,
            is_candidate_popup_open: None,
            frame_ready: None,
        }
    }

    #[test]
    fn serial_lifecycle_ack_and_unknown() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());

        assert_eq!(
            hc.delete_surrounding_at(1, 11, 3, 0, 0),
            HostDispatchResult::Submitted
        );
        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_SERIAL.load(Ordering::SeqCst), 11);

        assert_eq!(
            hc.complete(11, 0, AURI_HOST_OP_SUBMITTED, AURI_SUCCESS),
            AURI_SUCCESS
        );
        assert_eq!(hc.ack(11, AURI_SUCCESS), AURI_SUCCESS); // 命中并终结
        assert_eq!(hc.ack(11, AURI_SUCCESS), AURI_ERR_INVALID_ARG); // 已终结 → 未知
        assert_eq!(hc.ack(9999, AURI_SUCCESS), AURI_ERR_INVALID_ARG); // 从未登记 → 未知
    }

    #[test]
    fn null_callback_is_unsupported_skip() {
        let cb = empty_callbacks();
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 1, 1, 0, 0),
            HostDispatchResult::Skipped
        );
        assert_eq!(
            hc.set_selection_at(1, 2, 0, 2, 0),
            HostDispatchResult::Skipped
        );
        assert_eq!(
            hc.set_composing_region_at(1, 3, 0, 2, 0),
            HostDispatchResult::Skipped
        );
        // 无回调 set_candidate_window：静默跳过，不 panic
        hc.set_candidate_window(1, 1, core::ptr::null());
    }

    #[test]
    fn null_callbacks_table_is_unsupported_skip() {
        let mut hc = HostCommand::new(core::ptr::null(), core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 1, 1, 0, 0),
            HostDispatchResult::Skipped
        );
        assert_eq!(hc.ack(1, AURI_SUCCESS), AURI_ERR_INVALID_ARG);
    }

    #[test]
    fn composition_generation_mismatch_rejects() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 5, 1, 0, 7),
            HostDispatchResult::Submitted
        );
        assert_eq!(
            hc.complete(5, 8, AURI_HOST_OP_OBSERVED, AURI_SUCCESS),
            AURI_ERR_STALE
        );
        assert_eq!(
            hc.complete(5, 7, AURI_HOST_OP_OBSERVED, AURI_SUCCESS),
            AURI_SUCCESS
        );
    }

    #[test]
    fn discard_in_flight_forgets_serial() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 7, 2, 0, 3),
            HostDispatchResult::Submitted
        );
        assert_eq!(hc.in_flight_count(), 1);
        hc.discard_in_flight();
        assert_eq!(hc.in_flight_count(), 0);
        assert_eq!(hc.ack(7, AURI_SUCCESS), AURI_ERR_INVALID_ARG);
    }

    #[test]
    fn dispatcher_uses_caller_serial() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 7, 2, 0, 3),
            HostDispatchResult::Submitted
        );
        assert_eq!(LAST_SERIAL.load(Ordering::SeqCst), 7);
        assert_eq!(hc.ack(7, AURI_SUCCESS), AURI_SUCCESS);
        assert_eq!(
            hc.delete_surrounding_at(1, 42, 1, 0, 3),
            HostDispatchResult::Submitted
        );
        assert_eq!(LAST_SERIAL.load(Ordering::SeqCst), 42);
    }

    #[test]
    fn callback_non_success_is_rejected_not_inflight() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete_reject);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 7, 1, 0, 3),
            HostDispatchResult::Rejected
        );
        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_SERIAL.load(Ordering::SeqCst), 7);
        assert_eq!(hc.ack(7, AURI_SUCCESS), AURI_ERR_INVALID_ARG);
        assert_eq!(
            hc.delete_surrounding_at(1, 8, 1, 0, 0),
            HostDispatchResult::Rejected
        );
        assert_eq!(hc.in_flight_count(), 0);
    }

    #[test]
    fn callback_unsupported_is_skipped_not_rejected() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete_unsupported);
        cb.set_selection = Some(fake_delete_unsupported);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 7, 1, 0, 3),
            HostDispatchResult::Skipped
        );
        assert_eq!(
            hc.set_selection_at(1, 8, 0, 2, 3),
            HostDispatchResult::Skipped
        );
        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 2);
        assert_eq!(hc.ack(7, AURI_SUCCESS), AURI_ERR_INVALID_ARG);
        assert_eq!(hc.in_flight_count(), 0);
    }

    #[test]
    fn thirty_two_inflight_stops_issue_without_evicting() {
        let _g = lock_host();
        CALL_COUNT.store(0, Ordering::SeqCst);
        LAST_SERIAL.store(0, Ordering::SeqCst);
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        for serial in 1..=kernel::runtime::compensation::PROTOCOL_BINDING_LIMIT as auri_serial_t {
            assert_eq!(
                hc.delete_surrounding_at(1, serial, 1, 0, 0),
                HostDispatchResult::Submitted
            );
        }
        assert_eq!(
            hc.in_flight_count(),
            kernel::runtime::compensation::PROTOCOL_BINDING_LIMIT
        );
        assert_eq!(
            hc.delete_surrounding_at(1, 33, 1, 0, 0),
            HostDispatchResult::BindingLimit
        );
        assert_eq!(
            CALL_COUNT.load(Ordering::SeqCst),
            kernel::runtime::compensation::PROTOCOL_BINDING_LIMIT as u32
        );
        assert_eq!(hc.ack(1, AURI_SUCCESS), AURI_SUCCESS);
        assert_eq!(
            hc.in_flight_count(),
            kernel::runtime::compensation::PROTOCOL_BINDING_LIMIT - 1
        );
        assert_eq!(
            hc.delete_surrounding_at(1, 33, 1, 0, 0),
            HostDispatchResult::Submitted
        );
    }

    unsafe extern "C" fn fake_surrounding(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        _before: auri_len_t,
        _after: auri_len_t,
        out_text: *mut auri_string_t,
        out_cursor: *mut auri_len_t,
        out_anchor: *mut auri_len_t,
    ) -> auri_status_t {
        static TEXT: &[u8] = b"hello";
        *out_text = auri_string_t {
            size: size_of::<auri_string_t>() as u32,
            _reserved0: 0,
            data: TEXT.as_ptr(),
            len: 5,
            _pad_tail: 0,
        };
        *out_cursor = 5;
        *out_anchor = 5;
        AURI_SUCCESS
    }

    #[test]
    fn q_reobserve_skips_null_and_copies_surrounding() {
        let cb = empty_callbacks();
        let hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        let empty = hc.query_reobserve(1, true);
        assert!(empty.surrounding.is_none());
        assert!(empty.content_type.is_none());

        let mut cb = empty_callbacks();
        cb.get_surrounding_text = Some(fake_surrounding);
        let hc = HostCommand::new(&cb as *const _, core::ptr::null_mut());
        let secret = hc.query_reobserve(1, false);
        assert!(secret.surrounding.is_none());
        let open = hc.query_reobserve(1, true);
        assert_eq!(
            open.surrounding.as_ref().map(|s| s.0.as_str()),
            Some("hello")
        );
        assert_eq!(open.surrounding.as_ref().map(|s| s.1), Some(5));
    }
}
