//! `auritype-cloud-helper` — the optional cloud sidecar (ADR-0019).
//!
//! `libauri` never links an HTTP/TLS stack or reads credentials; this process does
//! both. Two roles:
//!
//! * **daemon** (default): listens on `$XDG_RUNTIME_DIR/auritype/cloud.sock` (or a
//!   systemd-activated fd 3), speaks `auri-cloud-proto` v2 and answers
//!   `SentenceRecommend` (TOP-1 sentence via `LlmClient::recommend_sentence`) and
//!   `Continuation` (Tab ghost via `AiContinuationClient`). Exits after
//!   [`server::IDLE_EXIT_SECS`] with nothing in flight.
//! * **credential CLI**: `credential store|delete|status|migrate-legacy` — the only
//!   writer of API keys (Secret Service), secrets via stdin only.
//!
//! Remaining gaps (see the crate README in the change summary): wire `max_tokens` is
//! advisory (the continuation client pins its own cap), continuation failures are
//! reported as an empty answer (the client swallows the cause), and protocol v2 has
//! no dedicated "not configured" health code (`HelperMissing` is used).

pub mod backend;
pub mod config;
pub mod credential;
pub mod server;

pub use backend::{Backend, BackendError, LlmBackend};
pub use server::{
    bind_or_inherit, bind_path, serve, ExitReason, ServerOptions, HELLO_TIMEOUT, IDLE_EXIT_SECS,
    MAX_CONNECTIONS, MAX_IN_FLIGHT,
};
