//! 贝叶斯信道 + Exact Anchor 回归（真实词库）。
//!
//! 分数域断言加载仓内夹具 `tests/fixtures/channel-cost-v1.txt`
//!（`AURI_CHANNEL_COST` 可改指产品资产）。
//!（非 `from_legacy_penalty(-0.4)`），验证「不只靠 Exact Anchor 位次」。
//!
//! ```bash
//! AURI_LEXICON_ROOT=/usr/share/auritype/lexicons \
//!   cargo test --release -p auri-decoder --test channel_exact_anchor -- --nocapture --test-threads=1
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use auri_decoder::channel::PhoneticCostMatrix;
use auri_decoder::decode_service::DecodeEngine;
use auri_decoder::lattice::{AbbrevDecodeConfig, FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::candidate::MatchQuality;
use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

/// holdout / 验收共用的分数域最小分差。
const SCORE_MARGIN: f64 = 0.1;

fn open_dict() -> Option<Arc<DictHandle>> {
    let dir = resolve_pinyin_dict_path()?;
    Some(DictHandle::open(&dir).expect("open dict"))
}

fn channel_asset_path() -> PathBuf {
    std::env::var("AURI_CHANNEL_COST").map(PathBuf::from).unwrap_or_else(|_| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/channel-cost-v1.txt")
    })
}

fn load_calibrated_costs() -> PhoneticCostMatrix {
    let path = channel_asset_path();
    PhoneticCostMatrix::load(path.to_str().unwrap())
        .unwrap_or_else(|e| panic!("加载校准资产 {}: {e}", path.display()))
}

fn mk_asset_decoder<'a>(
    dict: &'a DictHandle,
    trie: &'a SyllableTrie,
    matcher: &'a FuzzyMatcher,
) -> ViterbiDecoder<'a> {
    ViterbiDecoder::new(dict, trie)
        .with_fuzzy(FuzzyDecodeConfig {
            matcher,
            costs: load_calibrated_costs(),
        })
        .with_abbreviation(AbbrevDecodeConfig::default())
}

fn decode_req(preedit: &str) -> DecodeRequest {
    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: false,
    };
    DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        40,
        ConfigEpoch(0),
        0,
    )
}

#[test]
fn shixian_exact_implements_is_slot0() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4))
        .with_abbreviation(AbbrevDecodeConfig::default());
    let results = decoder.decode("shixian", 40);
    let top: Vec<&str> = results.iter().take(8).map(|r| r.text.as_str()).collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("实现"),
        "shixian 槽 0 应为「实现」，got {top:?}"
    );
    let hit = &results[0];
    assert!(!hit.has_fuzzy_edge);
    assert_eq!(hit.word_count, 1);
    assert_eq!(hit.score_vector.channel_cost, 0.0);
    if let Some(fi) = results
        .iter()
        .position(|r| r.has_fuzzy_edge && r.word_count == 1)
    {
        assert!(fi > 0, "模糊词不得占槽 0: {top:?}");
        assert!(
            results[fi].score_vector.channel_cost > 0.0,
            "模糊路径须有正信道代价"
        );
    }
}

/// Layer C1 收口：词典存在 Exact 全长整词时，终结果集须含至少一条
/// `!has_fuzzy_edge ∧ word_count==1`（不得仅靠 Fuzzy 打穿后「看起来像」）。
#[test]
fn exact_full_coverage_present_when_dict_has_word() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_asset_decoder(&*dict, &trie, &matcher);
    for (input, expect) in [("shixian", "实现"), ("fenxi", "分析")] {
        assert!(
            dict.query_exact(input, 32)
                .iter()
                .any(|c| c.text == expect),
            "词库须含 {input}→{expect}"
        );
        let results = decoder.decode(input, 40);
        let top: Vec<&str> = results.iter().take(12).map(|r| r.text.as_str()).collect();
        assert!(
            results
                .iter()
                .any(|r| { r.text == expect && !r.has_fuzzy_edge && r.word_count == 1 }),
            "{input}: Exact 全覆盖「{expect}」须出现在终结果集: {top:?}"
        );
    }
}

#[test]
fn shixian_decode_engine_match_quality_exact() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let cands = engine.decode(&decode_req("shixian"), &CoreConfig::default(), &[]);
    let top: Vec<&str> = cands.iter().take(8).map(|c| c.text.as_str()).collect();
    assert_eq!(
        cands.first().map(|c| c.text.as_str()),
        Some("实现"),
        "DecodeEngine shixian 槽 0=实现，got {top:?}"
    );
    assert_eq!(cands[0].match_quality, MatchQuality::Exact);
}

/// 校准资产 + 真实词库：`fenxi` 上「分析」相对「枫溪」分数域成立（margin≥0.1）。
#[test]
fn fenxi_score_domain_with_calibrated_asset() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    assert!(
        dict.query_exact("fenxi", 32)
            .iter()
            .any(|c| c.text == "分析"),
        "词库须含 fenxi→分析"
    );
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_asset_decoder(&*dict, &trie, &matcher);
    let results = decoder.decode("fenxi", 40);
    let top: Vec<_> = results
        .iter()
        .take(16)
        .map(|r| {
            format!(
                "{}(s={:.3},ch={:.2},f={})",
                r.text, r.score, r.score_vector.channel_cost, r.has_fuzzy_edge
            )
        })
        .collect();

    let ie = results
        .iter()
        .position(|r| r.text == "分析")
        .unwrap_or_else(|| panic!("须召回「分析」: {top:?}"));
    let iz = results
        .iter()
        .position(|r| r.text == "枫溪")
        .unwrap_or_else(|| panic!("须召回模糊「枫溪」: {top:?}"));
    assert!(ie < iz, "位次：分析@{ie} 应在 枫溪@{iz} 前: {top:?}");
    assert!(!results[ie].has_fuzzy_edge);
    assert!(results[iz].has_fuzzy_edge);
    assert!(
        results[ie].score_vector.channel_cost <= 1e-6,
        "Exact 信道税应为 0"
    );
    assert!(
        results[iz].score_vector.channel_cost > 0.0,
        "Fuzzy 须有正信道税"
    );
    let delta = results[ie].score - results[iz].score;
    assert!(
        delta + 1e-9 >= SCORE_MARGIN,
        "分数域：score(分析)-score(枫溪)={delta:.4} 须 ≥ {SCORE_MARGIN}（加载校准资产后）: {top:?}"
    );
}

/// 校准资产 + 真实词库：`shixian` 槽 0=实现，信道税 0；模糊整词不得分更高。
#[test]
fn shixian_score_domain_with_calibrated_asset() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_asset_decoder(&*dict, &trie, &matcher);
    let results = decoder.decode("shixian", 40);
    let top: Vec<&str> = results.iter().take(8).map(|r| r.text.as_str()).collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("实现"),
        "校准资产下 shixian 槽 0=实现，got {top:?}"
    );
    assert!(!results[0].has_fuzzy_edge);
    assert_eq!(results[0].score_vector.channel_cost, 0.0);

    for r in results
        .iter()
        .filter(|r| r.has_fuzzy_edge && r.word_count == 1)
    {
        let delta = results[0].score - r.score;
        assert!(
            delta + 1e-9 >= SCORE_MARGIN,
            "模糊「{}」不得在分数上追上「实现」: Δ={delta:.4} top={top:?}",
            r.text
        );
        assert!(r.score_vector.channel_cost > 0.0);
    }
}

/// DecodeEngine 经 `channel_cost_path` 加载资产后，fenxi 分数域仍成立。
#[test]
fn fenxi_decode_engine_loads_channel_cost_path() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let asset = channel_asset_path();
    assert!(asset.is_file(), "缺校准资产 {}", asset.display());

    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");

    let mut cfg = CoreConfig::default();
    cfg.channel_cost_path = asset.to_string_lossy().into_owned();
    engine.apply_config(&cfg);

    let cands = engine.decode(&decode_req("fenxi"), &cfg, &[]);
    let top: Vec<&str> = cands.iter().take(12).map(|c| c.text.as_str()).collect();
    let ie = cands
        .iter()
        .position(|c| c.text == "分析")
        .unwrap_or_else(|| panic!("须召回分析: {top:?}"));
    let iz = cands
        .iter()
        .position(|c| c.text == "枫溪")
        .unwrap_or_else(|| panic!("须召回枫溪: {top:?}"));
    assert!(ie < iz, "Engine 位次 分析@{ie} < 枫溪@{iz}: {top:?}");
    assert_eq!(cands[ie].match_quality, MatchQuality::Exact);
    assert_eq!(cands[iz].match_quality, MatchQuality::Fuzzy);
    let delta = cands[ie].weight as f64 - cands[iz].weight as f64;
    assert!(
        delta + 1e-9 >= SCORE_MARGIN,
        "Engine 分数域 weight(分析)-weight(枫溪)={delta:.4} 须 ≥ {SCORE_MARGIN}: {top:?}"
    );
}

/// 关闭模糊时，加载信道资产后槽 0 仍为 Exact「实现」。
#[test]
fn fuzzy_off_slot0_stable_with_channel_asset_loaded() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let asset = channel_asset_path();
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load");

    let mut off = CoreConfig::default();
    off.fuzzy_enabled = false;
    off.channel_cost_path = asset.to_string_lossy().into_owned();

    let mut on = off.clone();
    on.fuzzy_enabled = true;

    engine.apply_config(&off);
    let cands_off = engine.decode(&decode_req("shixian"), &off, &[]);
    assert_eq!(
        cands_off.first().map(|c| c.text.as_str()),
        Some("实现"),
        "fuzzy off + 资产加载：槽 0 仍为实现"
    );
    assert_eq!(cands_off[0].match_quality, MatchQuality::Exact);

    engine.apply_config(&on);
    let cands_on = engine.decode(&decode_req("shixian"), &on, &[]);
    assert_eq!(
        cands_on.first().map(|c| c.text.as_str()),
        Some("实现"),
        "fuzzy on + 资产：槽 0 仍为实现"
    );

    // 关模糊：空路径（兼容回退）与校准资产的呈现序须一致（信道表不参与 Exact）。
    let mut bare = off.clone();
    bare.channel_cost_path.clear();
    engine.apply_config(&bare);
    let cands_bare = engine.decode(&decode_req("shixian"), &bare, &[]);
    let left: Vec<&str> = cands_off.iter().take(8).map(|c| c.text.as_str()).collect();
    let right: Vec<&str> = cands_bare.iter().take(8).map(|c| c.text.as_str()).collect();
    assert_eq!(left, right, "fuzzy off：资产 vs 空路径 Top-8 须一致");
}
