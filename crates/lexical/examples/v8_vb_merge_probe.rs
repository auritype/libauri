//! V8 V-B 探针：静态有序流 + 纯内存用户 Overlay（协议：`docs/governance/rfc/v8-vb-order-contract.md`）。
//!
//! ```bash
//! cargo run --release -p auri-lexical --example v8_vb_merge_probe -- \
//!     --fixture data/v8-wm-probe --out data/v8-wm-probe/vb/reports
//! ```
//!
//! 语义（评审结论，RFC §3.1 / §4）：
//! - 词法层不做跨源排序：输出静态 Top-N 与用户 Top-N 两条独立有序流。
//! - 身份 I1：`(codec 隐式, surface_code, text)`；重复只在静态流按静态位置输出一次，带双源 provenance。
//! - C1 引擎层 Tombstone 屏蔽静态行，静态流不早停；C2 `#@forget` 只删用户词条，静态同形词仍可见。
//!
//! 夹具：Phase-1 `wm.bin` / `rank_to_lex.u32` / `rank_by_lex.u32`（仅 Oracle）/ `codes.*`，
//! Phase-3 `record_table.bin` / `text_pool.bin`（文本 payload）。
//!
//! 退出码：0 = 硬门禁全部通过；1 = 夹具/IO 错误；2 = 参数错误；4 = Oracle 或硬门禁失败。

use std::alloc::{GlobalAlloc, Layout, System};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use auri_lexical::wavelet_matrix::WaveletMatrix;
use memmap2::Mmap;
use serde_json::{json, Value};

// ── 分配计数 ──────────────────────────────────────────────────────────

struct CountingAlloc;
static ALLOCS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

type Res<T> = Result<T, String>;

const NMAX: usize = 128;
/// 采样静态记录时只取前 HOT 名（用户词、重复、Tombstone 目标都偏向常用区）。
const HOT: usize = 300_000;

// ── 参数 ──────────────────────────────────────────────────────────────

struct Args {
    fixture: PathBuf,
    out: Option<PathBuf>,
    configs: Vec<String>,
    indexes: Vec<String>,
    rounds: usize,
    seed: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        fixture: PathBuf::from("data/v8-wm-probe"),
        out: None,
        configs: vec![
            "base".into(),
            "adv-c1".into(),
            "adv-b".into(),
            "stress-100k".into(),
        ],
        // 默认只跑已采用的 Combined；对照仍可用 --indexes scan,userwm,hybrid
        indexes: vec!["hybrid".into()],
        rounds: 30,
        seed: 0x5EED_0B0B,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--fixture" => a.fixture = PathBuf::from(val()?),
            "--out" => a.out = Some(PathBuf::from(val()?)),
            "--configs" => a.configs = val()?.split(',').map(|s| s.trim().to_string()).collect(),
            "--indexes" => a.indexes = val()?.split(',').map(|s| s.trim().to_string()).collect(),
            "--rounds" => a.rounds = val()?.parse().map_err(|e| format!("--rounds: {e}"))?,
            "--seed" => a.seed = val()?.parse().map_err(|e| format!("--seed: {e}"))?,
            "-h" | "--help" => {
                return Err("v8_vb_merge_probe --fixture DIR [--out DIR] \
                            [--configs base,adv-c1,adv-b,stress-100k] \
                            [--indexes hybrid,scan,userwm] [--rounds N] [--seed N]"
                    .into())
            }
            other => return Err(format!("unknown arg: {other}")),
        }
    }
    for c in &a.configs {
        if !["base", "adv-c1", "adv-b", "stress-100k"].contains(&c.as_str()) {
            return Err(format!("unknown config {c}"));
        }
    }
    for i in &a.indexes {
        if !["hybrid", "scan", "userwm"].contains(&i.as_str()) {
            return Err(format!("unknown index {i}"));
        }
    }
    Ok(a)
}

// ── 静态夹具 ──────────────────────────────────────────────────────────

struct Words(Mmap);

impl AsRef<[u64]> for Words {
    fn as_ref(&self) -> &[u64] {
        // SAFETY: 构造时已验证 8 字节对齐与长度。
        unsafe { self.0.align_to::<u64>().1 }
    }
}

fn map(path: &Path) -> Res<Mmap> {
    let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: 只读映射；探针运行期间夹具不被改写。
    unsafe { Mmap::map(&f) }.map_err(|e| format!("mmap {}: {e}", path.display()))
}

fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

fn le64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

struct Static {
    wm: WaveletMatrix<Words>,
    r2l: Mmap,
    code_off: Mmap,
    codes: Mmap,
    rows: Mmap,
    text: Mmap,
    n: usize,
}

impl Static {
    fn open(fx: &Path) -> Res<Self> {
        let wm_map = map(&fx.join("wm.bin"))?;
        // SAFETY: u64 无无效位模式；下方检查对齐与长度。
        let (pre, _, post) = unsafe { wm_map.align_to::<u64>() };
        if !pre.is_empty() || !post.is_empty() {
            return Err("wm.bin not 8-byte aligned / sized".into());
        }
        let wm = WaveletMatrix::from_words(Words(wm_map)).map_err(|e| e.to_string())?;
        let n = wm.len();
        let s = Self {
            wm,
            r2l: map(&fx.join("rank_to_lex.u32"))?,
            code_off: map(&fx.join("codes.offsets.u64"))?,
            codes: map(&fx.join("codes.nul"))?,
            rows: map(&fx.join("phase3/record_table.bin"))?,
            text: map(&fx.join("phase3/text_pool.bin"))?,
            n,
        };
        if s.r2l.len() != n * 4 || s.code_off.len() != (n + 1) * 8 || s.rows.len() != n * 16 {
            return Err("fixture length mismatch".into());
        }
        Ok(s)
    }

    #[inline]
    fn lex_of_rank(&self, rank: u32) -> u32 {
        le32(&self.r2l, rank as usize * 4)
    }

    #[inline]
    fn code(&self, lex: usize) -> &[u8] {
        let a = le64(&self.code_off, lex * 8) as usize;
        let b = le64(&self.code_off, lex * 8 + 8) as usize;
        &self.codes[a..b - 1]
    }

    #[inline]
    fn text(&self, lex: usize) -> &[u8] {
        let off = le32(&self.rows, lex * 16 + 4) as usize;
        let len = u16::from_le_bytes(self.rows[lex * 16 + 8..lex * 16 + 10].try_into().unwrap());
        &self.text[off..off + len as usize]
    }

    /// payload 解码：读 RecordRowV1 + 整段文本。
    #[inline]
    fn decode(&self, lex: usize) -> u64 {
        self.text(lex)
            .iter()
            .fold(lex as u64, |a, &b| a.rotate_left(5) ^ b as u64)
    }

    fn lower_bound(&self, key: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.code(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn prefix_range(&self, p: &[u8], succ: &mut Vec<u8>) -> (usize, usize) {
        let lo = self.lower_bound(p);
        let hi = if prefix_successor(p, succ) {
            self.lower_bound(succ)
        } else {
            self.n
        };
        (lo, hi)
    }

    /// I1 身份 → 静态 lex_ordinal（写入时使用）。
    fn find(&self, code: &[u8], text: &[u8]) -> Option<u32> {
        let mut i = self.lower_bound(code);
        while i < self.n && self.code(i) == code {
            if self.text(i) == text {
                return Some(i as u32);
            }
            i += 1;
        }
        None
    }
}

/// 最后一个 < 0xFF 的字节加一并截断；全 0xFF 返回 false（= +∞）。
fn prefix_successor(p: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    out.extend_from_slice(p);
    while let Some(&last) = out.last() {
        if last < 0xFF {
            *out.last_mut().unwrap() = last + 1;
            return true;
        }
        out.pop();
    }
    false
}

// ── 可见性索引：静态 lex_ordinal → tag ────────────────────────────────

const TAG_DUP: u8 = 1;
const TAG_TOMB: u8 = 2;
const EMPTY: u32 = u32::MAX;

struct VisTable {
    keys: Vec<u32>,
    tags: Vec<u8>,
    mask: usize,
    len: usize,
}

impl VisTable {
    fn new() -> Self {
        Self {
            keys: vec![EMPTY; 16],
            tags: vec![0; 16],
            mask: 15,
            len: 0,
        }
    }

    #[inline]
    fn slot(&self, k: u32) -> usize {
        ((k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & self.mask
    }

    #[inline]
    fn get(&self, k: u32) -> u8 {
        let mut i = self.slot(k);
        loop {
            let key = self.keys[i];
            if key == k {
                return self.tags[i];
            }
            if key == EMPTY {
                return 0;
            }
            i = (i + 1) & self.mask;
        }
    }

    fn update(&mut self, k: u32, f: impl FnOnce(u8) -> u8) {
        if (self.len + 1) * 2 > self.keys.len() {
            self.grow();
        }
        let mut i = self.slot(k);
        loop {
            if self.keys[i] == k {
                self.tags[i] = f(self.tags[i]);
                return;
            }
            if self.keys[i] == EMPTY {
                self.keys[i] = k;
                self.tags[i] = f(0);
                self.len += 1;
                return;
            }
            i = (i + 1) & self.mask;
        }
    }

    fn grow(&mut self) {
        let old_k = std::mem::take(&mut self.keys);
        let old_t = std::mem::take(&mut self.tags);
        let cap = old_k.len() * 2;
        self.keys = vec![EMPTY; cap];
        self.tags = vec![0; cap];
        self.mask = cap - 1;
        self.len = 0;
        for (k, t) in old_k.into_iter().zip(old_t) {
            if k != EMPTY {
                self.update(k, |_| t);
            }
        }
    }

    fn bytes(&self) -> usize {
        self.keys.len() * 5
    }
}

// ── 用户 Overlay ──────────────────────────────────────────────────────

struct UserRec {
    code: Box<[u8]>,
    text: Box<[u8]>,
    weight: u32,
    static_lex: u32,
    /// 静态孪生存在且可见 → 用户流让位。写入时维护。
    yields: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum UserIndex {
    Scan,
    Wm,
    /// 1–2 字母前缀查写入时预计算的用户 Top-K 表（同静态 C 行思路），3+ 字母线性扫描。
    Hybrid,
}

impl UserIndex {
    fn tag(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::Wm => "userwm",
            Self::Hybrid => "hybrid",
        }
    }
}

/// 1 + 26 + 26×26 个短前缀槽；槽 0 不用。
const SHORT_SLOTS: usize = 703;

fn short_slot(p: &[u8]) -> Option<usize> {
    let az = |b: u8| b.is_ascii_lowercase().then(|| (b - b'a') as usize);
    match p {
        [a] => Some(1 + az(*a)?),
        [a, b] => Some(27 + az(*a)? * 26 + az(*b)?),
        _ => None,
    }
}

struct Overlay {
    recs: Vec<UserRec>,
    vis: VisTable,
    user_wm: Option<WaveletMatrix<Vec<u64>>>,
    user_rank_to_idx: Vec<u32>,
    short_top: Vec<u32>,
    short_len: Vec<u8>,
}

impl Overlay {
    /// 批量导入（UPSERT 累加），按 (code, text) 排序并解析 I1 身份。
    fn import(st: &Static, puts: &[(Vec<u8>, Vec<u8>, u32)]) -> Self {
        let mut m: HashMap<(&[u8], &[u8]), u32> = HashMap::with_capacity(puts.len());
        for (c, t, w) in puts {
            *m.entry((c.as_slice(), t.as_slice())).or_insert(0) += *w;
        }
        let mut recs: Vec<UserRec> = m
            .into_iter()
            .map(|((c, t), w)| UserRec {
                code: c.into(),
                text: t.into(),
                weight: w,
                static_lex: st.find(c, t).unwrap_or(EMPTY),
                yields: false,
            })
            .collect();
        recs.sort_by(|a, b| (&a.code, &a.text).cmp(&(&b.code, &b.text)));
        let mut vis = VisTable::new();
        for r in &mut recs {
            if r.static_lex != EMPTY {
                vis.update(r.static_lex, |t| t | TAG_DUP);
                r.yields = true;
            }
        }
        Self {
            recs,
            vis,
            user_wm: None,
            user_rank_to_idx: Vec::new(),
            short_top: Vec::new(),
            short_len: Vec::new(),
        }
    }

    /// 每个短前缀槽保留前 NMAX 个可见（非让位）用户记录，按 (weight DESC, idx ASC)。
    fn build_short_table(&mut self) {
        let mut per: Vec<Vec<u32>> = vec![Vec::new(); SHORT_SLOTS];
        for (i, r) in self.recs.iter().enumerate() {
            if r.yields {
                continue;
            }
            for l in 1..=2.min(r.code.len()) {
                if let Some(s) = short_slot(&r.code[..l]) {
                    per[s].push(i as u32);
                }
            }
        }
        self.short_top = vec![0; SHORT_SLOTS * NMAX];
        self.short_len = vec![0; SHORT_SLOTS];
        for (s, v) in per.iter_mut().enumerate() {
            v.sort_by_key(|&i| (Reverse(self.recs[i as usize].weight), i));
            v.truncate(NMAX);
            self.short_top[s * NMAX..s * NMAX + v.len()].copy_from_slice(v);
            self.short_len[s] = v.len() as u8;
        }
    }

    fn find(&self, code: &[u8], text: &[u8]) -> Option<usize> {
        self.recs
            .binary_search_by(|r| (&*r.code, &*r.text).cmp(&(code, text)))
            .ok()
    }

    /// C1：引擎层 Tombstone（EXACT_IDENTITY，屏蔽静态行）。
    fn engine_tombstone(&mut self, st: &Static, code: &[u8], text: &[u8]) -> bool {
        let Some(lex) = st.find(code, text) else {
            return false;
        };
        self.vis.update(lex, |t| t | TAG_TOMB);
        if let Some(i) = self.find(code, text) {
            self.recs[i].yields = false;
        }
        true
    }

    /// C2：`#@forget`（TEXT + USER_SOURCE_ONLY），只删用户词条。
    fn forget(&mut self, text: &[u8]) -> usize {
        let before = self.recs.len();
        let mut cleared = Vec::new();
        self.recs.retain(|r| {
            let keep = &*r.text != text;
            if !keep && r.static_lex != EMPTY {
                cleared.push(r.static_lex);
            }
            keep
        });
        for lex in cleared {
            self.vis.update(lex, |t| t & !TAG_DUP);
        }
        before - self.recs.len()
    }

    fn build_user_wm(&mut self) {
        let n = self.recs.len();
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_by_key(|&i| (Reverse(self.recs[i as usize].weight), i));
        let mut rank_by_idx = vec![0u32; n];
        for (rank, &i) in order.iter().enumerate() {
            rank_by_idx[i as usize] = rank as u32;
        }
        self.user_wm = Some(WaveletMatrix::build(&rank_by_idx));
        self.user_rank_to_idx = order;
    }

    fn lower_bound(&self, key: &[u8]) -> usize {
        self.recs.partition_point(|r| &*r.code < key)
    }

    fn prefix_range(&self, p: &[u8], succ: &mut Vec<u8>) -> (usize, usize) {
        let lo = self.lower_bound(p);
        let hi = if prefix_successor(p, succ) {
            self.lower_bound(succ)
        } else {
            self.recs.len()
        };
        (lo, hi)
    }

    fn bytes(&self) -> usize {
        let recs: usize = self
            .recs
            .iter()
            .map(|r| std::mem::size_of::<UserRec>() + r.code.len() + r.text.len())
            .sum();
        let wm = self.user_wm.as_ref().map_or(0, |w| w.size_bytes());
        recs + self.vis.bytes()
            + wm
            + self.user_rank_to_idx.len() * 4
            + self.short_top.len() * 4
            + self.short_len.len()
    }
}

// ── 查询 ──────────────────────────────────────────────────────────────

#[derive(Default, Clone, Copy)]
struct Stats {
    wm_calls: u64,
    vis_probes: u64,
    raw_static: u64,
    tomb_skips: u64,
    payload: u64,
    user_scanned: u64,
    user_wm_calls: u64,
    user_yield_skips: u64,
    max_depth: u64,
}

struct Out {
    st: Vec<(u32, bool)>,
    us: Vec<u32>,
    base: Vec<u32>,
}

impl Out {
    fn new() -> Self {
        Self {
            st: Vec::with_capacity(NMAX + 1),
            us: Vec::with_capacity(NMAX + 1),
            base: Vec::with_capacity(NMAX + 1),
        }
    }
}

#[inline(never)]
fn base_only(
    s: &Static,
    lo: usize,
    hi: usize,
    n: usize,
    out: &mut Vec<u32>,
    stats: &mut Stats,
) -> u64 {
    out.clear();
    let mut acc = 0;
    let cnt = hi - lo;
    let mut k = 0;
    while out.len() < n && k < cnt {
        let rank = s.wm.range_quantile(lo, hi, k).unwrap();
        k += 1;
        stats.wm_calls += 1;
        let lex = s.lex_of_rank(rank);
        acc ^= s.decode(lex as usize);
        stats.payload += 1;
        out.push(lex);
    }
    acc
}

/// 静态流 + 可见性：引擎层 Tombstone 跳过且不早停；重复带双源 provenance。
#[inline(never)]
fn static_stream(
    s: &Static,
    ov: &Overlay,
    lo: usize,
    hi: usize,
    n: usize,
    out: &mut Vec<(u32, bool)>,
    stats: &mut Stats,
) -> u64 {
    out.clear();
    let mut acc = 0;
    let cnt = hi - lo;
    let mut k = 0;
    while out.len() < n && k < cnt {
        let rank = s.wm.range_quantile(lo, hi, k).unwrap();
        k += 1;
        stats.wm_calls += 1;
        stats.raw_static += 1;
        let lex = s.lex_of_rank(rank);
        stats.vis_probes += 1;
        let tag = ov.vis.get(lex);
        if tag & TAG_TOMB != 0 {
            stats.tomb_skips += 1;
            continue;
        }
        acc ^= s.decode(lex as usize);
        stats.payload += 1;
        out.push((lex, tag & TAG_DUP != 0));
    }
    stats.max_depth = stats.max_depth.max(k as u64);
    acc
}

#[inline]
fn user_better(ov: &Overlay, a: u32, b: u32) -> bool {
    let (wa, wb) = (ov.recs[a as usize].weight, ov.recs[b as usize].weight);
    wa > wb || (wa == wb && a < b)
}

/// 用户流：按 (weight DESC, surface_code, text) 取前 N；让位给可见静态孪生的记录跳过。
#[inline(never)]
fn user_stream(
    ov: &Overlay,
    p: &[u8],
    n: usize,
    idx: UserIndex,
    succ: &mut Vec<u8>,
    out: &mut Vec<u32>,
    stats: &mut Stats,
) {
    out.clear();
    if idx == UserIndex::Hybrid {
        if let Some(slot) = short_slot(p) {
            let len = (ov.short_len[slot] as usize).min(n);
            out.extend_from_slice(&ov.short_top[slot * NMAX..slot * NMAX + len]);
            return;
        }
    }
    let (ulo, uhi) = ov.prefix_range(p, succ);
    match idx {
        UserIndex::Scan | UserIndex::Hybrid => {
            for i in ulo..uhi {
                stats.user_scanned += 1;
                let r = &ov.recs[i];
                if r.yields {
                    stats.user_yield_skips += 1;
                    continue;
                }
                let i = i as u32;
                if out.len() == n && !user_better(ov, i, *out.last().unwrap()) {
                    continue;
                }
                let pos = out.partition_point(|&j| user_better(ov, j, i));
                out.insert(pos, i);
                if out.len() > n {
                    out.pop();
                }
            }
        }
        UserIndex::Wm => {
            let wm = ov.user_wm.as_ref().unwrap();
            let cnt = uhi - ulo;
            let mut k = 0;
            while out.len() < n && k < cnt {
                let rank = wm.range_quantile(ulo, uhi, k).unwrap();
                k += 1;
                stats.user_wm_calls += 1;
                let i = ov.user_rank_to_idx[rank as usize];
                if ov.recs[i as usize].yields {
                    stats.user_yield_skips += 1;
                    continue;
                }
                out.push(i);
            }
        }
    }
}

// ── 真值（Oracle 输入，独立于 Overlay 索引）────────────────────────────

type Ident = (Vec<u8>, Vec<u8>);

#[derive(Default)]
struct Truth {
    user: HashMap<Ident, u32>,
    tomb: HashSet<Ident>,
}

struct OracleCodes<'a> {
    codes: Vec<&'a [u8]>,
    rank_by_lex: Vec<u32>,
}

fn read_u32s(path: &Path) -> Res<Vec<u32>> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect())
}

type OracleOut = (Vec<(u32, bool)>, Vec<(Vec<u8>, Vec<u8>, u32)>, usize);

/// 全量 Oracle：区间用 `partition_point(starts_with)`，身份用字节比较，不用 lex 解析结果。
fn oracle(s: &Static, oc: &OracleCodes, truth: &Truth, p: &[u8], n: usize) -> OracleOut {
    let lo = oc.codes.partition_point(|c| *c < p);
    let hi = oc.codes.partition_point(|c| *c < p || c.starts_with(p));
    let mut vis_static: Vec<(u32, u32)> = Vec::new();
    let mut vis_ident: HashSet<Ident> = HashSet::new();
    for lex in lo..hi {
        let id = (oc.codes[lex].to_vec(), s.text(lex).to_vec());
        if truth.tomb.contains(&id) {
            continue;
        }
        vis_static.push((oc.rank_by_lex[lex], lex as u32));
        vis_ident.insert(id);
    }
    let visible_total = vis_static.len();
    vis_static.sort_unstable();
    let st: Vec<(u32, bool)> = vis_static
        .iter()
        .take(n)
        .map(|&(_, lex)| {
            let id = (
                oc.codes[lex as usize].to_vec(),
                s.text(lex as usize).to_vec(),
            );
            (lex, truth.user.contains_key(&id))
        })
        .collect();
    let mut us: Vec<(Vec<u8>, Vec<u8>, u32)> = truth
        .user
        .iter()
        .filter(|((c, t), _)| c.starts_with(p) && !vis_ident.contains(&(c.clone(), t.clone())))
        .map(|((c, t), &w)| (c.clone(), t.clone(), w))
        .collect();
    us.sort_by(|a, b| (Reverse(a.2), &a.0, &a.1).cmp(&(Reverse(b.2), &b.0, &b.1)));
    us.truncate(n);
    (st, us, visible_total)
}

// ── 数据生成 ──────────────────────────────────────────────────────────

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, m: usize) -> usize {
        (self.next() % m as u64) as usize
    }
}

struct Scenario {
    name: String,
    user_n: usize,
    dup_ratio: f64,
    tomb_ratio: f64,
    forget_ratio: f64,
    top_n: usize,
    adv_tomb: Vec<&'static str>,
    adv_dup: Vec<&'static str>,
}

fn scenario(name: &str) -> Scenario {
    let mut s = Scenario {
        name: name.into(),
        user_n: 20_000,
        dup_ratio: 0.01,
        tomb_ratio: 0.01,
        forget_ratio: 0.01,
        top_n: 20,
        adv_tomb: vec![],
        adv_dup: vec![],
    };
    match name {
        "adv-c1" => s.adv_tomb = vec!["a", "sh", "zh", "zhong", "zhongguo"],
        "adv-b" => s.adv_dup = vec!["a", "sh", "zh", "zhong", "zhongguo"],
        "stress-100k" => s.user_n = 100_000,
        _ => {}
    }
    s
}

fn user_weight(rng: &mut XorShift) -> u32 {
    // 一半取导入缺省权重 100（制造同权重决胜），一半 1..=1000。
    if rng.below(2) == 0 {
        100
    } else {
        1 + rng.below(1000) as u32
    }
}

fn hot_lex(s: &Static, rng: &mut XorShift) -> usize {
    s.lex_of_rank(rng.below(HOT.min(s.n)) as u32) as usize
}

struct Built {
    ov: Overlay,
    truth: Truth,
    queries: Vec<Vec<u8>>,
    write: Value,
}

fn build(s: &Static, sc: &Scenario, seed: u64) -> Built {
    let mut rng = XorShift(seed ^ (sc.user_n as u64) << 20);
    let mut truth = Truth::default();
    let mut puts: Vec<(Vec<u8>, Vec<u8>, u32)> = Vec::with_capacity(sc.user_n);
    let n_dup = (sc.user_n as f64 * sc.dup_ratio).round() as usize;
    let mut dup_ids: Vec<Ident> = Vec::new();

    let mut scratch = Vec::new();
    let add_dup = |lex: usize,
                   rng: &mut XorShift,
                   puts: &mut Vec<(Vec<u8>, Vec<u8>, u32)>,
                   truth: &mut Truth| {
        let id = (s.code(lex).to_vec(), s.text(lex).to_vec());
        if truth.user.contains_key(&id) {
            return None;
        }
        let w = user_weight(rng);
        truth.user.insert(id.clone(), w);
        puts.push((id.0.clone(), id.1.clone(), w));
        Some(id)
    };
    while dup_ids.len() < n_dup {
        let lex = hot_lex(s, &mut rng);
        if let Some(id) = add_dup(lex, &mut rng, &mut puts, &mut truth) {
            dup_ids.push(id);
        }
    }
    // 对抗 B：指定前缀的静态 Top-20 全部成为用户重复词。
    let mut base_buf = Vec::with_capacity(NMAX + 1);
    let mut st0 = Stats::default();
    for p in &sc.adv_dup {
        let (lo, hi) = s.prefix_range(p.as_bytes(), &mut scratch);
        base_only(s, lo, hi, sc.top_n, &mut base_buf, &mut st0);
        for &lex in &base_buf {
            if let Some(id) = add_dup(lex as usize, &mut rng, &mut puts, &mut truth) {
                dup_ids.push(id);
            }
        }
    }
    // 用户新增词：两条常用静态记录拼接，且静态中不存在。
    while puts.len() < sc.user_n {
        let (a, b) = (hot_lex(s, &mut rng), hot_lex(s, &mut rng));
        let mut code = s.code(a).to_vec();
        code.extend_from_slice(s.code(b));
        if code.len() > 40 {
            continue;
        }
        let mut text = s.text(a).to_vec();
        text.extend_from_slice(s.text(b));
        if s.find(&code, &text).is_some() {
            continue;
        }
        let id = (code, text);
        if truth.user.contains_key(&id) {
            continue;
        }
        let w = user_weight(&mut rng);
        truth.user.insert(id.clone(), w);
        puts.push((id.0, id.1, w));
    }

    let t = Instant::now();
    let mut ov = Overlay::import(s, &puts);
    let import_ms = t.elapsed().as_secs_f64() * 1e3;

    // C1：引擎层 Tombstone。约 10% 打在重复词的静态孪生上（用户实例应恢复可见）。
    let n_tomb = (sc.user_n as f64 * sc.tomb_ratio).round() as usize;
    let mut tomb_targets: Vec<Ident> = Vec::new();
    for i in 0..n_tomb {
        if i % 10 == 0 && !dup_ids.is_empty() {
            tomb_targets.push(dup_ids[rng.below(dup_ids.len())].clone());
        } else {
            let lex = hot_lex(s, &mut rng);
            tomb_targets.push((s.code(lex).to_vec(), s.text(lex).to_vec()));
        }
    }
    for p in &sc.adv_tomb {
        let (lo, hi) = s.prefix_range(p.as_bytes(), &mut scratch);
        base_only(s, lo, hi, sc.top_n, &mut base_buf, &mut st0);
        for &lex in &base_buf {
            tomb_targets.push((s.code(lex as usize).to_vec(), s.text(lex as usize).to_vec()));
        }
    }
    let t = Instant::now();
    let mut tomb_applied = 0;
    for (c, x) in &tomb_targets {
        if ov.engine_tombstone(s, c, x) {
            tomb_applied += 1;
        }
        truth.tomb.insert((c.clone(), x.clone()));
    }
    let tomb_us = t.elapsed().as_secs_f64() * 1e6 / tomb_targets.len().max(1) as f64;

    // C2：`#@forget`。一半遗忘重复词（静态同形词必须保持可见），一半遗忘普通用户词。
    let n_forget = (sc.user_n as f64 * sc.forget_ratio).round() as usize;
    let mut user_ids: Vec<Ident> = truth.user.keys().cloned().collect();
    user_ids.sort();
    let mut forget_texts: Vec<Vec<u8>> = Vec::new();
    let mut forgotten_dup_codes: Vec<Vec<u8>> = Vec::new();
    for i in 0..n_forget {
        let id = if i % 2 == 0 && !dup_ids.is_empty() {
            dup_ids[rng.below(dup_ids.len())].clone()
        } else {
            user_ids[rng.below(user_ids.len())].clone()
        };
        if i % 2 == 0 {
            forgotten_dup_codes.push(id.0.clone());
        }
        forget_texts.push(id.1);
    }
    let t = Instant::now();
    let mut forget_removed = 0;
    for text in &forget_texts {
        forget_removed += ov.forget(text);
    }
    let forget_us = t.elapsed().as_secs_f64() * 1e6 / forget_texts.len().max(1) as f64;
    for text in &forget_texts {
        truth.user.retain(|(_, t), _| t != text);
    }

    let t = Instant::now();
    ov.build_user_wm();
    let user_wm_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    ov.build_short_table();
    let short_table_ms = t.elapsed().as_secs_f64() * 1e3;

    // 查询集：固定短/长前缀 + 随机静态前缀 + 用户码前缀 + 重复/遗忘/Tombstone 定向前缀。
    let mut queries: Vec<Vec<u8>> = ["z", "zh", "a", "sh", "zhong", "zhongguo", "ni", "shi"]
        .iter()
        .map(|q| q.as_bytes().to_vec())
        .collect();
    for _ in 0..200 {
        let c = s.code(hot_lex(s, &mut rng));
        if c.len() >= 3 {
            let l = 3 + rng.below(c.len().min(8) - 2);
            queries.push(c[..l.min(c.len())].to_vec());
        }
    }
    for _ in 0..100 {
        let r = &ov.recs[rng.below(ov.recs.len())];
        let l = 2 + rng.below(r.code.len().saturating_sub(1).max(1));
        queries.push(r.code[..l.min(r.code.len())].to_vec());
    }
    for id in dup_ids.iter().take(50) {
        queries.push(id.0.clone());
    }
    for c in forgotten_dup_codes.iter().take(50) {
        queries.push(c.clone());
    }
    for (c, _) in tomb_targets.iter().step_by(10).take(50) {
        queries.push(c.clone());
    }
    for p in sc.adv_tomb.iter().chain(sc.adv_dup.iter()) {
        queries.push(p.as_bytes().to_vec());
    }
    // No-match：确定不在编码空间内的前缀（用于诊断空结果路径）。
    for p in [b"qqq".as_slice(), b"xyzzy", b"zzzzz", b"vx", b"vq"] {
        queries.push(p.to_vec());
    }
    queries.sort();
    queries.dedup();

    let write = json!({
        "user_records_visible": ov.recs.len(),
        "dup_records": ov.recs.iter().filter(|r| r.static_lex != EMPTY).count(),
        "yielding_records": ov.recs.iter().filter(|r| r.yields).count(),
        "engine_tombstones_applied": tomb_applied,
        "forget_ops": forget_texts.len(),
        "forget_removed_user_records": forget_removed,
        "import_ms": round2(import_ms),
        "engine_tombstone_us_per_op": round2(tomb_us),
        "forget_us_per_op": round2(forget_us),
        "user_wm_build_ms": round2(user_wm_ms),
        "user_short_table_build_ms": round2(short_table_ms),
        "overlay_bytes": ov.bytes(),
        "vis_table_entries": ov.vis.len,
    });
    Built {
        ov,
        truth,
        queries,
        write,
    }
}

// ── 测量工具 ──────────────────────────────────────────────────────────

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn summary_us(ns: &mut [f64]) -> Value {
    if ns.is_empty() {
        return json!(null);
    }
    ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| ns[((ns.len() - 1) as f64 * p).round() as usize] / 1e3;
    json!({
        "samples": ns.len(),
        "p50": round2(pct(0.50)),
        "p95": round2(pct(0.95)),
        "p99": round2(pct(0.99)),
        "max": round2(ns[ns.len() - 1] / 1e3),
    })
}

fn thread_faults() -> (i64, i64) {
    // SAFETY: getrusage 写入调用方提供的结构体。
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
    (ru.ru_majflt, ru.ru_minflt)
}

fn rss_bytes() -> u64 {
    fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |p| p * 4096)
}

// ── 单个场景 ──────────────────────────────────────────────────────────

fn run_scenario(
    s: &Static,
    oc: &OracleCodes,
    sc: &Scenario,
    idx: UserIndex,
    args: &Args,
) -> (Value, bool) {
    let rss0 = rss_bytes();
    let b = build(s, sc, args.seed);
    let rss1 = rss_bytes();
    let n = sc.top_n;
    let q = &b.queries;
    let mut out = Out::new();
    let mut succ = Vec::with_capacity(64);
    let mut ranges = Vec::with_capacity(q.len());
    for p in q {
        ranges.push(s.prefix_range(p, &mut succ));
    }

    // ── 正确性：Oracle、去重、Tombstone 不早停、静态流 == Base-only ──
    let mut oracle_ok = 0usize;
    let mut oracle_bad: Vec<String> = Vec::new();
    let mut dedup_ok = true;
    let mut static_eq_base_when_no_tomb = true;
    let mut no_early_stop = true;
    let mut cover = Stats::default();
    let mut prov_dual = 0u64;
    let mut adv_depth: serde_json::Map<String, Value> = serde_json::Map::new();
    for (qi, p) in q.iter().enumerate() {
        let (lo, hi) = ranges[qi];
        let mut st = Stats::default();
        static_stream(s, &b.ov, lo, hi, n, &mut out.st, &mut st);
        user_stream(&b.ov, p, n, idx, &mut succ, &mut out.us, &mut st);
        let (ost, ous, visible_total) = oracle(s, oc, &b.truth, p, n);
        let got_us: Vec<(Vec<u8>, Vec<u8>, u32)> = out
            .us
            .iter()
            .map(|&i| {
                let r = &b.ov.recs[i as usize];
                (r.code.to_vec(), r.text.to_vec(), r.weight)
            })
            .collect();
        if out.st == ost && got_us == ous {
            oracle_ok += 1;
        } else if oracle_bad.len() < 5 {
            oracle_bad.push(String::from_utf8_lossy(p).into_owned());
        }
        let mut ids: HashSet<Ident> = HashSet::new();
        for &(lex, prov) in &out.st {
            dedup_ok &= ids.insert((s.code(lex as usize).to_vec(), s.text(lex as usize).to_vec()));
            prov_dual += prov as u64;
        }
        for (c, t, _) in &got_us {
            dedup_ok &= ids.insert((c.clone(), t.clone()));
        }
        no_early_stop &= out.st.len() == n.min(visible_total);
        if st.tomb_skips == 0 {
            let mut sb = Stats::default();
            base_only(s, lo, hi, n, &mut out.base, &mut sb);
            static_eq_base_when_no_tomb &= out.st.iter().map(|x| x.0).eq(out.base.iter().copied());
        }
        let name = String::from_utf8_lossy(p).into_owned();
        if sc.adv_tomb.contains(&name.as_str()) {
            adv_depth.insert(
                name,
                json!({ "static_depth": st.max_depth, "tomb_skips": st.tomb_skips, "emitted": out.st.len() }),
            );
        }
        cover.wm_calls += st.wm_calls;
        cover.vis_probes += st.vis_probes;
        cover.raw_static += st.raw_static;
        cover.tomb_skips += st.tomb_skips;
        cover.payload += st.payload;
        cover.user_scanned += st.user_scanned;
        cover.user_wm_calls += st.user_wm_calls;
        cover.user_yield_skips += st.user_yield_skips;
        cover.max_depth = cover.max_depth.max(st.max_depth);
    }
    let adv_ok = adv_depth
        .values()
        .all(|v| v["static_depth"].as_u64().unwrap() > n as u64);

    // 查询类标签（同一 Trace 上可多类并存）：short / long / no_match / high_dup / tomb_heavy
    #[derive(Clone, Copy)]
    struct QTag {
        short: bool,
        long: bool,
        no_match: bool,
        high_dup: bool,
        tomb_heavy: bool,
    }
    let mut tags = Vec::with_capacity(q.len());
    for (qi, p) in q.iter().enumerate() {
        let (lo, hi) = ranges[qi];
        let mut st = Stats::default();
        static_stream(s, &b.ov, lo, hi, n, &mut out.st, &mut st);
        user_stream(&b.ov, p, n, idx, &mut succ, &mut out.us, &mut st);
        let (ulo, uhi) = b.ov.prefix_range(p, &mut succ);
        let dups = out.st.iter().filter(|x| x.1).count();
        tags.push(QTag {
            short: p.len() <= 2,
            long: p.len() >= 3,
            no_match: lo == hi && ulo == uhi,
            high_dup: dups * 2 >= n.min(out.st.len().max(1)),
            tomb_heavy: st.tomb_skips * 2 >= n as u64 || st.tomb_skips >= 5,
        });
    }

    // ── 计时规范（RFC §7.1）──
    // 同一 Trace；Base 与 Base+User 交错；分别报告分位数差 ΔQ 与配对差 Q(Δi)。
    let iters = q.len() * args.rounds;
    let mut base_all = Vec::with_capacity(iters);
    let mut user_all = Vec::with_capacity(iters);
    let mut pair_all = Vec::with_capacity(iters);
    let mut class_base: [Vec<f64>; 5] = [
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
    ];
    let mut class_user: [Vec<f64>; 5] = [
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
    ];
    let mut class_pair: [Vec<f64>; 5] = [
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
        Vec::with_capacity(iters),
    ];
    let mut t_static_s = Vec::with_capacity(iters);
    let mut t_user_s = Vec::with_capacity(iters);
    let mut t_static_l = Vec::with_capacity(iters);
    let mut t_user_l = Vec::with_capacity(iters);
    let mut sink = 0u64;
    let mut st = Stats::default();
    for (qi, p) in q.iter().enumerate() {
        let (lo, hi) = ranges[qi];
        sink ^= base_only(s, lo, hi, n, &mut out.base, &mut st);
        sink ^= static_stream(s, &b.ov, lo, hi, n, &mut out.st, &mut st);
        user_stream(&b.ov, p, n, idx, &mut succ, &mut out.us, &mut st);
    }
    let mut order: Vec<usize> = (0..q.len()).collect();
    let mut orng = XorShift(args.seed ^ 0xA5A5_5A5A);
    for i in (1..order.len()).rev() {
        order.swap(i, orng.below(i + 1));
    }
    let a0 = ALLOCS.load(Ordering::Relaxed);
    let f0 = thread_faults();
    for round in 0..args.rounds {
        // 偶数轮 Base→User，奇数轮 User→Base，抵消温度/缓存偏置；同一查询的两次测量成对。
        let base_first = round % 2 == 0;
        for &qi in &order {
            let p = &q[qi];
            let (lo, hi) = ranges[qi];
            let tag = tags[qi];
            let run_base = |sink: &mut u64, out: &mut Out, st: &mut Stats| {
                let t = Instant::now();
                *sink ^= base_only(s, lo, hi, n, &mut out.base, st);
                t.elapsed().as_nanos() as f64
            };
            let run_user = |sink: &mut u64, out: &mut Out, st: &mut Stats, succ: &mut Vec<u8>| {
                let t = Instant::now();
                *sink ^= static_stream(s, &b.ov, lo, hi, n, &mut out.st, st);
                user_stream(&b.ov, p, n, idx, succ, &mut out.us, st);
                t.elapsed().as_nanos() as f64
            };
            let (tb, tu) = if base_first {
                let tb = run_base(&mut sink, &mut out, &mut st);
                let tu = run_user(&mut sink, &mut out, &mut st, &mut succ);
                (tb, tu)
            } else {
                let tu = run_user(&mut sink, &mut out, &mut st, &mut succ);
                let tb = run_base(&mut sink, &mut out, &mut st);
                (tb, tu)
            };
            let d = tu - tb;
            base_all.push(tb);
            user_all.push(tu);
            pair_all.push(d);
            for (on, i) in [
                (tag.short, 0usize),
                (tag.long, 1),
                (tag.no_match, 2),
                (tag.high_dup, 3),
                (tag.tomb_heavy, 4),
            ] {
                if on {
                    class_base[i].push(tb);
                    class_user[i].push(tu);
                    class_pair[i].push(d);
                }
            }
            // 分解：短/长前缀上静态流与用户流各自耗时（诊断，不进门禁）
            let t = Instant::now();
            sink ^= static_stream(s, &b.ov, lo, hi, n, &mut out.st, &mut st);
            let ts = t.elapsed().as_nanos() as f64;
            let t = Instant::now();
            user_stream(&b.ov, p, n, idx, &mut succ, &mut out.us, &mut st);
            let tus = t.elapsed().as_nanos() as f64;
            if tag.short {
                t_static_s.push(ts);
                t_user_s.push(tus);
            } else if tag.long {
                t_static_l.push(ts);
                t_user_l.push(tus);
            }
        }
    }
    let f1 = thread_faults();
    let allocs = ALLOCS.load(Ordering::Relaxed) - a0;
    std::hint::black_box(sink);

    let class_names = [
        "short_1_2",
        "long_3plus",
        "no_match",
        "high_duplicate",
        "tombstone_heavy",
    ];
    let class_counts: Vec<usize> = (0..5)
        .map(|i| {
            tags.iter()
                .filter(|t| match i {
                    0 => t.short,
                    1 => t.long,
                    2 => t.no_match,
                    3 => t.high_dup,
                    _ => t.tomb_heavy,
                })
                .count()
        })
        .collect();

    let sb = summary_us(&mut base_all);
    let sm = summary_us(&mut user_all);
    let sp = summary_us(&mut pair_all);
    let mut by_class = serde_json::Map::new();
    let mut gate_classes = serde_json::Map::new();
    // G5/G6 正式判定只看 short / long；其余类只诊断。
    let mut p95_ratio_max = f64::NEG_INFINITY;
    let mut p95_dq_max = f64::NEG_INFINITY;
    let mut p99_dq_max = f64::NEG_INFINITY;
    for (i, name) in class_names.iter().enumerate() {
        let mut cb = class_base[i].clone();
        let mut cu = class_user[i].clone();
        let mut cp = class_pair[i].clone();
        let qb = summary_us(&mut cb);
        let qu = summary_us(&mut cu);
        let qp = summary_us(&mut cp);
        let dq95 = if qb.is_null() || qu.is_null() {
            0.0
        } else {
            round2(qu["p95"].as_f64().unwrap() - qb["p95"].as_f64().unwrap())
        };
        let dq99 = if qb.is_null() || qu.is_null() {
            0.0
        } else {
            round2(qu["p99"].as_f64().unwrap() - qb["p99"].as_f64().unwrap())
        };
        let ratio95 = if qb.is_null() || qu.is_null() || qb["p95"].as_f64().unwrap() == 0.0 {
            0.0
        } else {
            round2(dq95 / qb["p95"].as_f64().unwrap())
        };
        let entry = json!({
            "query_count": class_counts[i],
            "samples": cu.len(),
            "base_only": qb,
            "base_user": qu,
            "quantile_delta_us": { "p95": dq95, "p99": dq99, "note": "ΔQ = Q(base+user) − Q(base); formal G6" },
            "paired_delta_us": qp,
            "relative_p95": ratio95,
        });
        by_class.insert((*name).into(), entry);
        if matches!(*name, "short_1_2" | "long_3plus") && class_counts[i] > 0 {
            p95_ratio_max = p95_ratio_max.max(ratio95);
            p95_dq_max = p95_dq_max.max(dq95);
            p99_dq_max = p99_dq_max.max(dq99);
            gate_classes.insert(
                (*name).into(),
                json!({ "ΔQ95_us": dq95, "ΔQ99_us": dq99, "relative_p95": ratio95,
                         "Q95_Δi_us": qp["p95"], "Q99_Δi_us": qp["p99"] }),
            );
        }
    }
    let all_dq95 = round2(sm["p95"].as_f64().unwrap() - sb["p95"].as_f64().unwrap());
    let all_dq99 = round2(sm["p99"].as_f64().unwrap() - sb["p99"].as_f64().unwrap());
    let all_ratio95 = round2(all_dq95 / sb["p95"].as_f64().unwrap());

    let samples = (iters * 2) as f64; // base + user per query
    let per_q = |v: u64| round2(v as f64 / q.len() as f64);

    let g2 = oracle_ok == q.len();
    let g3 = dedup_ok;
    let g4 = no_early_stop && adv_ok;
    // 对抗场景只判正确性；基准/压力点才判 G5/G6。
    let latency_gated = !matches!(sc.name.as_str(), "adv-c1" | "adv-b");
    let g5 = !latency_gated || p95_ratio_max <= 0.25;
    let g6 = !latency_gated || (p95_dq_max <= 5.0 && p99_dq_max <= 10.0);
    let (mp95, mp99) = (sm["p95"].as_f64().unwrap(), sm["p99"].as_f64().unwrap());
    let g7 = mp95 <= 500.0 && mp99 <= 1000.0;
    let g8 = allocs == 0;
    let hard = g2 && g3 && g4 && g7 && (!latency_gated || (g5 && g6));

    let label = format!("{}-{}", sc.name, idx.tag());
    println!(
        "[{label}] queries={} oracle={}/{} dedup={} no_early_stop={} static==base={} allocs={} \
         thread_faults maj/min={}/{}",
        q.len(),
        oracle_ok,
        q.len(),
        g3,
        g4,
        static_eq_base_when_no_tomb,
        allocs,
        f1.0 - f0.0,
        f1.1 - f0.1
    );
    println!(
        "  all base {} user {}  ΔQ95/99={all_dq95}/{all_dq99}  Q(Δi) {}",
        sb, sm, sp
    );
    for name in class_names {
        let e = &by_class[name];
        if e["query_count"].as_u64().unwrap() == 0 {
            continue;
        }
        println!(
            "  {name}: n={} base_p95={} user_p95={} ΔQ95={} ΔQ99={} Q95(Δi)={} Q99(Δi)={} rel={}",
            e["query_count"],
            e["base_only"]["p95"],
            e["base_user"]["p95"],
            e["quantile_delta_us"]["p95"],
            e["quantile_delta_us"]["p99"],
            e["paired_delta_us"]["p95"],
            e["paired_delta_us"]["p99"],
            e["relative_p95"]
        );
    }
    println!(
        "  G5 max_rel_p95={p95_ratio_max:.2} G6 max_ΔQ95={p95_dq_max} max_ΔQ99={p99_dq_max} gated={latency_gated}"
    );
    if !adv_depth.is_empty() {
        println!(
            "  adversarial C1 depth {}",
            Value::Object(adv_depth.clone())
        );
    }
    if !oracle_bad.is_empty() {
        println!("  oracle mismatch on {oracle_bad:?}");
    }

    let report = json!({
        "label": label,
        "scenario": {
            "static_n": s.n,
            "static_source": "real wanxiang-14 (Phase-1 fixture)",
            "user_n": sc.user_n,
            "user_source": "synthetic: hot static pairs (new words) + hot static records (dups), seed fixed",
            "dup_ratio": sc.dup_ratio,
            "engine_tomb_ratio": sc.tomb_ratio,
            "forget_ratio": sc.forget_ratio,
            "top_n": n,
            "streams": "static + user (independent ordered outputs; no cross-source comparator)",
            "user_index": match idx {
                UserIndex::Scan => "linear range scan",
                UserIndex::Wm => "user WM over (weight DESC, idx)",
                UserIndex::Hybrid => "Combined (adopted): 1-2 letters write-time Top-K table; 3+: linear range scan",
            },
            "user_index_adopted": idx == UserIndex::Hybrid,
            "adversarial_tomb_prefixes": sc.adv_tomb,
            "adversarial_dup_prefixes": sc.adv_dup,
            "prefix_range": "precomputed outside timing for both modes (identical work; V-A measured CODE_DICT)",
            "timing_protocol": "same Trace; Base and Base+User interleaved per query; alternate order each round; report ΔQ and Q(Δi)",
            "seed": args.seed,
        },
        "write_path": b.write,
        "rss_delta_bytes": rss1.saturating_sub(rss0),
        "queries": q.len(),
        "query_class_counts": {
            "short_1_2": class_counts[0], "long_3plus": class_counts[1],
            "no_match": class_counts[2], "high_duplicate": class_counts[3],
            "tombstone_heavy": class_counts[4],
        },
        "correctness": {
            "oracle_match": format!("{oracle_ok}/{}", q.len()),
            "oracle_mismatch_examples": oracle_bad,
            "dedup_unique": g3,
            "no_early_stop": no_early_stop,
            "static_stream_equals_base_when_no_tombstone_hit": static_eq_base_when_no_tomb,
            "static_outputs_with_dual_provenance": prov_dual,
            "adversarial_c1": Value::Object(adv_depth),
        },
        "latency_us": {
            "all": {
                "base_only": sb, "base_user": sm,
                "quantile_delta_us": { "p95": all_dq95, "p99": all_dq99 },
                "paired_delta_us": sp,
                "relative_p95": all_ratio95,
            },
            "by_class": Value::Object(by_class),
            "decomposition": {
                "short_1_2": {
                    "static_stream_with_visibility": summary_us(&mut t_static_s),
                    "user_stream": summary_us(&mut t_user_s),
                },
                "long_3plus": {
                    "static_stream_with_visibility": summary_us(&mut t_static_l),
                    "user_stream": summary_us(&mut t_user_l),
                },
            },
        },
        "gates_latency_classes": Value::Object(gate_classes),
        "counters_per_query": {
            "wm_calls": per_q(cover.wm_calls),
            "vis_probes": per_q(cover.vis_probes),
            "raw_static_examined": per_q(cover.raw_static),
            "tomb_skips": per_q(cover.tomb_skips),
            "payload_decoded": per_q(cover.payload),
            "user_scanned": per_q(cover.user_scanned),
            "user_wm_calls": per_q(cover.user_wm_calls),
            "user_yield_skips": per_q(cover.user_yield_skips),
            "max_static_depth": cover.max_depth,
        },
        "allocations": { "total": allocs, "per_query": round2(allocs as f64 / samples) },
        "thread_faults_timed": { "major": f1.0 - f0.0, "minor": f1.1 - f0.1 },
        "gates": {
            "G2_oracle": g2, "G3_dedup": g3, "G4_no_early_stop": g4,
            "G5_relative_p95_le_25pct": g5, "G5_max_relative_p95": round2(p95_ratio_max.max(0.0)),
            "G6_abs_ΔQ95_le_5us_ΔQ99_le_10us": g6,
            "G6_max_ΔQ95_us": round2(p95_dq_max.max(0.0)),
            "G6_max_ΔQ99_us": round2(p99_dq_max.max(0.0)),
            "G6_note": "formal gate uses quantile delta ΔQ; paired Q(Δi) is diagnostic only",
            "latency_gated": latency_gated,
            "G7_within_va_budget": g7,
            "G7_base_user_p95_us": mp95, "G7_base_user_p99_us": mp99,
            "G8_zero_alloc": g8,
            "hard_pass": hard,
        },
    });
    (report, hard)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let s = match Static::open(&args.fixture) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let rank_by_lex = match read_u32s(&args.fixture.join("rank_by_lex.u32")) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let oc = OracleCodes {
        codes: (0..s.n).map(|i| s.code(i)).collect(),
        rank_by_lex,
    };
    // 预热：触碰 WM / RANK_TO_LEX / 记录与文本页（Warm 口径）。
    let mut touch = 0u64;
    for m in [
        &s.wm.buffer().0,
        &s.r2l,
        &s.code_off,
        &s.codes,
        &s.rows,
        &s.text,
    ] {
        touch ^= m.iter().step_by(4096).fold(0u64, |a, &b| a ^ b as u64);
    }
    std::hint::black_box(touch);

    let mut all_ok = true;
    let mut reports = Vec::new();
    for c in &args.configs {
        let sc = scenario(c);
        for name in &args.indexes {
            let idx = match name.as_str() {
                "scan" => UserIndex::Scan,
                "userwm" => UserIndex::Wm,
                _ => UserIndex::Hybrid,
            };
            let (r, ok) = run_scenario(&s, &oc, &sc, idx, &args);
            all_ok &= ok;
            reports.push(r);
        }
    }
    if let Some(dir) = &args.out {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!("mkdir {}: {e}", dir.display());
            return ExitCode::from(1);
        }
        for r in &reports {
            let path = dir.join(format!("{}.json", r["label"].as_str().unwrap()));
            let body = serde_json::to_string_pretty(r).unwrap() + "\n";
            if let Err(e) = fs::write(&path, body) {
                eprintln!("write {}: {e}", path.display());
                return ExitCode::from(1);
            }
        }
        let env = json!({
            "kernel": fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim(),
            "debug_assertions": cfg!(debug_assertions),
            "rounds": args.rounds,
        });
        let _ = fs::write(
            dir.join("env.json"),
            serde_json::to_string_pretty(&env).unwrap() + "\n",
        );
    }
    if all_ok {
        ExitCode::SUCCESS
    } else {
        eprintln!("HARD GATE FAILURE");
        ExitCode::from(4)
    }
}
