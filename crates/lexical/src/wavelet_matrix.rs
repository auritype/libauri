//! Wavelet Matrix（V8 Phase-1/2 验证性原型，RFC `v8-lexical-store-design.md` §3.6 / §4.3）。
//!
//! 对整数序列 `values[0..n)` 回答 `range_quantile(l, r, k)`：半开区间 `[l, r)` 内第 `k`
//! 小的值。V8 里 `values = rank_by_lex`，最小值 = 全局频率最高。
//!
//! ## 布局
//!
//! **Separated**（Phase-1，`MAGIC` = `V8WMPRB1`）：
//! ```text
//! level = bits[nwords] | sub_packed[nwords/4] | sup_packed[nsup/2]
//! ```
//! `rank1` 对每个位置读 bits 与 sub 两个相距很远的区域 → 冷态易双缺页。
//!
//! **Interleaved**（Phase-2 B，`MAGIC_INTERLEAVED` = `V8WMINL1`）：
//! ```text
//! level = pairs[nwords]{ bits:u64, sub:u64 } | sup_packed[nsup/2]
//! ```
//! 同一 word 的 bits 与 sub 相邻（16 B），冷态每位置通常只跨一页。
//!
//! 这不是 Segment 格式：无 Section Directory / 校验和，只供探针测量。

use std::fmt;

/// Separated 布局魔数："V8WMPRB1"。
pub const MAGIC: u64 = u64::from_le_bytes(*b"V8WMPRB1");
/// Interleaved 布局魔数："V8WMINL1"。
pub const MAGIC_INTERLEAVED: u64 = u64::from_le_bytes(*b"V8WMINL1");

const HEADER_FIXED: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Phase-1：bits / sub / sup 三段分离。
    Separated,
    /// Phase-2 B：每 word 的 bits 与 sub 交错存放。
    Interleaved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WmError {
    TooShort,
    BadMagic,
    BadWidth(u64),
    TooManyValues(u64),
    LengthMismatch { expected: usize, actual: usize },
    BadZeroCount { level: usize, zeros: u64 },
}

impl fmt::Display for WmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WmError::TooShort => write!(f, "buffer shorter than header"),
            WmError::BadMagic => write!(f, "bad magic"),
            WmError::BadWidth(w) => write!(f, "bit width {w} > 32"),
            WmError::TooManyValues(n) => write!(f, "n = {n} exceeds u32 index space"),
            WmError::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "length mismatch: expected {expected} words, got {actual}"
                )
            }
            WmError::BadZeroCount { level, zeros } => {
                write!(f, "level {level}: zero_count {zeros} > n")
            }
        }
    }
}

impl std::error::Error for WmError {}

#[derive(Debug, Clone, Copy)]
struct Level {
    /// Separated: bits 起点；Interleaved: pairs 起点（stride 2）。
    data: usize,
    /// Separated: packed sub 起点；Interleaved: 未使用（sub 在 pair+1）。
    sub: usize,
    sup: usize,
    zeros: usize,
}

fn nwords(n: usize) -> usize {
    n / 64 + 1
}

fn nsup(n: usize) -> usize {
    let nw = nwords(n);
    (nw - 1) / 64 + 1
}

fn level_words_separated(n: usize) -> (usize, usize, usize) {
    let nw = nwords(n);
    let ns = nsup(n);
    (nw, nw.div_ceil(4), ns.div_ceil(2))
}

fn total_words(n: usize, w: usize, layout: Layout) -> usize {
    let nw = nwords(n);
    let np = nsup(n).div_ceil(2);
    match layout {
        Layout::Separated => {
            let (_, ns, _) = level_words_separated(n);
            HEADER_FIXED + w + w * (nw + ns + np)
        }
        Layout::Interleaved => HEADER_FIXED + w + w * (nw * 2 + np),
    }
}

pub struct WaveletMatrix<B> {
    buf: B,
    n: usize,
    layout: Layout,
    levels: Vec<Level>,
}

impl WaveletMatrix<Vec<u64>> {
    /// Separated 布局构建（Phase-1 默认）。
    pub fn build(values: &[u32]) -> Self {
        Self::build_with_layout(values, Layout::Separated)
    }

    /// Interleaved 布局构建（Phase-2 B）。
    pub fn build_interleaved(values: &[u32]) -> Self {
        Self::build_with_layout(values, Layout::Interleaved)
    }

    pub fn build_with_layout(values: &[u32], layout: Layout) -> Self {
        let n = values.len();
        assert!(n as u64 <= u32::MAX as u64 + 1, "n exceeds u32 index space");
        let max = values.iter().copied().max().unwrap_or(0);
        let w = (32 - max.leading_zeros()) as usize;
        let nw = nwords(n);
        let np = nsup(n).div_ceil(2);
        let (nb, ns, _) = level_words_separated(n);

        let mut buf = vec![0u64; total_words(n, w, layout)];
        buf[0] = match layout {
            Layout::Separated => MAGIC,
            Layout::Interleaved => MAGIC_INTERLEAVED,
        };
        buf[1] = n as u64;
        buf[2] = w as u64;

        let mut cur = values.to_vec();
        let mut next = vec![0u32; n];
        let mut off = HEADER_FIXED + w;

        for d in 0..w {
            let shift = w - 1 - d;
            // Temporary separated bitvector for this level, then pack.
            let mut bits = vec![0u64; nw];
            for (i, &v) in cur.iter().enumerate() {
                if (v >> shift) & 1 == 1 {
                    bits[i / 64] |= 1u64 << (i % 64);
                }
            }

            let mut acc = 0u64;
            let mut in_sup = 0u64;
            let mut sub_vals = vec![0u16; nw];
            let mut sup_words = vec![0u64; np];
            for j in 0..nw {
                if j % 64 == 0 {
                    let s = j / 64;
                    if s / 2 < np {
                        // only write if in range; last incomplete handled by zero init
                        sup_words[s / 2] |= (acc & 0xFFFF_FFFF) << ((s % 2) * 32);
                    }
                    in_sup = 0;
                }
                sub_vals[j] = in_sup as u16;
                let ones = bits[j].count_ones() as u64;
                acc += ones;
                in_sup += ones;
            }

            let zeros = n - acc as usize;
            buf[HEADER_FIXED + d] = zeros as u64;

            match layout {
                Layout::Separated => {
                    let bits_off = off;
                    let sub_off = off + nb;
                    let sup_off = off + nb + ns;
                    buf[bits_off..bits_off + nw].copy_from_slice(&bits);
                    for j in 0..nw {
                        buf[sub_off + j / 4] |= (sub_vals[j] as u64) << ((j % 4) * 16);
                    }
                    buf[sup_off..sup_off + np].copy_from_slice(&sup_words);
                    off += nb + ns + np;
                }
                Layout::Interleaved => {
                    let data = off;
                    for j in 0..nw {
                        buf[data + 2 * j] = bits[j];
                        buf[data + 2 * j + 1] = sub_vals[j] as u64;
                    }
                    let sup_off = data + nw * 2;
                    buf[sup_off..sup_off + np].copy_from_slice(&sup_words);
                    off += nw * 2 + np;
                }
            }

            let (mut z, mut o) = (0usize, zeros);
            for &v in &cur {
                if (v >> shift) & 1 == 0 {
                    next[z] = v;
                    z += 1;
                } else {
                    next[o] = v;
                    o += 1;
                }
            }
            std::mem::swap(&mut cur, &mut next);
        }

        Self::from_words(buf).expect("freshly built buffer is well-formed")
    }
}

impl<B: AsRef<[u64]>> WaveletMatrix<B> {
    /// 从 `build` / `build_interleaved` 产出的字缓冲打开。
    pub fn from_words(buf: B) -> Result<Self, WmError> {
        let words = buf.as_ref();
        if words.len() < HEADER_FIXED {
            return Err(WmError::TooShort);
        }
        let layout = match words[0] {
            MAGIC => Layout::Separated,
            MAGIC_INTERLEAVED => Layout::Interleaved,
            _ => return Err(WmError::BadMagic),
        };
        let n64 = words[1];
        if n64 > u32::MAX as u64 + 1 {
            return Err(WmError::TooManyValues(n64));
        }
        let w64 = words[2];
        if w64 > 32 {
            return Err(WmError::BadWidth(w64));
        }
        let (n, w) = (n64 as usize, w64 as usize);
        let expected = total_words(n, w, layout);
        if words.len() != expected {
            return Err(WmError::LengthMismatch {
                expected,
                actual: words.len(),
            });
        }

        let nw = nwords(n);
        let (nb, ns, np) = {
            let (a, b, c) = level_words_separated(n);
            (a, b, c)
        };
        let mut levels = Vec::with_capacity(w);
        let mut off = HEADER_FIXED + w;
        for d in 0..w {
            let zeros = words[HEADER_FIXED + d];
            if zeros > n64 {
                return Err(WmError::BadZeroCount { level: d, zeros });
            }
            match layout {
                Layout::Separated => {
                    levels.push(Level {
                        data: off,
                        sub: off + nb,
                        sup: off + nb + ns,
                        zeros: zeros as usize,
                    });
                    off += nb + ns + np;
                }
                Layout::Interleaved => {
                    levels.push(Level {
                        data: off,
                        sub: 0,
                        sup: off + nw * 2,
                        zeros: zeros as usize,
                    });
                    off += nw * 2 + np;
                }
            }
        }
        Ok(Self {
            buf,
            n,
            layout,
            levels,
        })
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn bit_width(&self) -> usize {
        self.levels.len()
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn size_bytes(&self) -> usize {
        self.buf.as_ref().len() * 8
    }

    pub fn as_words(&self) -> &[u64] {
        self.buf.as_ref()
    }

    pub fn buffer(&self) -> &B {
        &self.buf
    }

    /// `values[i]`。仅用于构建校验。
    pub fn access(&self, mut i: usize) -> Option<u32> {
        if i >= self.n {
            return None;
        }
        let words = self.buf.as_ref();
        let mut v = 0u32;
        for lv in &self.levels {
            let bit = bit_at(words, self.layout, lv, i);
            let ones = rank1(words, self.layout, lv, i);
            v = (v << 1) | bit as u32;
            i = if bit == 0 { i - ones } else { lv.zeros + ones };
        }
        Some(v)
    }

    /// `[left, right)` 内第 `k` 小（0 起）的值；区间非法、为空或 `k` 越界时 `None`。
    #[inline]
    pub fn range_quantile(&self, left: usize, right: usize, k: usize) -> Option<u32> {
        if left > right || right > self.n || k >= right - left {
            return None;
        }
        let words = self.buf.as_ref();
        let (mut l, mut r, mut k) = (left, right, k);
        let mut v = 0u32;
        for lv in &self.levels {
            let ones_l = rank1(words, self.layout, lv, l);
            let ones_r = rank1(words, self.layout, lv, r);
            let zeros_l = l - ones_l;
            let zeros_r = r - ones_r;
            let zeros = zeros_r - zeros_l;
            v <<= 1;
            if k < zeros {
                l = zeros_l;
                r = zeros_r;
            } else {
                k -= zeros;
                l = lv.zeros + ones_l;
                r = lv.zeros + ones_r;
                v |= 1;
            }
        }
        Some(v)
    }
}

#[inline(always)]
fn bit_at(words: &[u64], layout: Layout, lv: &Level, i: usize) -> u64 {
    let w = i >> 6;
    let bits = match layout {
        Layout::Separated => words[lv.data + w],
        Layout::Interleaved => words[lv.data + 2 * w],
    };
    (bits >> (i & 63)) & 1
}

/// `[0, i)` 内 1 的个数，`i ∈ [0, n]`。
#[inline(always)]
fn rank1(words: &[u64], layout: Layout, lv: &Level, i: usize) -> usize {
    let w = i >> 6;
    let (bits, sub) = match layout {
        Layout::Separated => {
            let bits = words[lv.data + w];
            let sub = (words[lv.sub + (w >> 2)] >> ((w & 3) * 16)) as u16;
            (bits, sub)
        }
        Layout::Interleaved => {
            let base = lv.data + 2 * w;
            (words[base], words[base + 1] as u16)
        }
    };
    let sup = (words[lv.sup + (i >> 13)] >> (((i >> 12) & 1) * 32)) as u32;
    let low = bits & ((1u64 << (i & 63)) - 1);
    sup as usize + sub as usize + low.count_ones() as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, m: usize) -> usize {
            (self.next() % m as u64) as usize
        }
    }

    fn permutation(n: usize, rng: &mut XorShift) -> Vec<u32> {
        let mut v: Vec<u32> = (0..n as u32).collect();
        for i in (1..n).rev() {
            v.swap(i, rng.below(i + 1));
        }
        v
    }

    fn check_exhaustive(values: &[u32], layout: Layout) {
        let wm = WaveletMatrix::build_with_layout(values, layout);
        assert_eq!(wm.layout(), layout);
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(wm.access(i), Some(v), "access({i})");
        }
        let n = values.len();
        for l in 0..=n {
            for r in l..=n {
                let mut sorted = values[l..r].to_vec();
                sorted.sort_unstable();
                for (k, &want) in sorted.iter().enumerate() {
                    assert_eq!(wm.range_quantile(l, r, k), Some(want), "[{l},{r}) k={k}");
                }
                assert_eq!(wm.range_quantile(l, r, r - l), None);
            }
        }
    }

    fn check_random(values: &[u32], layout: Layout, rng: &mut XorShift, trials: usize) {
        let wm = WaveletMatrix::build_with_layout(values, layout);
        let n = values.len();
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(wm.access(i), Some(v), "access({i})");
        }
        for _ in 0..trials {
            let a = rng.below(n + 1);
            let b = rng.below(n + 1);
            let (l, r) = (a.min(b), a.max(b));
            let len = r - l;
            if len == 0 {
                continue;
            }
            let k = rng.below(len);
            let mut s = values[l..r].to_vec();
            let (_, &mut want, _) = s.select_nth_unstable(k);
            assert_eq!(wm.range_quantile(l, r, k), Some(want), "[{l},{r}) k={k}");
        }
    }

    #[test]
    fn empty_and_singleton_both_layouts() {
        for layout in [Layout::Separated, Layout::Interleaved] {
            let wm = WaveletMatrix::build_with_layout(&[], layout);
            assert_eq!(wm.range_quantile(0, 0, 0), None);
            let wm = WaveletMatrix::build_with_layout(&[0], layout);
            assert_eq!(wm.range_quantile(0, 1, 0), Some(0));
        }
    }

    #[test]
    fn exhaustive_small_both_layouts() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        for n in 1..=40 {
            let v = permutation(n, &mut rng);
            check_exhaustive(&v, Layout::Separated);
            check_exhaustive(&v, Layout::Interleaved);
        }
    }

    #[test]
    fn interleaved_matches_separated_on_random() {
        let mut rng = XorShift(0x1234_5678_9ABC_DEF0);
        for n in [127, 128, 4096, 8193, 20_000] {
            let v = permutation(n, &mut rng);
            let a = WaveletMatrix::build(&v);
            let b = WaveletMatrix::build_interleaved(&v);
            for k in [0usize, 1, n / 2, n - 1] {
                assert_eq!(a.range_quantile(0, n, k), b.range_quantile(0, n, k));
            }
            check_random(&v, Layout::Interleaved, &mut rng, 200);
        }
    }

    #[test]
    fn from_words_rejects_wrong_magic_and_accepts_both() {
        let v = permutation(1000, &mut XorShift(7));
        let sep = WaveletMatrix::build(&v);
        let inl = WaveletMatrix::build_interleaved(&v);
        assert_eq!(
            WaveletMatrix::from_words(sep.as_words().to_vec())
                .unwrap()
                .layout(),
            Layout::Separated
        );
        assert_eq!(
            WaveletMatrix::from_words(inl.as_words().to_vec())
                .unwrap()
                .layout(),
            Layout::Interleaved
        );
        let mut bad = sep.as_words().to_vec();
        bad[0] ^= 1;
        assert_eq!(
            WaveletMatrix::from_words(bad).err(),
            Some(WmError::BadMagic)
        );
    }
}
