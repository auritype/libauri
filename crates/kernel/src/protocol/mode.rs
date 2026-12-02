//! InputMode / InputScheme / InputState — canonical definitions live in `auri-protocol`.

pub use auri_protocol::code_space::{CodeSpace, TableId};
pub use auri_protocol::snapshots::{InputMode, InputScheme, InputState, ShuangpinScheme};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_mode_is_native_or_direct() {
        assert_ne!(InputMode::Native, InputMode::Direct);
        assert!(InputMode::Native.is_native());
        assert!(!InputMode::Direct.is_native());
        assert!(InputMode::Direct.is_direct());
        assert!(!InputMode::Native.is_direct());
    }

    #[test]
    fn input_scheme_three_variants() {
        assert_ne!(InputScheme::FullPinyin, InputScheme::Abbreviation);
        assert_ne!(InputScheme::Abbreviation, InputScheme::Shuangpin);
        assert_ne!(InputScheme::Shuangpin, InputScheme::FullPinyin);
    }

    #[test]
    fn input_state_combines_mode_and_scheme() {
        let s = InputState::new(InputMode::Native, InputScheme::Shuangpin);
        assert_eq!(s.mode, InputMode::Native);
        assert_eq!(s.scheme, InputScheme::Shuangpin);
        let json = serde_json::to_string(&s).unwrap();
        let back: InputState = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn defaults_are_native_full_pinyin() {
        let d = InputState::default();
        assert_eq!(d.mode, InputMode::Native);
        assert_eq!(d.scheme, InputScheme::FullPinyin);
    }
}
