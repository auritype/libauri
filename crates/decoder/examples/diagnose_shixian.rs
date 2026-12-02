//! P0：诊断 `shixian` / 模糊反超（Fuzzy vs Exact 同码 vs 束丢）。
//!
//! ```bash
//! cd runtime && AURI_LEXICON_ROOT=/usr/share/auritype/lexicons \
//!   cargo run -p auri-decoder --example diagnose_shixian --offline
//! ```

use auri_decoder::decode_service::DecodeEngine;
use auri_decoder::lattice::{FuzzyDecodeConfig, SentenceResult, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::candidate::MatchQuality;
use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::build_syllable_trie;
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

fn dump_lattice(label: &str, pinyin: &str, dict: &DictHandle) {
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4));
    let results = decoder.decode(pinyin, 40);
    eprintln!("\n=== lattice {label} (δ=-0.4) ===");
    eprintln!(
        "  {:<4} {:<10} {:>8} {:>8} {:>8} {:>4} {:>4} {:>5} {}",
        "i", "text", "base_lm", "channel", "fusion", "wc", "end", "fuzzy", "mq"
    );
    for (i, r) in results.iter().take(16).enumerate() {
        let mq = lattice_match_quality(r);
        eprintln!(
            "  [{i:02}] {:<10} {:>8.3} {:>8.3} {:>8.3} {:>4} {:>4} {:>5} {:?}",
            r.text,
            r.score_vector.base_lm,
            r.score_vector.channel_cost,
            r.score_vector.fusion,
            r.word_count,
            r.consumed_end,
            r.has_fuzzy_edge,
            mq
        );
    }
    if let Some(target) = target_for(pinyin) {
        classify_lattice(pinyin, target, &results);
    }
}

fn lattice_match_quality(r: &SentenceResult) -> MatchQuality {
    if r.word_count == 0 {
        MatchQuality::Raw
    } else if r.has_fuzzy_edge {
        MatchQuality::Fuzzy
    } else if matches!(
        r.source,
        kernel::foundation::candidate::CandidateSource::Correction
    ) {
        MatchQuality::Correction
    } else if matches!(
        r.source,
        kernel::foundation::candidate::CandidateSource::Jianpin
    ) {
        MatchQuality::Abbreviation
    } else {
        MatchQuality::Exact
    }
}

/// 分叉：Fuzzy 打穿 / Exact 同码互压 / 束内丢失 / OK。
fn classify_lattice(pinyin: &str, target: &str, results: &[SentenceResult]) {
    let n = pinyin.len();
    let exact_full = |r: &SentenceResult| {
        r.text == target
            && !r.has_fuzzy_edge
            && r.word_count == 1
            && r.consumed_end == n
            && !r.text.chars().any(|c| c.is_ascii_alphabetic())
    };
    let pos_target = results.iter().position(|r| r.text == target);
    let in_beam = results.iter().any(exact_full);
    eprintln!("  → {target} position: {pos_target:?} exact_full_in_beam={in_beam}");

    let verdict = if !in_beam {
        "束内丢失（词典 Exact 全长整词未进终束）"
    } else if pos_target == Some(0) {
        "OK（槽 0 = 目标 Exact）"
    } else {
        let slot0 = &results[0];
        if slot0.has_fuzzy_edge {
            "Fuzzy 打穿（槽 0 含模糊边）"
        } else if slot0.word_count == 1 && slot0.consumed_end == n {
            "Exact 同码互压（槽 0 为另一 Exact 整词）"
        } else {
            "呈现序问题（目标在束内但不在槽 0，槽 0 非 Fuzzy/同码整词）"
        }
    };
    eprintln!("  → 分类: {verdict}");
    if let (Some(pt), Some(slot0)) = (pos_target, results.first()) {
        if pt > 0 {
            eprintln!(
                "  → 对照槽0={} base_lm={:.3} channel={:.3} fusion={:.3} fuzzy={} | 目标 channel={:.3} fusion={:.3}",
                slot0.text,
                slot0.score_vector.base_lm,
                slot0.score_vector.channel_cost,
                slot0.score_vector.fusion,
                slot0.has_fuzzy_edge,
                results[pt].score_vector.channel_cost,
                results[pt].score_vector.fusion
            );
        }
    }
}

fn target_for(pinyin: &str) -> Option<&'static str> {
    match pinyin {
        "shixian" => Some("实现"),
        "fenxi" => Some("分析"),
        "shuishi" => Some("水师"),
        _ => None,
    }
}

fn dump_engine(label: &str, pinyin: &str) {
    let engine = DecodeEngine::new();
    let dir = resolve_pinyin_dict_path().expect("dict");
    engine.load_dict(dir.to_str().unwrap()).expect("load");
    let seg = SegmentedPinyin {
        preedit: pinyin.into(),
        quanpin: vec![pinyin.into()],
        jianpin: false,
    };
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        40,
        ConfigEpoch(0),
        0,
    );
    let cands = engine.decode(&req, &CoreConfig::default(), &[]);
    eprintln!("\n=== DecodeEngine {label} ===");
    eprintln!(
        "  {:<4} {:<10} {:>8} {:>4} {:>4} {}",
        "i", "text", "weight", "wc", "end", "mq"
    );
    for (i, c) in cands.iter().take(16).enumerate() {
        eprintln!(
            "  [{i:02}] {:<10} {:>8.4} {:>4} {:>4} {:?}",
            c.text, c.weight, c.word_count, c.consumed_end, c.match_quality
        );
    }
    if let Some(target) = target_for(pinyin) {
        let pos = cands.iter().position(|c| c.text == target);
        let mq = cands.first().map(|c| c.match_quality);
        eprintln!("  → {target} position: {pos:?} slot0_mq={mq:?}");
    }
}

fn main() {
    let dir = resolve_pinyin_dict_path().unwrap_or_else(|| {
        eprintln!("无词典：设置 AURI_LEXICON_ROOT（含 pinyin/manifest.json）");
        std::process::exit(2);
    });
    eprintln!("dict={}", dir.display());
    let dict = DictHandle::open(&dir).expect("open dict");

    let exact_hits = dict.query_exact("shixian", 16);
    eprintln!("\n=== exact lexicon shixian ===");
    for (i, e) in exact_hits.iter().enumerate() {
        eprintln!("  [{i:02}] {} freq={}", e.text, e.freq);
    }

    dump_lattice("shixian", "shixian", &dict);
    dump_lattice("fenxi", "fenxi", &dict);
    dump_lattice("shuishi", "shuishi", &dict);
    dump_engine("shixian", "shixian");
    dump_engine("fenxi", "fenxi");
    dump_engine("shuishi", "shuishi");
}
