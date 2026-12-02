//! auri-input —— L2 Stage A（Input Frontend，G0.11 拆分落位）
//!
//! 权威依据：`docs/architecture/crate-map.md` §1（crate `input` = L2）。
//! G0.11（2026-08-17）：从 crates/scheduler 拆入 mode_controller（ModeController FSM）；
//! engine 的 segment/syllables/fuzzy 待 input 拆分（见 G0.11 注）。
//! 铁律：Stage A 不调 Dictionary（I11）；segmentation 留在 input 内（G0 裁决）。
//!
//! G0.11b（2026-08-17）：engine 物理拆分——`segment`（Stage A 分段算法）迁入本 crate；
//! `syllables`/`fuzzy` 纯语言原语上浮 `kernel/foundation`（F0，路径 X，与 pinyin/canonical_pinyin 同类）。

pub mod mode_controller;
pub mod segment;
pub mod service;
pub mod shuangpin;

/// 音节表（foundation 原语）经 Stage A 出口给不得直接依赖 kernel 的 L3 消费者（lexical M6 codec）。
pub use kernel::foundation::syllables;

pub use mode_controller::ModeController;
pub use segment::{build_segmented_graph, build_segmented_graph_with_scheme, SegmentedGraph};
pub use service::InputServiceAdapter;
pub use shuangpin::{encode_syllable, encode_syllable_with, normalize, normalize_with};
