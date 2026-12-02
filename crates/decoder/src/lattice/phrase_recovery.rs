//! Phrase recovery helpers.

use super::*;

pub(crate) const PHRASE_RECOVERY_MAX_BYTES: usize = 16;

pub(crate) const PHRASE_RECOVERY_PER_START: usize = 4;

pub(crate) const PHRASE_RECOVERY_GLOBAL: usize = 16;

pub(crate) const PHRASE_RECOVERY_QUERY_LIMIT: usize = 256;

pub(crate) const PHRASE_RECOVERY_GLOBAL_QUERY_LIMIT: usize = 1_024;

pub(crate) const PHRASE_RECOVERY_NLL: f64 = 6.5;

pub(crate) fn restore_user_entry(
    results: &mut Vec<DictEntry>,
    best_user: Option<DictEntry>,
    max_results: usize,
) {
    let Some(user) = best_user else {
        return;
    };
    if results
        .iter()
        .any(|e| e.text == user.text && e.pinyin == user.pinyin)
    {
        return;
    }
    if results.len() < max_results {
        results.push(user);
    } else if !results.is_empty() {
        let last = results.len() - 1;
        results[last] = user;
    }
}
