//! V8 Phase-2 cold-mitigation probe（A 预取 / B 交错布局；C 暂缓）。
//!
//! ```bash
//! python3 scripts/v8-wm-phase2-prepare.py   # 可选；本探针不依赖短前缀表
//! cargo run --release -p auri-lexical --example v8_wm_phase2_cold_bench -- \
//!   --fixture data/v8-wm-probe --variant build_interleaved
//! cargo run --release -p auri-lexical --example v8_wm_phase2_cold_bench -- \
//!   --fixture data/v8-wm-probe --variant baseline --mode cold
//! cargo run --release -p auri-lexical --example v8_wm_phase2_cold_bench -- \
//!   --fixture data/v8-wm-probe --variant prefetch --mode cold
//! cargo run --release -p auri-lexical --example v8_wm_phase2_cold_bench -- \
//!   --fixture data/v8-wm-probe --variant interleaved --mode cold
//! cargo run --release -p auri-lexical --example v8_wm_phase2_cold_bench -- \
//!   --fixture data/v8-wm-probe --variant interleaved --mode warm
//! ```
//!
//! Exit: 0 成功（含 gate 未过但 Oracle 一致）；1 IO；2 参数；4 Oracle 不一致；5 gate FAIL。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use auri_lexical::wavelet_matrix::{Layout, WaveletMatrix};
use memmap2::{Advice, Mmap};
use serde_json::{json, Value};

const TOP_K: usize = 20;
const PROBE: [&str; 2] = ["z", "zh"];

type Res<T> = Result<T, String>;

struct Args {
    fixture: PathBuf,
    variant: String,
    mode: String,
    report: Option<PathBuf>,
    advice: String,
    iters: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        fixture: PathBuf::from("data/v8-wm-probe"),
        variant: "baseline".into(),
        mode: "cold".into(),
        report: None,
        advice: "random".into(),
        iters: 500,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--fixture" => a.fixture = PathBuf::from(val()?),
            "--variant" => a.variant = val()?,
            "--mode" => a.mode = val()?,
            "--report" => a.report = Some(PathBuf::from(val()?)),
            "--madvise" => a.advice = val()?,
            "--iters" => a.iters = val()?.parse().map_err(|e| format!("--iters: {e}"))?,
            "-h" | "--help" => {
                return Err("v8_wm_phase2_cold_bench --fixture DIR \
                     --variant baseline|prefetch|interleaved|build_interleaved \
                     [--mode warm|cold] [--madvise normal|random] [--report PATH]"
                    .into());
            }
            other => return Err(format!("unknown arg: {other}")),
        }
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

    if args.variant == "short_table" || args.variant == "prefetch_plus_table" {
        // C 路径就绪：需要 phase2/short_prefix_*（scripts/v8-wm-phase2-prepare.py）
    }

    let result = match args.variant.as_str() {
        "build_interleaved" => run_build_interleaved(&args),
        "short_table" => run_short_table(&args),
        "prefetch_plus_table" => run_prefetch_plus_table(&args),
        "abc" => run_abc(&args),
        "baseline" | "prefetch" | "interleaved" => match args.mode.as_str() {
            "warm" => run_warm(&args),
            "cold" => run_cold(&args),
            other => Err(format!("bad --mode {other}")),
        },
        other => Err(format!("bad --variant {other}")),
    };

    match result {
        Ok((report, outcome)) => {
            if let Some(path) = &args.report {
                let body = serde_json::to_string_pretty(&report).unwrap() + "\n";
                if let Err(e) = fs::write(path, body) {
                    eprintln!("write report: {e}");
                    return ExitCode::from(1);
                }
            }
            match outcome {
                Outcome::Ok => ExitCode::SUCCESS,
                Outcome::OracleFail => {
                    eprintln!("ORACLE MISMATCH");
                    ExitCode::from(4)
                }
                Outcome::GateFail => {
                    eprintln!("GATE FAIL (oracle ok)");
                    ExitCode::from(5)
                }
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Ok,
    OracleFail,
    GateFail,
}

// ── IO helpers ────────────────────────────────────────────────────────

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
    for p in PROBE {
        let e = v.get(p).ok_or(format!("missing prefix {p}"))?;
        out.push((
            p.to_string(),
            e["lo"].as_u64().ok_or("lo")? as usize,
            e["hi"].as_u64().ok_or("hi")? as usize,
        ));
    }
    Ok(out)
}

fn oracle_top20(fixture: &Path, prefix: &str) -> Res<Vec<(u32, u32)>> {
    let v = read_json(&fixture.join(format!("oracle/top20_{prefix}.json")))?;
    let arr = v["top20"].as_array().ok_or("top20")?;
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

struct Words(Mmap);
impl Words {
    fn new(map: Mmap) -> Res<Self> {
        // SAFETY: u64 无陷阱表示；下方检查对齐。
        let (pre, _, post) = unsafe { map.align_to::<u64>() };
        if !pre.is_empty() || !post.is_empty() {
            return Err("wm not 8-byte aligned".into());
        }
        Ok(Self(map))
    }
}
impl AsRef<[u64]> for Words {
    fn as_ref(&self) -> &[u64] {
        // SAFETY: 构造时已验证。
        unsafe { self.0.align_to::<u64>().1 }
    }
}

struct U32s(Mmap);
impl U32s {
    fn new(map: Mmap) -> Res<Self> {
        // SAFETY: 同上。
        let (pre, _, post) = unsafe { map.align_to::<u32>() };
        if !pre.is_empty() || !post.is_empty() {
            return Err("u32 map not aligned".into());
        }
        Ok(Self(map))
    }
    fn get(&self) -> &[u32] {
        // SAFETY: 构造时已验证。
        unsafe { self.0.align_to::<u32>().1 }
    }
    fn buffer_map(&self) -> &Mmap {
        &self.0
    }
}

fn map_file(path: &Path, advice: Advice) -> Res<(File, Mmap)> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: 只读；夹具在探针期间不被改写。
    let m = unsafe { Mmap::map(&f) }.map_err(|e| format!("mmap {}: {e}", path.display()))?;
    m.advise(advice).map_err(|e| format!("madvise: {e}"))?;
    Ok((f, m))
}

fn advice_from(s: &str) -> Res<Advice> {
    match s {
        "normal" => Ok(Advice::Normal),
        "random" => Ok(Advice::Random),
        other => Err(format!("bad --madvise {other}")),
    }
}

fn faults() -> (i64, i64) {
    // SAFETY: getrusage 写入调用方缓冲。
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

/// 当前线程的缺页计数（Linux RUSAGE_THREAD）。
///
/// 用于 A+C 并发场景：预取线程的缺页不能被算到按键线程头上。
fn faults_thread() -> (i64, i64) {
    // SAFETY: getrusage 写入调用方缓冲。
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

fn evict(file: &File) -> Res<()> {
    // SAFETY: 合法 fd；len=0 → EOF。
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
    // SAFETY: mmap 页对齐；vec 覆盖全部页。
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

/// 顺序触碰每个页，强制驻留（同步预取完成）。
fn touch_pages(map: &Mmap) -> u64 {
    let page = 4096usize;
    let mut acc = 0u64;
    let bytes = map.as_ref();
    let mut off = 0usize;
    while off < bytes.len() {
        acc ^= bytes[off] as u64;
        off += page;
    }
    if let Some(&b) = bytes.last() {
        acc ^= b as u64;
    }
    std::hint::black_box(acc)
}

fn write_wm_file(path: &Path, words: &[u64]) -> Res<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let f = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut w = BufWriter::new(&f);
    for word in words {
        w.write_all(&word.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(())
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
        let rank = wm.range_quantile(lo, hi, k).expect("k in range");
        out.push((rank, r2l[rank as usize]));
    }
}

fn wm_path(args: &Args) -> PathBuf {
    match args.variant.as_str() {
        "interleaved" => args.fixture.join("phase2/wm_interleaved.bin"),
        _ => args.fixture.join("wm.bin"),
    }
}

// ── build interleaved ─────────────────────────────────────────────────

fn run_build_interleaved(args: &Args) -> Res<(Value, Outcome)> {
    let rank_by_lex = read_u32s(&args.fixture.join("rank_by_lex.u32"))?;
    let t = Instant::now();
    let wm = WaveletMatrix::build_interleaved(&rank_by_lex);
    let build_ms = t.elapsed().as_secs_f64() * 1e3;
    assert_eq!(wm.layout(), Layout::Interleaved);

    let path = args.fixture.join("phase2/wm_interleaved.bin");
    write_wm_file(&path, wm.as_words())?;

    let sep = WaveletMatrix::build(&rank_by_lex);
    let mut ok = true;
    for k in [0usize, 1, 19, rank_by_lex.len() / 2, rank_by_lex.len() - 1] {
        ok &= wm.range_quantile(0, rank_by_lex.len(), k)
            == sep.range_quantile(0, rank_by_lex.len(), k);
    }
    for (i, &v) in rank_by_lex.iter().enumerate().step_by(997) {
        ok &= wm.access(i) == Some(v);
    }

    println!(
        "interleaved n={} W={} build_ms={build_ms:.1} bytes={} ({:.2} MiB) vs_sep_ok={ok}",
        wm.len(),
        wm.bit_width(),
        wm.size_bytes(),
        wm.size_bytes() as f64 / 1048576.0
    );
    Ok((
        json!({
            "variant": "build_interleaved",
            "n": wm.len(),
            "W": wm.bit_width(),
            "layout": "interleaved",
            "build_ms": (build_ms * 10.0).round() / 10.0,
            "wm_bytes": wm.size_bytes(),
            "path": path.display().to_string(),
            "matches_separated_spot": ok,
        }),
        if ok { Outcome::Ok } else { Outcome::OracleFail },
    ))
}

// ── C: short-prefix table (cold first screen, no WM touch) ─────────────

struct ShortTable {
    pair_offset: usize,
    top_k: usize,
}

fn short_table_slot(fixture: &Path, prefix: &str) -> Res<ShortTable> {
    let v = read_json(&fixture.join("phase2/short_prefix_index.json"))?;
    let e = v
        .get(prefix)
        .ok_or(format!("phase2 index missing {prefix}"))?;
    Ok(ShortTable {
        pair_offset: e["pair_offset"].as_u64().ok_or("pair_offset")? as usize,
        top_k: e["top_k"].as_u64().ok_or("top_k")? as usize,
    })
}

/// 从表行读 Top-K，返回 (frequency_rank, lex_ordinal)。只触碰表页。
#[inline(never)]
fn read_table_row(table: &[u32], slot: &ShortTable, out: &mut Vec<(u32, u32)>) {
    out.clear();
    let base = slot.pair_offset * 2;
    for j in 0..slot.top_k {
        out.push((table[base + 2 * j], table[base + 2 * j + 1]));
    }
}

fn run_short_table(args: &Args) -> Res<(Value, Outcome)> {
    let table_path = args.fixture.join("phase2/short_prefix_top20.u32");
    if !table_path.is_file() {
        return Err(format!(
            "{} missing — run: python3 scripts/v8-wm-phase2-prepare.py",
            table_path.display()
        ));
    }
    let z_slot = short_table_slot(&args.fixture, "z")?;
    let zh_slot = short_table_slot(&args.fixture, "zh")?;
    let z_oracle = oracle_top20(&args.fixture, "z")?;
    let zh_oracle = oracle_top20(&args.fixture, "zh")?;
    let table_bytes = fs::metadata(&table_path).map_err(|e| e.to_string())?.len();

    // 驱逐：表 + WM + r2l（证明首屏不依赖后两者）
    evict(&File::open(&table_path).map_err(|e| e.to_string())?)?;
    for name in ["wm.bin", "rank_to_lex.u32"] {
        let p = args.fixture.join(name);
        if p.is_file() {
            evict(&File::open(&p).map_err(|e| e.to_string())?)?;
        }
    }

    let mut buf = Vec::with_capacity(TOP_K);
    let _f0 = faults();
    let t_open = Instant::now();
    let advice = advice_from(&args.advice)?;
    let (_ft, table_map) = map_file(&table_path, advice)?;
    let table_holder = U32s::new(table_map)?;
    let table = table_holder.get();
    let open_us = t_open.elapsed().as_secs_f64() * 1e6;
    let resident_before = resident_pages(table_holder.buffer_map());

    let f1 = faults();
    let t = Instant::now();
    read_table_row(table, &z_slot, &mut buf);
    let z_us = t.elapsed().as_secs_f64() * 1e6;
    let f2 = faults();
    let z_ok = buf == z_oracle;

    let t = Instant::now();
    read_table_row(table, &zh_slot, &mut buf);
    let zh_us = t.elapsed().as_secs_f64() * 1e6;
    let f3 = faults();
    let zh_ok = buf == zh_oracle;

    let major_z = f2.0 - f1.0;
    let e2e = open_us + z_us;
    let gate = if !(z_ok && zh_ok) {
        "FAIL C3: table/oracle mismatch"
    } else if major_z <= 2 {
        "PASS C3: cold first screen major ≤ 2, no WM touch"
    } else {
        "FAIL C3: cold first screen major > 2"
    };
    println!(
        "short_table bytes={table_bytes} resident_before={resident_before} \
         z: major={major_z} min={} {z_us:.1}μs  zh: major={} {zh_us:.1}μs  \
         e2e={e2e:.1}μs oracle={}",
        f2.1 - f1.1,
        f3.0 - f2.0,
        z_ok && zh_ok
    );
    println!("GATE: {gate}");

    Ok((
        json!({
            "variant": "short_table",
            "mode": "cold",
            "madvise": args.advice,
            "table_bytes": table_bytes,
            "table_pages": (table_bytes as usize).div_ceil(4096),
            "resident_table_pages_before_query": resident_before,
            "open_us": (open_us * 10.0).round() / 10.0,
            "first_z": { "major_faults": major_z, "minor_faults": f2.1 - f1.1,
                          "us": (z_us * 10.0).round() / 10.0, "oracle_match": z_ok },
            "first_zh": { "major_faults": f3.0 - f2.0, "us": (zh_us * 10.0).round() / 10.0,
                           "oracle_match": zh_ok },
            "e2e_first_z_us": (e2e * 10.0).round() / 10.0,
            "wm_touched": false,
            "rank_to_lex_touched": false,
            "gate": gate,
        }),
        if !(z_ok && zh_ok) {
            Outcome::OracleFail
        } else if gate.starts_with("FAIL") {
            Outcome::GateFail
        } else {
            Outcome::Ok
        },
    ))
}

fn run_prefetch_plus_table(args: &Args) -> Res<(Value, Outcome)> {
    let table_path = args.fixture.join("phase2/short_prefix_top20.u32");
    let wm_path = args.fixture.join("wm.bin");
    let r2l_path = args.fixture.join("rank_to_lex.u32");
    for p in [&table_path, &wm_path, &r2l_path] {
        if !p.is_file() {
            return Err(format!("{} missing", p.display()));
        }
    }
    let z_slot = short_table_slot(&args.fixture, "z")?;
    let ranges = prefix_ranges(&args.fixture)?;
    let z_oracle = oracle_top20(&args.fixture, "z")?;
    let mut buf = Vec::with_capacity(TOP_K);
    let advice = advice_from(&args.advice)?;

    for p in [&table_path, &wm_path, &r2l_path] {
        evict(&File::open(p).map_err(|e| e.to_string())?)?;
    }

    let t0 = Instant::now();
    let (_ft, table_map) = map_file(&table_path, advice)?;
    let (_fw, wm_map) = map_file(&wm_path, advice)?;
    let (_fr, r2l_map) = map_file(&r2l_path, advice)?;
    let table_holder = U32s::new(table_map)?;
    let table = table_holder.get();
    let open_us = t0.elapsed().as_secs_f64() * 1e6;

    // 异步预取 WM + r2l；主线程立刻走短表出首屏。
    // 注意：缺页按线程计（RUSAGE_THREAD），否则并发预取的缺页会污染首屏数字。
    let f_before_screen = faults_thread();
    let (screen_us, prefetch_us, prefetch_major) = std::thread::scope(|s| {
        let t = s.spawn(|| {
            let pf0 = faults_thread();
            let start = Instant::now();
            let _ = wm_map.advise(Advice::WillNeed);
            let _ = r2l_map.advise(Advice::WillNeed);
            let acc = touch_pages(&wm_map) ^ touch_pages(&r2l_map);
            std::hint::black_box(acc);
            let us = start.elapsed().as_secs_f64() * 1e6;
            (us, faults_thread().0 - pf0.0)
        });
        let t_screen = Instant::now();
        read_table_row(table, &z_slot, &mut buf);
        let screen = t_screen.elapsed().as_secs_f64() * 1e6;
        let (pf, pf_major) = t
            .join()
            .map_err(|_| "prefetch thread panicked".to_string())?;
        Ok::<_, String>((screen, pf, pf_major))
    })?;
    let f_after_screen = faults_thread();
    let screen_ok = buf == z_oracle;
    let screen_major = f_after_screen.0 - f_before_screen.0;

    // 翻页：k=20..39 走 WM（应已在预取后驻留）
    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    let r2l_m = U32s::new(r2l_map)?;
    let r2l = r2l_m.get();
    let &(_, lo, hi) = ranges.iter().find(|r| r.0 == "z").unwrap();
    let f_before_page = faults_thread();
    let t_page = Instant::now();
    let mut page2 = Vec::with_capacity(TOP_K);
    for k in TOP_K..(TOP_K * 2) {
        match wm.range_quantile(lo, hi, k) {
            Some(rank) => page2.push((rank, r2l[rank as usize])),
            None => break,
        }
    }
    let page_us = t_page.elapsed().as_secs_f64() * 1e6;
    let f_after_page = faults_thread();
    let page_major = f_after_page.0 - f_before_page.0;
    // 翻页正确性：与暴力排序一致（该区间第 20..39 名）
    let mut sorted = read_u32s(&args.fixture.join("rank_by_lex.u32"))?[lo..hi].to_vec();
    sorted.sort_unstable();
    let page_ok = page2
        .iter()
        .enumerate()
        .all(|(i, &(rank, lex))| rank == sorted[TOP_K + i] && r2l[rank as usize] == lex);

    let gate = if !(screen_ok && page_ok) {
        "FAIL C4: table/page oracle mismatch"
    } else if screen_major <= 2 && page_major == 0 {
        "PASS C4: first screen major ≤ 2; pagination after prefetch major = 0"
    } else {
        "FAIL C4: screen major > 2 or pagination major != 0"
    };
    println!(
        "prefetch_plus_table: screen major={screen_major} {screen_us:.1}μs (oracle {screen_ok}), \
         prefetch {prefetch_us:.1}μs major={prefetch_major} (bg thread), \
         page k=20..39 major={page_major} {page_us:.1}μs (oracle {page_ok})"
    );
    println!("GATE: {gate}");

    Ok((
        json!({
            "variant": "prefetch_plus_table",
            "mode": "cold",
            "madvise": args.advice,
            "open_us": (open_us * 10.0).round() / 10.0,
            "first_screen": { "major_faults": screen_major,
                               "us": (screen_us * 10.0).round() / 10.0,
                               "oracle_match": screen_ok, "source": "short_prefix_table" },
            "prefetch_us": (prefetch_us * 10.0).round() / 10.0,
            "prefetch_major_faults": prefetch_major,
            "pagination_k20_39": { "major_faults": page_major,
                                    "us": (page_us * 10.0).round() / 10.0,
                                    "oracle_match": page_ok, "source": "wavelet_matrix" },
            "gate": gate,
        }),
        if !(screen_ok && page_ok) {
            Outcome::OracleFail
        } else if gate.starts_with("FAIL") {
            Outcome::GateFail
        } else {
            Outcome::Ok
        },
    ))
}

// ── A+B+C: interleaved WM + background prefetch + short table ──────────

fn top20_total_stats<B: AsRef<[u64]>>(
    wm: &WaveletMatrix<B>,
    r2l: &[u32],
    lo: usize,
    hi: usize,
    reps: usize,
    buf: &mut Vec<(u32, u32)>,
) -> (f64, f64) {
    let mut v = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        top_k(wm, r2l, lo, hi, buf);
        v.push(t.elapsed().as_nanos() as f64 / 1000.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (
        (v[v.len() / 2] * 100.0).round() / 100.0,
        (v[((v.len() - 1) as f64 * 0.95) as usize] * 100.0).round() / 100.0,
    )
}

fn percentile_us(v: &[f64], p: f64) -> f64 {
    let i = ((v.len() - 1) as f64 * p) as usize;
    (v[i] / 10.0).round() / 100.0
}

fn run_abc(args: &Args) -> Res<(Value, Outcome)> {
    let table_path = args.fixture.join("phase2/short_prefix_top20.u32");
    let wm_path_abc = args.fixture.join("phase2/wm_interleaved.bin");
    let r2l_path = args.fixture.join("rank_to_lex.u32");
    for p in [&table_path, &wm_path_abc, &r2l_path] {
        if !p.is_file() {
            return Err(format!(
                "{} missing (run build_interleaved + phase2 prepare)",
                p.display()
            ));
        }
    }
    let z_slot = short_table_slot(&args.fixture, "z")?;
    let ranges = prefix_ranges(&args.fixture)?;
    let z_oracle = oracle_top20(&args.fixture, "z")?;
    let zh_oracle = oracle_top20(&args.fixture, "zh")?;
    let advice = advice_from(&args.advice)?;
    let table_bytes = fs::metadata(&table_path).map_err(|e| e.to_string())?.len();
    let wm_bytes = fs::metadata(&wm_path_abc).map_err(|e| e.to_string())?.len();
    let r2l_bytes = fs::metadata(&r2l_path).map_err(|e| e.to_string())?.len();

    for p in [&table_path, &wm_path_abc, &r2l_path] {
        evict(&File::open(p).map_err(|e| e.to_string())?)?;
    }

    let t0 = Instant::now();
    let (_ft, table_map) = map_file(&table_path, advice)?;
    let (_fw, wm_map) = map_file(&wm_path_abc, advice)?;
    let (_fr, r2l_map) = map_file(&r2l_path, advice)?;
    let table_holder = U32s::new(table_map)?;
    let table = table_holder.get();
    let open_us = t0.elapsed().as_secs_f64() * 1e6;

    // 首屏（按键线程）与后台预取并发；缺页按线程计，互不污染。
    let mut buf = Vec::with_capacity(TOP_K);
    let f_before_screen = faults_thread();
    let (screen_us, prefetch_us, prefetch_major) = std::thread::scope(|s| {
        let t = s.spawn(|| {
            let pf0 = faults_thread();
            let start = Instant::now();
            let _ = wm_map.advise(Advice::WillNeed);
            let _ = r2l_map.advise(Advice::WillNeed);
            let acc = touch_pages(&wm_map) ^ touch_pages(&r2l_map);
            std::hint::black_box(acc);
            let us = start.elapsed().as_secs_f64() * 1e6;
            (us, faults_thread().0 - pf0.0)
        });
        let t_screen = Instant::now();
        read_table_row(table, &z_slot, &mut buf);
        let screen = t_screen.elapsed().as_secs_f64() * 1e6;
        let (pf, pf_major) = t
            .join()
            .map_err(|_| "prefetch thread panicked".to_string())?;
        Ok::<_, String>((screen, pf, pf_major))
    })?;
    let screen_major = faults_thread().0 - f_before_screen.0;
    let screen_ok = buf == z_oracle;
    let resident_after = (resident_pages(&wm_map), resident_pages(&r2l_map));

    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    if wm.layout() != Layout::Interleaved {
        return Err("abc expects interleaved layout".into());
    }
    let r2l_m = U32s::new(r2l_map)?;
    let r2l = r2l_m.get();

    // 翻页 k=20..39：预取完成后应 0 major。
    let &(_, zlo, zhi) = ranges.iter().find(|r| r.0 == "z").unwrap();
    let &(_, zhlo, zhhi) = ranges.iter().find(|r| r.0 == "zh").unwrap();
    let f_before_page = faults_thread();
    let t_page = Instant::now();
    let mut page2 = Vec::with_capacity(TOP_K);
    for k in TOP_K..(TOP_K * 2) {
        match wm.range_quantile(zlo, zhi, k) {
            Some(rank) => page2.push((rank, r2l[rank as usize])),
            None => break,
        }
    }
    let page_us = t_page.elapsed().as_secs_f64() * 1e6;
    let page_major = faults_thread().0 - f_before_page.0;
    let mut sorted = read_u32s(&args.fixture.join("rank_by_lex.u32"))?[zlo..zhi].to_vec();
    sorted.sort_unstable();
    let page_ok = page2
        .iter()
        .enumerate()
        .all(|(i, &(rank, lex))| rank == sorted[TOP_K + i] && r2l[rank as usize] == lex);

    // Warm：预取后整表驻留，测逐键分布与 Top-20 合计。
    let mut lat = Vec::with_capacity(args.iters * TOP_K);
    for it in 0..args.iters {
        let (lo, hi) = if it % 2 == 0 {
            (zlo, zhi)
        } else {
            (zhlo, zhhi)
        };
        for k in 0..TOP_K {
            let t = Instant::now();
            std::hint::black_box(wm.range_quantile(lo, hi, k));
            lat.push(t.elapsed().as_nanos() as f64);
        }
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let warm = (
        percentile_us(&lat, 0.50),
        percentile_us(&lat, 0.95),
        percentile_us(&lat, 0.99),
    );
    let (z_p50, z_p95) = top20_total_stats(&wm, r2l, zlo, zhi, args.iters, &mut buf);
    let z_ok = buf == z_oracle;
    let (zh_p50, zh_p95) = top20_total_stats(&wm, r2l, zhlo, zhhi, args.iters, &mut buf);
    let zh_ok = buf == zh_oracle;

    let ok = screen_ok && page_ok && z_ok && zh_ok;
    let gate = if !ok {
        "FAIL ABC: oracle mismatch"
    } else if screen_major > 2 {
        "FAIL ABC: first screen major > 2"
    } else if page_major != 0 {
        "FAIL ABC: pagination major != 0 after prefetch"
    } else if warm.1 > 0.80 {
        "FAIL ABC: warm p95 outside Phase-1×1.2 band"
    } else {
        "PASS ABC: screen major ≤ 2, pagination 0, warm p95 ≤ 0.80 μs"
    };
    println!(
        "abc: screen major={screen_major} {screen_us:.1}μs, prefetch {prefetch_us:.1}μs major={prefetch_major}, \
         page20_39 major={page_major} {page_us:.1}μs, warm p50={} p95={} p99={}μs, \
         top20 z p50={z_p50} zh p50={zh_p50}, resident wm={} r2l={}",
        warm.0,
        warm.1,
        warm.2,
        resident_after.0,
        resident_after.1
    );
    println!("GATE: {gate}");

    let total_resident = table_bytes + wm_bytes + r2l_bytes;
    Ok((
        json!({
            "variant": "abc",
            "mode": "cold_then_warm",
            "layout": "interleaved",
            "madvise": args.advice,
            "table_bytes": table_bytes,
            "wm_bytes": wm_bytes,
            "rank_to_lex_bytes": r2l_bytes,
            "total_footprint_bytes": total_resident,
            "open_us": (open_us * 10.0).round() / 10.0,
            "first_screen": { "major_faults": screen_major,
                              "us": (screen_us * 10.0).round() / 10.0,
                              "oracle_match": screen_ok, "source": "short_prefix_table" },
            "prefetch_us": (prefetch_us * 10.0).round() / 10.0,
            "prefetch_major_faults": prefetch_major,
            "resident_pages_after_prefetch": { "wm": resident_after.0, "rank_to_lex": resident_after.1 },
            "pagination_k20_39": { "major_faults": page_major,
                                    "us": (page_us * 10.0).round() / 10.0,
                                    "oracle_match": page_ok },
            "range_quantile_warm_us": { "p50": warm.0, "p95": warm.1, "p99": warm.2 },
            "top20_warm_us": { "z": { "p50": z_p50, "p95": z_p95 }, "zh": { "p50": zh_p50, "p95": zh_p95 } },
            "gate": gate,
        }),
        if !ok {
            Outcome::OracleFail
        } else if gate.starts_with("FAIL") {
            Outcome::GateFail
        } else {
            Outcome::Ok
        },
    ))
}

// ── warm regression ───────────────────────────────────────────────────

fn run_warm(args: &Args) -> Res<(Value, Outcome)> {
    let path = wm_path(args);
    if !path.is_file() {
        return Err(format!(
            "{} missing — run build / build_interleaved",
            path.display()
        ));
    }
    let advice = advice_from(&args.advice)?;
    let (_f1, wm_map) = map_file(&path, advice)?;
    let (_f2, r2l_map) = map_file(&args.fixture.join("rank_to_lex.u32"), advice)?;
    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    let r2l = U32s::new(r2l_map)?;
    let r2l = r2l.get();
    let ranges = prefix_ranges(&args.fixture)?;
    let mut buf = Vec::with_capacity(TOP_K);

    // Touch warm working set.
    touch_pages(&wm.buffer().0);
    let _ = r2l.iter().step_by(1024).fold(0u32, |a, &x| a ^ x);

    let mut oracle_ok = true;
    let mut oracle = serde_json::Map::new();
    for (p, lo, hi) in &ranges {
        top_k(&wm, r2l, *lo, *hi, &mut buf);
        let want = oracle_top20(&args.fixture, p)?;
        let ok = buf == want;
        oracle_ok &= ok;
        oracle.insert(p.clone(), json!(ok));
        println!("oracle {p}: {}", if ok { "ok" } else { "MISMATCH" });
    }

    let mut lat = Vec::with_capacity(args.iters * TOP_K);
    let (_, lo, hi) = &ranges[0];
    for _ in 0..args.iters {
        for k in 0..TOP_K {
            let t = Instant::now();
            std::hint::black_box(wm.range_quantile(*lo, *hi, k));
            lat.push(t.elapsed().as_nanos() as f64);
        }
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let us = |v: f64| (v / 10.0).round() / 100.0;
    let p50 = us(lat[lat.len() / 2]);
    let p95 = us(lat[((lat.len() - 1) as f64 * 0.95) as usize]);
    let p99 = us(lat[((lat.len() - 1) as f64 * 0.99) as usize]);

    // random-k 采样：与 Phase-1 探针同口径（跨整段前缀随机取 k），
    // 更贴近真实「用户打一个字母后不同候选序号」的访问散布。
    let &(_, zlo, zhi) = ranges.iter().find(|r| r.0 == "z").unwrap();
    let &(_, zhlo, zhhi) = ranges.iter().find(|r| r.0 == "zh").unwrap();
    let mut rand_lat = Vec::with_capacity(args.iters * TOP_K);
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for it in 0..args.iters {
        let (lo, hi) = if it % 2 == 0 {
            (zlo, zhi)
        } else {
            (zhlo, zhhi)
        };
        let span = hi - lo;
        for _ in 0..TOP_K {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let k = ((seed >> 33) as usize) % span;
            let t = Instant::now();
            std::hint::black_box(wm.range_quantile(lo, hi, k));
            rand_lat.push(t.elapsed().as_nanos() as f64);
        }
    }
    rand_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rw = (
        percentile_us(&rand_lat, 0.50),
        percentile_us(&rand_lat, 0.95),
        percentile_us(&rand_lat, 0.99),
    );
    println!("warm random-k p50={} p95={} p99={} μs", rw.0, rw.1, rw.2);
    // Top-20 合计（逐前缀整轮计时），用于 A vs A+B 的端到端比较。
    let mut top20 = serde_json::Map::new();
    for (p, lo, hi) in &ranges {
        let (t50, t95) = top20_total_stats(&wm, r2l, *lo, *hi, args.iters, &mut buf);
        top20.insert(p.clone(), json!({ "p50": t50, "p95": t95 }));
        println!("warm top20[{p}] total p50={t50} p95={t95} μs");
    }
    println!(
        "warm range_quantile ({}) p50={p50} p95={p95} p99={p99} μs layout={:?}",
        args.variant,
        wm.layout()
    );

    // Phase-1 band was ~0.37 / 0.67; allow ×1.2 → 0.44 / 0.80 as soft note.
    let gate = if p95 <= 0.80 {
        "PASS warm p95 within Phase-1×1.2 band (~0.80 μs)"
    } else if p95 <= 1.2 {
        "BORDERLINE vs Phase-1×1.2"
    } else {
        "FAIL warm regression"
    };
    println!("GATE: {gate}");

    Ok((
        json!({
            "variant": args.variant,
            "mode": "warm",
            "layout": format!("{:?}", wm.layout()).to_lowercase(),
            "wm_bytes": wm.size_bytes(),
            "range_quantile_warm_us": { "p50": p50, "p95": p95, "p99": p99 },
            "top20_warm_total_us": top20,
            "oracle_match": oracle,
            "gate": gate,
        }),
        if !oracle_ok {
            Outcome::OracleFail
        } else if gate.starts_with("FAIL") {
            Outcome::GateFail
        } else {
            Outcome::Ok
        },
    ))
}

// ── cold ──────────────────────────────────────────────────────────────

fn run_cold(args: &Args) -> Res<(Value, Outcome)> {
    let path = wm_path(args);
    if !path.is_file() {
        return Err(format!(
            "{} missing — run phase1 build or --variant build_interleaved first",
            path.display()
        ));
    }
    let r2l_path = args.fixture.join("rank_to_lex.u32");
    let ranges = prefix_ranges(&args.fixture)?;
    let oracles: Vec<Vec<(u32, u32)>> = PROBE
        .iter()
        .map(|p| oracle_top20(&args.fixture, p))
        .collect::<Res<_>>()?;
    let mut buf = Vec::with_capacity(TOP_K);
    let advice = advice_from(&args.advice)?;

    // Evict backing files before mapping.
    evict(&File::open(&path).map_err(|e| e.to_string())?)?;
    evict(&File::open(&r2l_path).map_err(|e| e.to_string())?)?;

    let f0 = faults();
    let t_open = Instant::now();
    let (_fw, wm_map) = map_file(&path, advice)?;
    let (_fr, r2l_map) = map_file(&r2l_path, advice)?;
    let resident_before = (resident_pages(&wm_map), resident_pages(&r2l_map));
    let open_us = t_open.elapsed().as_secs_f64() * 1e6;

    let mut prefetch = json!(null);
    if args.variant == "prefetch" {
        let fa = faults();
        let t = Instant::now();
        // Prefer kernel willneed, then synchronous touch to declare HotReady.
        wm_map
            .advise(Advice::WillNeed)
            .map_err(|e| format!("willneed wm: {e}"))?;
        r2l_map
            .advise(Advice::WillNeed)
            .map_err(|e| format!("willneed r2l: {e}"))?;
        let acc = touch_pages(&wm_map) ^ touch_pages(&r2l_map);
        std::hint::black_box(acc);
        let prefetch_us = t.elapsed().as_secs_f64() * 1e6;
        let fb = faults();
        let res_after = (resident_pages(&wm_map), resident_pages(&r2l_map));
        prefetch = json!({
            "method": "MADV_WILLNEED + synchronous page touch",
            "prefetch_us": (prefetch_us * 10.0).round() / 10.0,
            "major_faults": fb.0 - fa.0,
            "minor_faults": fb.1 - fa.1,
            "resident_pages_after": { "wm": res_after.0, "rank_to_lex": res_after.1 },
        });
        println!(
            "prefetch: {prefetch_us:.1} μs major={} resident wm={} r2l={}",
            fb.0 - fa.0,
            res_after.0,
            res_after.1
        );
    }

    let wm = WaveletMatrix::from_words(Words::new(wm_map)?).map_err(|e| e.to_string())?;
    let r2l_m = U32s::new(r2l_map)?;
    let r2l = r2l_m.get();
    let f_open = faults();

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
        let matched = buf == oracles[oi];
        ok &= matched;
        let step = json!({
            "prefix": p,
            "run": tag,
            "top20_us": (us * 10.0).round() / 10.0,
            "major_faults": fb.0 - fa.0,
            "minor_faults": fb.1 - fa.1,
            "oracle_match": matched,
        });
        println!("  {step}");
        steps.push(step);
    }

    let first_z_major = steps[0]["major_faults"].as_i64().unwrap();
    let first_z_us = steps[0]["top20_us"].as_f64().unwrap();
    let e2e = open_us + first_z_us;
    let resident_after = (resident_pages(&wm.buffer().0), resident_pages(&r2l_m.0));

    let gate = match args.variant.as_str() {
        "prefetch" => {
            if first_z_major == 0 {
                "PASS C1: after prefetch, keydown major_faults = 0"
            } else {
                "FAIL C1: major_faults after prefetch != 0"
            }
        }
        "interleaved" => {
            // Paired baseline on this machine with madvise=random is 180.
            let reduction = 1.0 - (first_z_major as f64) / 180.0;
            if first_z_major <= 8 {
                "PASS C2: interleaved alone meets RFC ≤8 major"
            } else if reduction >= 0.40 {
                "PASS C2: major reduction ≥ 40% vs paired baseline 180"
            } else {
                "FAIL C2: major reduction < 40% vs paired baseline 180 (alone insufficient)"
            }
        }
        _ => {
            if first_z_major <= 8 {
                "PASS baseline vs RFC ≤8 (unexpected on SATA)"
            } else {
                "BASELINE: documents cold cost (expected OVER RFC ≤8)"
            }
        }
    };
    println!("GATE: {gate}");
    println!(
        "cold {} layout={:?} first_z major={} top20={:.1}μs e2e={:.1}μs",
        args.variant,
        wm.layout(),
        first_z_major,
        first_z_us,
        e2e
    );

    Ok((
        json!({
            "variant": args.variant,
            "mode": "cold",
            "madvise": args.advice,
            "layout": format!("{:?}", wm.layout()).to_lowercase(),
            "wm_path": path.display().to_string(),
            "wm_bytes": wm.size_bytes(),
            "resident_pages_before": { "wm": resident_before.0, "rank_to_lex": resident_before.1 },
            "open_us": (open_us * 10.0).round() / 10.0,
            "open_faults": { "major": f_open.0 - f0.0, "minor": f_open.1 - f0.1 },
            "prefetch": prefetch,
            "steps": steps,
            "e2e_first_z_us": (e2e * 10.0).round() / 10.0,
            "resident_pages_after": { "wm": resident_after.0, "rank_to_lex": resident_after.1 },
            "gate": gate,
            "oracle_match": ok,
            "first_z_major_faults": first_z_major,
            "baseline_random_major_ref": 180,
            "major_reduction_vs_baseline": if args.variant == "interleaved" {
                json!(((1.0 - first_z_major as f64 / 180.0) * 1000.0).round() / 1000.0)
            } else {
                json!(null)
            },
        }),
        if !ok {
            Outcome::OracleFail
        } else if gate.starts_with("FAIL") {
            Outcome::GateFail
        } else {
            Outcome::Ok
        },
    ))
}
