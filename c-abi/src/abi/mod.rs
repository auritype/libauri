//! Platform Semantic ABI — v5
//!
//! FFI Bindings for auri universal semantic layer.
//! All representations are strictly tied to the C ABI specifications.
//!
//! Rust 侧 FFI 防御性设计最佳实践：
//! 类型安全枚举 (Typed Constants)：不使用 #[repr(C)] enum，而是使用 type = i32 / u32 搭配 const。这避免了宿主（C端）传递未定义值时导致 Rust 触发未定义行为 (UB)。
//! 避免 Bool 陷阱：将 auri_bool_t 严格映射为 u8，同时提供辅助扩展 trait (AuriBoolExt) 以便安全地将其转换为 Rust bool（强迫 val != 0，防御 transmute UB）。
//! 借用隔离与生命周期：auri_string_t 等所有含指针结构体采用原生类型映射（*const T），由更上层的安全 Wrapper (abi_safe.rs) 负责生命周期。
//! 编译期断言：在底部加入了 const_assert! 断言基线尺寸，确保当前编译目标平台下结构体布局与 V2 合规协议完全对齐。

#![allow(non_camel_case_types)]
#![allow(non_upper_case_globals)]
#![allow(dead_code)]

pub mod shim;

use core::ffi::c_void;

// =============================================================================
// 0. CONSTANTS & VERSIONING
// =============================================================================

// AURI_ABI_VERSION 5：Class C，落实 Amendment 0002（架构对齐）。
// v4 回调表与输出帧前缀仍可按 size 读取；新字段与入口追加在尾部。
pub const AURI_ABI_VERSION: u32 = 5;
pub const AURI_CAP_MAX_DOMAINS: usize = 32;

pub const AURI_NO_HIGHLIGHT: u32 = 0xFFFFFFFF;
pub const AURI_EXEC_COMPLETE: u32 = 0;
/// RFC R1: async pump is required while a continuation request is in flight.
pub const AURI_EXEC_CONTINUATION_REQUESTING: u32 = 1 << 15;
/// `auri_preedit_t._reserved0` is now a size-stable kind (old producers wrote 0).
pub const AURI_PREEDIT_KIND_TEXT: u32 = 0;
pub const AURI_PREEDIT_KIND_CONTINUATION_HOLD: u32 = 1;
/// `auri_preedit_t._reserved1` logical presentation surfaces (ADR-0013 / WI-P2-1d).
pub const AURI_PREEDIT_SURFACE_HOST: u32 = 1 << 0;
pub const AURI_PREEDIT_SURFACE_PANEL_COMPOSITION: u32 = 1 << 1;
pub const AURI_PREEDIT_SURFACE_PANEL_AUX: u32 = 1 << 2;

/// `auri_session_params_t.input_method`.
pub const AURI_INPUT_METHOD_PINYIN: u32 = 0;
pub const AURI_INPUT_METHOD_WUBI: u32 = 1;
/// `auri_candidate_t._reserved0` match quality (WI-P2-1b).
pub const AURI_MATCH_QUALITY_EXACT: u32 = 0;
pub const AURI_MATCH_QUALITY_FUZZY: u32 = 1;
pub const AURI_MATCH_QUALITY_CORRECTION: u32 = 2;
pub const AURI_MATCH_QUALITY_ABBREVIATION: u32 = 3;
pub const AURI_MATCH_QUALITY_RAW: u32 = 4;
pub const AURI_PRED_PHRASE: u32 = 0;
pub const AURI_PRED_SUFFIX: u32 = 1;

/// Product default surfaces for a preedit kind (when `_reserved1 == 0` or new writes).
///
/// AuriType 产品默认：TEXT → PanelComposition；HOLD → PanelAux（不 OR HOST）。
/// `host_can_set_text` 来自 `CapabilitySnapshot::host_preedit_writable()`：若未来/
/// 双通道帧 OR 了 `HOST`，能力不足时清除该位（fail closed）。
pub fn preedit_surfaces_for_kind(kind: u32, host_can_set_text: bool) -> u32 {
    let mut surfaces = match kind {
        AURI_PREEDIT_KIND_CONTINUATION_HOLD => AURI_PREEDIT_SURFACE_PANEL_AUX,
        _ => AURI_PREEDIT_SURFACE_PANEL_COMPOSITION,
    };
    if !host_can_set_text {
        surfaces &= !AURI_PREEDIT_SURFACE_HOST;
    }
    surfaces
}

/// 在产品默认面上按需叠加 `HOST`（双通道 / 测试）；仍受 `host_can_set_text` 门控。
pub fn preedit_surfaces_with_host(kind: u32, host_can_set_text: bool) -> u32 {
    let mut surfaces = preedit_surfaces_for_kind(kind, host_can_set_text);
    if host_can_set_text && kind != AURI_PREEDIT_KIND_CONTINUATION_HOLD {
        surfaces |= AURI_PREEDIT_SURFACE_HOST;
    }
    surfaces
}
/// Axis C: Caps lamp Known(true) on Frame `lock_obs`. Not InputMode.
pub const AURI_LOCK_OBS_CAPS: u32 = 1 << 0;

/// v4 `auri_host_callbacks_t` 基线（不含 `frame_ready`）。
#[cfg(target_pointer_width = "64")]
pub const AURI_HOST_CALLBACKS_V4_SIZE: u32 = 96;
#[cfg(target_pointer_width = "32")]
pub const AURI_HOST_CALLBACKS_V4_SIZE: u32 = 52;

/// v4 `auri_output_t` 基线（不含 frame_id / execution_state / prediction）。
#[cfg(target_pointer_width = "64")]
pub const AURI_OUTPUT_V4_SIZE: u32 = 48;
#[cfg(target_pointer_width = "32")]
pub const AURI_OUTPUT_V4_SIZE: u32 = 32;

/// v5 `auri_candidate_t` 基线 —— **`reading` 追加之前**的历史尺寸（冻结常量）。
///
/// 消费者可用它识别「旧生产者」：`item_stride == AURI_CANDIDATE_V5_SIZE` ⇒
/// 该元素无 `reading` 字段（字节规范 §6.5：`reading` 为尾部追加的可选字段）。
#[cfg(target_pointer_width = "64")]
pub const AURI_CANDIDATE_V5_SIZE: u32 = 56;
#[cfg(target_pointer_width = "32")]
pub const AURI_CANDIDATE_V5_SIZE: u32 = 48;

// 基线步长常量，由本模块的 const 断言在编译期严格绑定。
pub const AURI_SPAN_BASELINE_SIZE: u32 = core::mem::size_of::<auri_span_t>() as u32;
/// 消费者可接受的**最旧**步长：`AURI_CANDIDATE_V5_SIZE`（无 `reading`）。
///
/// `baseline <= item_stride < size_of::<auri_candidate_t>()` ⇒ 截断拷贝
/// （旧生产者 + 新消费者，`reading` 视为空）；`item_stride < baseline` ⇒ 保守忽略整表。
/// v7 为同代发布，此容忍仅为纵深防御。
pub const AURI_CANDIDATE_BASELINE_SIZE: u32 = AURI_CANDIDATE_V5_SIZE;

// =============================================================================
// 1. PRIMITIVE TYPES (§1)
// =============================================================================

/// Opaque Runtime handle (No layout exposed)
#[repr(C)]
pub struct auri_runtime {
    _private: [u8; 0],
}
pub type auri_runtime_t = auri_runtime;

pub type auri_session_id_t = u64;
pub type auri_event_id_t = u64;
pub type auri_serial_t = u32;
pub type auri_generation_t = u64;
pub type auri_len_t = u32;

/// auri_bool_t MUST NOT be mapped to Rust `bool` directly across FFI to avoid UB.
pub type auri_bool_t = u8;

/// Helper extension trait to safely handle C Booleans
pub trait AuriBoolExt {
    fn to_rust_bool(self) -> bool;
    fn from_rust_bool(val: bool) -> Self;
}

impl AuriBoolExt for auri_bool_t {
    #[inline(always)]
    fn to_rust_bool(self) -> bool {
        self != 0
    }
    #[inline(always)]
    fn from_rust_bool(val: bool) -> Self {
        if val {
            1
        } else {
            0
        }
    }
}

pub type auri_status_t = i32;
pub const AURI_SUCCESS: auri_status_t = 0;
pub const AURI_OK: auri_status_t = AURI_SUCCESS;
pub const AURI_ERR_INVALID_SESSION: auri_status_t = -1;
pub const AURI_ERR_INVALID_ARG: auri_status_t = -2;
pub const AURI_ERR_UNSUPPORTED: auri_status_t = -3;
pub const AURI_ERR_INVALID_RANGE: auri_status_t = -4;
pub const AURI_ERR_TIMEOUT: auri_status_t = -5;
pub const AURI_ERR_UNAVAILABLE: auri_status_t = -6;
pub const AURI_ERR_NO_MEMORY: auri_status_t = -7;
pub const AURI_ERR_INTERNAL: auri_status_t = -8;
pub const AURI_ERR_BUFFER_TOO_SMALL: auri_status_t = -9;
/// Amendment 0003 Class B: generation/prefix stale (not InvalidSession).
pub const AURI_ERR_STALE: auri_status_t = -10;
/// Host Mutation terminal reject reason (pair with `AURI_HOST_OP_REJECTED`).
pub const AURI_ERR_HOST_REJECTED: auri_status_t = -11;
/// Cancelled before terminal observe.
pub const AURI_ERR_CANCELLED: auri_status_t = -12;
pub const AURI_CREDENTIAL_NOT_CONFIGURED: u32 = 0;
pub const AURI_CREDENTIAL_CONFIGURED: u32 = 1;
pub const AURI_CREDENTIAL_LOCKED: u32 = 2;

// =============================================================================
// 2. ENUMERATIONS (§2) (Typed Constants pattern for FFI safety)
// =============================================================================

pub type auri_disposition_t = i32;
pub const AURI_DISPO_PASSED_THROUGH: auri_disposition_t = 0;
pub const AURI_DISPO_CONSUMED: auri_disposition_t = 1;
/// Reserved. MUST NOT be emitted as a platform disposition.
pub const AURI_DISPO_DEFERRED: auri_disposition_t = 2;
/// Reserved. MUST NOT be emitted as a platform disposition.
pub const AURI_DISPO_STASHED: auri_disposition_t = 3;

pub type auri_host_op_state_t = i32;
pub const AURI_HOST_OP_SUBMITTED: auri_host_op_state_t = 0;
pub const AURI_HOST_OP_OBSERVED: auri_host_op_state_t = 1;
pub const AURI_HOST_OP_REJECTED: auri_host_op_state_t = 2;
pub const AURI_HOST_OP_UNKNOWN: auri_host_op_state_t = 3;

/// Map any internal disposition to a legal platform value.
#[inline]
pub fn platform_disposition(raw: i32) -> auri_disposition_t {
    if raw == AURI_DISPO_CONSUMED {
        AURI_DISPO_CONSUMED
    } else {
        AURI_DISPO_PASSED_THROUGH
    }
}

pub type auri_text_direction_t = i32;
pub const AURI_DIR_AUTO: auri_text_direction_t = 0;
pub const AURI_DIR_LTR: auri_text_direction_t = 1;
pub const AURI_DIR_RTL: auri_text_direction_t = 2;

pub type auri_change_cause_t = i32;
pub const AURI_CAUSE_UNKNOWN: auri_change_cause_t = 0;
pub const AURI_CAUSE_IM: auri_change_cause_t = 1;
pub const AURI_CAUSE_HOST: auri_change_cause_t = 2;

pub type auri_focus_reason_t = i32;
pub const AURI_FOCUS_ENTER: auri_focus_reason_t = 0;
pub const AURI_FOCUS_LEAVE: auri_focus_reason_t = 1;
pub const AURI_FOCUS_RESYNC: auri_focus_reason_t = 2;

pub type auri_cap_level_t = i32;
pub const AURI_CAP_UNKNOWN: auri_cap_level_t = 0;
pub const AURI_CAP_FULL: auri_cap_level_t = 1;
pub const AURI_CAP_PARTIAL: auri_cap_level_t = 2;
pub const AURI_CAP_LIMITED: auri_cap_level_t = 3;
pub const AURI_CAP_UNSUPPORTED: auri_cap_level_t = 4;

pub type auri_cap_domain_t = i32;
pub const AURI_CAP_COMMIT: auri_cap_domain_t = 0;
pub const AURI_CAP_SURROUNDING_TEXT: auri_cap_domain_t = 1;
pub const AURI_CAP_CARET: auri_cap_domain_t = 2;
pub const AURI_CAP_SELECTION: auri_cap_domain_t = 3;
pub const AURI_CAP_RECONVERSION: auri_cap_domain_t = 4;
pub const AURI_CAP_ACK: auri_cap_domain_t = 5;
pub const AURI_CAP_TRANSACTION: auri_cap_domain_t = 6;
pub const AURI_CAP_CONTENT_TYPE: auri_cap_domain_t = 7;
pub const AURI_CAP_REPEAT_INFO: auri_cap_domain_t = 8;
pub const AURI_CAP_CHANGE_CAUSE: auri_cap_domain_t = 9;
pub const AURI_CAP_AVAILABILITY: auri_cap_domain_t = 10;
pub const AURI_CAP_CANDIDATE_POPUP: auri_cap_domain_t = 11;
/// RFC R1: text is visible to the user through host preedit (IBus PREEDIT_TEXT).
pub const AURI_CAP_PREEDIT: auri_cap_domain_t = 12;

pub type auri_input_hint_t = u32;
pub const AURI_HINT_NONE: auri_input_hint_t = 0;
pub const AURI_HINT_PASSWORD: auri_input_hint_t = 1 << 0;
pub const AURI_HINT_EMAIL: auri_input_hint_t = 1 << 1;
pub const AURI_HINT_NUMBER: auri_input_hint_t = 1 << 2;
pub const AURI_HINT_URL: auri_input_hint_t = 1 << 3;
pub const AURI_HINT_PHONE: auri_input_hint_t = 1 << 4;
pub const AURI_HINT_MULTILINE: auri_input_hint_t = 1 << 5;
pub const AURI_HINT_EXCLUSIVE: auri_input_hint_t = 1 << 6;

pub type auri_input_purpose_t = i32;
pub const AURI_PURPOSE_NORMAL: auri_input_purpose_t = 0;
pub const AURI_PURPOSE_SEARCH: auri_input_purpose_t = 1;
pub const AURI_PURPOSE_TERMINAL: auri_input_purpose_t = 2;

pub type auri_modifier_t = u32;
pub const AURI_MOD_NONE: auri_modifier_t = 0;
pub const AURI_MOD_SHIFT: auri_modifier_t = 1 << 0;
pub const AURI_MOD_CONTROL: auri_modifier_t = 1 << 1;
pub const AURI_MOD_ALT: auri_modifier_t = 1 << 2;
pub const AURI_MOD_META: auri_modifier_t = 1 << 3;
pub const AURI_MOD_CAPS_LOCK: auri_modifier_t = 1 << 4;
pub const AURI_MOD_NUM_LOCK: auri_modifier_t = 1 << 5;

pub type auri_span_style_t = i32;
pub const AURI_SPAN_STYLE_NONE: auri_span_style_t = 0;
pub const AURI_SPAN_STYLE_UNDERLINE_SOLID: auri_span_style_t = 1;
pub const AURI_SPAN_STYLE_UNDERLINE_DOTTED: auri_span_style_t = 2;
pub const AURI_SPAN_STYLE_HIGHLIGHT: auri_span_style_t = 3;
pub const AURI_SPAN_STYLE_DIM: auri_span_style_t = 4;

pub type auri_mode_t = u32;
pub const AURI_MODE_PASSTHROUGH: auri_mode_t = 0;
pub const AURI_MODE_NATIVE: auri_mode_t = 1 << 1;
pub const AURI_MODE_FULL_WIDTH: auri_mode_t = 1 << 2;
pub const AURI_MODE_DIRECT: auri_mode_t = 1 << 3;
pub const AURI_MODE_TRADITIONAL: auri_mode_t = 1 << 4;

// =============================================================================
// 3. COMPOSITE STRUCTS (§3)
// =============================================================================

#[repr(C)]
pub struct auri_epoch_t {
    pub size: u32,
    /// 候选窗每页条数（当前页切片的容量）。
    ///
    /// 复用 v5 的 `_reserved0`（原保留位）。`candidates.num` 只是当前页切片条数；
    /// 适配层需要它与 `candidate_total` 一起，才能把宿主候选表配成
    /// `num = 本页条数` ∧ `page_size = 每页条数`，使 panel 算出正确页数并画出
    /// ▲/▼ 翻页按钮。0 = 未知。
    pub page_size: u32,
    pub session_uid: auri_session_id_t,
    pub context_generation: auri_generation_t,
    pub composition_generation: auri_generation_t,
    pub monotonic_seq: auri_serial_t,
    /// 跨页候选总数（`auri_candidates_t.num` 只是**当前页切片**）。
    ///
    /// 复用 v5 的 `_reserved1`（原保留位）。适配层据「`candidate_total > num`」
    /// 判定是否还有其它页，从而让宿主画出翻页按钮（GNOME IBus panel 的 ▲/▼）。
    /// 0 = 无候选 / 未知。
    pub candidate_total: u32,
}

#[repr(C)]
pub struct auri_range_t {
    pub size: u32,
    pub start: auri_len_t,
    pub end: auri_len_t,
}

#[repr(C)]
pub struct auri_rect_t {
    pub size: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f32,
}

#[repr(C)]
pub struct auri_string_t {
    pub size: u32,
    pub _reserved0: u32, // 由 AURI_STR_* flags 剥离而来：所有权唯一由「谁分配谁持有」位置约定决定；生产者 MUST 置 0
    pub data: *const u8,
    pub len: auri_len_t,
    pub _pad_tail: u32,
}

#[repr(C)]
pub struct auri_caps_t {
    pub size: u32,
    pub levels: [auri_cap_level_t; AURI_CAP_MAX_DOMAINS],
}

#[repr(C)]
pub struct auri_span_t {
    pub size: u32,
    pub start: auri_len_t,
    pub end: auri_len_t,
    pub style: auri_span_style_t,
}

#[repr(C)]
pub struct auri_preedit_t {
    pub size: u32,
    pub _reserved0: u32,
    pub text: auri_string_t,
    pub cursor: auri_len_t,
    pub _reserved1: u32,
    pub spans: *const c_void, // Cast to *const auri_span_t safely based on span_stride
    pub span_stride: u32,
    pub num_spans: u32,
    pub _reserved2: u32,
    pub _pad_tail: u32,
    /// 正在组合的原始拼音。`text` 是组合区显示。
    pub composing: auri_string_t,
}

#[repr(C)]
pub struct auri_commit_t {
    pub size: u32,
    pub _reserved0: u32,
    pub text: auri_string_t,
    pub cursor_offset: i32,
    pub _pad_tail: u32,
}

#[repr(C)]
pub struct auri_candidate_t {
    pub size: u32,
    pub _reserved0: u32,
    pub text: auri_string_t,
    pub label: auri_string_t,
    /// v5 append —— 读音（带调拼音），字节规范 §6.4/§6.5。
    ///
    /// 仅**整词命中**的候选填充；组合路径与无码元表产物为零长串
    /// （`len == 0`，`data` 仍指向 frame arena）。与 `text` / `label`
    /// 同 arena、同借用寿命：宿主 MUST NOT free，有效至下一次 output 帧。
    pub reading: auri_string_t,
}

#[repr(C)]
pub struct auri_candidates_t {
    pub size: u32,
    pub _reserved0: u32,
    pub items: *const c_void, // Cast to *const auri_candidate_t safely based on item_stride
    pub item_stride: u32,
    pub num: u32,
    pub page: u32,
    pub highlighted: u32,
}

#[repr(C)]
pub struct auri_output_t {
    pub size: u32,
    pub disposition: auri_disposition_t,
    pub preedit: *const auri_preedit_t,
    pub candidates: *const auri_candidates_t,
    pub commit: *const auri_commit_t,
    pub epoch: *const auri_epoch_t,
    pub mode: auri_mode_t,
    pub error: auri_status_t,
    /* v5 append */
    pub frame_id: u64,
    pub execution_state: u32,
    /// Axis C lock observation (`AURI_LOCK_OBS_*`). Was `_reserved_v5`.
    pub lock_obs: u32,
    pub prediction: *const auri_prediction_t,
    /// ROW3 SuggestionBank（最多 5）；空槽为零长 `auri_string_t`。
    pub suggestions: *const auri_string_t,
    pub suggestion_count: auri_len_t,
    pub _pad_suggestions: u32,
}

#[repr(C)]
pub struct auri_prediction_t {
    pub size: u32,
    pub _reserved0: u32,
    pub text: auri_string_t,
    pub accept_mode: u32,
    pub _pad: u32,
}

#[repr(C)]
pub struct auri_session_params_t {
    pub size: u32,
    pub input_method: u32,
    pub frontend_instance_id: u64,
    pub seat_or_display_id: u64,
}

#[repr(C)]
pub struct auri_event_meta_t {
    pub size: u32,
    pub _reserved0: u32,
    pub event_id: auri_event_id_t,
    pub context_generation: auri_generation_t,
    pub platform_object_generation: auri_generation_t,
}

#[repr(C)]
pub struct auri_presented_frame_t {
    pub size: u32,
    pub _reserved0: u32,
    pub event_id: auri_event_id_t,
    pub frame_id: u64,
    pub context_generation: auri_generation_t,
    pub platform_object_generation: auri_generation_t,
    pub evidence: auri_status_t,
    pub _pad: u32,
}

#[repr(C)]
pub struct auri_host_outcome_t {
    pub size: u32,
    pub _reserved0: u32,
    pub event_id: auri_event_id_t,
    pub serial: auri_serial_t,
    pub _reserved1: u32,
    pub expected_composition_generation: auri_generation_t,
    pub platform_object_generation: auri_generation_t,
    pub state: auri_host_op_state_t,
    pub reason: auri_status_t,
}

// =============================================================================
// 4. CALLBACK ABI (§10)
// =============================================================================

#[repr(C)]
pub struct auri_host_callbacks_t {
    pub size: u32,
    pub _reserved0: u32,

    // H: Host Mutation Commands
    pub delete_surrounding: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            serial: auri_serial_t,
            before: auri_len_t,
            after: auri_len_t,
        ) -> auri_status_t,
    >,
    pub set_selection: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            serial: auri_serial_t,
            start: auri_len_t,
            end: auri_len_t,
        ) -> auri_status_t,
    >,
    pub set_composing_region: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            serial: auri_serial_t,
            start: auri_len_t,
            end: auri_len_t,
        ) -> auri_status_t,
    >,
    pub set_candidate_window: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            show: auri_bool_t,
            rect: *const auri_rect_t,
        ) -> auri_status_t,
    >,

    // Q: Host State Queries
    pub get_surrounding_text: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            before: auri_len_t,
            after: auri_len_t,
            out_text: *mut auri_string_t,
            out_cursor: *mut auri_len_t,
            out_anchor: *mut auri_len_t,
        ) -> auri_status_t,
    >,
    pub get_text_range: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out: *mut auri_range_t,
        ) -> auri_status_t,
    >,
    pub get_caret_bounds: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out: *mut auri_rect_t,
        ) -> auri_status_t,
    >,
    pub get_selection: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out: *mut auri_range_t,
        ) -> auri_status_t,
    >,
    pub get_content_type: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out_hint: *mut auri_input_hint_t,
            out_purpose: *mut auri_input_purpose_t,
            out_dir: *mut auri_text_direction_t,
        ) -> auri_status_t,
    >,
    pub get_capability: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out: *mut auri_caps_t,
        ) -> auri_status_t,
    >,
    pub is_candidate_popup_open: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            out: *mut auri_bool_t,
        ) -> auri_status_t,
    >,
    /* v5 append: Enhancement FrameReady; absent when size < v5 */
    pub frame_ready: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            sid: auri_session_id_t,
            frame_id: u64,
            borrowed_frame: *const auri_output_t,
        ),
    >,
}

// =============================================================================
// 5. RUNTIME EXPORT FUNCTIONS (§7.7)
// =============================================================================
//
// 运行时入口点由 crate root（lib.rs）以 `#[no_mangle] pub unsafe extern "C" fn`
// 定义并导出，每个入口点以 `catch_unwind` 包裹（§2：panic 不得跨 FFI 边界）。
// 本模块（abi.rs）仅拥有 C-ABI 类型 / 布局契约（§1–§4）与编译期布局断言（§6）。

// =============================================================================
// 6. ADVERSARIAL SANITY CHECKS (Compile-time layout verifications)
// =============================================================================

macro_rules! assert_sizeof_align {
    ($type:ty, $size32:expr, $size64:expr, $align32:expr, $align64:expr) => {
        const _: () = {
            let _size = core::mem::size_of::<$type>();
            let _align = core::mem::align_of::<$type>();
            #[cfg(target_pointer_width = "64")]
            {
                assert!(_size == $size64, "Layout violation: invalid 64-bit size");
                assert!(_align == $align64, "Layout violation: invalid 64-bit align");
            }
            #[cfg(target_pointer_width = "32")]
            {
                assert!(_size == $size32, "Layout violation: invalid 32-bit size");
                assert!(_align == $align32, "Layout violation: invalid 32-bit align");
            }
        };
    };
}

/// 逐字段偏移量断言：防止插入/重排字段后 C 头文件 / Python ctypes 偏移量错位。
/// `offset_of!` 稳定于 Rust 1.77，仅校验 64-bit（32-bit 下指针宽度不同，暂不覆盖）。
macro_rules! assert_offset {
    ($type:ty, $field:ident, $expected64:expr) => {
        const _: () = {
            #[cfg(target_pointer_width = "64")]
            {
                assert!(
                    std::mem::offset_of!($type, $field) == $expected64,
                    concat!(
                        "Layout violation: invalid 64-bit offset for ",
                        stringify!($type),
                        ".",
                        stringify!($field)
                    )
                );
            }
        };
    };
}

// Struct Layout Strict Audits according to Platform Semantic ABI - v2 (§6.1 Table)
// On 32-bit targets, alignof(u64) is ABI-dependent: 4 on i686 SysV, 8 on ARMv7 AAPCS32.
assert_sizeof_align!(auri_epoch_t, 40, 40, core::mem::align_of::<u64>(), 8);
assert_sizeof_align!(auri_string_t, 20, 24, 4, 8);
assert_sizeof_align!(auri_range_t, 12, 12, 4, 4);
assert_sizeof_align!(auri_rect_t, 24, 24, 4, 4);
assert_sizeof_align!(auri_caps_t, 132, 132, 4, 4);
assert_sizeof_align!(auri_span_t, 16, 16, 4, 4);
assert_sizeof_align!(auri_preedit_t, 76, 88, 4, 8);
assert_sizeof_align!(auri_commit_t, 36, 40, 4, 8);
assert_sizeof_align!(auri_candidate_t, 68, 80, 4, 8);
assert_sizeof_align!(auri_candidates_t, 28, 32, 4, 8);
assert_sizeof_align!(auri_output_t, 64, 88, core::mem::align_of::<u64>(), 8);
assert_sizeof_align!(auri_host_callbacks_t, 56, 104, 4, 8);
assert_sizeof_align!(auri_prediction_t, 36, 40, 4, 8);
assert_sizeof_align!(auri_session_params_t, 24, 24, 8, 8);
assert_sizeof_align!(auri_event_meta_t, 32, 32, 8, 8);
assert_sizeof_align!(auri_presented_frame_t, 48, 48, 8, 8);
assert_sizeof_align!(auri_host_outcome_t, 48, 48, 8, 8);

// Field-level offset assertions: guard against field insertion/reordering
// that would silently break C header / Python ctypes layouts.
// 64-bit only; 32-bit pointer widths differ in pointer-sized fields.
// ── auri_epoch_t ──
assert_offset!(auri_epoch_t, size, 0);
assert_offset!(auri_epoch_t, page_size, 4);
assert_offset!(auri_epoch_t, session_uid, 8);
assert_offset!(auri_epoch_t, context_generation, 16);
assert_offset!(auri_epoch_t, composition_generation, 24);
assert_offset!(auri_epoch_t, monotonic_seq, 32);
assert_offset!(auri_epoch_t, candidate_total, 36);
// ── auri_range_t ──
assert_offset!(auri_range_t, size, 0);
assert_offset!(auri_range_t, start, 4);
assert_offset!(auri_range_t, end, 8);
// ── auri_rect_t ──
assert_offset!(auri_rect_t, size, 0);
assert_offset!(auri_rect_t, x, 4);
assert_offset!(auri_rect_t, y, 8);
assert_offset!(auri_rect_t, width, 12);
assert_offset!(auri_rect_t, height, 16);
assert_offset!(auri_rect_t, scale, 20);
// ── auri_string_t ──
assert_offset!(auri_string_t, size, 0);
assert_offset!(auri_string_t, _reserved0, 4);
assert_offset!(auri_string_t, data, 8);
assert_offset!(auri_string_t, len, 16);
assert_offset!(auri_string_t, _pad_tail, 20);
// ── auri_caps_t ──
assert_offset!(auri_caps_t, size, 0);
assert_offset!(auri_caps_t, levels, 4);
// ── auri_span_t ──
assert_offset!(auri_span_t, size, 0);
assert_offset!(auri_span_t, start, 4);
assert_offset!(auri_span_t, end, 8);
assert_offset!(auri_span_t, style, 12);
// ── auri_preedit_t ──
assert_offset!(auri_preedit_t, size, 0);
assert_offset!(auri_preedit_t, _reserved0, 4);
assert_offset!(auri_preedit_t, text, 8);
assert_offset!(auri_preedit_t, cursor, 32);
assert_offset!(auri_preedit_t, _reserved1, 36);
assert_offset!(auri_preedit_t, spans, 40);
assert_offset!(auri_preedit_t, span_stride, 48);
assert_offset!(auri_preedit_t, num_spans, 52);
assert_offset!(auri_preedit_t, _reserved2, 56);
assert_offset!(auri_preedit_t, _pad_tail, 60);
assert_offset!(auri_preedit_t, composing, 64);
// ── auri_commit_t ──
assert_offset!(auri_commit_t, size, 0);
assert_offset!(auri_commit_t, _reserved0, 4);
assert_offset!(auri_commit_t, text, 8);
assert_offset!(auri_commit_t, cursor_offset, 32);
assert_offset!(auri_commit_t, _pad_tail, 36);
// ── auri_candidate_t ──
assert_offset!(auri_candidate_t, size, 0);
assert_offset!(auri_candidate_t, _reserved0, 4);
assert_offset!(auri_candidate_t, text, 8);
assert_offset!(auri_candidate_t, label, 32);
// v5 append：`reading` 追加在尾部，偏移 = 旧 sizeof(56)，旧读者按 size/stride 忽略。
assert_offset!(auri_candidate_t, reading, 56);
// ── auri_candidates_t ──
assert_offset!(auri_candidates_t, size, 0);
assert_offset!(auri_candidates_t, _reserved0, 4);
assert_offset!(auri_candidates_t, items, 8);
assert_offset!(auri_candidates_t, item_stride, 16);
assert_offset!(auri_candidates_t, num, 20);
assert_offset!(auri_candidates_t, page, 24);
assert_offset!(auri_candidates_t, highlighted, 28);
// ── auri_output_t ──
assert_offset!(auri_output_t, size, 0);
assert_offset!(auri_output_t, disposition, 4);
assert_offset!(auri_output_t, preedit, 8);
assert_offset!(auri_output_t, candidates, 16);
assert_offset!(auri_output_t, commit, 24);
assert_offset!(auri_output_t, epoch, 32);
assert_offset!(auri_output_t, mode, 40);
assert_offset!(auri_output_t, error, 44);
assert_offset!(auri_output_t, frame_id, 48);
assert_offset!(auri_output_t, execution_state, 56);
assert_offset!(auri_output_t, lock_obs, 60);
assert_offset!(auri_output_t, prediction, 64);
assert_offset!(auri_output_t, suggestions, 72);
assert_offset!(auri_output_t, suggestion_count, 80);
assert_offset!(auri_output_t, _pad_suggestions, 84);
// ── auri_host_callbacks_t ──
assert_offset!(auri_host_callbacks_t, size, 0);
assert_offset!(auri_host_callbacks_t, _reserved0, 4);
assert_offset!(auri_host_callbacks_t, delete_surrounding, 8);
assert_offset!(auri_host_callbacks_t, set_selection, 16);
assert_offset!(auri_host_callbacks_t, set_composing_region, 24);
assert_offset!(auri_host_callbacks_t, set_candidate_window, 32);
assert_offset!(auri_host_callbacks_t, get_surrounding_text, 40);
assert_offset!(auri_host_callbacks_t, get_text_range, 48);
assert_offset!(auri_host_callbacks_t, get_caret_bounds, 56);
assert_offset!(auri_host_callbacks_t, get_selection, 64);
assert_offset!(auri_host_callbacks_t, get_content_type, 72);
assert_offset!(auri_host_callbacks_t, get_capability, 80);
assert_offset!(auri_host_callbacks_t, is_candidate_popup_open, 88);
assert_offset!(auri_host_callbacks_t, frame_ready, 96);
