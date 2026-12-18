//! 平台能力快照（Platform Capability Snapshot）—— 权威来源：
//! `docs/runtime/platform-capability-model.md`
//!
//! 本模块定义：
//! - `Feature<T>` 泛型能力支持层级
//! - `Limit<T>` 有界属性
//! - 能力域 detail struct（含 content_type）
//! - `CapabilitySnapshot` 不可变聚合快照
//! - `from_abi_levels()` 从 frozen ABI 平面数组解码
//!
//! ## ABI → Model 映射（多对多）
//!
//! ```text
//! ABI COMMIT(0)          → activation (observable)
//! ABI SURROUNDING_TEXT(1) → surrounding_text
//! ABI CARET(2)           → caret_geometry
//! ABI SELECTION(3)       → selection
//! ABI RECONVERSION(4)    → reconversion
//! ABI CONTENT_TYPE(7)    → content_type（宿主字段类型 hint 可靠性）
//! ABI CANDIDATE_POPUP(11) → candidate_ui
//! ABI AVAILABILITY(10)   → activation (controllable)
//! ABI REPEAT_INFO(8)     → key_event (can_receive)
//! ABI PREEDIT(12)        → preedit（FULL → visible+can_set_text；未知 fail closed）
//!
//! ABI ACK/TRANSACTION/CHANGE_CAUSE → 无映射（内部实现细节）
//! Model deletion/text_cursor/network_access → ABI 未覆盖 → Unknown（预留）
//! ```
//!
//! ## 与 ABI 的关系
//!
//! `auri_caps_t.levels[32]` 是 frozen ABI 传输格式（不可变）。
//! `CapabilitySnapshot` 是类型化语义模型（权威，供状态机/决策器使用）。
//! `from_abi_levels()` 是两者之间的桥接解码器。

use abi_levels::CapLevel;
use kernel::foundation::decode_policy::CompositionEditingCaps;

/// 能力支持层级 —— 描述一个能力域的整体支持状态。
///
/// 对齐 `docs/runtime/platform-capability-model.md` §1.1。
///
/// 与 frozen ABI 的 `ime_cap_level_t` 的映射：
/// - `Supported(T)` → `AURI_CAP_FULL` (1)
/// - `Partial(T)`   → `AURI_CAP_PARTIAL` (2) / `AURI_CAP_LIMITED` (3)
/// - `Unsupported`  → `AURI_CAP_UNSUPPORTED` (4)
/// - `Unknown`      → `AURI_CAP_UNKNOWN` (0)
///
/// 注意：当 ABI 级别为 `PARTIAL` 或 `LIMITED` 时，detail 字段为默认值——
/// `Partial` 的具体语义需要第二期跨平台 detail 定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feature<T> {
    /// 完全支持，携带该能力的全部 detail 信息
    Supported(T),
    /// 部分支持，detail 字段仅描述已知部分（其余为默认值/保守值）
    Partial(T),
    /// 不支持
    Unsupported,
    /// 未知（尚未探测或探测失败）
    Unknown,
}

impl<T> Feature<T> {
    /// 是否处于支持态（Supported 或 Partial）
    pub fn is_available(&self) -> bool {
        matches!(self, Feature::Supported(_) | Feature::Partial(_))
    }

    /// 是否完全支持
    pub fn is_full(&self) -> bool {
        matches!(self, Feature::Supported(_))
    }

    /// 获取 detail 引用（Unsupported / Unknown 时返回 None）
    pub fn detail(&self) -> Option<&T> {
        match self {
            Feature::Supported(t) | Feature::Partial(t) => Some(t),
            Feature::Unsupported | Feature::Unknown => None,
        }
    }
}

impl<T: Default> Feature<T> {
    /// 从 ABI 级别解码为 Feature，使用默认 detail。
    ///
    /// `PARTIAL` 和 `LIMITED` 均映射为 `Feature::Partial(T::default())`——
    /// 当前 ABI 12 域平面数组不携带 detail 信息，因此 Partial 的 detail 为保守默认值。
    pub fn from_abi_level(level: i32) -> Self {
        match level {
            1 => Feature::Supported(T::default()),
            2 | 3 => Feature::Partial(T::default()), // PARTIAL / LIMITED → Partial
            4 => Feature::Unsupported,
            _ => Feature::Unknown,
        }
    }
}

/// 有界属性 —— 描述一个能力的边界值。
///
/// 对齐 `docs/runtime/platform-capability-model.md` §1.2。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit<T> {
    Bounded(T),
    Unbounded,
    Unknown,
}

impl<T> Limit<T> {
    pub fn bounded(&self) -> Option<&T> {
        match self {
            Limit::Bounded(t) => Some(t),
            _ => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────
// 能力域 detail structs
// ─────────────────────────────────────────────────────────────

/// Activation 能力（§3）
///
/// Ability to observe/request activation-state *changes*.
/// Not IME engagement (Engaged/Suppressed), not SEM-LIFE current attach,
/// not SEM-AVAIL current channel state. Amendment 0005.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationCapability {
    /// 运行时能否观察激活状态
    pub observable: bool,
    /// 运行时能否请求激活状态变更
    pub controllable: bool,
}

impl Default for ActivationCapability {
    fn default() -> Self {
        Self {
            observable: false,
            controllable: false,
        }
    }
}

/// Surrounding Text 能力（§4）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurroundingTextCapability {
    pub can_read: bool,
    pub can_request: bool,
    pub revisioned: bool,
    pub max_before: Limit<u32>,
    pub max_after: Limit<u32>,
}

impl Default for SurroundingTextCapability {
    fn default() -> Self {
        Self {
            can_read: false,
            can_request: false,
            revisioned: false,
            max_before: Limit::Unknown,
            max_after: Limit::Unknown,
        }
    }
}

/// Selection 能力（§5）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionCapability {
    pub readable: bool,
    pub mutable: bool,
}

impl Default for SelectionCapability {
    fn default() -> Self {
        Self {
            readable: false,
            mutable: false,
        }
    }
}

/// 文本寻址单位（§6）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAddressingUnit {
    Utf8Byte,
    Utf16CodeUnit,
    UnicodeScalar,
    GraphemeCluster,
}

/// Deletion 能力（§6）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletionCapability {
    pub addressing_unit: TextAddressingUnit,
}

impl Default for DeletionCapability {
    fn default() -> Self {
        Self {
            addressing_unit: TextAddressingUnit::Utf8Byte,
        }
    }
}

/// Reconversion 能力（§7）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconversionCapability {
    pub can_request: bool,
}

impl Default for ReconversionCapability {
    fn default() -> Self {
        Self { can_request: false }
    }
}

/// Preedit Composition 能力（§8）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreeditCapability {
    pub can_set_text: bool,
    pub can_set_cursor: bool,
    pub can_set_attribute_background: bool,
    pub can_set_attribute_color: bool,
    pub can_set_attribute_underline: bool,
    pub visible: bool,
}

impl Default for PreeditCapability {
    fn default() -> Self {
        Self {
            can_set_text: false,
            can_set_cursor: false,
            can_set_attribute_background: false,
            can_set_attribute_color: false,
            can_set_attribute_underline: false,
            visible: false,
        }
    }
}

/// Candidate UI 能力（§9）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateUICapability {
    pub can_show: bool,
    pub can_update: bool,
    pub can_hide: bool,
    pub can_set_selection: bool,
    pub can_provide_native_ui: bool,
}

impl Default for CandidateUICapability {
    fn default() -> Self {
        Self {
            can_show: false,
            can_update: false,
            can_hide: false,
            can_set_selection: false,
            can_provide_native_ui: false,
        }
    }
}

/// Text Cursor 能力（§10）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextCursorCapability {
    pub observable: bool,
    pub controllable: bool,
}

impl Default for TextCursorCapability {
    fn default() -> Self {
        Self {
            observable: false,
            controllable: false,
        }
    }
}

/// Caret Geometry 能力（§11）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaretGeometryCapability {
    pub observable: bool,
}

impl Default for CaretGeometryCapability {
    fn default() -> Self {
        Self { observable: false }
    }
}

/// Key Event 能力（§12）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEventCapability {
    pub can_receive: bool,
    pub can_consume: bool,
    pub can_forward: bool,
}

impl Default for KeyEventCapability {
    fn default() -> Self {
        Self {
            can_receive: false,
            can_consume: false,
            can_forward: false,
        }
    }
}

/// Network Access 能力（§17）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkAccessCapability {
    pub request_available: bool,
    pub asynchronous: bool,
}

impl Default for NetworkAccessCapability {
    fn default() -> Self {
        Self {
            request_available: false,
            asynchronous: false,
        }
    }
}

/// Content-type / host field-hint capability.
///
/// Expresses whether the host can supply reliable field-type facts
/// (URL / Email / Password / …). Detail is intentionally empty: the ABI
/// level plane does not carry per-hint coverage; Partial means "some hints
/// may arrive" and must not invent missing types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContentTypeCapability {}

// ─────────────────────────────────────────────────────────────
// CapabilitySnapshot
// ─────────────────────────────────────────────────────────────

/// 平台能力快照 —— 运行时所在环境当前能力的不可变观察点。
///
/// 对齐 `docs/model/platform-capability-model.md` §2。
///
/// 这是权威语义模型，供状态机/决策器使用。
/// ABI 传输格式 `auri_caps_t.levels[32]` 经 `from_abi_levels()` 解码为此模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySnapshot {
    /// 观察版本（每次 capability_changed 递增）
    pub revision: u64,

    // ── 与 ABI 有直接映射的域 ──
    pub activation: Feature<ActivationCapability>,
    pub surrounding_text: Feature<SurroundingTextCapability>,
    pub selection: Feature<SelectionCapability>,
    pub reconversion: Feature<ReconversionCapability>,
    pub content_type: Feature<ContentTypeCapability>,
    pub candidate_ui: Feature<CandidateUICapability>,
    pub caret_geometry: Feature<CaretGeometryCapability>,
    pub key_event: Feature<KeyEventCapability>,

    // ── ABI 未覆盖的域（当前为 Unknown，预留） ──
    pub deletion: Feature<DeletionCapability>,
    pub preedit: Feature<PreeditCapability>,
    pub text_cursor: Feature<TextCursorCapability>,
    pub network_access: Feature<NetworkAccessCapability>,
}

impl Default for CapabilitySnapshot {
    /// 全 Unknown —— 最保守的初始状态。
    fn default() -> Self {
        Self {
            revision: 0,
            activation: Feature::Unknown,
            surrounding_text: Feature::Unknown,
            selection: Feature::Unknown,
            reconversion: Feature::Unknown,
            content_type: Feature::Unknown,
            candidate_ui: Feature::Unknown,
            caret_geometry: Feature::Unknown,
            key_event: Feature::Unknown,
            deletion: Feature::Unknown,
            preedit: Feature::Unknown,
            text_cursor: Feature::Unknown,
            network_access: Feature::Unknown,
        }
    }
}

impl CapabilitySnapshot {
    /// Map platform Feature domains → composition-plane CapSupport (§31B).
    ///
    /// Does not embed ABI enum names.
    ///
    /// ABI does not encode `preedit` / `text_cursor`. For IME-active platforms
    /// (activation + caret geometry available), Unknown in those model domains
    /// is inferred as Supported for **composition-internal** caret editing —
    /// matching IBus `update_preedit_text(..., cursor)` reality. Pure Unknown
    /// snapshots (no activation/caret) stay conservative Unknown.
    pub fn composition_editing_caps(&self) -> CompositionEditingCaps {
        use kernel::foundation::decode_policy::{composition_editing_caps_from_levels, CapSupport};

        let ime_composition_plane = self.activation.is_available()
            && (self.caret_geometry.is_available() || self.key_event.is_available());

        let editing = match &self.preedit {
            Feature::Supported(d) | Feature::Partial(d) if d.can_set_cursor => {
                CapSupport::Supported
            }
            Feature::Supported(_) | Feature::Partial(_) => CapSupport::Unsupported,
            Feature::Unsupported => CapSupport::Unsupported,
            Feature::Unknown if ime_composition_plane => CapSupport::Supported,
            Feature::Unknown => CapSupport::Unknown,
        };
        let cursor = match &self.text_cursor {
            Feature::Supported(d) | Feature::Partial(d) if d.controllable => CapSupport::Supported,
            Feature::Supported(_) | Feature::Partial(_) => CapSupport::Unsupported,
            Feature::Unsupported => CapSupport::Unsupported,
            Feature::Unknown if self.caret_geometry.is_available() || ime_composition_plane => {
                CapSupport::Supported
            }
            Feature::Unknown => CapSupport::Unknown,
        };
        // RANGE_REPLACEMENT depends on replace-path platform facts (surrounding/selection).
        let range = match (&self.surrounding_text, &self.selection, editing) {
            (
                Feature::Supported(st) | Feature::Partial(st),
                Feature::Supported(sel) | Feature::Partial(sel),
                CapSupport::Supported,
            ) if st.can_read && sel.mutable => CapSupport::Supported,
            (Feature::Unsupported, _, _) | (_, Feature::Unsupported, _) => CapSupport::Unsupported,
            (_, _, CapSupport::Unsupported) => CapSupport::Unsupported,
            (Feature::Unknown, _, _) | (_, Feature::Unknown, _) | (_, _, CapSupport::Unknown) => {
                CapSupport::Unknown
            }
            _ => CapSupport::Unsupported,
        };
        composition_editing_caps_from_levels(editing, cursor, range)
    }

    /// 从 frozen ABI 的平面 `levels` 数组解码迁移。
    ///
    /// ## 映射规则
    ///
    /// | ABI 索引 | ABI 域 | Model 域 | 解码方式 |
    /// |---|---|---|---|
    /// | 0 | COMMIT | activation.observable | `level → Feature<ActivationCapability>` |
    /// | 1 | SURROUNDING_TEXT | surrounding_text | `level → Feature<SurroundingTextCapability>` |
    /// | 2 | CARET | caret_geometry | `level → Feature<CaretGeometryCapability>` |
    /// | 3 | SELECTION | selection | `level → Feature<SelectionCapability>` |
    /// | 4 | RECONVERSION | reconversion | `level → Feature<ReconversionCapability>` |
    /// | 10 | AVAILABILITY | activation.controllable | 合并到 activation |
    /// | 11 | CANDIDATE_POPUP | candidate_ui | `level → Feature<CandidateUICapability>` |
    /// | 12 | PREEDIT | preedit | 专用解码（FULL → visible + can_set_text + can_set_cursor） |
    /// | 7 | CONTENT_TYPE | content_type | `level → Feature<ContentTypeCapability>` |
    /// | 8 | REPEAT_INFO | key_event.can_receive | 合并到 key_event |
    ///
    /// ABI 域 ACK(5)/TRANSACTION(6)/CHANGE_CAUSE(9)
    /// 为内部实现细节，不映射到模型。
    ///
    /// Model 域 deletion/text_cursor/network_access 在 ABI 中无对应，
    /// 保持 `Feature::Unknown`。
    pub fn from_abi_levels(levels: &[i32; 32], revision: u64) -> Self {
        let commit_level = CapLevel::from(levels[0]);
        let avail_level = CapLevel::from(levels[10]);

        // activation 由 COMMIT + AVAILABILITY 合并
        // Support grades only; not live IME Engaged/Suppressed (Amendment 0005).
        let activation = Self::merge_activation(commit_level, avail_level);

        // key_event 由 REPEAT_INFO 推断
        let repeat_level = CapLevel::from(levels[8]);
        let key_event = Self::key_event_from_abi(repeat_level);

        Self {
            revision,
            activation,
            surrounding_text: Feature::from_abi_level(levels[1]),
            selection: Feature::from_abi_level(levels[3]),
            reconversion: Feature::from_abi_level(levels[4]),
            content_type: Feature::from_abi_level(levels[7]),
            candidate_ui: Feature::from_abi_level(levels[11]),
            caret_geometry: Feature::from_abi_level(levels[2]),
            key_event,
            // ABI 未覆盖
            deletion: Feature::Unknown,
            preedit: Self::preedit_from_abi(levels[12]),
            text_cursor: Feature::Unknown,
            network_access: Feature::Unknown,
        }
    }

    /// Host field-type hints are usable for temporary Direct (URL/Email).
    ///
    /// `Supported` / `Partial` → true. `Unsupported` / `Unknown` → false
    /// (do not invent field types; URL/Email use host temporary Direct when usable).
    pub fn host_field_type_usable(&self) -> bool {
        self.content_type.is_available()
    }

    /// `AURI_CAP_PREEDIT` → `preedit`。未知/非 FULL 一律 fail closed（不可见即不可写）。
    ///
    /// Linux 仅在 `IBus.Capabilite.PREEDIT_TEXT` 时报告 FULL；不得用
    /// `CANDIDATE_POPUP` 或 composition-editing 推断代替「文本对用户可见」。
    fn preedit_from_abi(level: i32) -> Feature<PreeditCapability> {
        match CapLevel::from(level) {
            CapLevel::Full => Feature::Supported(PreeditCapability {
                can_set_text: true,
                can_set_cursor: true,
                visible: true,
                ..PreeditCapability::default()
            }),
            CapLevel::Partial | CapLevel::Limited => Feature::Partial(PreeditCapability {
                // Partial 无 detail 载荷：可写但不可见 → HOST 位仍 fail closed。
                can_set_text: true,
                can_set_cursor: false,
                visible: false,
                ..PreeditCapability::default()
            }),
            CapLevel::Unsupported => Feature::Unsupported,
            _ => Feature::Unknown,
        }
    }

    /// 宿主组合区是否可写可见 preedit（驱动 `AURI_PREEDIT_SURFACE_HOST` 门控）。
    ///
    /// Unknown / Unsupported / 不可见 → false（fail closed）。
    pub fn host_preedit_writable(&self) -> bool {
        self.preedit
            .detail()
            .is_some_and(|d| d.visible && d.can_set_text)
    }

    /// 合并 COMMIT + AVAILABILITY → activation
    fn merge_activation(commit: CapLevel, avail: CapLevel) -> Feature<ActivationCapability> {
        match (commit, avail) {
            // 两者都 FULL → Supported
            (CapLevel::Full, CapLevel::Full) => Feature::Supported(ActivationCapability {
                observable: true,
                controllable: true,
            }),
            // commit FULL, avail 非 FULL → Partial (observable only)
            (CapLevel::Full, _) => Feature::Partial(ActivationCapability {
                observable: true,
                controllable: false,
            }),
            // commit 非 FULL, avail FULL → Partial (controllable only)
            (_, CapLevel::Full) => Feature::Partial(ActivationCapability {
                observable: false,
                controllable: true,
            }),
            // 两者都 Unsupported → Unsupported
            (CapLevel::Unsupported, CapLevel::Unsupported) => Feature::Unsupported,
            // 一方 Unsupported, 另一方非 FULL → Partial (保守)
            (CapLevel::Unsupported, _) | (_, CapLevel::Unsupported) => {
                Feature::Partial(ActivationCapability::default())
            }
            // 其余（PARTIAL/LIMITED/Unknown 组合）→ Partial
            _ => Feature::Partial(ActivationCapability::default()),
        }
    }

    /// 从 REPEAT_INFO 推断 key_event 能力
    fn key_event_from_abi(repeat: CapLevel) -> Feature<KeyEventCapability> {
        match repeat {
            // REPEAT_INFO 可用 → 平台至少能 receive key events
            CapLevel::Full | CapLevel::Partial | CapLevel::Limited => {
                Feature::Partial(KeyEventCapability {
                    can_receive: true,
                    can_consume: false,
                    can_forward: false,
                })
            }
            CapLevel::Unsupported => Feature::Unsupported,
            _ => Feature::Unknown,
        }
    }
}

// ─────────────────────────────────────────────────────────────
// ABI levels 辅助子模块
// ─────────────────────────────────────────────────────────────

/// 与 frozen ABI `auri_cap_level_t` 的隔离类型桥接。
///
/// 放在子模块中避免污染 `CapabilitySnapshot` 的主命名空间，
/// 同时保持 `from_abi_levels` 的实现可读性。
pub(crate) mod abi_levels {
    /// ABI 能力级别 —— 从 `i32` 解码的中间枚举。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum CapLevel {
        Unknown,
        Full,
        Partial,
        Limited,
        Unsupported,
    }

    impl From<i32> for CapLevel {
        fn from(v: i32) -> Self {
            match v {
                1 => CapLevel::Full,
                2 => CapLevel::Partial,
                3 => CapLevel::Limited,
                4 => CapLevel::Unsupported,
                _ => CapLevel::Unknown,
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────
// 平台默认常量（对齐 capability-degradation-encoding.md §2）
// ─────────────────────────────────────────────────────────────

/// IBus 平台默认能力矩阵（abi levels 格式）。
///
/// 对齐 `docs/platform-semantic/abi/capability-degradation-encoding.md` §2 ibus 列。
pub const IBUS_DEFAULT_LEVELS: [i32; 32] = {
    let mut arr = [0i32; 32]; // 全 UNKNOWN
    arr[0] = 1; // COMMIT             = FULL
    arr[1] = 2; // SURROUNDING_TEXT   = PARTIAL (ibus 不支持主动请求)
    arr[2] = 1; // CARET              = FULL
    arr[3] = 1; // SELECTION          = FULL
    arr[4] = 4; // RECONVERSION       = UNSUPPORTED
    arr[5] = 1; // ACK                = FULL
    arr[6] = 1; // TRANSACTION        = FULL
    arr[7] = 1; // CONTENT_TYPE       = FULL
    arr[8] = 1; // REPEAT_INFO        = FULL
    arr[9] = 1; // CHANGE_CAUSE       = FULL
    arr[10] = 1; // AVAILABILITY       = FULL
    arr[11] = 1; // CANDIDATE_POPUP    = FULL
                 // arr[12] PREEDIT stays UNKNOWN (IBus mapping publishes it, fail closed otherwise)
    arr
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_is_all_unknown() {
        let snap = CapabilitySnapshot::default();
        assert_eq!(snap.revision, 0);
        assert!(matches!(snap.activation, Feature::Unknown));
        assert!(matches!(snap.surrounding_text, Feature::Unknown));
        assert!(matches!(snap.deletion, Feature::Unknown));
        assert!(matches!(snap.network_access, Feature::Unknown));
    }

    #[test]
    fn test_ibus_default_decodes_correctly() {
        let snap = CapabilitySnapshot::from_abi_levels(&IBUS_DEFAULT_LEVELS, 1);
        assert_eq!(snap.revision, 1);

        // COMMIT=FULL, AVAILABILITY=FULL → activation Supported
        assert!(matches!(snap.activation, Feature::Supported(_)));
        if let Feature::Supported(a) = &snap.activation {
            assert!(a.observable);
            assert!(a.controllable);
        }

        // SURROUNDING_TEXT = PARTIAL
        assert!(matches!(snap.surrounding_text, Feature::Partial(_)));

        // RECONVERSION = UNSUPPORTED
        assert!(matches!(snap.reconversion, Feature::Unsupported));

        // CONTENT_TYPE = FULL → Supported (URL/Email temporary Direct gate)
        assert!(matches!(snap.content_type, Feature::Supported(_)));
        assert!(snap.host_field_type_usable());

        // PREEDIT 默认 UNKNOWN → fail closed；deletion/network 仍未覆盖
        assert!(matches!(snap.deletion, Feature::Unknown));
        assert!(matches!(snap.preedit, Feature::Unknown));
        assert!(!snap.host_preedit_writable());
        assert!(matches!(snap.network_access, Feature::Unknown));

        // §31B: IBus ABI leaves preedit/text_cursor Unknown, but COMMIT+CARET
        // imply composition-plane caret editing (update_preedit_text cursor).
        let caps = snap.composition_editing_caps();
        assert_eq!(
            caps.composition_editing,
            kernel::foundation::decode_policy::CapSupport::Supported,
            "IBus profile must allow composition-internal caret"
        );
        assert_eq!(
            caps.composition_cursor,
            kernel::foundation::decode_policy::CapSupport::Supported
        );
        // Surrounding PARTIAL defaults can_read=false → RangeReplace not admitted.
        assert_eq!(
            caps.range_replacement,
            kernel::foundation::decode_policy::CapSupport::Unsupported
        );
    }

    #[test]
    fn preedit_full_decodes_host_writable() {
        let mut levels = IBUS_DEFAULT_LEVELS;
        levels[12] = 1; // AURI_CAP_FULL
        let snap = CapabilitySnapshot::from_abi_levels(&levels, 2);
        assert!(matches!(snap.preedit, Feature::Supported(_)));
        assert!(snap.host_preedit_writable());
        if let Feature::Supported(p) = &snap.preedit {
            assert!(p.visible && p.can_set_text && p.can_set_cursor);
        }
    }

    #[test]
    fn preedit_unsupported_is_not_host_writable() {
        let mut levels = IBUS_DEFAULT_LEVELS;
        levels[12] = 4; // AURI_CAP_UNSUPPORTED
        let snap = CapabilitySnapshot::from_abi_levels(&levels, 2);
        assert!(matches!(snap.preedit, Feature::Unsupported));
        assert!(!snap.host_preedit_writable());
    }

    #[test]
    fn composition_editing_caps_supported_when_preedit_cursor() {
        use kernel::foundation::decode_policy::CapSupport;
        let mut snap = CapabilitySnapshot::default();
        snap.preedit = Feature::Supported(PreeditCapability {
            can_set_text: true,
            can_set_cursor: true,
            ..PreeditCapability::default()
        });
        snap.text_cursor = Feature::Supported(TextCursorCapability {
            observable: true,
            controllable: true,
        });
        snap.surrounding_text = Feature::Supported(SurroundingTextCapability {
            can_read: true,
            can_request: true,
            ..SurroundingTextCapability::default()
        });
        snap.selection = Feature::Supported(SelectionCapability {
            readable: true,
            mutable: true,
        });
        let caps = snap.composition_editing_caps();
        assert_eq!(caps.composition_editing, CapSupport::Supported);
        assert_eq!(caps.composition_cursor, CapSupport::Supported);
        assert_eq!(caps.range_replacement, CapSupport::Supported);
    }

    #[test]
    fn content_type_levels_decode_four_states() {
        let mut levels = [0i32; 32];
        levels[7] = 1; // FULL
        assert!(matches!(
            CapabilitySnapshot::from_abi_levels(&levels, 1).content_type,
            Feature::Supported(_)
        ));
        levels[7] = 2; // PARTIAL
        assert!(matches!(
            CapabilitySnapshot::from_abi_levels(&levels, 1).content_type,
            Feature::Partial(_)
        ));
        levels[7] = 3; // LIMITED → Partial
        assert!(matches!(
            CapabilitySnapshot::from_abi_levels(&levels, 1).content_type,
            Feature::Partial(_)
        ));
        levels[7] = 4; // UNSUPPORTED
        let unsupported = CapabilitySnapshot::from_abi_levels(&levels, 1);
        assert!(matches!(unsupported.content_type, Feature::Unsupported));
        assert!(!unsupported.host_field_type_usable());
        levels[7] = 0; // UNKNOWN
        let unknown = CapabilitySnapshot::from_abi_levels(&levels, 1);
        assert!(matches!(unknown.content_type, Feature::Unknown));
        assert!(!unknown.host_field_type_usable());
    }

    #[test]
    fn test_feature_is_available() {
        assert!(Feature::Supported(ActivationCapability::default()).is_available());
        assert!(Feature::<ActivationCapability>::Partial(Default::default()).is_available());
        assert!(!Feature::<ActivationCapability>::Unsupported.is_available());
        assert!(!Feature::<ActivationCapability>::Unknown.is_available());
    }

    #[test]
    fn test_feature_detail() {
        let f = Feature::Supported(ActivationCapability {
            observable: true,
            controllable: false,
        });
        assert_eq!(f.detail().unwrap().observable, true);

        let f: Feature<ActivationCapability> = Feature::Unsupported;
        assert!(f.detail().is_none());
    }
}
