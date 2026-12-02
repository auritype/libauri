//! 模糊音（Fuzzy Pinyin）—— 音节级扩展（Lattice 模糊边）
//!
//! # 设计（取代旧的整串字符串替换）
//!
//! 旧实现 `fuzzy_expand` 在预处理层对整串做子串替换，存在三重缺陷：
//! 1. 不尊重音节边界 → 生成非法拼音（`zhang`→`zhangg`、`lan`→`lal`/`rar`）；
//! 2. 整串展开 → $2^N$ 组合爆炸，靠 `MAX_FUZZY_VARIANTS` 任意截断丢真；
//! 3. 精确 / 模糊等权，无法表达「精确优先」。
//!
//! 新实现 `FuzzyMatcher` 在构建时对**每个合法音节**（`SYLLABLES`）做
//! **声母 / 韵母分解**：声母级模糊对只作用于声母、韵母级模糊对只作用于韵母，
//! 生成有界的**音节级**变体表（首项精确，其余为模糊）。每个变体都经
//! `SYLLABLES` 校验，杜绝垃圾串；每音节变体数 = O(|pairs|)，有界。
//!
//! 单音节模糊边按变体精确查字。多音节词不靠单字进束再拼接：
//! Lattice 对完整跨度直接查模糊音节键的精确词条（见 `lattice.rs`）。
//! 信道代价由 `PhoneticCostMatrix`（Soft/Hard / per-pair / `max_obs_nll`）计税，
//! Exact 路径 NLL=0；不再把扁平 `δ_fuzzy` 掺进 raw。

use std::collections::HashMap;

use crate::foundation::syllables::SYLLABLES;

/// 模糊音对：两个发音易混的声母/韵母
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuzzyPair {
    pub a: &'static str,
    pub b: &'static str,
}

/// 标准模糊音配置
///
/// 默认开启常用声母/韵母模糊对；前端可经配置裁剪。
pub const DEFAULT_FUZZY_PAIRS: &[FuzzyPair] = &[
    // 声母
    FuzzyPair { a: "n", b: "l" },
    FuzzyPair { a: "f", b: "h" },
    FuzzyPair { a: "zh", b: "z" },
    FuzzyPair { a: "ch", b: "c" },
    FuzzyPair { a: "sh", b: "s" },
    FuzzyPair { a: "r", b: "l" },
    // 韵母
    FuzzyPair { a: "an", b: "ang" },
    FuzzyPair { a: "en", b: "eng" },
    FuzzyPair { a: "in", b: "ing" },
    FuzzyPair {
        a: "ian",
        b: "iang",
    },
    FuzzyPair {
        a: "uan",
        b: "uang",
    },
];

/// [`DEFAULT_FUZZY_PAIRS`] 长度（信道 per-pair 表槽位数）。
pub const DEFAULT_FUZZY_PAIR_COUNT: usize = 11;

const _: () = assert!(DEFAULT_FUZZY_PAIRS.len() == DEFAULT_FUZZY_PAIR_COUNT);

/// 声母表（用于音节分解与声母级模糊对判定）
const INITIALS: &[&str] = &[
    "zh", "ch", "sh", "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x", "z",
    "c", "s", "r", "y", "w",
];

/// 每音节模糊变体数上限（防御性；实际由匹配的模糊对数决定，远小于此）
const MAX_VARIANTS: usize = 16;

/// 将 "a-b" 键解析为模糊对（仅识别内置对；非法键返回 `None`）
///
/// `CoreConfig.fuzzy_pairs` 使用该格式（见 `auri_config`）。
pub fn parse_pair(key: &str) -> Option<FuzzyPair> {
    let (a, b) = key.split_once('-')?;
    if a.is_empty() || b.is_empty() {
        return None;
    }
    DEFAULT_FUZZY_PAIRS
        .iter()
        .copied()
        .find(|p| p.a == a && p.b == b)
}

/// 音节级模糊变体
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyVariant {
    /// 模糊拼音（合法音节）
    pub pinyin: String,
    /// `true` = 模糊解释（Lattice 附加 δ_fuzzy）；`false` = 精确
    pub fuzzy: bool,
}

/// 音节级模糊音匹配器
///
/// 构建时对每个合法音节生成变体表（首项精确），查询 O(1)。
/// 由 `CoreConfig` 的 `fuzzy_enabled` / `fuzzy_pairs` 驱动；
/// 传入空对列表即得「无模糊」匹配器。
#[derive(Debug)]
pub struct FuzzyMatcher {
    /// syllable（'static，来自 SYLLABLES）→ 变体列表
    map: HashMap<&'static str, Vec<FuzzyVariant>>,
}

impl FuzzyMatcher {
    /// 由模糊对列表构建匹配器（空列表 = 纯精确）
    pub fn new(pairs: &[FuzzyPair]) -> Self {
        let mut map = HashMap::with_capacity(SYLLABLES.len());
        for &syl in SYLLABLES {
            // 有界闭包：从精确音节出发，反复应用模糊对直到不动点 / 上限
            let mut variants: Vec<String> = vec![syl.to_string()];
            let mut frontier: Vec<String> = vec![syl.to_string()];
            loop {
                let mut next: Vec<String> = Vec::new();
                for v in &frontier {
                    for cand in expand_syllable(v, pairs) {
                        if !variants.contains(&cand) {
                            variants.push(cand.clone());
                            next.push(cand);
                        }
                        if variants.len() >= MAX_VARIANTS {
                            break;
                        }
                    }
                    if variants.len() >= MAX_VARIANTS {
                        break;
                    }
                }
                if next.is_empty() || variants.len() >= MAX_VARIANTS {
                    break;
                }
                frontier = next;
            }
            variants.truncate(MAX_VARIANTS);
            let list = variants
                .into_iter()
                .enumerate()
                .map(|(i, pinyin)| FuzzyVariant {
                    pinyin,
                    fuzzy: i > 0,
                })
                .collect();
            map.insert(syl, list);
        }
        Self { map }
    }

    /// 查询某音节的变体列表（首项精确；非合法音节返回 `None`）
    pub fn variants(&self, syllable: &str) -> Option<&[FuzzyVariant]> {
        self.map.get(syllable).map(|v| v.as_slice())
    }

    /// 是否启用了任何模糊变体
    pub fn is_active(&self) -> bool {
        self.map.values().any(|v| v.len() > 1)
    }
}

/// 对单个音节应用一轮模糊对，返回所有合法新变体
fn expand_syllable(syllable: &str, pairs: &[FuzzyPair]) -> Vec<String> {
    let (init, fin) = decompose(syllable);
    let mut out: Vec<String> = Vec::new();
    for pair in pairs {
        // 声母级对：a、b 均为声母；否则视为韵母级对
        let init_pair = INITIALS.contains(&pair.a) && INITIALS.contains(&pair.b);
        let cand = if init_pair {
            if init == pair.a {
                Some(format!("{}{}", pair.b, fin))
            } else if init == pair.b {
                Some(format!("{}{}", pair.a, fin))
            } else {
                None
            }
        } else if fin == pair.a {
            Some(format!("{}{}", init, pair.b))
        } else if fin == pair.b {
            Some(format!("{}{}", init, pair.a))
        } else {
            None
        };
        if let Some(c) = cand {
            // 仅保留合法且非原样的音节（杜绝 zhang→zhangg 之类垃圾串）
            if c != syllable && SYLLABLES.contains(&c.as_str()) {
                out.push(c);
            }
        }
    }
    out
}

/// 音节分解为 (声母, 韵母)；零声母 → ("", 音节)
pub fn decompose(syllable: &str) -> (&str, &str) {
    for init in ["zh", "ch", "sh"] {
        if let Some(rest) = syllable.strip_prefix(init) {
            return (init, rest);
        }
    }
    if let Some(first) = syllable.chars().next() {
        if "bpmfdtnlgkhjqxzcsryw".contains(first) {
            let split = first.len_utf8();
            return (&syllable[..split], &syllable[split..]);
        }
    }
    ("", syllable)
}

/// 观察音节 → 目标音节 的音位编辑类型（供信道代价矩阵分档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyllableEditKind {
    Exact,
    /// 仅声母模糊对（zh/z、n/l…）
    SoftInitial,
    /// 仅韵母模糊对（an/ang、en/eng…）
    SoftFinal,
    /// 声母+韵母同时变，或无法归入默认模糊对
    Hard,
}

/// 判定 `observed` 打成 `target` 时的音位编辑档。
///
/// 两者均须为合法音节形态；不相等且无法用单侧声母/韵母对解释时为 [`Hard`](SyllableEditKind::Hard)。
pub fn classify_syllable_edit(observed: &str, target: &str) -> SyllableEditKind {
    if observed == target {
        return SyllableEditKind::Exact;
    }
    let (oi, of) = decompose(observed);
    let (ti, tf) = decompose(target);
    let init_changed = oi != ti;
    let final_changed = of != tf;
    match (init_changed, final_changed) {
        (false, false) => SyllableEditKind::Exact,
        (true, false) => {
            if is_fuzzy_initial_pair(oi, ti) {
                SyllableEditKind::SoftInitial
            } else {
                SyllableEditKind::Hard
            }
        }
        (false, true) => {
            if is_fuzzy_final_pair(of, tf) {
                SyllableEditKind::SoftFinal
            } else {
                SyllableEditKind::Hard
            }
        }
        (true, true) => SyllableEditKind::Hard,
    }
}

fn is_fuzzy_initial_pair(a: &str, b: &str) -> bool {
    DEFAULT_FUZZY_PAIRS.iter().any(|p| {
        INITIALS.contains(&p.a)
            && INITIALS.contains(&p.b)
            && ((p.a == a && p.b == b) || (p.a == b && p.b == a))
    })
}

fn is_fuzzy_final_pair(a: &str, b: &str) -> bool {
    DEFAULT_FUZZY_PAIRS.iter().any(|p| {
        !(INITIALS.contains(&p.a) && INITIALS.contains(&p.b))
            && ((p.a == a && p.b == b) || (p.a == b && p.b == a))
    })
}

/// 在 [`DEFAULT_FUZZY_PAIRS`] 中查找无序对 `(a,b)` 的下标。
pub fn fuzzy_pair_index(a: &str, b: &str) -> Option<usize> {
    DEFAULT_FUZZY_PAIRS
        .iter()
        .position(|p| (p.a == a && p.b == b) || (p.a == b && p.b == a))
}

/// 下标 → 规范键 `"a-b"`（与 [`parse_pair`] / 配置一致）。
pub fn fuzzy_pair_key(index: usize) -> Option<&'static str> {
    let p = DEFAULT_FUZZY_PAIRS.get(index)?;
    // 静态表键：与 DEFAULT 声明顺序一致的字面量
    match (p.a, p.b) {
        ("n", "l") => Some("n-l"),
        ("f", "h") => Some("f-h"),
        ("zh", "z") => Some("zh-z"),
        ("ch", "c") => Some("ch-c"),
        ("sh", "s") => Some("sh-s"),
        ("r", "l") => Some("r-l"),
        ("an", "ang") => Some("an-ang"),
        ("en", "eng") => Some("en-eng"),
        ("in", "ing") => Some("in-ing"),
        ("ian", "iang") => Some("ian-iang"),
        ("uan", "uang") => Some("uan-uang"),
        _ => None,
    }
}

/// 观察→目标单步编辑若落在默认模糊对上，返回该对下标。
pub fn syllable_edit_pair_index(observed: &str, target: &str) -> Option<usize> {
    if observed == target {
        return None;
    }
    let (oi, of) = decompose(observed);
    let (ti, tf) = decompose(target);
    match (oi != ti, of != tf) {
        (true, false) => fuzzy_pair_index(oi, ti),
        (false, true) => fuzzy_pair_index(of, tf),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zhang_fuzzy_variants_valid() {
        let m = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
        let v = m.variants("zhang").expect("zhang 应命中");
        assert_eq!(v[0].pinyin, "zhang");
        assert!(!v[0].fuzzy);
        // zh<->z、ang<->an 应产生 zang / zhan（音节级，无垃圾）
        let list: Vec<&str> = v.iter().map(|x| x.pinyin.as_str()).collect();
        assert!(list.contains(&"zang"), "实际: {:?}", list);
        assert!(list.contains(&"zhan"), "实际: {:?}", list);
        for x in &v[1..] {
            assert!(
                SYLLABLES.contains(&x.pinyin.as_str()),
                "非法变体: {}",
                x.pinyin
            );
            assert!(x.fuzzy, "非首项应为模糊: {}", x.pinyin);
        }
    }

    #[test]
    fn test_nan_n_l_no_garbage() {
        let m = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
        let v = m.variants("nan").expect("nan 应命中");
        let list: Vec<&str> = v.iter().map(|x| x.pinyin.as_str()).collect();
        assert!(list.contains(&"lan"), "实际: {:?}", list);
        // 子串替换式垃圾（lal / rar）不应出现
        assert!(!list.contains(&"lal"), "实际: {:?}", list);
        assert!(!list.contains(&"rar"), "实际: {:?}", list);
    }

    #[test]
    fn test_all_variants_bounded_and_valid() {
        let m = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
        for &syl in SYLLABLES {
            let v = m.variants(syl).expect("所有合法音节都应命中");
            assert!(!v.is_empty());
            assert!(v.len() <= MAX_VARIANTS, "{} 变体超限: {}", syl, v.len());
            assert_eq!(v[0].pinyin, syl, "首项应为精确");
            for x in &v[1..] {
                assert!(
                    SYLLABLES.contains(&x.pinyin.as_str()),
                    "{} 的非法变体: {}",
                    syl,
                    x.pinyin
                );
            }
        }
    }

    #[test]
    fn test_no_pairs_exact_only() {
        let m = FuzzyMatcher::new(&[]);
        let v = m.variants("zang").expect("zang 应命中");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].pinyin, "zang");
        assert!(!m.is_active());
    }

    #[test]
    fn test_unknown_syllable_none() {
        let m = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
        assert!(m.variants("zzz").is_none());
        assert!(m.variants("xx").is_none());
    }

    #[test]
    fn test_parse_pair() {
        assert_eq!(parse_pair("zh-z"), Some(FuzzyPair { a: "zh", b: "z" }));
        assert_eq!(parse_pair("an-ang"), Some(FuzzyPair { a: "an", b: "ang" }));
        assert_eq!(parse_pair("n-l"), Some(FuzzyPair { a: "n", b: "l" }));
        assert_eq!(parse_pair("xx-yy"), None);
        assert_eq!(parse_pair("z"), None);
        assert_eq!(parse_pair(""), None);
    }

    #[test]
    fn test_classify_syllable_edit_tiers() {
        assert_eq!(
            classify_syllable_edit("shi", "shi"),
            SyllableEditKind::Exact
        );
        assert_eq!(
            classify_syllable_edit("shi", "si"),
            SyllableEditKind::SoftInitial
        );
        assert_eq!(
            classify_syllable_edit("fen", "feng"),
            SyllableEditKind::SoftFinal
        );
        assert_eq!(
            classify_syllable_edit("zhang", "zan"),
            SyllableEditKind::Hard
        );
    }
}
