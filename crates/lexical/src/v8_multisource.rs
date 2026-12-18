//! M5：多源与增量（V-C）—— V-B 语义的可持久化 Overlay。
//!
//! 权威契约：[`docs/governance/rfc/v8-vb-order-contract.md`]；
//! 执行细则：[`docs/governance/rfc/v8-m5-multisource.md`]。
//! **禁止**改变 Static/User 独立流语义或把用户权重折进静态名次。

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fmt;

/// Visibility tags (V-B VisTable).
pub const TAG_DUP: u8 = 1;
pub const TAG_ENGINE_TOMB: u8 = 2;

pub const DELTA_MAGIC: &[u8; 8] = b"V8DELTA1";
pub const DELTA_VERSION: u32 = 1;

pub const ORDER_STATIC_FREQ_V1: u32 = 1;
pub const SCORE_DOMAIN_STATIC_FREQ_V1: u32 = 1;
pub const SCORE_DOMAIN_USER_WEIGHT_V1: u32 = 2;
pub const CMP_FREQ_Q_THEN_LEX_V1: u32 = 1;
pub const CMP_USER_WEIGHT_THEN_KEY_V1: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceType {
    BaseStatic,
    IndustryStatic,
    UserSupplement,
    LearningDelta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderContract {
    pub order_policy_id: u32,
    pub score_domain_id: u32,
    pub comparator_id: u32,
}

impl OrderContract {
    pub fn static_freq_v1() -> Self {
        Self {
            order_policy_id: ORDER_STATIC_FREQ_V1,
            score_domain_id: SCORE_DOMAIN_STATIC_FREQ_V1,
            comparator_id: CMP_FREQ_Q_THEN_LEX_V1,
        }
    }

    pub fn user_weight_v1() -> Self {
        Self {
            order_policy_id: ORDER_STATIC_FREQ_V1, // policy id namespace shared; domain differs
            score_domain_id: SCORE_DOMAIN_USER_WEIGHT_V1,
            comparator_id: CMP_USER_WEIGHT_THEN_KEY_V1,
        }
    }

    pub fn same_domain(&self, other: &Self) -> bool {
        self.order_policy_id == other.order_policy_id
            && self.score_domain_id == other.score_domain_id
            && self.comparator_id == other.comparator_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDescriptor {
    pub source_id: u32,
    pub source_type: SourceType,
    pub snapshot_generation: u64,
    pub order: OrderContract,
    /// Explicit allow-list for K-way; default empty = independent stream.
    pub comparable_with: Vec<SourceType>,
}

impl StreamDescriptor {
    pub fn allows_merge_with(&self, other: &Self) -> bool {
        self.order.same_domain(&other.order)
            && self.comparable_with.contains(&other.source_type)
            && other.comparable_with.contains(&self.source_type)
    }
}

/// Static order key: frequency_q DESC, lex_ordinal ASC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticOrderKey {
    pub frequency_q: u32,
    pub lex_ordinal: u32,
}

impl StaticOrderKey {
    pub fn cmp_rank(&self, other: &Self) -> Ordering {
        other
            .frequency_q
            .cmp(&self.frequency_q)
            .then_with(|| self.lex_ordinal.cmp(&other.lex_ordinal))
    }
}

/// User order key: weight DESC, surface_code ASC, text ASC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserOrderKey {
    pub weight: u32,
    pub surface_code: String,
    pub text: String,
}

impl UserOrderKey {
    pub fn cmp_rank(&self, other: &Self) -> Ordering {
        other
            .weight
            .cmp(&self.weight)
            .then_with(|| self.surface_code.cmp(&other.surface_code))
            .then_with(|| self.text.cmp(&other.text))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderKey {
    Static(StaticOrderKey),
    User(UserOrderKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRef {
    pub source_id: u32,
    pub order_key: OrderKey,
    /// Static: lex_ordinal. User: local index into overlay records.
    pub handle: u32,
    /// When static twin exists and is visible (dup provenance).
    pub dual_provenance: bool,
}

pub trait OrderedLexStream {
    fn peek(&self) -> Option<&CandidateRef>;
    fn next_item(&mut self) -> Option<CandidateRef>;
}

/// Simple materialised ordered stream (peek/next).
#[derive(Debug, Clone)]
pub struct VecLexStream {
    items: Vec<CandidateRef>,
    idx: usize,
}

impl VecLexStream {
    pub fn new(items: Vec<CandidateRef>) -> Self {
        Self { items, idx: 0 }
    }

    pub fn len(&self) -> usize {
        self.items.len().saturating_sub(self.idx)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl OrderedLexStream for VecLexStream {
    fn peek(&self) -> Option<&CandidateRef> {
        self.items.get(self.idx)
    }

    fn next_item(&mut self) -> Option<CandidateRef> {
        if self.idx >= self.items.len() {
            return None;
        }
        let c = self.items[self.idx].clone();
        self.idx += 1;
        Some(c)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeError {
    DomainMismatch { a: SourceType, b: SourceType },
    Empty,
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MergeError::DomainMismatch { a, b } => {
                write!(f, "cannot K-way merge {a:?} with {b:?}")
            }
            MergeError::Empty => write!(f, "no streams"),
        }
    }
}

impl std::error::Error for MergeError {}

#[derive(Eq)]
struct HeapEntry {
    key: StaticOrderKey,
    stream_i: usize,
    cand: CandidateRef,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.stream_i == other.stream_i
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is max-heap; invert StaticOrderKey.cmp_rank so "better" pops first.
        match self.key.cmp_rank(&other.key) {
            Ordering::Less => Ordering::Greater,
            Ordering::Greater => Ordering::Less,
            Ordering::Equal => other.stream_i.cmp(&self.stream_i),
        }
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// K-way merge for **same-domain static** streams only (design §5.4).
pub fn merge_same_domain(
    descs: &[StreamDescriptor],
    streams: &mut [VecLexStream],
    limit: usize,
) -> Result<Vec<CandidateRef>, MergeError> {
    if descs.is_empty() || streams.is_empty() {
        return Err(MergeError::Empty);
    }
    if descs.len() != streams.len() {
        return Err(MergeError::Empty);
    }
    for i in 0..descs.len() {
        for j in i + 1..descs.len() {
            if !descs[i].allows_merge_with(&descs[j]) {
                return Err(MergeError::DomainMismatch {
                    a: descs[i].source_type,
                    b: descs[j].source_type,
                });
            }
        }
    }

    let mut heap = BinaryHeap::new();
    for (i, s) in streams.iter_mut().enumerate() {
        if let Some(c) = s.next_item() {
            let OrderKey::Static(key) = c.order_key else {
                return Err(MergeError::DomainMismatch {
                    a: descs[i].source_type,
                    b: descs[i].source_type,
                });
            };
            heap.push(HeapEntry {
                key,
                stream_i: i,
                cand: CandidateRef {
                    order_key: OrderKey::Static(key),
                    ..c
                },
            });
        }
    }

    let mut out = Vec::with_capacity(limit.min(64));
    while out.len() < limit {
        let Some(top) = heap.pop() else { break };
        out.push(top.cand);
        let i = top.stream_i;
        if let Some(c) = streams[i].next_item() {
            let OrderKey::Static(key) = c.order_key else {
                return Err(MergeError::DomainMismatch {
                    a: descs[i].source_type,
                    b: descs[i].source_type,
                });
            };
            heap.push(HeapEntry {
                key,
                stream_i: i,
                cand: CandidateRef {
                    order_key: OrderKey::Static(key),
                    ..c
                },
            });
        }
    }
    Ok(out)
}

// ── Visibility Index ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityIndex {
    snapshot_generation: u64,
    map: HashMap<u32, u8>,
}

impl VisibilityIndex {
    pub fn new(snapshot_generation: u64) -> Self {
        Self {
            snapshot_generation,
            map: HashMap::new(),
        }
    }

    pub fn snapshot_generation(&self) -> u64 {
        self.snapshot_generation
    }

    pub fn get(&self, lex: u32) -> u8 {
        self.map.get(&lex).copied().unwrap_or(0)
    }

    pub fn update(&mut self, lex: u32, f: impl FnOnce(u8) -> u8) {
        let e = self.map.entry(lex).or_insert(0);
        *e = f(*e);
        if *e == 0 {
            self.map.remove(&lex);
        }
    }

    pub fn bind_snapshot(&self, generation: u64) -> Result<(), OverlayError> {
        if self.snapshot_generation != generation {
            return Err(OverlayError::StaleVisibility {
                index: self.snapshot_generation,
                snapshot: generation,
            });
        }
        Ok(())
    }

    /// Drop and recreate empty index for a new snapshot generation.
    pub fn rebuild_for(generation: u64) -> Self {
        Self::new(generation)
    }
}

// ── Overlay records / Delta ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    pub surface_code: String,
    pub text: String,
    pub weight: u32,
    /// Resolved at write time; `None` if no static twin.
    pub static_lex: Option<u32>,
    /// Yield to static when twin visible (not engine-tombstoned).
    pub yields: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentOverlay {
    pub snapshot_generation: u64,
    pub overlay_generation: u64,
    pub users: Vec<UserRecord>,
    pub visibility: VisibilityIndex,
    /// Engine tombstones by identity (code, text) for Oracle / rebuild.
    pub engine_tombs: HashSet<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayError {
    StaleVisibility { index: u64, snapshot: u64 },
    BadMagic,
    BadVersion(u32),
    Truncated,
    DomainMismatch,
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OverlayError::StaleVisibility { index, snapshot } => {
                write!(f, "visibility gen {index} != snapshot {snapshot}")
            }
            OverlayError::BadMagic => write!(f, "bad V8DELTA magic"),
            OverlayError::BadVersion(v) => write!(f, "unsupported delta version {v}"),
            OverlayError::Truncated => write!(f, "truncated delta blob"),
            OverlayError::DomainMismatch => write!(f, "order domain mismatch"),
        }
    }
}

impl std::error::Error for OverlayError {}

/// Resolve static identity → lex_ordinal at write time (I1).
pub type IdentityResolver<'a> = dyn Fn(&str, &str) -> Option<u32> + 'a;

impl PersistentOverlay {
    pub fn new(snapshot_generation: u64) -> Self {
        Self {
            snapshot_generation,
            overlay_generation: 0,
            users: Vec::new(),
            visibility: VisibilityIndex::new(snapshot_generation),
            engine_tombs: HashSet::new(),
        }
    }

    pub fn ensure_snapshot(&self, snapshot_generation: u64) -> Result<(), OverlayError> {
        self.visibility.bind_snapshot(snapshot_generation)?;
        if self.snapshot_generation != snapshot_generation {
            return Err(OverlayError::StaleVisibility {
                index: self.snapshot_generation,
                snapshot: snapshot_generation,
            });
        }
        Ok(())
    }

    /// Upsert user record; resolve static twin via `resolve`.
    pub fn upsert_user(
        &mut self,
        surface_code: &str,
        text: &str,
        weight: u32,
        resolve: &IdentityResolver<'_>,
    ) {
        self.overlay_generation += 1;
        if let Some(existing) = self
            .users
            .iter_mut()
            .find(|u| u.surface_code == surface_code && u.text == text)
        {
            existing.weight = existing.weight.saturating_add(weight);
            return;
        }
        let static_lex = resolve(surface_code, text);
        let mut yields = false;
        if let Some(lex) = static_lex {
            if self.visibility.get(lex) & TAG_ENGINE_TOMB == 0 {
                self.visibility.update(lex, |t| t | TAG_DUP);
                yields = true;
            }
        }
        self.users.push(UserRecord {
            surface_code: surface_code.to_string(),
            text: text.to_string(),
            weight,
            static_lex,
            yields,
        });
    }

    /// C1: engine EXACT_IDENTITY tombstone — shields static row; may un-yield user twin.
    pub fn engine_tombstone(
        &mut self,
        surface_code: &str,
        text: &str,
        resolve: &IdentityResolver<'_>,
    ) -> bool {
        let Some(lex) = resolve(surface_code, text) else {
            return false;
        };
        self.overlay_generation += 1;
        self.engine_tombs
            .insert((surface_code.to_string(), text.to_string()));
        self.visibility.update(lex, |t| t | TAG_ENGINE_TOMB);
        if let Some(u) = self
            .users
            .iter_mut()
            .find(|u| u.surface_code == surface_code && u.text == text)
        {
            u.yields = false;
        }
        true
    }

    /// C2: `#@forget` — TEXT + USER_SOURCE_ONLY; never shields static.
    pub fn user_forget(&mut self, text: &str) -> usize {
        self.overlay_generation += 1;
        let before = self.users.len();
        let mut cleared = Vec::new();
        self.users.retain(|u| {
            let keep = u.text != text;
            if !keep {
                if let Some(lex) = u.static_lex {
                    cleared.push(lex);
                }
            }
            keep
        });
        for lex in cleared {
            self.visibility.update(lex, |t| t & !TAG_DUP);
        }
        before - self.users.len()
    }

    /// After Snapshot switch: rebuild visibility for a new generation using resolver.
    pub fn rebuild_visibility(
        &mut self,
        new_snapshot_generation: u64,
        resolve: &IdentityResolver<'_>,
    ) {
        let mut vis = VisibilityIndex::rebuild_for(new_snapshot_generation);
        let mut new_tombs = HashSet::new();
        for (code, text) in &self.engine_tombs {
            if let Some(lex) = resolve(code, text) {
                vis.update(lex, |t| t | TAG_ENGINE_TOMB);
                new_tombs.insert((code.clone(), text.clone()));
            }
        }
        for u in &mut self.users {
            u.static_lex = resolve(&u.surface_code, &u.text);
            u.yields = false;
            if let Some(lex) = u.static_lex {
                if vis.get(lex) & TAG_ENGINE_TOMB == 0 {
                    vis.update(lex, |t| t | TAG_DUP);
                    u.yields = true;
                }
            }
        }
        self.snapshot_generation = new_snapshot_generation;
        self.visibility = vis;
        self.engine_tombs = new_tombs;
        self.overlay_generation += 1;
    }

    /// Absorb state into a fresh overlay generation (residual empty conceptually).
    pub fn compact(&self) -> Self {
        let mut out = self.clone();
        out.overlay_generation = self.overlay_generation + 1;
        // Drop zero-tag entries already handled by VisibilityIndex::update.
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(DELTA_MAGIC);
        out.extend_from_slice(&DELTA_VERSION.to_le_bytes());
        out.extend_from_slice(&self.snapshot_generation.to_le_bytes());
        out.extend_from_slice(&self.overlay_generation.to_le_bytes());
        out.extend_from_slice(&(self.engine_tombs.len() as u32).to_le_bytes());
        let mut tombs: Vec<_> = self.engine_tombs.iter().collect();
        tombs.sort();
        for (c, t) in tombs {
            write_str(&mut out, c);
            write_str(&mut out, t);
        }
        out.extend_from_slice(&(self.users.len() as u32).to_le_bytes());
        for u in &self.users {
            write_str(&mut out, &u.surface_code);
            write_str(&mut out, &u.text);
            out.extend_from_slice(&u.weight.to_le_bytes());
            let lex = u.static_lex.unwrap_or(u32::MAX);
            out.extend_from_slice(&lex.to_le_bytes());
            out.push(u.yields as u8);
        }
        // Visibility tags (lex, tag) for non-zero entries
        let mut vis: Vec<(u32, u8)> = self.visibility.map.iter().map(|(&k, &v)| (k, v)).collect();
        vis.sort_by_key(|e| e.0);
        out.extend_from_slice(&(vis.len() as u32).to_le_bytes());
        for (lex, tag) in vis {
            out.extend_from_slice(&lex.to_le_bytes());
            out.push(tag);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, OverlayError> {
        if bytes.len() < 8 + 4 + 8 + 8 {
            return Err(OverlayError::Truncated);
        }
        if &bytes[0..8] != DELTA_MAGIC {
            return Err(OverlayError::BadMagic);
        }
        let mut i = 8;
        let ver = read_u32(bytes, &mut i)?;
        if ver != DELTA_VERSION {
            return Err(OverlayError::BadVersion(ver));
        }
        let snapshot_generation = read_u64(bytes, &mut i)?;
        let overlay_generation = read_u64(bytes, &mut i)?;
        let n_tomb = read_u32(bytes, &mut i)? as usize;
        let mut engine_tombs = HashSet::new();
        for _ in 0..n_tomb {
            let c = read_str(bytes, &mut i)?;
            let t = read_str(bytes, &mut i)?;
            engine_tombs.insert((c, t));
        }
        let n_user = read_u32(bytes, &mut i)? as usize;
        let mut users = Vec::with_capacity(n_user);
        for _ in 0..n_user {
            let surface_code = read_str(bytes, &mut i)?;
            let text = read_str(bytes, &mut i)?;
            let weight = read_u32(bytes, &mut i)?;
            let lex = read_u32(bytes, &mut i)?;
            if i >= bytes.len() {
                return Err(OverlayError::Truncated);
            }
            let yields = bytes[i] != 0;
            i += 1;
            users.push(UserRecord {
                surface_code,
                text,
                weight,
                static_lex: if lex == u32::MAX { None } else { Some(lex) },
                yields,
            });
        }
        let n_vis = read_u32(bytes, &mut i)? as usize;
        let mut visibility = VisibilityIndex::new(snapshot_generation);
        for _ in 0..n_vis {
            let lex = read_u32(bytes, &mut i)?;
            if i >= bytes.len() {
                return Err(OverlayError::Truncated);
            }
            let tag = bytes[i];
            i += 1;
            if tag != 0 {
                visibility.map.insert(lex, tag);
            }
        }
        Ok(Self {
            snapshot_generation,
            overlay_generation,
            users,
            visibility,
            engine_tombs,
        })
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u16).to_le_bytes());
    out.extend_from_slice(b);
}

fn read_u32(b: &[u8], i: &mut usize) -> Result<u32, OverlayError> {
    if *i + 4 > b.len() {
        return Err(OverlayError::Truncated);
    }
    let v = u32::from_le_bytes(b[*i..*i + 4].try_into().unwrap());
    *i += 4;
    Ok(v)
}

fn read_u64(b: &[u8], i: &mut usize) -> Result<u64, OverlayError> {
    if *i + 8 > b.len() {
        return Err(OverlayError::Truncated);
    }
    let v = u64::from_le_bytes(b[*i..*i + 8].try_into().unwrap());
    *i += 8;
    Ok(v)
}

fn read_str(b: &[u8], i: &mut usize) -> Result<String, OverlayError> {
    if *i + 2 > b.len() {
        return Err(OverlayError::Truncated);
    }
    let n = u16::from_le_bytes(b[*i..*i + 2].try_into().unwrap()) as usize;
    *i += 2;
    if *i + n > b.len() {
        return Err(OverlayError::Truncated);
    }
    let s = String::from_utf8_lossy(&b[*i..*i + n]).into_owned();
    *i += n;
    Ok(s)
}

// ── Dual-stream emission ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticHit {
    pub lex_ordinal: u32,
    pub dual_provenance: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserHit {
    pub surface_code: String,
    pub text: String,
    pub weight: u32,
}

/// Emit static Top-N over pre-sorted `(frequency_rank_or_key, lex)` with visibility.
/// `ordered` must already be frequency-desc (or rank-asc) for the query range.
/// Engine tombstones are skipped without early-stop.
pub fn emit_static_stream(
    overlay: &PersistentOverlay,
    snapshot_generation: u64,
    ordered_lex: &[(StaticOrderKey, u32)],
    n: usize,
) -> Result<Vec<StaticHit>, OverlayError> {
    overlay.ensure_snapshot(snapshot_generation)?;
    let mut out = Vec::with_capacity(n.min(ordered_lex.len()));
    for &(_key, lex) in ordered_lex {
        if out.len() >= n {
            break;
        }
        let tag = overlay.visibility.get(lex);
        if tag & TAG_ENGINE_TOMB != 0 {
            continue;
        }
        out.push(StaticHit {
            lex_ordinal: lex,
            dual_provenance: tag & TAG_DUP != 0,
        });
    }
    Ok(out)
}

/// Emit user Top-N by UserOrderKey; yielded (dup) records skipped.
pub fn emit_user_stream(overlay: &PersistentOverlay, prefix: &str, n: usize) -> Vec<UserHit> {
    let mut cands: Vec<&UserRecord> = overlay
        .users
        .iter()
        .filter(|u| u.surface_code.starts_with(prefix) && !u.yields)
        .collect();
    cands.sort_by(|a, b| {
        UserOrderKey {
            weight: a.weight,
            surface_code: a.surface_code.clone(),
            text: a.text.clone(),
        }
        .cmp_rank(&UserOrderKey {
            weight: b.weight,
            surface_code: b.surface_code.clone(),
            text: b.text.clone(),
        })
    });
    cands
        .into_iter()
        .take(n)
        .map(|u| UserHit {
            surface_code: u.surface_code.clone(),
            text: u.text.clone(),
            weight: u.weight,
        })
        .collect()
}

/// Independent Oracle for dual streams (does not use VisibilityIndex).
pub fn oracle_dual(
    static_rows: &[(String, String, StaticOrderKey)], // code, text, key
    users: &HashMap<(String, String), u32>,
    tombs: &HashSet<(String, String)>,
    prefix: &str,
    n: usize,
) -> (Vec<StaticHit>, Vec<UserHit>) {
    let mut vis_static: Vec<(StaticOrderKey, u32, bool)> = Vec::new();
    let mut vis_ident: HashSet<(String, String)> = HashSet::new();
    for (i, (code, text, key)) in static_rows.iter().enumerate() {
        if !code.starts_with(prefix) {
            continue;
        }
        let id = (code.clone(), text.clone());
        if tombs.contains(&id) {
            continue;
        }
        let dual = users.contains_key(&id);
        vis_static.push((*key, i as u32, dual));
        vis_ident.insert(id);
    }
    vis_static.sort_by(|a, b| a.0.cmp_rank(&b.0));
    let st: Vec<StaticHit> = vis_static
        .into_iter()
        .take(n)
        .map(|(_, lex, dual)| StaticHit {
            lex_ordinal: lex,
            dual_provenance: dual,
        })
        .collect();
    let mut us: Vec<UserHit> = users
        .iter()
        .filter(|((c, t), _)| c.starts_with(prefix) && !vis_ident.contains(&(c.clone(), t.clone())))
        .map(|((c, t), &w)| UserHit {
            surface_code: c.clone(),
            text: t.clone(),
            weight: w,
        })
        .collect();
    us.sort_by(|a, b| {
        UserOrderKey {
            weight: a.weight,
            surface_code: a.surface_code.clone(),
            text: a.text.clone(),
        }
        .cmp_rank(&UserOrderKey {
            weight: b.weight,
            surface_code: b.surface_code.clone(),
            text: b.text.clone(),
        })
    });
    us.truncate(n);
    (st, us)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn static_rows() -> Vec<(String, String, StaticOrderKey)> {
        // lex 0..4 by frequency_q descending ranks 0..4
        vec![
            (
                "zai".into(),
                "在".into(),
                StaticOrderKey {
                    frequency_q: 100,
                    lex_ordinal: 0,
                },
            ),
            (
                "zai".into(),
                "再".into(),
                StaticOrderKey {
                    frequency_q: 90,
                    lex_ordinal: 1,
                },
            ),
            (
                "za".into(),
                "杂".into(),
                StaticOrderKey {
                    frequency_q: 80,
                    lex_ordinal: 2,
                },
            ),
            (
                "zhong".into(),
                "中".into(),
                StaticOrderKey {
                    frequency_q: 70,
                    lex_ordinal: 3,
                },
            ),
            (
                "wo".into(),
                "我".into(),
                StaticOrderKey {
                    frequency_q: 60,
                    lex_ordinal: 4,
                },
            ),
        ]
    }

    fn resolver_from(
        rows: &[(String, String, StaticOrderKey)],
    ) -> impl Fn(&str, &str) -> Option<u32> + '_ {
        move |code, text| {
            rows.iter()
                .position(|(c, t, _)| c == code && t == text)
                .map(|i| i as u32)
        }
    }

    fn ordered_for_prefix(
        rows: &[(String, String, StaticOrderKey)],
        prefix: &str,
    ) -> Vec<(StaticOrderKey, u32)> {
        let mut v: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, (c, _, _))| c.starts_with(prefix))
            .map(|(i, (_, _, k))| (*k, i as u32))
            .collect();
        v.sort_by(|a, b| a.0.cmp_rank(&b.0));
        v
    }

    #[test]
    fn op_a_user_add_static_unchanged() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        ov.upsert_user("zai", "自定义", 50, &resolve);

        let ordered = ordered_for_prefix(&rows, "za");
        let base: Vec<_> = ordered.iter().map(|&(_, lex)| lex).collect();
        let st = emit_static_stream(&ov, 1, &ordered, 10).unwrap();
        assert_eq!(st.iter().map(|h| h.lex_ordinal).collect::<Vec<_>>(), base);
        let us = emit_user_stream(&ov, "za", 10);
        assert_eq!(us.len(), 1);
        assert_eq!(us[0].text, "自定义");
    }

    #[test]
    fn op_b_dup_yields_to_static_with_provenance() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        ov.upsert_user("zai", "在", 999, &resolve); // dup of lex 0

        let ordered = ordered_for_prefix(&rows, "zai");
        let st = emit_static_stream(&ov, 1, &ordered, 10).unwrap();
        assert!(st[0].dual_provenance);
        assert_eq!(st[0].lex_ordinal, 0);
        let us = emit_user_stream(&ov, "zai", 10);
        assert!(us.is_empty(), "dup must not appear on user stream");

        // Static frequency/rank unchanged vs base
        let base = ordered_for_prefix(&rows, "zai");
        assert_eq!(
            st.iter().map(|h| h.lex_ordinal).collect::<Vec<_>>(),
            base.iter().map(|e| e.1).collect::<Vec<_>>()
        );
    }

    #[test]
    fn op_c1_engine_tombstone_no_early_stop() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        assert!(ov.engine_tombstone("zai", "在", &resolve));

        let ordered = ordered_for_prefix(&rows, "za");
        let st = emit_static_stream(&ov, 1, &ordered, 2).unwrap();
        // lex 0 tombstoned → next are 1 then 2
        assert_eq!(
            st.iter().map(|h| h.lex_ordinal).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn op_c2_forget_only_user_static_same() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        ov.upsert_user("zai", "在", 10, &resolve);
        ov.upsert_user("wo", "我的词", 20, &resolve);
        assert_eq!(ov.user_forget("在"), 1);

        let ordered = ordered_for_prefix(&rows, "za");
        let st = emit_static_stream(&ov, 1, &ordered, 10).unwrap();
        assert!(!st[0].dual_provenance);
        assert_eq!(st[0].lex_ordinal, 0); // static 在 still visible
        let us = emit_user_stream(&ov, "", 10);
        assert_eq!(us.len(), 1);
        assert_eq!(us[0].text, "我的词");
    }

    #[test]
    fn oracle_matches_emit_for_mixed_ops() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        ov.upsert_user("zai", "在", 5, &resolve);
        ov.upsert_user("za", "用户杂", 40, &resolve);
        ov.engine_tombstone("zai", "再", &resolve);

        let users: HashMap<_, _> = ov
            .users
            .iter()
            .map(|u| ((u.surface_code.clone(), u.text.clone()), u.weight))
            .collect();
        let (ost, ous) = oracle_dual(&rows, &users, &ov.engine_tombs, "za", 10);
        let ordered = ordered_for_prefix(&rows, "za");
        let st = emit_static_stream(&ov, 1, &ordered, 10).unwrap();
        let us = emit_user_stream(&ov, "za", 10);
        assert_eq!(st, ost);
        assert_eq!(us, ous);
    }

    #[test]
    fn snapshot_switch_requires_rebuild() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(1);
        ov.upsert_user("zai", "在", 1, &resolve);
        let ordered = ordered_for_prefix(&rows, "zai");
        assert!(matches!(
            emit_static_stream(&ov, 2, &ordered, 5),
            Err(OverlayError::StaleVisibility { .. })
        ));
        ov.rebuild_visibility(2, &resolve);
        assert!(emit_static_stream(&ov, 2, &ordered, 5).is_ok());
    }

    #[test]
    fn kway_same_domain_merge_and_reject_static_user() {
        let base_desc = StreamDescriptor {
            source_id: 1,
            source_type: SourceType::BaseStatic,
            snapshot_generation: 1,
            order: OrderContract::static_freq_v1(),
            comparable_with: vec![SourceType::IndustryStatic],
        };
        let ind_desc = StreamDescriptor {
            source_id: 2,
            source_type: SourceType::IndustryStatic,
            snapshot_generation: 1,
            order: OrderContract::static_freq_v1(),
            comparable_with: vec![SourceType::BaseStatic],
        };
        let user_desc = StreamDescriptor {
            source_id: 3,
            source_type: SourceType::UserSupplement,
            snapshot_generation: 1,
            order: OrderContract::user_weight_v1(),
            comparable_with: vec![],
        };

        let s1 = VecLexStream::new(vec![
            CandidateRef {
                source_id: 1,
                order_key: OrderKey::Static(StaticOrderKey {
                    frequency_q: 100,
                    lex_ordinal: 0,
                }),
                handle: 0,
                dual_provenance: false,
            },
            CandidateRef {
                source_id: 1,
                order_key: OrderKey::Static(StaticOrderKey {
                    frequency_q: 50,
                    lex_ordinal: 1,
                }),
                handle: 1,
                dual_provenance: false,
            },
        ]);
        let s2 = VecLexStream::new(vec![CandidateRef {
            source_id: 2,
            order_key: OrderKey::Static(StaticOrderKey {
                frequency_q: 80,
                lex_ordinal: 10,
            }),
            handle: 10,
            dual_provenance: false,
        }]);
        let merged = merge_same_domain(&[base_desc.clone(), ind_desc], &mut [s1, s2], 10).unwrap();
        assert_eq!(
            merged
                .iter()
                .map(|c| match c.order_key {
                    OrderKey::Static(k) => k.frequency_q,
                    _ => 0,
                })
                .collect::<Vec<_>>(),
            vec![100, 80, 50]
        );

        let s1 = VecLexStream::new(vec![CandidateRef {
            source_id: 1,
            order_key: OrderKey::Static(StaticOrderKey {
                frequency_q: 1,
                lex_ordinal: 0,
            }),
            handle: 0,
            dual_provenance: false,
        }]);
        let su = VecLexStream::new(vec![CandidateRef {
            source_id: 3,
            order_key: OrderKey::User(UserOrderKey {
                weight: 9,
                surface_code: "a".into(),
                text: "b".into(),
            }),
            handle: 0,
            dual_provenance: false,
        }]);
        assert!(matches!(
            merge_same_domain(&[base_desc, user_desc], &mut [s1, su], 5),
            Err(MergeError::DomainMismatch { .. })
        ));
    }

    #[test]
    fn encode_decode_roundtrip_and_compact() {
        let rows = static_rows();
        let resolve = resolver_from(&rows);
        let mut ov = PersistentOverlay::new(7);
        ov.upsert_user("zai", "在", 3, &resolve);
        ov.engine_tombstone("wo", "我", &resolve);
        let bytes = ov.encode();
        let back = PersistentOverlay::decode(&bytes).unwrap();
        assert_eq!(back.snapshot_generation, 7);
        assert_eq!(back.users.len(), 1);
        assert!(back.engine_tombs.contains(&("wo".into(), "我".into())));
        assert_eq!(back.visibility.get(0) & TAG_DUP, TAG_DUP);
        let c = back.compact();
        assert!(c.overlay_generation > back.overlay_generation);
    }
}
