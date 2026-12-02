//! 双拼键位归一 —— Stage A 将 2 键定长音节映成全拼流。
//!
//! 默认微软双拼（mspy）。其它键位由 [`ShuangpinScheme`] 选择。
//! 键位规则按公开双拼布局独立实现，不复制 GPL 编辑器源码。
//!
//! # 约定
//! - ü 一律以 ASCII `v` 表示（与 `kernel::foundation::syllables::SYLLABLES` 一致）
//! - 双拼音节恒为 2 键；`'`/空格视为分隔符忽略
//! - 相邻音节直接拼接，无分隔符（2 键定长 ⇒ 无歧义）

use kernel::protocol::mode::ShuangpinScheme;

/// 解码方向上下文集（Rime preedit_format 逐条移植）
const UO_AFTER: &str = "dtnlgkhjqxvuirzcs"; // Rime 原表含 y，此处修正见模块头
const UA_AFTER: &str = "gkhvuirzcs";
const UAI_AFTER: &str = "gkhvuirzcs";
const UI_AFTER: &str = "dtgkhvuirzcs";
const IN_AFTER: &str = "bpmnljqxy";
const JQXY: &str = "jqxy";
const JQX: &str = "jqx";
const NL: &str = "nl";
/// 可接 `iang` 的声母；`biang` 是后加音节，必须包含 `b`。
const IANG_INITIALS: &str = "jqxnlb";

fn contains(set: &str, ch: char) -> bool {
    set.contains(ch)
}

fn is_zero_lead(scheme: ShuangpinScheme, k1: char) -> bool {
    match scheme {
        ShuangpinScheme::Abc => k1 == 'o',
        ShuangpinScheme::Ziguang => k1 == 'o' || k1 == 'e',
        _ => matches!(k1, 'a' | 'o' | 'e'),
    }
}

fn initial_of(scheme: ShuangpinScheme, key: char) -> String {
    match scheme {
        ShuangpinScheme::Abc => match key {
            'a' => "zh".into(),
            'e' => "ch".into(),
            'v' => "sh".into(),
            other => other.to_string(),
        },
        ShuangpinScheme::Pyjj => match key {
            'v' => "zh".into(),
            'u' => "ch".into(),
            'i' => "sh".into(),
            other => other.to_string(),
        },
        ShuangpinScheme::Ziguang => match key {
            'u' => "zh".into(),
            'a' => "ch".into(),
            'i' => "sh".into(),
            other => other.to_string(),
        },
        // 微软 / 自然码 / 小鹤：zh=v ch=i sh=u
        _ => match key {
            'v' => "zh".into(),
            'i' => "ch".into(),
            'u' => "sh".into(),
            other => other.to_string(),
        },
    }
}

fn ve_or_ue(initial: char) -> &'static str {
    if contains(JQXY, initial) {
        "ue"
    } else {
        "ve"
    }
}

fn iong_or_ong(initial: char) -> &'static str {
    if contains(JQX, initial) {
        "iong"
    } else {
        "ong"
    }
}

fn iang_or_uang(initial: char) -> &'static str {
    if contains(IANG_INITIALS, initial) {
        "iang"
    } else {
        "uang"
    }
}

fn ia_or_ua(initial: char, ua_set: &str) -> &'static str {
    if contains(ua_set, initial) {
        "ua"
    } else {
        "ia"
    }
}

/// 韵母键 → 全拼韵母。`initial = '\0'` 表示零声母。
fn final_of(scheme: ShuangpinScheme, initial: char, key: char) -> Option<&'static str> {
    match scheme {
        ShuangpinScheme::Mspy => mspy_final_of(initial, key),
        ShuangpinScheme::Zrm => zrm_final_of(initial, key),
        ShuangpinScheme::Xiaohe => xiaohe_final_of(initial, key),
        ShuangpinScheme::Abc => abc_final_of(initial, key),
        ShuangpinScheme::Pyjj => pyjj_final_of(initial, key),
        ShuangpinScheme::Ziguang => ziguang_final_of(initial, key),
    }
}

/// 微软双拼韵母（与历史 `final_of` 一致，含 yo 修正）。
fn mspy_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'b' => "ou",
        'c' => "iao",
        'd' => {
            if IANG_INITIALS.contains(initial) {
                "iang"
            } else {
                "uang"
            }
        }
        'f' => "en",
        'g' => "eng",
        'h' => "ang",
        'j' => "an",
        'k' => "ao",
        'l' => "ai",
        'm' => "ian",
        'n' => {
            if IN_AFTER.contains(initial) {
                "in"
            } else {
                "n"
            }
        }
        'o' => {
            if initial == 'y' {
                // 修正：yo（哟）保持 o，不复刻 Rime y→uo 偏差
                "o"
            } else if UO_AFTER.contains(initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "un",
        'q' => "iu",
        'r' => {
            if initial == '\0' {
                "er"
            } else {
                "uan"
            }
        }
        's' => {
            if JQX.contains(initial) {
                "iong"
            } else {
                "ong"
            }
        }
        't' => {
            if JQXY.contains(initial) {
                "ue"
            } else {
                "ve"
            }
        }
        'v' => {
            if JQXY.contains(initial) {
                "u"
            } else if NL.contains(initial) {
                "v"
            } else if UI_AFTER.contains(initial) {
                "ui"
            } else {
                "ve"
            }
        }
        'w' => {
            if UA_AFTER.contains(initial) {
                "ua"
            } else {
                "ia"
            }
        }
        'x' => "ie",
        'y' => {
            if UAI_AFTER.contains(initial) {
                "uai"
            } else if JQXY.contains(initial) {
                // Rime 规则链：y→v（ü），随后 [jqxy]v→u（ju→jy→ju）
                "u"
            } else {
                "v"
            }
        }
        'z' => "ei",
        ';' => "ing",
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        _ => return None,
    })
}

fn zrm_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'b' => "ou",
        'c' => "iao",
        'd' => iang_or_uang(initial),
        'f' => "en",
        'g' => "eng",
        'h' => "ang",
        'j' => "an",
        'k' => "ao",
        'l' => "ai",
        'm' => "ian",
        'n' => {
            if contains(IN_AFTER, initial) || initial == '\0' {
                "in"
            } else {
                "n"
            }
        }
        'o' => {
            if contains(UO_AFTER, initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "un",
        'q' => "iu",
        'r' => {
            if initial == '\0' {
                "er"
            } else {
                "uan"
            }
        }
        's' => iong_or_ong(initial),
        't' => ve_or_ue(initial),
        'v' => {
            if contains(UI_AFTER, initial) {
                "ui"
            } else if contains(NL, initial) {
                "v"
            } else if contains(JQXY, initial) {
                "u"
            } else {
                "ve"
            }
        }
        'w' => ia_or_ua(initial, UA_AFTER),
        'x' => "ie",
        'y' => {
            if contains(UAI_AFTER, initial) {
                "uai"
            } else {
                "ing"
            }
        }
        'z' => "ei",
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        _ => return None,
    })
}

fn xiaohe_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'b' => "in",
        'c' => "ao",
        'd' => "ai",
        'f' => "en",
        'g' => "eng",
        'h' => "ang",
        'j' => "an",
        'k' => {
            if contains(UAI_AFTER, initial) {
                "uai"
            } else {
                "ing"
            }
        }
        'l' => iang_or_uang(initial),
        'm' => "ian",
        'n' => "iao",
        'o' => {
            if contains(UO_AFTER, initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "ie",
        'q' => "iu",
        'r' => {
            if initial == '\0' {
                "er"
            } else {
                "uan"
            }
        }
        's' => iong_or_ong(initial),
        't' => ve_or_ue(initial),
        'v' => {
            if contains(UI_AFTER, initial) {
                "ui"
            } else if contains(NL, initial) {
                "v"
            } else if contains(JQXY, initial) {
                "u"
            } else {
                "ve"
            }
        }
        'w' => "ei",
        'x' => ia_or_ua(initial, UA_AFTER),
        'y' => "un",
        'z' => "ou",
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        _ => return None,
    })
}

fn abc_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'q' => "ei",
        'w' => "ian",
        'r' => {
            if initial == '\0' {
                "er"
            } else if "dtnljqxm".contains(initial) {
                "iu"
            } else {
                "er"
            }
        }
        't' => {
            if contains(IANG_INITIALS, initial) {
                "iang"
            } else {
                "uang"
            }
        }
        'y' => "ing",
        'o' => {
            if "dtnlgkhaevrzcs".contains(initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "uan",
        's' => iong_or_ong(initial),
        'd' => {
            if "gkhaevrzcs".contains(initial) {
                "ua"
            } else {
                "ia"
            }
        }
        'f' => "en",
        'g' => "eng",
        'h' => "ang",
        'j' => "an",
        'k' => "ao",
        'l' => "ai",
        'z' => "iao",
        'x' => "ie",
        'c' => {
            if "gkhaev".contains(initial) {
                "uai"
            } else {
                "in"
            }
        }
        'b' => "ou",
        'n' => "un",
        'm' => {
            if contains(NL, initial) {
                "ve"
            } else if contains(JQXY, initial) {
                "ue"
            } else {
                "ui"
            }
        }
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        'v' => {
            if contains(JQXY, initial) {
                "u"
            } else if contains(NL, initial) {
                "v"
            } else {
                "v"
            }
        }
        _ => return None,
    })
}

fn pyjj_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'q' => {
            if initial == '\0' {
                "er"
            } else {
                "ing"
            }
        }
        'w' => "ei",
        'r' => "en",
        't' => "eng",
        'y' => iong_or_ong(initial),
        'o' => {
            if contains(UO_AFTER, initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "ou",
        's' => "ai",
        'd' => "ao",
        'f' => "an",
        'g' => "ang",
        'h' => iang_or_uang(initial),
        'j' => "ian",
        'k' => "iao",
        'l' => "in",
        'z' => "un",
        'x' => {
            if contains(UAI_AFTER, initial) {
                "uai"
            } else {
                ve_or_ue(initial)
            }
        }
        'c' => {
            if initial == '\0' {
                "uan"
            } else {
                "uan"
            }
        }
        'b' => ia_or_ua(initial, UA_AFTER),
        'n' => "iu",
        'm' => "ie",
        'v' => {
            if contains(UI_AFTER, initial) {
                "ui"
            } else if contains(NL, initial) {
                "v"
            } else if contains(JQXY, initial) {
                "u"
            } else {
                "v"
            }
        }
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        _ => return None,
    })
}

fn ziguang_final_of(initial: char, key: char) -> Option<&'static str> {
    Some(match key {
        'b' => "iao",
        'd' => "ie",
        'f' => "ian",
        'g' => iang_or_uang(initial),
        'h' => iong_or_ong(initial),
        'j' => {
            if initial == '\0' {
                "er"
            } else {
                "iu"
            }
        }
        'k' => "ei",
        'l' => "uan",
        ';' => "ing",
        'm' => "un",
        'n' => {
            if contains(JQXY, initial) {
                "ue"
            } else if contains(UI_AFTER, initial) {
                "ui"
            } else if contains(NL, initial) {
                "ve"
            } else {
                "ui"
            }
        }
        'o' => {
            if "dtnlgkhrzcsuai".contains(initial) {
                "uo"
            } else {
                "o"
            }
        }
        'p' => "ai",
        'q' => "ao",
        'r' => "an",
        's' => "ang",
        't' => "eng",
        'w' => "en",
        'x' => {
            // ua after g/k/h/zh(u)/ch(a)/sh(i)/r
            if "aghkiru".contains(initial) {
                "ua"
            } else {
                "ia"
            }
        }
        'y' => {
            // zh/ch/sh keys are u/a/i in 紫光
            if "aghkiu".contains(initial) {
                "uai"
            } else {
                "in"
            }
        }
        'z' => "ou",
        'v' => {
            if contains(JQXY, initial) {
                "u"
            } else {
                "v"
            }
        }
        'a' => "a",
        'e' => "e",
        'i' => "i",
        'u' => "u",
        _ => return None,
    })
}

/// 解码：双拼键序 → 全拼串（ü=v）。微软双拼。
pub fn normalize(input: &str) -> String {
    normalize_with(input, ShuangpinScheme::Mspy)
}

/// 按指定键位解码。
pub fn normalize_with(input: &str, scheme: ShuangpinScheme) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(chars.len() * 2);
    let mut i = 0;
    while i < chars.len() {
        let k1 = chars[i];
        if k1 == '\'' || k1 == ' ' {
            i += 1;
            continue;
        }
        if is_zero_lead(scheme, k1) && i + 1 < chars.len() {
            let k2 = chars[i + 1];
            out.push_str(final_of(scheme, '\0', k2).unwrap_or(&k2.to_string()));
            i += 2;
            continue;
        }
        let initial = initial_of(scheme, k1);
        if i + 1 < chars.len() {
            let k2 = chars[i + 1];
            out.push_str(&initial);
            out.push_str(final_of(scheme, k1, k2).unwrap_or(&k2.to_string()));
            i += 2;
        } else {
            out.push_str(&initial);
            i += 1;
        }
    }
    out
}

/// 零声母韵母 → 韵母键（编码方向）
fn zero_final_key(fin: &str) -> Option<char> {
    Some(match fin {
        "ai" => 'l',
        "an" => 'j',
        "ang" => 'h',
        "ao" => 'k',
        "ei" => 'z',
        "en" => 'f',
        "eng" => 'g',
        "er" => 'r',
        "ou" => 'b',
        _ => return None,
    })
}

/// 韵母 → 韵母键（编码方向，声母语境）
fn final_key(initial: char, fin: &str) -> Option<char> {
    Some(match fin {
        "uang" | "iang" => 'd',
        "iong" => 's',
        "ong" => 's',
        "ang" => 'h',
        "eng" => 'g',
        "ing" => ';',
        "ian" => 'm',
        "iao" => 'c',
        "uai" => 'y',
        "uan" => 'r',
        "ue" | "ve" => 't', // üe（SYLLABLES 两种拼写：jue/nve）
        "ui" => 'v',
        "un" => 'p',
        "uo" => 'o',
        "iu" => 'q',
        "ie" => 'x',
        "ia" | "ua" => 'w',
        "ai" => 'l',
        "ei" => 'z',
        "ao" => 'k',
        "ou" => 'b',
        "an" => 'j',
        "en" => 'f',
        "in" => 'n',
        "er" => 'r',
        "u" => {
            if JQXY.contains(initial) {
                'y' // j/q/x/y 后的 ü（ju→jy）
            } else {
                'u'
            }
        }
        "v" => 'y', // 独立 ü（nv/ny）
        "a" => 'a',
        "o" => 'o',
        "e" => 'e',
        "i" => 'i',
        _ => return None,
    })
}

/// 编码：全拼单音节 → 双拼 2 键。非本表音节（含声调、非法拼写）返回 `None`。
pub fn encode_syllable(syllable: &str) -> Option<String> {
    if syllable.is_empty() || !syllable.is_ascii() {
        return None;
    }
    let first = syllable.as_bytes()[0] as char;
    // 零声母
    if matches!(first, 'a' | 'o' | 'e') {
        return match syllable {
            // 单字母零声母双写（Rime: xform/^([ae])(.*)$/$1$1$2/）
            "a" | "e" => Some(format!("{syllable}{syllable}")),
            "o" => Some("oo".to_string()),
            _ => Some(format!("o{}", zero_final_key(syllable)?)),
        };
    }
    // 声母（zh/ch/sh 映射到 v/i/u）
    let (init_key, fin) = if let Some(rest) = syllable.strip_prefix("zh") {
        ("v", rest)
    } else if let Some(rest) = syllable.strip_prefix("ch") {
        ("i", rest)
    } else if let Some(rest) = syllable.strip_prefix("sh") {
        ("u", rest)
    } else {
        (&syllable[0..1], &syllable[1..])
    };
    if fin.is_empty() {
        return None;
    }
    let key = final_key(init_key.chars().next()?, fin)?;
    Some(format!("{init_key}{key}"))
}

const LAYOUT_KEYS: &[char] = &[
    'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r', 's',
    't', 'u', 'v', 'w', 'x', 'y', 'z', ';',
];

/// 全拼单音节 → 指定键位的 2 键。非 mspy 用解码表反查。
pub fn encode_syllable_with(syllable: &str, scheme: ShuangpinScheme) -> Option<String> {
    if scheme == ShuangpinScheme::Mspy {
        return encode_syllable(syllable);
    }
    for &k1 in LAYOUT_KEYS {
        for &k2 in LAYOUT_KEYS {
            let pair = format!("{k1}{k2}");
            if normalize_with(&pair, scheme) == syllable {
                return Some(pair);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::foundation::syllables::SYLLABLES;

    /// 汉语拼音规范包含叹词/特殊音节（如 hm, hng, m, n, ng, lo），这些音节在双拼各方案中无独立两键编码定义
    const NON_SHUANGPIN_SYLLABLES: &[&str] = &["hm", "hng", "m", "n", "ng", "lo"];

    /// 全音节表回环：encode → normalize 恒等（验证映射表自洽 + 覆盖全部合法音节）
    #[test]
    fn round_trip_over_full_syllable_table() {
        for syl in SYLLABLES {
            if NON_SHUANGPIN_SYLLABLES.contains(syl) {
                continue;
            }
            let encoded = encode_syllable(syl).unwrap_or_else(|| panic!("编码失败: {syl}"));
            assert_eq!(
                encoded.chars().count(),
                2,
                "编码应为 2 键: {syl} -> {encoded}"
            );
            let decoded = normalize(&encoded);
            assert_eq!(decoded, *syl, "回环失败: {syl} -> {encoded} -> {decoded}");
        }
    }

    /// 已知词向（人工核对 Rime mspy schema）
    #[test]
    fn known_word_vectors() {
        assert_eq!(normalize("nihk"), "nihao"); // 你好
        assert_eq!(normalize("vswf"), "zhongwen"); // 中文
        assert_eq!(normalize("uohk"), "shuohao"); // 说好
        assert_eq!(normalize("xx"), "xie"); // 谢
        assert_eq!(normalize("jt"), "jue"); // 决
        assert_eq!(normalize("nt"), "nve"); // 虐
        assert_eq!(normalize("yy"), "yu"); // 鱼
        assert_eq!(normalize("yo"), "yo"); // 哟（有意修正）
        assert_eq!(normalize("vi"), "zhi"); // 之
        assert_eq!(normalize("ii"), "chi"); // 吃
        assert_eq!(normalize("uu"), "shu"); // 书
        assert_eq!(normalize("oo"), "o"); // 哦
        assert_eq!(normalize("ol"), "ai"); // 爱
        assert_eq!(normalize("or"), "er"); // 儿
        assert_eq!(normalize("nv"), "nv"); // 女
        assert_eq!(normalize("ly"), "lv"); // 绿
    }

    /// 分隔符与残键处理
    #[test]
    fn separators_and_dangling_tail() {
        assert_eq!(normalize("ni'hk"), "nihao");
        assert_eq!(normalize("ni hk"), "nihao");
        assert_eq!(normalize("n"), "n"); // 残键透传（前缀匹配用）
        assert_eq!(normalize("d"), "d");
        assert_eq!(normalize("' '"), ""); // 纯分隔符 → 空串
    }

    /// 编码方向已知词向
    #[test]
    fn encode_known_vectors() {
        assert_eq!(encode_syllable("ni").as_deref(), Some("ni"));
        assert_eq!(encode_syllable("hao").as_deref(), Some("hk"));
        assert_eq!(encode_syllable("zhong").as_deref(), Some("vs"));
        assert_eq!(encode_syllable("wen").as_deref(), Some("wf"));
        assert_eq!(encode_syllable("ju").as_deref(), Some("jy"));
        assert_eq!(encode_syllable("xue").as_deref(), Some("xt"));
        assert_eq!(encode_syllable("er").as_deref(), Some("or"));
        assert_eq!(encode_syllable("ying").as_deref(), Some("y;"));
        assert_eq!(encode_syllable("tone1"), None); // 非音节 → None
    }

    #[test]
    fn known_vectors_other_layouts() {
        assert_eq!(normalize_with("nihc", ShuangpinScheme::Xiaohe), "nihao");
        assert_eq!(normalize_with("nihk", ShuangpinScheme::Zrm), "nihao");
        assert_eq!(normalize_with("nihk", ShuangpinScheme::Abc), "nihao");
        assert_eq!(normalize_with("nihd", ShuangpinScheme::Pyjj), "nihao");
        assert_eq!(normalize_with("nihq", ShuangpinScheme::Ziguang), "nihao");
    }

    /// `biang` 是后加的合法音节；所有键位必须能编码并回环。
    #[test]
    fn biang_round_trips_every_layout() {
        assert_eq!(encode_syllable("biang").as_deref(), Some("bd"));
        assert_eq!(normalize("bd"), "biang");
        for scheme in [
            ShuangpinScheme::Mspy,
            ShuangpinScheme::Zrm,
            ShuangpinScheme::Abc,
            ShuangpinScheme::Ziguang,
            ShuangpinScheme::Pyjj,
            ShuangpinScheme::Xiaohe,
        ] {
            let encoded = encode_syllable_with("biang", scheme)
                .unwrap_or_else(|| panic!("{scheme:?} 缺少 biang 编码"));
            assert_eq!(
                normalize_with(&encoded, scheme),
                "biang",
                "{scheme:?} 的 biang 回环失败: {encoded}"
            );
        }
    }

    #[test]
    fn round_trip_every_layout() {
        let mut missing: Vec<String> = Vec::new();
        for scheme in [
            ShuangpinScheme::Mspy,
            ShuangpinScheme::Zrm,
            ShuangpinScheme::Abc,
            ShuangpinScheme::Ziguang,
            ShuangpinScheme::Pyjj,
            ShuangpinScheme::Xiaohe,
        ] {
            for syl in SYLLABLES {
                if NON_SHUANGPIN_SYLLABLES.contains(syl) {
                    continue;
                }
                match encode_syllable_with(syl, scheme) {
                    None => missing.push(format!("{scheme:?}:{syl}")),
                    Some(encoded) => {
                        if encoded.chars().count() != 2 {
                            missing.push(format!("{scheme:?}:{syl}->{encoded} len"));
                        }
                        let decoded = normalize_with(&encoded, scheme);
                        if decoded != *syl {
                            missing.push(format!("{scheme:?}:{syl}->{encoded}->{decoded}"));
                        }
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "layout round-trip gaps ({}): {}",
            missing.len(),
            missing.join(", ")
        );
    }
}
