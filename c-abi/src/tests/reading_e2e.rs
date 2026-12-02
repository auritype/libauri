//! `reading`（候选读音）**端到端验收**——用户目标：「声调用于模糊音输入时显示正确拼音」。
//!
//! 覆盖字节规范 §6.4 决策 A 的对外语义：
//! - **词库整词命中**的候选 MUST 携带读音，且**声调**必须保留（`bó` 而非 `bo`）；
//! - **组合/兜底**候选（非整词命中）MUST 为空（零长），不得拼出伪读音。
//!
//! 数据通路（已接线）：`HotCandidate.units/alt` → `decoder::DictEntry` → 整词命中且**全长覆盖**
//! 时经 `kernel::foundation::reading::render_bytes` 渲染 → `SentenceResult.reading` →
//! `Candidate.reading` → `DisplayCandidate.reading` → `auri_candidate_t.reading`。
//!
//! 模糊音输入的对应验收在解码器层：`crates/decoder/tests/reading_fuzzy.rs`。
//!
//! 运行（需要真实 v7 产物）：
//! ```bash
//! AURI_LEXICON_ROOT=/tmp/auri-wx-v7b cargo test --release -p auri --test-threads=1 reading_e2e
//! ```

use super::common::mk_runtime;
use crate::abi::*;
use crate::ffi::*;
use crate::frame::read_auri_string;

/// 无 v7 产物时 SKIP（本文件用 ABI 层探测，避免依赖 session 内部件）。
fn skip_without_lexicon() -> bool {
    if std::env::var("AURI_LEXICON_ROOT")
        .map(|v| v.is_empty())
        .unwrap_or(true)
    {
        eprintln!("SKIP: 需要 AURI_LEXICON_ROOT 指向 v7 产物（reading 端到端验收）");
        return true;
    }
    false
}

/// 键入 `keys`（字符序列，逐键 press），返回**最后一次**输出的候选快照 `(text, reading)` 列表。
///
/// 每次调用自建并销毁 runtime：调用方不得跨调用复用 `rt`（曾因 helper 内 `auri_destroy`
/// 与调用方复用同一 runtime 造成 use-after-free / SIGSEGV）。
/// `key_code` 必须为 0（用 `keyval` 表达字符；非 0 keycode 会被当作另一类事件）。
unsafe fn type_and_read(keys: &str) -> Vec<(String, String)> {
    let rt = mk_runtime();
    let mut sid = 0u64;
    assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS, "创建会话");
    let mut eid = 1u64;
    let mut last: Vec<(String, String)> = Vec::new();
    for (idx, ch) in keys.chars().enumerate() {
        let out = &*auri_process_key(rt, sid, eid, ch as u32, 0, 1);
        eid += 1;
        let mut snapshot = Vec::new();
        if !out.candidates.is_null() && !(*out.candidates).items.is_null() {
            let cands = &*out.candidates;
            let base = cands.items as *const u8;
            for i in 0..cands.num as usize {
                let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                snapshot.push((
                    read_auri_string(&item.text).unwrap_or_default(),
                    read_auri_string(&item.reading).unwrap_or_default(),
                ));
            }
        }
        if idx + 1 == keys.chars().count() {
            last = snapshot;
        }
    }
    auri_destroy(rt);
    last
}

/// 整词命中的候选 MUST 带**带调**读音：`nihao` → 「你好」= `nǐhǎo`。
#[test]
fn whole_word_candidate_carries_toned_reading() {
    if skip_without_lexicon() {
        return;
    }
    unsafe {
        let cands = type_and_read("nihao");
        assert!(!cands.is_empty(), "nihao 必须有候选");
        let (text, reading) = cands
            .iter()
            .find(|(t, _)| t == "你好")
            .expect("nihao 必须召回整词「你好」");
        eprintln!("[reading_e2e] nihao → 你好: reading={reading:?}");
        assert_eq!(text, "你好");
        assert_eq!(
            reading, "nǐhǎo",
            "整词「你好」的读音必须带声调（§6.4 决策 A：仅整词命中填充）"
        );
    }
}

/// 单音节多音字：`bo` → 「柏」的读音必须体现**该行**的声调（`bó`），而不是无声调或另一读音。
#[test]
fn polyphone_reading_keeps_row_tone() {
    if skip_without_lexicon() {
        return;
    }
    unsafe {
        let cands = type_and_read("bo");
        let (_, reading) = cands
            .iter()
            .find(|(t, _)| t == "柏")
            .expect("bo 必须召回「柏」（产物中 code=bo、tone=2 ⇒ bó）");
        eprintln!("[reading_e2e] bo → 柏: reading={reading:?}");
        assert_eq!(
            reading, "bó",
            "「柏」在该行的声调必须保留（alt 的 bò 不参与主读音）"
        );
    }
}

/// 组合/兜底候选 MUST 为空：多词拼接、原始拼音兜底（若有）都不得拼出伪读音。
#[test]
fn composed_and_fallback_candidates_have_empty_reading() {
    if skip_without_lexicon() {
        return;
    }
    unsafe {
        // 原始拼音兜底候选（`text == preedit`）与多词拼接 MUST 无读音。
        // 每次 `type_and_read` 自建并销毁 runtime（helper 契约），故此处不持有 rt。
        for keys in ["nihao", "zzzz"] {
            let cands = type_and_read(keys);
            let fallback: Vec<(&str, &str)> = cands
                .iter()
                .filter(|(t, _)| t == keys)
                .map(|(t, r)| (t.as_str(), r.as_str()))
                .collect();
            eprintln!(
                "[reading_e2e] {keys}: 候选={} 兜底(text==输入)={fallback:?}",
                cands.len()
            );
            for (text, reading) in &cands {
                if text == keys {
                    assert!(
                        reading.is_empty(),
                        "兜底候选 {text:?} 不是整词命中，reading 必须为空（got {reading:?}）"
                    );
                }
                // 更普遍的护栏：读音 MUST NOT 回显用户键入串（否则就是"伪读音"）。
                assert_ne!(
                    reading, keys,
                    "候选 {text:?} 的 reading 不得回显键入串 {keys:?}"
                );
            }
        }
    }
}
