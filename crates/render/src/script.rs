//! Compatibility re-export: the script table lives in `auri-protocol` so the
//! kernel can dedupe projection text before the ABI arena paints it.

pub use auri_protocol::script::*;
