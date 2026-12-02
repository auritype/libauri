//! Personalized-learning identity: input key + exact surface.
//!
//! P4 contract: a preference is keyed by `(scheme, canonical input key, surface)`.
//! Surface is kept verbatim (Chinese case/punctuation are meaningful); input key is
//! trimmed and ASCII-lowercased. Apostrophes are preserved: `xian` and `xi'an` are
//! different keys. Different schemes never merge even when raw text matches.
//!
//! Lexical `surface_code` (static + user dict identity) is a **separate** contract:
//! [`canonicalize_surface_code`] matches static `normalize_pinyin` (ü→v, NFD, `[a-z]` only).
//! Do not use [`canonicalize_input_text`] for userdict / static lexical keys.

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::code_space::TableId;
use crate::snapshots::{InputScheme, ShuangpinScheme};

/// Namespace for one history/habit record.
///
/// Shuangpin layouts do not share a tag: the raw key is keystrokes, and the same
/// letters are different syllables under 微软 versus 小鹤. `shuangpin == None`
/// with `InputScheme::Shuangpin` is the legacy `sp` tag. Those rows stay on disk
/// but do not match any concrete layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LearningScheme {
    pub scheme: InputScheme,
    pub shuangpin: Option<ShuangpinScheme>,
}

impl LearningScheme {
    /// Non-shuangpin schemes, or the legacy undifferentiated `sp` tag.
    pub const fn plain(scheme: InputScheme) -> Self {
        Self {
            scheme,
            shuangpin: None,
        }
    }

    /// Namespace used for new reads and writes. Only shuangpin keeps `layout`.
    pub const fn live(scheme: InputScheme, layout: ShuangpinScheme) -> Self {
        Self {
            scheme,
            shuangpin: match scheme {
                InputScheme::Shuangpin => Some(layout),
                _ => None,
            },
        }
    }

    pub const fn tag(self) -> &'static str {
        match self.scheme {
            InputScheme::FullPinyin => "full",
            InputScheme::Abbreviation => "abbr",
            InputScheme::Shuangpin => match self.shuangpin {
                None => "sp",
                Some(ShuangpinScheme::Mspy) => "sp.mspy",
                Some(ShuangpinScheme::Zrm) => "sp.zrm",
                Some(ShuangpinScheme::Abc) => "sp.abc",
                Some(ShuangpinScheme::Ziguang) => "sp.ziguang",
                Some(ShuangpinScheme::Pyjj) => "sp.pyjj",
                Some(ShuangpinScheme::Xiaohe) => "sp.xiaohe",
            },
            InputScheme::Table(id) => id.as_str(),
        }
    }
}

impl From<InputScheme> for LearningScheme {
    fn from(scheme: InputScheme) -> Self {
        Self::plain(scheme)
    }
}

pub fn parse_learning_scheme(tag: &str) -> Option<LearningScheme> {
    Some(match tag {
        "full" => LearningScheme::plain(InputScheme::FullPinyin),
        "abbr" => LearningScheme::plain(InputScheme::Abbreviation),
        "sp" => LearningScheme::plain(InputScheme::Shuangpin),
        "sp.mspy" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Mspy),
        "sp.zrm" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Zrm),
        "sp.abc" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Abc),
        "sp.ziguang" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Ziguang),
        "sp.pyjj" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Pyjj),
        "sp.xiaohe" => LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Xiaohe),
        "wubi86" => LearningScheme::plain(InputScheme::Table(TableId::Wubi86)),
        "wubi98" => LearningScheme::plain(InputScheme::Table(TableId::Wubi98)),
        _ => return None,
    })
}

/// Bump when InputKey canonicalization changes; persisted keys from old versions must be
/// migrated or treated as a different key rather than silently reinterpreted.
pub const INPUT_KEY_CANONICALIZATION_VERSION: u16 = 1;

/// Lexical surface_code normalization id (V-B §2.5 / CanonicalizationContract).
/// Bump when [`canonicalize_surface_code`] semantics change; userdict must migrate.
pub const SURFACE_CODE_NORMALIZATION_ID: &str = "pinyin_surface_v1";

/// Canonical input key for one scheme.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InputKey {
    pub scheme: InputScheme,
    pub canonicalization: u16,
    pub text: String,
}

impl InputKey {
    pub fn new(scheme: InputScheme, raw: &str) -> Self {
        Self {
            scheme,
            canonicalization: INPUT_KEY_CANONICALIZATION_VERSION,
            text: canonicalize_input_text(raw),
        }
    }

    /// Construct from an already-canonicalized key (e.g. a persisted store key).
    pub fn from_canonical(scheme: InputScheme, text: impl Into<String>) -> Self {
        Self {
            scheme,
            canonicalization: INPUT_KEY_CANONICALIZATION_VERSION,
            text: text.into(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Persisted key: scheme namespace + canonical text. The separator cannot
    /// appear in validated pinyin/Wubi keys.
    pub fn storage_key(&self) -> String {
        scoped_storage_key(LearningScheme::plain(self.scheme), &self.text)
    }
}

/// Unified candidate identity. Surface is exact; do not fold punctuation or case.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CandidateIdentity {
    pub input_key: InputKey,
    pub surface: String,
}

impl CandidateIdentity {
    pub fn new(scheme: InputScheme, raw_key: &str, surface: impl Into<String>) -> Self {
        Self {
            input_key: InputKey::new(scheme, raw_key),
            surface: surface.into(),
        }
    }

    pub fn with_key(input_key: InputKey, surface: impl Into<String>) -> Self {
        Self {
            input_key,
            surface: surface.into(),
        }
    }
}

/// Canonicalize only the raw input key. Preserve separators/apostrophes and never
/// normalize the surface here.
///
/// **Not** for lexical userdict / static `surface_code` — use [`canonicalize_surface_code`].
pub fn canonicalize_input_text(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Lexical surface_code canon (Canon_user = Canon_static).
///
/// Steps match kernel `normalize_pinyin` / static-store intent:
/// ü/Ü/toned-ü → `v` before NFD; NFD; `u`+U+0308 → `v`; lowercase; keep `[a-z]` only.
/// Apostrophes, spaces, tones, and digits are dropped. Empty string means reject.
pub fn canonicalize_surface_code(raw: &str) -> String {
    let preprocessed: String = raw
        .chars()
        .map(|c| match c {
            'ü' | 'Ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' | 'Ǖ' | 'Ǘ' | 'Ǚ' | 'Ǜ' => 'v',
            _ => c,
        })
        .collect();

    let nfd: String = preprocessed.nfd().collect();

    let mut result = String::with_capacity(nfd.len());
    for ch in nfd.chars() {
        match ch {
            '\u{0308}' => {
                if let Some(last) = result.pop() {
                    match last {
                        'u' | 'U' => result.push('v'),
                        other => result.push(other),
                    }
                }
            }
            _ => result.push(ch),
        }
    }

    result.make_ascii_lowercase();
    if result.chars().any(|c| !c.is_ascii() && c.is_alphabetic()) {
        result = result.to_lowercase();
    }
    result.retain(|c| c.is_ascii_lowercase());
    result
}

/// Shared §2.5 vectors: `(raw, expected surface_code)`. Empty expected ⇒ reject.
pub const SURFACE_CODE_TEST_VECTORS: &[(&str, &str)] = &[
    ("nihao", "nihao"),
    ("  NiHao ", "nihao"),
    ("HELLO", "hello"),
    ("ni hao", "nihao"),
    ("xi an", "xian"),
    ("xi'an", "xian"),
    ("Xi'An", "xian"),
    ("Xī'ān", "xian"),
    ("nü", "nv"),
    ("lü", "lv"),
    ("Lü", "lv"),
    ("nǚ", "nv"),
    ("nǜ", "nv"),
    ("lüè", "lve"),
    ("Nǐ Hǎo", "nihao"),
    ("lǜ sè", "lvse"),
    ("ni3", "ni"),
    ("1bad", "bad"),
    ("'''", ""),
    ("123", ""),
    ("", ""),
];

pub const STORAGE_KEY_SEPARATOR: char = '\u{1f}';

/// Scheme-namespaced persisted key. Never merge across schemes or shuangpin layouts.
pub fn scoped_storage_key(scheme: impl Into<LearningScheme>, raw: &str) -> String {
    let scheme = scheme.into();
    format!(
        "{}{}{}",
        scheme.tag(),
        STORAGE_KEY_SEPARATOR,
        canonicalize_input_text(raw)
    )
}

/// Pre-P4 keys had no scheme namespace; they are interpreted as FullPinyin.
pub fn legacy_storage_key(raw: &str) -> String {
    scoped_storage_key(InputScheme::FullPinyin, raw)
}

/// Split a persisted key; `None` means a pre-namespace key.
pub fn split_storage_key(key: &str) -> Option<(LearningScheme, &str)> {
    let (tag, text) = key.split_once(STORAGE_KEY_SEPARATOR)?;
    Some((parse_learning_scheme(tag)?, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_trimmed_lowercase_but_apostrophes_are_preserved() {
        assert_eq!(canonicalize_input_text("  NiHao "), "nihao");
        assert_eq!(canonicalize_input_text("Xi'An"), "xi'an");
        assert_ne!(
            InputKey::new(InputScheme::FullPinyin, "xian"),
            InputKey::new(InputScheme::FullPinyin, "xi'an"),
            "xian 与 xi'an 不得折叠"
        );
    }

    #[test]
    fn schemes_do_not_merge() {
        let full = InputKey::new(InputScheme::FullPinyin, "nihao");
        let abbrev = InputKey::new(InputScheme::Abbreviation, "nihao");
        assert_ne!(full, abbrev);
    }

    #[test]
    fn storage_key_namespaces_scheme() {
        let full = scoped_storage_key(InputScheme::FullPinyin, "NiHao");
        let abbr = scoped_storage_key(InputScheme::Abbreviation, "NiHao");
        assert_ne!(full, abbr);
        assert_eq!(
            split_storage_key(&full),
            Some((LearningScheme::plain(InputScheme::FullPinyin), "nihao"))
        );
        assert_eq!(legacy_storage_key("NiHao"), full);
        assert_eq!(split_storage_key("nihao"), None);
    }

    #[test]
    fn wubi_variants_have_distinct_storage_namespaces() {
        let w86 = scoped_storage_key(InputScheme::Table(TableId::Wubi86), "aaaa");
        let w98 = scoped_storage_key(InputScheme::Table(TableId::Wubi98), "aaaa");
        assert_ne!(w86, w98);
        assert_eq!(
            split_storage_key(&w86),
            Some((
                LearningScheme::plain(InputScheme::Table(TableId::Wubi86)),
                "aaaa"
            ))
        );
        assert_eq!(
            split_storage_key(&w98),
            Some((
                LearningScheme::plain(InputScheme::Table(TableId::Wubi98)),
                "aaaa"
            ))
        );
        assert_eq!(split_storage_key("wubi\x1faaaa"), None);
    }

    #[test]
    fn shuangpin_layouts_do_not_share_a_learning_tag() {
        let mspy = scoped_storage_key(
            LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Mspy),
            "ui",
        );
        let xiaohe = scoped_storage_key(
            LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Xiaohe),
            "ui",
        );
        let legacy = scoped_storage_key(InputScheme::Shuangpin, "ui");
        assert_ne!(mspy, xiaohe);
        assert_ne!(mspy, legacy);
        assert_eq!(
            split_storage_key(&mspy),
            Some((
                LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Mspy),
                "ui"
            ))
        );
        assert_eq!(
            split_storage_key(&legacy).map(|(scope, _)| scope.shuangpin),
            Some(None)
        );
        assert_eq!(parse_learning_scheme("sp.unknown"), None);
    }

    #[test]
    fn surface_is_exact() {
        let a = CandidateIdentity::new(InputScheme::FullPinyin, "ni", "你");
        let b = CandidateIdentity::new(InputScheme::FullPinyin, "ni", "妳");
        assert_ne!(a, b);
        assert_eq!(a.surface, "你");
    }

    #[test]
    fn surface_code_vectors_green() {
        assert_eq!(SURFACE_CODE_NORMALIZATION_ID, "pinyin_surface_v1");
        for &(raw, expect) in SURFACE_CODE_TEST_VECTORS {
            assert_eq!(
                canonicalize_surface_code(raw),
                expect,
                "surface_code vector failed for {raw:?}"
            );
        }
        // Lexical canon folds apostrophes; InputKey must not.
        assert_eq!(canonicalize_surface_code("xi'an"), "xian");
        assert_eq!(canonicalize_input_text("xi'an"), "xi'an");
    }

    #[test]
    fn surface_code_nfd_u_diaeresis() {
        let decomposed = format!("nu{}", '\u{0308}');
        assert_eq!(canonicalize_surface_code(&decomposed), "nv");
        assert_eq!(
            canonicalize_surface_code("lu\u{0308}e\u{0300}"),
            "lve"
        );
    }
}
