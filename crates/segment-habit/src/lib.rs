//! 段习惯：跨会话同码候选重排（对齐 Mozc `UserSegmentHistoryRewriter` 简化子集）。
//!
//! 不是 SessionMemory；不是用户词典；不 inject 新候选。

mod privacy_fs;
mod service;
mod store;

pub use service::SegmentHabitServiceAdapter;
pub use store::{
    normalize_key, SegmentHabitStore, DEFAULT_CAPACITY, LEGACY_JSON_FILENAME, STORE_FILENAME,
};
