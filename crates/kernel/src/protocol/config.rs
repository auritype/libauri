//! Engine config — canonical definitions live in `auri-protocol`.

pub use auri_protocol::{
    ascii_full_width, convert_punct_width, punct_full_width, punct_half_width, punct_to_cn,
    AiContinuationConfig, AiFallbackConfig, CoreConfig, LlmConfig, OutputConfig, OutputScript,
    PrivacyConfig, PunctWidth, WubiConfig, ZBehavior, DEFAULT_FUZZY_PAIR_KEYS, DEFAULT_PAGE_SIZE,
    PAGE_SIZE_MAX, PAGE_SIZE_MIN,
};

#[cfg(test)]
mod tests {
    #[test]
    fn kernel_core_config_is_auri_protocol_type() {
        fn accept(_: auri_protocol::CoreConfig) {}
        accept(crate::protocol::config::CoreConfig::default());
    }
}
