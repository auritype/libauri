//! 宿主回调状态与观察适配（Host Callbacks & Observation State）。
//!
//! 规则（P0-3）：
//! 1. 适配层职责：仅记录宿主通过 E 事件推送的上下文与观察事实，不进行业务决策。
//! 2. 隔离性：作为平台宿主与 Session Actor 之间的观察缓冲边界。

/// 宿主观察态：Observation/capability 契约的 E 事件（SEM-CTX/SURR/CARET/SEL/
/// REPEAT/CHANGECAUSE/CAP）由宿主推送，存于会话内，供引擎/Q 回调消费。
#[derive(Default)]
pub struct HostState {
    /// auri_caps_t.levels 快照（activate 注入 / e_capability_changed 更新）
    pub caps: [i32; 32],
    /// 能力快照版本（每次 e_capability_changed / activate 递增）
    pub cap_revision: u64,
    /// (hint, purpose, dir) — e_content_type_changed
    pub content_type: Option<(u32, i32, i32)>,
    /// (x, y, w, h) — e_caret_bounds
    pub caret_bounds: Option<(i32, i32, i32, i32)>,
    /// e_change_cause — sticky until the next cause observation.
    /// IM = echo; HOST/UNKNOWN = host-sourced (SEM-CHANGECAUSE-01).
    pub change_cause: Option<i32>,
    /// (rate, delay) — e_repeat_info
    pub repeat_info: Option<(u32, u32)>,
    /// e_available
    pub available: Option<bool>,
    /// (text, cursor, anchor) — e_surrounding_text
    pub surrounding_text: Option<(String, u32, u32)>,
    /// (start, end) — e_selection
    pub selection: Option<(u32, u32)>,
    /// 最近候选操作 (kind: 0=selected, 1=page, 2=deleted; payload=index/direction)
    pub candidate_action: Option<(u32, i32)>,
}
