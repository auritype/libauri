//! Runtime 结构体与生命周期管理。
//!
//! `Runtime` 是 C-ABI 的不透明句柄（`auri_runtime_t*`），持有所有活跃会话和宿主回调表。
//! 生命周期：`auri_create` → 持有 → `auri_destroy`。

use core::ffi::c_void;

use crate::abi::{
    auri_host_callbacks_t, auri_runtime_t, auri_status_t, AURI_ERR_INVALID_ARG,
    AURI_HOST_CALLBACKS_V4_SIZE, AURI_SUCCESS,
};
use crate::session::SessionTable;

// =============================================================================
// 内部 Runtime 状态（opaque handle：对外仅暴露 auri_runtime_t 指针）
// =============================================================================

pub(crate) struct Runtime {
    /// 宿主回调表（宿主保证其生命周期覆盖 create→destroy，§10.1）；
    /// 经 Session.host_cmd 用于 H 突变命令派发（§10）。
    pub(crate) callbacks: *const auri_host_callbacks_t,
    /// 宿主私有上下文（随 H/Q 回调原样回传，§10.1）。
    pub(crate) ctx: *mut c_void,
    /// 会话表资源管理器（分离会话容器生命周期，P0-3）
    pub(crate) session_table: SessionTable,
}

impl std::ops::Deref for Runtime {
    type Target = SessionTable;

    fn deref(&self) -> &Self::Target {
        &self.session_table
    }
}

impl std::ops::DerefMut for Runtime {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session_table
    }
}

// =============================================================================
// 实现（impl，不直接导出；由 ffi.rs 的 #[no_mangle] extern "C" 包装）
// =============================================================================

pub(crate) unsafe fn create_impl(
    callbacks: *const auri_host_callbacks_t,
    ctx: *mut c_void,
    out_rt: *mut *mut auri_runtime_t,
) -> auri_status_t {
    if callbacks.is_null() || out_rt.is_null() {
        return AURI_ERR_INVALID_ARG;
    }
    // v4 baseline is sufficient; v5 frame_ready is optional behind size.
    let cb_size = (*callbacks).size;
    if cb_size < AURI_HOST_CALLBACKS_V4_SIZE {
        return AURI_ERR_INVALID_ARG;
    }
    let rt = Box::new(Runtime {
        callbacks,
        ctx,
        session_table: SessionTable::new(),
    });
    *out_rt = Box::into_raw(rt) as *mut auri_runtime_t;
    AURI_SUCCESS
}

pub(crate) unsafe fn destroy_impl(rt: *mut auri_runtime_t) {
    if !rt.is_null() {
        drop(Box::from_raw(rt as *mut Runtime));
    }
}
