//! 读音渲染（字节规范 §6）—— 纯函数，无 IO、无分配以外的状态。
//!
//! 规范位置：[`docs/specs/formats/lexical-store-v7.md`] §6.1（单码元）、§6.2（音节连接）、
//! §6.3（`reading_format` 模板）、§6.4（显示作用域由调用方保证：仅整词命中）。
//!
//! 本模块**只做渲染**：
//! - 输入是 `code`（`[a-z]`，可能含 `v`）与每个码元的 `(len, tone)`；
//! - 输出是带调/无调、紧凑/空格、主读音/列出备选的字符串；
//! - 不做"是否整词命中""是否降级"的判断——那些由调用方（DTO/ABI 层）决定。

/// 渲染选项（对应 `reading_format = {primary|alternates} × {compact|spaced} × {toned|toneless}`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingOptions {
    /// 是否在主读音后列出备选读音（`alternates`）。
    pub alternates: bool,
    /// 空格连接（`spaced`）而非紧凑连接（`compact`）。
    pub spaced: bool,
    /// 标注声调（`toned`）；`false` 为 `toneless` 降级模式。
    pub toned: bool,
}

impl Default for ReadingOptions {
    fn default() -> Self {
        Self {
            alternates: false,
            spaced: false,
            toned: true,
        }
    }
}

impl ReadingOptions {
    /// `primary + compact + toned`（规范默认）。
    pub const PRIMARY_COMPACT_TONED: Self = Self {
        alternates: false,
        spaced: false,
        toned: true,
    };
    /// `toneless + compact`（`TONES_SURFACE` 不一致时的降级形态）。
    pub const TONELESS_COMPACT: Self = Self {
        alternates: false,
        spaced: false,
        toned: false,
    };
}

/// 单个码元：规范化长度 + 调值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingUnit {
    /// 该码元的码字节数（`1..=15`，与产物 `units[k].len` 一致）。
    pub len: u8,
    /// `0` = 未知、`1..=4` = 一~四声、`5` = 轻声、`6/7` 按未知处理。
    pub tone: u8,
}

/// 渲染错误（输入与产物字段不自洽时返回，绝不 panic）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadingError {
    /// 码元长度之和 ≠ 码长度（对应校验硬规则 `Σ len == code_len`）。
    UnitLenMismatch { sum: usize, code_len: usize },
    /// `len = 0` 或 `len > 15`。
    UnitLenOutOfRange(u8),
    /// 备选读音的调值个数 ≠ 码元个数。
    AltLenMismatch { expected: usize, got: usize },
    /// 码含非 `[a-z]` 字节。
    CodeNotAsciiLower,
}

impl std::fmt::Display for ReadingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadingError::UnitLenMismatch { sum, code_len } => write!(
                f,
                "unit len sum {sum} != code_len {code_len}（字节规范 §3-5 硬校验）"
            ),
            ReadingError::UnitLenOutOfRange(len) => {
                write!(f, "unit len {len} out of range (must be 1..=15)")
            }
            ReadingError::AltLenMismatch { expected, got } => {
                write!(f, "alternate reading has {got} tones, expected {expected}")
            }
            ReadingError::CodeNotAsciiLower => write!(f, "code must be [a-z]"),
        }
    }
}

impl std::error::Error for ReadingError {}

/// 渲染主读音（`primary`）。
///
/// - `code`：`[a-z]`（可含 `v`）。
/// - `units`：每个码元的 `(len, tone)`；`Σ len` 必须等于 `code.len()`。
/// - `alts`：备选读音的**完整调序列**（每个长度 = `units.len()`）；仅当
///   `opts.alternates` 时使用。`toneless` 模式下备选若与主读音同形会被去重
///   （字节规范 §6.3 / 勘误 E-23），不会出现 `bo/bo`。
pub fn render(
    code: &str,
    units: &[ReadingUnit],
    alts: &[Vec<u8>],
    opts: ReadingOptions,
) -> Result<String, ReadingError> {
    if !code.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(ReadingError::CodeNotAsciiLower);
    }
    for u in units {
        if u.len == 0 || u.len > 15 {
            return Err(ReadingError::UnitLenOutOfRange(u.len));
        }
    }
    let sum: usize = units.iter().map(|u| u.len as usize).sum();
    if sum != code.len() {
        return Err(ReadingError::UnitLenMismatch {
            sum,
            code_len: code.len(),
        });
    }

    let slices = split_units(code, units);
    let primary = join_units(&slices, units, opts);

    if !opts.alternates || alts.is_empty() {
        return Ok(primary);
    }

    let mut parts = vec![primary];
    for alt in alts {
        if alt.len() != units.len() {
            return Err(ReadingError::AltLenMismatch {
                expected: units.len(),
                got: alt.len(),
            });
        }
        let alt_units: Vec<ReadingUnit> = units
            .iter()
            .zip(alt.iter())
            .map(|(u, &tone)| ReadingUnit { len: u.len, tone })
            .collect();
        let rendered = join_units(&slices, &alt_units, opts);
        // toneless 下 `bó`/`bò` 同形 ⇒ 去重（禁止 `bo/bo`）
        if !parts.contains(&rendered) {
            parts.push(rendered);
        }
    }
    Ok(parts.join("/"))
}

/// 按 `units[k].len` 切分 `code`（`[&str]`，零拷贝）。
fn split_units<'a>(code: &'a str, units: &[ReadingUnit]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(units.len());
    let mut off = 0usize;
    for u in units {
        let end = off + u.len as usize;
        out.push(&code[off..end]);
        off = end;
    }
    out
}

/// 单码元渲染（字节规范 §6.1）。
///
/// 步骤：① `tone ∉ 1..=4` 或 `toneless` ⇒ 不加调号；② 标调元音定位
/// （`a > o > e`，否则 `iu`/`ui` 标后一元音，否则 `i/u/v` 中最后一个）；
/// ③ 无元音码元 ⇒ 标在**最后一个 `n` 或 `m`** 上；④ `v → ü`。
/// 从码元字节（`len:4 | tone:3 | alt:1`，§2.4）构造渲染输入。
///
/// 忽略 `alt` 位（bit 7）；`tone` 取 3 bit（`0` = 未知、`1..=4` 一~四声、`5` = 轻声）。
pub fn units_from_bytes(bytes: &[u8]) -> Vec<ReadingUnit> {
    bytes
        .iter()
        .map(|b| ReadingUnit {
            len: b & 0x0F,
            tone: (b >> 4) & 0x07,
        })
        .collect()
}

/// 便捷入口：直接以码元字节渲染**主读音**（`primary + compact + toned`，§6.1）。
///
/// 备选读音不参与（显示形态由 `reading_format` 决定，见 §6.3 / §6.4）。
pub fn render_bytes(
    code: &str,
    unit_bytes: &[u8],
    opts: ReadingOptions,
) -> Result<String, ReadingError> {
    render(code, &units_from_bytes(unit_bytes), &[], opts)
}

pub fn render_unit(unit: &str, tone: u8, toned: bool) -> String {
    let marked = if toned && (1..=4).contains(&tone) {
        place_tone(unit, tone)
    } else {
        unit.to_string()
    };
    marked.replace('v', "ü")
}

/// 标调位置计算（不去 `v`，由 [`render_unit`] 统一替换）。
fn place_tone(unit: &str, tone: u8) -> String {
    let chars: Vec<char> = unit.chars().collect();
    if chars.is_empty() {
        return unit.to_string();
    }
    let idx = if let Some(i) = chars.iter().position(|&c| c == 'a') {
        i
    } else if let Some(i) = chars.iter().position(|&c| c == 'o') {
        i
    } else if let Some(i) = chars.iter().position(|&c| c == 'e') {
        i
    } else {
        let vowels: Vec<usize> = chars
            .iter()
            .enumerate()
            .filter(|(_, &c)| c == 'i' || c == 'u' || c == 'v')
            .map(|(i, _)| i)
            .collect();
        if vowels.is_empty() {
            // 无元音码元：标在最后一个 n / m 上（hng → hńg；hm → hḿ；ng → ńg）
            if let Some(i) = chars.iter().rposition(|&c| c == 'n' || c == 'm') {
                return render_nasal(&chars, i, tone);
            }
            return unit.to_string();
        }
        let has_iu_or_ui = unit.contains("iu") || unit.contains("ui");
        if has_iu_or_ui && vowels.len() >= 2 {
            vowels[vowels.len() - 1]
        } else {
            vowels[0]
        }
    };
    let marked = vowel_mark(chars[idx], tone);
    let mut out = String::with_capacity(unit.len() + 2);
    for (i, &c) in chars.iter().enumerate() {
        if i == idx {
            out.push_str(&marked);
        } else {
            out.push(c);
        }
    }
    out
}

/// 元音（含 `v` = ü）的四种调号；`v` 的带调形式为 `ǖǘǚǜ`。
fn vowel_mark(v: char, tone: u8) -> String {
    let table = match v {
        'a' => ['ā', 'á', 'ǎ', 'à'],
        'o' => ['ō', 'ó', 'ǒ', 'ò'],
        'e' => ['ē', 'é', 'ě', 'è'],
        'i' => ['ī', 'í', 'ǐ', 'ì'],
        'u' => ['ū', 'ú', 'ǔ', 'ù'],
        'v' => ['ǖ', 'ǘ', 'ǚ', 'ǜ'],
        _ => return v.to_string(),
    };
    table[(tone.clamp(1, 4) - 1) as usize].to_string()
}

/// 成音节鼻音的标调（字节规范 §6.1-4 的四调全表）。
///
/// `n̄`/`m̄`/`m̌`/`m̀` 无预组码点，MUST 以"基字母 + 组合附加符"输出，NFC 不会合成。
fn render_nasal(chars: &[char], idx: usize, tone: u8) -> String {
    let c = chars[idx];
    let marked: String = match (c, tone) {
        ('n', 1) => "n\u{0304}".to_string(),
        ('n', 2) => "ń".to_string(),
        ('n', 3) => "ň".to_string(),
        ('n', 4) => "ǹ".to_string(),
        ('m', 1) => "m\u{0304}".to_string(),
        ('m', 2) => "ḿ".to_string(),
        ('m', 3) => "m\u{030C}".to_string(),
        ('m', 4) => "m\u{0300}".to_string(),
        _ => c.to_string(),
    };
    let mut out = String::with_capacity(chars.len() + 2);
    for (i, &ch) in chars.iter().enumerate() {
        if i == idx {
            out.push_str(&marked);
        } else {
            out.push(ch);
        }
    }
    out
}

/// 多码元连接（字节规范 §6.2）。
///
/// - `compact`（默认）：词内无空格；**非首位码元以 `a/o/e` 开头时前置隔音符号 `'`**。
/// - `spaced`：全码元单空格分隔，**禁止**隔音符号。
fn join_units(slices: &[&str], units: &[ReadingUnit], opts: ReadingOptions) -> String {
    let rendered: Vec<String> = slices
        .iter()
        .zip(units.iter())
        .map(|(s, u)| render_unit(s, u.tone, opts.toned))
        .collect();

    if opts.spaced {
        return rendered.join(" ");
    }

    let mut out = String::new();
    for (i, (canonical, text)) in slices.iter().zip(rendered.iter()).enumerate() {
        if i > 0 && starts_with_aoe(canonical) {
            out.push('\'');
        }
        out.push_str(text);
    }
    out
}

/// 紧凑带调读音按音节加空格。`suíyuán` → `suí yuán`，`xī'ān` → `xī ān`。
///
/// 隔音符是硬边界。段内不再切出以 `a/o/e` 开头的音节（那种边界读音里会写成 `'`）。
pub fn space_compact_reading(compact: &str) -> String {
    if compact.is_empty() {
        return String::new();
    }
    let trie = compact_reading_trie();
    let mut parts = Vec::new();
    for piece in compact.split('\'') {
        if piece.is_empty() {
            continue;
        }
        let letters: String = piece.chars().filter_map(|c| base_letter(c)).collect();
        let syls = split_letters_keeping_reading_boundaries(&trie, &letters);
        if syls.is_empty() {
            parts.push(piece.to_string());
            continue;
        }
        parts.extend(slice_toned_by_syllables(piece, &syls));
    }
    if parts.is_empty() {
        compact.to_string()
    } else {
        parts.join(" ")
    }
}

fn compact_reading_trie() -> &'static crate::foundation::syllables::SyllableTrie {
    use std::sync::OnceLock;
    static TRIE: OnceLock<crate::foundation::syllables::SyllableTrie> = OnceLock::new();
    TRIE.get_or_init(crate::foundation::syllables::build_syllable_trie)
}

fn slice_toned_by_syllables(piece: &str, syls: &[String]) -> Vec<String> {
    let chars: Vec<char> = piece.chars().collect();
    let mut i = 0usize;
    let mut out: Vec<String> = Vec::with_capacity(syls.len());
    for syl in syls {
        let start = i;
        let mut got = 0usize;
        while i < chars.len() && got < syl.len() {
            if is_combining_mark(chars[i]) {
                i += 1;
                continue;
            }
            if base_letter(chars[i]).is_some() {
                got += 1;
            }
            i += 1;
            while i < chars.len() && is_combining_mark(chars[i]) {
                i += 1;
            }
        }
        if start < i {
            out.push(chars[start..i].iter().collect());
        }
    }
    if i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        if let Some(last) = out.last_mut() {
            last.push_str(&rest);
        } else {
            out.push(rest);
        }
    }
    if out.is_empty() {
        vec![piece.to_string()]
    } else {
        out
    }
}

/// 模糊候选的展示结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FuzzyReadingMark {
    /// 面板候选文案。单音节打错：`随(suí)时`；多音节打错：`随时(suí shí)`（v7）。
    Inline(String),
    /// 音节对齐了，每个音节都和键入一致。
    Exact,
    /// 字数和音节数对不齐，或键入串切不出完整音节。
    Unaligned,
}

/// 标出打错音节的正确带调拼音。
///
/// `text` 是词条汉字，`typed` 是本次键入的全拼，`compact` 是词条紧凑带调读音。
/// 去调后比较；`ü` 按 `v`。`zh`/`z` 这类长短不同的模糊对按音节对齐，不按字节对齐。
///
/// - **恰好 1 个**音节打错 → 字后嵌拼音：`随(suí)时`
/// - **≥2 个**音节打错 → 整词后空格分隔读音（对齐 v7）：`随时(suí shí)`
pub fn annotate_fuzzy_reading(text: &str, typed: &str, compact: &str) -> FuzzyReadingMark {
    let Some(typed_syls) = typed_syllables(typed) else {
        return FuzzyReadingMark::Unaligned;
    };
    let Some(toned) = toned_syllables(compact) else {
        return FuzzyReadingMark::Unaligned;
    };
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || chars.len() != typed_syls.len() || chars.len() != toned.len() {
        return FuzzyReadingMark::Unaligned;
    }
    let mistyped: Vec<usize> = (0..chars.len())
        .filter(|&i| syllable_base(&toned[i]) != typed_syls[i])
        .collect();
    if mistyped.is_empty() {
        return FuzzyReadingMark::Exact;
    }
    if mistyped.len() >= 2 {
        let spaced = space_compact_reading(compact);
        let mut out = String::with_capacity(text.len() + spaced.len() + 2);
        out.push_str(text);
        out.push('(');
        out.push_str(&spaced);
        out.push(')');
        return FuzzyReadingMark::Inline(out);
    }
    let mut out = String::new();
    for (i, ch) in chars.iter().enumerate() {
        out.push(*ch);
        if mistyped.contains(&i) {
            out.push('(');
            out.push_str(&toned[i]);
            out.push(')');
        }
    }
    FuzzyReadingMark::Inline(out)
}

fn typed_syllables(typed: &str) -> Option<Vec<String>> {
    if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'') {
        return None;
    }
    let syls = crate::foundation::syllables::split_syllables(compact_reading_trie(), typed);
    if syls.is_empty() {
        None
    } else {
        Some(syls)
    }
}

fn toned_syllables(compact: &str) -> Option<Vec<String>> {
    if compact.is_empty() {
        return None;
    }
    let trie = compact_reading_trie();
    let mut parts = Vec::new();
    for piece in compact.split('\'') {
        if piece.is_empty() {
            continue;
        }
        let letters: String = piece.chars().filter_map(base_letter).collect();
        if letters.is_empty() {
            return None;
        }
        // 紧凑读音只在 a/o/e 前留隔音符。同一段里若再切出以 a/o/e 开头的音节，
        // 就和读音矛盾（húnán 是 hu|nan，不是贪心最长的 hun|an）。
        let syls = split_letters_keeping_reading_boundaries(&trie, &letters);
        if syls.is_empty() {
            return None;
        }
        let sliced = slice_toned_by_syllables(piece, &syls);
        if sliced.len() != syls.len() {
            return None;
        }
        let covered: String = sliced
            .iter()
            .flat_map(|p| p.chars().filter_map(base_letter))
            .collect();
        if covered != letters {
            return None;
        }
        parts.extend(sliced);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn syllable_base(toned: &str) -> String {
    toned.chars().filter_map(base_letter).collect()
}

/// 在一段不含隔音符的字母流上切音节。
///
/// 贪心最长若会在段内切出以 `a/o/e` 开头的音节，则该切分要求段内有隔音符，
/// 与这段读音不符，改选不引入这种边界的切分（音节更少优先，再取更短的首音节）。
fn split_letters_keeping_reading_boundaries(
    trie: &crate::foundation::syllables::SyllableTrie,
    letters: &str,
) -> Vec<String> {
    let greedy = crate::foundation::syllables::split_syllables(trie, letters);
    if greedy.is_empty() || reading_boundary_ok(&greedy) {
        return greedy;
    }
    let bytes = letters.as_bytes();
    let mut path = Vec::new();
    let mut best: Option<Vec<String>> = None;
    let mut nodes = 0u32;
    search_reading_boundaries(trie, bytes, 0, &mut path, &mut best, &mut nodes);
    best.unwrap_or(greedy)
}

fn reading_boundary_ok(segs: &[String]) -> bool {
    segs.iter().skip(1).all(|syl| !starts_with_aoe(syl))
}

fn search_reading_boundaries(
    trie: &crate::foundation::syllables::SyllableTrie,
    bytes: &[u8],
    pos: usize,
    path: &mut Vec<String>,
    best: &mut Option<Vec<String>>,
    nodes: &mut u32,
) {
    if *nodes > 8192 {
        return;
    }
    if pos == bytes.len() {
        let better = match best {
            None => true,
            Some(prev) => {
                path.len() < prev.len()
                    || (path.len() == prev.len()
                        && path.first().map(|s| s.len()) < prev.first().map(|s| s.len()))
            }
        };
        if better {
            *best = Some(path.clone());
        }
        return;
    }
    *nodes += 1;
    let mut ends = trie.find_syllables(bytes, pos);
    ends.reverse();
    for end in ends {
        if end <= pos || end > bytes.len() {
            continue;
        }
        let Ok(syl) = std::str::from_utf8(&bytes[pos..end]) else {
            continue;
        };
        if pos > 0 && starts_with_aoe(syl) {
            continue;
        }
        path.push(syl.to_string());
        search_reading_boundaries(trie, bytes, end, path, best, nodes);
        path.pop();
    }
}

fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}')
}

fn base_letter(c: char) -> Option<char> {
    if is_combining_mark(c) || c == '\'' {
        return None;
    }
    Some(match c {
        'ā' | 'á' | 'ǎ' | 'à' => 'a',
        'ō' | 'ó' | 'ǒ' | 'ò' => 'o',
        'ē' | 'é' | 'ě' | 'è' => 'e',
        'ī' | 'í' | 'ǐ' | 'ì' => 'i',
        'ū' | 'ú' | 'ǔ' | 'ù' => 'u',
        'ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' => 'v',
        'ń' | 'ň' | 'ǹ' => 'n',
        'ḿ' => 'm',
        other if other.is_ascii_alphabetic() => other.to_ascii_lowercase(),
        _ => return None,
    })
}

/// 音节是否以 `a/o/e` 开头（判定用**规范化码元**，与是否标调无关）。
fn starts_with_aoe(unit: &str) -> bool {
    matches!(
        unit.as_bytes().first(),
        Some(b'a') | Some(b'o') | Some(b'e')
    )
}

#[cfg(test)]
mod tests {
    /// 码元字节 → 渲染输入：`len` 取低 4 位、`tone` 取 3 位，**忽略 alt 位**（§2.4）。
    #[test]
    fn units_from_bytes_decodes_len_tone_and_ignores_alt_bit() {
        // 0x32 = len 2, tone 3；0x42 = len 2, tone 4；0xA2 = len 2, tone 2 + alt 位
        let units = super::units_from_bytes(&[0x32, 0x42, 0xA2]);
        assert_eq!(units.len(), 3);
        assert_eq!((units[0].len, units[0].tone), (2, 3));
        assert_eq!((units[1].len, units[1].tone), (2, 4));
        assert_eq!((units[2].len, units[2].tone), (2, 2), "alt 位不得混入 tone");
    }

    /// `render_bytes`：直接以产物码元渲染主读音（§6.1 primary + compact + toned）。
    #[test]
    fn render_bytes_renders_primary_toned_reading() {
        assert_eq!(
            super::render_bytes("bo", &[0xA2], ReadingOptions::PRIMARY_COMPACT_TONED).unwrap(),
            "bó"
        );
        assert_eq!(
            super::render_bytes(
                "nihao",
                &[0x32, 0x33],
                ReadingOptions::PRIMARY_COMPACT_TONED
            )
            .unwrap(),
            "nǐhǎo"
        );
        // 无调模式降级
        assert_eq!(
            super::render_bytes("nihao", &[0x32, 0x33], ReadingOptions::TONELESS_COMPACT).unwrap(),
            "nihao"
        );
    }

    /// `render_bytes` 对不自洽的码元字节 MUST 报错（fail closed，绝不 panic）。
    #[test]
    fn render_bytes_fails_closed_on_length_mismatch() {
        // 0x11 = len 1, tone 1 ⇒ Σlen 1 ≠ code_len 2（硬校验）
        assert_eq!(
            super::render_bytes("bo", &[0x11], ReadingOptions::PRIMARY_COMPACT_TONED),
            Err(ReadingError::UnitLenMismatch {
                sum: 1,
                code_len: 2
            })
        );
        assert!(super::render_bytes("bo", &[], ReadingOptions::PRIMARY_COMPACT_TONED).is_err());
    }

    use super::*;

    fn u(len: u8, tone: u8) -> ReadingUnit {
        ReadingUnit { len, tone }
    }

    fn primary_compact(code: &str, units: &[ReadingUnit]) -> String {
        render(code, units, &[], ReadingOptions::PRIMARY_COMPACT_TONED).unwrap()
    }

    // ── 规范 §9 测试向量 ────────────────────────────────────────────────

    #[test]
    fn tv01_single_unit() {
        assert_eq!(primary_compact("dan", &[u(3, 4)]), "dàn");
    }

    #[test]
    fn tv02_boundary_disambiguates() {
        // 蛋糕做法：dan+gao+zuo+fa（4 码元，Σlen = 11）
        let units = [u(3, 4), u(3, 1), u(3, 4), u(2, 3)];
        assert_eq!(primary_compact("dangaozuofa", &units), "dàngāozuòfǎ");
    }

    #[test]
    fn tv03_xian_two_rows() {
        // 西安（xi+an，2 码元） vs 先（xian，1 码元）——同一 code，靠码元表区分
        assert_eq!(primary_compact("xian", &[u(2, 1), u(2, 1)]), "xī'ān");
        assert_eq!(primary_compact("xian", &[u(4, 1)]), "xiān");
    }

    #[test]
    fn tv08_umlaut() {
        assert_eq!(primary_compact("lv", &[u(2, 4)]), "lǜ");
    }

    #[test]
    fn tv09_syllabic_nasal() {
        assert_eq!(primary_compact("n", &[u(1, 2)]), "ń");
    }

    #[test]
    fn tv10_templates() {
        let units = [u(1, 1), u(3, 4), u(2, 3), u(3, 4), u(3, 4)];
        assert_eq!(
            render(
                "abeierdaishu",
                &units,
                &[],
                ReadingOptions::PRIMARY_COMPACT_TONED
            )
            .unwrap(),
            "ābèi'ěrdàishù"
        );
        assert_eq!(
            render(
                "abeierdaishu",
                &units,
                &[],
                ReadingOptions {
                    spaced: true,
                    ..ReadingOptions::PRIMARY_COMPACT_TONED
                }
            )
            .unwrap(),
            "ā bèi ěr dài shù"
        );
        assert_eq!(
            render(
                "abeierdaishu",
                &units,
                &[],
                ReadingOptions::TONELESS_COMPACT
            )
            .unwrap(),
            "abei'erdaishu"
        );
    }

    #[test]
    fn tv13_alternates_and_toneless_dedup() {
        let units = [u(2, 2)]; // 柏：主 bó
        let alts = vec![vec![4u8]]; // 备 bò
        let toned = ReadingOptions {
            alternates: true,
            ..ReadingOptions::PRIMARY_COMPACT_TONED
        };
        assert_eq!(render("bo", &units, &alts, toned).unwrap(), "bó/bò");

        let toneless = ReadingOptions {
            alternates: true,
            ..ReadingOptions::TONELESS_COMPACT
        };
        // toneless 下备选与主读音同形 ⇒ 去重，禁止 "bo/bo"
        assert_eq!(render("bo", &units, &alts, toneless).unwrap(), "bo");
    }

    // ── §6.1 单码元规则 ────────────────────────────────────────────────

    #[test]
    fn tone_mark_priority_a_o_e() {
        assert_eq!(render_unit("hao", 3, true), "hǎo");
        assert_eq!(render_unit("guo", 2, true), "guó");
        assert_eq!(render_unit("xie", 4, true), "xiè");
    }

    #[test]
    fn tone_mark_iu_ui_on_second_vowel() {
        assert_eq!(render_unit("liu", 4, true), "liù");
        assert_eq!(render_unit("gui", 4, true), "guì");
        assert_eq!(render_unit("jiu", 3, true), "jiǔ");
    }

    #[test]
    fn umlaut_and_jqx_u() {
        assert_eq!(render_unit("lv", 4, true), "lǜ");
        assert_eq!(render_unit("nv", 3, true), "nǚ");
        assert_eq!(render_unit("lve", 4, true), "lüè");
        // j/q/x/y 后的 u 在源数据中本就写作 u ⇒ 无需特例
        assert_eq!(render_unit("ju", 1, true), "jū");
        assert_eq!(render_unit("yu", 2, true), "yú");
    }

    #[test]
    fn nasal_full_table() {
        // n
        assert_eq!(render_unit("n", 1, true), "n\u{0304}");
        assert_eq!(render_unit("n", 2, true), "ń");
        assert_eq!(render_unit("n", 3, true), "ň");
        assert_eq!(render_unit("n", 4, true), "ǹ");
        // ng / hng：标在 n 上（禁止标在 g 上）
        assert_eq!(render_unit("ng", 2, true), "ńg");
        assert_eq!(render_unit("hng", 2, true), "hńg");
        assert_eq!(render_unit("hng", 4, true), "hǹg");
        // m / hm
        assert_eq!(render_unit("m", 2, true), "ḿ");
        assert_eq!(render_unit("m", 4, true), "m\u{0300}");
        assert_eq!(render_unit("hm", 2, true), "hḿ");
    }

    #[test]
    fn unknown_and_neutral_tones_have_no_mark() {
        assert_eq!(render_unit("lv", 0, true), "lü");
        assert_eq!(render_unit("ma", 5, true), "ma");
        assert_eq!(render_unit("hao", 7, true), "hao");
        assert_eq!(render_unit("hao", 3, false), "hao"); // toneless
    }

    // ── §6.2 连接规则 ─────────────────────────────────────────────────

    #[test]
    fn compact_inserts_apostrophe_before_aoe_only() {
        assert_eq!(primary_compact("piao", &[u(2, 2), u(2, 3)]), "pí'ǎo"); // 皮袄
        assert_eq!(primary_compact("xian", &[u(2, 1), u(2, 1)]), "xī'ān"); // 西安
                                                                           // 非 a/o/e 开头不加隔音符号
        assert_eq!(primary_compact("zhongguo", &[u(5, 1), u(3, 2)]), "zhōngguó");
    }

    #[test]
    fn space_compact_reading_splits_syllables() {
        assert_eq!(super::space_compact_reading("suíyuán"), "suí yuán");
        assert_eq!(super::space_compact_reading("zhōngguó"), "zhōng guó");
        assert_eq!(super::space_compact_reading("xī'ān"), "xī ān");
        assert_eq!(super::space_compact_reading("zéi"), "zéi");
        assert_eq!(super::space_compact_reading("nǚhái"), "nǚ hái");
        // 无隔音的 húnán 不是 hun|an（后者必须写成 hún'án）。
        assert_eq!(super::space_compact_reading("húnán"), "hú nán");
        assert_eq!(super::space_compact_reading("hūn'àn"), "hūn àn");
    }

    #[test]
    fn spaced_has_no_apostrophe() {
        let units = [u(2, 1), u(2, 1)];
        let spaced = ReadingOptions {
            spaced: true,
            ..ReadingOptions::PRIMARY_COMPACT_TONED
        };
        assert_eq!(render("xian", &units, &[], spaced).unwrap(), "xī ān");
    }

    #[test]
    fn toneless_keeps_apostrophe_in_compact() {
        let units = [u(2, 0), u(2, 0)];
        assert_eq!(
            render("xian", &units, &[], ReadingOptions::TONELESS_COMPACT).unwrap(),
            "xi'an"
        );
    }

    // ── 输入校验（不 panic）────────────────────────────────────────────

    #[test]
    fn rejects_inconsistent_inputs() {
        assert_eq!(
            render("xian", &[u(2, 1)], &[], ReadingOptions::default()),
            Err(ReadingError::UnitLenMismatch {
                sum: 2,
                code_len: 4
            })
        );
        assert_eq!(
            render("dan", &[u(0, 1)], &[], ReadingOptions::default()),
            Err(ReadingError::UnitLenOutOfRange(0))
        );
        assert_eq!(
            render(
                "dan",
                &[u(3, 1)],
                &[vec![1, 2]],
                ReadingOptions {
                    alternates: true,
                    ..ReadingOptions::PRIMARY_COMPACT_TONED
                }
            ),
            Err(ReadingError::AltLenMismatch {
                expected: 1,
                got: 2
            })
        );
        assert_eq!(
            render("dàn", &[u(3, 1)], &[], ReadingOptions::default()),
            Err(ReadingError::CodeNotAsciiLower)
        );
    }

    #[test]
    fn annotate_fuzzy_reading_marks_only_mistyped_chars() {
        // 单音节打错：字后嵌。
        assert_eq!(
            super::annotate_fuzzy_reading("随时", "shuishi", "suíshí"),
            super::FuzzyReadingMark::Inline("随(suí)时".into())
        );
        assert_eq!(
            super::annotate_fuzzy_reading("随时", "suisi", "suíshí"),
            super::FuzzyReadingMark::Inline("随时(shí)".into())
        );
        assert_eq!(
            super::annotate_fuzzy_reading("中国", "zongguo", "zhōngguó"),
            super::FuzzyReadingMark::Inline("中(zhōng)国".into())
        );
        assert_eq!(
            super::annotate_fuzzy_reading("女孩", "lvhai", "nǚhái"),
            super::FuzzyReadingMark::Inline("女(nǚ)孩".into())
        );
        // 多音节打错：整词 + 空格读音（v7）。
        assert_eq!(
            super::annotate_fuzzy_reading("随时", "shuisui", "suíshí"),
            super::FuzzyReadingMark::Inline("随时(suí shí)".into())
        );
    }

    #[test]
    fn annotate_fuzzy_hunan_uses_hu_nan_not_hun_an() {
        // funan 只能切成 fu+nan。húnán 没有隔音符，不能再切成 hun+an。
        // 只有声母 f/h 不同，南的 nan 与键入一致，不标。
        assert_eq!(
            super::annotate_fuzzy_reading("湖南", "funan", "húnán"),
            super::FuzzyReadingMark::Inline("湖(hú)南".into())
        );
        // 两音节都错：整词括号。
        assert_eq!(
            super::annotate_fuzzy_reading("昏暗", "funan", "hūn'àn"),
            super::FuzzyReadingMark::Inline("昏暗(hūn àn)".into())
        );
    }

    #[test]
    fn annotate_fuzzy_reading_skips_exact_and_unaligned() {
        assert_eq!(
            super::annotate_fuzzy_reading("女孩", "nvhai", "nǚhái"),
            super::FuzzyReadingMark::Exact
        );
        assert_eq!(
            super::annotate_fuzzy_reading("中", "zongguo", "zhōngguó"),
            super::FuzzyReadingMark::Unaligned
        );
        assert_eq!(
            super::annotate_fuzzy_reading("随时", "!!!", "suíshí"),
            super::FuzzyReadingMark::Unaligned
        );
    }
}
