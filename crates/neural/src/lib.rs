//! auri-neural —— 本地 4M 精排 Provider（`FourMProvider`）。
//!
//! 生产路径只走同步滤波 / 表路径的 `FourMProvider`（`auri-neural-rerank`）。
//! 异步精排仅云端插件；旧 Candle / `NeuralBackend` / Mock 抽象已移除。
//! 模型权重始终是外部资产，不在此 crate 内联。

pub mod admission;
pub mod four_m;

pub use admission::{should_dispatch, AIUtility};
pub use four_m::FourMProvider;
