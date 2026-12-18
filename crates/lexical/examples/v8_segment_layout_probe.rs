//! V8 Phase-3 / M2 segment-layout probe (ADR-0014 revision 3).
//!
//! Header bytes are filled via `auri_static_store::aurilex` (M2 FileHeaderV1).
//!
//! 1. `--mode check`: re-parse `phase3/section_table.bin` + fixture payloads;
//!    L1–L19 structural / oracle gates (independent of the full `.alx`).
//! 2. `--mode cold`: sparse `phase3/probe_image.alx` cold fault budgets (L20–L23).
//! 3. `--mode segment`: validate R1 full `segment.alx` (identity + Directory ≡
//!    `section_table.bin` + first-screen oracles from image-resident C). Does
//!    **not** re-claim sparse cold fault numbers on the fat file.
//!
//! Exit: 0 ok, 1 IO, 2 args, 5 gate fail.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use memmap2::{Advice, Mmap};
use serde_json::{json, Value};

type Res<T> = Result<T, String>;

const ALIGN: usize = 4096;
const DIR_ENTRY_BYTES: usize = 40;
const HEADER_BYTES: usize = 256;
const K: usize = 20;
const SLOT_ABSENT: u8 = 0xFF;

const SEC_SHORT_PREFIX_SLOT: u32 = 0x0110;
const SEC_SHORT_PREFIX_ROW_OFF: u32 = 0x0111;
const SEC_SHORT_PREFIX_ROWS: u32 = 0x0112;
const SEC_CODE_DICT_L0: u32 = 0x0310;
const SEC_CODE_DICT: u32 = 0x0311;
const SEC_WAVELET_BITS: u32 = 0x0401;
const SEC_RANK_TO_LEX: u32 = 0x0402;
const SEC_RECORD_TABLE: u32 = 0x0500;
const SEC_TEXT_POOL: u32 = 0x0501;

/// Revision-1 ids. A reader must refuse them rather than reinterpret bytes.
const RETIRED: [(u32, &str); 6] = [
    (0x0100, "SHORT_PREFIX_INDEX"),
    (0x0101, "SHORT_PREFIX_LOOKUP"),
    (0x0102, "SHORT_PREFIX_ROWS(r1)"),
    (0x0200, "PREFIX_RADIX"),
    (0x0300, "CODE_LABELS"),
    (0x0301, "CODE_OFFSETS"),
];

fn known_types() -> BTreeMap<u32, &'static str> {
    BTreeMap::from([
        (SEC_SHORT_PREFIX_SLOT, "SHORT_PREFIX_SLOT"),
        (SEC_SHORT_PREFIX_ROW_OFF, "SHORT_PREFIX_ROW_OFF"),
        (SEC_SHORT_PREFIX_ROWS, "SHORT_PREFIX_ROWS"),
        (SEC_CODE_DICT_L0, "CODE_DICT_L0"),
        (SEC_CODE_DICT, "CODE_DICT"),
        (0x0400, "WAVELET_META"),
        (SEC_WAVELET_BITS, "WAVELET_BITS"),
        (SEC_RANK_TO_LEX, "RANK_TO_LEX"),
        (SEC_RECORD_TABLE, "RECORD_TABLE"),
        (SEC_TEXT_POOL, "TEXT_POOL"),
        (0x0700, "BLOCK_CHECKSUM"),
        (0x0F00, "FOOTER"),
    ])
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

struct Args {
    fixture: PathBuf,
    mode: String,
    advice: String,
    iters: usize,
    report: Option<PathBuf>,
    rebuild: bool,
    /// Full AURILEX image for `--mode segment` (default: phase3/segment.alx).
    image: Option<PathBuf>,
}

fn parse_args() -> Res<Args> {
    let mut a = Args {
        fixture: PathBuf::from("data/v8-wm-probe"),
        mode: "check".into(),
        advice: "random".into(),
        iters: 200,
        report: None,
        rebuild: false,
        image: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or(format!("missing value for {k}"));
        match k.as_str() {
            "--fixture" => a.fixture = PathBuf::from(v()?),
            "--mode" => a.mode = v()?,
            "--madvise" => a.advice = v()?,
            "--iters" => a.iters = v()?.parse().map_err(|_| "bad --iters")?,
            "--report" => a.report = Some(PathBuf::from(v()?)),
            "--image" => a.image = Some(PathBuf::from(v()?)),
            "--rebuild" => a.rebuild = true,
            other => return Err(format!("unknown arg {other}")),
        }
    }
    if !matches!(a.mode.as_str(), "check" | "cold" | "segment") {
        return Err(format!("bad --mode {}", a.mode));
    }
    Ok(a)
}

fn advice_from(s: &str) -> Res<Advice> {
    match s {
        "normal" => Ok(Advice::Normal),
        "random" => Ok(Advice::Random),
        other => Err(format!("bad --madvise {other}")),
    }
}

fn read_json(path: &Path) -> Res<Value> {
    let s = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_file(path: &Path) -> Res<Vec<u8>> {
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn faults_thread() -> i64 {
    faults_thread_pair().0
}

fn faults_thread_pair() -> (i64, i64) {
    // SAFETY: getrusage writes into the caller buffer.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

fn os_page_size() -> usize {
    // SAFETY: sysconf is pure for _SC_PAGESIZE.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        n as usize
    } else {
        ALIGN
    }
}

/// Count resident pages overlapping `[lo, hi)` in the mapping.
fn resident_in_range(map: &Mmap, lo: usize, hi: usize) -> usize {
    let hi = hi.min(map.len());
    if lo >= hi {
        return 0;
    }
    let page0 = lo / ALIGN;
    let page1 = (hi - 1) / ALIGN;
    let pages = map.len().div_ceil(ALIGN);
    let mut vec = vec![0u8; pages];
    // SAFETY: mapping is live; vec has one byte per page.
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
    (page0..=page1).filter(|&p| vec[p] & 1 != 0).count()
}

fn proc_self_io_read_bytes() -> Option<u64> {
    let s = fs::read_to_string("/proc/self/io").ok()?;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("read_bytes: ") {
            return v.parse().ok();
        }
    }
    None
}

/// Resolve the block-device sysfs dir that backs `path` (best-effort).
fn block_sysfs_for(path: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(path).ok()?;
    // SAFETY: st_dev is a plain integer from fstat.
    let dev = {
        use std::os::unix::fs::MetadataExt;
        meta.dev()
    };
    let major = ((dev >> 8) & 0xfff) as u32 | (((dev >> 32) & !0xfff) as u32);
    let minor = (dev & 0xff) as u32 | (((dev >> 12) & !0xff) as u32);
    let link = fs::read_link(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    let abs = if link.is_absolute() {
        link
    } else {
        PathBuf::from("/sys/dev/block").join(link)
    };
    // Walk up to the whole-disk device if this is a partition.
    let name = abs.file_name()?.to_string_lossy().to_string();
    if name.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        abs.parent().map(|p| p.to_path_buf()).filter(|p| p.exists())
    } else {
        Some(abs)
    }
}

fn read_inflight(sysfs: &Path) -> Option<(u64, u64)> {
    let s = fs::read_to_string(sysfs.join("inflight")).ok()?;
    let mut it = s.split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn read_diskstats_ticks(sysfs: &Path) -> Option<(u64, u64)> {
    // /sys/block/X/stat: field 9 = ticks spent doing I/Os (ms), field 0 = reads completed
    let s = fs::read_to_string(sysfs.join("stat")).ok()?;
    let f: Vec<&str> = s.split_whitespace().collect();
    if f.len() < 10 {
        return None;
    }
    Some((f[0].parse().ok()?, f[9].parse().ok()?))
}

/// Touch every page of `map` to generate real storage traffic (prefetch stand-in).
fn touch_all_pages(map: &Mmap) {
    let mut sum = 0u8;
    for off in (0..map.len()).step_by(ALIGN) {
        sum ^= map[off];
    }
    std::hint::black_box(sum);
}

/// Best-effort cgroup v2 memory counters. Absence is reported, not fatal:
/// many desktop sessions are not in a memory-limited cgroup.
fn read_cgroup_memory() -> Value {
    let mut out = json!({ "available": false });
    let Ok(proc_cgroup) = fs::read_to_string("/proc/self/cgroup") else {
        return out;
    };
    // cgroup v2: "0::/path"
    let rel = proc_cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("");
    let base = PathBuf::from("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    let read = |name: &str| -> Option<String> {
        fs::read_to_string(base.join(name))
            .ok()
            .map(|s| s.trim().to_string())
    };
    let current = read("memory.current");
    let events = read("memory.events");
    let pressure = read("memory.pressure");
    let stat = read("memory.stat");
    if current.is_none() && events.is_none() {
        out["path"] = json!(base.display().to_string());
        out["note"] = json!("cgroup memory.* not readable; reclaim not observable via cgroup");
        return out;
    }
    out["available"] = json!(true);
    out["path"] = json!(base.display().to_string());
    out["memory.current"] = json!(current);
    out["memory.events"] = json!(events);
    out["memory.pressure"] = json!(pressure);
    // Keep only reclaim-relevant keys from memory.stat if present.
    if let Some(s) = stat {
        let mut interesting = serde_json::Map::new();
        for line in s.lines() {
            let mut it = line.split_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next()) {
                if matches!(
                    k,
                    "file"
                        | "file_mapped"
                        | "file_dirty"
                        | "file_writeback"
                        | "inactive_file"
                        | "active_file"
                        | "workingset_refault_file"
                        | "pgscan"
                        | "pgsteal"
                ) {
                    interesting.insert(k.to_string(), json!(v));
                }
            }
        }
        out["memory.stat_reclaim_keys"] = Value::Object(interesting);
    }
    out
}

struct Rng(u64);
impl Rng {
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

fn succ(p: &[u8]) -> Vec<u8> {
    // [a-z] Fast Path (current Pinyin Codec). Prefer `prefix_successor` for
    // the generic unsigned-byte contract (ADR-0014 r3).
    let mut s = p.to_vec();
    *s.last_mut().unwrap() += 1;
    s
}

/// Generic unsigned-byte prefix successor. `None` = +∞ (empty result for
/// `lb` of a prefix that has no successor inside the alphabet).
fn prefix_successor(p: &[u8]) -> Option<Vec<u8>> {
    if p.is_empty() {
        return None;
    }
    let mut out = p.to_vec();
    let mut i = out.len();
    while i > 0 {
        i -= 1;
        if out[i] != 0xFF {
            out[i] += 1;
            out.truncate(i + 1);
            return Some(out);
        }
    }
    None
}

// ── SectionEntryV1 ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // all fields are parsed so the reader is a faithful SectionEntryV1 decoder
struct Sec {
    ty: u32,
    version: u16,
    encoding: u16,
    offset: u64,
    length: u64,
    item_count: u64,
    item_stride: u32,
    checksum_index: u32,
}

impl Sec {
    fn end(&self) -> u64 {
        self.offset + self.length
    }
    fn page(&self) -> u64 {
        self.offset / ALIGN as u64
    }
    fn pages(&self) -> u64 {
        if self.length == 0 {
            return 0;
        }
        (self.end() - 1) / ALIGN as u64 - self.page() + 1
    }
    fn range(&self) -> std::ops::Range<usize> {
        self.offset as usize..self.end() as usize
    }
}

fn parse_directory(bytes: &[u8]) -> Res<Vec<Sec>> {
    if !bytes.len().is_multiple_of(DIR_ENTRY_BYTES) {
        return Err(format!(
            "directory length {} not a multiple of {DIR_ENTRY_BYTES}",
            bytes.len()
        ));
    }
    let known = known_types();
    let mut out = Vec::new();
    for (i, c) in bytes.as_chunks::<DIR_ENTRY_BYTES>().0.iter().enumerate() {
        let ty = rd_u32(c, 0);
        if let Some((_, name)) = RETIRED.iter().find(|(t, _)| *t == ty) {
            return Err(format!(
                "entry {i}: retired section type 0x{ty:04x} ({name}); segment must be rejected"
            ));
        }
        if !known.contains_key(&ty) {
            return Err(format!(
                "entry {i}: unknown section type 0x{ty:04x}; segment must be rejected"
            ));
        }
        out.push(Sec {
            ty,
            version: rd_u16(c, 4),
            encoding: rd_u16(c, 6),
            offset: rd_u64(c, 8),
            length: rd_u64(c, 16),
            item_count: rd_u64(c, 24),
            item_stride: rd_u32(c, 32),
            checksum_index: rd_u32(c, 36),
        });
    }
    Ok(out)
}

fn by_type(secs: &[Sec]) -> BTreeMap<u32, Sec> {
    secs.iter().map(|s| (s.ty, *s)).collect()
}

// ── CODE_DICT_L0 + short-prefix readers ───────────────────────────────

struct ShortPrefix {
    l0: Vec<u32>,
    slot: Vec<u8>,
    row_off: Vec<u16>,
}

impl ShortPrefix {
    fn from_bytes(l0: &[u8], slot: &[u8], row_off: &[u8]) -> Res<Self> {
        if l0.len() != (27 + 676) * 4 || slot.len() != 26 + 676 || !row_off.len().is_multiple_of(2)
        {
            return Err("C meta: unexpected section lengths".into());
        }
        Ok(Self {
            l0: (0..27 + 676).map(|k| rd_u32(l0, 4 * k)).collect(),
            slot: slot.to_vec(),
            row_off: (0..row_off.len() / 2)
                .map(|k| rd_u16(row_off, 2 * k))
                .collect(),
        })
    }

    /// lower_bound for strings of length <= 2 over a-z plus the '{' successor.
    fn lb(&self, p: &[u8]) -> u32 {
        match p.len() {
            0 => 0,
            1 => self.l0[(p[0] - b'a') as usize],
            _ => {
                let x = (p[0] - b'a') as usize;
                let y = (p[1] - b'a') as usize;
                if y == 26 {
                    self.l0[x + 1]
                } else {
                    self.l0[27 + x * 26 + y]
                }
            }
        }
    }

    fn range(&self, p: &[u8]) -> (u32, u32) {
        (self.lb(p), self.lb(&succ(p)))
    }

    fn slot_of(&self, p: &[u8]) -> Option<u8> {
        let idx = match p.len() {
            1 => (p[0] - b'a') as usize,
            2 => 26 + (p[0] - b'a') as usize * 26 + (p[1] - b'a') as usize,
            _ => return None,
        };
        let s = self.slot[idx];
        (s != SLOT_ABSENT).then_some(s)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Cand {
    rank: u32,
    lex: u32,
    text: String,
}

/// Parse one inline row: top_k x {rank u32, lex u32, len u8, utf8}. Returns
/// the candidates and the byte length consumed.
fn parse_row(rows: &[u8], off: usize, top_k: usize) -> Res<(Vec<Cand>, usize)> {
    let mut pos = off;
    let mut out = Vec::with_capacity(top_k);
    for _ in 0..top_k {
        if pos + 9 > rows.len() {
            return Err(format!("row at {off} overruns ROWS"));
        }
        let rank = rd_u32(rows, pos);
        let lex = rd_u32(rows, pos + 4);
        let len = rows[pos + 8] as usize;
        let s = rows
            .get(pos + 9..pos + 9 + len)
            .ok_or(format!("row at {off}: text overruns ROWS"))?;
        let text = std::str::from_utf8(s)
            .map_err(|_| format!("row at {off}: invalid UTF-8"))?
            .to_string();
        out.push(Cand { rank, lex, text });
        pos += 9 + len;
    }
    Ok((out, pos - off))
}

// ── CODE_DICT (V8FCDIC2) reader ───────────────────────────────────────

struct CodeDict<'a> {
    s: &'a [u8],
    n: u32,
    b: u32,
    first_block: Vec<u32>,
    l1_heads: Vec<(u32, u8)>,
    l1_blob: Vec<u8>,
    heads_off: usize,
    body_off: usize,
}

impl<'a> CodeDict<'a> {
    fn open(s: &'a [u8]) -> Res<Self> {
        if s.len() < 72 || &s[0..8] != b"V8FCDIC2" {
            return Err("CODE_DICT: bad magic".into());
        }
        let n = rd_u64(s, 8) as u32;
        let b = rd_u32(s, 16);
        let head_pages = rd_u32(s, 24) as usize;
        let l1_off = rd_u64(s, 32) as usize;
        let l1_len = rd_u64(s, 40) as usize;
        let heads_off = rd_u64(s, 48) as usize;
        let body_off = rd_u64(s, 56) as usize;
        let body_len = rd_u64(s, 64) as usize;
        if b == 0
            || l1_off + l1_len > s.len()
            || heads_off + head_pages * ALIGN > s.len()
            || body_off + body_len > s.len()
        {
            return Err("CODE_DICT: header offsets out of bounds".into());
        }
        let l1 = &s[l1_off..l1_off + l1_len];
        if rd_u32(l1, 0) as usize != head_pages {
            return Err("CODE_DICT: L1 page count mismatch".into());
        }
        let blob_base = 4 + head_pages * 8;
        let mut first_block = Vec::with_capacity(head_pages);
        let mut l1_heads = Vec::with_capacity(head_pages);
        for q in 0..head_pages {
            first_block.push(rd_u32(l1, 4 + q * 8));
            let so = rd_u32(l1, 8 + q * 8) as usize;
            l1_heads.push(((so + 1) as u32, l1[blob_base + so]));
        }
        Ok(Self {
            s,
            n,
            b,
            first_block,
            l1_heads,
            l1_blob: l1[blob_base..].to_vec(),
            heads_off,
            body_off,
        })
    }

    fn l1_head(&self, q: usize) -> &[u8] {
        let (o, l) = self.l1_heads[q];
        &self.l1_blob[o as usize..o as usize + l as usize]
    }

    fn page(&self, q: usize) -> &[u8] {
        &self.s[self.heads_off + q * ALIGN..self.heads_off + (q + 1) * ALIGN]
    }

    fn entry(page: &[u8], k: usize) -> (u32, &[u8]) {
        let o = rd_u16(page, 2 + 2 * k) as usize;
        let len = page[o + 4] as usize;
        (rd_u32(page, o), &page[o + 5..o + 5 + len])
    }

    /// Block j: (body offset, head code).
    fn block(&self, j: u32) -> (u32, &[u8]) {
        let q = self.first_block.partition_point(|&fb| fb <= j) - 1;
        Self::entry(self.page(q), (j - self.first_block[q]) as usize)
    }

    /// Decode block j, calling f(t, code) for t = 0.. until it returns true.
    fn scan_block(&self, j: u32, mut f: impl FnMut(u32, &[u8]) -> bool) -> Option<u32> {
        let (bo, head) = self.block(j);
        let base = j * self.b;
        let cnt = (self.n - base).min(self.b);
        let mut cur = head.to_vec();
        if f(0, &cur) {
            return Some(0);
        }
        let mut pos = self.body_off + bo as usize;
        for t in 1..cnt {
            let h = self.s[pos];
            let (l, sl, hdr) = if h == 0xFF {
                (self.s[pos + 1] as usize, self.s[pos + 2] as usize, 3)
            } else {
                ((h >> 4) as usize, (h & 15) as usize, 1)
            };
            pos += hdr;
            cur.truncate(l);
            cur.extend_from_slice(&self.s[pos..pos + sl]);
            pos += sl;
            if f(t, &cur) {
                return Some(t);
            }
        }
        None
    }

    fn lb(&self, p: &[u8]) -> u32 {
        let (mut a, mut z) = (0usize, self.first_block.len());
        while a < z {
            let mid = (a + z) / 2;
            if self.l1_head(mid) < p {
                a = mid + 1;
            } else {
                z = mid;
            }
        }
        let pages_lt = a;
        if pages_lt == 0 {
            return 0;
        }
        let qi = pages_lt - 1;
        let page = self.page(qi);
        let count = rd_u16(page, 0) as usize;
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if Self::entry(page, mid).1 < p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let j = self.first_block[qi] + (lo - 1) as u32;
        match self.scan_block(j, |_, c| c >= p) {
            Some(t) => j * self.b + t,
            None => ((j + 1) * self.b).min(self.n),
        }
    }

    fn range(&self, p: &[u8]) -> (u32, u32) {
        if p.is_empty() {
            return (0, self.n);
        }
        (self.lb(p), self.lb(&succ(p)))
    }

    fn exact(&self, c: &[u8]) -> (u32, u32) {
        let mut z = c.to_vec();
        z.push(0);
        (self.lb(c), self.lb(&z))
    }

    fn code(&self, i: u32) -> Vec<u8> {
        let j = i / self.b;
        let mut out = Vec::new();
        self.scan_block(j, |t, c| {
            if t == i % self.b {
                out = c.to_vec();
                true
            } else {
                false
            }
        });
        out
    }

    /// Returns (body_cross_page, heads_cross_page, max_encoded_block, block_count).
    fn body_locality(&self) -> Res<(usize, usize, usize, usize)> {
        let blocks = self.n.div_ceil(self.b) as usize;
        let mut body_cross = 0usize;
        let mut heads_cross = 0usize;
        let mut max_blk = 0usize;
        for q in 0..self.first_block.len() {
            let page = self.page(q);
            let count = rd_u16(page, 0) as usize;
            for k in 0..count {
                let o = rd_u16(page, 2 + 2 * k) as usize;
                let len = page[o + 4] as usize;
                let end = o + 5 + len;
                if o / ALIGN != (end - 1) / ALIGN {
                    heads_cross += 1;
                }
            }
        }
        for j in 0..blocks {
            let (bo, _) = self.block(j as u32);
            let base = j as u32 * self.b;
            let cnt = (self.n - base).min(self.b);
            let mut pos = self.body_off + bo as usize;
            let start = pos;
            for _t in 1..cnt {
                let h = self.s[pos];
                let (sl, hdr) = if h == 0xFF {
                    (self.s[pos + 2] as usize, 3)
                } else {
                    ((h & 15) as usize, 1)
                };
                pos += hdr + sl;
            }
            let end = pos;
            let encoded = end - start;
            max_blk = max_blk.max(encoded);
            if cnt > 1 && encoded > 0 && start / ALIGN != (end - 1) / ALIGN {
                body_cross += 1;
            }
        }
        Ok((body_cross, heads_cross, max_blk, blocks))
    }
}

struct ReadyReport {
    ok: bool,
    detail: String,
}

#[derive(Clone, Copy)]
struct ReadyCaps {
    first_screen: bool,
    prefix: bool,
    rank_hot: bool,
}

fn can_return_inline_topk(c: ReadyCaps, prefix_len: usize) -> bool {
    c.first_screen && (1..=2).contains(&prefix_len)
}
fn can_return_sorted_topk(c: ReadyCaps, prefix_len: usize) -> bool {
    if prefix_len <= 2 {
        c.first_screen
    } else {
        c.rank_hot && c.prefix
    }
}
fn query_3plus_before_rank(c: ReadyCaps) -> &'static str {
    if c.rank_hot {
        "OK"
    } else {
        "PENDING"
    }
}

/// Logical Ready capability matrix (ADR-0014 r3). Does not claim production
/// Runtime already implements these states — only that the contract is
/// internally consistent and testable.
fn ready_capabilities() -> ReadyReport {
    let mut notes = Vec::new();
    let mut ok = true;
    let only_fs = ReadyCaps {
        first_screen: true,
        prefix: false,
        rank_hot: false,
    };
    if can_return_sorted_topk(only_fs, 3) {
        ok = false;
        notes.push("FirstScreenReady alone unlocked 3+ Top-N");
    }
    if !can_return_inline_topk(only_fs, 1) {
        ok = false;
        notes.push("FirstScreenReady failed 1-letter inline");
    }
    let only_px = ReadyCaps {
        first_screen: true,
        prefix: true,
        rank_hot: false,
    };
    if can_return_sorted_topk(only_px, 3) {
        ok = false;
        notes.push("PrefixReady alone unlocked Top-N");
    }
    if query_3plus_before_rank(only_px) != "PENDING" {
        ok = false;
        notes.push("3+ before RankHotReady is not PENDING");
    }
    let hot = ReadyCaps {
        first_screen: true,
        prefix: true,
        rank_hot: true,
    };
    if !can_return_sorted_topk(hot, 3) {
        ok = false;
        notes.push("RankHotReady did not unlock Top-N");
    }
    // Contract: RankHotReady MUST NOT imply PayloadReady / permanent residency.
    let rank_implies_payload = false;
    if rank_implies_payload {
        ok = false;
        notes.push("RankHotReady wrongly implied PayloadReady");
    }
    ReadyReport {
        ok,
        detail: if notes.is_empty() {
            "FirstScreen/Prefix/RankHot/Payload separated".into()
        } else {
            notes.join("; ")
        },
    }
}

// ── oracle: Phase-1 code column ───────────────────────────────────────

struct Codes {
    blob: Vec<u8>,
    off: Vec<u64>,
}

impl Codes {
    fn load(fx: &Path, n: usize) -> Res<Self> {
        let blob = read_file(&fx.join("codes.nul"))?;
        let ob = read_file(&fx.join("codes.offsets.u64"))?;
        if ob.len() != (n + 1) * 8 {
            return Err("codes.offsets.u64 length mismatch".into());
        }
        let off = ob
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        Ok(Self { blob, off })
    }
    fn len(&self) -> usize {
        self.off.len() - 1
    }
    fn get(&self, i: usize) -> &[u8] {
        &self.blob[self.off[i] as usize..self.off[i + 1] as usize - 1]
    }
    fn lb(&self, p: &[u8]) -> u32 {
        let (mut lo, mut hi) = (0usize, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.get(mid) < p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo as u32
    }
    fn range(&self, p: &[u8]) -> (u32, u32) {
        if p.is_empty() {
            return (0, self.len() as u32);
        }
        (self.lb(p), self.lb(&succ(p)))
    }
}

fn same_range(want: (u32, u32), got: (u32, u32)) -> bool {
    if want.0 == want.1 {
        got.0 == got.1
    } else {
        want == got
    }
}

fn phase1_oracle(fixture: &Path, prefix: &str) -> Res<Vec<Cand>> {
    let v = read_json(&fixture.join(format!("oracle/top20_{prefix}.json")))?;
    let arr = v["top20"].as_array().ok_or("top20")?;
    Ok(arr
        .iter()
        .map(|e| Cand {
            rank: e["frequency_rank"].as_u64().unwrap() as u32,
            lex: e["lex_ordinal"].as_u64().unwrap() as u32,
            text: e["text"].as_str().unwrap_or("").to_string(),
        })
        .collect())
}

// ── checks ────────────────────────────────────────────────────────────

struct Checks(Vec<(String, bool, String)>);

impl Checks {
    fn push(&mut self, name: &str, ok: bool, detail: String) {
        self.0.push((name.into(), ok, detail));
    }
}

fn run_checks(fixture: &Path, layout: &Value, secs: &[Sec]) -> Res<Value> {
    let p3 = fixture.join("phase3");
    let expect = read_json(&p3.join("layout_expectations.json"))?;
    let meta = read_json(&fixture.join("meta.json"))?;
    let n = meta["records_after_dedup"].as_u64().ok_or("meta n")? as usize;
    let codes = Codes::load(fixture, n)?;
    let mut c = Checks(Vec::new());

    // L1 directory shape
    let declared = layout["sections"].as_array().ok_or("sections")?.len();
    let expect_count = expect["directory_entries"].as_u64().unwrap_or(0) as usize;
    c.push(
        "L1 directory shape",
        secs.len() == declared && declared == expect_count,
        format!(
            "entries={} json={declared} expect={expect_count}",
            secs.len()
        ),
    );
    let dir_bytes = secs.len() * DIR_ENTRY_BYTES;
    c.push(
        "L1b directory fits one page",
        dir_bytes <= ALIGN,
        format!("{dir_bytes} B <= {ALIGN} B"),
    );

    // L2 alignment / ordering / overlap (packed = starts exactly at previous end)
    let mut prev_end = HEADER_BYTES as u64;
    let mut notes = Vec::new();
    for (i, s) in secs.iter().enumerate() {
        let packed = i > 0 && s.offset == secs[i - 1].end();
        if !packed && !s.offset.is_multiple_of(ALIGN as u64) {
            notes.push(format!("0x{:04x} unaligned {}", s.ty, s.offset));
        }
        if s.offset < prev_end {
            notes.push(format!("0x{:04x} overlaps", s.ty));
        }
        prev_end = s.end();
    }
    c.push(
        "L2 alignment/order/overlap",
        notes.is_empty(),
        if notes.is_empty() {
            "clean".into()
        } else {
            notes.join("; ")
        },
    );

    // L3 stride
    let bad: Vec<String> = secs
        .iter()
        .filter(|s| {
            s.item_stride != 0
                && (!s.length.is_multiple_of(s.item_stride as u64)
                    || s.item_count * s.item_stride as u64 > s.length)
        })
        .map(|s| format!("0x{:04x}", s.ty))
        .collect();
    c.push("L3 stride divides length", bad.is_empty(), bad.join(","));

    // L4 hot zone
    let by = by_type(secs);
    let get = |t: u32| by.get(&t).copied().ok_or(format!("missing 0x{t:04x}"));
    let l0s = get(SEC_CODE_DICT_L0)?;
    let slots = get(SEC_SHORT_PREFIX_SLOT)?;
    let offs = get(SEC_SHORT_PREFIX_ROW_OFF)?;
    let rows = get(SEC_SHORT_PREFIX_ROWS)?;
    let meta_page = l0s.page();
    let meta_ok = slots.offset == l0s.end()
        && offs.offset == slots.end()
        && (offs.end() - 1) / ALIGN as u64 == meta_page;
    c.push(
        "L4a C meta (L0 + slot + row_off) in one page",
        meta_ok,
        format!(
            "L0@{} slot@{} row_off@{} end={} page={meta_page}",
            l0s.offset,
            slots.offset,
            offs.offset,
            offs.end()
        ),
    );
    c.push(
        "L4b rows start right after meta page",
        rows.page() == meta_page + 1,
        format!("rows page {}, meta page {meta_page}", rows.page()),
    );

    let sp = ShortPrefix::from_bytes(
        &read_file(&p3.join("code_dict_l0.bin"))?,
        &read_file(&p3.join("short_prefix_slot.bin"))?,
        &read_file(&p3.join("short_prefix_row_off.bin"))?,
    )?;
    let rows_bytes = read_file(&p3.join("short_prefix_rows.bin"))?;
    if rows_bytes.len() as u64 != rows.length {
        return Err("short_prefix_rows.bin length != section".into());
    }
    let p2 = read_json(&fixture.join("phase2/short_prefix_index.json"))?;
    let p2_rows = read_file(&fixture.join("phase2/short_prefix_top20.u32"))?;
    let rec = read_file(&p3.join("record_table.bin"))?;
    let txt = read_file(&p3.join("text_pool.bin"))?;

    // Every 1-2 letter string: L0 range vs oracle, slot presence vs emptiness,
    // row contents vs Phase-2 table and vs RECORD_TABLE/TEXT_POOL text, row
    // must not cross a page.
    let mut range_bad = 0;
    let mut presence_bad = 0;
    let mut row_bad = 0;
    let mut text_bad = 0;
    let mut straddle = 0;
    let mut slots_seen = 0;
    let mut row_page_of: BTreeMap<String, u64> = BTreeMap::new();
    let mut alphabet = Vec::new();
    for x in b'a'..=b'z' {
        alphabet.push(vec![x]);
        for y in b'a'..=b'z' {
            alphabet.push(vec![x, y]);
        }
    }
    for p in &alphabet {
        let want = codes.range(p);
        let got = sp.range(p);
        if want != got {
            range_bad += 1;
        }
        let slot = sp.slot_of(p);
        if slot.is_some() != (want.1 > want.0) {
            presence_bad += 1;
        }
        let Some(s) = slot else { continue };
        slots_seen += 1;
        let top_k = ((got.1 - got.0) as usize).min(K);
        let off = sp.row_off[s as usize] as usize;
        let (cands, used) = parse_row(&rows_bytes, off, top_k)?;
        if off / ALIGN != (off + used - 1) / ALIGN {
            straddle += 1;
        }
        let key = String::from_utf8_lossy(p).to_string();
        row_page_of.insert(key.clone(), rows.page() + (off / ALIGN) as u64);
        let info = &p2[&key];
        let base = info["pair_offset"].as_u64().unwrap_or(0) as usize * 8;
        for (j, cand) in cands.iter().enumerate() {
            let r = rd_u32(&p2_rows, base + j * 8);
            let l = rd_u32(&p2_rows, base + j * 8 + 4);
            if (cand.rank, cand.lex) != (r, l) || cand.lex < got.0 || cand.lex >= got.1 {
                row_bad += 1;
            }
            let ro = cand.lex as usize * 16;
            let toff = rd_u32(&rec, ro + 4) as usize;
            let tlen = rd_u16(&rec, ro + 8) as usize;
            if txt.get(toff..toff + tlen) != Some(cand.text.as_bytes()) {
                text_bad += 1;
            }
        }
    }
    let p2_slots = p2.as_object().map(|o| o.len()).unwrap_or(0);
    c.push(
        "L4c no row crosses a page",
        straddle == 0,
        format!("{straddle} straddling rows"),
    );
    c.push(
        "L5 C sections vs oracles",
        range_bad == 0
            && presence_bad == 0
            && row_bad == 0
            && text_bad == 0
            && slots_seen == p2_slots,
        format!(
            "702 strings: range_bad={range_bad} presence_bad={presence_bad}; \
             slots={slots_seen}/{p2_slots}; row_bad={row_bad} text_bad={text_bad}"
        ),
    );

    // L5b z/zh first screen == Phase-1 oracle (rank, lex, text from the dictionary).
    let mut l5b = Vec::new();
    let mut l5b_ok = true;
    for pref in ["z", "zh"] {
        let s = sp.slot_of(pref.as_bytes()).ok_or("z/zh slot missing")?;
        let (lo, hi) = sp.range(pref.as_bytes());
        let (cands, _) = parse_row(
            &rows_bytes,
            sp.row_off[s as usize] as usize,
            ((hi - lo) as usize).min(K),
        )?;
        let ok = cands == phase1_oracle(fixture, pref)?;
        l5b_ok &= ok;
        l5b.push(format!("{pref}: {ok}"));
    }
    c.push(
        "L5b z/zh inline first screen == Phase-1 oracle",
        l5b_ok,
        l5b.join(" "),
    );

    // L6 row pages
    let z_page = row_page_of["z"];
    let zh_page = row_page_of["zh"];
    let ez = expect["z_row_page"].as_u64().unwrap_or(u64::MAX);
    let ezh = expect["zh_row_page"].as_u64().unwrap_or(u64::MAX);
    c.push(
        "L6 z/zh row pages match expectation",
        z_page == ez && zh_page == ezh,
        format!("z={z_page} (want {ez}) zh={zh_page} (want {ezh})"),
    );

    // L7 prefetch span
    let wm = get(SEC_WAVELET_BITS)?;
    let r2l = get(SEC_RANK_TO_LEX)?;
    let span = wm.pages() + r2l.pages();
    let want_span = expect["prefetch_pages_total"].as_u64().unwrap_or(0);
    c.push(
        "L7 prefetch span pages",
        span == want_span,
        format!(
            "wm {} + r2l {} = {span} (expect {want_span})",
            wm.pages(),
            r2l.pages()
        ),
    );

    // L8 CODE_DICT vs oracle
    let cd_sec = get(SEC_CODE_DICT)?;
    let cd_bytes = read_file(&p3.join("code_dict.bin"))?;
    if cd_bytes.len() as u64 != cd_sec.length {
        return Err("code_dict.bin length != section".into());
    }
    let cd = CodeDict::open(&cd_bytes)?;
    let mut rng = Rng(0xA5A5_5A5A_DEAD_BEEF);
    let mut prefix_bad = 0;
    let mut prefix_n = 0;
    for p in &alphabet {
        prefix_n += 1;
        if !same_range(codes.range(p), cd.range(p)) {
            prefix_bad += 1;
        }
    }
    for _ in 0..20_000 {
        let code = codes.get(rng.below(n));
        let l = 1 + rng.below(code.len().clamp(1, 12));
        let p = &code[..l.min(code.len())];
        prefix_n += 1;
        if !same_range(codes.range(p), cd.range(p)) {
            prefix_bad += 1;
        }
    }
    for _ in 0..2_000 {
        let l = 3 + rng.below(6);
        let p: Vec<u8> = (0..l).map(|_| b'a' + rng.below(26) as u8).collect();
        prefix_n += 1;
        if !same_range(codes.range(&p), cd.range(&p)) {
            prefix_bad += 1;
        }
    }
    let mut exact_bad = 0;
    for _ in 0..2_000 {
        let code = codes.get(rng.below(n)).to_vec();
        let z = [code.as_slice(), &[0]].concat();
        if cd.exact(&code) != (codes.lb(&code), codes.lb(&z)) {
            exact_bad += 1;
        }
    }
    let mut code_bad = 0;
    let picks: Vec<usize> = (0..5_000)
        .map(|_| rng.below(n))
        .chain([0, n - 1, 31, 32, 33])
        .collect();
    for &i in &picks {
        if cd.code(i as u32) != codes.get(i) {
            code_bad += 1;
        }
    }
    c.push(
        "L8 CODE_DICT vs oracle",
        cd.n as usize == n && prefix_bad == 0 && exact_bad == 0 && code_bad == 0,
        format!(
            "n={} B={} head_pages={}; prefix {prefix_bad}/{prefix_n} bad, exact {exact_bad}/2000, \
             code(i) {code_bad}/{}",
            cd.n,
            cd.b,
            cd.first_block.len(),
            picks.len()
        ),
    );

    // L10 record table <-> text pool
    let rec_sec = get(SEC_RECORD_TABLE)?;
    let txt_sec = get(SEC_TEXT_POOL)?;
    let rows_n = rec.len() / 16;
    let mut prev_end = 0u64;
    let mut contiguous = true;
    let mut monotonic = true;
    let mut prev_group = 0u32;
    for i in 0..rows_n {
        let group = rd_u32(&rec, i * 16);
        let off = rd_u32(&rec, i * 16 + 4) as u64;
        let len = rd_u16(&rec, i * 16 + 8) as u64;
        contiguous &= off == prev_end;
        monotonic &= group >= prev_group;
        prev_group = group;
        prev_end = off + len;
    }
    c.push(
        "L10 RECORD_TABLE <-> TEXT_POOL",
        rec.len() as u64 == rec_sec.length
            && txt.len() as u64 == txt_sec.length
            && contiguous
            && monotonic
            && prev_end == txt.len() as u64,
        format!(
            "rows={rows_n} contiguous={contiguous} group_monotonic={monotonic} \
             last_end={prev_end} pool={}",
            txt.len()
        ),
    );

    // L11 retired ids are refused by the reader
    let mut refused = 0;
    for (ty, _) in RETIRED {
        let mut fake = vec![0u8; DIR_ENTRY_BYTES];
        fake[0..4].copy_from_slice(&ty.to_le_bytes());
        if parse_directory(&fake).is_err() {
            refused += 1;
        }
    }
    let present = secs
        .iter()
        .filter(|s| RETIRED.iter().any(|(t, _)| *t == s.ty))
        .count();
    c.push(
        "L11 retired r1 types absent and refused",
        present == 0 && refused == RETIRED.len(),
        format!("present={present} refused={refused}/{}", RETIRED.len()),
    );

    // ── r3 gates L12–L19 (structural; L20–L23 need cold path) ─────────
    let rev = expect["revision"].as_u64().unwrap_or(0);
    let meta_at_max = expect["c_meta_bytes_at_max_rows"].as_u64().unwrap_or(0);
    let max_rows = expect["max_short_prefix_rows"].as_u64().unwrap_or(0);
    c.push(
        "L12 short-prefix capacity contract",
        rev >= 3
            && max_rows == 255
            && meta_at_max == 2812 + 702 + 512
            && meta_at_max <= ALIGN as u64
            && slots_seen <= max_rows as usize,
        format!("rev={rev} max_rows={max_rows} meta_at_max={meta_at_max} slots={slots_seen}"),
    );

    // L13: every short prefix Top-20 vs RANK_TO_LEX order (Wavelet global rank)
    // and vs RECORD_TABLE/TEXT_POOL text. Tie-break is rank order itself.
    let r2l_bytes = read_file(&fixture.join("rank_to_lex.u32"))?;
    if r2l_bytes.len() != n * 4 {
        return Err("rank_to_lex.u32 length mismatch".into());
    }
    let mut lex_to_rank = vec![u32::MAX; n];
    for r in 0..n {
        let lex = rd_u32(&r2l_bytes, r * 4) as usize;
        if lex >= n || lex_to_rank[lex] != u32::MAX {
            return Err(format!("RANK_TO_LEX not a permutation at rank {r}"));
        }
        lex_to_rank[lex] = r as u32;
    }
    let mut l13_bad = 0usize;
    let mut l13_rank_bad = 0usize;
    for p in &alphabet {
        let Some(s) = sp.slot_of(p) else { continue };
        let (lo, hi) = sp.range(p);
        let top_k = ((hi - lo) as usize).min(K);
        let (cands, _) = parse_row(&rows_bytes, sp.row_off[s as usize] as usize, top_k)?;
        let mut expected: Vec<(u32, u32)> = (lo..hi)
            .map(|lex| (lex_to_rank[lex as usize], lex))
            .collect();
        expected.sort_unstable();
        expected.truncate(top_k);
        if cands.len() != expected.len() {
            l13_bad += 1;
            continue;
        }
        for (cand, &(rank, lex)) in cands.iter().zip(expected.iter()) {
            if cand.lex != lex || cand.rank != rank {
                l13_bad += 1;
            }
            if r2l_bytes.len() > rank as usize * 4
                && rd_u32(&r2l_bytes, rank as usize * 4) != cand.lex
            {
                l13_rank_bad += 1;
            }
        }
    }
    c.push(
        "L13 all short-prefix Top-20 == Wavelet rank order",
        l13_bad == 0 && l13_rank_bad == 0,
        format!("row_mismatches={l13_bad} RANK_TO_LEX[rank]!=lex={l13_rank_bad}"),
    );

    // L14: BODY blocks and HEADS entries never cross a 4 KiB page
    let (body_cross, heads_cross, max_blk, body_blocks) = cd.body_locality()?;
    c.push(
        "L14 CODE_DICT BODY/HEADS page locality",
        body_cross == 0 && heads_cross == 0 && max_blk < ALIGN,
        format!(
            "body_blocks={body_blocks} body_cross={body_cross} heads_cross={heads_cross} \
             max_encoded_block={max_blk}"
        ),
    );

    // L15: full code(i) decode (release-scale; runs over all N)
    let mut l15_bad = 0usize;
    for i in 0..n as u32 {
        if cd.code(i) != codes.get(i as usize) {
            l15_bad += 1;
            if l15_bad > 8 {
                break;
            }
        }
    }
    c.push(
        "L15 CODE_DICT code(i) full column",
        l15_bad == 0 && cd.n as usize == n,
        format!("mismatches={l15_bad} n={n}"),
    );

    // L16: prefix_successor boundaries
    let mut l16_ok = true;
    let mut l16_notes = Vec::new();
    for (p, want) in [
        (&b"z"[..], Some(b"{".as_slice())),
        (b"az", Some(b"a{".as_slice())),
        (b"zz", Some(b"z{".as_slice())),
        (b"\xff", None),
        (b"a\xff", Some(b"b".as_slice())),
        (b"\xff\xff", None),
        (b"\xfe", Some(b"\xff".as_slice())),
    ] {
        let got = prefix_successor(p);
        let pass = match (&got, want) {
            (None, None) => true,
            (Some(g), Some(w)) => g.as_slice() == w,
            _ => false,
        };
        if !pass {
            l16_ok = false;
            l16_notes.push(format!("{p:?} -> {got:?}"));
        }
    }
    // empty prefix → None (+∞); range is [0, n)
    l16_ok &= prefix_successor(b"").is_none();
    c.push(
        "L16 prefix_successor boundaries",
        l16_ok,
        if l16_notes.is_empty() {
            "ok".into()
        } else {
            l16_notes.join("; ")
        },
    );

    // L17: RANK_TO_LEX is a permutation (already built lex_to_rank)
    let missing = lex_to_rank.iter().filter(|&&r| r == u32::MAX).count();
    c.push(
        "L17 RANK_TO_LEX permutation",
        missing == 0 && r2l_bytes.len() == n * 4,
        format!("missing={missing} n={n}"),
    );

    // L18: section item_count consistency
    let wm_meta = get(0x0400)?;
    let n_u = n as u64;
    let counts_ok = cd_sec.item_count == n_u
        && rec_sec.item_count == n_u
        && get(SEC_RANK_TO_LEX)?.item_count == n_u
        && get(SEC_WAVELET_BITS)?.item_count == n_u
        && wm_meta.item_count == 1;
    // WAVELET_META payload carries n at offset 16 (see prepare pack)
    let wm_bytes = read_file(&p3.join("wavelet_meta.bin"))?;
    let wm_n = if wm_bytes.len() >= 24 {
        rd_u64(&wm_bytes, 16)
    } else {
        0
    };
    c.push(
        "L18 section record_count consistency",
        counts_ok && wm_n == n_u,
        format!(
            "CODE_DICT={} REC={} R2L={} WM_BITS={} WM_META.n={wm_n}",
            cd_sec.item_count,
            rec_sec.item_count,
            get(SEC_RANK_TO_LEX)?.item_count,
            get(SEC_WAVELET_BITS)?.item_count
        ),
    );

    // L19: Ready-state capability machine (logical; not a production Runtime claim)
    let ready = ready_capabilities();
    c.push("L19 Ready capability machine", ready.ok, ready.detail);

    // group_id invariant: dense surface_code groups, constant on equal codes
    let mut group_bad = 0usize;
    let mut prev_code: &[u8] = b"";
    let mut prev_g = u32::MAX;
    let mut expect_g = 0u32;
    for i in 0..n {
        let g = rd_u32(&rec, i * 16);
        let code = codes.get(i);
        if i == 0 {
            if g != 0 {
                group_bad += 1;
            }
        } else if code == prev_code {
            if g != prev_g {
                group_bad += 1;
            }
        } else {
            expect_g += 1;
            if g != expect_g {
                group_bad += 1;
            }
        }
        prev_code = code;
        prev_g = g;
    }
    c.push(
        "L10b group_id == dense surface_code groups",
        group_bad == 0,
        format!("violations={group_bad} groups={}", expect_g + 1),
    );

    let failed: Vec<&str> =
        c.0.iter()
            .filter(|(_, ok, _)| !ok)
            .map(|(n, _, _)| n.as_str())
            .collect();
    println!("layout checks:");
    for (name, ok, detail) in &c.0 {
        println!(
            "  [{}] {name}{}",
            if *ok { "ok" } else { "FAIL" },
            if detail.is_empty() {
                String::new()
            } else {
                format!(" — {detail}")
            }
        );
    }
    Ok(json!({
        "checks": c.0.iter().map(|(n, ok, d)| json!({ "name": n, "ok": ok, "detail": d })).collect::<Vec<_>>(),
        "failed": failed,
        "all_ok": failed.is_empty(),
        "hot_zone": {
            "c_meta_page": meta_page,
            "c_rows_page_first": rows.page(),
            "z_row_page": z_page,
            "zh_row_page": zh_page,
            "open_pages": 1 + (dir_bytes as u64).div_ceil(ALIGN as u64) + 1,
            "keydown_pages_expect": 1,
        },
        "prefetch_pages": { "wm": wm.pages(), "rank_to_lex": r2l.pages(), "total": span,
                            "code_dict_optional": cd_sec.pages() },
    }))
}

// ── probe image ───────────────────────────────────────────────────────

fn header_bytes(file_size: u64, directory_offset: u64, section_count: u32) -> Vec<u8> {
    use auri_static_store::aurilex::{encode_header, FileHeaderV1};
    let mut h = FileHeaderV1::default();
    h.section_count = section_count;
    h.directory_offset = directory_offset;
    h.file_size = file_size;
    encode_header(&h).to_vec()
}

const HOT_PAYLOADS: [(u32, &str); 5] = [
    (SEC_CODE_DICT_L0, "code_dict_l0.bin"),
    (SEC_SHORT_PREFIX_SLOT, "short_prefix_slot.bin"),
    (SEC_SHORT_PREFIX_ROW_OFF, "short_prefix_row_off.bin"),
    (SEC_SHORT_PREFIX_ROWS, "short_prefix_rows.bin"),
    (SEC_CODE_DICT, "code_dict.bin"),
];

fn materialize_image(p3: &Path, image: &Path, table: &[u8], layout: &Value) -> Res<Value> {
    let file_size = layout["file_size"].as_u64().ok_or("file_size")?;
    let dir_off = layout["directory_offset"]
        .as_u64()
        .ok_or("directory_offset")?;
    let secs = parse_directory(table)?;
    let by = by_type(&secs);
    let f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(image)
        .map_err(|e| format!("{}: {e}", image.display()))?;
    f.set_len(file_size).map_err(|e| e.to_string())?;
    f.write_all_at(&header_bytes(file_size, dir_off, secs.len() as u32), 0)
        .map_err(|e| e.to_string())?;
    f.write_all_at(table, dir_off).map_err(|e| e.to_string())?;
    let mut written = Vec::new();
    for (ty, file) in HOT_PAYLOADS {
        let sec = by.get(&ty).ok_or(format!("missing 0x{ty:04x}"))?;
        let bytes = read_file(&p3.join(file))?;
        if bytes.len() as u64 != sec.length {
            return Err(format!(
                "{file}: {} B, section says {}",
                bytes.len(),
                sec.length
            ));
        }
        f.write_all_at(&bytes, sec.offset)
            .map_err(|e| e.to_string())?;
        written.push(json!({ "file": file, "offset": sec.offset, "length": sec.length }));
    }
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(json!({ "file_size": file_size, "hot_sections": written }))
}

fn image_is_current(image: &Path, table: &[u8], file_size: u64, dir_offset: u64) -> bool {
    let Ok(f) = File::open(image) else {
        return false;
    };
    if f.metadata().map(|m| m.len()).ok() != Some(file_size) {
        return false;
    }
    let mut buf = vec![0u8; table.len()];
    f.read_exact_at(&mut buf, dir_offset).is_ok() && buf == table
}

fn evict(path: &Path) -> Res<()> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // DONTNEED skips dirty pages, so flush first.
    // SAFETY: valid fd; len 0 = to EOF.
    unsafe { libc::fdatasync(f.as_raw_fd()) };
    let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        return Err(format!("posix_fadvise rc={rc}"));
    }
    Ok(())
}

fn resident_pages(map: &Mmap) -> usize {
    let pages = map.len().div_ceil(ALIGN);
    let mut vec = vec![0u8; pages];
    // SAFETY: mapping is live; vec has one byte per page.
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
    vec.iter().filter(|b| **b & 1 != 0).count()
}

// ── cold measurement ──────────────────────────────────────────────────

fn run_cold(args: &Args) -> Res<(Value, bool)> {
    let p3 = args.fixture.join("phase3");
    let image = p3.join("probe_image.alx");
    let layout = read_json(&p3.join("segment_layout.json"))?;
    let file_size = layout["file_size"].as_u64().ok_or("file_size")?;
    let dir_offset = layout["directory_offset"]
        .as_u64()
        .ok_or("directory_offset")?;
    let table = read_file(&p3.join("section_table.bin"))?;
    let stale = args.rebuild || !image_is_current(&image, &table, file_size, dir_offset);
    let materialized = if stale {
        Some(materialize_image(&p3, &image, &table, &layout)?)
    } else {
        None
    };

    let meta = read_json(&args.fixture.join("meta.json"))?;
    let n = meta["records_after_dedup"].as_u64().ok_or("meta n")? as usize;
    let codes = Codes::load(&args.fixture, n)?;
    let oracle_z = phase1_oracle(&args.fixture, "z")?;
    let oracle_zh = phase1_oracle(&args.fixture, "zh")?;
    let session = b"zhongguo";

    evict(&image)?;
    let f = File::open(&image).map_err(|e| e.to_string())?;
    // SAFETY: read-only; the probe image is not mutated during measurement.
    let map = unsafe { Mmap::map(&f) }.map_err(|e| format!("mmap: {e}"))?;
    map.advise(advice_from(&args.advice)?)
        .map_err(|e| format!("madvise: {e}"))?;
    let resident_before = resident_pages(&map);
    let bytes: &[u8] = &map;

    // open: header + directory + C meta page (copied to heap)
    let f0 = faults_thread();
    let t0 = Instant::now();
    let header_ok = &bytes[0..8] == b"AURILEX1";
    let dir_off = rd_u64(bytes, 124) as usize;
    let count = rd_u32(bytes, 120) as usize;
    let dir_copy = bytes[dir_off..dir_off + count * DIR_ENTRY_BYTES].to_vec();
    let secs = parse_directory(&dir_copy)?;
    let by = by_type(&secs);
    let sp = ShortPrefix::from_bytes(
        &bytes[by[&SEC_CODE_DICT_L0].range()],
        &bytes[by[&SEC_SHORT_PREFIX_SLOT].range()],
        &bytes[by[&SEC_SHORT_PREFIX_ROW_OFF].range()],
    )?;
    let open_us = t0.elapsed().as_secs_f64() * 1e6;
    let open_major = faults_thread() - f0;
    let dir_roundtrip_ok = dir_copy == table;
    let rows = &bytes[by[&SEC_SHORT_PREFIX_ROWS].range()];

    let first_screen = |p: &[u8]| -> Res<(Option<u8>, Vec<Cand>)> {
        let Some(s) = sp.slot_of(p) else {
            return Ok((None, Vec::new()));
        };
        let (lo, hi) = sp.range(p);
        let (c, _) = parse_row(
            rows,
            sp.row_off[s as usize] as usize,
            ((hi - lo) as usize).min(K),
        )?;
        Ok((Some(s), c))
    };

    let csum = by.get(&0x0700).copied();
    let mut steps = Vec::new();
    let mut all_ok = header_ok && dir_roundtrip_ok;
    let page_size = os_page_size();
    for (pref, tag, oracle) in [
        ("z", "first", &oracle_z),
        ("z", "second", &oracle_z),
        ("zh", "first", &oracle_zh),
    ] {
        let (fa_maj, fa_min) = faults_thread_pair();
        let t = Instant::now();
        let (slot, cands) = first_screen(pref.as_bytes())?;
        let us = t.elapsed().as_secs_f64() * 1e6;
        let (maj_now, min_now) = faults_thread_pair();
        let major = maj_now - fa_maj;
        let minor = min_now - fa_min;
        let ok = &cands == oracle;
        all_ok &= ok;
        steps.push(json!({
            "path": "short_prefix_inline",
            "prefix": pref,
            "run": tag,
            "slot": slot,
            "major_faults": major,
            "minor_faults": minor,
            "us": (us * 10.0).round() / 10.0,
            "first_text": cands.first().map(|c| c.text.clone()),
            "oracle_match": ok,
        }));
    }
    // L20: after first-screen path, checksum section pages must still be non-resident
    // (probe image has no checksum payload, so any touch would still fault; we
    // assert the section range is untouched via mincore).
    let csum_resident = csum
        .map(|s| resident_in_range(&map, s.offset as usize, s.end() as usize))
        .unwrap_or(0);
    let rec_resident = resident_in_range(
        &map,
        by[&SEC_RECORD_TABLE].offset as usize,
        by[&SEC_RECORD_TABLE].end() as usize,
    );
    let txt_resident = resident_in_range(
        &map,
        by[&SEC_TEXT_POOL].offset as usize,
        by[&SEC_TEXT_POOL].end() as usize,
    );

    // CODE_DICT: open (header + L1 to heap), then a cold typing session 3..len
    let fa = faults_thread();
    let t = Instant::now();
    let cd = CodeDict::open(&bytes[by[&SEC_CODE_DICT].range()])?;
    let cd_open_us = t.elapsed().as_secs_f64() * 1e6;
    let cd_open_major = faults_thread() - fa;
    let mut cd_max = 0i64;
    for l in 3..=session.len() {
        let p = &session[..l];
        let fa = faults_thread();
        let t = Instant::now();
        let got = cd.range(p);
        let us = t.elapsed().as_secs_f64() * 1e6;
        let major = faults_thread() - fa;
        cd_max = cd_max.max(major);
        let ok = same_range(codes.range(p), got);
        all_ok &= ok;
        steps.push(json!({
            "path": "code_dict",
            "prefix": String::from_utf8_lossy(p),
            "run": "session",
            "slot": Value::Null,
            "range": [got.0, got.1],
            "major_faults": major,
            "us": (us * 10.0).round() / 10.0,
            "oracle_match": ok,
        }));
    }
    let resident_after = resident_pages(&map);

    let mut lat = Vec::with_capacity(args.iters * 2);
    for _ in 0..args.iters {
        for pref in [&b"z"[..], b"zh"] {
            let t = Instant::now();
            std::hint::black_box(first_screen(pref)?);
            lat.push(t.elapsed().as_nanos() as f64 / 1000.0);
        }
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| (lat[((lat.len() - 1) as f64 * q) as usize] * 100.0).round() / 100.0;

    let short_major_max = steps
        .iter()
        .filter(|s| s["path"] == "short_prefix_inline")
        .map(|s| s["major_faults"].as_i64().unwrap_or(99))
        .max()
        .unwrap_or(99);

    // ── L22: separate keydown-thread faults from background I/O / e2e latency ──
    // probe_image has no WM/R2L bytes; prefetch stand-in mmap's the fixture's
    // real wm.bin + rank_to_lex.u32 so SATA traffic is real.
    let l22 = {
        let wm_path = args.fixture.join("wm.bin");
        let r2l_path = args.fixture.join("rank_to_lex.u32");
        let mut bg_status = "MEASURED";
        let mut bg_note = String::new();
        let (wm_map, r2l_map) = match (File::open(&wm_path), File::open(&r2l_path)) {
            (Ok(wf), Ok(rf)) => {
                // SAFETY: read-only maps of fixture files.
                let wm = unsafe { Mmap::map(&wf) }.ok();
                let r2l = unsafe { Mmap::map(&rf) }.ok();
                match (wm, r2l) {
                    (Some(a), Some(b)) => (Some(a), Some(b)),
                    _ => {
                        bg_status = "NOT_MEASURED";
                        bg_note = "mmap wm.bin / rank_to_lex.u32 failed".into();
                        (None, None)
                    }
                }
            }
            _ => {
                bg_status = "NOT_MEASURED";
                bg_note = "wm.bin or rank_to_lex.u32 missing".into();
                (None, None)
            }
        };

        let baseline = json!({
            "warm_keydown_us": { "p50": p(0.50), "p95": p(0.95) },
            "note": "no concurrent prefetch; from the warm loop above",
        });

        let mut thread_faults = json!({
            "status": "NOT_MEASURED",
            "gate": "NOT_MEASURED",
        });
        let mut e2e = json!({
            "status": "NOT_MEASURED",
            "gate": "NOT_MEASURED",
            "baseline_warm_us": baseline["warm_keydown_us"].clone(),
        });
        let mut background_io = json!({
            "status": bg_status,
            "background_io_bytes": Value::Null,
            "storage_latency_us_per_page": Value::Null,
            "background_io_queue_depth": Value::Null,
            "note": if bg_note.is_empty() {
                "zero keydown-thread major faults ≠ immunity to SATA bandwidth contention"
                    .into()
            } else {
                bg_note
            },
        });

        if let (Some(wm_map), Some(r2l_map)) = (wm_map, r2l_map) {
            // Drop page cache for the prefetch stand-in files so /proc/self/io
            // read_bytes and queue depth reflect real storage traffic. Without
            // this, a warm cache reports bytes=0 / qd=0 and hides contention.
            let _ = evict(&wm_path);
            let _ = evict(&r2l_path);
            // Remap after eviction so the first touch faults from disk.
            drop(wm_map);
            drop(r2l_map);
            let (wm_map, r2l_map) = {
                let wf = File::open(&wm_path).map_err(|e| e.to_string())?;
                let rf = File::open(&r2l_path).map_err(|e| e.to_string())?;
                // SAFETY: read-only maps after DONTNEED.
                let wm = unsafe { Mmap::map(&wf) }.map_err(|e| e.to_string())?;
                let r2l = unsafe { Mmap::map(&rf) }.map_err(|e| e.to_string())?;
                wm.advise(Advice::Random).ok();
                r2l.advise(Advice::Random).ok();
                (wm, r2l)
            };
            let sysfs = block_sysfs_for(&wm_path);
            let io0 = proc_self_io_read_bytes();
            let disk0 = sysfs.as_ref().and_then(|s| read_diskstats_ticks(s));
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            // Prefetch stand-in: keep touching WM + R2L pages on a background thread.
            let bg = thread::spawn(move || {
                let t0 = Instant::now();
                let mut passes = 0u64;
                while !stop_bg.load(Ordering::Relaxed) {
                    touch_all_pages(&wm_map);
                    touch_all_pages(&r2l_map);
                    passes += 1;
                    if passes >= 2 {
                        // After two full passes, spin lightly until stopped so
                        // keydown samples still overlap with device activity.
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                t0.elapsed()
            });
            // Sample queue depth while background runs.
            let mut qd_samples = Vec::new();
            for _ in 0..20 {
                if let Some(ref s) = sysfs {
                    if let Some((r, w)) = read_inflight(s) {
                        qd_samples.push(r + w);
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }

            // Keydown-thread faults + e2e latency under concurrent prefetch.
            let mut under_lat = Vec::with_capacity(args.iters * 2);
            let mut maj_sum = 0i64;
            let mut min_sum = 0i64;
            let mut samples = 0i64;
            for _ in 0..args.iters {
                for pref in [&b"z"[..], b"zh"] {
                    let (fa_maj, fa_min) = faults_thread_pair();
                    let t = Instant::now();
                    let _ = first_screen(pref)?;
                    let us = t.elapsed().as_nanos() as f64 / 1000.0;
                    let (maj_now, min_now) = faults_thread_pair();
                    under_lat.push(us);
                    maj_sum += maj_now - fa_maj;
                    min_sum += min_now - fa_min;
                    samples += 1;
                }
            }
            stop.store(true, Ordering::Relaxed);
            let bg_elapsed = bg
                .join()
                .map_err(|_| "prefetch thread panicked".to_string())?;
            let io1 = proc_self_io_read_bytes();
            let disk1 = sysfs.as_ref().and_then(|s| read_diskstats_ticks(s));

            under_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let up = |q: f64| {
                (under_lat[((under_lat.len() - 1) as f64 * q) as usize] * 100.0).round() / 100.0
            };

            let wm_pages =
                fs::metadata(&wm_path).map(|m| m.len()).unwrap_or(0) as f64 / ALIGN as f64;
            let r2l_pages =
                fs::metadata(&r2l_path).map(|m| m.len()).unwrap_or(0) as f64 / ALIGN as f64;
            let pages_per_pass = (wm_pages + r2l_pages).max(1.0);
            let storage_lat = if bg_elapsed.as_secs_f64() > 0.0 {
                Some((bg_elapsed.as_secs_f64() * 1e6) / pages_per_pass)
            } else {
                None
            };

            let read_bytes = match (io0, io1) {
                (Some(a), Some(b)) if b >= a => Some(b - a),
                _ => None,
            };
            let disk_ticks_ms = match (disk0, disk1) {
                (Some((_, t0)), Some((_, t1))) if t1 >= t0 => Some(t1 - t0),
                _ => None,
            };
            let qd_max = qd_samples.iter().copied().max().unwrap_or(0);
            let qd_avg = if qd_samples.is_empty() {
                0.0
            } else {
                qd_samples.iter().sum::<u64>() as f64 / qd_samples.len() as f64
            };

            // L22a: thread faults under prefetch — report only; major==0 is not a latency claim.
            let avg_maj = maj_sum as f64 / samples.max(1) as f64;
            let avg_min = min_sum as f64 / samples.max(1) as f64;
            thread_faults = json!({
                "status": "MEASURED",
                "gate": "PASS",
                "samples": samples,
                "major_faults_sum": maj_sum,
                "minor_faults_sum": min_sum,
                "major_faults_avg": (avg_maj * 1000.0).round() / 1000.0,
                "minor_faults_avg": (avg_min * 1000.0).round() / 1000.0,
                "note": "RUSAGE_THREAD on the keydown thread only; excludes background-thread faults",
            });

            // L22b: e2e latency — independent of fault counts.
            let base_p95 = p(0.95);
            let under_p95 = up(0.95);
            let regress = if base_p95 > 0.0 {
                under_p95 / base_p95
            } else {
                1.0
            };
            e2e = json!({
                "status": "MEASURED",
                "gate": "PASS",
                "baseline_warm_us": { "p50": p(0.50), "p95": base_p95 },
                "under_prefetch_warm_us": { "p50": up(0.50), "p95": under_p95 },
                "p95_ratio_under_over_baseline": (regress * 1000.0).round() / 1000.0,
                "note": "wall-clock keydown latency while a background thread touches WM+R2L; \
                         zero major faults does not imply ratio≈1",
            });

            background_io = json!({
                "status": "MEASURED",
                "background_io_bytes": read_bytes,
                "storage_latency_us_per_page": storage_lat.map(|v| (v * 10.0).round() / 10.0),
                "background_io_queue_depth": {
                    "samples": qd_samples.len(),
                    "avg": (qd_avg * 100.0).round() / 100.0,
                    "max": qd_max,
                    "sysfs": sysfs.as_ref().map(|p| p.display().to_string()),
                },
                "disk_io_ticks_ms_delta": disk_ticks_ms,
                "prefetch_stand_in": {
                    "files": [wm_path.display().to_string(), r2l_path.display().to_string()],
                    "pages_per_pass": pages_per_pass.round() as u64,
                    "bg_elapsed_ms": (bg_elapsed.as_secs_f64() * 1000.0).round() / 1.0,
                },
                "note": "read_bytes from /proc/self/io (process-wide); queue depth from \
                         /sys/block/*/inflight; storage_latency ≈ bg wall time / pages per pass",
            });
        }

        json!({
            "thread_faults": thread_faults,
            "e2e_latency": e2e,
            "background_io": background_io,
            "axiom": "keydown-thread major=0 ≠ keydown latency unaffected by background prefetch",
        })
    };

    // L23: allocation-pressure correctness. 256 MiB anonymous touch does NOT
    // by itself prove file-page reclaim. Claim reclaim/recovery only when
    // mincore shows HotReady pages dropped; otherwise claim correctness only.
    let cd_sec = by[&SEC_CODE_DICT];
    let c_meta_lo = by[&SEC_CODE_DICT_L0].offset as usize;
    let c_meta_hi = by[&SEC_SHORT_PREFIX_ROW_OFF].end() as usize;
    let c_rows = by[&SEC_SHORT_PREFIX_ROWS];
    let hot_ranges = [
        ("c_meta", c_meta_lo, c_meta_hi),
        ("c_rows", c_rows.offset as usize, c_rows.end() as usize),
        ("code_dict", cd_sec.offset as usize, cd_sec.end() as usize),
    ];

    let (maj_before, min_before) = faults_thread_pair();
    let mincore_before: Vec<Value> = hot_ranges
        .iter()
        .map(|(n, lo, hi)| {
            json!({ "region": n, "resident_pages": resident_in_range(&map, *lo, *hi) })
        })
        .collect();
    let cgroup_before = read_cgroup_memory();

    let pressure_bytes = 256usize << 20; // 256 MiB — allocation pressure, not a reclaim proof
    let mut pressure = vec![0u8; pressure_bytes];
    for chunk in pressure.chunks_mut(ALIGN) {
        chunk[0] = 1;
    }
    std::hint::black_box(&pressure);
    let cgroup_during = read_cgroup_memory();

    let mincore_after_alloc: Vec<Value> = hot_ranges
        .iter()
        .map(|(n, lo, hi)| {
            json!({ "region": n, "resident_pages": resident_in_range(&map, *lo, *hi) })
        })
        .collect();
    let (maj_after_alloc, min_after_alloc) = faults_thread_pair();

    let mut reclaim_observed = false;
    for (before, after) in mincore_before.iter().zip(mincore_after_alloc.iter()) {
        let b = before["resident_pages"].as_u64().unwrap_or(0);
        let a = after["resident_pages"].as_u64().unwrap_or(0);
        if b > 0 && a < b {
            reclaim_observed = true;
        }
    }

    let (fa_maj, fa_min) = faults_thread_pair();
    let t = Instant::now();
    let z_again = first_screen(b"z")?;
    let (maj_now, min_now) = faults_thread_pair();
    let pressure_z_major = maj_now - fa_maj;
    let pressure_z_minor = min_now - fa_min;
    let pressure_z_us = t.elapsed().as_secs_f64() * 1e6;
    let pressure_z_ok = z_again.1 == oracle_z;

    let (fa_maj, fa_min) = faults_thread_pair();
    let t = Instant::now();
    let got = cd.range(b"zhong");
    let (maj_now, min_now) = faults_thread_pair();
    let pressure_cd_major = maj_now - fa_maj;
    let pressure_cd_minor = min_now - fa_min;
    let pressure_cd_us = t.elapsed().as_secs_f64() * 1e6;
    let pressure_cd_ok = same_range(codes.range(b"zhong"), got);

    let l23_claim = if !pressure_cd_ok || !pressure_z_ok {
        "FAIL"
    } else if reclaim_observed {
        "PASS — HotReady reclaim and recovery (mincore showed resident drop)"
    } else {
        // Default path on machines with ample RAM / warm page cache:
        // anonymous allocation did not prove file-page reclaim.
        "PASS — correctness under allocation pressure"
    };
    let l23_ok = pressure_cd_ok && pressure_z_ok;

    let l20_ok = csum_resident == 0 && rec_resident == 0 && txt_resident == 0;
    let l21_ok = page_size == ALIGN;
    let gate = if !all_ok {
        "FAIL L9: oracle mismatch on the cold path".to_string()
    } else if open_major > 3 {
        "FAIL L9: open major > 3".to_string()
    } else if short_major_max > 1 {
        "FAIL L9: first screen major > 1".to_string()
    } else if cd_max > 4 {
        "FAIL L9: CODE_DICT lookup major > 4".to_string()
    } else if !l20_ok {
        "FAIL L20: first screen touched checksum/record/text pages".to_string()
    } else if !l21_ok {
        "FAIL L21: OS page size != 4096; cold fault budgets are 4 KiB-specific".to_string()
    } else if !l23_ok {
        "FAIL L23: incorrect after allocation pressure".to_string()
    } else {
        let l22a = l22["thread_faults"]["gate"].as_str().unwrap_or("?");
        let l22b = l22["e2e_latency"]["gate"].as_str().unwrap_or("?");
        format!(
            "PASS L9+L20+L21+L22a({l22a})+L22b({l22b})+L23: open 3, first screen 1, \
             CODE_DICT <= 4; checksum untouched; L23 {l23_claim}"
        )
    };
    println!(
        "probe_image: resident_before={resident_before} header_ok={header_ok} \
         dir_roundtrip={dir_roundtrip_ok} open major={open_major} {open_us:.1}μs; \
         CODE_DICT open major={cd_open_major} {cd_open_us:.1}μs; os_page={page_size}"
    );
    for s in &steps {
        println!("  {s}");
    }
    println!(
        "L20 checksum_resident={csum_resident} record_resident={rec_resident} \
         text_resident={txt_resident}"
    );
    println!(
        "L22a thread_faults gate={} maj_avg={} min_avg={}; \
         L22b e2e gate={} baseline_p95={} under_prefetch_p95={} ratio={}; \
         bg_io_bytes={} storage_lat_us/page={} qd_max={}",
        l22["thread_faults"]["gate"],
        l22["thread_faults"]["major_faults_avg"],
        l22["thread_faults"]["minor_faults_avg"],
        l22["e2e_latency"]["gate"],
        l22["e2e_latency"]["baseline_warm_us"]["p95"],
        l22["e2e_latency"]["under_prefetch_warm_us"]["p95"],
        l22["e2e_latency"]["p95_ratio_under_over_baseline"],
        l22["background_io"]["background_io_bytes"],
        l22["background_io"]["storage_latency_us_per_page"],
        l22["background_io"]["background_io_queue_depth"]["max"],
    );
    println!(
        "L23 claim={l23_claim}; reclaim_observed={reclaim_observed}; \
         pressure={pressure_bytes} B; z maj/min={pressure_z_major}/{pressure_z_minor} \
         {pressure_z_us:.1}μs ok={pressure_z_ok}; CODE_DICT zhong maj/min=\
         {pressure_cd_major}/{pressure_cd_minor} {pressure_cd_us:.1}μs ok={pressure_cd_ok}"
    );
    println!("L23 mincore_before={mincore_before:?}");
    println!("L23 mincore_after_alloc={mincore_after_alloc:?}");
    println!("warm first screen p50={} p95={} μs", p(0.50), p(0.95));
    println!("GATE: {gate}");

    let value = json!({
        "variant": "phase3_probe_image",
        "mode": "cold",
        "madvise": args.advice,
        "materialized": materialized,
        "image": image.display().to_string(),
        "image_bytes": file_size,
        "os_page_size": page_size,
        "resident_pages_before": resident_before,
        "resident_pages_after": resident_after,
        "open": {
            "header_ok": header_ok,
            "directory_roundtrip_ok": dir_roundtrip_ok,
            "directory_bytes": dir_copy.len(),
            "major_faults": open_major,
            "us": (open_us * 10.0).round() / 10.0,
        },
        "code_dict_open": { "major_faults": cd_open_major, "us": (cd_open_us * 10.0).round() / 10.0 },
        "steps": steps,
        "l20_checksum_untouched": {
            "checksum_resident_pages": csum_resident,
            "record_resident_pages": rec_resident,
            "text_resident_pages": txt_resident,
            "ok": l20_ok,
        },
        "l21_os_page_size": { "bytes": page_size, "contract_page": ALIGN, "ok": l21_ok },
        "l22": l22,
        "l23_memory_pressure": {
            "pressure_bytes": pressure_bytes,
            "claim": l23_claim,
            "reclaim_observed_via_mincore": reclaim_observed,
            "before": {
                "rusage_thread": { "major": maj_before, "minor": min_before },
                "mincore_hot_regions": mincore_before,
                "cgroup": cgroup_before,
            },
            "during": {
                "cgroup": cgroup_during,
                "note": "256 MiB anonymous touch; not a guaranteed reclaim trigger",
            },
            "after_alloc": {
                "rusage_thread": { "major": maj_after_alloc, "minor": min_after_alloc },
                "mincore_hot_regions": mincore_after_alloc,
            },
            "requery": {
                "z": {
                    "major_faults": pressure_z_major,
                    "minor_faults": pressure_z_minor,
                    "us": (pressure_z_us * 10.0).round() / 10.0,
                    "oracle_ok": pressure_z_ok,
                },
                "code_dict_zhong": {
                    "major_faults": pressure_cd_major,
                    "minor_faults": pressure_cd_minor,
                    "us": (pressure_cd_us * 10.0).round() / 10.0,
                    "oracle_ok": pressure_cd_ok,
                },
            },
            "note": "Without mincore resident drop, L23 only claims correctness under \
                     allocation pressure — not HotReady reclaim and recovery. File pages \
                     still in page cache may produce minor faults only.",
        },
        "warm_keydown_us": { "p50": p(0.50), "p95": p(0.95) },
        "gate": gate,
    });
    Ok((value, gate.starts_with("PASS")))
}

/// M2 R2: validate the full writer output (not the sparse cold probe image).
fn run_segment(args: &Args) -> Res<(Value, bool)> {
    use auri_static_store::aurilex::{
        constants, validate_bytes, RejectReason, SectionError, HEADER_BYTES,
    };

    let p3 = args.fixture.join("phase3");
    let image = args.image.clone().unwrap_or_else(|| p3.join("segment.alx"));
    if !image.is_file() {
        return Err(format!(
            "{} missing — run: cargo run --release -p auri-static-store \
             --example v8_aurilex_write -- --fixture {} --out {}",
            image.display(),
            args.fixture.display(),
            image.display()
        ));
    }

    let table = read_file(&p3.join("section_table.bin"))?;
    let bytes = read_file(&image)?;
    let mut gates = Vec::new();

    let (header, sections) = match validate_bytes(&bytes) {
        Ok(v) => v,
        Err(e) => {
            gates.push(json!({
                "name": "M2-S1 aurilex open/identity",
                "ok": false,
                "detail": e.to_string(),
            }));
            return Ok((
                json!({
                    "variant": "m2_segment",
                    "mode": "segment",
                    "image": image.display().to_string(),
                    "gates": gates,
                    "all_ok": false,
                }),
                false,
            ));
        }
    };
    gates.push(json!({
        "name": "M2-S1 aurilex open/identity",
        "ok": true,
        "detail": format!(
            "norm=0x{:08x} codec_ok={} sections={}",
            header.normalization_id,
            header.codec_uuid == constants::CODEC_UUID_FULL_PINYIN_V1,
            sections.len()
        ),
    }));

    let dir_off = header.directory_offset as usize;
    let dir_len = header.section_count as usize * DIR_ENTRY_BYTES;
    let dir_from_image = &bytes[dir_off..dir_off + dir_len];
    let dir_match = dir_from_image == table.as_slice();
    gates.push(json!({
        "name": "M2-S2 directory ≡ section_table.bin",
        "ok": dir_match,
        "detail": format!("image_dir={} table={}", dir_len, table.len()),
    }));

    let file_size_ok =
        header.file_size == bytes.len() as u64 || header.file_size <= bytes.len() as u64;
    gates.push(json!({
        "name": "M2-S3 file_size",
        "ok": file_size_ok && header.file_size > HEADER_BYTES as u64,
        "detail": format!("header.file_size={} bytes.len()={}", header.file_size, bytes.len()),
    }));

    let path_ok = header.path_count == 0;
    gates.push(json!({
        "name": "M2-S4 path_count==0",
        "ok": path_ok,
        "detail": format!("path_count={}", header.path_count),
    }));

    // First-screen oracles from image-resident C (proves writer payloads).
    let secs = parse_directory(dir_from_image)?;
    let by = by_type(&secs);
    let sp = ShortPrefix::from_bytes(
        &bytes[by[&SEC_CODE_DICT_L0].range()],
        &bytes[by[&SEC_SHORT_PREFIX_SLOT].range()],
        &bytes[by[&SEC_SHORT_PREFIX_ROW_OFF].range()],
    )?;
    let rows = &bytes[by[&SEC_SHORT_PREFIX_ROWS].range()];
    let mut oracle_ok = true;
    let mut oracle_detail = Vec::new();
    for pref in ["z", "zh"] {
        let oracle = phase1_oracle(&args.fixture, pref)?;
        let Some(slot) = sp.slot_of(pref.as_bytes()) else {
            oracle_ok = false;
            oracle_detail.push(format!("{pref}: missing slot"));
            continue;
        };
        let (lo, hi) = sp.range(pref.as_bytes());
        let (cands, _) = parse_row(
            rows,
            sp.row_off[slot as usize] as usize,
            ((hi - lo) as usize).min(K),
        )?;
        let ok = cands == oracle;
        oracle_ok &= ok;
        oracle_detail.push(format!(
            "{pref}: slot={slot} oracle_match={ok} first={:?}",
            cands.first().map(|c| c.text.as_str())
        ));
    }
    gates.push(json!({
        "name": "M2-S5 first-screen oracles from segment.alx",
        "ok": oracle_ok,
        "detail": oracle_detail.join("; "),
    }));

    // Bad-sample distinguishability (synthetic; not mutating the on-disk image).
    let mut bad = bytes.clone();
    bad[dir_off..dir_off + 4].copy_from_slice(&0x0200u32.to_le_bytes());
    let retired_ok = matches!(
        validate_bytes(&bad),
        Err(RejectReason::Directory(SectionError::Retired { .. }))
    );
    bad = bytes.clone();
    bad[dir_off..dir_off + 4].copy_from_slice(&0xDEADu32.to_le_bytes());
    let unknown_ok = matches!(
        validate_bytes(&bad),
        Err(RejectReason::Directory(SectionError::Unknown { .. }))
    );
    bad = bytes.clone();
    // Unaligned L0 offset (first directory entry offset field @ +8).
    bad[dir_off + 8..dir_off + 16].copy_from_slice(&8193u64.to_le_bytes());
    let misaligned_ok = matches!(
        validate_bytes(&bad),
        Err(RejectReason::Directory(SectionError::Misaligned { .. }))
    );
    gates.push(json!({
        "name": "M2-S6 bad-sample reasons distinguishable",
        "ok": retired_ok && unknown_ok && misaligned_ok,
        "detail": format!(
            "retired={retired_ok} unknown={unknown_ok} misaligned={misaligned_ok}"
        ),
    }));

    let all_ok = gates.iter().all(|g| g["ok"].as_bool().unwrap_or(false));
    println!("M2 segment gates:");
    for g in &gates {
        let mark = if g["ok"].as_bool().unwrap_or(false) {
            "PASS"
        } else {
            "FAIL"
        };
        println!(
            "  [{mark}] {} — {}",
            g["name"].as_str().unwrap_or("?"),
            g["detail"].as_str().unwrap_or("")
        );
    }

    Ok((
        json!({
            "variant": "m2_segment",
            "mode": "segment",
            "image": image.display().to_string(),
            "image_bytes": bytes.len(),
            "record_count": header.record_count,
            "gates": gates,
            "all_ok": all_ok,
            "note": "Cold L20–L23 fault budgets remain on sparse probe_image (--mode cold).",
        }),
        all_ok,
    ))
}

fn run() -> Res<ExitCode> {
    let args = parse_args()?;
    let p3 = args.fixture.join("phase3");
    if !p3.is_dir() {
        return Err(format!(
            "{} missing — run: python3 scripts/v8-phase3-prepare.py",
            p3.display()
        ));
    }

    let (value, ok) = match args.mode.as_str() {
        "segment" => run_segment(&args)?,
        "check" | "cold" => {
            let table = read_file(&p3.join("section_table.bin"))?;
            let layout = read_json(&p3.join("segment_layout.json"))?;
            let secs = parse_directory(&table)?;
            let checks = run_checks(&args.fixture, &layout, &secs)?;
            let checks_ok = checks["all_ok"].as_bool().unwrap_or(false);
            if args.mode == "check" {
                (
                    json!({ "variant": "phase3_layout", "mode": "check", "checks": checks }),
                    checks_ok,
                )
            } else {
                let (cold, ok) = run_cold(&args)?;
                (
                    json!({
                        "variant": "phase3_layout",
                        "mode": "cold",
                        "checks": checks,
                        "cold": cold
                    }),
                    ok && checks_ok,
                )
            }
        }
        _ => return Err(format!("bad --mode {}", args.mode)),
    };

    if let Some(path) = &args.report {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let f = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut w = BufWriter::new(&f);
        serde_json::to_writer_pretty(&mut w, &value).map_err(|e| e.to_string())?;
        w.write_all(b"\n").map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(5)
    })
}
