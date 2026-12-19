//! 短按键延迟基线：对齐 `character` p50 ≤ 0.43ms / p95 ≤ 0.90ms。
//!
//! 口径是**生产 `DecodeEngine` 路径**（不是裸 `ViterbiDecoder`）：单字母、单音节
//! 各 300 次，候选上限 9；另报告 2 音节词的逐键序列（第 1 个字母到最后一个字母），
//! 用于区分“字符级基线”和“整词一次性解码”。
//!
//! ```bash
//! AURI_LEXICON_ROOT=$PWD/data/lexicons cargo test --release -p auri-decoder \
//!   --test short_key_latency -- --ignored --test-threads=1 --nocapture
//! ```

use std::time::Instant;

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

const CHARACTER_P50_MS: f64 = 0.43;
const CHARACTER_P95_MS: f64 = 0.90;
/// 早期预警（不判失败）：实测最好 P50≈0.22 / P95≈0.25，超过这个软线说明
/// 已经出现可见回退，即使还没撞到 0.43/0.90 的硬门禁。
const SOFT_P50_MS: f64 = 0.30;
const SOFT_P95_MS: f64 = 0.50;

fn request(preedit: &str, limit: u32) -> DecodeRequest {
    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: preedit.chars().count() == 1,
    };
    DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        limit,
        ConfigEpoch(0),
        0,
    )
}

fn percentiles(mut values: Vec<f64>) -> (f64, f64, f64, f64) {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    (at(0.50), at(0.95), at(0.99), *values.last().unwrap())
}

fn measure(
    engine: &DecodeEngine,
    cfg: &CoreConfig,
    input: &str,
    limit: u32,
    iterations: usize,
) -> (f64, f64, f64, f64) {
    let req = request(input, limit);
    for _ in 0..20 {
        let _ = engine.decode(&req, cfg, &[]);
    }
    let mut times = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let out = engine.decode(&req, cfg, &[]);
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(!out.is_empty(), "{input} 必须返回候选");
    }
    percentiles(times)
}

#[test]
#[ignore = "短按键延迟基准：需词库 + --ignored --test-threads=1"]
fn short_key_character_latency_aligned() {
    let Some(path) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(path.to_str().unwrap()).expect("load dict");
    let cfg = CoreConfig::default();

    println!("\n| 类别 | 输入 | P50(ms) | P95(ms) | P99(ms) | max(ms) |");
    println!("|---|---|---:|---:|---:|---:|");

    let mut character_p50 = 0.0_f64;
    let mut character_p95 = 0.0_f64;
    for input in ["n", "w", "z", "s"] {
        let (p50, p95, p99, max) = measure(&engine, &cfg, input, 9, 300);
        character_p50 = character_p50.max(p50);
        character_p95 = character_p95.max(p95);
        println!("| 单字母 | {input} | {p50:.3} | {p95:.3} | {p99:.3} | {max:.3} |");
    }
    for input in ["ni", "shi", "zhong", "guo"] {
        let (p50, p95, p99, max) = measure(&engine, &cfg, input, 9, 300);
        character_p50 = character_p50.max(p50);
        character_p95 = character_p95.max(p95);
        println!("| 单音节 | {input} | {p50:.3} | {p95:.3} | {p99:.3} | {max:.3} |");
    }

    // 2 音节词的逐键序列：报告用，不是 character 基线的一部分。
    let mut per_key = Vec::new();
    for word in ["nihao", "shishi", "zhongguo", "beijing"] {
        let prefixes: Vec<String> = (1..=word.len()).map(|i| word[..i].to_string()).collect();
        for _ in 0..5 {
            for prefix in &prefixes {
                let _ = engine.decode(&request(prefix, 9), &cfg, &[]);
            }
        }
        for _ in 0..100 {
            for prefix in &prefixes {
                let t0 = Instant::now();
                let out = engine.decode(&request(prefix, 9), &cfg, &[]);
                per_key.push(t0.elapsed().as_secs_f64() * 1000.0);
                assert!(!out.is_empty(), "{prefix} 必须返回候选");
            }
        }
    }
    // 质量钉：短束宽不能把 `shishi` 的「试」或 `beijing` 的「北京」挤掉。
    // 基线随词库代次更新（lexicons-v20261218）：`shishi` 双字词频序前移，
    // 「适时/时时/事事」进入前 9，「试」仍须在窗内（质量钉的本意不变）。
    let shishi: Vec<String> = engine
        .decode(&request("shishi", 9), &cfg, &[])
        .into_iter()
        .take(9)
        .map(|c| c.text)
        .collect();
    assert_eq!(
        shishi,
        vec!["试试", "事实", "实施", "实时", "逝世", "适时", "时时", "事事", "试"]
    );
    let beijing: Vec<String> = engine
        .decode(&request("beijing", 9), &cfg, &[])
        .into_iter()
        .take(9)
        .map(|c| c.text)
        .collect();
    assert_eq!(
        beijing,
        vec!["北京", "背景", "北境", "倍径", "倍镜", "被禁", "北进", "北", "被"]
    );

    let (seq_p50, seq_p95, seq_p99, seq_max) = percentiles(per_key);
    println!(
        "| 2 音节逐键 | 4 词 × 100 | {seq_p50:.3} | {seq_p95:.3} | {seq_p99:.3} | {seq_max:.3} |"
    );

    println!(
        "\ncharacter 最坏 P50={character_p50:.3}ms / P95={character_p95:.3}ms \
         （基线 {CHARACTER_P50_MS:.2} / {CHARACTER_P95_MS:.2}ms）"
    );
    assert!(
        character_p50 <= CHARACTER_P50_MS,
        "单字母/单音节 P50 {character_p50:.3}ms > 基线 {CHARACTER_P50_MS:.2}ms"
    );
    assert!(
        character_p95 <= CHARACTER_P95_MS,
        "单字母/单音节 P95 {character_p95:.3}ms > 基线 {CHARACTER_P95_MS:.2}ms"
    );
    if character_p50 > SOFT_P50_MS || character_p95 > SOFT_P95_MS {
        eprintln!(
            "WARN: 短按键出现回退趋势：P50={character_p50:.3}ms (soft {SOFT_P50_MS:.2}) /              P95={character_p95:.3}ms (soft {SOFT_P95_MS:.2})；硬门禁仍为              {CHARACTER_P50_MS:.2}/{CHARACTER_P95_MS:.2}"
        );
    }
}
