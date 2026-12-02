//! `auri-static-store` —— AURILEX V8 static lexicon format.
//!
//! The byte format (header, section directory, checksums, footer), the segment writer, the
//! validating reader, and the release record (`manifest.json` → segment). Query
//! structures (Wavelet Matrix, code dictionary, Top-K) live in `auri-lexical`.
//!
//! 依赖方向：`auri-static-store → auri-protocol::lexical`（契约层 leaf）。
//! 禁止反向依赖 Facade。

pub use auri_protocol::lexical;

pub mod aurilex;
