//! `credential store|delete|status|migrate-legacy` — the only writer of LLM keys.
//!
//! Provider names come from argv; secrets only ever from **stdin** (never argv, so
//! they cannot leak via `/proc/*/cmdline`). Secret buffers are zeroized. Exit codes
//! are the absolute values of the matching `AURI_ERR_*` statuses:
//! `0` ok, `2` invalid argument/input, `6` unavailable (Secret Service down/locked),
//! `8` internal.

use std::io::{self, Read};
use std::path::Path;

use auri_cloud_ai::{CredentialError, CredentialState, SecretServiceCredentialStore};
use thiserror::Error;
use zeroize::Zeroizing;

pub const EXIT_OK: u8 = 0;
/// `-AURI_ERR_INVALID_ARG`
pub const EXIT_INVALID: u8 = 2;
/// `-AURI_ERR_UNAVAILABLE`
pub const EXIT_UNAVAILABLE: u8 = 6;
/// `-AURI_ERR_INTERNAL`
pub const EXIT_INTERNAL: u8 = 8;

/// Mirrors the 4096-byte cap enforced by `SecretServiceCredentialStore::store`.
pub const MAX_SECRET_BYTES: usize = 4096;
/// Provider assumed for a legacy `[llm]` table that lacks `provider` (`LlmConfig` default).
pub const DEFAULT_PROVIDER: &str = "deepseek";

#[derive(Debug, Error)]
pub enum CmdError {
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error("invalid input: {0}")]
    Invalid(&'static str),
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

impl CmdError {
    pub fn exit_code(&self) -> u8 {
        match self {
            CmdError::Credential(e) => exit_code_for(*e),
            CmdError::Invalid(_) => EXIT_INVALID,
            CmdError::Io(_) => EXIT_INTERNAL,
        }
    }
}

pub fn exit_code_for(e: CredentialError) -> u8 {
    match e {
        CredentialError::InvalidProvider | CredentialError::InvalidSecret => EXIT_INVALID,
        CredentialError::Unavailable | CredentialError::Locked => EXIT_UNAVAILABLE,
        CredentialError::OperationFailed => EXIT_INTERNAL,
    }
}

/// Stable machine-readable word for `credential status` (stdout).
pub fn state_word(s: CredentialState) -> &'static str {
    match s {
        CredentialState::Configured => "configured",
        CredentialState::NotConfigured => "not-configured",
        CredentialState::Locked => "locked",
    }
}

/// Read the secret from `input` (stdin): at most [`MAX_SECRET_BYTES`], one trailing
/// `\n` / `\r\n` stripped, non-empty UTF-8 without NUL.
pub fn read_secret(mut input: impl Read) -> Result<Zeroizing<String>, CmdError> {
    let mut buf = Zeroizing::new(Vec::with_capacity(256));
    (&mut input)
        .take(MAX_SECRET_BYTES as u64 + 2) // room for a trailing CRLF
        .read_to_end(&mut buf)?;
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.is_empty() {
        return Err(CmdError::Invalid("empty secret"));
    }
    if buf.len() > MAX_SECRET_BYTES {
        return Err(CmdError::Invalid("secret too long"));
    }
    if buf.contains(&0) {
        return Err(CmdError::Invalid("secret contains NUL"));
    }
    let s = std::str::from_utf8(&buf).map_err(|_| CmdError::Invalid("secret is not UTF-8"))?;
    Ok(Zeroizing::new(s.to_owned()))
}

pub async fn store(provider: &str, secret_input: impl Read) -> Result<(), CmdError> {
    let secret = read_secret(secret_input)?;
    SecretServiceCredentialStore
        .store(provider, &secret)
        .await?;
    Ok(())
}

pub async fn delete(provider: &str) -> Result<(), CmdError> {
    SecretServiceCredentialStore.delete(provider).await?;
    Ok(())
}

pub async fn status(provider: &str) -> Result<CredentialState, CmdError> {
    Ok(SecretServiceCredentialStore.status(provider).await?)
}

// ---------------------------------------------------------------------------
// migrate-legacy
// ---------------------------------------------------------------------------

/// A legacy plaintext `[llm].api_key` found in a config file.
pub struct LegacyKey {
    pub provider: String,
    pub api_key: Zeroizing<String>,
    /// The file contents with every `[llm].api_key` line removed (no key material).
    pub stripped: String,
}

/// Pure analysis step: find `[llm].api_key`, derive the provider and produce the
/// stripped text. `Ok(None)` = nothing to migrate. Fails (`Invalid`) when the key is
/// present in a shape we cannot remove safely (inline table / dotted keys), so the
/// caller never stores a key it cannot also delete from the file.
pub fn extract_legacy_key(contents: &str) -> Result<Option<LegacyKey>, CmdError> {
    let table: toml::Table = contents
        .parse()
        .map_err(|_| CmdError::Invalid("config is not valid TOML"))?;
    let Some(llm) = table.get("llm").and_then(|v| v.as_table()) else {
        return Ok(None);
    };
    let Some(key) = llm.get("api_key") else {
        return Ok(None);
    };
    let key = key
        .as_str()
        .ok_or(CmdError::Invalid("[llm].api_key is not a string"))?;
    let provider = llm
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_PROVIDER)
        .to_string();
    let api_key = Zeroizing::new(key.to_string());

    let stripped = strip_llm_api_key_lines(contents);
    // Verify the result: still valid TOML and the key is really gone.
    let check: toml::Table = stripped
        .parse()
        .map_err(|_| CmdError::Invalid("cannot rewrite config safely"))?;
    if check
        .get("llm")
        .and_then(|v| v.as_table())
        .is_some_and(|t| t.contains_key("api_key"))
    {
        return Err(CmdError::Invalid(
            "[llm].api_key has an unsupported layout; remove it manually",
        ));
    }
    Ok(Some(LegacyKey {
        provider,
        api_key,
        stripped,
    }))
}

/// Drop `api_key = …` lines that sit directly under a `[llm]` header.
fn strip_llm_api_key_lines(contents: &str) -> String {
    let mut out = String::with_capacity(contents.len());
    let mut in_llm = false;
    for line in contents.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with('[') {
            in_llm = !t.starts_with("[[")
                && t[1..]
                    .split(']')
                    .next()
                    .is_some_and(|name| name.trim() == "llm");
        } else if in_llm {
            let key = t.split('=').next().unwrap_or("").trim();
            if t.contains('=') && key == "api_key" {
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// Outcome of [`migrate_legacy`] (stdout word).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Migration {
    Migrated,
    NothingToMigrate,
}

impl Migration {
    pub fn word(self) -> &'static str {
        match self {
            Migration::Migrated => "migrated",
            Migration::NothingToMigrate => "nothing-to-migrate",
        }
    }
}

/// Move a legacy plaintext `[llm].api_key` into Secret Service, then atomically
/// rewrite the file without it (temp file + `rename`, original mode kept).
/// Re-runnable: a failure after the store leaves the key in both places and a retry
/// simply overwrites the item.
pub async fn migrate_legacy(config_path: &Path) -> Result<Migration, CmdError> {
    let contents = match std::fs::read_to_string(config_path) {
        Ok(s) => Zeroizing::new(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Migration::NothingToMigrate),
        Err(e) => return Err(e.into()),
    };
    let Some(legacy) = extract_legacy_key(&contents)? else {
        return Ok(Migration::NothingToMigrate);
    };
    drop(contents);
    if !legacy.api_key.trim().is_empty() {
        SecretServiceCredentialStore
            .store(&legacy.provider, &legacy.api_key)
            .await?;
    }
    write_atomic(config_path, legacy.stripped.as_bytes())?;
    Ok(Migration::Migrated)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mode = std::fs::metadata(path)?.permissions();
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.auri-migrate-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        std::process::id()
    ));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::set_permissions(&tmp, mode)?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_auri_statuses() {
        assert_eq!(exit_code_for(CredentialError::InvalidProvider), 2);
        assert_eq!(exit_code_for(CredentialError::InvalidSecret), 2);
        assert_eq!(exit_code_for(CredentialError::Unavailable), 6);
        assert_eq!(exit_code_for(CredentialError::Locked), 6);
        assert_eq!(exit_code_for(CredentialError::OperationFailed), 8);
        assert_eq!(CmdError::Invalid("x").exit_code(), 2);
        assert_eq!(CmdError::Io(io::Error::other("x")).exit_code(), 8);
    }

    #[test]
    fn secret_is_read_from_stdin_with_one_trailing_newline_stripped() {
        assert_eq!(&**read_secret(&b"sk-abc\n"[..]).unwrap(), "sk-abc");
        assert_eq!(&**read_secret(&b"sk-abc\r\n"[..]).unwrap(), "sk-abc");
        assert_eq!(&**read_secret(&b"sk-abc"[..]).unwrap(), "sk-abc");
        assert_eq!(&**read_secret(&b"a\n\n"[..]).unwrap(), "a\n");
    }

    #[test]
    fn bad_secrets_are_invalid() {
        for bad in [&b""[..], b"\n", b"a\0b", b"\xff\xfe"] {
            assert_eq!(
                read_secret(bad).unwrap_err().exit_code(),
                EXIT_INVALID,
                "{bad:?}"
            );
        }
        let long = vec![b'x'; MAX_SECRET_BYTES + 1];
        assert_eq!(
            read_secret(&long[..]).unwrap_err().exit_code(),
            EXIT_INVALID
        );
        let max = vec![b'x'; MAX_SECRET_BYTES];
        assert!(read_secret(&max[..]).is_ok());
    }

    const LEGACY: &str = "# my config\n[ui]\nmax_candidates = 9\n\n[llm]\nenabled = true\n\
        provider = \"grok\"\napi_key = \"sk-legacy\"  # old\nmodel = \"m\"\n\n[policy]\napi_key = \"keep-me\"\n";

    #[test]
    fn legacy_key_is_extracted_and_only_llm_line_is_removed() {
        let l = extract_legacy_key(LEGACY).unwrap().unwrap();
        assert_eq!(l.provider, "grok");
        assert_eq!(&*l.api_key, "sk-legacy");
        assert!(!l.stripped.contains("sk-legacy"));
        assert!(l.stripped.contains("# my config"));
        assert!(l.stripped.contains("[policy]\napi_key = \"keep-me\""));
        assert!(l.stripped.contains("model = \"m\""));
        assert!(l.stripped.parse::<toml::Table>().is_ok());
    }

    #[test]
    fn provider_defaults_and_absent_key_is_nothing_to_migrate() {
        let l = extract_legacy_key("[llm]\napi_key = \"k\"\n")
            .unwrap()
            .unwrap();
        assert_eq!(l.provider, DEFAULT_PROVIDER);
        assert!(extract_legacy_key("[llm]\nenabled = true\n")
            .unwrap()
            .is_none());
        assert!(extract_legacy_key("[ui]\nx = 1\n").unwrap().is_none());
        assert!(extract_legacy_key("").unwrap().is_none());
    }

    #[test]
    fn unsupported_layouts_and_bad_toml_are_rejected_before_any_store() {
        for bad in [
            "llm = { api_key = \"k\" }\n",
            "llm.api_key = \"k\"\n",
            "[llm]\napi_key = 5\n",
            "[llm\napi_key = \"k\"",
        ] {
            assert_eq!(
                extract_legacy_key(bad).err().map(|e| e.exit_code()),
                Some(EXIT_INVALID),
                "{bad}"
            );
        }
    }

    #[test]
    fn atomic_rewrite_keeps_mode_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, LEGACY).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        let l = extract_legacy_key(LEGACY).unwrap().unwrap();
        write_atomic(&p, l.stripped.as_bytes()).unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(!after.contains("sk-legacy"));
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    #[test]
    fn missing_file_is_nothing_to_migrate() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let r = rt
            .block_on(migrate_legacy(&dir.path().join("absent.toml")))
            .unwrap();
        assert_eq!(r, Migration::NothingToMigrate);
    }

    #[test]
    fn file_without_legacy_key_is_untouched() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[llm]\nenabled = true\n").unwrap();
        let r = rt.block_on(migrate_legacy(&p)).unwrap();
        assert_eq!(r, Migration::NothingToMigrate);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "[llm]\nenabled = true\n"
        );
    }
}
