//! Neural Provider 契约再导出（inference-protocol §3/§8，IG-03/IG-08）
//!
//! 历史：architecture 六项修正 ⑥「ranking 定义 provider boundary」。
//! 契约已下沉到 `auri-protocol`，避免 `neural → ranking → kernel` 间接环。
//! ranking 只消费本 trait；`crates/neural` 实现它；ranking 不接触 ONNX/Candle/tokio。

pub use auri_protocol::{NeuralReranker, RerankCandidate};
