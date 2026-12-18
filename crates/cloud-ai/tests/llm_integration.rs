//! E5-D：LlmClient 生产化集成测试（本地 mock HTTP server）
//!
//! Gate：云端路径可上线——重试（5xx/429 退避）/ 不重试（4xx）/ 超时 /
//! 限流（token bucket）/ 熔断（短路）全部经真实 HTTP 往返验证。
//!
//! 真实云 API 测试（DeepSeek；密钥必须先通过偏好设置保存到 Secret Service）：
//! ```text
//! AURI_TEST_REAL_API=1 cargo test -p auri-cloud-ai --test llm_integration test_real_api_gated
//! ```
//! 测试不会从环境变量读取或打印密钥。
//! Secret Service 生命周期（仅使用合成密钥）：
//! AURI_TEST_SECRET_SERVICE=1 cargo test -p auri-cloud-ai --test llm_integration secret_service_store_rotate_delete_opt_in

mod mock_server;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{future::Future, pin::Pin};

use auri_cloud_ai::{
    AiContinuationClient, ContinuationEvent, CredentialError, CredentialProvider, CredentialSecret,
    CredentialState, LlmClient, SecretServiceCredentialStore,
};
use auri_config::{AiContinuationConfig, LlmConfig};

const OK_JSON: &str = r#"{"choices":[{"message":{"content":"你好\n世界"}}]}"#;

fn config_with(url: &str) -> LlmConfig {
    let mut c = LlmConfig::deepseek();
    c.api_url = url.to_string();
    c.timeout_secs = 2;
    c.retry_base_backoff_ms = 10;
    c.retry_max_backoff_ms = 50;
    c
}

fn run_async<F: std::future::Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(f)
}

#[derive(Default)]
struct FakeCredentials {
    secret: Mutex<Option<String>>,
}

impl FakeCredentials {
    fn with_secret(secret: Option<&str>) -> Self {
        Self {
            secret: Mutex::new(secret.map(str::to_owned)),
        }
    }
}

impl CredentialProvider for FakeCredentials {
    fn get<'a>(
        &'a self,
        _provider: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CredentialSecret>, CredentialError>> + Send + 'a>>
    {
        Box::pin(async move {
            Ok(self
                .secret
                .lock()
                .unwrap()
                .clone()
                .map(CredentialSecret::new))
        })
    }
}

fn test_client(config: LlmConfig) -> LlmClient {
    LlmClient::new_with_credentials(
        config,
        Arc::new(FakeCredentials::with_secret(Some("test-key"))),
    )
}

#[test]
fn credentials_are_refreshed_for_each_request() {
    let server = mock_server::MockServer::new(vec![(200, OK_JSON.into()), (200, OK_JSON.into())]);
    let credentials = Arc::new(FakeCredentials::with_secret(Some("key-one")));
    let client = LlmClient::new_with_credentials(config_with(&server.addr), credentials.clone());
    let cancel = AtomicBool::new(false);

    assert!(!run_async(client.predict("nihao", &[], &cancel)).is_empty());
    *credentials.secret.lock().unwrap() = Some("key-two".into());
    assert!(!run_async(client.predict("nihao", &[], &cancel)).is_empty());

    assert_eq!(
        server.authorization_headers(),
        vec![Some("Bearer key-one".into()), Some("Bearer key-two".into())]
    );
}

#[test]
fn recommend_sentence_returns_one_clean_sentence_and_maps_failures() {
    use auri_cloud_ai::LlmError;
    let ok = r#"{"choices":[{"message":{"content":"\n“今天天气很好”\n多余"}}]}"#;
    let server = mock_server::MockServer::new(vec![(200, ok.into())]);
    let client = test_client(config_with(&server.addr));
    let cancel = AtomicBool::new(false);
    let got =
        run_async(client.recommend_sentence("jin tian tian qi", "左", "右", &cancel)).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "今天天气很好");
    assert_eq!(server.request_count(), 1);

    // 401 is not retried and surfaces as Status(401) (helper → AuthError).
    let server = mock_server::MockServer::new(vec![(401, "{}".into())]);
    let client = test_client(config_with(&server.addr));
    assert_eq!(
        run_async(client.recommend_sentence("ni", "", "", &cancel)),
        Err(LlmError::Status(401))
    );
    assert_eq!(server.request_count(), 1);

    // No credential → no request, Credential error.
    let server = mock_server::MockServer::new(vec![(200, ok.into())]);
    let client = LlmClient::new_with_credentials(
        config_with(&server.addr),
        Arc::new(FakeCredentials::default()),
    );
    assert_eq!(
        run_async(client.recommend_sentence("ni", "", "", &cancel)),
        Err(LlmError::Credential)
    );
    assert_eq!(server.request_count(), 0);

    // Cancelled before the call.
    let server = mock_server::MockServer::new(vec![(200, ok.into())]);
    let client = test_client(config_with(&server.addr));
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        run_async(client.recommend_sentence("ni", "", "", &cancelled)),
        Err(LlmError::Cancelled)
    );
}

#[test]
fn missing_cloud_credential_does_not_send_request() {
    let server = mock_server::MockServer::new(vec![(200, OK_JSON.into())]);
    let client = LlmClient::new_with_credentials(
        config_with(&server.addr),
        Arc::new(FakeCredentials::default()),
    );
    let cancel = AtomicBool::new(false);

    assert!(run_async(client.predict("nihao", &[], &cancel)).is_empty());
    assert_eq!(server.request_count(), 0);
}

#[test]
fn continuation_uses_the_current_keyring_credential() {
    let server = mock_server::MockServer::new(vec![(200, OK_JSON.into())]);
    let credentials = Arc::new(FakeCredentials::with_secret(Some("continuation-key")));
    let mut config = config_with(&server.addr);
    config.enabled = true;
    let client = AiContinuationClient::new_with_credentials(
        config,
        AiContinuationConfig::default(),
        credentials,
    );
    let cancel = AtomicBool::new(false);
    let saw_done = AtomicBool::new(false);

    run_async(client.predict_stream(
        "输入上下文",
        "",
        &|event| {
            if matches!(event, ContinuationEvent::Done) {
                saw_done.store(true, Ordering::SeqCst);
            }
        },
        &cancel,
    ));

    assert!(saw_done.load(Ordering::SeqCst));
    assert_eq!(
        server.authorization_headers(),
        vec![Some("Bearer continuation-key".into())]
    );
}

#[test]
fn test_retry_on_5xx_then_success() {
    // 首 500 → 退避重试 → 200 产出候选（重试路径真实 HTTP 往返）
    let server = mock_server::MockServer::new(vec![(500, "{}".into()), (200, OK_JSON.into())]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 2;
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert_eq!(out.len(), 2, "重试后成功产出候选：{out:?}");
    assert_eq!(server.request_count(), 2, "一次重试");
}

#[test]
fn test_retry_backoff_on_429() {
    // 429（限流）→ 可重试 → 429 → 200（两次退避重试）
    let server = mock_server::MockServer::new(vec![
        (429, "{}".into()),
        (429, "{}".into()),
        (200, OK_JSON.into()),
    ]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 3;
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert_eq!(out.len(), 2);
    assert_eq!(server.request_count(), 3, "两次重试");
}

#[test]
fn test_no_retry_on_4xx() {
    // 401（鉴权）→ 不可重试 → 空且仅 1 次请求
    let server = mock_server::MockServer::new(vec![(401, "{}".into())]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 5;
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert!(out.is_empty(), "4xx 不重试且返回空");
    assert_eq!(server.request_count(), 1, "401 不重试");
}

#[test]
fn test_retries_exhausted_returns_empty() {
    // 全部 500 → 重试耗尽 → 空（不 panic、不阻塞）
    let server = mock_server::MockServer::new(vec![(500, "{}".into())]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 2;
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert!(out.is_empty());
    assert_eq!(server.request_count(), 3, "1 首发 + 2 重试");
}

#[test]
fn test_rate_limit_token_bucket_skips() {
    // rps=1：首发消耗唯一 token → 立即第二次被限流跳过（请求数不再增）
    let server = mock_server::MockServer::new(vec![(200, OK_JSON.into())]);
    let mut cfg = config_with(&server.addr);
    cfg.rate_limit_rps = Some(1.0);
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let first = run_async(client.predict("nihao", &[], &cancel));
    assert_eq!(first.len(), 2, "首发成功");
    assert_eq!(server.request_count(), 1);
    let second = run_async(client.predict("nihao", &[], &cancel));
    assert!(second.is_empty(), "无 token → 跳过（非阻塞）");
    assert_eq!(server.request_count(), 1, "被限流请求未发出");
}

#[test]
fn test_circuit_breaker_opens_and_skips() {
    // 连续失败 2 → 熔断开路 → 第三次直接跳过（服务端不再收到请求）
    let server = mock_server::MockServer::new(vec![(500, "{}".into())]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 0;
    cfg.circuit_open_after = 2;
    let client = test_client(cfg);
    let cancel = AtomicBool::new(false);
    let _ = run_async(client.predict("nihao", &[], &cancel));
    let _ = run_async(client.predict("nihao", &[], &cancel));
    assert_eq!(server.request_count(), 2);
    let third = run_async(client.predict("nihao", &[], &cancel));
    assert!(third.is_empty(), "熔断开路 → 跳过");
    assert_eq!(server.request_count(), 2, "短路后无新请求");
}

#[test]
fn test_cancel_during_backoff_returns_early() {
    // 首发失败后取消 → 退避中断立即返回空（协同取消不空转）
    let server = mock_server::MockServer::new(vec![(500, "{}".into())]);
    let mut cfg = config_with(&server.addr);
    cfg.max_retries = 5;
    cfg.retry_base_backoff_ms = 5000; // 长退避（取消应中断）
    let client = test_client(cfg);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let started = std::time::Instant::now();
    // 后台 100ms 后置取消（Arc 共享）
    let cancel_for_thread = std::sync::Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        cancel_for_thread.store(true, Ordering::SeqCst);
    });
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert!(out.is_empty(), "取消后返回空");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "取消中断退避（不等待 5s 退避）：{:?}",
        started.elapsed()
    );
    canceller.join().unwrap();
}

#[test]
fn secret_service_store_rotate_delete_opt_in() {
    if std::env::var("AURI_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        eprintln!("SKIP: 设置 AURI_TEST_SECRET_SERVICE=1 以验证桌面密钥环");
        return;
    }

    let provider = format!(
        "auri-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock must be after UNIX epoch")
            .as_nanos()
    );
    let store = SecretServiceCredentialStore;
    let result = run_async(async {
        store.delete(&provider).await?;
        store.store(&provider, "synthetic-secret-one").await?;
        let first = store.get(&provider).await?;
        if !first
            .as_ref()
            .is_some_and(|secret| secret.expose_secret() == "synthetic-secret-one")
        {
            return Err(CredentialError::OperationFailed);
        }

        store.store(&provider, "synthetic-secret-two").await?;
        let rotated = store.get(&provider).await?;
        if !rotated
            .as_ref()
            .is_some_and(|secret| secret.expose_secret() == "synthetic-secret-two")
        {
            return Err(CredentialError::OperationFailed);
        }

        store.delete(&provider).await?;
        if store.status(&provider).await? != CredentialState::NotConfigured {
            return Err(CredentialError::OperationFailed);
        }
        Ok::<(), CredentialError>(())
    });
    let cleanup = run_async(store.delete(&provider));

    assert!(cleanup.is_ok(), "synthetic test credential cleanup failed");
    assert!(result.is_ok(), "Secret Service lifecycle validation failed");
}

#[test]
fn test_real_api_gated() {
    // 真实云 API 测试门禁；凭据只能从 Secret Service 读取。
    if std::env::var("AURI_TEST_REAL_API").as_deref() != Ok("1") {
        eprintln!("SKIP: 设置 AURI_TEST_REAL_API=1 并先在偏好设置配置 DeepSeek");
        return;
    }
    let credentials = Arc::new(SecretServiceCredentialStore);
    match run_async(credentials.get("deepseek")) {
        Ok(Some(_)) => {}
        Ok(None) => panic!("DeepSeek credential is not configured in Secret Service"),
        Err(_) => panic!("DeepSeek credential could not be read from Secret Service"),
    }
    let mut cfg = LlmConfig::deepseek();
    cfg.enabled = true;
    cfg.max_retries = 1;
    let client = LlmClient::new_with_credentials(cfg, credentials);
    let cancel = AtomicBool::new(false);
    let out = run_async(client.predict("nihao", &[], &cancel));
    assert!(
        !out.is_empty(),
        "DeepSeek smoke test returned no candidates; check provider availability and model configuration"
    );
    eprintln!("real DeepSeek returned {} candidates", out.len());
}
