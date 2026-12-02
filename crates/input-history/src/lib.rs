//! 输入历史：跨会话「用过的说法」建议插队（对齐 Mozc HistoryPredictor 简化子集）。
//!
//! 不是段习惯（可 inject）；不是用户词典；不是 SessionMemory。

mod privacy_fs;
mod service;
mod store;

pub use service::InputHistoryServiceAdapter;
pub use store::{
    normalize_key, InputHistoryStore, RecentUsage, DEFAULT_CAPACITY,
    DEFAULT_RECENT_USAGE_TAU_MS, STORE_FILENAME,
};
