//! Cloud backend seam between the wire server and `auri-cloud-ai`.
//!
//! The daemon only talks to [`Backend`]; production wires [`LlmBackend`]
//! (`LlmClient::recommend_sentence` + `AiContinuationClient`), tests wire a fake.
//! Futures are `Send` boxed so request tasks can be `tokio::spawn`ed on the daemon's
//! `current_thread` runtime and aborted on `Cancel`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use auri_cloud_ai::{
    AiContinuationClient, ContinuationEvent, CredentialProvider, LlmClient, LlmError,
    SecretServiceCredentialStore,
};
use auri_cloud_proto::CloudHealthCode;
use auri_config::{AiContinuationConfig, LlmConfig};
use thiserror::Error;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why a request produced no usable answer. Maps onto wire [`CloudHealthCode`]s
/// (ADR-0019 §6) so the preference page never has to show a bare "no suggestion".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BackendError {
    /// Runtime cancelled the request: no reply is sent.
    #[error("cancelled")]
    Cancelled,
    /// LLM disabled / no endpoint configured. Protocol v2 has no dedicated code, so
    /// this is reported as `HelperMissing` ("helper cannot serve this plane").
    #[error("llm not configured")]
    NotConfigured,
    #[error("credential missing or rejected")]
    Auth,
    #[error("rate limited")]
    RateLimited,
    #[error("circuit open")]
    CircuitOpen,
    #[error("network error")]
    Network,
    #[error("timeout")]
    Timeout,
}

impl BackendError {
    /// Wire health code; `None` = send nothing.
    pub fn health_code(self) -> Option<CloudHealthCode> {
        Some(match self {
            Self::Cancelled => return None,
            Self::NotConfigured => CloudHealthCode::HelperMissing,
            Self::Auth => CloudHealthCode::AuthError,
            Self::RateLimited => CloudHealthCode::RateLimited,
            Self::CircuitOpen => CloudHealthCode::CircuitOpen,
            Self::Network => CloudHealthCode::NetworkError,
            Self::Timeout => CloudHealthCode::Timeout,
        })
    }
}

impl From<LlmError> for BackendError {
    fn from(e: LlmError) -> Self {
        match e {
            LlmError::Cancelled => Self::Cancelled,
            LlmError::NotConfigured => Self::NotConfigured,
            LlmError::Credential | LlmError::Status(401 | 403) => Self::Auth,
            LlmError::CircuitOpen => Self::CircuitOpen,
            LlmError::RateLimited | LlmError::Status(429) => Self::RateLimited,
            LlmError::Status(408 | 504) => Self::Timeout,
            LlmError::Exhausted | LlmError::Status(_) | LlmError::BadResponse => Self::Network,
        }
    }
}

/// One `SentenceRecommend` as seen by the backend (already windowed + anonymized by
/// the runtime, ADR-0019 §4).
pub struct SentenceInput<'a> {
    pub pinyin: &'a str,
    pub left: &'a str,
    pub right: &'a str,
    pub max_candidates: u16,
}

/// One Tab-ghost `Continuation`.
pub struct ContinuationInput<'a> {
    pub left: &'a str,
    pub right: &'a str,
    /// Host `field_purpose`; empty when unknown.
    pub task_context: &'a str,
    pub max_tokens: u16,
}

pub trait Backend: Send + Sync + 'static {
    /// `Ok` when the plane can serve requests, else the code to advertise in `HelloAck`.
    fn readiness(&self) -> CloudHealthCode;

    /// TOP-1 sentence(s). `max_candidates` is an upper bound; implementations return
    /// at most `max(1, max_candidates)` texts, best first. An empty vec = no answer.
    fn recommend<'a>(
        &'a self,
        input: SentenceInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<Vec<String>, BackendError>>;

    /// Raw continuation delta (empty string = refused / nothing to add).
    fn continue_text<'a>(
        &'a self,
        input: ContinuationInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<String, BackendError>>;
}

/// Production backend: OpenAI-compatible endpoint + Secret Service credentials.
pub struct LlmBackend {
    config: LlmConfig,
    llm: LlmClient,
    cont: AiContinuationClient,
}

impl LlmBackend {
    pub fn new(config: LlmConfig, continuation: AiContinuationConfig) -> Self {
        Self::with_credentials(config, continuation, Arc::new(SecretServiceCredentialStore))
    }

    pub fn with_credentials(
        config: LlmConfig,
        continuation: AiContinuationConfig,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Self {
        Self {
            llm: LlmClient::new_with_credentials(config.clone(), Arc::clone(&credentials)),
            cont: AiContinuationClient::new_with_credentials(
                config.clone(),
                continuation,
                credentials,
            ),
            config,
        }
    }
}

impl Backend for LlmBackend {
    fn readiness(&self) -> CloudHealthCode {
        if self.config.is_ready() {
            CloudHealthCode::Ok
        } else {
            CloudHealthCode::HelperMissing
        }
    }

    fn recommend<'a>(
        &'a self,
        input: SentenceInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<Vec<String>, BackendError>> {
        Box::pin(async move {
            if !self.config.is_ready() {
                return Err(BackendError::NotConfigured);
            }
            let cands = self
                .llm
                .recommend_sentence(input.pinyin, input.left, input.right, cancel)
                .await?;
            Ok(cands
                .into_iter()
                .take(usize::from(input.max_candidates).max(1))
                .map(|c| c.text)
                .collect())
        })
    }

    fn continue_text<'a>(
        &'a self,
        input: ContinuationInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<String, BackendError>> {
        Box::pin(async move {
            if !self.config.is_ready() {
                return Err(BackendError::NotConfigured);
            }
            let text = Mutex::new(String::new());
            let sink = |ev: ContinuationEvent| {
                if let ContinuationEvent::Token {
                    text: t,
                    is_final: true,
                    ..
                } = ev
                {
                    *text.lock().unwrap_or_else(|e| e.into_inner()) = t;
                }
            };
            let task = Some(input.task_context).filter(|t| !t.trim().is_empty());
            // The client folds SSE into one final Token; `max_tokens` from the wire is
            // advisory (the client pins its own cap — see crate docs, remaining gaps).
            self.cont
                .predict_stream_with_task_context(input.left, input.right, task, &sink, cancel)
                .await;
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(BackendError::Cancelled);
            }
            let out = std::mem::take(&mut *text.lock().unwrap_or_else(|e| e.into_inner()));
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_errors_map_to_health_codes() {
        let m = |e| BackendError::from(e).health_code();
        assert_eq!(m(LlmError::Cancelled), None);
        assert_eq!(m(LlmError::Credential), Some(CloudHealthCode::AuthError));
        assert_eq!(m(LlmError::Status(401)), Some(CloudHealthCode::AuthError));
        assert_eq!(m(LlmError::Status(403)), Some(CloudHealthCode::AuthError));
        assert_eq!(m(LlmError::Status(429)), Some(CloudHealthCode::RateLimited));
        assert_eq!(m(LlmError::RateLimited), Some(CloudHealthCode::RateLimited));
        assert_eq!(m(LlmError::CircuitOpen), Some(CloudHealthCode::CircuitOpen));
        assert_eq!(m(LlmError::Status(504)), Some(CloudHealthCode::Timeout));
        assert_eq!(
            m(LlmError::Status(418)),
            Some(CloudHealthCode::NetworkError)
        );
        assert_eq!(m(LlmError::Exhausted), Some(CloudHealthCode::NetworkError));
        assert_eq!(
            m(LlmError::BadResponse),
            Some(CloudHealthCode::NetworkError)
        );
        assert_eq!(
            m(LlmError::NotConfigured),
            Some(CloudHealthCode::HelperMissing)
        );
    }

    #[test]
    fn disabled_llm_is_not_ready_and_never_calls_out() {
        let backend = LlmBackend::new(LlmConfig::default(), AiContinuationConfig::default());
        assert_eq!(backend.readiness(), CloudHealthCode::HelperMissing);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let cancel = AtomicBool::new(false);
        let r = rt.block_on(backend.recommend(
            SentenceInput {
                pinyin: "ni",
                left: "",
                right: "",
                max_candidates: 1,
            },
            &cancel,
        ));
        assert_eq!(r, Err(BackendError::NotConfigured));
        let r = rt.block_on(backend.continue_text(
            ContinuationInput {
                left: "a",
                right: "",
                task_context: "",
                max_tokens: 8,
            },
            &cancel,
        ));
        assert_eq!(r, Err(BackendError::NotConfigured));
    }
}
