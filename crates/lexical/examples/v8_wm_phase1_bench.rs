//! V8 Phase-1 Wavelet Matrix 生死探针（协议：`docs/governance/rfc/v8-phase1-wm-probe.md`）。
//!
//! ```bash
//! python3 scripts/v8-wm-phase1-prepare.py
//! cargo run --release -p auri-lexical --example v8_wm_phase1_bench -- --fixture data/v8-wm-probe --mode build
//! cargo run --release -p auri-lexical --example v8_wm_phase1_bench -- --fixture data/v8-wm-probe --mode warm
//! cargo run --release -p auri-lexical --example v8_wm_phase1_bench -- --fixture data/v8-wm-probe --mode cold
//! ```
//!
//! - `build`：`rank_by_lex.u32` → `wm.bin`（`fsync`，供 cold 驱逐）。
//! - `warm`：mmap `wm.bin` 并预触全部页 → Oracle 对拍（JSON Top-20 + z/zh 全量排序 + 随机区间）
//!   → 单次 `range_quantile` 与 Top-20 延迟。
//! - `cold`：`posix_fadvise(DONTNEED)` 驱逐 `wm.bin` / `rank_to_lex.u32` → mmap → 首次 Top-20，
//!   记录 major/minor fault 与端到端延迟。前缀区间取自 `prefix_ranges.json`（Phase-1 无 Radix）。
//!
//! 退出码：0 = 测量完成且对拍全部一致；1 = 夹具/IO 错误；2 = 参数错误；4 = Oracle 不一致。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use auri_lexical::wavelet_matrix::WaveletMatrix;
use memmap2::{Advice, Mmap};
use serde_json::{json, Value};

const TOP_K: usize = 20;
const PROBE: [&str; 2] = ["z", "zh"];
const EXTRA: [&str; 4] = ["", "a", "sh", "zhong"];

struct Args {
    fixture: PathBuf,
    mode: String,
    report: Option<PathBuf>,
    iters: usize,
    advice: String,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        fixture: PathBuf::from("data/v8-wm-probe"),
        mode: "warm".into(),
        report: None,
        iters: 2000,
        advice: "normal".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--fixture" => a.fixture = PathBuf::from(val()?),
            "--mode" => a.mode = val()?,
            "--report" => a.report = Some(PathBuf::from(val()?)),
            "--iters" => a.iters = val()?.parse().map_err(|e| format!("--iters: {e}"))?,
            "--madvise" => a.advice = val()?,
            "-h" | "--help" => {
                return Err("v8_wm_phase1_bench --fixture DIR --mode build|warm|cold \
                     [--report PATH] [--iters N] [--madvise normal|random]"
                    .into())
            }
            other => return Err(format!("unknown arg: {other}")),
        }
    }
    if !["build", "warm", "cold"].contains(&a.mode.as_str()) {
        return Err(format!("bad --mode {}", a.mode));
    }
    if !["normal", "random"].contains(&a.advice.as_str()) {
        return Err(format!("bad --madvise {}", a.advice));
    }
    Ok(a)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let result = match args.mode.as_str() {
        "build" => run_build(&args),
        "warm" => run_warm(&args),
        _ => run_cold(&args),
    };
    match result {
        Ok((report, ok)) => {
            if let Some(path) = &args.report {
                let body = serde_json::to_string_pretty(&report).unwrap() + "\n";
                if let Err(e) = fs::write(path, body) {
                    eprintln!("write report {}: {e}", path.display());
                    return ExitCode::from(1);
                }
            }
            if ok {
                ExitCode::SUCCESS
            } else {
                eprintln!("ORACLE MISMATCH");
                ExitCode::from(4)
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

type Res<T> = Result<T, String>;

// ── 夹具 ──────────────────────────────────────────────────────────────

fn read_u32s(path: &Path) -> Res<Vec<u32>> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() % 4 != 0 {
        return Err(format!("{}: length not multiple of 4", path.display()));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect())
}

fn read_json(path: &Path) -> Res<Value> {
    let s = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display()))
}

fn prefix_ranges(fixture: &Path) -> Res<Vec<(String, usize, usize)>> {
    let v = read_json(&fixture.join("prefix_ranges.json"))?;
    let mut out = Vec::new();
    for p in PROBE.iter().chain(EXTRA.iter()) {
        let e = v
            .get(*p)
            .ok_or(format!("prefix_ranges.json missing {p:?}"))?;
        let lo = e["lo"].as_u64().ok_or("lo")? as usize;
        let hi = e["hi"].as_u64().ok_or("hi")? as usize;
        out.push((p.to_string(), lo, hi));
    }
    Ok(out)
}

/// mmap 后按 `u64` 字解释；mmap 页对齐，长度须为 8 的倍数。
struct Words(Mmap);

impl Words {
    fn new(map: Mmap) -> Res<Self> {
        if cfg!(target_endian = "big") {
            return Err("wm.bin is little-endian; big-endian host unsupported".into());
        }
        // SAFETY: u64 无无效位模式；下方检查对齐与长度。
        let (pre, _, post) = unsafe { map.align_to::<u64>() };
        if !pre.is_empty() || !post.is_empty() {
            return Err("wm.bin not 8-byte aligned / sized".into());
        }
        Ok(Self(map))
    }
}

impl AsRef<[u64]> for Words {
    fn as_ref(&self) -> &[u64] {
        // SAFETY: 构造时已验证对齐与长度。
        unsafe { self.0.align_to::<u64>().1 }
    }
}

struct U32s(Mmap);

impl U32s {
    fn new(map: Mmap) -> Res<Self> {
        // SAFETY: 同上。
        let (pre, _, post) = unsafe { map.align_to::<u32>() };
        if !pre.is_empty() || !post.is_empty() {
            return Err("rank_to_lex.u32 not 4-byte aligned / sized".into());
        }
        Ok(Self(map))
    }
    fn get(&self) -> &[u32] {
        // SAFETY: 构造时已验证。
        unsafe { self.0.align_to::<u32>().1 }
    }
}

fn map_file(path: &Path, advice: &str) -> Res<(File, Mmap)> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: 只读映射；探针运行期间夹具不被改写。
    let m = unsafe { Mmap::map(&f) }.map_err(|e| format!("mmap {}: {e}", path.display()))?;
    if advice == "random" {
        m.advise(Advice::Random)
            .map_err(|e| format!("madvise: {e}"))?;
    }
    Ok((f, m))
}

// ── 测量工具 ──────────────────────────────────────────────────────────

struct XorShift(u64);
impl XorShift {
    fn below(&mut self, m: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % m as u64) as usize
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// 输入纳秒，输出 μs 分位。
fn summary_us(mut ns: Vec<f64>) -> Value {
    ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let us = |v: f64| (v / 10.0).round() / 100.0;
    json!({
        "samples": ns.len(),
        "p50": us(pct(&ns, 0.50)),
        "p95": us(pct(&ns, 0.95)),
        "p99": us(pct(&ns, 0.99)),
        "max": us(*ns.last().unwrap()),
        "mean": us(ns.iter().sum::<f64>() / ns.len() as f64),
    })
}

fn faults() -> (i64, i64) {
    // SAFETY: getrusage 写入调用方提供的结构体。
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

fn evict(file: &File) -> Res<()> {
    // SAFETY: 合法 fd；len = 0 表示到文件末尾。
    let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        return Err(format!("posix_fadvise rc={rc}"));
    }
    Ok(())
}

fn resident_pages(map: &Mmap) -> usize {
    let page = 4096usize;
    let pages = map.len().div_ceil(page);
    let mut vec = vec![0u8; pages];
    // SAFETY: mmap 起点页对齐；vec 长度覆盖全部页。
    let rc = unsafe {
        libc::mincore(
            map.as_ptr() as *mut libc::c_void,
            map.len(),
            vec.as_mut_ptr() as *mut libc::c_uchar,
        )
    };
    if rc != 0 {
        return usize::MAX;
    }
    vec.iter().filter(|&&b| b & 1 == 1).count()
}

#[inline(never)]
fn top_k<B: AsRef<[u64]>>(
    wm: &WaveletMatrix<B>,
    r2l: &[u32],
    lo: usize,
    hi: usize,
    out: &mut Vec<(u32, u32)>,
) {
    out.clear();
    for k in 0..TOP_K.min(hi - lo) {
        let rank = wm.range_quantile(lo, hi, k).expect("k < hi - lo");
        out.push((rank, r2l[rank as usize]));
    }
}

/// JSON Oracle（Python 全扫生成）的 `(frequency_rank, lex_ordinal)` 序列。
fn oracle_top20(fixture: &Path, prefix: &str) -> Res<Vec<(u32, u32)>> {
    let v = read_json(&fixture.join(format!("oracle/top20_{prefix}.json")))?;
    let arr = v["top20"].as_array().ok_or("top20 missing")?;
    Ok(arr
        .iter()
        .map(|e| {
            (
                e["frequency_rank"].as_u64().unwrap() as u32,
                e["lex_ordinal"].as_u64().unwrap() as u32,
            )
        })
        .collect())
}

// ── build ─────────────────────────────────────────────────────────────

fn run_build(args: &Args) -> Res<(Value, bool)> {
    let rank_by_lex = read_u32s(&args.fixture.join("rank_by_lex.u32"))?;
    let t = Instant::now();
    let wm = WaveletMatrix::build(&rank_by_lex);
    let build_ms = t.elapsed().as_secs_f64() * 1e3;

    let path = args.fixture.join("wm.bin");
    let f = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut w = BufWriter::new(&f);
    for word in wm.as_words() {
        w.write_all(&word.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    f.sync_all().map_err(|e| e.to_string())?;

    let ok = (0..wm.len())
        .step_by(997)
        .all(|i| wm.access(i) == Some(rank_by_lex[i]));
    println!("n={} W={} build_ms={build_ms:.1}", wm.len(), wm.bit_width());
    println!(
        "wm.bin = {} bytes ({:.2} MiB)",
        wm.size_bytes(),
        wm.size_bytes() as f64 / 1048576.0
    );
    println!("access spot-check = {}", if ok { "ok" } else { "MISMATCH" });
    Ok((
        json!({
            "mode": "build",
            "n": wm.len(),
            "W": wm.bit_width(),
            "build_ms": (build_ms * 10.0).round() / 10.0,
            "wm_bytes": wm.size_bytes(),
            "access_spot_check": ok,
        }),
        ok,
    ))
}

fn ensure_wm(args: &Args) -> Res<()> {
    let wm = args.fixture.join("wm.bin");
    let src = args.fixture.join("rank_by_lex.u32");
    let stale = match (fs::metadata(&wm), fs::metadata(&src)) {
        (Ok(a), Ok(b)) => a.modified().ok() < b.modified().ok(),
        _ => true,
    };
    if stale {
        println!("wm.bin missing or stale → building");
        run_build(args)?;
    }
    Ok(())
}

// ── warm ──────────────────────────────────────────────────────────────

fn run_warm(args: &Args) -> Res<(Value, bool)> {
    ensure_wm(args)?;
    let fx = &args.fixture;
    let (_f1, wm_map) = map_file(&fx.join("wm.bin"), &args.advice)?;
    let (_f2, r2l_map) = map_file(&fx.join("rank_to_lex.u32"), &args.advice)?;
    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    let r2l = U32s::new(r2l_map)?;
    let r2l = r2l.get();
    let rank_by_lex = read_u32s(&fx.join("rank_by_lex.u32"))?;
    if rank_by_lex.len() != wm.len() || r2l.len() != wm.len() {
        return Err("fixture length mismatch".into());
    }
    let ranges = prefix_ranges(fx)?;

    // 预触全部页：Warm = 工作集已驻留。
    let touch: u64 = wm.as_words().iter().step_by(512).fold(0, |a, &w| a ^ w)
        ^ r2l.iter().step_by(1024).fold(0u64, |a, &w| a ^ w as u64);
    std::hint::black_box(touch);

    // ── Oracle 对拍 ──
    let mut all_ok = true;
    let mut oracle = serde_json::Map::new();
    let mut buf = Vec::with_capacity(TOP_K);
    for &(ref p, lo, hi) in ranges.iter().filter(|r| PROBE.contains(&r.0.as_str())) {
        top_k(&wm, r2l, lo, hi, &mut buf);
        let want = oracle_top20(fx, p)?;
        let json_ok = buf == want;

        // 全量排序口径：区间内每个 k（= 全量分页拼接）。
        let mut sorted = rank_by_lex[lo..hi].to_vec();
        sorted.sort_unstable();
        let full_ok = sorted
            .iter()
            .enumerate()
            .all(|(k, &v)| wm.range_quantile(lo, hi, k) == Some(v));
        let ok = json_ok && full_ok;
        all_ok &= ok;
        println!(
            "oracle {p:>2}: top20_vs_json={} full_order_{}={}",
            if json_ok { "ok" } else { "MISMATCH" },
            hi - lo,
            if full_ok { "ok" } else { "MISMATCH" }
        );
        oracle.insert(p.clone(), json!(ok));
    }
    let mut rng = XorShift(0x5DEE_CE66_D1CE_4E5B);
    let mut random_ok = true;
    for _ in 0..200 {
        let a = rng.below(wm.len() + 1);
        let b = rng.below(wm.len() + 1);
        let (l, r) = (a.min(b), a.max(b));
        if l == r {
            continue;
        }
        let k = rng.below(r - l);
        let mut s = rank_by_lex[l..r].to_vec();
        let (_, &mut want, _) = s.select_nth_unstable(k);
        random_ok &= wm.range_quantile(l, r, k) == Some(want);
    }
    all_ok &= random_ok;
    println!(
        "oracle random 200 ranges: {}",
        if random_ok { "ok" } else { "MISMATCH" }
    );
    drop(rank_by_lex);

    // ── 计时器开销 ──
    let mut overhead = Vec::with_capacity(10_000);
    for _ in 0..10_000 {
        let t = Instant::now();
        overhead.push(t.elapsed().as_nanos() as f64);
    }
    overhead.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let timer_ns = pct(&overhead, 0.5);

    // ── 单次 range_quantile ──
    let iters = args.iters;
    let mut headline = Vec::new();
    let mut per_prefix = serde_json::Map::new();
    for &(ref p, lo, hi) in &ranges {
        let count = hi - lo;
        let mut fixed = Vec::with_capacity(iters * TOP_K);
        for _ in 0..iters {
            for k in 0..TOP_K.min(count) {
                let t = Instant::now();
                std::hint::black_box(wm.range_quantile(lo, hi, std::hint::black_box(k)));
                fixed.push(t.elapsed().as_nanos() as f64);
            }
        }
        let mut random = Vec::with_capacity(iters * TOP_K);
        for _ in 0..iters * TOP_K {
            let k = rng.below(count);
            let t = Instant::now();
            std::hint::black_box(wm.range_quantile(lo, hi, k));
            random.push(t.elapsed().as_nanos() as f64);
        }
        if PROBE.contains(&p.as_str()) {
            headline.extend_from_slice(&fixed);
            headline.extend_from_slice(&random);
        }
        let label = if p.is_empty() { "<empty>" } else { p.as_str() };
        per_prefix.insert(
            label.to_string(),
            json!({ "count": count, "k_0_19": summary_us(fixed), "k_random": summary_us(random) }),
        );
    }

    // ── Top-20 总延迟：同前缀重复 vs 前缀轮换（后者削弱 L1/L2 复用）──
    let mut top20 = serde_json::Map::new();
    let mut top20_rot = serde_json::Map::new();
    for &(ref p, lo, hi) in ranges.iter().filter(|r| PROBE.contains(&r.0.as_str())) {
        let mut same = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t = Instant::now();
            top_k(&wm, r2l, lo, hi, &mut buf);
            same.push(t.elapsed().as_nanos() as f64);
            std::hint::black_box(&buf);
        }
        let mut rot = Vec::with_capacity(iters);
        for i in 0..iters {
            let (_, olo, ohi) = ranges[2 + i % EXTRA.len()];
            top_k(&wm, r2l, olo, ohi, &mut buf);
            std::hint::black_box(&buf);
            let t = Instant::now();
            top_k(&wm, r2l, lo, hi, &mut buf);
            rot.push(t.elapsed().as_nanos() as f64);
            std::hint::black_box(&buf);
        }
        let s = summary_us(same);
        let total = s["p50"].as_f64().unwrap();
        top20.insert(
            p.clone(),
            json!({ "total": total, "per_key": (total / TOP_K as f64 * 100.0).round() / 100.0, "dist": s }),
        );
        top20_rot.insert(p.clone(), summary_us(rot));
    }

    // ── Top-20：页已驻留但 CPU 缓存冷（每次前流过 64 MiB，冲掉 L1/L2/LLC）──
    let mut thrash = vec![1u64; 8 << 20];
    let mut top20_llc = serde_json::Map::new();
    let llc_iters = (iters / 5).max(50);
    for &(ref p, lo, hi) in ranges.iter().filter(|r| PROBE.contains(&r.0.as_str())) {
        let mut cold = Vec::with_capacity(llc_iters);
        for i in 0..llc_iters {
            let mut acc = 0u64;
            for w in thrash.iter_mut().step_by(8) {
                *w = w.wrapping_add(i as u64);
                acc ^= *w;
            }
            std::hint::black_box(acc);
            let t = Instant::now();
            top_k(&wm, r2l, lo, hi, &mut buf);
            cold.push(t.elapsed().as_nanos() as f64);
            std::hint::black_box(&buf);
        }
        top20_llc.insert(p.clone(), summary_us(cold));
    }
    drop(thrash);

    let rq = summary_us(headline);
    let (p50, p95) = (rq["p50"].as_f64().unwrap(), rq["p95"].as_f64().unwrap());
    let gate = if p50 > 20.0 {
        "REASSESS: p50 > 20 μs — WM as per-key main path needs re-evaluation"
    } else if p95 <= 20.0 {
        "PASS: p95 <= 20 μs"
    } else {
        "BORDERLINE: p50 <= 20 μs < p95"
    };

    println!();
    println!(
        "n={} W={} wm_bytes={} timer_overhead_ns={timer_ns:.0}",
        wm.len(),
        wm.bit_width(),
        wm.size_bytes()
    );
    println!("range_quantile warm (z+zh, k∈0..19 & random k): {rq}");
    for p in PROBE {
        println!("top20[{p}] same-prefix: {}", top20[p]);
        println!("top20[{p}] rotating   : {}", top20_rot[p]);
        println!("top20[{p}] cpu-cache-cold: {}", top20_llc[p]);
    }
    println!("GATE: {gate}");

    Ok((
        json!({
            "mode": "warm",
            "madvise": args.advice,
            "n": wm.len(),
            "W": wm.bit_width(),
            "wm_bytes": wm.size_bytes(),
            "timer_overhead_ns": timer_ns,
            "iters": iters,
            "range_quantile_warm_us": rq,
            "range_quantile_by_prefix": per_prefix,
            "top20_warm_us": top20,
            "top20_warm_rotating_us": top20_rot,
            "top20_cpu_cache_cold_us": top20_llc,
            "oracle_match": oracle,
            "oracle_random_ranges": random_ok,
            "gate": gate,
            "build": cfg_summary(),
        }),
        all_ok,
    ))
}

fn cfg_summary() -> Value {
    json!({
        "debug_assertions": cfg!(debug_assertions),
        "target_feature_popcnt": cfg!(target_feature = "popcnt"),
    })
}

// ── cold ──────────────────────────────────────────────────────────────

fn run_cold(args: &Args) -> Res<(Value, bool)> {
    let fx = &args.fixture;
    let wm_path = fx.join("wm.bin");
    if !wm_path.is_file() {
        return Err("wm.bin missing — run --mode build first (cold must not build)".into());
    }
    let ranges = prefix_ranges(fx)?;
    let oracle: Vec<Vec<(u32, u32)>> = PROBE
        .iter()
        .map(|p| oracle_top20(fx, p))
        .collect::<Res<_>>()?;
    let mut buf = Vec::with_capacity(TOP_K);

    for name in ["wm.bin", "rank_to_lex.u32"] {
        evict(&File::open(fx.join(name)).map_err(|e| e.to_string())?)?;
    }

    let f0 = faults();
    let t0 = Instant::now();
    let (_f1, wm_map) = map_file(&wm_path, &args.advice)?;
    let (_f2, r2l_map) = map_file(&fx.join("rank_to_lex.u32"), &args.advice)?;
    let resident_before = (resident_pages(&wm_map), resident_pages(&r2l_map));
    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    let r2l_m = U32s::new(r2l_map)?;
    let r2l = r2l_m.get();
    let open_us = t0.elapsed().as_secs_f64() * 1e6;
    let f1 = faults();

    let mut steps = Vec::new();
    let mut ok = true;
    let plan = [
        ("z", 0usize, "first"),
        ("z", 0, "second"),
        ("zh", 1, "first"),
    ];
    for (p, oi, tag) in plan {
        let &(_, lo, hi) = ranges.iter().find(|r| r.0 == p).unwrap();
        let fa = faults();
        let t = Instant::now();
        top_k(&wm, r2l, lo, hi, &mut buf);
        let us = t.elapsed().as_secs_f64() * 1e6;
        let fb = faults();
        let matched = buf == oracle[oi];
        ok &= matched;
        steps.push(json!({
            "prefix": p,
            "run": tag,
            "top20_us": (us * 10.0).round() / 10.0,
            "major_faults": fb.0 - fa.0,
            "minor_faults": fb.1 - fa.1,
            "oracle_match": matched,
        }));
    }
    let e2e_first_z_us = open_us + steps[0]["top20_us"].as_f64().unwrap();
    let resident_after = (resident_pages(&wm.buffer().0), resident_pages(&r2l_m.0));

    println!(
        "cold (madvise={}): resident pages before wm={} r2l={}",
        args.advice, resident_before.0, resident_before.1
    );
    println!(
        "open+header: {open_us:.1} μs, faults maj={} min={}",
        f1.0 - f0.0,
        f1.1 - f0.1
    );
    for s in &steps {
        println!("  {s}");
    }
    println!("e2e first z (open + top20) = {e2e_first_z_us:.1} μs");
    println!(
        "resident pages after: wm={} ({} KiB) r2l={} ({} KiB)",
        resident_after.0,
        resident_after.0 * 4,
        resident_after.1,
        resident_after.1 * 4
    );

    Ok((
        json!({
            "mode": "cold",
            "madvise": args.advice,
            "evict": "posix_fadvise(POSIX_FADV_DONTNEED) on wm.bin + rank_to_lex.u32",
            "resident_pages_before": { "wm": resident_before.0, "rank_to_lex": resident_before.1 },
            "open_us": (open_us * 10.0).round() / 10.0,
            "open_faults": { "major": f1.0 - f0.0, "minor": f1.1 - f0.1 },
            "steps": steps,
            "e2e_first_z_us": (e2e_first_z_us * 10.0).round() / 10.0,
            "resident_pages_after": { "wm": resident_after.0, "rank_to_lex": resident_after.1 },
            "prefix_lookup": "precomputed prefix_ranges.json (Phase-1 has no Radix index)",
            "oracle_match": ok,
        }),
        ok,
    ))
}
