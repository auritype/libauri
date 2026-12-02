use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use reqwest::header::HeaderValue;
use secret_service::{EncryptionType, SecretService};
use thiserror::Error;
use zeroize::Zeroizing;

const APPLICATION: &str = "auritype-ime";
const CREDENTIAL_TYPE: &str = "llm-api-key";
const SCOPE: &str = "user";
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    #[error("Secret Service is unavailable")]
    Unavailable,
    #[error("Secret Service keyring is locked")]
    Locked,
    #[error("Credential provider is invalid")]
    InvalidProvider,
    #[error("Credential value is invalid")]
    InvalidSecret,
    #[error("Secret Service operation failed")]
    OperationFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialState {
    Configured,
    NotConfigured,
    Locked,
}

pub struct CredentialSecret(Zeroizing<String>);

impl CredentialSecret {
    pub fn new(secret: String) -> Self {
        Self(Zeroizing::new(secret))
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for CredentialSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CredentialSecret")
            .field(&"[REDACTED]")
            .finish()
    }
}

pub fn authorization_header(secret: &CredentialSecret) -> Result<HeaderValue, CredentialError> {
    let mut value = Zeroizing::new(String::with_capacity(secret.expose_secret().len() + 7));
    value.push_str("Bearer ");
    value.push_str(secret.expose_secret());
    let mut header = HeaderValue::from_str(&value).map_err(|_| CredentialError::InvalidSecret)?;
    header.set_sensitive(true);
    Ok(header)
}

pub trait CredentialProvider: Send + Sync {
    fn get<'a>(
        &'a self,
        provider: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CredentialSecret>, CredentialError>> + Send + 'a>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SecretServiceCredentialStore;

impl SecretServiceCredentialStore {
    pub async fn store(&self, provider: &str, secret: &str) -> Result<(), CredentialError> {
        validate_provider(provider)?;
        if secret.is_empty() || secret.len() > 4096 || secret.contains('\0') {
            return Err(CredentialError::InvalidSecret);
        }

        bounded(async {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|_| CredentialError::Unavailable)?;
            let collection = service
                .get_default_collection()
                .await
                .map_err(|_| CredentialError::OperationFailed)?;
            collection
                .create_item(
                    "AuriType API credential",
                    attributes(provider),
                    secret.as_bytes(),
                    true,
                    "text/plain",
                )
                .await
                .map_err(|_| CredentialError::OperationFailed)?;
            Ok(())
        })
        .await
    }

    pub async fn delete(&self, provider: &str) -> Result<(), CredentialError> {
        validate_provider(provider)?;

        bounded(async {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|_| CredentialError::Unavailable)?;
            let items = service
                .search_items(attributes(provider))
                .await
                .map_err(|_| CredentialError::OperationFailed)?;
            for item in items.unlocked.into_iter().chain(items.locked) {
                item.delete()
                    .await
                    .map_err(|_| CredentialError::OperationFailed)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn status(&self, provider: &str) -> Result<CredentialState, CredentialError> {
        validate_provider(provider)?;

        bounded(async {
            let service = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|_| CredentialError::Unavailable)?;
            let items = service
                .search_items(attributes(provider))
                .await
                .map_err(|_| CredentialError::OperationFailed)?;
            if !items.unlocked.is_empty() {
                Ok(CredentialState::Configured)
            } else if !items.locked.is_empty() {
                Ok(CredentialState::Locked)
            } else {
                Ok(CredentialState::NotConfigured)
            }
        })
        .await
    }
}

impl CredentialProvider for SecretServiceCredentialStore {
    fn get<'a>(
        &'a self,
        provider: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CredentialSecret>, CredentialError>> + Send + 'a>>
    {
        Box::pin(async move {
            validate_provider(provider)?;
            bounded(async {
                let service = SecretService::connect(EncryptionType::Dh)
                    .await
                    .map_err(|_| CredentialError::Unavailable)?;
                let items = service
                    .search_items(attributes(provider))
                    .await
                    .map_err(|_| CredentialError::OperationFailed)?;
                if let Some(item) = items.unlocked.first() {
                    let mut secret = Zeroizing::new(
                        item.get_secret()
                            .await
                            .map_err(|_| CredentialError::OperationFailed)?,
                    );
                    let value =
                        String::from_utf8(std::mem::take(&mut *secret)).map_err(|error| {
                            let _discarded = Zeroizing::new(error.into_bytes());
                            CredentialError::InvalidSecret
                        })?;
                    return Ok(Some(CredentialSecret::new(value)));
                }
                if !items.locked.is_empty() {
                    return Err(CredentialError::Locked);
                }
                Ok(None)
            })
            .await
        })
    }
}

fn validate_provider(provider: &str) -> Result<(), CredentialError> {
    if provider.is_empty()
        || provider.len() > 64
        || !provider
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(CredentialError::InvalidProvider);
    }
    Ok(())
}

fn attributes(provider: &str) -> HashMap<&'static str, &str> {
    HashMap::from([
        ("application", APPLICATION),
        ("credential_type", CREDENTIAL_TYPE),
        ("scope", SCOPE),
        ("provider", provider),
    ])
}

async fn bounded<T>(
    operation: impl Future<Output = Result<T, CredentialError>>,
) -> Result<T, CredentialError> {
    tokio::time::timeout(OPERATION_TIMEOUT, operation)
        .await
        .map_err(|_| CredentialError::Unavailable)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeProvider(Mutex<HashMap<String, String>>);

    impl CredentialProvider for FakeProvider {
        fn get<'a>(
            &'a self,
            provider: &'a str,
        ) -> Pin<
            Box<dyn Future<Output = Result<Option<CredentialSecret>, CredentialError>> + Send + 'a>,
        > {
            Box::pin(async move {
                Ok(self
                    .0
                    .lock()
                    .unwrap()
                    .get(provider)
                    .map(|secret| CredentialSecret::new(secret.clone())))
            })
        }
    }

    #[tokio::test]
    async fn fake_provider_reads_the_latest_provider_secret() {
        let provider = FakeProvider::default();
        provider
            .0
            .lock()
            .unwrap()
            .insert("deepseek".into(), "test-key".into());

        let key = provider.get("deepseek").await.unwrap().unwrap();
        assert_eq!(key.expose_secret(), "test-key");
        assert!(!format!("{key:?}").contains("test-key"));
        assert!(provider.get("gemini").await.unwrap().is_none());
    }

    #[test]
    fn provider_names_are_bounded_and_nonempty() {
        assert!(validate_provider("deepseek").is_ok());
        assert!(validate_provider("custom-provider.1").is_ok());
        assert_eq!(validate_provider(""), Err(CredentialError::InvalidProvider));
        assert_eq!(
            validate_provider("../deepseek"),
            Err(CredentialError::InvalidProvider)
        );
    }

    #[test]
    fn errors_do_not_include_secret_service_diagnostics() {
        assert_eq!(
            CredentialError::OperationFailed.to_string(),
            "Secret Service operation failed"
        );
    }

    #[test]
    fn authorization_header_debug_does_not_expose_secret() {
        let secret = CredentialSecret::new("synthetic-canary-secret".into());
        let header = authorization_header(&secret).unwrap();

        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("synthetic-canary-secret"));
    }
}
