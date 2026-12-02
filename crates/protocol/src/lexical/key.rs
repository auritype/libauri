//! v6.3 Lexical Contract 核心类型：LexicalKey / PrefixKey / 唯一比较器
//!
//! 依据：`v6.3-static-lexical-store-protocol.md` 定义 1、定义 2（🔒 Protocol Frozen）。
//!
//! **工程铁律（协议 §二）**：整个系统只允许有**一个**比较函数实现——
//! 生产模块一律使用本模块的 `lexical_key_cmp` / `prefix_upper_bound`。
//! 差分真值 oracle（`v6_reference`）保留其独立实现，其自身正确性由
//! Oracle 1–4 对暴力枚举的比对背书（不得与生产共享实现，否则 bug 同源）。

use std::cmp::Ordering;

/// `LexicalKey = (canonical_pinyin, text)`（协议定义 1）。
///
/// - `pinyin`：仅含 `[a-z]` 的 UTF-8 字节序列（非空）；
/// - `text`：任意合法 UTF-8 字节序列（允许为空）。
///
/// 零拷贝视图，不拥有数据。
#[derive(Debug, Clone, Copy)]
pub struct LexicalKey<'a> {
    pub pinyin: &'a [u8],
    pub text: &'a [u8],
}

/// `PrefixKey`：non-empty 的 canonical_pinyin 前缀（前缀导航键）。
pub type PrefixKey<'a> = &'a [u8];

impl<'a> LexicalKey<'a> {
    /// 构造 LexicalKey（零拷贝，不校验；语法校验见 [`is_valid_pinyin`]）。
    #[inline]
    pub fn new(pinyin: &'a [u8], text: &'a [u8]) -> Self {
        LexicalKey { pinyin, text }
    }

    /// 协议定义 1 的语法合法性：pinyin 非空且 ∈ [a-z]+。
    #[inline]
    pub fn is_valid(&self) -> bool {
        is_valid_pinyin(self.pinyin)
    }
}

/// **唯一比较器**（协议定义 1，冻结）。
///
/// 比较分两段：先比 `canonical_pinyin`（UTF-8 字节序），相等再比 `text`
/// （UTF-8 字节序）；两段均相等则 `LexicalKey` 相等。
///
/// 禁止任何模块出现第二套排序逻辑（禁止字符交叉比较 / code point 序 /
/// locale 序 / 频率参与排序）。
#[inline]
pub fn lexical_key_cmp(a: &LexicalKey<'_>, b: &LexicalKey<'_>) -> Ordering {
    a.pinyin.cmp(b.pinyin).then_with(|| a.text.cmp(b.text))
}

impl<'a> PartialEq for LexicalKey<'a> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        lexical_key_cmp(self, other) == Ordering::Equal
    }
}
impl<'a> Eq for LexicalKey<'a> {}

impl<'a> PartialOrd for LexicalKey<'a> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(lexical_key_cmp(self, other))
    }
}
impl<'a> Ord for LexicalKey<'a> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        lexical_key_cmp(self, other)
    }
}

/// `PrefixRange(p)` 的 pinyin 投影判定（协议定义 2 / §五.1 冻结）：
///
/// ```text
/// record.key.pinyin ∈ PrefixRange(prefix)
///   ⇔  prefix <= record.key.pinyin < prefix_upper_bound(prefix)
/// ```
///
/// 边界页行级过滤 MUST 使用本函数；不得以「`LexicalKey >= (prefix, "")`」
/// 这类二维下界替代——它缺少上界。
#[inline]
pub fn in_prefix_range(pinyin: &[u8], prefix: &[u8], upper_bound: &[u8]) -> bool {
    pinyin >= prefix && pinyin < upper_bound
}

/// 构造 prefix 的字典序上界（协议定义 2 的实现手段，非协议定义本身）。
///
/// 语义：满足「所有以 prefix 开头的 canonical_pinyin 都严格小于它」的
/// 最小可表示边界 b。
///
/// 协议确定性范例（必须与实现一致）：
///
/// ```text
/// "sh"  -> "si"
/// "saz" -> "sb"
/// "z"   -> "{"
/// ```
///
/// 构造规则（[a-z] 域的「'z' 进位」）：
/// - 从末字节向前找第一个 < b'z' 的字节，+1 并截断其后缀；
/// - 若全部字节为 'z'（如 "z"、"zz"），末字节 +1 → '{'（域外边界字节）。
pub fn prefix_upper_bound(prefix: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; prefix.len()];
    let n = prefix_upper_bound_into(prefix, &mut buf);
    buf.truncate(n);
    buf
}

/// [`prefix_upper_bound`] 的无分配变体（同一进位规则、同一产物字节序列）：
/// 结果写入 `out`，返回实际长度（恒 ≤ prefix 长度）。
///
/// 调用方保证 `out.len() >= prefix.len()`。
/// Phase 4 后补 4：`LexicalRecordIterator::prefix` 构造期零分配
/// （prefix/ub 内联缓冲；扫描热路径铁律 §5.3 的构造期延伸）。
/// v6.5 拆分后由 auri-static-store 跨 crate 使用，故为 `pub`。
#[inline]
pub fn prefix_upper_bound_into(prefix: &[u8], out: &mut [u8]) -> usize {
    let n = prefix.len();
    out[..n].copy_from_slice(prefix);
    for i in (0..n).rev() {
        if out[i] < b'z' {
            out[i] += 1;
            return i + 1;
        }
        // out[i] == b'z' → 进位，继续向前
    }
    // 全部字节为 'z'：末字节 +1 → '{'（合法退化态，域外边界字节）
    if n > 0 {
        out[n - 1] = b'z' + 1;
    }
    n
}

/// canonical_pinyin 语法合法性：非空且全部字节 ∈ [a-z]（ASCII 0x61–0x7A）。
#[inline]
pub fn is_valid_pinyin(pinyin: &[u8]) -> bool {
    !pinyin.is_empty() && pinyin.iter().all(|b| b.is_ascii_lowercase())
}

/// PrefixKey 语法合法性：非空 [a-z]+ 前缀（协议定义 2）。
///
/// 空串不是合法 PrefixKey：`scan_prefix("")` 为 caller contract violation
/// （API 层拒绝）。语法合法性与词典存在性分离：合法但不在
/// `PrefixClosure(P)` 的 PrefixKey，lookup 返回 `None`（上层空迭代器）。
#[inline]
pub fn is_valid_prefix_key(prefix: &[u8]) -> bool {
    is_valid_pinyin(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key<'a>(pinyin: &'a [u8], text: &'a [u8]) -> LexicalKey<'a> {
        LexicalKey::new(pinyin, text)
    }

    // ── 唯一比较器 ──────────────────────────────────────────────────────

    #[test]
    fn cmp_pinyin_is_primary() {
        // text 更大不改变 pinyin 的主导地位
        assert_eq!(
            lexical_key_cmp(&key(b"abc", b"zzzz"), &key(b"abd", b"a")),
            Ordering::Less
        );
        assert_eq!(
            lexical_key_cmp(&key(b"abd", b"a"), &key(b"abc", b"zzzz")),
            Ordering::Greater
        );
    }

    #[test]
    fn cmp_text_is_secondary() {
        assert_eq!(
            lexical_key_cmp(&key(b"abc", b"a"), &key(b"abc", b"b")),
            Ordering::Less
        );
        assert_eq!(
            lexical_key_cmp(&key(b"abc", b"b"), &key(b"abc", b"a")),
            Ordering::Greater
        );
    }

    #[test]
    fn cmp_equal_keys() {
        assert_eq!(
            lexical_key_cmp(&key(b"shi", "是".as_bytes()), &key(b"shi", "是".as_bytes())),
            Ordering::Equal
        );
        // 空 text 与空 text
        assert_eq!(
            lexical_key_cmp(&key(b"shi", b""), &key(b"shi", b"")),
            Ordering::Equal
        );
    }

    #[test]
    fn cmp_reflexive_antisymmetric_transitive() {
        let keys = [
            key(b"a", b"z"),
            key(b"abc", b"x"),
            key(b"abd", b"a"),
            key(b"b", b"a"),
            key(b"b", b"b"),
        ];
        for k in &keys {
            assert_eq!(lexical_key_cmp(k, k), Ordering::Equal, "反身性");
        }
        for i in 0..keys.len() {
            for j in 0..keys.len() {
                let a = lexical_key_cmp(&keys[i], &keys[j]);
                let b = lexical_key_cmp(&keys[j], &keys[i]);
                assert_eq!(a.reverse(), b, "反对称性");
            }
        }
        // 传递性：全序排序后相邻比较一致
        let mut sorted = keys;
        sorted.sort();
        for w in sorted.windows(2) {
            assert_eq!(lexical_key_cmp(&w[0], &w[1]), Ordering::Less);
        }
    }

    #[test]
    fn cmp_prefix_vs_extension() {
        // "sh" 是 "sha" 的字节序真前缀 → "sh" < "sha"
        assert_eq!(
            lexical_key_cmp(&key(b"sh", b"x"), &key(b"sha", b"a")),
            Ordering::Less
        );
    }

    // ── prefix_upper_bound ──────────────────────────────────────────────

    #[test]
    fn upper_bound_protocol_examples() {
        assert_eq!(prefix_upper_bound(b"sh"), b"si");
        assert_eq!(prefix_upper_bound(b"saz"), b"sb");
        assert_eq!(prefix_upper_bound(b"z"), b"{");
    }

    #[test]
    fn upper_bound_long_prefix() {
        assert_eq!(prefix_upper_bound(b"shang"), b"shanh");
        assert_eq!(prefix_upper_bound(b"shanghai"), b"shanghaj");
    }

    #[test]
    fn upper_bound_z_carry() {
        // 'z' 进位：saz → sb（协议范例）；全 'z' → 末字节 '{'
        assert_eq!(prefix_upper_bound(b"azzz"), b"b");
        assert_eq!(prefix_upper_bound(b"zz"), b"z{");
    }

    /// 无分配变体与分配版逐字节一致（Phase 4 后补 4：迭代器构造零分配）。
    #[test]
    fn prefix_upper_bound_into_matches_alloc() {
        let cases: &[&[u8]] = &[
            b"",
            b"a",
            b"z",
            b"zz",
            b"zzz",
            b"sh",
            b"saz",
            b"azzz",
            b"abcdefghijklmnopqrstuvwxyz",
            b"zzzzzzzzzzzzzzzz",
        ];
        for p in cases {
            let expect = prefix_upper_bound(p);
            let mut buf = vec![0u8; p.len()];
            let n = prefix_upper_bound_into(p, &mut buf);
            assert_eq!(
                &buf[..n],
                &expect[..],
                "prefix {:?}",
                String::from_utf8_lossy(p)
            );
            assert_eq!(n, expect.len());
        }
    }

    // ── PrefixRange 确定性范例（协议定义 2，差分测试固定用例）──────────

    #[test]
    fn prefix_range_sh_deterministic_examples() {
        let ub = prefix_upper_bound(b"sh");
        // 必然包含
        for m in [b"sha".as_slice(), b"shan", b"shang", b"shi", b"shou"] {
            assert!(in_prefix_range(m, b"sh", &ub), "should contain {:?}", m);
        }
        // 必然排除
        for n in [b"si".as_slice(), b"s", b"so"] {
            assert!(!in_prefix_range(n, b"sh", &ub), "should exclude {:?}", n);
        }
    }

    #[test]
    fn prefix_range_property() {
        // ∀k: k.starts_with(p) ⇔ p <= k < upper_bound(p)（long-kept property）
        let samples: &[&[u8]] = &[
            b"sh",
            b"sha",
            b"shan",
            b"shang",
            b"shanghai",
            b"si",
            b"s",
            b"so",
            b"z",
            b"zhong",
        ];
        let prefixes: &[&[u8]] = &[b"s", b"sh", b"sha", b"shang", b"zh", b"xq"];
        for p in prefixes {
            let ub = prefix_upper_bound(p);
            for k in samples {
                assert_eq!(
                    in_prefix_range(k, p, &ub),
                    k.starts_with(p),
                    "mismatch: prefix={:?} key={:?}",
                    p,
                    k
                );
            }
        }
    }

    // ── 语法合法性 ──────────────────────────────────────────────────────

    #[test]
    fn prefix_key_must_be_nonempty() {
        assert!(!is_valid_prefix_key(b""));
    }

    #[test]
    fn prefix_key_syntax() {
        assert!(is_valid_prefix_key(b"sh"));
        assert!(is_valid_prefix_key(b"s"));
        assert!(!is_valid_prefix_key(b"sh1"));
        assert!(!is_valid_prefix_key(b"Sh"));
        assert!(!is_valid_prefix_key(b"sh/"));
        assert!(!is_valid_prefix_key("sh ü".as_bytes()));
    }

    #[test]
    fn pinyin_syntax() {
        assert!(is_valid_pinyin(b"lv"));
        assert!(is_valid_pinyin(b"zhongguo"));
        assert!(!is_valid_pinyin(b""));
        assert!(!is_valid_pinyin("lü".as_bytes())); // 非 [a-z] 字节
    }
}
