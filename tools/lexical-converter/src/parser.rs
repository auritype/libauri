use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result};
use kernel::foundation::canonical_pinyin::{parse_units, CanonicalPinyin, UnitTone};
use serde::{Deserialize, Serialize};

use crate::InputFormat;

// ── OpenCC 繁→简转换 ──

#[cfg(feature = "opencc")]
mod opencc_conv {
    use ferrous_opencc::config::BuiltinConfig;
    use ferrous_opencc::OpenCC;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    static CONVERTER: OnceLock<Option<OpenCC>> = OnceLock::new();
    static DISABLED: AtomicBool = AtomicBool::new(false);

    fn get_converter() -> Option<&'static OpenCC> {
        CONVERTER
            .get_or_init(|| match OpenCC::from_config(BuiltinConfig::T2s) {
                Ok(cc) => Some(cc),
                Err(e) => {
                    eprintln!(
                        "Warning: OpenCC t2s not available: {}. Traditional→Simplified disabled.",
                        e
                    );
                    None
                }
            })
            .as_ref()
    }

    pub fn set_disabled(v: bool) {
        DISABLED.store(v, Ordering::Relaxed);
    }

    pub fn t2s(text: &str) -> String {
        if DISABLED.load(Ordering::Relaxed) {
            return text.to_string();
        }
        match get_converter() {
            Some(cc) => cc.convert(text),
            None => text.to_string(),
        }
    }
}

#[cfg(not(feature = "opencc"))]
mod opencc_conv {
    pub fn set_disabled(_v: bool) {}
    pub fn t2s(text: &str) -> String {
        text.to_string()
    }
}

pub use opencc_conv::{set_disabled, t2s};

/// 文本规范化统计计数器
#[derive(Debug, Default, Clone, Serialize)]
pub struct NormalizationCounts {
    pub zero_width_stripped: usize,
    pub fullwidth_to_ascii: usize,
    pub bom_cleaned: usize,
    pub trailing_punct_removed: usize,
    pub simplified_chinese_converted: usize,
}

impl std::ops::AddAssign for NormalizationCounts {
    fn add_assign(&mut self, other: Self) {
        self.zero_width_stripped += other.zero_width_stripped;
        self.fullwidth_to_ascii += other.fullwidth_to_ascii;
        self.bom_cleaned += other.bom_cleaned;
        self.trailing_punct_removed += other.trailing_punct_removed;
        self.simplified_chinese_converted += other.simplified_chinese_converted;
    }
}

impl std::ops::Add for NormalizationCounts {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self {
            zero_width_stripped: self.zero_width_stripped + other.zero_width_stripped,
            fullwidth_to_ascii: self.fullwidth_to_ascii + other.fullwidth_to_ascii,
            bom_cleaned: self.bom_cleaned + other.bom_cleaned,
            trailing_punct_removed: self.trailing_punct_removed + other.trailing_punct_removed,
            simplified_chinese_converted: self.simplified_chinese_converted
                + other.simplified_chinese_converted,
        }
    }
}

/// 解析输出：记录 + 规范化统计
pub struct ParseOutput {
    pub records: Vec<DictRecord>,
    pub norm_counts: NormalizationCounts,
}

/// **文件级调号判定**（字节规范 §7 / RFC R7 §5.4-1、2）。
///
/// - 文件内**任意**记录出现过调号证据 ⇒ 该文件是"带调文件"：所有未标记音节的
///   `tone` 归为 `Some(5)`（轻声）；
/// - 整个文件无任何调号证据 ⇒ 未标记音节归为 `Some(0)`（unknown，**不得**惩罚）。
///
/// 幂等：重复调用不会改变结果（第二遍已无 `None`）。
/// 仅用于拼音族（Rime / 万象）解析路径；形码（五笔）不走此规则。
fn apply_file_level_tones(records: &mut [DictRecord]) {
    let file_has_tones = records.iter().any(|r| r.has_tone_marks);
    let fallback = if file_has_tones { 5u8 } else { 0u8 };
    for rec in records.iter_mut() {
        for u in rec.units.iter_mut() {
            if u.tone.is_none() {
                u.tone = Some(fallback);
            }
        }
    }
}

/// 解析后的词条记录（频率保留原始 u32，由 main.rs 做对数归一化）
#[derive(Debug, Clone)]
pub struct DictRecord {
    pub pinyin: String,
    pub text: String,
    pub frequency: u32, // 原始频率，不截断
    pub flags: u8,
    /// §3.4.A: 第4列注释原文（用于 flags_dict 标签构建）
    #[allow(dead_code)]
    pub annotation: Option<String>,
    /// 音节级 `(len, tone)` —— 码元表的构建输入（字节规范 §2.4/§7）。
    /// 不变量：`Σ units[i].len == pinyin.len()`。
    /// 经过 [`apply_file_level_tones`] 后 `tone` 恒为 `Some(_)`。
    pub units: Vec<UnitTone>,
    /// 该行原始拼音是否出现过调号证据（构建端"文件级带调判定"的输入）。
    pub has_tone_marks: bool,
}

/// 由原始拼音派生 `(pinyin, units, has_tone_marks)`。
///
/// 键语义以 `normalize_pinyin` 为准（`parse_units().phonetic` 与之逐字节一致，
/// 由 `kernel::foundation::canonical_pinyin` 的不变量测试保证）。
fn canonical_with_units(raw_pinyin: &str, text: &str) -> Result<(String, Vec<UnitTone>, bool)> {
    let parsed = parse_units(raw_pinyin);
    let canonical = CanonicalPinyin::new(&parsed.phonetic).map_err(|e| {
        anyhow::anyhow!(
            "Pinyin normalization failed for '{}' (text='{}'): {}",
            raw_pinyin,
            text,
            e
        )
    })?;
    Ok((canonical.to_string(), parsed.units, parsed.has_tone_marks))
}

impl DictRecord {
    #[allow(dead_code)]
    pub fn new(raw_pinyin: &str, text: &str, frequency: u32, flags: u8) -> Result<Self> {
        let (pinyin, units, has_tone_marks) = canonical_with_units(raw_pinyin, text)?;
        Ok(Self {
            pinyin,
            text: text.to_string(),
            frequency,
            flags,
            annotation: None,
            units,
            has_tone_marks,
        })
    }

    pub fn new_normalized(
        raw_pinyin: &str,
        text: &str,
        frequency: u32,
        flags: u8,
        annotation: Option<String>,
    ) -> Result<Self> {
        let (pinyin, units, has_tone_marks) = canonical_with_units(raw_pinyin, text)?;
        Ok(Self {
            pinyin,
            text: text.to_string(),
            frequency,
            flags,
            annotation,
            units,
            has_tone_marks,
        })
    }

    pub fn new_opt(raw_pinyin: &str, text: &str, frequency: u32, flags: u8) -> Option<Self> {
        let (pinyin, units, has_tone_marks) = canonical_with_units(raw_pinyin, text).ok()?;
        Some(Self {
            pinyin,
            text: text.to_string(),
            frequency,
            flags,
            annotation: None,
            units,
            has_tone_marks,
        })
    }
}

/// §3.9 文本规范化：零宽字符/BOM/全角→半角/首尾标点
/// 返回 (规范化后文本, 规范化统计)
fn normalize_text(raw: &str) -> (String, NormalizationCounts) {
    let mut counts = NormalizationCounts::default();
    let mut s = raw.to_string();

    // 剥离 BOM
    if s.contains('\u{FEFF}') {
        counts.bom_cleaned += 1;
        s = s.replace('\u{FEFF}', "");
    }

    // 剥离零宽字符
    let zw_before = s.len();
    s = s
        .replace('\u{200B}', "") // Zero-Width Space
        .replace('\u{200C}', "") // ZWNJ
        .replace('\u{200D}', ""); // ZWJ
    if s.len() < zw_before {
        counts.zero_width_stripped += 1;
    }

    // 全角 ASCII → 半角
    let mut had_fullwidth = false;
    s = s
        .chars()
        .map(|c| {
            let half = match c {
                '！' => '!',
                '＂' => '"',
                '＃' => '#',
                '＄' => '$',
                '％' => '%',
                '＆' => '&',
                '＇' => '\'',
                '（' => '(',
                '）' => ')',
                '＊' => '*',
                '＋' => '+',
                '，' => ',',
                '－' => '-',
                '．' => '.',
                '／' => '/',
                '０' => '0',
                '１' => '1',
                '２' => '2',
                '３' => '3',
                '４' => '4',
                '５' => '5',
                '６' => '6',
                '７' => '7',
                '８' => '8',
                '９' => '9',
                '：' => ':',
                '；' => ';',
                '＜' => '<',
                '＝' => '=',
                '＞' => '>',
                '？' => '?',
                '＠' => '@',
                'Ａ' => 'A',
                'Ｂ' => 'B',
                'Ｃ' => 'C',
                'Ｄ' => 'D',
                'Ｅ' => 'E',
                'Ｆ' => 'F',
                'Ｇ' => 'G',
                'Ｈ' => 'H',
                'Ｉ' => 'I',
                'Ｊ' => 'J',
                'Ｋ' => 'K',
                'Ｌ' => 'L',
                'Ｍ' => 'M',
                'Ｎ' => 'N',
                'Ｏ' => 'O',
                'Ｐ' => 'P',
                'Ｑ' => 'Q',
                'Ｒ' => 'R',
                'Ｓ' => 'S',
                'Ｔ' => 'T',
                'Ｕ' => 'U',
                'Ｖ' => 'V',
                'Ｗ' => 'W',
                'Ｘ' => 'X',
                'Ｙ' => 'Y',
                'Ｚ' => 'Z',
                '［' => '[',
                '＼' => '\\',
                '］' => ']',
                '＾' => '^',
                '＿' => '_',
                '｀' => '`',
                'ａ' => 'a',
                'ｂ' => 'b',
                'ｃ' => 'c',
                'ｄ' => 'd',
                'ｅ' => 'e',
                'ｆ' => 'f',
                'ｇ' => 'g',
                'ｈ' => 'h',
                'ｉ' => 'i',
                'ｊ' => 'j',
                'ｋ' => 'k',
                'ｌ' => 'l',
                'ｍ' => 'm',
                'ｎ' => 'n',
                'ｏ' => 'o',
                'ｐ' => 'p',
                'ｑ' => 'q',
                'ｒ' => 'r',
                'ｓ' => 's',
                'ｔ' => 't',
                'ｕ' => 'u',
                'ｖ' => 'v',
                'ｗ' => 'w',
                'ｘ' => 'x',
                'ｙ' => 'y',
                'ｚ' => 'z',
                '｛' => '{',
                '｜' => '|',
                '｝' => '}',
                '～' => '~',
                _ => return c,
            };
            had_fullwidth = true;
            half
        })
        .collect();
    if had_fullwidth {
        counts.fullwidth_to_ascii += 1;
    }

    // 繁→简转换 (§3.9 可选，需 opencc feature)
    let before_t2s = s.clone();
    s = t2s(&s);
    if s != before_t2s {
        counts.simplified_chinese_converted += 1;
    }

    // 剥离首尾标点
    let trimmed = s.trim_matches(|c: char| c.is_ascii_punctuation() || c == ' ' || c == '\u{3000}');
    if trimmed.len() < s.len() {
        counts.trailing_punct_removed += 1;
    }

    (trimmed.to_string(), counts)
}

/// 格式解析器 trait
pub trait FormatParser {
    fn parse<R: Read>(reader: R, default_freq: u16) -> Result<ParseOutput>;
}

/// JSON 输入格式
#[derive(Debug, Deserialize)]
struct JsonEntry {
    pinyin: String,
    #[serde(alias = "text", alias = "hanzi", alias = "word")]
    text: String,
    #[serde(default)]
    frequency: Option<u32>,
    #[serde(default)]
    flags: Option<u8>,
}

/// 根据格式解析文件
pub fn parse_file(path: &Path, format: &InputFormat, default_freq: u16) -> Result<ParseOutput> {
    let file =
        fs::File::open(path).with_context(|| format!("Cannot open input file: {:?}", path))?;

    match format {
        InputFormat::Tsv => <TsvParser as FormatParser>::parse(file, default_freq),
        InputFormat::Csv => <CsvParser as FormatParser>::parse(file, default_freq),
        InputFormat::Simple => <SimpleParser as FormatParser>::parse(file, default_freq),
        InputFormat::Json => <JsonParser as FormatParser>::parse(file, default_freq),
        InputFormat::Rime => <RimeParser as FormatParser>::parse(file, default_freq),
    }
}

// ========== TSV 格式 ==========
struct TsvParser;

impl FormatParser for TsvParser {
    fn parse<R: Read>(reader: R, default_freq: u16) -> Result<ParseOutput> {
        let buf = BufReader::new(reader);
        let mut records = Vec::new();
        let mut norm_counts = NormalizationCounts::default();

        for (_line_no, line) in buf.lines().enumerate() {
            let line = line?;
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }

            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 2 {
                continue;
            }

            let raw_pinyin = parts[0].trim().to_lowercase();
            let raw_text = parts[1].trim();
            let (text, nc) = normalize_text(raw_text);
            norm_counts += nc;
            let frequency = parts
                .get(2)
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(default_freq as u32);
            let flags = parts
                .get(3)
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(0);
            let annotation = parts
                .get(4)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if text.is_empty() {
                continue;
            }

            if let Ok(rec) =
                DictRecord::new_normalized(&raw_pinyin, &text, frequency, flags, annotation)
            {
                records.push(rec);
            } else if let Some(rec) = DictRecord::new_opt(&raw_pinyin, &text, frequency, flags) {
                records.push(rec);
            }
        }

        Ok(ParseOutput {
            records,
            norm_counts,
        })
    }
}

// ========== CSV 格式 ==========
struct CsvParser;

impl FormatParser for CsvParser {
    fn parse<R: Read>(reader: R, default_freq: u16) -> Result<ParseOutput> {
        let mut csv_reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .trim(csv::Trim::All)
            .flexible(true)
            .from_reader(reader);

        let mut records = Vec::new();
        let mut norm_counts = NormalizationCounts::default();

        for (_line_no, result) in csv_reader.records().enumerate() {
            let row = result?;

            if row.len() < 2 {
                continue;
            }

            let raw_pinyin = row[0].trim().to_lowercase();
            let raw_text = row[1].trim();
            let (text, nc) = normalize_text(raw_text);
            norm_counts += nc;
            let frequency = row
                .get(2)
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(default_freq as u32);
            let flags = row
                .get(3)
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(0);
            let annotation = row
                .get(4)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if text.is_empty() {
                continue;
            }

            if let Ok(rec) =
                DictRecord::new_normalized(&raw_pinyin, &text, frequency, flags, annotation)
            {
                records.push(rec);
            } else if let Some(rec) = DictRecord::new_opt(&raw_pinyin, &text, frequency, flags) {
                records.push(rec);
            }
        }

        Ok(ParseOutput {
            records,
            norm_counts,
        })
    }
}

// ========== Simple 格式（空格分隔） ==========
struct SimpleParser;

impl FormatParser for SimpleParser {
    fn parse<R: Read>(reader: R, default_freq: u16) -> Result<ParseOutput> {
        let buf = BufReader::new(reader);
        let mut records = Vec::new();
        let mut norm_counts = NormalizationCounts::default();

        for (_line_no, line) in buf.lines().enumerate() {
            let line = line?;
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }

            let raw_pinyin = parts[0].to_lowercase();
            let raw_text = parts[1];
            let (text, nc) = normalize_text(raw_text);
            norm_counts += nc;
            let frequency = parts
                .get(2)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(default_freq as u32);
            let flags = parts.get(3).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
            let annotation = parts
                .get(4)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if text.is_empty() {
                continue;
            }

            if let Ok(rec) =
                DictRecord::new_normalized(&raw_pinyin, &text, frequency, flags, annotation)
            {
                records.push(rec);
            } else if let Some(rec) = DictRecord::new_opt(&raw_pinyin, &text, frequency, flags) {
                records.push(rec);
            }
        }

        Ok(ParseOutput {
            records,
            norm_counts,
        })
    }
}

// ========== JSON 格式 ==========
struct JsonParser;

impl FormatParser for JsonParser {
    fn parse<R: Read>(mut reader: R, _default_freq: u16) -> Result<ParseOutput> {
        let mut content = String::new();
        reader.read_to_string(&mut content)?;

        let entries: Vec<JsonEntry> = serde_json::from_str(&content).context(
            "Failed to parse JSON. Expected an array of {pinyin, text, frequency?, flags?} objects",
        )?;

        let mut records = Vec::new();
        let mut norm_counts = NormalizationCounts::default();
        for e in entries {
            if e.text.is_empty() {
                continue;
            }
            let (text, nc) = normalize_text(&e.text);
            norm_counts += nc;
            if let Some(rec) = DictRecord::new_opt(
                &e.pinyin,
                &text,
                e.frequency.unwrap_or(1000),
                e.flags.unwrap_or(0),
            ) {
                records.push(rec);
            }
        }

        Ok(ParseOutput {
            records,
            norm_counts,
        })
    }
}

// ========== Rime 万象 YAML 格式 ==========
///
/// 格式: 汉字\t拼音（含声调，空格分隔）\t频率[可选]
///
/// 处理:
/// - 跳过 YAML 元数据行（`---`, `...`, `name:`, `version:`, `sort:`, `columns:` 等）
/// - 跳过特殊行（`use_preset_vocabulary:`）
/// - Canonical Pinyin 规范化（NFD → ü→v → lowercase → [a-z]+）
struct RimeParser;

impl FormatParser for RimeParser {
    fn parse<R: Read>(reader: R, default_freq: u16) -> Result<ParseOutput> {
        let buf = BufReader::new(reader);
        let mut records = Vec::new();
        let mut norm_counts = NormalizationCounts::default();
        let mut in_header = true;

        for (line_no, line) in buf.lines().enumerate() {
            let line = line?;
            let line = line.trim();

            if line.is_empty() {
                continue;
            }

            if line == "..." {
                in_header = false;
                continue;
            }

            if in_header {
                if line.starts_with('#')
                    || line.starts_with("---")
                    || line.starts_with("name:")
                    || line.starts_with("version:")
                    || line.starts_with("sort:")
                    || line.starts_with("columns:")
                    || line.starts_with("use_preset_vocabulary:")
                    || line.starts_with("...")
                {
                    continue;
                }
                in_header = false;
            }

            if line.starts_with('#') || line.starts_with("//") {
                continue;
            }

            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 2 {
                continue;
            }

            let raw_text = parts[0].trim();
            if raw_text.is_empty() {
                continue;
            }
            let (text, nc) = normalize_text(raw_text);
            norm_counts += nc;

            let raw_pinyin = parts[1].trim();
            let frequency = parts
                .get(2)
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(default_freq as u32);
            let annotation = parts
                .get(3)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let flags = annotation.as_ref().map(|_| 1u8).unwrap_or(0);

            match DictRecord::new_normalized(
                raw_pinyin,
                &text,
                frequency,
                flags,
                annotation.clone(),
            ) {
                Ok(rec) => records.push(rec),
                Err(_e) => {
                    let fallback = raw_pinyin.to_lowercase();
                    if let Some(rec) = DictRecord::new_opt(&fallback, &text, frequency, flags) {
                        records.push(rec);
                    } else {
                        tracing::debug!(
                            "Line {}: Cannot normalize pinyin '{}' for text '{}'",
                            line_no + 1,
                            raw_pinyin,
                            text
                        );
                    }
                }
            }

            if records.len() % 100000 == 0 {
                tracing::info!("  Parsed {} records...", records.len());
            }
        }

        // 文件级调号判定（§7）：带调文件内未标记音节 = 轻声(5)；无调文件 = unknown(0)
        apply_file_level_tones(&mut records);

        Ok(ParseOutput {
            records,
            norm_counts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_rime(input: &str) -> Vec<DictRecord> {
        <RimeParser as FormatParser>::parse(input.as_bytes(), 1000)
            .unwrap()
            .records
    }

    #[test]
    fn test_parse_rime_basic() {
        let records = parse_rime("---\nname: test\n...\n你好\tni hao\t9500\n世界\tshi jie\t8000\n");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].pinyin, "nihao");
        assert_eq!(records[0].text, "你好");
        assert_eq!(records[0].frequency, 9500);
    }

    #[test]
    fn test_parse_rime_with_tones() {
        let records = parse_rime("---\nname: test\n...\n阿爸\tā bà\t716\n");
        assert_eq!(records[0].pinyin, "aba");
        assert_eq!(records[0].text, "阿爸");
    }

    // ── 码元表输入：音节级 (len, tone) ──────────────────────────────

    #[test]
    fn parse_rime_extracts_units_and_tones() {
        let records = parse_rime("---\nname: test\n...\n你好\tnǐ hǎo\t1000\n");
        let r = &records[0];
        assert_eq!(r.pinyin, "nihao");
        assert_eq!(
            r.units,
            vec![
                UnitTone {
                    len: 2,
                    tone: Some(3)
                },
                UnitTone {
                    len: 3,
                    tone: Some(3)
                }
            ]
        );
        assert!(r.has_tone_marks);
        assert_eq!(
            r.units.iter().map(|u| u.len as usize).sum::<usize>(),
            r.pinyin.len(),
            "Σ units.len 必须等于码长"
        );
    }

    #[test]
    fn parse_rime_untoned_source_has_no_tone_evidence() {
        let records = parse_rime("---\nname: test\n...\n你好\tni hao\t1000\n");
        let r = &records[0];
        assert_eq!(r.pinyin, "nihao");
        // 无调文件 ⇒ 文件级规则归为 unknown(0)（不得留 None，也不得惩罚）
        assert!(r.units.iter().all(|u| u.tone == Some(0)));
        assert!(!r.has_tone_marks, "无调来源不得被当成带调文件");
    }

    #[test]
    fn parse_rime_umlaut_unit_is_one_byte() {
        let records = parse_rime("---\nname: test\n...\n绿\tlǜ\t100\n");
        let r = &records[0];
        assert_eq!(r.pinyin, "lv");
        assert_eq!(
            r.units,
            vec![UnitTone {
                len: 2,
                tone: Some(4)
            }]
        );
    }

    #[test]
    fn parse_rime_apostrophe_is_unit_boundary() {
        let records = parse_rime("---\nname: test\n...\n西安\txī'ān\t100\n");
        let r = &records[0];
        assert_eq!(r.pinyin, "xian");
        assert_eq!(r.units.len(), 2, "撇号必须是码元边界");
        assert_eq!(r.units[0].len, 2);
        assert_eq!(r.units[1].len, 2);
    }

    // ── 文件级调号判定（§7 / RFC §5.4）────────────────────────────────

    #[test]
    fn file_level_rule_unmarked_syllable_in_toned_file_is_neutral() {
        // wǒ men：men 未标记，但同文件有调号 ⇒ 轻声(5)
        let records = parse_rime("---\nname: test\n...\n我们\twǒ men\t1000\n");
        let r = &records[0];
        assert_eq!(r.pinyin, "women");
        assert_eq!(
            r.units,
            vec![
                UnitTone {
                    len: 2,
                    tone: Some(3)
                },
                UnitTone {
                    len: 3,
                    tone: Some(5)
                },
            ],
            "带调文件内未标记音节必须判定为轻声"
        );
    }

    #[test]
    fn file_level_rule_untoned_file_is_unknown() {
        let records = parse_rime("---\nname: test\n...\n你好\tni hao\t1000\n我们\two men\t500\n");
        for r in &records {
            assert!(
                r.units.iter().all(|u| u.tone == Some(0)),
                "无调文件必须整档 unknown(0)"
            );
            assert!(!r.has_tone_marks);
        }
    }

    #[test]
    fn file_level_rule_leaves_explicit_tones_intact() {
        let records = parse_rime("---\nname: test\n...\n你好\tnǐ hǎo\t1000\n我们\twǒ men\t500\n");
        assert_eq!(
            records[0].units,
            vec![
                UnitTone {
                    len: 2,
                    tone: Some(3)
                },
                UnitTone {
                    len: 3,
                    tone: Some(3)
                },
            ]
        );
        // 显式轻声数字 5 不被覆盖
        let recs = parse_rime("---\nname: test\n...\n吗\tma5\t10\n你\tnǐ\t10\n");
        assert_eq!(
            recs[0].units,
            vec![UnitTone {
                len: 2,
                tone: Some(5)
            }]
        );
    }

    #[test]
    fn file_level_rule_is_idempotent() {
        let mut records = parse_rime("---\nname: test\n...\n我们\twǒ men\t1000\n");
        let before = records[0].units.clone();
        apply_file_level_tones(&mut records);
        assert_eq!(records[0].units, before);
    }

    /// 全部记录的 `Σ units.len == pinyin.len()`（构建端硬校验的解析侧对应）。
    #[test]
    fn parse_rime_units_sum_invariant() {
        let input = "---\nname: test\n...\n\
阿爸\tā bà\t716\n\
你好\tnǐ hǎo\t1000\n\
绿\tlǜ\t100\n\
西安\txī'ān\t100\n\
苹果\tpíng guǒ\t500\n";
        let records = parse_rime(input);
        assert_eq!(records.len(), 5);
        for r in &records {
            assert_eq!(
                r.units.iter().map(|u| u.len as usize).sum::<usize>(),
                r.pinyin.len(),
                "Σ units.len ≠ pinyin.len(): {} / {}",
                r.text,
                r.pinyin
            );
            assert!(r.units.iter().all(|u| u.len >= 1));
        }
    }

    #[test]
    fn test_parse_rime_u_umlaut() {
        let input = "---\nname: test\n...\n女人\tnǚ rén\t5000\n绿色\tlǜ sè\t3000\n";
        let records = parse_rime(input);
        assert_eq!(records[0].pinyin, "nvren");
        assert_eq!(records[1].pinyin, "lvse");
    }

    #[test]
    fn test_parse_rime_short_code() {
        let records = parse_rime("---\nname: test\n...\n啊啊\taaaa\n");
        assert_eq!(records[0].pinyin, "aaaa");
        assert_eq!(records[0].text, "啊啊");
    }

    #[test]
    fn test_parse_rime_no_freq() {
        let output = <RimeParser as FormatParser>::parse(
            "---\nname: test\n...\n你好\tnǐ hǎo\n".as_bytes(),
            500,
        )
        .unwrap();
        assert_eq!(output.records.len(), 1);
        assert_eq!(output.records[0].frequency, 500);
    }

    #[test]
    fn test_parse_rime_extended() {
        let records =
            parse_rime("---\nname: test\nversion: \"1\"\n...\n阿爸\tā bà\t716\n阿坝\tā bà\t680\n");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].text, "阿爸");
        assert_eq!(records[0].pinyin, "aba");
        assert_eq!(records[0].frequency, 716);
    }

    #[test]
    fn test_parse_rime_multi_tone_marks() {
        let records = parse_rime("中国\tzhōng guó\t4500\n你好\tnǐ hǎo\t9500\n");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].pinyin, "zhongguo");
        assert_eq!(records[1].pinyin, "nihao");
    }

    #[test]
    fn test_parse_rime_skip_metadata_header() {
        let records = parse_rime(
            "# Rime dictionary\n---\nname: test\nversion: \"LTS\"\n...\n啊\ta\t1000\n哎\tāi\t500\n",
        );
        assert_eq!(records.len(), 2);
    }

    #[test]
    fn test_parse_rime_corrections_format() {
        let records = parse_rime("---\nname: corrections\ncolumns:\n  - text\n  - code\n...\n纨绔子弟\tzhi kua zi di\t0\t纨(wan)绔(ku)子弟\n");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].pinyin, "zhikuazidi");
        assert_eq!(records[0].text, "纨绔子弟");
    }

    #[test]
    fn test_parse_rime_pure_english_skip() {
        let records = parse_rime("---\nname: en\n...\nHe\tHe\n");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].pinyin, "he");
    }
}
