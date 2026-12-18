//! Helper configuration: `[llm]` / `[continuation]` from the user config file, with
//! environment overrides. No credentials here — keys live in Secret Service.
//!
//! Precedence (low → high): built-in defaults < packaged system overlay <
//! user file (`--config`, else `AURI_CONFIG_PATH`, else
//! `$XDG_CONFIG_HOME/auritype/config.toml`) < `AURI_LLM_*` environment.

use std::io;
use std::path::{Path, PathBuf};

use auri_config::{
    apply_auri_config_file, parse_auri_config_file, AiContinuationConfig, CoreConfig, LlmConfig,
    ProfilePaths,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Parse text is deliberately not echoed (the legacy file may hold a key).
    #[error("{path}: invalid TOML")]
    Parse { path: PathBuf },
    #[error("{var}: invalid value")]
    Env { var: &'static str },
}

#[derive(Debug, Clone, Default)]
pub struct HelperConfig {
    pub llm: LlmConfig,
    pub continuation: AiContinuationConfig,
}

/// Load from the real environment + filesystem.
pub fn load(explicit: Option<&Path>) -> Result<HelperConfig, ConfigError> {
    let paths = ProfilePaths::discover();
    let user = explicit.map(Path::to_path_buf).unwrap_or(paths.config_file);
    load_from(Some(&paths.system_template), &user, |k| {
        std::env::var(k).ok()
    })
}

/// Pure-ish core (explicit paths + env lookup) for tests.
pub fn load_from(
    system: Option<&Path>,
    user: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Result<HelperConfig, ConfigError> {
    let mut core = CoreConfig::default();
    for path in system.into_iter().chain(std::iter::once(user)) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let file = parse_auri_config_file(&text).map_err(|_| ConfigError::Parse {
            path: path.to_path_buf(),
        })?;
        core = apply_auri_config_file(core, file);
    }
    let mut cfg = HelperConfig {
        llm: core.llm,
        continuation: core.continuation,
    };
    apply_env(&mut cfg.llm, &env)?;
    Ok(cfg)
}

fn apply_env(
    llm: &mut LlmConfig,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    if let Some(v) = get("AURI_LLM_ENABLED") {
        llm.enabled = match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                return Err(ConfigError::Env {
                    var: "AURI_LLM_ENABLED",
                })
            }
        };
    }
    if let Some(v) = get("AURI_LLM_PROVIDER") {
        llm.provider = v.trim().to_string();
    }
    if let Some(v) = get("AURI_LLM_API_URL") {
        llm.api_url = v.trim().to_string();
    }
    if let Some(v) = get("AURI_LLM_MODEL") {
        llm.model = v.trim().to_string();
    }
    if let Some(v) = get("AURI_LLM_TIMEOUT_SECS") {
        llm.timeout_secs = v.trim().parse().map_err(|_| ConfigError::Env {
            var: "AURI_LLM_TIMEOUT_SECS",
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn missing_files_give_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load_from(None, &dir.path().join("none.toml"), env(&[])).unwrap();
        assert!(!cfg.llm.enabled);
        assert_eq!(cfg.llm, LlmConfig::default());
    }

    #[test]
    fn user_llm_section_overlays_system_and_env_wins() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys.toml");
        let user = dir.path().join("config.toml");
        std::fs::write(
            &sys,
            "[llm]\nenabled = true\nmodel = \"sys-model\"\ntimeout_secs = 9\n",
        )
        .unwrap();
        std::fs::write(
            &user,
            "[llm]\nprovider = \"local\"\napi_url = \"http://127.0.0.1:1/v1/chat/completions\"\n\
             api_key = \"legacy-should-be-ignored\"\n\n[continuation]\nenabled = true\n",
        )
        .unwrap();
        let cfg = load_from(Some(&sys), &user, env(&[("AURI_LLM_MODEL", "env-model")])).unwrap();
        assert!(
            cfg.llm.enabled,
            "system value survives a user overlay that omits it"
        );
        assert_eq!(cfg.llm.provider, "local");
        assert_eq!(cfg.llm.model, "env-model");
        assert_eq!(cfg.llm.timeout_secs, 9);
        assert!(cfg.continuation.enabled);
        assert!(!format!("{:?}", cfg.llm).contains("legacy-should-be-ignored"));
    }

    #[test]
    fn env_only_configuration_and_bad_values() {
        let dir = tempfile::tempdir().unwrap();
        let none = dir.path().join("none.toml");
        let cfg = load_from(
            None,
            &none,
            env(&[
                ("AURI_LLM_ENABLED", "yes"),
                ("AURI_LLM_API_URL", "http://x/v1"),
                ("AURI_LLM_TIMEOUT_SECS", "3"),
            ]),
        )
        .unwrap();
        assert!(cfg.llm.enabled);
        assert_eq!(cfg.llm.api_url, "http://x/v1");
        assert_eq!(cfg.llm.timeout_secs, 3);
        assert!(matches!(
            load_from(None, &none, env(&[("AURI_LLM_ENABLED", "maybe")])),
            Err(ConfigError::Env {
                var: "AURI_LLM_ENABLED"
            })
        ));
    }

    #[test]
    fn invalid_toml_is_reported_without_echoing_contents() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "[llm\napi_key = \"SECRETVALUE\"").unwrap();
        let err = load_from(None, &user, env(&[])).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert!(!err.to_string().contains("SECRETVALUE"));
    }
}
