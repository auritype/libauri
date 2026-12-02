//! RFC §5.9 用户词典规模惩罚金标（Promote **关** 通道）。
//!
//! 默认 `user_dict_size_penalty=false`；本文件在显式开启下验收可达性、单调性与
//! 相对静态 Top-1 的竞争。Promote 开见 kernel scheduler 单测。

use std::sync::Arc;

use auri_decoder::delta::DeltaLayer;
use auri_decoder::lattice::{DecodeConfig, SentenceResult, ViterbiDecoder};
use auri_decoder::user_size_penalty_log;
use auri_lexical::dict_handle::DictHandle;
use auri_lexical::LexEntry;
use kernel::foundation::syllables::{build_syllable_trie, split_syllables, SyllableTrie};

fn trie() -> SyllableTrie {
    build_syllable_trie()
}

fn build_dict(rows: &[(&str, &str, u16)]) -> Arc<DictHandle> {
    let t = trie();
    let entries: Vec<LexEntry> = rows
        .iter()
        .map(|(pinyin, text, freq)| {
            let lens: Vec<usize> = split_syllables(&t, pinyin)
                .iter()
                .map(|s| s.len())
                .collect();
            LexEntry::new(*pinyin, *text, *freq).with_syllables(&lens)
        })
        .collect();
    DictHandle::from_entries(entries).unwrap()
}

fn pad_delta(delta: &mut DeltaLayer, n_extra: usize) {
    for i in 0..n_extra {
        delta.insert(format!("pad{i}"), format!("垫{i}"), 100u32);
    }
}

fn decode_on(
    dict: &DictHandle,
    delta: &DeltaLayer,
    pinyin: &str,
    penalty: bool,
) -> Vec<SentenceResult> {
    let t = trie();
    ViterbiDecoder::new(dict, &t)
        .with_config(DecodeConfig {
            user_dict_size_penalty: penalty,
            ..DecodeConfig::default()
        })
        .with_delta(delta)
        .decode(pinyin, 16)
}

fn score_of(results: &[SentenceResult], text: &str) -> Option<f64> {
    results.iter().find(|r| r.text == text).map(|r| r.score)
}

#[test]
fn gate_empty_dict_delta_zero() {
    let dict = build_dict(&[("ta", "他", 52508)]);
    let t = trie();
    let d = ViterbiDecoder::new(dict.as_ref(), &t).with_config(DecodeConfig {
        user_dict_size_penalty: true,
        ..DecodeConfig::default()
    });
    assert_eq!(d.user_size_penalty_delta(), 0.0);
    assert_eq!(d.apply_user_size_penalty(true, -1.77), -1.77);
}

#[test]
fn gate_single_user_word_reachable_with_penalty() {
    let dict = build_dict(&[
        ("nihao", "你好", 9500),
        ("ni", "你", 14000),
        ("hao", "好", 10000),
    ]);
    let mut delta = DeltaLayer::new();
    delta.insert("nihao", "泥壕", 50u32);
    let on = decode_on(dict.as_ref(), &delta, "nihao", true);
    assert!(
        on.iter().any(|r| r.text == "泥壕"),
        "N=1 施罚后用户词仍须可达: {:?}",
        on.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let off = decode_on(dict.as_ref(), &delta, "nihao", false);
    let on_s = score_of(&on, "泥壕").unwrap();
    let off_s = score_of(&off, "泥壕").unwrap();
    assert!(
        on_s < off_s - 0.3,
        "单条惩罚应可见 off={off_s} on={on_s} (Δ≈0.42)"
    );
}

#[test]
fn gate_small_dict_competes_with_static() {
    let dict = build_dict(&[
        ("ceshi", "测试", 50_000),
        ("ce", "测", 20_000),
        ("shi", "试", 20_000),
    ]);
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    pad_delta(&mut delta, 9); // N=10
    let on = decode_on(dict.as_ref(), &delta, "ceshi", true);
    assert_eq!(on[0].text, "测试", "小库导入不得压过静态高频 Top-1");
    assert!(on.iter().any(|r| r.text == "策士"), "导入词仍须在候选中");
}

#[test]
fn gate_scores_fall_monotonically_with_n() {
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let mut scores = Vec::new();
    for n in [1usize, 10, 100, 1000] {
        let mut delta = DeltaLayer::new();
        delta.insert("ceshi", "策士", 100u32);
        pad_delta(&mut delta, n.saturating_sub(1));
        assert_eq!(delta.len(), n);
        let on = decode_on(dict.as_ref(), &delta, "ceshi", true);
        scores.push(score_of(&on, "策士").expect("reachable"));
    }
    for w in scores.windows(2) {
        assert!(w[1] < w[0] - 0.5, "N 增大分数应明显下降: {scores:?}");
    }
}

#[test]
fn gate_large_n_user_still_reachable_static_stays_top1() {
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    pad_delta(&mut delta, 999); // N=1000
    let on = decode_on(dict.as_ref(), &delta, "ceshi", true);
    assert_eq!(on[0].text, "测试");
    assert!(
        on.iter().any(|r| r.text == "策士"),
        "N=1000 不得无故丢失用户词"
    );
}

#[test]
fn gate_huge_n_exact_user_still_reachable() {
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    // 极大库代理（5000）；完整 20000 的 Δ 量级单独断言。
    pad_delta(&mut delta, 4_999);
    assert_eq!(delta.len(), 5_000);
    let on = decode_on(dict.as_ref(), &delta, "ceshi", true);
    assert!(on.iter().any(|r| r.text == "策士"), "大库精确用户词可达");
    assert_eq!(on[0].text, "测试");
    let d20k = user_size_penalty_log(0.6, 20_000);
    assert!((d20k - 5.94).abs() < 0.05, "N=20000 Δ≈5.94 got {d20k}");
}

#[test]
fn gate_n28_delta_near_two() {
    let d = user_size_penalty_log(0.6, 27);
    assert!((d - 2.0).abs() < 0.02, "加成对消点 N≈27 → Δ≈2 got {d}");
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    pad_delta(&mut delta, 26);
    let off = decode_on(dict.as_ref(), &delta, "ceshi", false);
    let on = decode_on(dict.as_ref(), &delta, "ceshi", true);
    let drop = score_of(&off, "策士").unwrap() - score_of(&on, "策士").unwrap();
    assert!(
        drop > 1.5 && drop < 3.5,
        "N≈27 时用户分下降应接近 2 量级，实际 drop={drop}"
    );
}

#[test]
fn gate_path_k_user_edges_accumulate_k_deltas() {
    let dict = build_dict(&[("ta", "他", 100)]);
    let t = trie();
    let d = ViterbiDecoder::new(dict.as_ref(), &t)
        .with_config(DecodeConfig {
            user_dict_size_penalty: true,
            ..DecodeConfig::default()
        })
        .with_user_size_penalty_n(1000);
    let delta = d.user_size_penalty_delta();
    let once = d.apply_user_size_penalty(true, 0.0);
    let twice = d.apply_user_size_penalty(true, once);
    assert!((once + delta).abs() < 1e-12);
    assert!((twice + 2.0 * delta).abs() < 1e-12);
}

#[test]
fn gate_penalty_does_not_mutate_delta_weights() {
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    let before = delta.upserts();
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let _ = decode_on(dict.as_ref(), &delta, "ceshi", true);
    assert_eq!(delta.upserts(), before, "惩罚不得写回 delta weight");
}

/// 大库 + 高权用户同音：惩罚开护静态 Top-1；关则用户名次不得差于开。
#[test]
fn gate_homophone_competition_penalty_protects_static() {
    let dict = build_dict(&[("ta", "他", 52_508), ("ta", "她", 40_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ta", "牠", 50_000u32);
    pad_delta(&mut delta, 9_999); // N=10000
    let off = decode_on(dict.as_ref(), &delta, "ta", false);
    let on = decode_on(dict.as_ref(), &delta, "ta", true);
    assert_eq!(
        on[0].text,
        "他",
        "惩罚开须 Top-1=他，top={:?}",
        on.iter()
            .take(5)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
    let pos_off = off.iter().position(|r| r.text == "牠").expect("关：牠可达");
    let pos_on = on.iter().position(|r| r.text == "牠");
    if let Some(p) = pos_on {
        assert!(pos_off <= p, "关惩罚后牠名次不得更差 off={pos_off} on={p}");
    }
    assert!(pos_off < 8, "关惩罚：高权牠须进前 8，否则探针无效");
}

/// 单字用户词（导入路径允许）必须作为静态单字档的补充出现；
/// 静态首位仍归静态词，用户词按分数插入其后。
#[test]
fn gate_user_single_char_supplements_static_atomic_window() {
    let dict = build_dict(&[("ta", "他", 52_508), ("ta", "她", 40_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ta", "牠", 50_000u32);
    let off = decode_on(dict.as_ref(), &delta, "ta", false);
    assert_eq!(off[0].text, "他", "静态首位不得被用户单字抢走");
    assert!(
        off.iter().any(|r| r.text == "牠"),
        "用户单字必须在单字 Atomic 主窗可达: {:?}",
        off.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(
        off.iter().any(|r| r.text == "她"),
        "静态同音字不得被用户补充挤掉"
    );
}

#[test]
fn gate_disabled_is_stable() {
    let dict = build_dict(&[("ceshi", "测试", 50_000)]);
    let mut delta = DeltaLayer::new();
    delta.insert("ceshi", "策士", 100u32);
    pad_delta(&mut delta, 100);
    let a = decode_on(dict.as_ref(), &delta, "ceshi", false);
    let b = decode_on(dict.as_ref(), &delta, "ceshi", false);
    assert_eq!(
        a.iter()
            .map(|r| (r.text.as_str(), r.score.to_bits()))
            .collect::<Vec<_>>(),
        b.iter()
            .map(|r| (r.text.as_str(), r.score.to_bits()))
            .collect::<Vec<_>>(),
    );
}
