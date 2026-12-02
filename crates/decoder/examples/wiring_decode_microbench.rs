//! Decode-path companion to `auri-lexical`'s `v8_wiring_microbench`.
//!
//! ```bash
//! AURI_LEXICON_ROOT=runtime/data/lexicons \
//!   cargo run --release -p auri-decoder --example wiring_decode_microbench
//! ```

use std::time::Instant;

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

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

fn percentiles(mut ms: Vec<f64>) -> (f64, f64, f64) {
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
    (at(0.50), at(0.95), at(0.99))
}

fn measure(engine: &DecodeEngine, cfg: &CoreConfig, input: &str, iters: usize) -> (f64, f64, f64) {
    let req = request(input, 9);
    for _ in 0..30 {
        let _ = engine.decode(&req, cfg, &[]);
    }
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let out = engine.decode(&req, cfg, &[]);
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(!out.is_empty(), "{input} empty");
    }
    percentiles(times)
}

fn main() {
    let path = resolve_pinyin_dict_path().expect("AURI_LEXICON_ROOT / runtime data lexicon");
    let engine = DecodeEngine::new();
    engine
        .load_dict(path.to_str().unwrap())
        .expect("load dict");
    let cfg = CoreConfig::default();
    println!("lexicon={}", path.display());
    println!("== decode (DecodeEngine, limit=9, warm) ==");
    println!("| input | P50(ms) | P95(ms) | P99(ms) |");
    println!("|---|---:|---:|---:|");
    for input in ["n", "guo", "shi", "yi", "nihao", "zhongguo"] {
        let (p50, p95, p99) = measure(&engine, &cfg, input, 200);
        println!("| {input} | {p50:.3} | {p95:.3} | {p99:.3} |");
    }
}
