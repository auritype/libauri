//! Code-space identity for lexical data, segment headers, and persisted namespaces.
//!
//! A [`CodeSpace`] is the single string identity shared by:
//! - the lexicon directory below `lexicon_root` (`pinyin`, `wubi86`, `wubi98`),
//! - the segment header codec/normalization pair,
//! - the learning/history/habit storage namespace tag.
//!
//! Do not derive this from the input-method family: Wubi 86 and 98 share the
//! family but have different code spaces.

use serde::{Deserialize, Serialize};

/// Lexical code space. `as_str()` is the on-disk directory name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodeSpace {
    Pinyin,
    Wubi86,
    Wubi98,
}

impl CodeSpace {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pinyin => "pinyin",
            Self::Wubi86 => "wubi86",
            Self::Wubi98 => "wubi98",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "pinyin" => Some(Self::Pinyin),
            "wubi86" => Some(Self::Wubi86),
            "wubi98" => Some(Self::Wubi98),
            _ => None,
        }
    }
}

/// Table-scheme variant id. Only table schemes carry one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TableId {
    Wubi86,
    Wubi98,
}

impl TableId {
    pub const fn code_space(self) -> CodeSpace {
        match self {
            Self::Wubi86 => CodeSpace::Wubi86,
            Self::Wubi98 => CodeSpace::Wubi98,
        }
    }

    pub const fn as_str(self) -> &'static str {
        self.code_space().as_str()
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "wubi86" => Some(Self::Wubi86),
            "wubi98" => Some(Self::Wubi98),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_space_strings_roundtrip() {
        for space in [CodeSpace::Pinyin, CodeSpace::Wubi86, CodeSpace::Wubi98] {
            assert_eq!(CodeSpace::from_str(space.as_str()), Some(space));
        }
        assert_eq!(CodeSpace::from_str("wubi"), None);
    }

    #[test]
    fn table_ids_map_to_distinct_code_spaces() {
        assert_eq!(TableId::Wubi86.code_space(), CodeSpace::Wubi86);
        assert_eq!(TableId::Wubi98.code_space(), CodeSpace::Wubi98);
        assert_ne!(TableId::Wubi86.code_space(), TableId::Wubi98.code_space());
        assert_eq!(TableId::from_str("wubi86"), Some(TableId::Wubi86));
        assert_eq!(TableId::from_str("wubi98"), Some(TableId::Wubi98));
        assert_eq!(TableId::from_str("wubi"), None);
    }
}
