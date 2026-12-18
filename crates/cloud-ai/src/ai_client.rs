//! OpenAI-compatible chat/completions client (cloud, local, or any other endpoint).
//!
//! Provider is a label only. URL, model, and optional Bearer key come from `LlmConfig`.
//! 配置通过 `auri_config::LlmConfig` 注入。
//! E5：重试（分类退避）/ 限流（token bucket）/ 熔断（连续失败短路）——
//! 全部 best effort，失败/被限流一律返回空（**绝不阻塞调用方**）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use auri_config::LlmConfig;
use auri_protocol::LlmReuseKey;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::credentials::{
    authorization_header, CredentialError, CredentialProvider, SecretServiceCredentialStore,
};
use crate::rate_limit::TokenBucket;
use crate::retry::{classify_status, Backoff, CircuitBreaker, RetryClass};

/// ADR-0019 云语句 TOP-1：系统提示（一句、无候选列表、无解释）。
const SENTENCE_SYSTEM_PROMPT: &str = "你是一个中文输入法的整句推荐引擎。用户输入了一整句的拼音，\
    请结合给出的上文和下文，写出用户最可能想输入的【一句】中文。\
    只输出这一句中文文本：不要解释、不要引号、不要换行、不要重复上文或下文、不要输出拼音。";

/// 云语句 TOP-1 的用户消息：上文 / 下文缺省时不写那一行；**不含任何候选列表**。
pub fn format_sentence_user_prompt(left: &str, right: &str, pinyin: &str) -> String {
    let mut prompt = String::new();
    if !left.is_empty() {
        prompt.push_str("上文: ");
        prompt.push_str(left);
        prompt.push('\n');
    }
    if !right.is_empty() {
        prompt.push_str("下文: ");
        prompt.push_str(right);
        prompt.push('\n');
    }
    prompt.push_str("拼音: ");
    prompt.push_str(pinyin);
    prompt.push_str("\n请只输出一句最可能的中文：");
    prompt
}

/// 把模型原始输出收成一句：取首个非空行，去首尾空白与成对包裹引号；含控制字符 → 空。
pub fn parse_sentence_output(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line = line
        .trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | '「' | '」'))
        .trim();
    if line.chars().any(char::is_control) {
        return String::new();
    }
    line.to_string()
}

/// 云调用失败原因（公开：helper 据此映射 `CloudHealthCode`；`predict` 仍吞错返回空）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmError {
    /// 调用方取消（不应回复）。
    Cancelled,
    /// `api_url` / `model` 未配置。
    NotConfigured,
    /// 无凭证 / 凭证无效 / Secret Service 不可用或锁定。
    Credential,
    CircuitOpen,
    RateLimited,
    /// 重试耗尽（网络 / 超时 / 5xx）。
    Exhausted,
    /// 非 2xx 终态（4xx 不重试）。
    Status(u16),
    /// 响应体不是预期的 chat/completions JSON。
    BadResponse,
}

/// Shared cache so breaker / rate-limit accumulate across AiRequests.
pub type LlmClientCache = Mutex<Option<(LlmReuseKey, Arc<LlmClient>)>>;

/// Return a cached `LlmClient` when `config.reuse_key()` matches; otherwise rebuild.
pub fn get_or_reuse_llm(cache: &LlmClientCache, config: LlmConfig) -> Arc<LlmClient> {
    get_or_reuse_llm_with_credentials(cache, config, Arc::new(SecretServiceCredentialStore))
}

pub fn get_or_reuse_llm_with_credentials(
    cache: &LlmClientCache,
    config: LlmConfig,
    credentials: Arc<dyn CredentialProvider>,
) -> Arc<LlmClient> {
    let key = config.reuse_key();
    let mut guard = cache.lock().unwrap();
    if let Some((k, client)) = guard.as_ref() {
        if *k == key {
            return Arc::clone(client);
        }
    }
    let client = Arc::new(LlmClient::new_with_credentials(config, credentials));
    *guard = Some((key, Arc::clone(&client)));
    client
}

/// AI 候选词（内部使用）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AICandidate {
    pub text: String,
    pub confidence: f32,
}

// ── OpenAI 兼容 API 类型 ──

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: u32,
    temperature: f32,
}

#[derive(Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessageContent,
}

#[derive(Deserialize)]
struct ChatMessageContent {
    content: String,
}

/// 云端 LLM 客户端
pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
    credentials: Arc<dyn CredentialProvider>,
    /// E5：重试/限流/熔断共享状态（跨请求累积；每请求独立退避序列）
    retry_state: Mutex<RetryState>,
}

/// E5 共享重试状态（熔断器 + 可选限流桶）
struct RetryState {
    breaker: CircuitBreaker,
    bucket: Option<TokenBucket>,
}

/// E5 发送失败原因（调用方一律返回空 + warn）
#[derive(Debug)]
enum SendError {
    Cancelled,
    MissingCredential,
    Credential(CredentialError),
    CircuitOpen,
    RateLimited,
    Exhausted,
}

impl LlmClient {
    pub fn new(config: LlmConfig) -> Self {
        Self::new_with_credentials(config, Arc::new(SecretServiceCredentialStore))
    }

    pub fn new_with_credentials(
        config: LlmConfig,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(config.timeout_secs.max(1)))
            .build()
            .unwrap_or_default();

        let retry_state = RetryState {
            breaker: CircuitBreaker::new(
                config.circuit_open_after,
                std::time::Duration::from_secs(config.timeout_secs.max(1) * 2),
            ),
            bucket: config.rate_limit_rps.map(TokenBucket::new),
        };

        Self {
            http,
            config,
            credentials,
            retry_state: Mutex::new(retry_state),
        }
    }

    async fn request_authorization(
        &self,
        cancel: &AtomicBool,
    ) -> Result<Option<HeaderValue>, SendError> {
        let credential = tokio::select! {
            result = self.credentials.get(&self.config.provider) => result,
            _ = Self::cancel_signal(cancel) => return Err(SendError::Cancelled),
        };
        match credential {
            Ok(Some(secret)) => authorization_header(&secret)
                .map(Some)
                .map_err(SendError::Credential),
            Ok(None) if self.config.provider == "local" => Ok(None),
            Ok(None) => Err(SendError::MissingCredential),
            Err(error) => Err(SendError::Credential(error)),
        }
    }

    fn authorized_post_with_header(
        &self,
        authorization: Option<HeaderValue>,
    ) -> reqwest::RequestBuilder {
        let builder = self.http.post(&self.config.api_url);
        match authorization {
            Some(header) => builder.header("Authorization", header),
            None => builder,
        }
    }

    /// E5-B/C：带重试/限流/熔断的请求发送（非阻塞 best effort；失败 → Err）
    ///
    /// - 熔断开路 / 被限流 → 立即 Err（不等待）；
    /// - 429/5xx/网络/超时 → 指数退避重试（尊重取消）；4xx → 原样返回（不重试）；
    /// - 全部重试耗尽 → Err（调用方返回空，云端路径可上线语义：坏状态不阻塞按键）。
    async fn send_with_retry(
        &self,
        builder: reqwest::RequestBuilder,
        cancel: &AtomicBool,
    ) -> Result<reqwest::Response, SendError> {
        let mut backoff = Backoff::new(
            self.config.retry_base_backoff_ms,
            self.config.retry_max_backoff_ms,
        );
        let mut attempt: u32 = 0;
        loop {
            // 熔断 / 限流检查（短临界区；非阻塞拒绝）
            {
                let mut st = self.retry_state.lock().unwrap();
                if st.breaker.is_open(Instant::now()) {
                    warn!("LLM circuit open: skipping request (best effort)");
                    return Err(SendError::CircuitOpen);
                }
                if let Some(bucket) = st.bucket.as_mut() {
                    if !bucket.try_acquire(Instant::now()) {
                        warn!("LLM rate limited: skipping request (best effort)");
                        return Err(SendError::RateLimited);
                    }
                }
            }

            let response = tokio::select! {
                resp = builder.try_clone().expect("RequestBuilder clone").send() => resp,
                _ = Self::cancel_signal(cancel) => {
                    debug!("LLM request cancelled");
                    return Err(SendError::Cancelled);
                }
            };

            match response {
                Ok(resp) => match classify_status(Some(resp.status().as_u16())) {
                    RetryClass::Success => {
                        self.retry_state.lock().unwrap().breaker.record_success();
                        return Ok(resp);
                    }
                    RetryClass::Retryable => {
                        self.retry_state.lock().unwrap().breaker.record_failure();
                        debug!(
                            "LLM retryable status {} (attempt {})",
                            resp.status(),
                            attempt + 1
                        );
                    }
                    RetryClass::NonRetryable => {
                        // 4xx（鉴权/参数）→ 不重试；原样返回由调用方按既有行为处理
                        return Ok(resp);
                    }
                },
                Err(e) => {
                    self.retry_state.lock().unwrap().breaker.record_failure();
                    debug!("LLM request error (attempt {}): {e}", attempt + 1);
                }
            }

            if attempt >= self.config.max_retries {
                warn!(
                    "LLM retries exhausted ({}) for provider {}",
                    attempt, self.config.provider
                );
                return Err(SendError::Exhausted);
            }
            let delay_ms = backoff.delay_ms();
            debug!(
                "LLM retry backoff {delay_ms}ms (attempt {}/{})",
                attempt + 1,
                self.config.max_retries
            );
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                _ = Self::cancel_signal(cancel) => {
                    debug!("LLM request cancelled during backoff");
                    return Err(SendError::Cancelled);
                }
            }
            attempt += 1;
        }
    }

    /// 发送续写请求，返回候选词列表
    pub async fn predict(
        &self,
        preedit: &str,
        context: &[String],
        cancel: &AtomicBool,
    ) -> Vec<AICandidate> {
        if !self.config.has_endpoint() {
            warn!("LLM endpoint not set (configure llm.api_url and llm.model)");
            return Vec::new();
        }

        let system_prompt = "你是一个中文输入法助手。用户正在输入拼音，请根据上文预测用户想要输入的完整中文短语。只返回预测的中文文本，每行一个候选，不要返回其他内容。";

        let ctx_str = if context.is_empty() {
            String::new()
        } else {
            format!("上文: {}\n", context.join(""))
        };

        let user_prompt = format!(
            "{}当前拼音输入: {}\n请预测{}个最可能的中文候选短语：",
            ctx_str, preedit, self.config.max_candidates
        );

        let request = ChatRequest {
            model: self.config.model.clone(),
            messages: vec![
                ChatMessage {
                    role: "system".into(),
                    content: system_prompt.into(),
                },
                ChatMessage {
                    role: "user".into(),
                    content: user_prompt,
                },
            ],
            max_tokens: 100,
            // P3-F N2：采样温度参数化（`LlmConfig.temperature`，默认 0.3）
            temperature: self.config.temperature,
        };

        let started = Instant::now();

        // E5：重试/限流/熔断（best effort；失败/取消 → 空）
        let authorization = match self.request_authorization(cancel).await {
            Ok(header) => header,
            Err(SendError::Cancelled) => return Vec::new(),
            Err(SendError::MissingCredential) => {
                warn!(
                    "LLM credential is not configured for provider {}",
                    self.config.provider
                );
                return Vec::new();
            }
            Err(SendError::Credential(error)) => {
                warn!("LLM credential lookup failed: {error}");
                return Vec::new();
            }
            Err(error) => {
                warn!("LLM request preparation failed: {error:?}");
                return Vec::new();
            }
        };
        let builder = self
            .authorized_post_with_header(authorization)
            .json(&request);
        let response = match self.send_with_retry(builder, cancel).await {
            Ok(resp) => resp,
            Err(e) => {
                warn!(
                    "{}: {e:?}",
                    auri_protocol::diagnostics::format_llm_op_failed("request")
                );
                return Vec::new();
            }
        };

        let elapsed = started.elapsed().as_millis() as u64;
        debug!("LLM response in {}ms", elapsed);

        if !response.status().is_success() {
            warn!(
                "{}",
                auri_protocol::diagnostics::format_llm_api_status(response.status())
            );
            return Vec::new();
        }
        match response.json::<ChatResponse>().await {
            Ok(chat) => {
                if chat.choices.is_empty() {
                    return Vec::new();
                }
                let content = &chat.choices[0].message.content;
                let candidates: Vec<AICandidate> = content
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(self.config.max_candidates)
                    .enumerate()
                    .map(|(i, line)| AICandidate {
                        text: line.trim().to_string(),
                        confidence: 0.9 - (i as f32 * 0.1),
                    })
                    .collect();
                info!(
                    "{}",
                    auri_protocol::diagnostics::format_llm_result_count(
                        "predict",
                        candidates.len(),
                        elapsed,
                    )
                );
                candidates
            }
            Err(e) => {
                warn!("Failed to parse LLM response: {}", e);
                Vec::new()
            }
        }
    }

    /// ADR-0019 云语句 TOP-1：由 `left` / `right` / `pinyin` 请求**一句**整句中文。
    ///
    /// 不携带候选列表；成功时返回 0 或 1 条。失败原因经
    /// [`LlmError`] 上报，供 helper 映射健康码（`predict` 的「失败即空」会丢掉原因）。
    pub async fn recommend_sentence(
        &self,
        pinyin: &str,
        left: &str,
        right: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<AICandidate>, LlmError> {
        if !self.config.has_endpoint() {
            warn!("LLM endpoint not set (configure llm.api_url and llm.model)");
            return Err(LlmError::NotConfigured);
        }
        let request = ChatRequest {
            model: self.config.model.clone(),
            messages: vec![
                ChatMessage {
                    role: "system".into(),
                    content: SENTENCE_SYSTEM_PROMPT.into(),
                },
                ChatMessage {
                    role: "user".into(),
                    content: format_sentence_user_prompt(left, right, pinyin),
                },
            ],
            max_tokens: 64,
            temperature: self.config.temperature,
        };

        let started = Instant::now();
        let authorization = match self.request_authorization(cancel).await {
            Ok(header) => header,
            Err(SendError::Cancelled) => return Err(LlmError::Cancelled),
            Err(SendError::MissingCredential) => {
                warn!(
                    "LLM credential is not configured for provider {}",
                    self.config.provider
                );
                return Err(LlmError::Credential);
            }
            Err(SendError::Credential(error)) => {
                warn!("LLM credential lookup failed: {error}");
                return Err(LlmError::Credential);
            }
            Err(error) => {
                warn!("LLM request preparation failed: {error:?}");
                return Err(LlmError::Exhausted);
            }
        };
        let builder = self
            .authorized_post_with_header(authorization)
            .json(&request);
        let response = match self.send_with_retry(builder, cancel).await {
            Ok(resp) => resp,
            Err(SendError::Cancelled) => return Err(LlmError::Cancelled),
            Err(SendError::CircuitOpen) => return Err(LlmError::CircuitOpen),
            Err(SendError::RateLimited) => return Err(LlmError::RateLimited),
            Err(e) => {
                warn!(
                    "{}: {e:?}",
                    auri_protocol::diagnostics::format_llm_op_failed("recommend_sentence")
                );
                return Err(LlmError::Exhausted);
            }
        };
        let elapsed = started.elapsed().as_millis() as u64;
        if !response.status().is_success() {
            warn!(
                "{}",
                auri_protocol::diagnostics::format_llm_api_status(response.status())
            );
            return Err(LlmError::Status(response.status().as_u16()));
        }
        let chat = tokio::select! {
            r = response.json::<ChatResponse>() => r,
            _ = Self::cancel_signal(cancel) => return Err(LlmError::Cancelled),
        };
        match chat {
            Ok(chat) => {
                let text = chat
                    .choices
                    .first()
                    .map(|c| parse_sentence_output(&c.message.content))
                    .unwrap_or_default();
                let out: Vec<AICandidate> = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![AICandidate {
                        text,
                        confidence: 0.9,
                    }]
                };
                info!(
                    "{}",
                    auri_protocol::diagnostics::format_llm_result_count(
                        "recommend_sentence",
                        out.len(),
                        elapsed,
                    )
                );
                Ok(out)
            }
            Err(e) => {
                warn!("Failed to parse LLM response: {}", e);
                Err(LlmError::BadResponse)
            }
        }
    }

    async fn cancel_signal(cancel: &AtomicBool) {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_or_reuse_llm_returns_same_arc_for_same_key() {
        let cache: LlmClientCache = Mutex::new(None);
        let mut cfg = LlmConfig::deepseek();
        cfg.enabled = true;
        let a = get_or_reuse_llm(&cache, cfg.clone());
        let b = get_or_reuse_llm(&cache, cfg.clone());
        assert!(Arc::ptr_eq(&a, &b), "same reuse_key must share client");
        cfg.model = "other-model".into();
        let c = get_or_reuse_llm(&cache, cfg);
        assert!(!Arc::ptr_eq(&a, &c), "config change rebuilds client");
    }

    #[test]
    fn reuse_key_stable_for_identical_config() {
        let a = LlmConfig::deepseek();
        let b = LlmConfig::deepseek();
        assert_eq!(a.reuse_key(), b.reuse_key());
    }

    #[test]
    fn test_llm_client_missing_endpoint_returns_empty() {
        let mut cfg = LlmConfig::deepseek();
        cfg.api_url.clear();
        let client = LlmClient::new(cfg);
        let cancel = AtomicBool::new(false);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(client.predict("nihao", &[], &cancel));
        assert!(result.is_empty());
    }

    #[test]
    fn sentence_prompt_has_context_and_pinyin_but_no_candidate_list() {
        let p = format_sentence_user_prompt("今天", "很好。", "tian qi");
        assert!(p.starts_with("上文: 今天\n下文: 很好。\n拼音: tian qi\n"));
        assert!(!p.contains("候选"));
        let p = format_sentence_user_prompt("", "", "ni hao");
        assert!(p.starts_with("拼音: ni hao\n"));
        assert!(!p.contains("上文:") && !p.contains("下文:"));
    }

    #[test]
    fn sentence_output_is_one_clean_line() {
        assert_eq!(
            parse_sentence_output("\n  “今天天气很好”\n第二行"),
            "今天天气很好"
        );
        assert_eq!(parse_sentence_output(""), "");
        assert_eq!(parse_sentence_output("a\u{7}b"), "");
    }

    #[test]
    fn recommend_sentence_without_endpoint_is_not_configured() {
        let mut cfg = LlmConfig::deepseek();
        cfg.api_url.clear();
        let client = LlmClient::new(cfg);
        let cancel = AtomicBool::new(false);
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(
            rt.block_on(client.recommend_sentence("ni", "", "", &cancel)),
            Err(LlmError::NotConfigured)
        );
    }

    #[test]
    fn test_preset_configs() {
        let d = LlmConfig::deepseek();
        assert_eq!(d.provider, "deepseek");
        assert_eq!(d.model, "deepseek-chat");
        let a = LlmConfig::alibaba();
        assert_eq!(a.provider, "alibaba");
        assert_eq!(a.model, "qwen-plus");
        let o = LlmConfig::openai();
        assert_eq!(o.provider, "openai");
        assert_eq!(o.model, "gpt-4o-mini");
        let x = LlmConfig::grok();
        assert_eq!(x.provider, "grok");
        assert_eq!(x.model, "grok-4.6");
        assert!(x.api_url.contains("api.x.ai"));
        let local = LlmConfig::local();
        assert_eq!(local.provider, "local");
        assert!(local.api_url.contains("127.0.0.1"));
    }
}
