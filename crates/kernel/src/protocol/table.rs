//! Table-scheme entry profile and composition rules.
//!
//! P4.5 installs the rule plumbing; P6 fills the concrete Wubi behaviour.

use crate::protocol::config::ZBehavior;

/// Behaviour profile for a table scheme (Wubi 86/98 and future tables).
#[derive(Debug, Clone, Copy)]
pub struct TableProfile {
    /// Allowed code letters, indexed by lowercase ASCII `a..z`.
    pub keys: [bool; 26],
    /// Maximum code length before overflow handling.
    pub max_len: usize,
    /// Wildcard key; `None` disables wildcard input.
    pub wildcard: Option<char>,
    /// Commit the sole exact candidate at `max_len`.
    pub auto_commit_unique: bool,
    /// Commit the first candidate and start a new buffer on overflow.
    pub top_commit_on_overflow: bool,
    /// Second/third candidate selection keys.
    pub select_keys: [char; 2],
    /// Whether the selection keys participate in table selection.
    pub select_keys_enabled: bool,
    /// Z key policy (idle repeat vs in-code wildcard).
    pub z_behavior: ZBehavior,
}

/// Wubi 86/98 key profile: a–y are code keys, z passes through while idle.
pub const WUBI_PROFILE: TableProfile = TableProfile {
    keys: [
        true, true, true, true, true, true, true, true, true, true, true, true, true, true, true,
        true, true, true, true, true, true, true, true, true, true, false,
    ],
    max_len: 4,
    wildcard: Some('z'),
    auto_commit_unique: true,
    top_commit_on_overflow: true,
    select_keys: [';', '\''],
    select_keys_enabled: true,
    z_behavior: ZBehavior::Commercial,
};

impl Default for TableProfile {
    fn default() -> Self {
        let mut keys = [false; 26];
        for key in &mut keys[..25] {
            *key = true;
        }
        Self {
            keys,
            max_len: 4,
            wildcard: Some('z'),
            auto_commit_unique: true,
            top_commit_on_overflow: true,
            select_keys: [';', '\''],
            select_keys_enabled: true,
            z_behavior: ZBehavior::Commercial,
        }
    }
}

impl TableProfile {
    /// Lowercase a code letter and accept it only when the profile enables it.
    pub fn normalize_code_char(&self, ch: char) -> Option<char> {
        let ch = ch.to_ascii_lowercase();
        if !ch.is_ascii_lowercase() {
            return None;
        }
        (self.keys[(ch as u8 - b'a') as usize]).then_some(ch)
    }
}

/// Composition rules passed through the key/semantic ingress.
#[derive(Debug, Clone, Copy)]
pub enum CompositionRules {
    Phonetic,
    Table(TableProfile),
}

impl CompositionRules {
    pub const fn is_table(self) -> bool {
        matches!(self, Self::Table(_))
    }

    pub fn max_len(self) -> Option<usize> {
        match self {
            Self::Phonetic => None,
            Self::Table(profile) => Some(profile.max_len),
        }
    }
}
