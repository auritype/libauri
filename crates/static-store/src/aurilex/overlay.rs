//! Overlay identity resolution notes (M2 WP5 — contract only; no persistence).
//!
//! Persistent Combined Overlay / visibility index belongs to M5 (V-C).

use auri_protocol::identity::canonicalize_surface_code;

use super::header::constants::CODEC_UUID_FULL_PINYIN_V1;

/// Cross-source identity for a user dictionary record under I1.
///
/// `group_id` must never be used for this key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserRecordKey {
    pub codec_uuid: [u8; 16],
    pub surface_code: String,
    pub text: String,
}

impl UserRecordKey {
    /// Build from raw user input + exact surface text.
    pub fn from_user_input(raw_pinyin: &str, text: impl Into<String>) -> Option<Self> {
        let surface_code = canonicalize_surface_code(raw_pinyin);
        if surface_code.is_empty() {
            return None;
        }
        Some(Self {
            codec_uuid: CODEC_UUID_FULL_PINYIN_V1,
            surface_code,
            text: text.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_apostrophe_like_static() {
        let k = UserRecordKey::from_user_input("xi'an", "西安").unwrap();
        assert_eq!(k.surface_code, "xian");
        assert_eq!(k.codec_uuid, CODEC_UUID_FULL_PINYIN_V1);
    }
}
