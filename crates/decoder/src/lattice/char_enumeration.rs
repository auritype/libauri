//! Character / syllable enumeration helpers.

use super::*;

pub(crate) const MIXED_ABBREV_WORDS_PER_KEY: usize = DECODER_WINDOWS.mixed_abbrev_words_per_key;

pub(crate) fn fuzzy_span_keys(
    matcher: &FuzzyMatcher,
    syllables: &[String],
    costs: &PhoneticCostMatrix,
) -> Vec<(String, u8, ChannelLogLik)> {
    let options: Vec<Vec<(&str, bool)>> = syllables
        .iter()
        .map(|syl| match matcher.variants(syl) {
            Some(vs) => vs.iter().map(|v| (v.pinyin.as_str(), v.fuzzy)).collect(),
            None => vec![(syl.as_str(), false)],
        })
        .collect();
    let product = options
        .iter()
        .try_fold(1usize, |acc, opts| acc.checked_mul(opts.len()));
    let mut out = Vec::new();
    match product {
        Some(n) if n <= MAX_FUZZY_SPAN_KEYS => {
            let mut buf = String::new();
            cartesian_fuzzy_keys(
                syllables,
                &options,
                costs,
                0,
                &mut buf,
                0,
                ChannelLogLik::exact(),
                &mut out,
            );
        }
        _ => {
            for (i, opts) in options.iter().enumerate() {
                for &(py, fuzzy) in opts {
                    if !fuzzy || out.len() >= MAX_FUZZY_SPAN_KEYS {
                        continue;
                    }
                    let mut key = String::new();
                    for (j, syl) in syllables.iter().enumerate() {
                        if j == i {
                            key.push_str(py);
                        } else {
                            key.push_str(syl);
                        }
                    }
                    let ch = costs.loglik_syllable(syllables[i].as_str(), py);
                    out.push((key, 1, ch));
                }
            }
        }
    }
    out
}

pub(crate) fn extend_syllable_ends(
    prev: &[usize],
    start_hint: usize,
    cand: &LatticeCandidate,
    input: &str,
) -> Vec<usize> {
    let start = prev.last().copied().unwrap_or(start_hint);
    let mut out = prev.to_vec();
    push_entry_span_syllable_ends(
        &mut out,
        start,
        cand.span_consumed_end,
        &cand.units,
        cand.syllable_count,
        input,
    );
    out
}

/// 把词条精确跨度 `input[start..end]` 的音节结束字节追加到 `out`。
///
/// 若词条携带码元表 `units`（低 4 位为码元字节数）且各码元长度之和恰好等于 `end - start`，
/// 直接按词典权威码元边界切分（区分 `hu|nan`「湖南」与 `hun|an`「昏暗」）；
/// 否则（用户词 / 差分层 `units` 为空、或模糊/简拼/补全跨度）回退到按音节数 `count` 切分。
pub(crate) fn push_entry_span_syllable_ends(
    out: &mut Vec<usize>,
    start: usize,
    end: usize,
    units: &[u8],
    count: usize,
    input: &str,
) {
    if end <= start
        || end > input.len()
        || !input.is_char_boundary(start)
        || !input.is_char_boundary(end)
    {
        return;
    }
    let span_len = end - start;
    if !units.is_empty() {
        let mut acc = 0usize;
        let mut valid = true;
        for &b in units {
            let len = (b & 0x0F) as usize;
            if len == 0 {
                valid = false;
                break;
            }
            acc += len;
            if acc > span_len || !input.is_char_boundary(start + acc) {
                valid = false;
                break;
            }
        }
        if valid && acc == span_len {
            let mut cur = start;
            for &b in units {
                cur += (b & 0x0F) as usize;
                if out.last().copied() != Some(cur) {
                    out.push(cur);
                }
            }
            return;
        }
    }
    push_span_syllable_ends(out, start, end, count, input);
}

/// 把 `input[start..end]` 按 `count` 个音节切开，结束字节追加到 `out`。
pub(crate) fn push_span_syllable_ends(
    out: &mut Vec<usize>,
    start: usize,
    end: usize,
    count: usize,
    input: &str,
) {
    if end <= start
        || end > input.len()
        || !input.is_char_boundary(start)
        || !input.is_char_boundary(end)
    {
        return;
    }
    let count = count.max(1);
    if count == 1 {
        out.push(end);
        return;
    }
    if let Some(pieces) =
        kernel::foundation::syllables::split_exact_count(&input[start..end], count)
    {
        for (_, rel) in pieces {
            let abs = start + rel;
            if out.last().copied() != Some(abs) {
                out.push(abs);
            }
        }
    }
    if out.last().copied() != Some(end) {
        out.push(end);
    }
}

pub(crate) fn is_marginal_syllable(b: &[u8]) -> bool {
    matches!(b, b"ng" | b"hm" | b"hng" | b"m" | b"n")
}
