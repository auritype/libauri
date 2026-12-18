//! auri-decoder —— L2 Stage B/C 前半（Decode，G0.11b 拆分落位）
//!
//! 权威依据：`docs/architecture/crate-map.md` §1（crate `decoder` = L2）。
//! 负责：Lattice / LatticeEdge 构造、NgramModel、Viterbi、BeamSearch、
//! BeamFrontier、BeamFrontierCertificate 生产（G18）、DecoderState。
//! 输入：QueryPlan / CandidateSet / InferencePlan（kernel/protocol 契约）；
//! 输出：Lattice（经契约回传 kernel/runtime，**不直接写 CoreState**，A2）。
//! 铁律：Decoder 不负责 UI、不知道 IBus（铁律 2 + A7）。
//!
//! G0.11b（2026-08-17）：engine 物理拆分——自 `crates/engine` 迁入
//! `lattice` / `ngram` / `types` / `constrained_traversal` / `delta`。
//! 解耦（路径 X）：`fuzzy`/`syllables` 上浮 `kernel/foundation`（F0），本 crate 经
//! `kernel::foundation::fuzzy` / `kernel::foundation::syllables` 消费，不依赖 `auri-input`（L2 平级不互依）。
//! 详见 `docs/architecture/module-ownership.md` §6.1。

pub mod channel;
pub mod channel_holdout;
pub mod constrained_traversal;

pub use channel::{ChannelLogLik, PhoneticCostMatrix};
pub mod base_scorer_shadow;
pub mod decode_service;
pub mod delta;
pub mod lattice;
pub mod ngram;
pub mod table_service;
pub mod types;
pub mod user_dict_runtime;
pub mod user_size_penalty;

pub use user_size_penalty::{
    adjust_language as adjust_user_language, penalty_log as user_size_penalty_log,
};

// 兼容 re-export（消费方自 auri_engine 迁移至此）
pub use base_scorer_shadow::{score_words, ShadowAlternativeScore, ShadowPathScore};
pub use decode_service::DecodeEngine;
pub use lattice::ViterbiDecoder;
pub use ngram::BigramModel;
pub use table_service::TableDecodeService;
pub use types::DictEntry;
