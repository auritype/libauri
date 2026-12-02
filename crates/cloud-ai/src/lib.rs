//! auri-cloud-ai —— P（Async）Async Cloud Enhancement（G0.12 落位）
//!
//! 权威依据：`docs/architecture/crate-map.md` §1（crate `cloud-ai` = P Async）。
//! G0.12（2026-08-17）：从 crates/capabilities 拆入 ai_client（LlmClient 传输层）
//! 与 ai_continuation（AiContinuationClient）。
//! 铁律：cloud-ai **不直接写 CoreState**（A8）；云结果经 kernel/runtime 准入
//! （ResultStamp + dependency_mask，G10）；禁直接晋升 Observed Memory / 越
//! Hard Config（K3/K4）。

pub mod ai_client;
pub mod ai_continuation;
pub mod credentials;
pub mod rate_limit;
pub mod retry;

pub use ai_client::{
    format_sentence_user_prompt, get_or_reuse_llm, get_or_reuse_llm_with_credentials,
    parse_sentence_output, AICandidate, LlmClient, LlmClientCache, LlmError,
};
pub use ai_continuation::{
    build_continuation_user_prompt, parse_continuation_output, should_skip_continuation,
    AiContinuationClient, ContinuationCandidate, ContinuationEvent, CONTINUATION_SYSTEM_PROMPT,
};
pub use credentials::{
    authorization_header, CredentialError, CredentialProvider, CredentialSecret, CredentialState,
    SecretServiceCredentialStore,
};
pub use rate_limit::TokenBucket;
pub use retry::{classify_status, Backoff, CircuitBreaker, RetryClass};
