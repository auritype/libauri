//! `auri-protocol` — shared Snapshot / DTO / Event / Identity / Config types.
//!
//! This crate has **no implementation dependencies**. Kernel, planes, and C-ABI
//! consume these values. Planes produce snapshots; they do not own the types.
//!
//! Canonical layout:
//! identities · snapshots · events · frames · config · lexical · render · neural · embed · memory.
//! Provider inversion (`NeuralReranker`) lives here so `neural` need not depend on ranking.

pub mod app_identity;
pub mod code_space;
pub mod config;
pub mod config_binding;
pub mod config_reload;
pub mod diagnostics;
pub mod embed;
pub mod events;
pub mod frames;
pub mod identities;
pub mod identity;
pub mod lexical;
pub mod memory;
pub mod neural;
pub mod privacy;
pub mod render;
pub mod script;
pub mod snapshots;

pub use app_identity::*;
pub use code_space::*;
pub use config::*;
pub use config_binding::*;
pub use config_reload::*;
pub use embed::{hash_surface, CandidateHandle, EmbeddingKey};
pub use events::*;
pub use frames::*;
pub use identities::*;
pub use identity::*;
pub use lexical::Provenance;
pub use memory::*;
pub use neural::*;
pub use privacy::*;
pub use render::{
    CandidateProvenance, CandidateSlotPriority, CandidateSource, DisplayCandidate, OpaqueToken,
    PresentationEvent, UpdateFlag,
};
pub use snapshots::*;
pub use script::*;
