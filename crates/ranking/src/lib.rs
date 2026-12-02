//! auri-ranking —— L2 Candidate Intelligence（Stage C，G0.11 拆分落位）
//!
//! 权威依据：`docs/architecture/crate-map.md` §1（crate `ranking` = L2）。
//! G0.11（2026-08-17）：从 crates/scheduler 拆入 merger/rerank/generative/
//! speculative_kv/refinement_cache（评分语义 + AI 注入上收）。
//! 铁律：ranking ❌→ candle / reqwest / tokio networking（六项修正 ⑥）；
//! `NeuralReranker` 契约在 `auri-protocol`；neural 为实现。

pub mod generative;
pub mod merger;
pub mod present_sink;
pub mod provider;
pub mod refinement_cache;
pub mod rerank;
pub mod score_fusion;
pub mod speculative_kv;

pub use merger::{source_id_from, Merger, MergerConfig, FROZEN_SLOT_COUNT};
pub use provider::{NeuralReranker, RerankCandidate};
pub use rerank::{
    rerank_stage_2, select_stage_1, should_run_neural, NEURAL_OUTPUT_TOP_N, NEURAL_POOL_TOP_N,
};
pub use score_fusion::{fuse_memory, MemoryFusionParams, MemoryScoreView, MEMORY_SCORE_TOP_K};
