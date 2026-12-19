mod parser;
mod table;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use auri_lexical::v8_segment_build::{build_segment, BuildOptions, LexEntry};
use auri_protocol::identity::canonicalize_surface_code;
use auri_protocol::CodeSpace;
use auri_static_store::aurilex::release;
use clap::{Parser, ValueEnum};
use kernel::foundation::canonical_pinyin::UnitTone;
use rayon::prelude::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use parser::{parse_file, set_disabled, NormalizationCounts};

#[derive(Parser, Debug)]
#[command(name = "auritype-convert", version = "0.6.0")]
struct Args {
    #[arg(short, long, num_args = 1..)]
    input: Vec<PathBuf>,

    #[arg(long)]
    input_dir: Option<PathBuf>,

    /// 排除的输入文件，逗号分隔。接受三种写法（任一命中即排除）：
    /// ① 文件名全等（`abbrev.dict.yaml`）；② **文件主干**（`abbrev`，忽略扩展名）；
    /// ③ 含 `*` 的子串匹配（`t9_*`）。目录扫描按"主干或文件名"比较，故
    /// `--exclude abbrev` 等价于 `--exclude abbrev.dict.yaml`
    /// （曾因只做文件名全等，导致整档简拼表被误纳入核心产物）。
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<String>,

    /// 只纳入这些文件主干（逗号分隔；`--exclude` 仍生效）；与 `--exclude` 同口径：
    /// 接受文件名或文件主干。
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,

    /// AURILEX 发布根（`manifest.json` + `segments/`）；以 `.alx` 结尾时只写裸段文件。
    #[arg(short, long, default_value = "auritype-convert-output")]
    output: PathBuf,

    /// 词库码空间：pinyin（默认）、wubi86、wubi98。
    #[arg(long, default_value = "pinyin")]
    code_space: String,

    /// 码表常用字表（98 的 GB18030-27533.txt；UTF-8/UTF-16 均可）。
    #[arg(long)]
    common_charset: Option<PathBuf>,

    /// 98 频率回退源（86 单字表，提供共有字字频）。
    #[arg(long)]
    freq_source: Option<PathBuf>,

    #[arg(short, long)]
    format: Option<InputFormat>,

    /// 词频归一化策略（仅此两档）：
    /// - `log`（默认）：`5000·ln(1+raw) + 词长奖励 + 多源奖励`，并按整表峰值自适应缩放
    ///   （k = 65535 / 峰值）⇒ **严格单调、不饱和**；
    /// - `linear`：`raw.min(65535)`（诊断用）。
    ///
    /// 历史档（`log-legacy` 饱和映射、`log-fit` 别名）随 v6 产物一并移除——
    /// 字节规范 §7 规定 `log` 为唯一映射。
    #[arg(long, default_value = "log", value_parser = ["log", "linear"])]
    freq_scale: String,

    /// 段代次（默认 1）。写入 `segments/base-<N>.alx`，并覆盖 `manifest.json`。
    #[arg(long)]
    generation: Option<u64>,

    #[arg(long)]
    report_json: Option<PathBuf>,

    /// 并行线程数 (默认: CPU 核数)
    #[arg(long)]
    parallel: Option<usize>,

    /// 禁用 OpenCC 繁→简转换 (默认开启，需 opencc feature)
    #[arg(long)]
    no_opencc: bool,

    #[arg(short, long)]
    verbose: bool,
}

#[derive(Debug, Clone, ValueEnum)]
enum InputFormat {
    Tsv,
    Csv,
    Simple,
    Json,
    Rime,
}

impl InputFormat {
    fn from_extension(path: &std::path::Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "tsv" | "txt" => Some(Self::Tsv),
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "yaml" | "yml" => Some(Self::Rime),
            _ => None,
        }
    }
}

// ── Freq scaling (§3.5, §3.11) ──

/// u16 词频值域上限（页格式 freq 列为 u16，见 v6-page-oriented-dictionary §3.2.1）。
const FREQ_MAX: u32 = 65535;

/// 对数映射斜率。**勿改**：`λ_freq = 0.6`（`ScoreWeights::default`）按此尺度标定；
/// 需要压缩值域时改的是 `log_fit_factor` 的自适应系数 k，而不是这里的斜率
/// （k 是对全表的统一缩放，`ln(k·f)` 只差常数项，排序与分数差不变）。
const LOG_SLOPE: f64 = 5000.0;

/// 词长奖励：多字词每多一字 +1000，封顶 +3000。
fn len_bonus(char_count: usize) -> u32 {
    ((char_count.saturating_sub(1)) as u32 * 1000).min(3000)
}

/// 多源命中奖励：每多一个来源 +1500，封顶 +3000。
fn source_bonus(nsources: usize) -> u32 {
    ((nsources.saturating_sub(1)) as u32 * 1500).min(3000)
}

/// **未封顶**的对数词频（u32 空间），`log` / `log-fit` 的共同语义源。
///
/// `raw == 0` 时对数项与词长奖励都不计（沿用历史行为），只保留多源奖励
/// ——产物中那些恰为 1500/3000 的值即来自此路径。
fn pre_cap_log(raw: u32, char_count: usize, nsources: usize) -> u32 {
    let base = if raw == 0 {
        0
    } else {
        ((raw as f64 + 1.0).ln() * LOG_SLOPE) as u32 + len_bonus(char_count)
    };
    base + source_bonus(nsources)
}

/// `log-fit` 的自适应缩放系数：整表峰值 ≤ 65535 时为 1.0（退化为历史 `log`）。
fn log_fit_factor(pre_cap_max: u32) -> f64 {
    if pre_cap_max <= FREQ_MAX {
        1.0
    } else {
        FREQ_MAX as f64 / pre_cap_max as f64
    }
}

/// 把未封顶值按 k 缩放并落到 u16 值域；`k >= 1.0` 即历史饱和语义。
fn apply_freq_scale(pre: u32, k: f64) -> u16 {
    if k >= 1.0 {
        return pre.min(FREQ_MAX) as u16;
    }
    ((pre as f64 * k).round() as u32).min(FREQ_MAX) as u16
}

fn scale_freq_linear(raw: u32) -> u16 {
    raw.min(FREQ_MAX) as u16
}

// ── File filtering ──

fn should_exclude(filename: &str, exclude_list: &[String]) -> bool {
    // 文件主干（去扩展名）：`abbrev.dict.yaml` → `abbrev`
    let stem = filename.split('.').next().unwrap_or(filename);
    exclude_list.iter().any(|pat| {
        if pat.contains('*') {
            // 子串通配：`t9_*` → 含 `t9_`
            let needle = pat.replace('*', "");
            filename.contains(&needle) || stem.contains(&needle)
        } else {
            // 文件名全等 **或** 主干全等（`--exclude abbrev` 必须能排除 `abbrev.dict.yaml`）
            filename == pat || stem == pat
        }
    })
}

/// `--only` 白名单：文件名全等 **或** 文件主干全等（与 `--exclude` 同口径）。
/// 空列表 = 不限（默认）。
fn should_include(filename: &str, only: &[String]) -> bool {
    if only.is_empty() {
        return true;
    }
    let stem = filename.split('.').next().unwrap_or(filename);
    only.iter().any(|pat| filename == pat || stem == pat)
}

fn file_stem(path: &PathBuf) -> String {
    let mut name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    // Strip all extensions (handles .dict.yaml → "corrections")
    while let Some(pos) = name.rfind('.') {
        name.truncate(pos);
    }
    name
}

// ── Polyphone filter (§3.10) ──

fn should_accept_new_reading(
    raw_freq: u32,
    flags: u8,
    authoritative_max_freq: u32,
    is_authoritative_source: bool,
) -> bool {
    if flags > 0 {
        return true;
    }
    if is_authoritative_source {
        return true;
    }
    !(authoritative_max_freq > 30000 && raw_freq == 0)
}

// ── Report structures (§4.3 nested format) ──

#[derive(Debug, Clone, Serialize, Default)]
struct BuildInfo {
    version: String,
    generation: u64,
    source_files: usize,
    files_excluded: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
struct ParsingStats {
    raw_entries: usize,
    parse_errors: usize,
    parse_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
struct DedupStats {
    before_dedup: usize,
    after_dedup: usize,
    duplicates_removed: usize,
    dedup_rate_pct: f64,
    dedup_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
struct FrequencyStats {
    freq_gt_0: usize,
    freq_eq_0: usize,
    freq_gt_0_pct: f64,
    freq_scale: String,
    /// `log-fit` 自适应缩放系数（1.0 = 整表峰值在 u16 内，未触发压缩）。
    freq_scale_k: f64,
    /// 缩放前峰值（u32 空间）；> 65535 即旧 `log` 档会发生饱和。
    freq_pre_cap_max: u32,
    freq_max_raw: u32,
    freq_max_u16: u16,
    /// 最终落到 65535 的词条数（0 = 无饱和）。
    freq_at_cap: usize,
    freq_overflow_count: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
struct OutputStats {
    entries: usize,
    segment_mb: f64,
    index_mb: f64,
    generation: u64,
    segment_uuid: String,
}

#[derive(Debug, Clone, Serialize)]
struct FlagEntry {
    label: String,
    priority: u8,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct CrossValidatedEntry {
    text: String,
    pinyin: String,
    sources: usize,
    mask: String,
}

#[derive(Debug, Clone, Serialize)]
struct LineageStats {
    unique_to_single_source: usize,
    multi_source_shared: usize,
    top_cross_validated: Vec<CrossValidatedEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
struct OrphanSource {
    file: String,
    unique_entries: usize,
}

#[derive(Debug, Clone, Serialize)]
struct DuplicateSourcePair {
    pair: String,
    overlaps: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
struct PolyphoneFilterStats {
    bad_readings_rejected: usize,
}

/// 读音构建健康指标（声调覆盖率 / 异读 / 可表示性切分）。
#[derive(Debug, Default, Serialize, Clone)]
struct ReadingStats {
    /// 码元级声调覆盖率（%）：`tone != 0` 的码元占比。
    tone_coverage_pct: f64,
    tone_units_known: usize,
    tone_units_total: usize,
    /// 携带异读扩展的行数（`(code,text)` 唯一 ⇒ 等于多读音组数）。
    alt_rows: usize,
    /// 备选读音总条数。
    alt_readings_total: usize,
    /// 因超长（> 15 B）被按 15 B 切分的码元数（规范 §7 可表示性）。
    split_units: usize,
    /// 码规范化后为空或码元长度和 ≠ 码长而跳过的行。
    skipped_rows: usize,
}

#[derive(Debug, Default, Serialize, Clone)]
struct BuildStats {
    build_info: BuildInfo,
    parsing: ParsingStats,
    dedup: DedupStats,
    frequency: FrequencyStats,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    top_duplicate_sources: Vec<DuplicateSourcePair>,
    flags_dict: HashMap<u8, FlagEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lineage_stats: Option<LineageStats>,
    text_normalization: NormalizationCounts,
    polyphone_filter: PolyphoneFilterStats,
    readings: ReadingStats,
    output: OutputStats,
}

// ── Main pipeline ──

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let code_space = CodeSpace::from_str(&args.code_space)
        .ok_or_else(|| anyhow::anyhow!("unknown --code-space: {}", args.code_space))?;
    if code_space != CodeSpace::Pinyin {
        return run_table(&args, code_space);
    }
    let t0 = Instant::now();

    if let Some(n) = args.parallel {
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build_global()?;
    }

    let flag_priorities: HashMap<String, u8> = HashMap::new();
    let authoritative_sources: HashSet<String> = ["jichu".to_string(), "base".to_string()].into();
    info!("Flags priority map: {:?}", flag_priorities);
    info!("Authoritative sources: {:?}", authoritative_sources);

    // OpenCC 繁→简转换控制
    if args.no_opencc {
        set_disabled(true);
        info!("OpenCC t2s conversion: DISABLED");
    } else {
        info!("OpenCC t2s conversion: enabled");
    }

    // ── Phase 1: Collect files & split by category ──
    let mut all_files: Vec<PathBuf> = args.input.clone();
    if let Some(ref dir) = args.input_dir {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let fname = path.file_name().unwrap().to_string_lossy().to_string();
            if should_exclude(&fname, &args.exclude) {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "yaml" | "yml" | "txt" | "dict") {
                all_files.push(path);
            }
        }
    }
    // `--only` 白名单（对 `--input` 与 `--input-dir` 两种来源同时生效）
    if !args.only.is_empty() {
        let before = all_files.len();
        all_files.retain(|p| {
            let fname = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            should_include(&fname, &args.only)
        });
        info!(
            "Files: --only 命中 {}/{} 个（{}）",
            all_files.len(),
            before,
            args.only.join(",")
        );
    }
    if all_files.is_empty() {
        anyhow::bail!("No input files found");
    }

    let format = args.format.clone().unwrap_or_else(|| {
        all_files
            .first()
            .and_then(|p| InputFormat::from_extension(p))
            .unwrap_or(InputFormat::Rime)
    });

    let mut primary_files = Vec::new();

    for f in &all_files {
        primary_files.push(f.clone());
    }

    info!("Files: primary={}", primary_files.len());

    let output_dir = args.output.clone();

    // ── Build primary dict ──
    let primary_stats = build_dict(
        &primary_files,
        &format,
        &args,
        true,
        &flag_priorities,
        &authoritative_sources,
        "primary",
        &output_dir,
    )?;

    let total_ms = t0.elapsed().as_millis() as u64;
    info!("✅ All done! Total: {}ms", total_ms);

    // ── Report ──
    if let Some(ref rp) = args.report_json {
        fs::write(rp, serde_json::to_string_pretty(&primary_stats)?)?;
        info!("Report: {:?}", rp);
    }

    Ok(())
}

// ── Table (Wubi) build path ──

fn table_input_files(args: &Args) -> Result<Vec<PathBuf>> {
    let mut files = args.input.clone();
    if let Some(ref dir) = args.input_dir {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let fname = path.file_name().unwrap_or_default().to_string_lossy();
            if should_exclude(&fname, &args.exclude) {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "yaml" | "yml" | "txt" | "dict") {
                files.push(path);
            }
        }
    }
    files.retain(|p| {
        let fname = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        !should_exclude(&fname, &args.exclude)
    });
    if files.is_empty() {
        anyhow::bail!("No table input files found");
    }
    Ok(files)
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("hash {}", path.display()))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn run_table(args: &Args, code_space: CodeSpace) -> Result<()> {
    let t0 = Instant::now();
    let files = table_input_files(args)?;
    let mut rows = Vec::new();
    for path in &files {
        let mut parsed = table::parse_table_file(path)
            .with_context(|| format!("parse table source {}", path.display()))?;
        info!("table source {}: {} rows", path.display(), parsed.len());
        rows.append(&mut parsed);
    }

    let common_path = args.common_charset.clone().or_else(|| {
        (code_space == CodeSpace::Wubi98)
            .then(|| PathBuf::from("../auritype-corpus/wubi/charset/GB18030-27533.txt"))
    });
    let common = match common_path {
        Some(ref path) => {
            let set = table::parse_common_charset(path)
                .with_context(|| format!("read common charset {}", path.display()))?;
            info!("common charset {}: {} chars", path.display(), set.len());
            set
        }
        None => HashSet::new(),
    };

    let freq_path = if code_space == CodeSpace::Wubi98 {
        Some(
            args.freq_source
                .clone()
                .unwrap_or_else(|| PathBuf::from("../auritype-corpus/wubi/wubi86.chars.dict.yaml")),
        )
    } else {
        None
    };
    let freq86 = match freq_path {
        Some(ref path) if path.is_file() => {
            let freq = table::read_char_freq(path)
                .with_context(|| format!("read frequency source {}", path.display()))?;
            info!("frequency source {}: {} chars", path.display(), freq.len());
            freq
        }
        Some(ref path) => {
            warn!(
                "frequency source {} missing; 98 falls back to source order",
                path.display()
            );
            HashMap::new()
        }
        None => HashMap::new(),
    };

    let built = table::build_table(code_space, rows, &common, &freq86);
    if built.entries.is_empty() {
        anyhow::bail!("no usable table entries for {}", code_space.as_str());
    }

    let generation = match args.generation {
        Some(g) => g,
        None if is_segment_path(&args.output) => 1,
        None => 1,
    };
    let (normalization_id, codec_uuid) = auri_static_store::aurilex::identity_for(code_space);
    let segment = build_segment(
        built.entries,
        &BuildOptions {
            generation,
            normalization_id,
            codec_uuid,
            ..BuildOptions::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("AURILEX build: {e}"))?;
    let segment_uuid: String = segment
        .header
        .segment_uuid
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    write_output(&args.output, &segment.image, generation)?;

    let segment_mb = segment.image.len() as f64 / 1_048_576.0;
    let report = serde_json::json!({
        "code_space": code_space.as_str(),
        "generation": generation,
        "input_files": files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "input_sha256": files.iter().map(|p| sha256_file(p)).collect::<Result<Vec<_>>>()?,
        "common_charset": common_path.as_ref().map(|p| p.display().to_string()),
        "common_charset_sha256": common_path.as_ref().map(|p| sha256_file(p)).transpose()?,
        "freq_source": freq_path.as_ref().map(|p| p.display().to_string()),
        "freq_source_sha256": freq_path.as_ref().map(|p| sha256_file(p)).transpose()?,
        "rows": built.stats.raw_rows,
        "dropped_code": built.stats.dropped_code,
        "dropped_pua": built.stats.dropped_pua,
        "dropped_radical": built.stats.dropped_radical,
        "dropped_duplicate": built.stats.dropped_duplicate,
        "entries": built.stats.entries,
        "common_entries": built.stats.common_entries,
        "rare_entries": built.stats.rare_entries,
        "segment_mb": segment_mb,
        "segment_uuid": segment_uuid,
        "license": {
            "wubi86": "GPL-3.0-only",
            "wubi98": "UNLICENSE",
            "charset": "UNLICENSE"
        },
        "elapsed_ms": t0.elapsed().as_millis() as u64
    });
    if let Some(ref rp) = args.report_json {
        fs::write(rp, serde_json::to_string_pretty(&report)?)?;
        info!("Report: {:?}", rp);
    }
    info!(
        "table {}: entries={} common={} rare={} segment={:.1}MB → {}",
        code_space.as_str(),
        built.stats.entries,
        built.stats.common_entries,
        built.stats.rare_entries,
        segment_mb,
        args.output.display()
    );
    Ok(())
}

// ── Core build function ──

/// 解析期记录（分桶 / 去重前）。
#[derive(Debug, Clone)]
struct RawRec {
    pinyin: String,
    text: String,
    raw_freq: u32,
    flags: u8,
    file_idx: usize,
    /// 音节级调值（文件级规则已应用）；不变量 `Σ len == pinyin.len()`。
    units: Vec<UnitTone>,
}

/// 去重合并后的记录（Phase 4 输入）。
#[derive(Debug, Clone, Default)]
struct DedupRec {
    raw_freq: u32,
    flags: u8,
    nsources: usize,
    lineage: u64,
    /// 主读音（权重最大者的完整调序列）。
    units: Vec<UnitTone>,
    /// 备选读音（完整调序列，去重、不含主读音）。
    alts: Vec<Vec<u8>>,
}

/// 码元序列 → 调序列（`None` 已由文件级规则消除，兜底按 0=unknown）。
fn tone_seq(units: &[UnitTone]) -> Vec<u8> {
    units.iter().map(|u| u.tone.unwrap_or(0)).collect()
}

/// 备选读音入列：与主读音同形丢弃、重复丢弃、长度不符丢弃（规范 §5.3）。
fn push_alt(alts: &mut Vec<Vec<u8>>, tones: &[u8], primary_tones: &[u8]) {
    if tones == primary_tones || tones.len() != primary_tones.len() {
        return;
    }
    if !alts.iter().any(|a| a.as_slice() == tones) {
        alts.push(tones.to_vec());
    }
}

impl DedupRec {
    /// §5.3 归并：**权重最大者为主读音**，其余不同调序列并入 `alt`。
    fn merge_units(&mut self, units: &[UnitTone], raw_freq: u32) {
        let incoming = tone_seq(units);
        if self.units.is_empty() {
            self.units = units.to_vec();
            return;
        }
        if raw_freq > self.raw_freq {
            let incumbent = tone_seq(&self.units);
            self.units = units.to_vec();
            let primary = tone_seq(&self.units);
            push_alt(&mut self.alts, &incumbent, &primary);
        } else {
            let primary = tone_seq(&self.units);
            push_alt(&mut self.alts, &incoming, &primary);
        }
    }
}

/// 码元长度 > 15（规范 §7 可表示性）：按 15 B 切分，续段 `tone = 0`；返回切分段数。
fn split_long_units(units: &[UnitTone], split_counter: &mut usize) -> Vec<(u8, u8)> {
    const MAX: usize = 15;
    let mut out = Vec::with_capacity(units.len());
    for u in units {
        let len = u.len as usize;
        let tone = u.tone.unwrap_or(0);
        if len <= MAX {
            out.push((len as u8, tone));
        } else {
            *split_counter += 1;
            let mut remaining = len;
            let mut first = true;
            while remaining > 0 {
                let take = remaining.min(MAX);
                out.push((take as u8, if first { tone } else { 0 }));
                first = false;
                remaining -= take;
            }
        }
    }
    out
}

fn build_dict(
    files: &[PathBuf],
    format: &InputFormat,
    args: &Args,
    use_lineage: bool,
    flag_priorities: &HashMap<String, u8>,
    authoritative_sources: &HashSet<String>,
    _label: &str,
    output_dir: &Path,
) -> Result<BuildStats> {
    if files.is_empty() {
        return Ok(BuildStats::default());
    }

    info!("Building '{}' dict from {} files", _label, files.len());

    // ── Phase 2: Parallel parse + flag priority + file_idx (§3.7, §3.6, §3.12) ──
    let t_parse = Instant::now();

    // Pre-compute file-level flag priorities
    let file_flags: Vec<u8> = files
        .iter()
        .map(|f| {
            let stem = file_stem(f);
            flag_priorities.get(&stem).copied().unwrap_or(0)
        })
        .collect();

    let file_is_authoritative: Vec<bool> = files
        .iter()
        .map(|f| authoritative_sources.contains(&file_stem(f)))
        .collect();

    let results: Vec<_> = files
        .par_iter()
        .enumerate()
        .map(|(file_idx, path)| {
            match parse_file(path, format, 1000) {
                Ok(output) => {
                    let base_flag = file_flags[file_idx];
                    let parsed: Vec<RawRec> = output
                        .records
                        .into_iter()
                        .map(|r| {
                            // §3.6: apply file-level flag priority (max with annotation flag)
                            let flags = r.flags.max(base_flag);
                            RawRec {
                                pinyin: r.pinyin,
                                text: r.text,
                                raw_freq: r.frequency,
                                flags,
                                file_idx,
                                units: r.units,
                            }
                        })
                        .collect();
                    info!(
                        "  Parsed {}: {} records (file_flag={})",
                        path.file_name().unwrap().to_string_lossy(),
                        parsed.len(),
                        base_flag
                    );
                    Ok((parsed, output.norm_counts))
                }
                Err(e) => {
                    tracing::warn!("  Parse error {:?}: {}", path, e);
                    Err(())
                }
            }
        })
        .collect();

    let mut all_records: Vec<RawRec> = Vec::new();
    let mut errors = 0usize;
    let mut freq_max_raw = 0u32;
    let mut norm_counts = NormalizationCounts::default();

    for (_file_idx, result) in results.into_iter().enumerate() {
        match result {
            Ok((records, nc)) => {
                norm_counts += nc;
                for r in &records {
                    freq_max_raw = freq_max_raw.max(r.raw_freq);
                }
                all_records.extend(records);
            }
            Err(()) => errors += 1,
        }
    }
    let parse_ms = t_parse.elapsed().as_millis() as u64;
    let raw_count = all_records.len();
    info!(
        "Total parsed: {} records ({} errors, {}ms)",
        raw_count, errors, parse_ms
    );

    if all_records.is_empty() {
        return Ok(BuildStats::default());
    }

    // ── Phase 3: Parallel double-byte prefix bucketed dedup (§3.7) ──
    let t_dedup = Instant::now();

    let mut prefix_buckets: HashMap<[u8; 2], Vec<RawRec>> = HashMap::new();
    for rec in &all_records {
        let prefix: [u8; 2] = {
            let b = rec.pinyin.as_bytes();
            [
                b.first().copied().unwrap_or(0),
                b.get(1).copied().unwrap_or(0),
            ]
        };
        prefix_buckets.entry(prefix).or_default().push(rec.clone());
    }

    let bucket_count = prefix_buckets.len();
    info!("  Dedup: {} double-byte buckets", bucket_count);

    // Build text→max_freq authority map from authoritative sources
    let mut text_authority: HashMap<String, u32> = HashMap::new();
    for rec in all_records.iter().take(raw_count.min(2_000_000)) {
        if file_is_authoritative
            .get(rec.file_idx)
            .copied()
            .unwrap_or(false)
        {
            let e = text_authority.entry(rec.text.clone()).or_insert(0);
            *e = (*e).max(rec.raw_freq);
        }
    }

    // Dedup each bucket in parallel
    let file_is_auth_ref = &file_is_authoritative;
    let dedup_results: Vec<Vec<((String, String), DedupRec)>> = prefix_buckets
        .into_par_iter()
        .map(|(_prefix, mut bucket)| {
            bucket.sort_by(|a, b| a.pinyin.cmp(&b.pinyin).then_with(|| a.text.cmp(&b.text)));

            let mut local: Vec<((String, String), DedupRec)> = Vec::new();
            let mut i = 0;
            while i < bucket.len() {
                let head = &bucket[i];
                let key = (head.pinyin.clone(), head.text.clone());
                let auth_max = text_authority.get(&head.text).copied().unwrap_or(0);
                let is_auth = file_is_auth_ref
                    .get(head.file_idx)
                    .copied()
                    .unwrap_or(false);

                if !should_accept_new_reading(head.raw_freq, head.flags, auth_max, is_auth) {
                    i += 1;
                    continue;
                }

                let mut rec = DedupRec {
                    raw_freq: head.raw_freq,
                    flags: head.flags,
                    nsources: 1usize,
                    // §3.12: file-level lineage
                    lineage: 1u64 << (head.file_idx.min(63)),
                    units: Vec::new(),
                    alts: Vec::new(),
                };
                rec.merge_units(&head.units, head.raw_freq);

                let mut j = i + 1;
                while j < bucket.len()
                    && bucket[j].pinyin == head.pinyin
                    && bucket[j].text == head.text
                {
                    let other = &bucket[j];
                    let is_auth_j = file_is_auth_ref
                        .get(other.file_idx)
                        .copied()
                        .unwrap_or(false);
                    if !should_accept_new_reading(other.raw_freq, other.flags, auth_max, is_auth_j)
                    {
                        j += 1;
                        continue;
                    }
                    rec.merge_units(&other.units, other.raw_freq);
                    rec.raw_freq = rec.raw_freq.max(other.raw_freq);
                    rec.flags = rec.flags.max(other.flags);
                    rec.nsources += 1;
                    rec.lineage |= 1u64 << (other.file_idx.min(63));
                    j += 1;
                }

                local.push((key, rec));
                i = j;
            }
            local
        })
        .collect();

    // Merge all dedup results
    let mut dedup: BTreeMap<(String, String), DedupRec> = BTreeMap::new();
    let polyphone_rejected = 0usize;
    // Per-file unique counts for top_orphan_sources
    let _per_file_unique: Vec<usize> = vec![0; files.len()];

    for bucket_result in dedup_results {
        for (key, incoming) in bucket_result {
            match dedup.entry(key) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(incoming);
                }
                std::collections::btree_map::Entry::Occupied(mut o) => {
                    let entry = o.get_mut();
                    // 调序列按 §5.3 归并（权重胜者为主读音）
                    entry.merge_units(&incoming.units, incoming.raw_freq);
                    entry.raw_freq = entry.raw_freq.max(incoming.raw_freq);
                    for alt in &incoming.alts {
                        let primary = tone_seq(&entry.units);
                        push_alt(&mut entry.alts, alt, &primary);
                    }
                    entry.flags = entry.flags.max(incoming.flags);
                    entry.nsources += incoming.nsources;
                    entry.lineage |= incoming.lineage;
                }
            }
        }
    }

    let dedup_ms = t_dedup.elapsed().as_millis() as u64;
    info!(
        "  Dedup complete: {} unique ({}ms, {} buckets)",
        dedup.len(),
        dedup_ms,
        bucket_count
    );

    // ── Phase 4: Build ──
    let mut freq_gt_0 = 0usize;
    let mut freq_eq_0 = 0usize;
    let mut max_scaled = 0u16;
    let mut at_cap = 0usize;
    let mut single_source = 0usize;
    let mut multi_source = 0usize;
    let mut overflow_count = 0usize;
    let mut flags_counts: HashMap<u8, usize> = HashMap::new();
    let mut cross_validated: Vec<(String, String, usize, u64)> = Vec::new();

    // 去饱和（默认 `log` / 别名 `log-fit`）：先扫整表求缩放前峰值，再定统一系数 k。
    // k 只做全表等比压缩 ⇒ ln(k·f) 与 ln(f) 相差常数项 ⇒ 排序与分数差不变
    // （λ_freq 无需重标定），仅消除 65535 触顶造成的并列。
    // 峰值在 u16 内时 k = 1.0 → 输出与 `log-legacy` 逐字节一致。
    let use_fit = args.freq_scale == "log";
    let pre_cap_max: u32 = if use_fit {
        dedup
            .iter()
            .map(|((_pinyin, text), rec)| {
                pre_cap_log(rec.raw_freq, text.chars().count(), rec.nsources)
            })
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    let fit_k = log_fit_factor(pre_cap_max);
    if use_fit {
        info!(
            "  freq-scale {}: pre_cap_max={} k={:.6} (k=1.0 表示峰值在 u16 内，零改动)",
            args.freq_scale, pre_cap_max, fit_k
        );
    }

    // 段构建输入：每行带码元表 + 备选读音（§2.4 / §2.5 / §5.3）
    let mut entries: Vec<LexEntry> = Vec::with_capacity(dedup.len());
    let mut skipped_rows = 0usize;
    let mut split_units = 0usize;
    let mut tone_units_total = 0usize;
    let mut tone_units_known = 0usize;
    let mut alt_rows = 0usize;
    let mut alt_readings_total = 0usize;
    for ((pinyin, text), rec) in dedup.iter() {
        if rec.raw_freq > 65535 {
            overflow_count += 1;
        }
        let char_count = text.chars().count();
        // 只有两档：`log`（默认，自适应非饱和）与 `linear`（诊断）。
        // 多源奖励已在 `pre_cap_log` 内计入，此处不再二次叠加。
        let scaled = if args.freq_scale == "linear" {
            scale_freq_linear(rec.raw_freq)
        } else {
            apply_freq_scale(pre_cap_log(rec.raw_freq, char_count, rec.nsources), fit_k)
        };
        if scaled == 0 {
            freq_eq_0 += 1;
        } else {
            freq_gt_0 += 1;
        }
        if scaled == FREQ_MAX as u16 {
            at_cap += 1;
        }
        max_scaled = max_scaled.max(scaled);
        if rec.nsources == 1 {
            single_source += 1;
        } else {
            multi_source += 1;
        }
        *flags_counts.entry(rec.flags).or_default() += 1;
        if rec.nsources >= 3 {
            cross_validated.push((text.clone(), pinyin.clone(), rec.nsources, rec.lineage));
        }

        // 声调覆盖率（码元级；tone = 0 视为 unknown，不计入已知）
        for u in &rec.units {
            tone_units_total += 1;
            if u.tone.unwrap_or(0) != 0 {
                tone_units_known += 1;
            }
        }
        if !rec.alts.is_empty() {
            alt_rows += 1;
            alt_readings_total += rec.alts.len();
        }

        let code = canonicalize_surface_code(pinyin);
        let units = split_long_units(&rec.units, &mut split_units);
        let unit_sum: usize = units.iter().map(|&(l, _)| l as usize).sum();
        if code.is_empty() || code.len() > u8::MAX as usize || unit_sum != code.len() {
            skipped_rows += 1;
            continue;
        }
        entries.push(LexEntry::new(code, text.clone(), scaled).with_readings(&units, &rec.alts));
    }
    if skipped_rows > 0 {
        warn!("skipped {skipped_rows} rows (empty/oversized code or unit lengths ≠ code length)");
    }

    let after_dedup = entries.len();
    let duplicates = raw_count
        .saturating_sub(dedup.len())
        .saturating_sub(polyphone_rejected);
    info!(
        "After dedup: {} unique (dups: {}, polyphone rejected: {})",
        after_dedup, duplicates, polyphone_rejected
    );

    // ── Sort + Build ──
    let t_build = Instant::now();

    // 构建报告（字节规范 §7）：声调覆盖率 / 异读 / 可表示性切分
    let tone_coverage_pct = if tone_units_total > 0 {
        100.0 * tone_units_known as f64 / tone_units_total as f64
    } else {
        0.0
    };
    info!(
        "readings: entries={} tone_coverage={:.2}% ({}/{}) alt_rows={} alt_readings={} split_units={}",
        after_dedup,
        tone_coverage_pct,
        tone_units_known,
        tone_units_total,
        alt_rows,
        alt_readings_total,
        split_units
    );
    // 语料健康度哨兵（2026-09-30 裁决：<95% 告警，**不阻断**）：
    // 典型误用是把"无调文件"当作带调文件纳入 —— 此时覆盖率骤降，日志应立刻可见；
    // 但小规模/合法的低覆盖语料不该被阻断构建。
    const TONE_COVERAGE_WARN_PCT: f64 = 95.0;
    if tone_coverage_pct < TONE_COVERAGE_WARN_PCT {
        warn!(
            "tone 覆盖率 {:.2}% 低于告警阈值 {:.0}%：请确认纳入的文件是否都应带调\
             （无调文件会使该文件的音节 tone=0/unknown；带调文件内未标记音节按轻声 5 处理）",
            tone_coverage_pct, TONE_COVERAGE_WARN_PCT
        );
    }

    let generation = match args.generation {
        Some(g) => g,
        None if is_segment_path(output_dir) => 1,
        None => 1,
    };
    let built = build_segment(
        entries,
        &BuildOptions {
            generation,
            ..BuildOptions::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("AURILEX build: {e}"))?;
    let segment_uuid: String = built
        .header
        .segment_uuid
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    write_output(output_dir, &built.image, generation)?;

    let segment_mb = built.image.len() as f64 / 1_048_576.0;
    let (_, sections) = auri_static_store::aurilex::validate_bytes(&built.image)
        .map_err(|e| anyhow::anyhow!("AURILEX validate: {e}"))?;
    let index_mb = auri_static_store::aurilex::inspect::size_report(&built.header, &sections)
        .index_size_bytes as f64
        / 1_048_576.0;
    info!(
        "AURILEX segment: entries={} generation={} size={:.2}MB index={:.2}MB build={}ms → {}",
        after_dedup,
        generation,
        segment_mb,
        index_mb,
        t_build.elapsed().as_millis(),
        output_dir.display()
    );

    info!(
        "Done! Entries: {} | Freq>0: {}({:.1}%) | segment:{:.1}MB",
        after_dedup,
        freq_gt_0,
        freq_gt_0 as f64 / after_dedup.max(1) as f64 * 100.0,
        segment_mb
    );

    // ── Build flags_dict from counts and priorities ──
    let mut flags_dict: HashMap<u8, FlagEntry> = HashMap::new();
    for (flag_id, count) in &flags_counts {
        let label = if *flag_id == 0 {
            "普通词".to_string()
        } else {
            flag_priorities
                .iter()
                .find(|(_, &pri)| pri == *flag_id)
                .map(|(name, _)| match name.as_str() {
                    "corrections" | "cuoyin" | "duoyin" => "纠错词",
                    "cn_en" => "中英混输",
                    "en" => "英文",
                    _ => name.as_str(),
                })
                .unwrap_or("标记词")
                .to_string()
        };
        flags_dict.insert(
            *flag_id,
            FlagEntry {
                label,
                priority: *flag_id,
                count: *count,
            },
        );
    }
    if !flags_dict.contains_key(&0) {
        flags_dict.insert(
            0,
            FlagEntry {
                label: "普通词".to_string(),
                priority: 0,
                count: 0,
            },
        );
    }

    // ── Build lineage stats ──
    cross_validated.sort_by(|a, b| b.2.cmp(&a.2));
    let top_cross: Vec<CrossValidatedEntry> = cross_validated
        .into_iter()
        .take(10)
        .map(|(text, pinyin, sources, mask)| CrossValidatedEntry {
            text,
            pinyin,
            sources,
            mask: format!("0x{:016X}", mask),
        })
        .collect();

    let lineage_stats = if use_lineage {
        Some(LineageStats {
            unique_to_single_source: single_source,
            multi_source_shared: multi_source,
            top_cross_validated: top_cross,
        })
    } else {
        None
    };

    // ── Build top_duplicate_sources from per-file overlap ──
    // Approximate by comparing file pairs from the per_file_unique data
    let dup_pairs: Vec<DuplicateSourcePair> = Vec::new();

    let freq_gt_0_pct = if after_dedup > 0 {
        freq_gt_0 as f64 / after_dedup as f64 * 100.0
    } else {
        0.0
    };

    let dedup_rate_pct = if raw_count > 0 {
        duplicates as f64 / raw_count as f64 * 100.0
    } else {
        0.0
    };

    Ok(BuildStats {
        build_info: BuildInfo {
            version: "aurilex-v8".to_string(),
            generation,
            source_files: files.len(),
            files_excluded: args.exclude.len(),
        },
        parsing: ParsingStats {
            raw_entries: raw_count,
            parse_errors: errors,
            parse_duration_ms: parse_ms,
        },
        dedup: DedupStats {
            before_dedup: raw_count,
            after_dedup,
            duplicates_removed: duplicates,
            dedup_rate_pct,
            dedup_duration_ms: dedup_ms,
        },
        frequency: FrequencyStats {
            freq_gt_0,
            freq_eq_0,
            freq_gt_0_pct,
            freq_scale: args.freq_scale.clone(),
            freq_scale_k: fit_k,
            freq_pre_cap_max: pre_cap_max,
            freq_max_raw,
            freq_max_u16: max_scaled,
            freq_at_cap: at_cap,
            freq_overflow_count: overflow_count,
        },
        top_duplicate_sources: dup_pairs,
        flags_dict,
        lineage_stats,
        text_normalization: norm_counts,
        polyphone_filter: PolyphoneFilterStats {
            bad_readings_rejected: polyphone_rejected,
        },
        readings: ReadingStats {
            tone_coverage_pct: if tone_units_total > 0 {
                100.0 * tone_units_known as f64 / tone_units_total as f64
            } else {
                0.0
            },
            tone_units_known,
            tone_units_total,
            alt_rows,
            alt_readings_total,
            split_units,
            skipped_rows,
        },
        output: OutputStats {
            entries: after_dedup,
            segment_mb,
            index_mb,
            generation,
            segment_uuid,
        },
    })
}

fn is_segment_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "alx")
}

/// Bare `.alx` → write the segment; otherwise publish it as `generation` under the release root.
fn write_output(output: &Path, image: &[u8], generation: u64) -> Result<()> {
    if is_segment_path(output) {
        if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let tmp = output.with_extension("alx.tmp");
        fs::write(&tmp, image)?;
        fs::File::open(&tmp)?.sync_all()?;
        fs::rename(&tmp, output)?;
        return Ok(());
    }
    fs::create_dir_all(output)?;
    let staging = output.join(format!(".staging-{generation}.alx"));
    fs::write(&staging, image)?;
    fs::File::open(&staging)?.sync_all()?;
    let published = release::publish(output, &staging, generation, BTreeMap::new());
    let _ = fs::remove_file(&staging);
    let m = published?;
    info!(
        "published generation {} → {}",
        m.generation,
        output.join(&m.segments[0].path).display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// `--exclude` MUST 同时接受文件名与**文件主干**（曾只做文件名全等 ⇒ 整档简拼表被误纳入）。
    #[test]
    fn exclude_accepts_stem_and_filename_and_glob() {
        let ex = |list: &[&str], name: &str| {
            should_exclude(
                name,
                &list.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        };
        // 主干写法（README/构建脚本使用的形态）
        assert!(ex(&["abbrev"], "abbrev.dict.yaml"));
        assert!(ex(&["t9_abbrev"], "t9_abbrev.dict.yaml"));
        // 文件名写法（向后兼容）
        assert!(ex(&["abbrev.dict.yaml"], "abbrev.dict.yaml"));
        // 通配
        assert!(ex(&["t9_*"], "t9_abbrev.dict.yaml"));
        // 不得误伤：纳入清单里的文件与相近名
        assert!(!ex(&["abbrev"], "jichu.dict.yaml"));
        assert!(!ex(&["zi"], "diming.dict.yaml"));
        assert!(!ex(&["abbrev"], "abbreviation.dict.yaml"));
    }

    /// `--only` 白名单：空 = 不限；接受文件名与**文件主干**；只纳入命中者。
    #[test]
    fn only_accepts_stem_and_filename() {
        let inc = |list: &[&str], name: &str| {
            should_include(
                name,
                &list.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        };
        // 空列表 = 不限
        assert!(inc(&[], "jichu.dict.yaml"));
        // 主干与文件名两种写法
        assert!(inc(&["shici"], "shici.dict.yaml"));
        assert!(inc(&["shici.dict.yaml"], "shici.dict.yaml"));
        // 未命中者排除
        assert!(!inc(&["shici"], "jichu.dict.yaml"));
        assert!(!inc(&["shici"], "shici2.dict.yaml"));
        // 多选
        assert!(inc(&["shici", "diming"], "diming.dict.yaml"));
    }

    use super::*;

    /// 历史两步封顶语义（`log` 档 + 调用方叠加多源奖励），作为等价性基准。
    /// **历史两步语义的参考实现**（仅测试用）：先把单源对数映射封顶到 u16，再叠加多源奖励。
    ///
    /// 只有去饱和的 `log` 档：多源奖励并入未封顶空间后统一缩放。
    /// 本参考实现用于断言"统一路径在 k=1 时与历史两步语义逐点相等"（排序与差值不变）。
    fn legacy_two_step_total(raw: u32, chars: usize, nsources: usize) -> u16 {
        let base = apply_freq_scale(pre_cap_log(raw, chars, 1), 1.0);
        if nsources > 1 {
            base.saturating_add(source_bonus(nsources) as u16)
                .min(FREQ_MAX as u16)
        } else {
            base
        }
    }

    #[test]
    fn pre_cap_log_matches_legacy_two_step_semantics() {
        for raw in [0u32, 1, 2, 100, 3_465, 50_000, 65_535, 500_000, 48_288_412] {
            for chars in 1..=4usize {
                for nsources in 1..=4usize {
                    let legacy = legacy_two_step_total(raw, chars, nsources);
                    let unified = apply_freq_scale(pre_cap_log(raw, chars, nsources), 1.0);
                    assert_eq!(
                        legacy, unified,
                        "raw={raw} chars={chars} nsources={nsources}"
                    );
                }
            }
        }
    }

    #[test]
    fn log_fit_is_identity_when_corpus_fits_u16() {
        // 峰值 = 10_000 词（2 字，单源）→ 未触顶 ⇒ k = 1.0，与历史档逐值一致。
        let pre_max = pre_cap_log(10_000, 2, 1);
        assert!(pre_max <= FREQ_MAX);
        assert_eq!(log_fit_factor(pre_max), 1.0);
        for raw in [0u32, 1, 12, 2_180, 9_999] {
            assert_eq!(
                apply_freq_scale(pre_cap_log(raw, 2, 1), log_fit_factor(pre_max)),
                legacy_two_step_total(raw, 2, 1)
            );
        }
    }

    /// 真实语料形态：`archive/dict` 峰值 raw≈4.8e7 / 单文件峰值 2.08e6，
    /// 旧 `log` 档把 zhiyou(480260/456247)、ziji(1361523/1130064) 之类全部压成 65535。
    #[test]
    fn log_fit_is_strictly_monotone_and_leaves_at_most_one_at_cap() {
        // 取真实语料中的代表性 raw（jichu/base 实测值）。
        let corpus: [u32; 8] = [
            12, 2_180, 10_307, 76_730, 157_451, 456_247, 1_130_064, 48_288_412,
        ];
        let pre_max = corpus
            .iter()
            .map(|raw| pre_cap_log(*raw, 2, 1))
            .max()
            .unwrap();
        assert!(
            pre_max > FREQ_MAX,
            "前置条件：语料峰值必须超过 u16，否则本测试无意义"
        );
        let k = log_fit_factor(pre_max);
        assert!(k < 1.0);

        let out: Vec<u16> = corpus
            .iter()
            .map(|raw| apply_freq_scale(pre_cap_log(*raw, 2, 1), k))
            .collect();
        for w in out.windows(2) {
            assert!(w[0] < w[1], "映射非严格单调: {out:?}");
        }
        let at_cap = out.iter().filter(|f| **f == FREQ_MAX as u16).count();
        assert!(at_cap <= 1, "仍有 {at_cap} 条并列触顶: {out:?}");

        // 旧档下尾部三条全部是 65535（信息已丢），新档必须能区分开。
        let legacy: Vec<u16> = corpus
            .iter()
            .map(|raw| legacy_two_step_total(*raw, 2, 1))
            .collect();
        assert_eq!(legacy.iter().filter(|f| **f == 65535).count(), 3);
        let (a, b) = (out[5], out[6]); // 456_247 vs 1_130_064
        assert!(b - a > 1_000, "头部差异被压缩殆尽: {a} vs {b}");
    }

    #[test]
    fn log_fit_preserves_ln_gaps_up_to_uniform_shift() {
        // k 是全表等比缩放 ⇒ 任意两条目的 ln 分差不变（λ_freq 无需重标定）。
        let k = log_fit_factor(pre_cap_log(1_000_000_000, 2, 1));
        let pairs = [(157_451u32, 456_247u32), (10_307, 76_730), (12, 2_180)];
        for (lo, hi) in pairs {
            let base_gap =
                (pre_cap_log(hi, 2, 1) as f64).ln() - (pre_cap_log(lo, 2, 1) as f64).ln();
            let fit_gap = (apply_freq_scale(pre_cap_log(hi, 2, 1), k) as f64).ln()
                - (apply_freq_scale(pre_cap_log(lo, 2, 1), k) as f64).ln();
            assert!(
                (base_gap - fit_gap).abs() < 0.02,
                "ln 分差漂移过大: base={base_gap} fit={fit_gap}"
            );
        }
    }

    #[test]
    fn zero_raw_keeps_source_bonus_only() {
        // raw = 0 的历史行为：无对数项、无词长奖励，仅多源奖励。
        assert_eq!(pre_cap_log(0, 3, 1), 0);
        assert_eq!(pre_cap_log(0, 3, 2), 1_500);
        assert_eq!(pre_cap_log(0, 3, 5), 3_000);
    }

    // ── 端到端自证：converter 真能产出合法的 AURILEX 发布 ──────────

    /// 极小样例 → 真实构建管线 → 发布根 → 运行时引擎读回码元/异读。
    ///
    /// 覆盖：带调/无调文件级规则、多音字异读（`柏`）、`ü`、儿化形态（`huā er`）。
    #[test]
    fn end_to_end_release_is_valid_and_carries_units() {
        use auri_lexical::v8_lexicon::V8Lexicon;

        let dir = std::env::temp_dir().join(format!("auri-convert-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inputs = dir.join("inputs");
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&inputs).unwrap();

        // 带调文件：含轻声（men 未标记）、多音字（柏 bó/bò）、ü（lǜ）、儿化（huā er）
        let toned = inputs.join("toned.dict.yaml");
        std::fs::write(
            &toned,
            "---\nname: toned\n...\n你好\tnǐ hǎo\t1000\n我们\twǒ men\t900\n柏\tbó\t800\n柏\tbò\t300\n绿\tlǜ\t700\n花儿\thuā er\t400\n",
        )
        .unwrap();
        // 无调文件：整文件必须归为 unknown(0)
        let plain = inputs.join("plain.dict.yaml");
        std::fs::write(&plain, "---\nname: plain\n...\n而已\ter yi\t100\n").unwrap();

        let args = Args::parse_from([
            "auritype-convert",
            "--input-dir",
            inputs.to_str().unwrap(),
            "--output",
            out_dir.to_str().unwrap(),
        ]);
        let run = || {
            build_dict(
                &[toned.clone(), plain.clone()],
                &InputFormat::Rime,
                &args,
                true,
                &HashMap::new(),
                &HashSet::new(),
                "test",
                &out_dir,
            )
            .expect("build_dict")
        };
        let stats = run();

        assert!(stats.readings.tone_units_total > 0);
        assert!(stats.readings.tone_coverage_pct > 50.0);
        assert_eq!(stats.readings.alt_rows, 1, "柏 是唯一的多读音组");
        assert_eq!(stats.readings.alt_readings_total, 1);
        assert_eq!(stats.readings.split_units, 0);
        assert_eq!(stats.output.generation, 1);

        // 发布记录是 manifest.json，段路径和 SHA-256 写在里面。
        let m = release::verify_release(&out_dir).expect("verify_release");
        assert_eq!(m.generation, 1);
        assert_eq!(m.segments[0].record_count as usize, stats.output.entries);

        let lex = V8Lexicon::open(&out_dir).expect("open release");
        let row = |code: &str, text: &str| {
            lex.query_exact_quality_n(code, 16)
                .0
                .into_iter()
                .find(|c| c.text == text)
                .unwrap_or_else(|| panic!("{code}/{text}"))
        };
        // 你好 nǐ(3) hǎo(3) ⇒ [0x32, 0x33]
        assert_eq!(row("nihao", "你好").units, vec![0x32, 0x33]);
        // 我们 wǒ(3) men(轻声 5) ⇒ [0x32, 0x53]
        assert_eq!(row("women", "我们").units, vec![0x32, 0x53]);
        // 柏：主 bó(2) + alt 位 ⇒ 0xA2，备选 bò(4) ⇒ alt = [1, 4]
        let bo = row("bo", "柏");
        assert_eq!((bo.units, bo.alt), (vec![0xA2], vec![1, 4]));
        // 绿 lǜ ⇒ lv + [0x42]（ü 只占 1 字节、无异读）
        let lv = row("lv", "绿");
        assert_eq!((lv.units, lv.alt), (vec![0x42], vec![]));
        assert_eq!(row("huaer", "花儿").units.len(), 2);
        // 无调文件 ⇒ unknown(0)：er/yi 都是 len=2,tone=0 ⇒ 0x02
        assert_eq!(row("eryi", "而已").units, vec![0x02, 0x02]);

        // 再编一次仍是这一份清单，不另起代次。
        drop(lex);
        assert_eq!(run().output.generation, 1);
        assert_eq!(release::read_release(&out_dir).unwrap().generation, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
