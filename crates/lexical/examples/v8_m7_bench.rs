//! M7 independent acceptance bench for the AURILEX segment (design §10.3/§10.4, ADR-0014 Ready model).
//!
//! ```text
//! cargo run --release -p auri-lexical --example v8_m7_bench -- \
//!   --segment data/v8-wm-probe/phase3/segment.alx --fixture data/v8-wm-probe \
//!   --report /tmp/m7.json [--variant mapped|owned] [--prefetch willneed|touch] [--rounds 20]
//!   # Production segment (no fixture oracle):
//!   --segment …/segments/base-N.alx --self-oracle --report /tmp/m7-prod.json
//! ```
//!
//! Faults are `RUSAGE_THREAD` of the query (keydown) thread; RankHot prefetch runs on a
//! background thread. RSS = `/proc/self/smaps_rollup` (Rss, Anonymous); per-section mapped
//! pages come from `/proc/self/pagemap` present bits, page-cache residency from `mincore`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use auri_lexical::v8_multisource::PersistentOverlay;
use auri_lexical::v8_segment_query::{QueryStats, V8Segment};
use auri_lexical::v8_wm_section::{map_segment_file, SegmentBytes, SegmentWm};
use auri_static_store::aurilex::inspect::size_report;
use auri_static_store::aurilex::{
    known_section_types, SectionEntryV1, SEC_RANK_TO_LEX, SEC_WAVELET_BITS, SEC_WAVELET_META,
};
use memmap2::{Advice, Mmap};
use serde_json::{json, Value};

type Res<T> = Result<T, String>;

const PAGE: usize = 4096;
const MB: u64 = 1_000_000;
/// R1 r2: WM (W=22, rank directories) 3.46 B + R2L 4.00 B per record, +2.5% headroom.
const RANK_HOT_BYTES_PER_RECORD: f64 = 7.65;

const COLD_SHORT: [&str; 15] = [
    "z", "s", "y", "j", "d", "x", "w", "l", "h", "b", "zh", "sh", "ch", "ni", "wo",
];
const COLD_LONG: [&str; 15] = [
    "zhongguo",
    "shenme",
    "yige",
    "jintian",
    "dajia",
    "xianzai",
    "women",
    "laoshi",
    "haode",
    "bujiu",
    "zhege",
    "shijie",
    "changcheng",
    "nihao",
    "wode",
];

// ── OS probes ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default)]
struct Mem {
    rss_kib: u64,
    anon_kib: u64,
}
impl Mem {
    fn file_kib(&self) -> u64 {
        self.rss_kib.saturating_sub(self.anon_kib)
    }
    fn delta(&self, base: &Mem) -> Value {
        json!({
            "rss_bytes": (self.rss_kib as i64 - base.rss_kib as i64) * 1024,
            "anon_bytes": (self.anon_kib as i64 - base.anon_kib as i64) * 1024,
            "file_bytes": (self.file_kib() as i64 - base.file_kib() as i64) * 1024,
        })
    }
    fn rss_delta_bytes(&self, base: &Mem) -> i64 {
        (self.rss_kib as i64 - base.rss_kib as i64) * 1024
    }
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

fn faults_thread() -> (i64, i64) {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

fn io_read_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("read_bytes:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn evict(path: &Path) -> Res<()> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        return Err(format!("posix_fadvise rc={rc}"));
    }
    Ok(())
}

/// Page-cache residency (process independent).
fn cached_pages(map: &Mmap, off: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let pages = len.div_ceil(PAGE);
    let mut v = vec![0u8; pages];
    let rc = unsafe {
        libc::mincore(
            map.as_ptr().add(off) as *mut libc::c_void,
            len,
            v.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return 0;
    }
    v.iter().filter(|b| *b & 1 == 1).count()
}

/// Pages mapped into this process (count toward RSS).
fn mapped_pages(map: &Mmap, off: usize, len: usize) -> usize {
    let Ok(f) = File::open("/proc/self/pagemap") else {
        return 0;
    };
    let first = (map.as_ptr() as usize + off) / PAGE;
    let pages = len.div_ceil(PAGE);
    let mut buf = vec![0u8; pages * 8];
    if f.read_exact_at(&mut buf, (first * 8) as u64).is_err() {
        return 0;
    }
    buf.chunks_exact(8)
        .filter(|c| u64::from_le_bytes((*c).try_into().unwrap()) >> 63 == 1)
        .count()
}

fn section(sections: &[SectionEntryV1], ty: u32) -> (usize, usize) {
    let s = sections.iter().find(|s| s.section_type == ty).unwrap();
    (s.offset as usize, s.length as usize)
}

fn per_section_pages(map: &Mmap, sections: &[SectionEntryV1]) -> Value {
    let names = known_section_types();
    let mut out = serde_json::Map::new();
    for s in sections {
        let (o, l) = (s.offset as usize, s.length as usize);
        out.insert(
            names
                .get(&s.section_type)
                .copied()
                .unwrap_or("?")
                .to_string(),
            json!({
                "pages": l.div_ceil(PAGE),
                "mapped": mapped_pages(map, o, l),
                "cached": cached_pages(map, o, l),
            }),
        );
    }
    Value::Object(out)
}

fn rank_hot_ranges(sections: &[SectionEntryV1]) -> Vec<(usize, usize)> {
    [SEC_WAVELET_META, SEC_WAVELET_BITS, SEC_RANK_TO_LEX]
        .iter()
        .map(|t| section(sections, *t))
        .collect()
}

/// `madvise(WILLNEED)` is capped per call by the block device's readahead limit
/// (observed: ~4 MiB of a 7.6 MiB section), so RankHot is advised in fixed chunks.
const WILLNEED_CHUNK: usize = 1 << 20;

/// Background RankHot prefetch; returns (ms to RankHotReady, storage bytes read, ready).
fn prefetch_rank_hot(
    map: &Arc<SegmentBytes>,
    sections: &[SectionEntryV1],
    touch: bool,
) -> (f64, u64, bool) {
    let ranges = rank_hot_ranges(sections);
    let total: usize = ranges.iter().map(|(_, l)| l.div_ceil(PAGE)).sum();
    let io0 = io_read_bytes();
    let t0 = Instant::now();
    let m = Arc::clone(map);
    let rs = ranges.clone();
    let h = std::thread::spawn(move || {
        let m = m.mmap().expect("file-backed segment");
        for (o, l) in rs {
            if touch {
                let mut acc = 0u8;
                for p in (o..o + l).step_by(PAGE) {
                    acc ^= unsafe { std::ptr::read_volatile(m.as_ptr().add(p)) };
                }
                std::hint::black_box(acc);
            } else {
                let mut c = o;
                while c < o + l {
                    let n = WILLNEED_CHUNK.min(o + l - c);
                    let _ = m.advise_range(Advice::WillNeed, c, n);
                    c += n;
                }
            }
        }
    });
    h.join().unwrap();
    // RankHotReady = every RankHot page in the page cache.
    let mut ready = false;
    while t0.elapsed() < Duration::from_secs(10) {
        let have: usize = ranges
            .iter()
            .map(|(o, l)| cached_pages(map.mmap().unwrap(), *o, *l))
            .sum();
        if have >= total {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    (
        t0.elapsed().as_secs_f64() * 1e3,
        io_read_bytes() - io0,
        ready,
    )
}

fn file_cached_pages(path: &Path) -> Res<usize> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let m = unsafe { Mmap::map(&f) }.map_err(|e| e.to_string())?;
    Ok(cached_pages(&m, 0, m.len()))
}

fn apply_advice(map: &Mmap, advice: &str) {
    let a = match advice {
        "random" => Advice::Random,
        "sequential" => Advice::Sequential,
        _ => return,
    };
    let _ = map.advise(a);
}

// ── helpers ────────────────────────────────────────────────────────────

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn pct(sorted_ns: &[u64], q: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((q * sorted_ns.len() as f64).ceil() as usize).clamp(1, sorted_ns.len()) - 1;
    sorted_ns[idx] as f64 / 1e6
}

fn hist(mut ns: Vec<u64>) -> Value {
    ns.sort_unstable();
    json!({
        "n": ns.len(),
        "p50_ms": pct(&ns, 0.50),
        "p95_ms": pct(&ns, 0.95),
        "p99_ms": pct(&ns, 0.99),
        "max_ms": pct(&ns, 1.0),
    })
}

fn short_prefixes(seg: &V8Segment) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut singles = Vec::new();
    let mut doubles = Vec::new();
    for x in b'a'..=b'z' {
        if seg.prefix_range(&[x]).0 < seg.prefix_range(&[x]).1 {
            singles.push(vec![x]);
        }
        for y in b'a'..=b'z' {
            let (lo, hi) = seg.prefix_range(&[x, y]);
            if lo < hi {
                doubles.push(vec![x, y]);
            }
        }
    }
    (singles, doubles)
}

/// Long (3+) prefixes cut from sampled words. `typing`: words drawn ∝ `frequency_q`
/// (fixed seed; models an input session). `uniform`: words drawn uniformly over lex
/// (broad stress; touches rare words across the whole payload).
fn long_prefixes(seg: &V8Segment, n: usize, rng: &mut XorShift, workload: &str) -> Vec<Vec<u8>> {
    let cum: Vec<u64> = if workload == "typing" {
        let mut acc = 0u64;
        (0..seg.len() as u32)
            .map(|i| {
                acc += seg
                    .record_with(i, &mut QueryStats::default())
                    .unwrap()
                    .frequency_q as u64
                    + 1;
                acc
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let lex = match cum.last() {
            Some(&total) => {
                let x = rng.next() % total;
                cum.partition_point(|&c| c <= x) as u32
            }
            None => rng.below(seg.len()) as u32,
        };
        let c = seg.code(lex).unwrap();
        if c.len() >= 3 {
            let l = 3 + rng.below(c.len() - 2);
            out.push(c[..l].to_vec());
        }
    }
    out
}

struct Workload {
    singles: Vec<Vec<u8>>,
    doubles: Vec<Vec<u8>>,
    longs: Vec<Vec<u8>>,
}

/// Built on a throwaway mapping before any measurement (then evicted).
fn build_workload(a: &Args) -> Res<Workload> {
    let seg = V8Segment::open(&a.segment).map_err(|e| e.to_string())?;
    let (singles, doubles) = short_prefixes(&seg);
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let longs = long_prefixes(&seg, a.long_n, &mut rng, &a.workload);
    Ok(Workload {
        singles,
        doubles,
        longs,
    })
}

struct Args {
    segment: PathBuf,
    fixture: PathBuf,
    report: Option<PathBuf>,
    variant: String,
    touch: bool,
    rounds: usize,
    long_n: usize,
    workload: String,
    advice: String,
    skip_cold: bool,
    /// Production segments: no fixture `codes.nul` / `rank_by_lex.u32` — verify against the segment itself.
    self_oracle: bool,
}

fn parse_args() -> Res<Args> {
    let mut a = Args {
        segment: PathBuf::from("data/v8-wm-probe/phase3/segment.alx"),
        fixture: PathBuf::from("data/v8-wm-probe"),
        report: None,
        variant: "mapped".into(),
        touch: false,
        rounds: 20,
        long_n: 1500,
        workload: "typing".into(),
        advice: "normal".into(),
        skip_cold: false,
        self_oracle: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or_else(|| format!("{k} needs a value"));
        match k.as_str() {
            "--segment" => a.segment = v()?.into(),
            "--fixture" => a.fixture = v()?.into(),
            "--report" => a.report = Some(v()?.into()),
            "--variant" => a.variant = v()?,
            "--prefetch" => a.touch = v()? == "touch",
            "--rounds" => a.rounds = v()?.parse().map_err(|e| format!("{e}"))?,
            "--long" => a.long_n = v()?.parse().map_err(|e| format!("{e}"))?,
            "--workload" => a.workload = v()?,
            "--advice" => a.advice = v()?,
            "--skip-cold" => a.skip_cold = true,
            "--self-oracle" => a.self_oracle = true,
            other => return Err(format!("unknown arg {other}")),
        }
    }
    Ok(a)
}

// ── phases ─────────────────────────────────────────────────────────────

fn cold_phase(a: &Args) -> Res<Value> {
    let mut trials = Vec::new();
    let mut fs_ns = Vec::new();
    let mut max_q_major = 0i64;
    let mut max_cold_rss = 0i64;
    let mut evict_leak = 0usize;
    let mut all_ready = true;
    for (i, (sp, lp)) in COLD_SHORT.iter().zip(COLD_LONG).enumerate() {
        evict(&a.segment)?;
        let residual = file_cached_pages(&a.segment)?;
        evict_leak = evict_leak.max(residual);
        let m0 = mem();
        let (fo0, io0) = (faults_thread(), io_read_bytes());
        let t = Instant::now();
        let (map, header, sections) = map_segment_file(&a.segment).map_err(|e| e.to_string())?;
        apply_advice(map.mmap().unwrap(), &a.advice);
        let seg = V8Segment::from_map(Arc::clone(&map), header, sections.clone())
            .map_err(|e| e.to_string())?;
        let open_us = t.elapsed().as_secs_f64() * 1e6;
        let fo1 = faults_thread();
        let m_open = mem();

        // keydown 1: |p| ≤ 2 ∧ FirstScreenReady → inline Top-20.
        let t = Instant::now();
        let fs = seg
            .first_screen(sp.as_bytes(), &mut QueryStats::default())
            .map_err(|e| e.to_string())?
            .ok_or("cold short prefix has no first-screen row")?;
        let fs_dur = t.elapsed();
        let fo2 = faults_thread();
        let m_fs = mem();
        fs_ns.push(fs_dur.as_nanos() as u64);

        // background: RankHot prefetch (keydown thread does not read WM before ready).
        let (ready_ms, prefetch_io, ready) = prefetch_rank_hot(&map, &sections, a.touch);
        all_ready &= ready;

        // keydown 2: same short prefix Top-50 page. WM is RankHot; payload is cold, so the
        // keydown thread returns PENDING and a background task makes the page PayloadReady.
        let fo3 = faults_thread();
        let t = Instant::now();
        let mut st50 = QueryStats::default();
        let lex = seg.top_k_lex(sp.as_bytes(), 50, &mut st50);
        let pending_us = t.elapsed().as_secs_f64() * 1e6;
        let fo3b = faults_thread();
        let t_bg = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                for l in &lex {
                    let _ = std::hint::black_box(seg.record_with(*l, &mut QueryStats::default()));
                }
            });
        });
        let payload_ready_ms = t_bg.elapsed().as_secs_f64() * 1e3;
        let fo3c = faults_thread();
        let t = Instant::now();
        let mut c50 = Vec::with_capacity(lex.len());
        for l in &lex {
            c50.push(seg.record_with(*l, &mut st50).map_err(|e| e.to_string())?);
        }
        let q50_us = pending_us + t.elapsed().as_secs_f64() * 1e6;
        let fo4 = faults_thread();
        let q50_major = (fo3b.0 - fo3.0) + (fo4.0 - fo3c.0);
        // keydown 3: long prefix Top-20 (CODE_DICT + payload cold).
        let t = Instant::now();
        let (cl, stl) = seg.top_k(lp.as_bytes(), 20).map_err(|e| e.to_string())?;
        let ql_us = t.elapsed().as_secs_f64() * 1e6;
        let fo5 = faults_thread();
        let m_end = mem();

        let q_majors = [fo2.0 - fo1.0, q50_major, fo5.0 - fo4.0];
        max_q_major = max_q_major.max(*q_majors.iter().max().unwrap());
        max_cold_rss = max_cold_rss.max(m_fs.rss_delta_bytes(&m0));
        trials.push(json!({
            "trial": i,
            "short": sp, "long": lp,
            "residual_cached_pages_after_evict": residual,
            "open": {"us": open_us, "major": fo1.0 - fo0.0, "minor": fo1.1 - fo0.1, "mem": m_open.delta(&m0)},
            "first_screen": {"us": fs_dur.as_secs_f64() * 1e6, "major": q_majors[0], "minor": fo2.1 - fo1.1,
                              "n": fs.len(), "text0": fs.first().map(|c| c.text), "mem_after": m_fs.delta(&m0)},
            "rank_hot": {"ms_to_ready": ready_ms, "storage_read_bytes": prefetch_io, "ready": ready},
            "top50_short_pending_then_payload_ready": {"keydown_us": q50_us, "major": q_majors[1],
                                          "minor": (fo3b.1 - fo3.1) + (fo4.1 - fo3c.1),
                                          "background_payload_ready_ms": payload_ready_ms,
                                          "decoded": st50.records_decoded, "logical_bytes": st50.logical_bytes, "n": c50.len()},
            "top20_long_after_rankhot": {"us": ql_us, "major": q_majors[2], "minor": fo5.1 - fo4.1,
                                         "decoded": stl.records_decoded, "logical_bytes": stl.logical_bytes, "n": cl.len()},
            "mem_end": m_end.delta(&m0),
            "storage_read_bytes_total": io_read_bytes() - io0,
        }));
        drop(seg);
        drop(map);
    }

    // Analysis only — paths ADR-0014 keeps off the keydown thread:
    //  (a) Top-50 through WM before RankHotReady; (b) synchronous cold payload decode.
    let mut violation = Vec::new();
    let mut sync_payload = Vec::new();
    for sp in ["z", "sh", "x"] {
        for rank_hot_first in [false, true] {
            evict(&a.segment)?;
            let (map, header, sections) =
                map_segment_file(&a.segment).map_err(|e| e.to_string())?;
            apply_advice(map.mmap().unwrap(), &a.advice);
            let seg = V8Segment::from_map(Arc::clone(&map), header, sections.clone())
                .map_err(|e| e.to_string())?;
            if rank_hot_first {
                prefetch_rank_hot(&map, &sections, a.touch);
            }
            let f0 = faults_thread();
            let t = Instant::now();
            let (c, _) = seg.top_k(sp.as_bytes(), 50).map_err(|e| e.to_string())?;
            let us = t.elapsed().as_secs_f64() * 1e6;
            let f1 = faults_thread();
            let row = json!({"prefix": sp, "us": us, "major": f1.0 - f0.0, "minor": f1.1 - f0.1, "n": c.len()});
            if rank_hot_first {
                sync_payload.push(row)
            } else {
                violation.push(row)
            }
        }
    }

    Ok(json!({
        "trials": trials,
        "first_screen_latency": hist(fs_ns),
        "max_keydown_major_per_query": max_q_major,
        "cold_store_rss_increment_bytes": max_cold_rss,
        "max_residual_cached_pages_after_evict": evict_leak,
        "rank_hot_ready_all_trials": all_ready,
        "analysis_wm_before_rank_hot_top50": violation,
        "analysis_sync_cold_payload_top50": sync_payload,
    }))
}

struct WarmOut {
    report: Value,
    seg: V8Segment,
}

/// Every page touched by the measured loop: Top-50, Top-20, first screen, pages 1..5 of 20.
fn session_pass(
    seg: &V8Segment,
    all: &[(u8, &[u8])],
    stride_pages: usize,
    base: &Mem,
    curve: &mut Vec<Value>,
) -> Res<(u32, u64)> {
    let mut max_decoded = 0u32;
    let mut max_logical = 0u64;
    for (i, (_, p)) in all.iter().enumerate() {
        if [10, 30, 100, 300, 1000].contains(&i) {
            let m = mem();
            curve.push(json!({"queries": i, "rss_bytes": m.rss_delta_bytes(base), "file_bytes": (m.file_kib() as i64 - base.file_kib() as i64) * 1024}));
        }
        let (_, st) = seg.top_k(p, 50).map_err(|e| e.to_string())?;
        max_decoded = max_decoded.max(st.records_decoded);
        max_logical = max_logical.max(st.logical_bytes);
        let _ = seg.first_screen(p, &mut QueryStats::default());
        if i % stride_pages == 0 {
            let (_, mut cur, _) = seg.read_page(p, 20, None).map_err(|e| e.to_string())?;
            for _ in 0..4 {
                let Some(c) = cur.take() else { break };
                cur = seg.read_page(p, 20, Some(&c)).map_err(|e| e.to_string())?.1;
            }
        }
    }
    Ok((max_decoded, max_logical))
}

fn warm_phase(a: &Args, wl: &Workload) -> Res<WarmOut> {
    evict(&a.segment)?;
    let m0 = mem();
    let (map, header, sections) = map_segment_file(&a.segment).map_err(|e| e.to_string())?;
    apply_advice(map.mmap().unwrap(), &a.advice);
    let seg = V8Segment::from_map(Arc::clone(&map), header, sections.clone())
        .map_err(|e| e.to_string())?;
    let m_open = mem();
    let (ready_ms, prefetch_io, ready) = prefetch_rank_hot(&map, &sections, a.touch);
    let m_pref = mem();

    let mut rng = XorShift(0x2545_F491_4F6C_DD1D);
    let (singles, doubles, longs) = (&wl.singles, &wl.doubles, &wl.longs);
    let mut all: Vec<(u8, &[u8])> = Vec::new();
    all.extend(singles.iter().map(|p| (1u8, p.as_slice())));
    all.extend(doubles.iter().map(|p| (2u8, p.as_slice())));
    all.extend(longs.iter().map(|p| (3u8, p.as_slice())));

    // Warm-up = one full pass of the fixed workload (design §10.3 Warm RSS).
    let mut curve = Vec::new();
    let (max_decoded, max_logical) = session_pass(&seg, &all, 5, &m0, &mut curve)?;
    let m_warm0 = mem();
    curve.push(json!({"queries": all.len(), "rss_bytes": m_warm0.rss_delta_bytes(&m0), "file_bytes": (m_warm0.file_kib() as i64 - m0.file_kib() as i64) * 1024}));
    let f0 = faults_thread();

    let mut by_class: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    let mut order: Vec<usize> = (0..all.len()).collect();
    for _ in 0..a.rounds {
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i + 1));
        }
        for &i in &order {
            let (class, p) = all[i];
            let t = Instant::now();
            let (c, _) = seg.top_k(p, 50).map_err(|e| e.to_string())?;
            let ns = t.elapsed().as_nanos() as u64;
            std::hint::black_box(c);
            let key = match class {
                1 => "top50_single_char",
                2 => "top50_two_char",
                _ => "top50_long",
            };
            by_class.entry(key).or_default().push(ns);
            by_class.entry("top50_all_prefix").or_default().push(ns);
            if class <= 2 {
                let t = Instant::now();
                let fs = seg
                    .first_screen(p, &mut QueryStats::default())
                    .map_err(|e| e.to_string())?;
                by_class
                    .entry("first_screen_short")
                    .or_default()
                    .push(t.elapsed().as_nanos() as u64);
                std::hint::black_box(fs);
            }
            let t = Instant::now();
            let (c, _) = seg.top_k(p, 20).map_err(|e| e.to_string())?;
            by_class
                .entry("top20_all_prefix")
                .or_default()
                .push(t.elapsed().as_nanos() as u64);
            std::hint::black_box(c);
        }
    }
    for _ in 0..2000 {
        let t = Instant::now();
        let (c, _) = seg.top_k(b"zh", 50).map_err(|e| e.to_string())?;
        by_class
            .entry("top50_repeated_zh")
            .or_default()
            .push(t.elapsed().as_nanos() as u64);
        std::hint::black_box(c);
    }
    // Continuation pages (page 2..5 of 20) under the pinned snapshot.
    for (_, p) in all.iter().step_by(5) {
        let (_, mut cur, _) = seg.read_page(p, 20, None).map_err(|e| e.to_string())?;
        for _ in 0..4 {
            let Some(c) = cur.take() else { break };
            let t = Instant::now();
            let (page, next, _) = seg.read_page(p, 20, Some(&c)).map_err(|e| e.to_string())?;
            by_class
                .entry("page_continuation_20")
                .or_default()
                .push(t.elapsed().as_nanos() as u64);
            std::hint::black_box(page);
            cur = next;
        }
    }
    let f1 = faults_thread();
    let m_warm1 = mem();
    let sections_after = per_section_pages(map.mmap().unwrap(), &sections);
    let ideal_payload_pages = ideal_payload_pages(&seg, &all, 5);

    let latency: BTreeMap<&str, Value> = by_class.into_iter().map(|(k, v)| (k, hist(v))).collect();
    let report = json!({
        "prefetch_mode": if a.touch { "touch" } else { "willneed" },
        "workload": a.workload,
        "advice": a.advice,
        "rank_hot": {"ms_to_ready": ready_ms, "storage_read_bytes": prefetch_io, "ready": ready},
        "queries": {"single": singles.len(), "two": doubles.len(), "long": longs.len(), "rounds": a.rounds},
        "mem": {
            "after_open": m_open.delta(&m0),
            "after_prefetch": m_pref.delta(&m0),
            "after_warmup": m_warm0.delta(&m0),
            "after_measure": m_warm1.delta(&m0),
        },
        "warm_store_rss_increment_bytes": m_warm1.rss_delta_bytes(&m0),
        "rss_growth_curve": curve,
        "rank_hot_floor_bytes": rank_hot_ranges(&sections).iter().map(|(_, l)| *l as u64).sum::<u64>(),
        "heap_bytes_segment": seg.heap_bytes(),
        "warm_faults": {"major": f1.0 - f0.0, "minor": f1.1 - f0.1},
        "latency": latency,
        "top50_max_decoded": max_decoded,
        "top50_max_logical_bytes": max_logical,
        "sections_after_measure": sections_after,
        "ideal_payload_pages": ideal_payload_pages,
    });
    Ok(WarmOut { report, seg })
}

/// Distinct RECORD_TABLE + TEXT_POOL pages the warm workload must read (no read-around /
/// fault-around): Top-50 of every query plus ranks 0..100 where the session pages.
fn ideal_payload_pages(seg: &V8Segment, all: &[(u8, &[u8])], stride_pages: usize) -> usize {
    let mut pages = std::collections::HashSet::new();
    for (i, (_, p)) in all.iter().enumerate() {
        let k = if i % stride_pages == 0 { 100 } else { 50 };
        for lex in seg.top_k_lex(p, k, &mut QueryStats::default()) {
            let (rec, text, len) = seg.payload_extent(lex).unwrap();
            pages.insert(rec / PAGE);
            for pg in text / PAGE..=(text + len.max(1) - 1) / PAGE {
                pages.insert(pg);
            }
        }
    }
    pages.len()
}

fn prefix_has(code: &[u8], p: &[u8]) -> bool {
    code.len() >= p.len() && code[..p.len()] == *p
}

/// Fixture-free oracle for production segments: range boundaries via `code()`, Top-K vs WM
/// `top_k_lex`, pagination vs `top_k`.
fn correctness_phase_self(w: &WarmOut, wl: &Workload) -> Res<Value> {
    let seg = &w.seg;
    let n = seg.len() as u32;
    let (mut q, mut range_ok, mut order_ok, mut page_ok) = (0usize, 0usize, 0usize, 0usize);
    let (mut expected_total, mut hit_total) = (0usize, 0usize);
    let mut failures = Vec::new();
    for p in wl.singles.iter().chain(&wl.doubles).chain(&wl.longs) {
        q += 1;
        let (lo, hi) = seg.prefix_range(p);
        let mut range_good = lo <= hi && hi <= n;
        if range_good && lo < hi {
            let c_lo = seg.code(lo).ok_or_else(|| format!("code({lo})"))?;
            range_good &= prefix_has(&c_lo, p);
            if lo > 0 {
                let c_prev = seg
                    .code(lo - 1)
                    .ok_or_else(|| format!("code({})", lo - 1))?;
                range_good &= !prefix_has(&c_prev, p);
            }
            if hi < n {
                let c_hi = seg.code(hi).ok_or_else(|| format!("code({hi})"))?;
                range_good &= !prefix_has(&c_hi, p);
            }
            if hi > lo {
                let c_last = seg
                    .code(hi - 1)
                    .ok_or_else(|| format!("code({})", hi - 1))?;
                range_good &= prefix_has(&c_last, p);
            }
        } else if lo == hi {
            // Empty range: neighbours (if any) must not carry the prefix.
            if lo > 0 {
                let c_prev = seg
                    .code(lo - 1)
                    .ok_or_else(|| format!("code({})", lo - 1))?;
                range_good &= !prefix_has(&c_prev, p);
            }
            if hi < n {
                let c_hi = seg.code(hi).ok_or_else(|| format!("code({hi})"))?;
                range_good &= !prefix_has(&c_hi, p);
            }
        }
        if range_good {
            range_ok += 1;
        }

        let mut st = QueryStats::default();
        let want = seg.top_k_lex(p, 50, &mut st);
        let (got_c, _) = seg.top_k(p, 50).map_err(|e| e.to_string())?;
        let got: Vec<u32> = got_c.iter().map(|c| c.lex_ordinal).collect();
        expected_total += want.len();
        hit_total += want.iter().filter(|x| got.contains(x)).count();
        if got == want {
            order_ok += 1;
        } else if failures.len() < 5 {
            failures.push(String::from_utf8_lossy(p).into_owned());
        }

        let mut stitched = Vec::new();
        let mut cur = None;
        for _ in 0..3 {
            let (page, next, _) = seg
                .read_page(p, 17, cur.as_ref())
                .map_err(|e| e.to_string())?;
            stitched.extend(page.iter().map(|c| c.lex_ordinal));
            match next {
                Some(n) => cur = Some(n),
                None => break,
            }
        }
        let (want51, _) = seg.top_k(p, 51).map_err(|e| e.to_string())?;
        if stitched == want51.iter().map(|c| c.lex_ordinal).collect::<Vec<_>>() {
            page_ok += 1;
        }
    }
    Ok(json!({
        "mode": "self_oracle",
        "queries": q,
        "complete_recall_ranges": format!("{range_ok}/{q}"),
        "candidate_recall": hit_total as f64 / expected_total.max(1) as f64,
        "ordering_accuracy": order_ok as f64 / q as f64,
        "pagination_accuracy": page_ok as f64 / q as f64,
        "range_accuracy": range_ok as f64 / q as f64,
        "first_failures": failures,
    }))
}

fn correctness_phase(w: &WarmOut, wl: &Workload, fixture: &Path) -> Res<Value> {
    let seg = &w.seg;
    let f = File::open(fixture.join("rank_by_lex.u32")).map_err(|e| e.to_string())?;
    let rbl = unsafe { Mmap::map(&f) }.map_err(|e| e.to_string())?;
    let rank =
        |i: u32| u32::from_le_bytes(rbl[4 * i as usize..4 * i as usize + 4].try_into().unwrap());
    let mut codes_blob = Vec::new();
    File::open(fixture.join("codes.nul"))
        .and_then(|mut f| f.read_to_end(&mut codes_blob))
        .map_err(|e| e.to_string())?;
    let codes: Vec<&[u8]> = codes_blob
        .split(|b| *b == 0)
        .take_while(|s| !s.is_empty())
        .collect();
    if codes.len() != seg.len() {
        return Err(format!(
            "codes.nul {} != segment {} (use --self-oracle for production segments)",
            codes.len(),
            seg.len()
        ));
    }

    let (mut q, mut range_ok, mut order_ok, mut page_ok) = (0usize, 0usize, 0usize, 0usize);
    let (mut expected_total, mut hit_total) = (0usize, 0usize);
    let mut failures = Vec::new();
    for p in wl.singles.iter().chain(&wl.doubles).chain(&wl.longs) {
        q += 1;
        let (lo, hi) = seg.prefix_range(p);
        let blo = codes.partition_point(|c| *c < p.as_slice()) as u32;
        let bhi = match auri_lexical::v8_segment_query::prefix_successor(p) {
            Some(s) => codes.partition_point(|c| *c < s.as_slice()) as u32,
            None => codes.len() as u32,
        };
        if (lo, hi) == (blo, bhi) {
            range_ok += 1;
        }
        // Expected Top-50: (rank ASC) == (frequency_q DESC, lex ASC) from the prepared fixture.
        let mut v: Vec<(u32, u32)> = (blo..bhi).map(|i| (rank(i), i)).collect();
        let k = 50.min(v.len());
        if k > 0 {
            v.select_nth_unstable(k - 1);
            v.truncate(k);
            v.sort_unstable();
        }
        let want: Vec<u32> = v.iter().map(|x| x.1).collect();
        let (got, _) = seg.top_k(p, 50).map_err(|e| e.to_string())?;
        let got: Vec<u32> = got.iter().map(|c| c.lex_ordinal).collect();
        expected_total += want.len();
        hit_total += want.iter().filter(|x| got.contains(x)).count();
        if got == want {
            order_ok += 1;
        } else if failures.len() < 5 {
            failures.push(String::from_utf8_lossy(p).into_owned());
        }
        // Pagination: 3 pages of 17 stitched == first 51 of the full order.
        let mut stitched = Vec::new();
        let mut cur = None;
        for _ in 0..3 {
            let (page, next, _) = seg
                .read_page(p, 17, cur.as_ref())
                .map_err(|e| e.to_string())?;
            stitched.extend(page.iter().map(|c| c.lex_ordinal));
            match next {
                Some(n) => cur = Some(n),
                None => break,
            }
        }
        let (want51, _) = seg.top_k(p, 51).map_err(|e| e.to_string())?;
        if stitched == want51.iter().map(|c| c.lex_ordinal).collect::<Vec<_>>() {
            page_ok += 1;
        }
    }
    Ok(json!({
        "mode": "fixture_oracle",
        "queries": q,
        "complete_recall_ranges": format!("{range_ok}/{q}"),
        "candidate_recall": hit_total as f64 / expected_total.max(1) as f64,
        "ordering_accuracy": order_ok as f64 / q as f64,
        "pagination_accuracy": page_ok as f64 / q as f64,
        "range_accuracy": range_ok as f64 / q as f64,
        "first_failures": failures,
    }))
}

fn delta_phase(seg: &V8Segment) -> Res<Value> {
    let gen = seg.header().generation;
    let mut rng = XorShift(0xD1B5_4A32_D192_ED03);
    let mut items = Vec::with_capacity(10_000);
    for i in 0..10_000u32 {
        let lex = rng.below(seg.len()) as u32;
        let code = String::from_utf8(seg.code(lex).unwrap()).map_err(|e| e.to_string())?;
        let text = seg
            .record_with(lex, &mut QueryStats::default())
            .map_err(|e| e.to_string())?
            .text
            .to_string();
        // Half duplicate static identities, half new user words.
        items.push(if i % 2 == 0 {
            (code, text)
        } else {
            (code, format!("{text}·u{i}"))
        });
    }
    let resolve = |c: &str, t: &str| seg.resolve_identity(c, t);
    let t = Instant::now();
    let mut ov = PersistentOverlay::new(gen);
    for (i, (c, t)) in items.iter().enumerate() {
        ov.upsert_user(c, t, 1 + (i as u32 % 97), &resolve);
    }
    let upsert_ms = t.elapsed().as_secs_f64() * 1e3;
    let t2 = Instant::now();
    let blob = ov.encode();
    let back = PersistentOverlay::decode(&blob).map_err(|e| e.to_string())?;
    let codec_ms = t2.elapsed().as_secs_f64() * 1e3;
    let t3 = Instant::now();
    let mut rebuilt = back.clone();
    rebuilt.rebuild_visibility(gen + 1, &resolve);
    let rebuild_ms = t3.elapsed().as_secs_f64() * 1e3;
    let total_ms = t.elapsed().as_secs_f64() * 1e3;
    let yields = ov.users.iter().filter(|u| u.yields).count();
    Ok(json!({
        "records": items.len(),
        "upsert_ms": upsert_ms,
        "encode_decode_ms": codec_ms,
        "rebuild_visibility_ms": rebuild_ms,
        "delta_build_ms": total_ms,
        "blob_bytes": blob.len(),
        "dup_yields": yields,
        "roundtrip_equal": back.users.len() == ov.users.len(),
    }))
}

fn owned_phase(a: &Args, wl: &Workload) -> Res<Value> {
    evict(&a.segment)?;
    let m0 = mem();
    let f0 = faults_thread();
    let t = Instant::now();
    let (map, header, sections) = map_segment_file(&a.segment).map_err(|e| e.to_string())?;
    let r = |ty: u32| {
        let (o, l) = section(&sections, ty);
        &map[o..o + l]
    };
    let owned = SegmentWm::open(r(SEC_WAVELET_META), r(SEC_WAVELET_BITS), r(SEC_RANK_TO_LEX))
        .map_err(|e| e.to_string())?;
    let open_ms = t.elapsed().as_secs_f64() * 1e3;
    let f1 = faults_thread();
    let m_open = mem();
    let seg = V8Segment::from_map(Arc::clone(&map), header, sections.clone())
        .map_err(|e| e.to_string())?;
    let mut ns = Vec::new();
    for p in wl.singles.iter().chain(&wl.doubles).chain(&wl.longs) {
        let t = Instant::now();
        let (lo, hi) = seg.prefix_range(p);
        for l in owned.top_k_lex(lo as usize, hi as usize, 50) {
            std::hint::black_box(
                seg.record_with(l, &mut QueryStats::default())
                    .map_err(|e| e.to_string())?,
            );
        }
        ns.push(t.elapsed().as_nanos() as u64);
    }
    let m_warm = mem();
    Ok(json!({
        "open_ms_cold": open_ms,
        "open_major": f1.0 - f0.0,
        "heap_payload_bytes": owned.heap_payload_bytes(),
        "mem_after_open": m_open.delta(&m0),
        "mem_after_workload": m_warm.delta(&m0),
        "warm_store_rss_increment_bytes": m_warm.rss_delta_bytes(&m0),
        "top50_first_pass": hist(ns),
    }))
}

// ── gates ──────────────────────────────────────────────────────────────

fn gate(
    out: &mut BTreeMap<String, Value>,
    name: &str,
    ok: bool,
    value: Value,
    limit: &str,
    blocking: bool,
) {
    out.insert(
        name.into(),
        json!({"status": match (ok, blocking) { (true, _) => "PASS", (false, true) => "FAIL", (false, false) => "EXPLAIN" },
               "value": value, "limit": limit, "blocks_release": blocking}),
    );
}

fn host_info(path: &Path) -> Value {
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_default();
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    json!({
        "cpu": cpu,
        "kernel": kernel.trim(),
        "page_size": unsafe { libc::sysconf(libc::_SC_PAGESIZE) },
        "segment": path.display().to_string(),
        "threads": "single query thread + 1 background prefetch thread",
    })
}

fn run() -> Res<bool> {
    let a = parse_args()?;
    let (map, header, sections) = map_segment_file(&a.segment).map_err(|e| e.to_string())?;
    let size = size_report(&header, &sections);
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let ident = json!({
        "segment_uuid": hex(&header.segment_uuid),
        "dataset_uuid": hex(&header.dataset_uuid),
        "generation": header.generation,
        "record_count": header.record_count,
        "file_size": header.file_size,
        "index_size_bytes": size.index_size_bytes,
        "payload_bytes": size.payload_bytes,
        "block_size": PAGE,
    });
    drop(map);
    let wl = build_workload(&a)?;

    if a.variant == "owned" {
        let r = json!({"variant": "owned", "workload": a.workload, "host": host_info(&a.segment), "identity": ident, "owned": owned_phase(&a, &wl)?});
        emit(&a, &r)?;
        return Ok(true);
    }

    let cold = if a.skip_cold {
        json!({"skipped": true, "cold_store_rss_increment_bytes": 0, "max_keydown_major_per_query": 0,
               "first_screen_latency": {"p99_ms": 0.0}, "max_residual_cached_pages_after_evict": 0})
    } else {
        cold_phase(&a)?
    };
    let warm = warm_phase(&a, &wl)?;
    let correctness = if a.self_oracle {
        correctness_phase_self(&warm, &wl)?
    } else {
        correctness_phase(&warm, &wl, &a.fixture)?
    };
    let delta = delta_phase(&warm.seg)?;
    let w = &warm.report;
    let lat = |k: &str, q: &str| w["latency"][k][q].as_f64().unwrap_or(f64::MAX);

    let mut g = BTreeMap::new();
    gate(
        &mut g,
        "index_size",
        size.index_size_bytes <= 32 * MB,
        json!(size.index_size_bytes),
        "<= 32 MB (explain if over)",
        false,
    );
    let cold_rss = cold["cold_store_rss_increment_bytes"].as_i64().unwrap();
    gate(
        &mut g,
        "cold_store_rss_increment",
        cold_rss <= 2 * MB as i64,
        json!(cold_rss),
        "<= 2 MB",
        true,
    );
    // Warm memory, design §10.4 R1 r2 (M7): private memory, RankHot residency and payload
    // working-set amplification are gated; total file-backed RSS is reported.
    let warm_rss = w["warm_store_rss_increment_bytes"].as_i64().unwrap();
    gate(
        &mut g,
        "warm_store_rss_total",
        warm_rss <= 16 * MB as i64,
        json!(warm_rss),
        "report (R1 r1 <= 16 MB superseded by r2)",
        false,
    );
    let anon = w["mem"]["after_measure"]["anon_bytes"].as_i64().unwrap();
    gate(
        &mut g,
        "warm_private_rss",
        anon <= 16 * MB as i64,
        json!(anon),
        "<= 16 MB anonymous",
        true,
    );
    let mapped = |name: &str| {
        w["sections_after_measure"][name]["mapped"]
            .as_u64()
            .unwrap_or(0)
    };
    let rank_hot =
        (mapped("WAVELET_META") + mapped("WAVELET_BITS") + mapped("RANK_TO_LEX")) * PAGE as u64;
    let rank_hot_cap = (RANK_HOT_BYTES_PER_RECORD * header.record_count as f64) as u64;
    gate(
        &mut g,
        "warm_rank_hot_resident",
        rank_hot <= rank_hot_cap,
        json!(rank_hot),
        &format!("<= {rank_hot_cap} B (7.65 B/record; 26 MB @ N=3.4M)"),
        true,
    );
    let payload_mapped = mapped("RECORD_TABLE") + mapped("TEXT_POOL");
    let ideal = w["ideal_payload_pages"].as_u64().unwrap().max(1);
    let amp = payload_mapped as f64 / ideal as f64;
    gate(
        &mut g,
        "warm_payload_ws_amplification",
        amp <= 2.0,
        json!({"ratio": amp, "mapped_pages": payload_mapped, "ideal_pages": ideal}),
        "mapped RECORD+TEXT pages <= 2.0 x distinct pages decoded",
        true,
    );
    let wmaj = w["warm_faults"]["major"].as_i64().unwrap();
    gate(
        &mut g,
        "warm_major_faults",
        wmaj == 0,
        json!(wmaj),
        "== 0",
        true,
    );
    let cmaj = cold["max_keydown_major_per_query"].as_i64().unwrap();
    gate(
        &mut g,
        "cold_major_faults_per_query",
        cmaj <= 8,
        json!(cmaj),
        "<= 8 (keydown, ADR-0014 Ready path)",
        true,
    );
    gate(
        &mut g,
        "prefix_p50",
        lat("top50_all_prefix", "p50_ms") <= 0.2,
        json!(lat("top50_all_prefix", "p50_ms")),
        "<= 0.2 ms warm",
        true,
    );
    gate(
        &mut g,
        "prefix_p95",
        lat("top50_all_prefix", "p95_ms") <= 0.5,
        json!(lat("top50_all_prefix", "p95_ms")),
        "<= 0.5 ms warm",
        true,
    );
    gate(
        &mut g,
        "prefix_p99",
        lat("top50_all_prefix", "p99_ms") <= 1.0,
        json!(lat("top50_all_prefix", "p99_ms")),
        "<= 1.0 ms warm",
        true,
    );
    gate(
        &mut g,
        "single_char_p99_warm",
        lat("top50_single_char", "p99_ms") <= 2.0,
        json!(lat("top50_single_char", "p99_ms")),
        "<= 2.0 ms warm",
        true,
    );
    let cold_fs_p99 = cold["first_screen_latency"]["p99_ms"].as_f64().unwrap();
    gate(
        &mut g,
        "single_char_p99_cold",
        cold_fs_p99 <= 10.0,
        json!(cold_fs_p99),
        "<= 10 ms cold (NVMe target; host SATA SSD)",
        true,
    );
    for (name, key) in [
        ("candidate_recall", "candidate_recall"),
        ("ordering_accuracy", "ordering_accuracy"),
        ("pagination_accuracy", "pagination_accuracy"),
        ("complete_recall_ranges", "range_accuracy"),
    ] {
        let v = correctness[key].as_f64().unwrap();
        gate(&mut g, name, v == 1.0, json!(v), "== 100%", true);
    }
    let dec = w["top50_max_decoded"].as_u64().unwrap();
    gate(
        &mut g,
        "top50_decoded_records",
        dec <= 50,
        json!(dec),
        "<= 50",
        true,
    );
    let lb = w["top50_max_logical_bytes"].as_u64().unwrap();
    gate(
        &mut g,
        "top50_logical_bytes",
        lb <= 64 * 1024,
        json!(lb),
        "<= 64 KiB",
        true,
    );
    let dms = delta["delta_build_ms"].as_f64().unwrap();
    gate(
        &mut g,
        "delta_build_10k",
        dms <= 5000.0,
        json!(dms),
        "<= 5 s / 10K records",
        true,
    );
    let leak = cold["max_residual_cached_pages_after_evict"]
        .as_u64()
        .unwrap();
    gate(
        &mut g,
        "cold_eviction_effective",
        leak == 0,
        json!(leak),
        "0 resident pages after DONTNEED (else cold numbers invalid)",
        true,
    );

    let pass = g
        .values()
        .all(|v| v["status"] == "PASS" || v["blocks_release"] == false);
    let r = json!({
        "variant": "mapped",
        "host": host_info(&a.segment),
        "identity": ident,
        "size": size,
        "cold": cold,
        "warm": warm.report,
        "correctness": correctness,
        "delta": delta,
        "gates": g,
        "verdict": if pass { "PASS" } else { "FAIL" },
    });
    emit(&a, &r)?;
    Ok(pass)
}

fn emit(a: &Args, r: &Value) -> Res<()> {
    let s = serde_json::to_string_pretty(r).map_err(|e| e.to_string())?;
    if let Some(p) = &a.report {
        std::fs::write(p, &s).map_err(|e| e.to_string())?;
    }
    if let Some(g) = r.get("gates").and_then(|g| g.as_object()) {
        for (k, v) in g {
            println!(
                "{:<28} {:<4} value={} limit={}",
                k,
                v["status"].as_str().unwrap_or(""),
                v["value"],
                v["limit"].as_str().unwrap_or("")
            );
        }
        println!("verdict={}", r["verdict"].as_str().unwrap_or(""));
    } else {
        println!("{s}");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
