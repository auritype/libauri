//! V8 wiring microbench: measure the three open perf gaps from the handoff.
//!
//! ```bash
//! AURI_LEXICON_ROOT=runtime/data/lexicons \
//!   cargo run --release -p auri-lexical --example v8_wiring_microbench
//! ```
//!
//! Reports (warm process, production segment):
//! 1. `query_prefix_filtered` — L1-style scans (budget 8192)
//! 2. long-prefix HotCache miss — first `query_prefix` on unseen keys
//! 3. exact Top-128 cold vs warm (`exact_cache`)

use std::path::PathBuf;
use std::time::{Duration, Instant};

use auri_lexical::dict_handle::{
    clear_dict_cache, is_release_root, resolve_pinyin_dict_path, DictHandle,
};
use auri_lexical::hot_cache::LexicalWindowPolicy;

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .map(|p| {
            if is_release_root(&p) {
                p
            } else if is_release_root(&p.join("pinyin")) {
                p.join("pinyin")
            } else {
                p
            }
        })
        .or_else(resolve_pinyin_dict_path)
        .expect("pass lexicon root or set AURI_LEXICON_ROOT");
    clear_dict_cache();
    let dict = DictHandle::open_uncached(&root).expect("open lexicon");
    println!("lexicon={}", root.display());
    println!("entries={}", dict.entry_count());
    println!(
        "filtered_scan_budget={}",
        LexicalWindowPolicy::DEFAULT.filtered_scan_budget
    );
    println!();

    section_filtered(&dict);
    section_prefix_completion_sidecar(&dict);
    section_prefix_miss(&dict);
    section_exact(&root);
}

fn section_prefix_completion_sidecar(dict: &DictHandle) {
    println!("== [1b] ROW3 prefix-completion side-car (gaoxing n=2, soft-cap 1024) ==");
    let stats = bench(20, || {
        dict.query_prefix_filtered_capped("gaoxing", 2, 1024, |py, text, _| {
            py.len() > "gaoxing".len()
                && py.starts_with("gaoxing")
                && py.len() - "gaoxing".len() <= 12
                && text.chars().count() <= 8
        })
        .len()
    });
    let hits = dict.query_prefix_filtered_capped("gaoxing", 2, 1024, |py, text, _| {
        py.len() > "gaoxing".len()
            && py.starts_with("gaoxing")
            && py.len() - "gaoxing".len() <= 12
            && text.chars().count() <= 8
    });
    println!(
        "  prefix=gaoxing n=2 soft_cap=1024 hits={:<3}  p50={:>8}  p95={:>8}  mean={:>8}",
        hits.len(),
        fmt(stats.p50),
        fmt(stats.p95),
        fmt(stats.mean)
    );
    for h in &hits {
        println!("    {}  py={}  freq={}", h.text, h.pinyin, h.freq);
    }
    println!();
}

fn section_filtered(dict: &DictHandle) {
    println!("== [1] query_prefix_filtered (L1-style, keep chars>=2) ==");
    let cases: &[(&str, usize)] = &[
        ("n", 24),
        ("j", 24),
        ("z", 24),
        ("zh", 24),
        ("x", 16),
        ("b", 16),
    ];
    for &(prefix, n) in cases {
        // Cold-ish: unique keep closure each time; cache is not used for filtered.
        let stats = bench(12, || {
            dict.query_prefix_filtered(prefix, n, |_, t, _| t.chars().count() >= 2)
                .len()
        });
        let hit = dict.query_prefix_filtered(prefix, n, |_, t, _| t.chars().count() >= 2);
        println!(
            "  prefix={prefix:<2} n={n:<3} hits={:<3}  p50={:>8}  p95={:>8}  mean={:>8}",
            hit.len(),
            fmt(stats.p50),
            fmt(stats.p95),
            fmt(stats.mean)
        );
    }
    // Worst: keep almost nothing so the walk hits the row budget.
    let stats = bench(6, || {
        dict.query_prefix_filtered("n", 8, |py, t, _| {
            t.chars().count() >= 2 && py.ends_with("zzzz")
        })
        .len()
    });
    let (_empty, scan) = dict.query_prefix_filtered_stats("n", 8, |py, t, _| {
        t.chars().count() >= 2 && py.ends_with("zzzz")
    });
    println!(
        "  prefix=n  keep=reject-all (budget walk)  p50={:>8}  p95={:>8}  mean={:>8}",
        fmt(stats.p50),
        fmt(stats.p95),
        fmt(stats.mean)
    );
    println!(
        "    scan: logical={} keep_called={} keep_accepted={} views={} materialized={}",
        scan.logical_rows_scanned,
        scan.keep_called,
        scan.keep_accepted,
        scan.views_decoded,
        scan.candidates_materialized
    );
    println!();
}

fn section_prefix_miss(dict: &DictHandle) {
    println!("== [2] long-prefix HotCache miss (first hit per key) ==");
    // Touch the segment so cold below is cache-miss, not major-fault dominated.
    let _ = dict.query_prefix("a", 8);
    // Distinct keys so each call is a miss; warm = repeat last key.
    let keys = [
        "zh",
        "zho",
        "zhon",
        "zhong",
        "zhongh",
        "zhonghu",
        "zhonghua",
        "zhonghuar",
        "zhonghuare",
        "zhonghuaren",
        "beijingdaxue",
        "qinghuadaxue",
        "renminzhengfu",
    ];
    for key in keys {
        let cold = once(|| dict.query_prefix(key, 32).len());
        let warm = bench(20, || dict.query_prefix(key, 32).len());
        println!(
            "  key={key:<14} hits={:<4}  cold={:>8}  warm_p50={:>8}",
            dict.query_prefix(key, 32).len(),
            fmt(cold),
            fmt(warm.p50)
        );
    }
    println!();
}

fn section_exact(root: &std::path::Path) {
    println!("== [3] exact Top-128 cold vs warm (open cost excluded) ==");
    let codes = ["guo", "shi", "yi", "de", "le", "wo", "ni", "ta"];
    for code in codes {
        clear_dict_cache();
        let dict = DictHandle::open_uncached(root).expect("reopen");
        // Touch an unrelated key so the first sample is query-cold, not mmap-cold.
        let _ = dict.query_exact("abcxyz", 1);
        let cold = once(|| dict.query_exact(code, 128).len());
        let warm = bench(40, || dict.query_exact(code, 128).len());
        // Lattice often asks exact 128 three times for the same syllable in one decode.
        clear_dict_cache();
        let d3 = DictHandle::open_uncached(root).expect("reopen");
        let _ = d3.query_exact("abcxyz", 1);
        let triple_from_cold = {
            let t = Instant::now();
            let _ = d3.query_exact(code, 128);
            let _ = d3.query_exact(code, 128);
            std::hint::black_box(d3.query_exact(code, 128).len());
            t.elapsed()
        };
        let triple_warm = bench(20, || {
            let _ = dict.query_exact(code, 128);
            let _ = dict.query_exact(code, 128);
            dict.query_exact(code, 128).len()
        });
        println!(
            "  {code:<4} hits={:<4}  cold1={:>8}  warm1={:>8}  cold3={:>8}  warm3={:>8}",
            dict.query_exact(code, 128).len(),
            fmt(cold),
            fmt(warm.p50),
            fmt(triple_from_cold),
            fmt(triple_warm.p50)
        );
    }
    println!();
    println!(
        "note: cold3 ≈ cold1+2×warm1 if exact_cache works; warm3 ≈ 3×warm1"
    );
}

struct Stats {
    p50: Duration,
    p95: Duration,
    mean: Duration,
}

fn bench(iters: usize, mut f: impl FnMut() -> usize) -> Stats {
    let mut samples = Vec::with_capacity(iters);
    // warmup
    for _ in 0..3 {
        let _ = f();
    }
    let mut acc = 0usize;
    for _ in 0..iters {
        let t = Instant::now();
        acc ^= f();
        samples.push(t.elapsed());
    }
    std::hint::black_box(acc);
    samples.sort_unstable();
    let sum: Duration = samples.iter().sum();
    Stats {
        p50: samples[samples.len() / 2],
        p95: samples[(samples.len() * 95) / 100],
        mean: sum / samples.len() as u32,
    }
}

fn once(f: impl FnOnce() -> usize) -> Duration {
    let t = Instant::now();
    std::hint::black_box(f());
    t.elapsed()
}

fn fmt(d: Duration) -> String {
    let us = d.as_secs_f64() * 1_000_000.0;
    if us >= 1000.0 {
        format!("{:.2}ms", us / 1000.0)
    } else {
        format!("{us:.1}µs")
    }
}
