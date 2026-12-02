//! Correction / typo variants.

use super::*;

pub(crate) const CORRECTION_LONG_INPUT_BYTES: usize = 16;

pub(crate) const CORRECTION_MAX_QUERIES_PER_SPAN: usize = 8;

pub(crate) const CORRECTION_MAX_CANDIDATES_PER_SPAN: usize = 24;

pub(crate) const CORRECTION_MAX_QUERIES_PER_COLUMN: usize = 48;

pub(crate) const CORRECTION_MAX_CANDIDATES_PER_COLUMN: usize = 144;

pub(crate) fn qwerty_substitution_allowed(observed: &str, target: &str, max_distance: f64) -> bool {
    if observed.len() != target.len() || observed.is_empty() {
        return false;
    }
    observed.bytes().zip(target.bytes()).all(|(left, right)| {
        left == right
            || qwerty_physical_distance(left, right)
                .is_some_and(|distance| distance <= max_distance)
    })
}

pub(crate) fn correction_variants(
    trie: &SyllableTrie,
    input: &str,
    policy: &CorrectionPolicy,
) -> Vec<(String, CorrectionKind, u8)> {
    let mut out: Vec<(String, CorrectionKind, u8)> = Vec::new();
    if !policy.typo_correction {
        return out;
    }
    let in_b = input.as_bytes();
    // TypoCorrection（Levenshtein d ≤ max_edit_distance）
    // 允许变长（`shan`→`shang` 补字母）；阶梯主音节选取须自行避开短跨度挂长音节字。
    if policy.max_edit_distance > 0 {
        static SYLLABLE_ORDER: std::sync::OnceLock<HashMap<&'static str, usize>> =
            std::sync::OnceLock::new();
        let order = SYLLABLE_ORDER.get_or_init(|| {
            SYLLABLES
                .iter()
                .enumerate()
                .map(|(index, &syllable)| (syllable, index))
                .collect()
        });
        let mut matches = trie.words_within_edit_distance(input, policy.max_edit_distance);
        // Keep the established SYLLABLES order so tied candidate paths remain stable.
        matches.sort_by_key(|(syllable, _)| {
            order.get(syllable.as_str()).copied().unwrap_or(usize::MAX)
        });
        for (syllable, distance) in matches {
            if syllable == input {
                continue;
            }
            out.push((syllable, CorrectionKind::TypoCorrection, distance));
        }
    }
    // Bounded Transposition（N3）：相邻字母交换，≤ max_transpositions（默认 1）
    if policy.max_transpositions > 0 && in_b.len() >= 2 {
        let bytes: Vec<u8> = in_b.to_vec();
        for i in 0..bytes.len() - 1 {
            let mut swapped = bytes.clone();
            swapped.swap(i, i + 1);
            let s = String::from_utf8(swapped).expect("pinyin bytes are ASCII");
            if s == input || !SYLLABLES.contains(&s.as_str()) {
                continue;
            }
            out.push((s, CorrectionKind::Transposition, 1));
        }
    }
    out
}
