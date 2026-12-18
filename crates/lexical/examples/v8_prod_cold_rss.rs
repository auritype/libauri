//! Production cold-start RSS gate (V8 AURILEX via [`DictHandle::open_uncached`]).
//!
//! Replaces the retired v7 A2 / `rss_v63` probe. Measures `/proc/self/smaps_rollup`
//! Rss / Anonymous deltas for the **lexical open path** used by the IME (mmap +
//! RankHot `WILLNEED` prefetch + empty HotCache), then one cheap first-screen query.
//!
//! ```text
//! cargo run --release -p auri-lexical --example v8_prod_cold_rss -- <lexicon_root>
//! AURI_LEXICON_ROOT=runtime/data/lexicons cargo run --release -p auri-lexical --example v8_prod_cold_rss
//! ```
//!
//! Prints `COLD RSS OK` on success. Budgets (override with env):
//! - `AURI_COLD_RSS_ANON_MAX_MB`  (default 2)  — private anonymous growth after open+first query
//! - `AURI_COLD_RSS_TOTAL_MAX_MB` (default 10) — total Rss growth (file pages may appear; report+cap)
//!
//! Linux-only (`smaps_rollup`). Elsewhere exits 0 with `COLD RSS SKIP`.

use std::path::PathBuf;
use std::process::ExitCode;

use auri_lexical::dict_handle::{clear_dict_cache, DictHandle};

#[derive(Clone, Copy, Default)]
struct Mem {
    rss_kib: u64,
    anon_kib: u64,
}

fn mem() -> Mem {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let field = |name: &str| {
        s.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    Mem {
        rss_kib: field("Rss:"),
        anon_kib: field("Anonymous:"),
    }
}

fn env_mb(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() -> ExitCode {
    if !cfg!(target_os = "linux") {
        println!("COLD RSS SKIP (non-linux)");
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("COLD RSS FAIL: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let root = std::env::args()
        .nth(1)
        .or_else(|| {
            std::env::var("AURI_LEXICON_ROOT")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .map(PathBuf::from)
        .ok_or("usage: v8_prod_cold_rss <lexicon_root>  (or set AURI_LEXICON_ROOT)")?;
    let release = if root.join("pinyin").join("manifest.json").is_file() {
        root.join("pinyin")
    } else if root.join("manifest.json").is_file() {
        root.clone()
    } else {
        return Err(format!(
            "no manifest.json under {} or {}/pinyin",
            root.display(),
            root.display()
        ));
    };

    let anon_max = env_mb("AURI_COLD_RSS_ANON_MAX_MB", 2) * 1024 * 1024;
    let rss_max = env_mb("AURI_COLD_RSS_TOTAL_MAX_MB", 10) * 1024 * 1024;

    clear_dict_cache();
    // Settle allocator noise from cargo/runtime before the baseline sample.
    let _ = mem();
    let m0 = mem();

    let dict = DictHandle::open_uncached(&release).map_err(|e| e.to_string())?;
    let m_open = mem();

    // First-key cold path: short prefix Top-N (HotCache miss).
    let n = dict.query_prefix("n", 8).len();
    if n == 0 {
        return Err("first query prefix=n returned 0 hits".into());
    }
    let m1 = mem();

    let open_rss = (m_open.rss_kib as i64 - m0.rss_kib as i64) * 1024;
    let open_anon = (m_open.anon_kib as i64 - m0.anon_kib as i64) * 1024;
    let cold_rss = (m1.rss_kib as i64 - m0.rss_kib as i64) * 1024;
    let cold_anon = (m1.anon_kib as i64 - m0.anon_kib as i64) * 1024;
    let cold_file = cold_rss.saturating_sub(cold_anon);

    println!("lexicon={}", release.display());
    println!("entries={}", dict.entry_count());
    println!("open:   rss_delta={open_rss} anon_delta={open_anon} (bytes)");
    println!(
        "cold+q: rss_delta={cold_rss} anon_delta={cold_anon} file_delta={cold_file} first_hits={n}"
    );
    println!(
        "budget: anon≤{anon_max} rss≤{rss_max} (AURI_COLD_RSS_ANON_MAX_MB / AURI_COLD_RSS_TOTAL_MAX_MB)"
    );

    if cold_anon < 0 {
        // Rare: another thread / reclaim; treat as 0 for the gate.
        eprintln!("note: negative anon_delta={cold_anon}; clamping gate check to 0");
    }
    let anon_gate = cold_anon.max(0) as u64;
    let rss_gate = cold_rss.max(0) as u64;

    if anon_gate > anon_max {
        return Err(format!(
            "anon cold delta {anon_gate} > budget {anon_max} (private heap growth)"
        ));
    }
    if rss_gate > rss_max {
        return Err(format!(
            "rss cold delta {rss_gate} > budget {rss_max} (Rss including file pages)"
        ));
    }

    println!("COLD RSS OK");
    Ok(())
}
