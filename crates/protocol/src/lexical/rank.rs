//! Candidate ranking key (ADR-0009 · byte spec §5.3).
//!
//! This is the only production ordering for recall Top-K. It is a leaf
//! contract like [`super::key::lexical_key_cmp`], so both the offline builder
//! (`auri-static-store`) and the runtime engine (`auri-lexical`) share one
//! implementation. No other crate may reimplement this order.
//!
//! Ordering is `(freq DESC, code_len ASC, chars ASC, text ASC, pinyin ASC)`.
//! For a fixed query prefix, `code_len` may be the full pinyin length or
//! `pinyin.len() - prefix.len()`; the two differ by a constant and therefore
//! induce the same order. Callers that precomputed `rem` pass it as `code_len`.

use std::cmp::Ordering;

/// Bump when the static ordering changes and any rank sidecar must be rebuilt.
pub const RANK_VERSION: u32 = 1;

/// One row's order-relevant fields.
#[derive(Debug, Clone, Copy)]
pub struct RankEntry<'a> {
    pub freq: u16,
    /// Full pinyin length or query-local `rem`; both are valid for one prefix.
    pub code_len: u32,
    pub chars: u32,
    pub text: &'a str,
    pub pinyin: &'a [u8],
}

impl<'a> RankEntry<'a> {
    pub fn new(freq: u16, pinyin: &'a [u8], text: &'a str) -> Self {
        Self {
            freq,
            code_len: pinyin.len() as u32,
            chars: text.chars().count() as u32,
            text,
            pinyin,
        }
    }
}

/// Shared comparator. Returns [`Ordering::Less`] when `a` ranks before `b`.
///
/// The runtime `RankedCandidate` heaps use this exact comparator, so the heap's
/// "maximum" is the worst candidate.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn cmp_rank_fields(
    a_freq: u16,
    a_code_len: u32,
    a_chars: u32,
    a_text: &str,
    a_pinyin: &[u8],
    b_freq: u16,
    b_code_len: u32,
    b_chars: u32,
    b_text: &str,
    b_pinyin: &[u8],
) -> Ordering {
    b_freq
        .cmp(&a_freq)
        .then(a_code_len.cmp(&b_code_len))
        .then(a_chars.cmp(&b_chars))
        .then(a_text.cmp(b_text))
        .then(a_pinyin.cmp(b_pinyin))
}

#[inline]
pub fn cmp_rank(a: &RankEntry<'_>, b: &RankEntry<'_>) -> Ordering {
    cmp_rank_fields(
        a.freq, a.code_len, a.chars, a.text, a.pinyin, b.freq, b.code_len, b.chars, b.text,
        b.pinyin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_order_is_freq_then_code_then_chars_then_text_then_pinyin() {
        let rows = [
            RankEntry::new(100, b"bai", "白"),
            RankEntry::new(100, b"bo", "柏"),
            RankEntry::new(65535, b"ni", "你"),
            RankEntry::new(65535, b"nihao", "你好"),
        ];
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&a, &b| cmp_rank(&rows[a], &rows[b]));
        assert_eq!(order, vec![2, 3, 1, 0]);
    }

    #[test]
    fn rem_and_full_len_induce_the_same_order() {
        let a = RankEntry {
            freq: 100,
            code_len: 1,
            chars: 1,
            text: "白",
            pinyin: b"bo",
        };
        let b = RankEntry::new(100, b"bai", "白");
        // `a` uses rem (bo - b = 1); `b` uses full length (3). Still bo < bai.
        assert_eq!(cmp_rank(&a, &b), Ordering::Less);
    }
}
