//! Wubi table (character-code) input parsing and frequency layering.
//!
//! Table rows are not pinyin: `text -> code` (plus a source weight/order). The
//! pinyin parser must not be involved (`units`/`reading` stay empty).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use auri_lexical::v8_segment_build::LexEntry;
use auri_protocol::CodeSpace;

#[derive(Debug, Clone)]
pub struct TableRow {
    pub text: String,
    pub code: String,
    pub raw_weight: u32,
}

#[derive(Debug, Default, Clone)]
pub struct TableCleanStats {
    pub raw_rows: usize,
    pub dropped_code: usize,
    pub dropped_pua: usize,
    pub dropped_radical: usize,
    pub dropped_duplicate: usize,
    pub entries: usize,
    pub common_entries: usize,
    pub rare_entries: usize,
}

#[derive(Debug, Default, Clone)]
pub struct TableBuild {
    pub entries: Vec<LexEntry>,
    pub stats: TableCleanStats,
}

pub fn parse_table_file(path: &Path) -> Result<Vec<TableRow>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read table source {}", path.display()))?;
    parse_table_text(&raw)
}

fn parse_table_text(raw: &str) -> Result<Vec<TableRow>> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut columns: Option<Vec<String>> = None;
    let mut in_front = false;
    let mut data_started = false;
    let mut rows = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i].trim_end_matches('\r');
        let trimmed = line.trim();
        i += 1;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "---" {
            in_front = true;
            continue;
        }
        if in_front && trimmed == "..." {
            in_front = false;
            data_started = true;
            continue;
        }
        if in_front {
            if let Some(rest) = trimmed.strip_prefix("columns:") {
                let mut cols = Vec::new();
                if !rest.trim().is_empty() {
                    cols.push(rest.trim().to_string());
                }
                while i < lines.len() {
                    let candidate = lines[i].trim_end_matches('\r').trim();
                    if let Some(name) = candidate.strip_prefix("- ") {
                        cols.push(name.trim().to_string());
                        i += 1;
                    } else {
                        break;
                    }
                }
                columns = Some(cols);
            }
            continue;
        }
        if !data_started {
            data_started = true;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let (ti, ci, wi) = column_indices(columns.as_deref());
        let Some(text) = fields.get(ti).map(|s| s.trim()) else {
            continue;
        };
        let Some(code) = fields.get(ci).map(|s| s.trim()) else {
            continue;
        };
        if text.is_empty() || code.is_empty() {
            continue;
        }
        let raw_weight = wi
            .and_then(|idx| fields.get(idx))
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        rows.push(TableRow {
            text: text.to_string(),
            code: code.to_string(),
            raw_weight,
        });
    }
    if rows.is_empty() {
        bail!("no table rows parsed");
    }
    Ok(rows)
}

fn column_indices(columns: Option<&[String]>) -> (usize, usize, Option<usize>) {
    let Some(cols) = columns else {
        return (0, 1, Some(2));
    };
    let find = |name: &str| cols.iter().position(|c| c == name);
    let text = find("text").unwrap_or(0);
    let code = find("code").unwrap_or(1);
    let weight = find("weight");
    (text, code, weight)
}

pub fn parse_common_charset(path: &Path) -> Result<HashSet<char>> {
    let bytes = fs::read(path).with_context(|| format!("read charset {}", path.display()))?;
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let mut set = HashSet::new();
    for line in text.lines() {
        let first = line.trim_end_matches('\r').split('\t').next().unwrap_or("");
        if let Some(ch) = first.chars().next() {
            if !ch.is_whitespace() {
                set.insert(ch);
            }
        }
    }
    Ok(set)
}

pub fn read_char_freq(path: &Path) -> Result<HashMap<char, u32>> {
    let rows = parse_table_file(path)?;
    let mut out: HashMap<char, u32> = HashMap::new();
    for row in rows {
        let mut chars = row.text.chars();
        let Some(ch) = chars.next() else { continue };
        if chars.next().is_some() {
            continue;
        }
        let e = out.entry(ch).or_insert(0);
        *e = (*e).max(row.raw_weight);
    }
    Ok(out)
}

pub fn build_table(
    code_space: CodeSpace,
    rows: Vec<TableRow>,
    common: &HashSet<char>,
    freq86: &HashMap<char, u32>,
) -> TableBuild {
    let mut stats = TableCleanStats {
        raw_rows: rows.len(),
        ..Default::default()
    };
    let mut cleaned = Vec::with_capacity(rows.len());
    for row in rows {
        if !is_code(&row.code) {
            stats.dropped_code += 1;
            continue;
        }
        let text = row.text.trim();
        if text.is_empty() {
            stats.dropped_code += 1;
            continue;
        }
        if text.chars().any(is_pua) {
            stats.dropped_pua += 1;
            continue;
        }
        if text.chars().any(is_excluded_radical) {
            stats.dropped_radical += 1;
            continue;
        }
        cleaned.push(row);
    }

    let mut by_key: HashMap<(String, String), u16> = HashMap::new();
    match code_space {
        CodeSpace::Wubi86 => {
            let max = cleaned.iter().map(|r| r.raw_weight).max().unwrap_or(0);
            let max_ln = (max as f64 + 1.0).ln().max(f64::EPSILON);
            for row in cleaned {
                let freq = if row.raw_weight == 0 {
                    1
                } else {
                    (1.0 + (row.raw_weight as f64 + 1.0).ln() / max_ln * 65534.0)
                        .round()
                        .clamp(1.0, 65535.0) as u16
                };
                insert_max(&mut by_key, &row, freq);
            }
        }
        CodeSpace::Wubi98 => {
            let max_freq86 = freq86.values().copied().max().unwrap_or(0);
            let max_ln = (max_freq86 as f64 + 1.0).ln().max(f64::EPSILON);
            let common_rows: Vec<&TableRow> = cleaned
                .iter()
                .filter(|r| common.contains(&first_char(&r.text)))
                .collect();
            let rare_rows: Vec<&TableRow> = cleaned
                .iter()
                .filter(|r| !common.contains(&first_char(&r.text)))
                .collect();
            let common_n = common_rows.len().max(1);
            for (i, row) in common_rows.iter().enumerate() {
                let ch = first_char(&row.text);
                let freq = if let Some(w) = freq86.get(&ch).copied().filter(|&w| w > 0) {
                    32768u32 + ((w as f64 + 1.0).ln() / max_ln * 32767.0).round() as u32
                } else {
                    16384u32 + (((common_n - i) as f64 / common_n as f64) * 16383.0).round() as u32
                };
                insert_max(&mut by_key, row, freq.min(65535) as u16);
            }
            let rare_n = rare_rows.len().max(1);
            for (i, row) in rare_rows.iter().enumerate() {
                let freq = 1u32 + (((rare_n - i) as f64 / rare_n as f64) * 16382.0).round() as u32;
                insert_max(&mut by_key, row, freq.min(65535) as u16);
            }
        }
        CodeSpace::Pinyin => {
            unreachable!("pinyin must use the pinyin converter path");
        }
    }

    let mut entries = Vec::with_capacity(by_key.len());
    for ((code, text), freq) in by_key {
        entries.push(LexEntry::new(code, text, freq));
    }
    stats.dropped_duplicate = cleaned_count_after(&stats, entries.len());
    stats.entries = entries.len();
    stats.common_entries = entries
        .iter()
        .filter(|e| common.contains(&first_char(&e.text)))
        .count();
    stats.rare_entries = stats.entries.saturating_sub(stats.common_entries);
    TableBuild { entries, stats }
}

fn cleaned_count_after(stats: &TableCleanStats, after: usize) -> usize {
    stats
        .raw_rows
        .saturating_sub(stats.dropped_code + stats.dropped_pua + stats.dropped_radical)
        .saturating_sub(after)
}

fn insert_max(map: &mut HashMap<(String, String), u16>, row: &TableRow, freq: u16) {
    let key = (row.code.clone(), row.text.clone());
    let e = map.entry(key).or_insert(0);
    *e = (*e).max(freq);
}

fn first_char(text: &str) -> char {
    text.chars().next().unwrap_or('\0')
}

fn is_code(code: &str) -> bool {
    (1..=4).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase())
}

fn is_pua(ch: char) -> bool {
    let cp = ch as u32;
    (0xE000..=0xF8FF).contains(&cp) || (0xF0000..=0x10FFFF).contains(&cp)
}

fn is_excluded_radical(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x2EFF).contains(&cp)
        || (0x2F00..=0x2FDF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x2F800..=0x2FA1F).contains(&cp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yaml_columns_and_cleans_pua_and_radicals() {
        let text = "---\nname: x\ncolumns:\n  - text\n  - code\n  - weight\n  - stem\n...\n工\ta\t10\taaaa\n㠭\taaaa\t2\taaaa\n⼯\taaaa\t9\taaaa\n\u{f0000}\taaaa\t1\taaaa\n";
        let rows = parse_table_text(text).unwrap();
        assert_eq!(rows.len(), 4);
        let common: HashSet<char> = ['工', '㠭'].into_iter().collect();
        let built = build_table(CodeSpace::Wubi86, rows, &common, &HashMap::new());
        let texts: Vec<&str> = built.entries.iter().map(|e| e.text.as_str()).collect();
        assert!(texts.contains(&"工"));
        assert!(texts.contains(&"㠭"));
        assert!(!texts.contains(&"⼯"));
        assert_eq!(built.stats.dropped_pua, 1);
        assert_eq!(built.stats.dropped_radical, 1);
    }

    #[test]
    fn wubi98_prefers_shared_86_frequency() {
        let rows = vec![
            TableRow {
                text: "佻".into(),
                code: "wqiy".into(),
                raw_weight: 998702,
            },
            TableRow {
                text: "你".into(),
                code: "wqiy".into(),
                raw_weight: 998701,
            },
        ];
        let common: HashSet<char> = ['佻', '你'].into_iter().collect();
        let freq86: HashMap<char, u32> = [('你', 492_524u32)].into_iter().collect();
        let built = build_table(CodeSpace::Wubi98, rows, &common, &freq86);
        let mut got: Vec<&str> = built.entries.iter().map(|e| e.text.as_str()).collect();
        got.sort_by_key(|t| std::cmp::Reverse(effective_freq(&built, t)));
        assert_eq!(got.first().copied(), Some("你"));
    }

    fn effective_freq(built: &TableBuild, text: &str) -> u16 {
        built
            .entries
            .iter()
            .find(|e| e.text == text)
            .map(|e| e.freq)
            .unwrap_or(0)
    }

    fn top(built: &TableBuild, code: &str, n: usize) -> Vec<String> {
        let mut hits: Vec<&LexEntry> = built.entries.iter().filter(|e| e.code == code).collect();
        hits.sort_by(|a, b| b.freq.cmp(&a.freq).then_with(|| a.text.cmp(&b.text)));
        hits.into_iter().take(n).map(|e| e.text.clone()).collect()
    }

    #[test]
    #[ignore = "requires unpublished sibling auritype-corpus/wubi sources; run: cargo test -p auritype-lexical-convert real_wubi_golden -- --ignored"]
    fn real_wubi_golden() {
        let base = Path::new("../../../auritype-corpus/wubi");
        let mut rows = parse_table_file(&base.join("wubi86.chars.dict.yaml")).unwrap();
        rows.extend(parse_table_file(&base.join("wubi86.words.dict.yaml")).unwrap());
        let built86 = build_table(CodeSpace::Wubi86, rows, &HashSet::new(), &HashMap::new());
        assert_eq!(top(&built86, "a", 2), vec!["工", "戈"]);
        assert_eq!(top(&built86, "aa", 2), vec!["式", "戒"]);
        assert_eq!(top(&built86, "aaaa", 1), vec!["工"]);
        assert_eq!(top(&built86, "khlg", 1), vec!["中国"]);

        let common = parse_common_charset(&base.join("charset/GB18030-27533.txt")).unwrap();
        let freq = read_char_freq(&base.join("wubi86.chars.dict.yaml")).unwrap();
        let rows98 = parse_table_file(&base.join("wubi98.dict.yaml")).unwrap();
        let built98 = build_table(CodeSpace::Wubi98, rows98, &common, &freq);
        assert_eq!(top(&built98, "wqiy", 2), vec!["你", "佻"]);
        assert_eq!(top(&built98, "aaaa", 3), vec!["工", "㠭", "𪛜"]);
        assert_eq!(top(&built98, "a", 2), vec!["工", "戈"]);
    }

    #[test]
    fn reads_utf16_common_charset() {
        let path = std::env::temp_dir().join(format!(
            "auri-charset-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut bytes = vec![0xFF, 0xFE];
        for ch in "工你".chars() {
            for unit in ch.encode_utf16(&mut [0; 2]).iter() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            for unit in "\tcode\r\n".encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
        }
        std::fs::write(&path, bytes).unwrap();
        let set = parse_common_charset(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(set.contains(&'工'));
        assert!(set.contains(&'你'));
    }
}
