//! auri-config — Configuration Plane (provider).
//!
//! Authority: `runtime/docs/runtime-architecture.md`. This crate parses and
//! produces `ConfigSnapshot` / `CoreConfig`. Types live in `auri-protocol`.
//! Runtime does not depend on this crate.
//!
//! `ConfigContext` is the plane-local last-known handle (profile paths + overlay).

pub mod app_identity;
pub mod config;
pub mod config_reload;
pub mod context;

pub use app_identity::{
    bundled_snapshot, AppIdentityLoadError, AppIdentityPaths, AppIdentityTables,
    DEFAULT_SYSTEM_APP_IDENTITY_DIR,
};
pub use auri_protocol::{ConfigImpact, ConfigSnapshot};
pub use config::{
    apply_auri_config_file, parse_auri_config_file, AiContinuationConfig, AiFallbackConfig,
    AuriConfigFile, AuriContinuationSection, AuriCoreSection, AuriDictSection, AuriFallbackSection,
    AuriLlmSection, AuriPinyinSection, AuriPolicySection, AuriUiSection, AuriUserdictSection,
    CoreConfig, CoreConfigParse, LlmConfig, PrivacyConfig, DEFAULT_FUZZY_PAIR_KEYS,
};
pub use config_reload::{
    classify_engine_config_delta, has_composition_semantic_change, has_inference_only_change,
};
pub use context::{
    ConfigContext, ConfigLoadError, ProfilePaths, APP_DIR_NAME, DEFAULT_SYSTEM_CONFIG,
    USER_CONFIG_FILE_NAME,
};
