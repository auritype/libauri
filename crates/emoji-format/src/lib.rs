//! Compact, versioned emoji catalog format shared by the runtime reader and
//! the offline `auri-emoji-pack` builder.
//!
//! The on-disk layout is a fixed header, fixed-width entry/keyword tables, and
//! one UTF-8 string arena. The runtime never parses TOML and never allocates
//! one `String` per entry; search borrows slices of the arena.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

pub const MAGIC: [u8; 8] = *b"AURIEMJ1";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 64;
pub const ENTRY_LEN: usize = 24;
pub const KEYWORD_LEN: usize = 8;

pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_ARENA_BYTES: usize = 512 * 1024;
pub const MAX_ENTRIES: usize = 4096;
pub const MAX_KEYWORDS: usize = 16384;
pub const MAX_EMOJI_BYTES: usize = 64;
pub const MAX_DESCRIPTION_BYTES: usize = 256;
pub const MAX_KEYWORD_BYTES: usize = 128;
pub const MAX_MATCHES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiError(pub String);

impl EmojiError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for EmojiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EmojiError {}

impl From<io::Error> for EmojiError {
    fn from(err: io::Error) -> Self {
        Self(err.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EmojiSourceEntry<'a> {
    pub emoji: &'a str,
    pub description: &'a str,
    pub keywords: &'a [&'a str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmojiMatch<'a> {
    pub emoji: &'a str,
    pub description: &'a str,
    pub score: u8,
}

#[derive(Debug, Clone, Copy)]
struct Header {
    entry_count: u32,
    keyword_count: u32,
    data_offset: u32,
}

struct Interner<'a> {
    data: Vec<u8>,
    spans: HashMap<&'a str, (u32, u32)>,
}

impl<'a> Interner<'a> {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            spans: HashMap::new(),
        }
    }

    fn intern(&mut self, value: &'a str) -> Result<(u32, u32), EmojiError> {
        if let Some(&span) = self.spans.get(value) {
            return Ok(span);
        }
        let start = self.data.len();
        let end = start.saturating_add(value.len());
        if end > MAX_ARENA_BYTES {
            return Err(EmojiError::new(format!(
                "emoji arena exceeds {MAX_ARENA_BYTES} bytes"
            )));
        }
        self.data.extend_from_slice(value.as_bytes());
        let span = (start as u32, value.len() as u32);
        self.spans.insert(value, span);
        Ok(span)
    }
}

/// Validate the source entries and produce the deterministic runtime catalog.
pub fn encode_catalog(
    entries: &[EmojiSourceEntry<'_>],
    source_hash: [u8; 32],
) -> Result<Vec<u8>, EmojiError> {
    if entries.len() > MAX_ENTRIES {
        return Err(EmojiError::new(format!(
            "too many emoji entries: {} (max {MAX_ENTRIES})",
            entries.len()
        )));
    }

    let total_keywords = entries
        .iter()
        .try_fold(0usize, |acc, entry| acc.checked_add(entry.keywords.len()))
        .ok_or_else(|| EmojiError::new("keyword count overflow"))?;
    if total_keywords > MAX_KEYWORDS {
        return Err(EmojiError::new(format!(
            "too many keywords: {total_keywords} (max {MAX_KEYWORDS})"
        )));
    }

    let mut interner = Interner::new();
    let mut entry_table: Vec<[u32; 6]> = Vec::with_capacity(entries.len());
    let mut keyword_table: Vec<(u32, u16)> = Vec::with_capacity(total_keywords);

    for entry in entries {
        validate_text("emoji", entry.emoji, MAX_EMOJI_BYTES)?;
        validate_text("description", entry.description, MAX_DESCRIPTION_BYTES)?;
        if entry.keywords.is_empty() {
            return Err(EmojiError::new(format!(
                "emoji '{}' has no keywords",
                entry.emoji
            )));
        }
        let (emoji_start, emoji_len) = interner.intern(entry.emoji)?;
        let (desc_start, desc_len) = interner.intern(entry.description)?;
        let keyword_start = keyword_table.len() as u32;
        for keyword in entry.keywords {
            validate_text("keyword", keyword, MAX_KEYWORD_BYTES)?;
            let (start, len) = interner.intern(keyword)?;
            keyword_table.push((
                start,
                u16::try_from(len)
                    .map_err(|_| EmojiError::new(format!("keyword too long: {keyword}")))?,
            ));
        }
        entry_table.push([
            emoji_start,
            emoji_len,
            desc_start,
            desc_len,
            keyword_start,
            entry.keywords.len() as u32,
        ]);
    }

    let raw_data_offset =
        HEADER_LEN + entry_table.len() * ENTRY_LEN + keyword_table.len() * KEYWORD_LEN;
    let data_offset = (raw_data_offset + 3) & !3;
    let total = data_offset
        .checked_add(interner.data.len())
        .ok_or_else(|| EmojiError::new("catalog size overflow"))?;
    if total > MAX_FILE_BYTES {
        return Err(EmojiError::new(format!(
            "catalog exceeds {MAX_FILE_BYTES} bytes"
        )));
    }

    let mut out = vec![0u8; total];
    out[0..8].copy_from_slice(&MAGIC);
    out[8..10].copy_from_slice(&VERSION.to_le_bytes());
    out[10..12].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
    out[12..16].copy_from_slice(&(entry_table.len() as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(keyword_table.len() as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out[24..28].copy_from_slice(&(interner.data.len() as u32).to_le_bytes());
    out[28..60].copy_from_slice(&source_hash);

    let mut pos = HEADER_LEN;
    for entry in &entry_table {
        for value in entry {
            out[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
            pos += 4;
        }
    }
    for (start, len) in &keyword_table {
        out[pos..pos + 4].copy_from_slice(&start.to_le_bytes());
        out[pos + 4..pos + 6].copy_from_slice(&len.to_le_bytes());
        pos += KEYWORD_LEN;
    }
    out[data_offset..].copy_from_slice(&interner.data);
    Ok(out)
}

fn validate_text(kind: &str, value: &str, max: usize) -> Result<(), EmojiError> {
    if value.is_empty() {
        return Err(EmojiError::new(format!("{kind} must not be empty")));
    }
    if value.len() > max {
        return Err(EmojiError::new(format!(
            "{kind} too long: {} bytes (max {max})",
            value.len()
        )));
    }
    Ok(())
}

pub struct EmojiCatalog {
    bytes: Cow<'static, [u8]>,
    header: Header,
}

impl EmojiCatalog {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, EmojiError> {
        Self::from_cow(Cow::Owned(bytes))
    }

    pub fn from_static(bytes: &'static [u8]) -> Result<Self, EmojiError> {
        Self::from_cow(Cow::Borrowed(bytes))
    }

    pub fn from_path(path: &Path) -> Result<Self, EmojiError> {
        let meta = fs::metadata(path)?;
        if meta.len() > MAX_FILE_BYTES as u64 {
            return Err(EmojiError::new(format!(
                "catalog file exceeds {MAX_FILE_BYTES} bytes: {}",
                path.display()
            )));
        }
        let bytes = fs::read(path)?;
        Self::from_bytes(bytes)
    }

    pub fn empty() -> Self {
        let bytes = encode_catalog(&[], [0u8; 32]).expect("empty catalog encodes");
        Self::from_bytes(bytes).expect("empty catalog validates")
    }

    fn from_cow(bytes: Cow<'static, [u8]>) -> Result<Self, EmojiError> {
        let header = Header::parse(&bytes)?;
        Ok(Self { bytes, header })
    }

    pub fn len(&self) -> usize {
        self.header.entry_count as usize
    }

    pub fn is_empty(&self) -> bool {
        self.header.entry_count == 0
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Match a decoded word surface against the catalog keywords.
    ///
    /// Scores: exact keyword = 3; word contains keyword, or word is a keyword
    /// prefix = 2. Results are stable by score and source order, capped at
    /// [`MAX_MATCHES`].
    pub fn search(&self, query: &str) -> Vec<EmojiMatch<'_>> {
        if query.is_empty() || self.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        for index in 0..self.header.entry_count {
            let entry = self.entry(index);
            let mut best = 0u8;
            for offset in 0..entry.keyword_count {
                let keyword = self.keyword(entry.keyword_start + offset);
                let score = if keyword == query {
                    3
                } else if keyword_contained_in_query(keyword, query)
                    || keyword_prefix_hit(keyword, query)
                {
                    2
                } else {
                    0
                };
                if score > best {
                    best = score;
                    if best == 3 {
                        break;
                    }
                }
            }
            if best > 0 {
                results.push(EmojiMatch {
                    emoji: self.text(entry.emoji_start, entry.emoji_len),
                    description: self.text(entry.description_start, entry.description_len),
                    score: best,
                });
            }
        }
        results.sort_by_key(|m| std::cmp::Reverse(m.score));
        results.truncate(MAX_MATCHES);
        results
    }

    fn entry(&self, index: u32) -> EntryView {
        let pos = HEADER_LEN + index as usize * ENTRY_LEN;
        let bytes = &self.bytes;
        EntryView {
            emoji_start: read_u32(bytes, pos),
            emoji_len: read_u32(bytes, pos + 4),
            description_start: read_u32(bytes, pos + 8),
            description_len: read_u32(bytes, pos + 12),
            keyword_start: read_u32(bytes, pos + 16),
            keyword_count: read_u32(bytes, pos + 20),
        }
    }

    fn keyword(&self, index: u32) -> &str {
        let entry_count = self.header.entry_count as usize;
        let pos = HEADER_LEN + entry_count * ENTRY_LEN + index as usize * KEYWORD_LEN;
        let start = read_u32(&self.bytes, pos);
        let len = read_u16(&self.bytes, pos + 4) as u32;
        self.text(start, len)
    }

    fn text(&self, start: u32, len: u32) -> &str {
        let data = &self.bytes[self.header.data_offset as usize..];
        let start = start as usize;
        let end = start + len as usize;
        // `Header::parse` validated every span and the whole arena as UTF-8.
        unsafe { std::str::from_utf8_unchecked(&data[start..end]) }
    }
}

#[derive(Debug, Clone, Copy)]
struct EntryView {
    emoji_start: u32,
    emoji_len: u32,
    description_start: u32,
    description_len: u32,
    keyword_start: u32,
    keyword_count: u32,
}

impl Header {
    fn parse(bytes: &[u8]) -> Result<Self, EmojiError> {
        if bytes.len() < HEADER_LEN {
            return Err(EmojiError::new("catalog shorter than header"));
        }
        if bytes.len() > MAX_FILE_BYTES {
            return Err(EmojiError::new("catalog file too large"));
        }
        if bytes[0..8] != MAGIC {
            return Err(EmojiError::new("bad emoji catalog magic"));
        }
        let version = read_u16(bytes, 8);
        if version != VERSION {
            return Err(EmojiError::new(format!(
                "unsupported emoji catalog version {version}"
            )));
        }
        let header_len = read_u16(bytes, 10) as usize;
        if header_len != HEADER_LEN {
            return Err(EmojiError::new(format!(
                "unsupported header size {header_len}"
            )));
        }
        let entry_count = read_u32(bytes, 12);
        let keyword_count = read_u32(bytes, 16);
        let data_offset = read_u32(bytes, 20);
        let data_len = read_u32(bytes, 24);
        if entry_count as usize > MAX_ENTRIES {
            return Err(EmojiError::new("too many entries"));
        }
        if keyword_count as usize > MAX_KEYWORDS {
            return Err(EmojiError::new("too many keywords"));
        }
        if data_len as usize > MAX_ARENA_BYTES {
            return Err(EmojiError::new("emoji arena too large"));
        }
        let entries_end = HEADER_LEN
            .checked_add(entry_count as usize * ENTRY_LEN)
            .ok_or_else(|| EmojiError::new("entry table overflow"))?;
        let keywords_end = entries_end
            .checked_add(keyword_count as usize * KEYWORD_LEN)
            .ok_or_else(|| EmojiError::new("keyword table overflow"))?;
        let data_offset = data_offset as usize;
        let data_end = data_offset
            .checked_add(data_len as usize)
            .ok_or_else(|| EmojiError::new("data range overflow"))?;
        if data_offset < keywords_end || data_end != bytes.len() {
            return Err(EmojiError::new("invalid emoji catalog table bounds"));
        }
        let arena = &bytes[data_offset..data_end];
        std::str::from_utf8(arena)
            .map_err(|_| EmojiError::new("emoji arena is not valid UTF-8"))?;

        let header = Self {
            entry_count,
            keyword_count,
            data_offset: data_offset as u32,
        };
        header.validate_entries(bytes, arena)?;
        Ok(header)
    }

    fn validate_entries(&self, bytes: &[u8], arena: &[u8]) -> Result<(), EmojiError> {
        for index in 0..self.entry_count {
            let pos = HEADER_LEN + index as usize * ENTRY_LEN;
            let emoji_start = read_u32(bytes, pos);
            let emoji_len = read_u32(bytes, pos + 4);
            let description_start = read_u32(bytes, pos + 8);
            let description_len = read_u32(bytes, pos + 12);
            let keyword_start = read_u32(bytes, pos + 16);
            let keyword_count = read_u32(bytes, pos + 20);
            validate_span(arena, emoji_start, emoji_len, MAX_EMOJI_BYTES)?;
            validate_span(
                arena,
                description_start,
                description_len,
                MAX_DESCRIPTION_BYTES,
            )?;
            if keyword_count == 0
                || keyword_start.saturating_add(keyword_count) > self.keyword_count
            {
                return Err(EmojiError::new("invalid keyword range"));
            }
        }
        for index in 0..self.keyword_count {
            let entry_count = self.entry_count as usize;
            let pos = HEADER_LEN + entry_count * ENTRY_LEN + index as usize * KEYWORD_LEN;
            let start = read_u32(bytes, pos);
            let len = read_u16(bytes, pos + 4) as u32;
            validate_span(arena, start, len, MAX_KEYWORD_BYTES)?;
        }
        Ok(())
    }
}

fn validate_span(arena: &[u8], start: u32, len: u32, max_len: usize) -> Result<(), EmojiError> {
    let start = start as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| EmojiError::new("string span overflow"))?;
    if end > arena.len() || len == 0 || len as usize > max_len {
        return Err(EmojiError::new("invalid string span"));
    }
    std::str::from_utf8(&arena[start..end])
        .map_err(|_| EmojiError::new("string span is not valid UTF-8"))?;
    Ok(())
}

fn read_u16(bytes: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([bytes[pos], bytes[pos + 1]])
}

fn read_u32(bytes: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
}

fn keyword_prefix_hit(keyword: &str, query: &str) -> bool {
    if query.is_empty() || !keyword.starts_with(query) {
        return false;
    }
    query.chars().count() >= 2 || !query.is_ascii()
}

fn keyword_contained_in_query(keyword: &str, query: &str) -> bool {
    if keyword.is_empty() || query.len() <= keyword.len() {
        return false;
    }
    if keyword.is_ascii() || query.is_ascii() {
        return false;
    }
    query.contains(keyword)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        encode_catalog(
            &[
                EmojiSourceEntry {
                    emoji: "😊",
                    description: "微笑",
                    keywords: &["笑", "开心", "哈哈"],
                },
                EmojiSourceEntry {
                    emoji: "⭐",
                    description: "星星",
                    keywords: &["星星", "star"],
                },
            ],
            [7u8; 32],
        )
        .unwrap()
    }

    #[test]
    fn roundtrip_search_keeps_existing_semantics() {
        let catalog = EmojiCatalog::from_bytes(sample()).unwrap();
        assert!(catalog.search("笑").iter().any(|m| m.emoji == "😊"));
        assert!(catalog.search("微笑").iter().any(|m| m.emoji == "😊"));
        assert!(catalog.search("星").iter().any(|m| m.emoji == "⭐"));
        assert!(catalog.search("star").iter().any(|m| m.emoji == "⭐"));
        assert!(catalog.search("ta").is_empty());
        assert!(catalog.search("weixiao").is_empty());
    }

    #[test]
    fn empty_catalog_is_valid() {
        let catalog = EmojiCatalog::empty();
        assert!(catalog.is_empty());
        assert!(catalog.search("笑").is_empty());
    }

    #[test]
    fn from_path_loads_the_same_catalog() {
        let dir = std::env::temp_dir().join(format!(
            "auri-emoji-format-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("emoji.bin");
        std::fs::write(&path, sample()).unwrap();
        let from_disk = EmojiCatalog::from_path(&path).unwrap();
        assert!(from_disk.search("笑").iter().any(|m| m.emoji == "😊"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_magic_and_truncation_are_rejected() {
        let mut bytes = sample();
        bytes[0] ^= 0xff;
        assert!(EmojiCatalog::from_bytes(bytes).is_err());

        let bytes = sample();
        assert!(EmojiCatalog::from_bytes(bytes[..HEADER_LEN - 1].to_vec()).is_err());
    }

    #[test]
    fn source_hash_is_preserved() {
        let bytes = sample();
        assert_eq!(&bytes[28..60], &[7u8; 32]);
    }
}
