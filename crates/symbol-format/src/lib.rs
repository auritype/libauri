//! Compact SymbolPad catalog: fixed header, entries, UTF-8 arena.
//! Categories are browse-oriented (not keyword search). Independent of emoji.bin.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

pub const MAGIC: [u8; 8] = *b"AURISYM1";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 64;
pub const ENTRY_LEN: usize = 24;

pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ARENA_BYTES: usize = 1024 * 1024;
pub const MAX_ENTRIES: usize = 8192;
pub const MAX_SURFACE_BYTES: usize = 256;
pub const MAX_KEY_BYTES: usize = 64;

pub const CAT_EMOJI: u16 = 1;
pub const CAT_KAOMOJI: u16 = 2;
pub const CAT_MATH: u16 = 3;
pub const CAT_GREEK: u16 = 4;
pub const CAT_SUPERSUB: u16 = 5;
pub const CAT_OTHER: u16 = 6;
pub const CAT_ARROW: u16 = 7;
pub const CAT_BOX: u16 = 8;
pub const CAT_ORDINAL: u16 = 9;
pub const CAT_IPA: u16 = 10;
pub const CAT_BRAILLE: u16 = 11;
pub const CAT_FULLWIDTH: u16 = 12;
pub const CAT_HALFWIDTH: u16 = 13;
pub const CAT_UNIT: u16 = 14;
pub const CAT_PINYIN: u16 = 15;
pub const CAT_SCRIPT: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolError(pub String);

impl SymbolError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for SymbolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SymbolError {}

impl From<io::Error> for SymbolError {
    fn from(err: io::Error) -> Self {
        Self(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolSourceEntry<'a> {
    pub key: &'a str,
    pub category: u16,
    pub surface: &'a str,
    pub sort_order: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolItem<'a> {
    pub id: u64,
    pub category: u16,
    pub surface: &'a str,
    pub sort_order: u32,
}

#[derive(Debug, Clone)]
pub struct SymbolCatalog {
    bytes: Box<[u8]>,
    entry_count: u32,
    data_offset: u32,
}

fn validate_category(category: u16) -> Result<(), SymbolError> {
    match category {
        CAT_EMOJI
        | CAT_KAOMOJI
        | CAT_MATH
        | CAT_GREEK
        | CAT_SUPERSUB
        | CAT_OTHER
        | CAT_ARROW
        | CAT_BOX
        | CAT_ORDINAL
        | CAT_IPA
        | CAT_BRAILLE
        | CAT_FULLWIDTH
        | CAT_HALFWIDTH
        | CAT_UNIT
        | CAT_PINYIN
        | CAT_SCRIPT => Ok(()),
        _ => Err(SymbolError::new(format!("invalid category {category}"))),
    }
}

fn validate_surface(surface: &str) -> Result<(), SymbolError> {
    if surface.is_empty() {
        return Err(SymbolError::new("empty surface"));
    }
    if surface.len() > MAX_SURFACE_BYTES {
        return Err(SymbolError::new(format!(
            "surface exceeds {MAX_SURFACE_BYTES} bytes"
        )));
    }
    if surface.as_bytes().contains(&0) || surface.contains('\n') || surface.contains('\r') {
        return Err(SymbolError::new("surface contains NUL or newline"));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), SymbolError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(SymbolError::new("invalid key length"));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(SymbolError::new(format!("invalid key chars: {key}")));
    }
    Ok(())
}

/// Stable id from key (FNV-1a 64). Packer checks collisions.
pub fn symbol_id_from_key(key: &str) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for b in key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

pub fn encode_catalog(entries: &[SymbolSourceEntry<'_>]) -> Result<Vec<u8>, SymbolError> {
    if entries.len() > MAX_ENTRIES {
        return Err(SymbolError::new(format!(
            "too many entries: {} (max {MAX_ENTRIES})",
            entries.len()
        )));
    }

    let mut sorted: Vec<SymbolSourceEntry<'_>> = entries.to_vec();
    sorted.sort_by(|a, b| {
        a.category
            .cmp(&b.category)
            .then(a.sort_order.cmp(&b.sort_order))
            .then(a.key.cmp(b.key))
    });

    let mut arena = Vec::new();
    let mut table: Vec<[u8; ENTRY_LEN]> = Vec::with_capacity(sorted.len());
    let mut seen_keys = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();

    for entry in &sorted {
        validate_key(entry.key)?;
        validate_category(entry.category)?;
        validate_surface(entry.surface)?;
        if !seen_keys.insert(entry.key) {
            return Err(SymbolError::new(format!("duplicate key {}", entry.key)));
        }
        let id = symbol_id_from_key(entry.key);
        if !seen_ids.insert(id) {
            return Err(SymbolError::new(format!(
                "symbol_id collision for key {}",
                entry.key
            )));
        }
        let start = arena.len() as u32;
        if arena.len() + entry.surface.len() > MAX_ARENA_BYTES {
            return Err(SymbolError::new("arena overflow"));
        }
        arena.extend_from_slice(entry.surface.as_bytes());
        let mut row = [0u8; ENTRY_LEN];
        row[0..8].copy_from_slice(&id.to_le_bytes());
        row[8..10].copy_from_slice(&entry.category.to_le_bytes());
        row[10..14].copy_from_slice(&entry.sort_order.to_le_bytes());
        row[14..18].copy_from_slice(&start.to_le_bytes());
        row[18..22].copy_from_slice(&(entry.surface.len() as u32).to_le_bytes());
        table.push(row);
    }

    let data_offset = HEADER_LEN + table.len() * ENTRY_LEN;
    let total = data_offset + arena.len();
    if total > MAX_FILE_BYTES {
        return Err(SymbolError::new("file too large"));
    }
    let mut out = vec![0u8; total];
    out[..8].copy_from_slice(&MAGIC);
    out[8..10].copy_from_slice(&VERSION.to_le_bytes());
    out[10..14].copy_from_slice(&(table.len() as u32).to_le_bytes());
    out[14..18].copy_from_slice(&(data_offset as u32).to_le_bytes());
    for (i, row) in table.iter().enumerate() {
        let off = HEADER_LEN + i * ENTRY_LEN;
        out[off..off + ENTRY_LEN].copy_from_slice(row);
    }
    out[data_offset..].copy_from_slice(&arena);
    Ok(out)
}

impl SymbolCatalog {
    pub fn load_bytes(bytes: impl Into<Box<[u8]>>) -> Result<Self, SymbolError> {
        let bytes = bytes.into();
        if bytes.len() > MAX_FILE_BYTES {
            return Err(SymbolError::new("file too large"));
        }
        if bytes.len() < HEADER_LEN {
            return Err(SymbolError::new("short header"));
        }
        if bytes[..8] != MAGIC {
            return Err(SymbolError::new("bad magic"));
        }
        let version = u16::from_le_bytes([bytes[8], bytes[9]]);
        if version != VERSION {
            return Err(SymbolError::new(format!("bad version {version}")));
        }
        let entry_count = u32::from_le_bytes(bytes[10..14].try_into().unwrap());
        let data_offset = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
        let entry_bytes = entry_count as usize * ENTRY_LEN;
        if HEADER_LEN + entry_bytes > bytes.len()
            || data_offset as usize != HEADER_LEN + entry_bytes
            || data_offset as usize > bytes.len()
        {
            return Err(SymbolError::new("corrupt tables"));
        }
        Ok(Self {
            bytes,
            entry_count,
            data_offset,
        })
    }

    pub fn load_path(path: &Path) -> Result<Self, SymbolError> {
        Self::load_bytes(fs::read(path)?)
    }

    pub fn len(&self) -> usize {
        self.entry_count as usize
    }

    pub fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    fn entry_at(&self, index: usize) -> Option<SymbolItem<'_>> {
        if index >= self.entry_count as usize {
            return None;
        }
        let off = HEADER_LEN + index * ENTRY_LEN;
        let b = &self.bytes;
        let id = u64::from_le_bytes(b[off..off + 8].try_into().ok()?);
        let category = u16::from_le_bytes(b[off + 8..off + 10].try_into().ok()?);
        let sort_order = u32::from_le_bytes(b[off + 10..off + 14].try_into().ok()?);
        let start = u32::from_le_bytes(b[off + 14..off + 18].try_into().ok()?) as usize;
        let len = u32::from_le_bytes(b[off + 18..off + 22].try_into().ok()?) as usize;
        let base = self.data_offset as usize;
        let abs = base.checked_add(start)?;
        let end = abs.checked_add(len)?;
        if end > b.len() {
            return None;
        }
        let surface = std::str::from_utf8(&b[abs..end]).ok()?;
        Some(SymbolItem {
            id,
            category,
            surface,
            sort_order,
        })
    }

    pub fn resolve(&self, id: u64) -> Option<&str> {
        for i in 0..self.entry_count as usize {
            let item = self.entry_at(i)?;
            if item.id == id {
                return Some(item.surface);
            }
        }
        None
    }

    pub fn resolve_by_surface(&self, surface: &str) -> Option<u64> {
        for i in 0..self.entry_count as usize {
            let item = self.entry_at(i)?;
            if item.surface == surface {
                return Some(item.id);
            }
        }
        None
    }

    /// Browse one category with offset/limit. Returns (total_in_category, page items).
    pub fn browse(
        &self,
        category: u16,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<SymbolItem<'_>>), SymbolError> {
        validate_category(category)?;
        let limit = limit.min(64);
        let mut matching = Vec::new();
        for i in 0..self.entry_count as usize {
            if let Some(item) = self.entry_at(i) {
                if item.category == category {
                    matching.push(item);
                }
            }
        }
        let total = matching.len();
        let page = matching.into_iter().skip(offset).take(limit).collect();
        Ok((total, page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_browse() {
        let src = [
            SymbolSourceEntry {
                key: "pi",
                category: CAT_GREEK,
                surface: "π",
                sort_order: 1,
            },
            SymbolSourceEntry {
                key: "leq",
                category: CAT_MATH,
                surface: "≤",
                sort_order: 1,
            },
            SymbolSourceEntry {
                key: "geq",
                category: CAT_MATH,
                surface: "≥",
                sort_order: 2,
            },
        ];
        let bytes = encode_catalog(&src).unwrap();
        let cat = SymbolCatalog::load_bytes(bytes).unwrap();
        let (total, page) = cat.browse(CAT_MATH, 0, 10).unwrap();
        assert_eq!(total, 2);
        assert_eq!(page[0].surface, "≤");
        assert_eq!(cat.resolve(page[0].id), Some("≤"));
    }
}
