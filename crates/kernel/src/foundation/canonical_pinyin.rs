//! Canonical Pinyin 规范化解析器
//!
//! 用途分流（必须遵守）：
//! - **词典键 / 哈希键**：[`CanonicalPinyin`] / [`normalize_pinyin`]
//!   —— 去掉撇号与空格，只保留 `[a-z]+`；**硬边界信息会丢失**。
//! - **组成 / Lattice 切分**：[`parse_raw_text`]
//!   —— 保留 phonetic，并用 `hard_boundaries` 记录 `'` 硬边界（如 `xi'an` → 边界在 2）。
//!
//! 规范化流水线（顺序不可变）：
//! 1. **预组合 ü 系 → v**（必须在 NFD 之前，否则 ü 会变成 u + ◌̈，再过滤变成 u）
//! 2. Unicode NFD 分解
//! 3. **u/U + combining diaeresis (U+0308) → v**
//! 4. 统一小写
//! 5. 只保留 ASCII `[a-z]`（空格、撇号、声调数字及其它非字母一律丢弃）
//! 6. [`CanonicalPinyin::new`] 断言结果为非空 `[a-z]+`
//!
//! 本模块**不会重排字母**；`normalize_pinyin("mianb") == "mianb"`。

use unicode_normalization::UnicodeNormalization;

/// 规范化后的拼音（纯小写字母 `[a-z]+`），适合做词典键。
///
/// 组成态 / 切分请用 [`parse_raw_text`]，不要只用本类型，否则 `xi'an` 的硬边界会丢。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalPinyin(String);

impl CanonicalPinyin {
    /// 从原始拼音字符串创建规范化拼音键。
    ///
    /// # Errors
    /// 规范化后为空（例如输入全是非拼音字符）时返回 `Err`。
    pub fn new(raw: &str) -> Result<Self, String> {
        let result = normalize_pinyin(raw);
        if result.is_empty() || !result.chars().all(|c| c.is_ascii_lowercase()) {
            return Err(format!(
                "Invalid pinyin '{raw}': canonical form '{result}' is not [a-z]+"
            ));
        }
        Ok(Self(result))
    }

    /// 规范化后的字节切片
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// 规范化后的字符串
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 字节长度
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空（`CanonicalPinyin::new` 成功时恒为 false）
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Display for CanonicalPinyin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::ops::Deref for CanonicalPinyin {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// 规范化拼音核心函数（词典键语义：丢撇号 / 空格 / 调号）。
///
/// 管道顺序见模块文档；**不重排字母**。
/// Lexical surface_code canon. Must stay byte-identical to
/// `auri_protocol::identity::canonicalize_surface_code` (parity test in crate root).
pub fn normalize_pinyin(raw: &str) -> String {
    // Step 1: 预组合 ü/Ü/带调 ü → v（必须在 NFD 之前）
    let preprocessed: String = raw
        .chars()
        .map(|c| match c {
            'ü' | 'Ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' | 'Ǖ' | 'Ǘ' | 'Ǚ' | 'Ǜ' => 'v',
            _ => c,
        })
        .collect();

    // Step 2: NFD —— 例如 "ü" → 'u' + U+0308；"ǐ" → 'i' + 声调 combining
    let nfd: String = preprocessed.nfd().collect();

    // Step 3: u/U + combining diaeresis → v；其它 combining 留给后续过滤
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

    // Step 4: 小写
    result.make_ascii_lowercase();
    if result.chars().any(|c| !c.is_ascii() && c.is_alphabetic()) {
        result = result.to_lowercase();
    }

    // Step 5: 只保留 [a-z]
    result.retain(|c| c.is_ascii_lowercase());

    result
}

/// 便捷函数：规范化失败返回 `None`
pub fn try_normalize(raw: &str) -> Option<CanonicalPinyin> {
    CanonicalPinyin::new(raw).ok()
}

/// Spec §3.1.1 / CASE-BOUND-001: 用户可见 RawText + 语音元数据。
///
/// `'` 是硬边界语法，不是 Lattice 语音字符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRaw {
    /// 仅语音字符（不含 `'`）。
    pub phonetic: String,
    /// 硬边界在 phonetic 中的排他下标（如 `xi'an` → `[2]`）。
    pub hard_boundaries: Vec<usize>,
    /// 每个 phonetic 下标对应到 `raw_text` 中该字符起始字节偏移（拼音键按 ASCII 假定）。
    pub phonetic_to_raw_byte: Vec<usize>,
}

/// 解析 RawText → phonetic + 硬边界（组成 / Lattice 用）。
///
/// 与 [`normalize_pinyin`] 不同：本函数**保留**硬边界元数据，供切分使用。
pub fn parse_raw_text(raw_text: &str) -> ParsedRaw {
    let mut phonetic = String::new();
    let mut hard_boundaries = Vec::new();
    let mut phonetic_to_raw_byte = Vec::new();
    let bytes = raw_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' => {
                let at = phonetic.len();
                if at > 0 && hard_boundaries.last().copied() != Some(at) {
                    hard_boundaries.push(at);
                }
                i += 1;
            }
            b' ' | b'0'..=b'9' => i += 1,
            b'A'..=b'Z' => {
                phonetic_to_raw_byte.push(i);
                phonetic.push((b + 32) as char);
                i += 1;
            }
            b'a'..=b'z' => {
                phonetic_to_raw_byte.push(i);
                phonetic.push(b as char);
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    ParsedRaw {
        phonetic,
        hard_boundaries,
        phonetic_to_raw_byte,
    }
}

/// 单个音节：规范化长度 + 声调证据（码元表的构建输入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitTone {
    /// 该音节在**规范化空间**（`[a-z]`，`ü→v`）中的字节数。
    ///
    /// 用 `u16` 以避免超长拉丁串溢出；产物层 `len` 只有 4 bit（≤15），
    /// 超过 15 的码元由构建端按字节规范 §7「可表示性」切分或丢弃。
    pub len: u16,
    /// `Some(1..=4)` = 显式调号（或调号数字）；`Some(5)` = 显式轻声（数字 `5`）；
    /// `None` = 该音节未标记（是否记为轻声或 unknown 由**文件级**规则决定）。
    pub tone: Option<u8>,
}

/// 音节级解析结果——`Σ units[i].len == phonetic.len()` 恒成立。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUnits {
    /// 与 [`normalize_pinyin`] 完全一致的规范化串。
    pub phonetic: String,
    /// 音节序列（按空白 / 撇号双分隔；边界在**规范化前**的原始串上界定）。
    pub units: Vec<UnitTone>,
    /// 硬边界在 `phonetic` 中的排他下标（与 [`parse_raw_text`] 同语义）。
    pub hard_boundaries: Vec<usize>,
    /// 该串是否出现过任何调号证据（调号字符或调号数字）——文件级"带调文件"判定的输入。
    pub has_tone_marks: bool,
}

/// 解析原始拼音 → 音节序列（规范化长度 + 声调）。
///
/// 与 [`normalize_pinyin`] / [`parse_raw_text`] 的关系：
/// - `phonetic` 与 `normalize_pinyin(raw)` **逐字节相同**；
/// - 音节边界按空白与撇号（`'`）双分隔，与字节规范 §7「码元切分」一致；
/// - 支持两种调号约定：预组合/组合调号字符（`nǐ`、`lǜ`）与紧跟音节的调号数字（`ni3`、`ma5`）；
/// - **不做**"未标记 ⇒ 轻声/unknown"的判定（那是构建端的文件级规则）。
///
/// 与 [`parse_raw_text`] 的差异（有意为之）：本函数**先做 NFD**再解析，
/// 因此预组合带调字符（`Xī'ān` 的 `ī`）会保留基字母；`parse_raw_text` 逐字节跳过非 ASCII，
/// 对带调输入会连带丢掉基字母（`Xī'ān` → `xan`）。键语义以 [`normalize_pinyin`] 为准，本函数与其一致。
pub fn parse_units(raw_text: &str) -> ParsedUnits {
    use unicode_normalization::UnicodeNormalization;

    // NFD：把预组合带调字符拆成 基字母 + 组合符，后续统一处理。
    let nfd: String = raw_text.nfd().collect();

    let mut phonetic = String::with_capacity(nfd.len());
    let mut units: Vec<UnitTone> = Vec::new();
    let mut hard_boundaries: Vec<usize> = Vec::new();
    let mut has_tone_marks = false;

    let mut cur_len: u16 = 0;
    let mut cur_tone: Option<u8> = None;

    let flush = |phonetic: &mut String,
                 units: &mut Vec<UnitTone>,
                 cur_len: &mut u16,
                 cur_tone: &mut Option<u8>| {
        if *cur_len > 0 {
            units.push(UnitTone {
                len: *cur_len,
                tone: *cur_tone,
            });
            *cur_len = 0;
            *cur_tone = None;
        }
        let _ = phonetic;
    };

    for ch in nfd.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' => {
                phonetic.push(ch.to_ascii_lowercase());
                cur_len += 1;
            }
            '\u{0308}' => {
                // u + 分音符 → v（长度不变，只改字符）
                if phonetic.ends_with('u') {
                    phonetic.pop();
                    phonetic.push('v');
                }
            }
            '\u{0304}' => {
                cur_tone = Some(1);
                has_tone_marks = true;
            }
            '\u{0301}' => {
                cur_tone = Some(2);
                has_tone_marks = true;
            }
            '\u{030C}' => {
                cur_tone = Some(3);
                has_tone_marks = true;
            }
            '\u{0300}' => {
                cur_tone = Some(4);
                has_tone_marks = true;
            }
            '1'..='5' => {
                // 调号数字：仅当跟随在音节字母之后才视为声调（"2B" 这类前导数字不算），
                // 且**该数字同时是音节边界**（`ni3hao3` → `ni` + `hao`）。
                if cur_len > 0 {
                    cur_tone = Some(ch as u8 - b'0');
                    has_tone_marks = true;
                    flush(&mut phonetic, &mut units, &mut cur_len, &mut cur_tone);
                }
            }
            '\'' => {
                flush(&mut phonetic, &mut units, &mut cur_len, &mut cur_tone);
                let at = phonetic.len();
                if at > 0 && hard_boundaries.last().copied() != Some(at) {
                    hard_boundaries.push(at);
                }
            }
            _ => {
                // 空白 / 数字 / 其它字符：音节分隔
                flush(&mut phonetic, &mut units, &mut cur_len, &mut cur_tone);
            }
        }
    }
    flush(&mut phonetic, &mut units, &mut cur_len, &mut cur_tone);

    debug_assert_eq!(
        units.iter().map(|u| u.len as usize).sum::<usize>(),
        phonetic.len(),
        "units 长度之和必须等于规范化串长度"
    );

    ParsedUnits {
        phonetic,
        units,
        hard_boundaries,
        has_tone_marks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_lowercase() {
        assert_eq!(normalize_pinyin("NiHao"), "nihao");
        assert_eq!(normalize_pinyin("HELLO"), "hello");
    }

    #[test]
    fn test_remove_spaces() {
        assert_eq!(normalize_pinyin("ni hao"), "nihao");
        assert_eq!(normalize_pinyin("xi an"), "xian");
    }

    #[test]
    fn test_remove_apostrophe() {
        assert_eq!(normalize_pinyin("xi'an"), "xian");
    }

    #[test]
    fn mianb_stable_no_reorder() {
        assert_eq!(normalize_pinyin("mianb"), "mianb");
        assert_eq!(normalize_pinyin("MianB"), "mianb");
        assert_eq!(CanonicalPinyin::new("mianb").unwrap().as_str(), "mianb");
    }

    #[test]
    fn apostrophe_stripped_in_canonical_only() {
        assert_eq!(normalize_pinyin("xi'an"), "xian");
        let p = parse_raw_text("xi'an");
        assert_eq!(p.phonetic, "xian");
        assert_eq!(p.hard_boundaries, vec![2]);
    }

    #[test]
    fn case_bound_001_parsed_raw_xi_an() {
        let p = parse_raw_text("xi'an");
        assert_eq!(p.phonetic, "xian");
        assert_eq!(p.hard_boundaries, vec![2]);
        assert_eq!(p.phonetic_to_raw_byte.len(), 4);
        assert_eq!(&p.phonetic[..2], "xi");
        assert_eq!(&p.phonetic[2..], "an");
    }

    #[test]
    fn parsed_raw_without_boundary() {
        let p = parse_raw_text("nihao");
        assert_eq!(p.phonetic, "nihao");
        assert!(p.hard_boundaries.is_empty());
    }

    #[test]
    fn test_u_umlaut_to_v_nfd() {
        assert_eq!(normalize_pinyin("nü"), "nv");
        assert_eq!(normalize_pinyin("lü"), "lv");
        assert_eq!(normalize_pinyin("nǚ"), "nv");
        assert_eq!(normalize_pinyin("nǜ"), "nv");
    }

    #[test]
    fn test_u_umlaut_to_v_decomposed() {
        let decomposed = "nu\u{0308}";
        assert_eq!(normalize_pinyin(decomposed), "nv");
    }

    #[test]
    fn test_u_umlaut_nfd_ordering() {
        assert_eq!(normalize_pinyin("nǚ"), "nv");
        assert_eq!(normalize_pinyin("lǜ"), "lv");
        assert_eq!(normalize_pinyin("nü"), "nv");
        assert_eq!(normalize_pinyin("lüè"), "lve");
        assert_eq!(normalize_pinyin("lu\u{0308}e\u{0300}"), "lve");
        assert_eq!(normalize_pinyin("NǙ"), "nv");
        assert_eq!(normalize_pinyin("LǛ"), "lv");
    }

    #[test]
    fn test_remove_tones() {
        assert_eq!(normalize_pinyin("nǐ"), "ni");
        assert_eq!(normalize_pinyin("hǎo"), "hao");
        assert_eq!(normalize_pinyin("shàng"), "shang");
        assert_eq!(normalize_pinyin("nǚ"), "nv");
        assert_eq!(normalize_pinyin("lǜè"), "lve");
    }

    #[test]
    fn test_full_pipeline() {
        assert_eq!(normalize_pinyin("Nǐ Hǎo"), "nihao");
        assert_eq!(normalize_pinyin("Xī'ān"), "xian");
        assert_eq!(normalize_pinyin("lǜ sè"), "lvse");
        assert_eq!(normalize_pinyin("nǚ ér"), "nver");
    }

    #[test]
    fn test_reject_non_alpha() {
        assert!(CanonicalPinyin::new("你好").is_err());
        assert!(CanonicalPinyin::new("").is_err());
    }

    #[test]
    fn test_digits_filtered() {
        assert_eq!(CanonicalPinyin::new("ni3").unwrap().as_str(), "ni");
        assert_eq!(CanonicalPinyin::new("hello123").unwrap().as_str(), "hello");
    }

    #[test]
    fn test_tone_numbers() {
        assert_eq!(normalize_pinyin("ni3"), "ni");
        assert_eq!(normalize_pinyin("hao3"), "hao");
    }

    #[test]
    fn test_canonical_ordering() {
        let a = CanonicalPinyin::new("shanghai").unwrap();
        let b = CanonicalPinyin::new("shang").unwrap();
        assert!(a > b);
        assert!(b < a);
    }

    // ── parse_units（码元表的构建输入，字节规范 §7）────────────────

    fn ut(len: u16, tone: Option<u8>) -> UnitTone {
        UnitTone { len, tone }
    }

    #[test]
    fn parse_units_with_tone_marks() {
        let p = parse_units("nǐ hǎo");
        assert_eq!(p.phonetic, "nihao");
        assert_eq!(p.units, vec![ut(2, Some(3)), ut(3, Some(3))]);
        assert!(p.has_tone_marks);
    }

    #[test]
    fn parse_units_apostrophe_is_boundary() {
        let p = parse_units("xī'ān");
        assert_eq!(p.phonetic, "xian");
        assert_eq!(p.units, vec![ut(2, Some(1)), ut(2, Some(1))]);
        assert_eq!(p.hard_boundaries, vec![2]);
    }

    #[test]
    fn parse_units_umlaut_counts_one_byte() {
        let p = parse_units("lǜ");
        assert_eq!(p.phonetic, "lv");
        assert_eq!(p.units, vec![ut(2, Some(4))]);

        let q = parse_units("nǚ ér");
        assert_eq!(q.phonetic, "nver");
        assert_eq!(q.units, vec![ut(2, Some(3)), ut(2, Some(2))]);
    }

    #[test]
    fn parse_units_numeric_tones_terminate_syllable() {
        let p = parse_units("ni3hao3");
        assert_eq!(p.phonetic, "nihao");
        assert_eq!(p.units, vec![ut(2, Some(3)), ut(3, Some(3))]);

        let q = parse_units("ma5");
        assert_eq!(q.phonetic, "ma");
        assert_eq!(q.units, vec![ut(2, Some(5))]);
    }

    #[test]
    fn parse_units_leading_digit_is_not_a_tone() {
        let p = parse_units("2B");
        assert_eq!(p.phonetic, "b");
        assert_eq!(p.units, vec![ut(1, None)]);
        assert!(!p.has_tone_marks);
    }

    #[test]
    fn parse_units_unmarked_has_no_tone_evidence() {
        let p = parse_units("ni hao");
        assert_eq!(p.units, vec![ut(2, None), ut(3, None)]);
        assert!(!p.has_tone_marks);
    }

    #[test]
    fn parse_units_latin_runs() {
        let p = parse_units("Apple Pencil Pro");
        assert_eq!(p.phonetic, "applepencilpro");
        assert_eq!(p.units, vec![ut(5, None), ut(6, None), ut(3, None)]);
        assert!(!p.has_tone_marks);
    }

    #[test]
    fn parse_units_syllabic_nasal() {
        let p = parse_units("ń qù ba");
        assert_eq!(p.phonetic, "nquba");
        assert_eq!(p.units, vec![ut(1, Some(2)), ut(2, Some(4)), ut(2, None)]);
    }

    #[test]
    fn parse_units_empty_and_separator_only() {
        assert!(parse_units("").units.is_empty());
        assert!(parse_units("   ").units.is_empty());
        assert!(parse_units("''").units.is_empty());
        assert_eq!(parse_units("  ni   hao  ").units.len(), 2);
    }

    /// 不变量：`phonetic` 与 `normalize_pinyin` 逐字节一致，且 `Σ units.len == phonetic.len()`。
    #[test]
    fn parse_units_matches_normalize_and_sums() {
        let samples = [
            "nǐ hǎo",
            "Xī'ān",
            "lǜ sè",
            "nǚ ér",
            "ni3hao3",
            "ma5",
            "Apple Pencil Pro",
            "ń qù ba",
            "háo'shēng",
            "Nǐ Hǎo",
            "2B",
            "𫚪 yà kē",
            "wǒ men",
            "",
        ];
        for s in samples {
            let p = parse_units(s);
            assert_eq!(p.phonetic, normalize_pinyin(s), "phonetic 不一致: {s:?}");
            assert_eq!(
                p.units.iter().map(|u| u.len as usize).sum::<usize>(),
                p.phonetic.len(),
                "Σ units.len ≠ phonetic.len(): {s:?}"
            );
            assert!(p.units.iter().all(|u| u.len >= 1), "存在空码元: {s:?}");
            // 与 parse_raw_text 的硬边界语义一致（仅对无调样本成立：parse_raw_text 会丢带调字符的基字母）
            if !p.has_tone_marks {
                assert_eq!(p.hard_boundaries, parse_raw_text(s).hard_boundaries);
            }
        }
    }
}
