//! 4M 同步过滤前后对照：真实词库解码 → 旧规则（文本启发式）vs 新规则（轴/族）。
//!
//! ```bash
//! cd runtime
//! AURI_LEXICON_ROOT=/usr/share/auritype/lexicons \
//!   cargo run --release --offline -p auri-neural-tools --bin sync_filter_cases -- \
//!   --model /usr/share/auritype/models/auri-rerank-4m.safetensors \
//!   --corpus /path/to/corpus.tsv
//! ```
//!
//! 配置按生产叠加：`CoreConfig::default()` ← 系统模板 ← 用户 overlay（只读）。
//! 输出三段：固定用例的候选变化、语料级质量对照、逐键时延（解码 + 4M）。

use std::path::{Path, PathBuf};
use std::time::Instant;

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use auri_neural::FourMProvider;
use kernel::foundation::candidate::{Candidate, CandidateSource};
use kernel::foundation::sync_filter_policy::{decide, is_scannable, SyncFilterMargins};
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

const CASES: [&str; 8] = [
    "aihuabing",
    "laobanaihuabing",
    "tongbuguolvdelujing",
    "zhongguorenminjiefangjun",
    "zitiquanzhong",
    "feichangdesihua",
    "shurufahouxuanci",
    "neiheweigai",
];
const FRAME_US: u64 = 16_000;
const RESERVE_US: u64 = 1_500;
const LEGACY_SCAN_LIMIT: usize = 10;

struct Args {
    model: PathBuf,
    corpus: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut model = std::env::var("AURI_4M_MODEL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from("/usr/share/auritype/models/auri-rerank-4m.safetensors")
        });
    let mut corpus = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--model" => model = it.next().ok_or("--model 需要路径")?.into(),
            "--corpus" => corpus = Some(it.next().ok_or("--corpus 需要路径")?.into()),
            other => return Err(format!("未知参数 {other}")),
        }
    }
    Ok(Args { model, corpus })
}

fn production_config() -> CoreConfig {
    let mut cfg = CoreConfig::default();
    let home = std::env::var("HOME").unwrap_or_default();
    for path in [
        PathBuf::from("/usr/share/auritype/config/config.toml"),
        Path::new(&home).join(".config/auritype/config.toml"),
    ] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match auri_config::parse_auri_config_file(&text) {
            Ok(file) => cfg = auri_config::apply_auri_config_file(cfg, file),
            Err(e) => eprintln!("skip {}: {e}", path.display()),
        }
    }
    cfg
}

fn margins_of(cfg: &CoreConfig) -> SyncFilterMargins {
    let margin = if cfg.fast_filter_margin > 0.0 {
        cfg.fast_filter_margin
    } else {
        cfg.neural_filter_margin
    };
    let or_margin = |value: f32| if value > 0.0 { value } else { margin };
    SyncFilterMargins {
        margin,
        stable_margin: or_margin(cfg.fast_filter_stable_margin),
        stable_first_char_margin: or_margin(cfg.fast_filter_stable_first_char_margin),
        stable_cross_margin: or_margin(cfg.fast_filter_stable_cross_margin),
        stable_prefix_margin: or_margin(cfg.fast_filter_stable_prefix_margin),
        first_char_margin: or_margin(cfg.fast_filter_first_char_margin),
        row_margin: or_margin(cfg.fast_filter_row_margin),
    }
}

fn decode(engine: &DecodeEngine, cfg: &CoreConfig, raw: &str) -> (Vec<Candidate>, u64) {
    thread_local! {
        static TRIE: kernel::foundation::syllables::SyllableTrie =
            kernel::foundation::syllables::build_syllable_trie();
    }
    let limit = TRIE.with(|trie| {
        kernel::foundation::decode_policy::candidate_pool_limit_for_input(
            trie,
            raw,
            cfg.max_candidates,
        )
    });
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: raw.to_string(),
            quanpin: vec![raw.to_string()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        limit as u32,
        ConfigEpoch(0),
        FRAME_US as u32,
    );
    let started = Instant::now();
    let out: Vec<Candidate> = engine
        .decode(&req, cfg, &[])
        .into_iter()
        .filter(|c| !c.text.chars().any(|ch| ch.is_ascii_alphabetic()))
        .collect();
    (out, started.elapsed().as_micros() as u64)
}

fn new_scan(candidates: &[Candidate], raw: &str) -> Vec<usize> {
    (0..candidates.len())
        .filter(|&i| is_scannable(&candidates[i], raw.len()))
        .collect()
}

fn family_count(candidates: &[Candidate], scan: &[usize]) -> usize {
    let mut keys: Vec<(u32, usize)> = scan
        .iter()
        .map(|&i| match candidates[i].sentence_axis.family_key {
            0 => (0, i),
            key => (key, 0),
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}

/// 旧选择：前 10 条全长多字非用户/历史候选。
fn legacy_scan(candidates: &[Candidate], raw: &str) -> Vec<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.word_count > 1
                && c.consumed_end == raw.len()
                && c.text.chars().count() >= 2
                && !c.text.chars().any(|ch| ch.is_ascii_alphabetic())
                && !matches!(
                    c.source,
                    CandidateSource::UserDict | CandidateSource::History
                )
        })
        .map(|(i, _)| i)
        .take(LEGACY_SCAN_LIMIT)
        .collect()
}

fn common_char_prefix_len(texts: &[&str]) -> usize {
    let Some(first) = texts.first() else {
        return 0;
    };
    let first: Vec<char> = first.chars().collect();
    let mut end = first.len();
    for text in &texts[1..] {
        let chars: Vec<char> = text.chars().collect();
        end = end.min(chars.len());
        for index in 0..end {
            if first[index] != chars[index] {
                end = index;
                break;
            }
        }
    }
    end
}

fn axis_parts(text: &str, anchor: usize) -> (Option<char>, String) {
    let mut chars = text.chars();
    let Some(first) = chars.nth(anchor) else {
        return (None, String::new());
    };
    (Some(first), chars.collect())
}

/// 旧判定逐行复刻（锚点靠公共前缀、同首字靠 word_count 相等）。
fn legacy_drop(
    candidates: &[Candidate],
    scan: &[usize],
    scores: &[f32],
    m: SyncFilterMargins,
) -> Vec<usize> {
    let mut ranked: Vec<(usize, f32)> = scores.iter().copied().enumerate().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    if ranked.len() < 2 {
        return Vec::new();
    }
    let texts: Vec<&str> = scan.iter().map(|&i| candidates[i].text.as_str()).collect();
    let best = ranked[0].1;
    let best_index = scan[ranked[0].0];
    let best_word_count = candidates[best_index].word_count;
    let best_text = candidates[best_index].text.as_str();
    let min_shared = candidates[best_index].head_chars.max(1);
    let anchor_texts: Vec<&str> = texts
        .iter()
        .copied()
        .filter(|t| {
            t.chars()
                .take(min_shared)
                .eq(best_text.chars().take(min_shared))
        })
        .collect();
    let mut anchor = if candidates[best_index].head_chars <= 1 {
        0
    } else {
        common_char_prefix_len(&anchor_texts)
    };
    let best_chars = best_text.chars().count();
    if anchor >= best_chars {
        anchor = min_shared.min(best_chars.saturating_sub(1));
    }
    let (best_first, best_suffix) = axis_parts(best_text, anchor);
    let mut drop = Vec::new();
    for &(ranked_index, score) in &ranked {
        let ci = scan[ranked_index];
        let (first, suffix) = axis_parts(&candidates[ci].text, anchor);
        let same_first = first == best_first
            && best_word_count > 0
            && candidates[ci].word_count == best_word_count;
        let same_suffix = first.is_some() && suffix == best_suffix;
        let margin = if ci == 0 {
            m.stable_margin
        } else if same_suffix && !same_first {
            m.first_char_margin
        } else {
            m.margin
        };
        if score < best - margin && !same_first {
            drop.push(ci);
        }
    }
    drop.sort_unstable();
    drop
}

fn apply(candidates: &[Candidate], drop: &[usize]) -> Vec<String> {
    candidates
        .iter()
        .enumerate()
        .filter(|(i, _)| drop.binary_search(i).is_err())
        .map(|(_, c)| c.text.clone())
        .collect()
}

fn percentile(values: &mut [u64], p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let rank = ((values.len() - 1) as f64 * p).round() as usize;
    values[rank]
}

fn summary(label: &str, values: &[u64]) {
    let mut v = values.to_vec();
    let p50 = percentile(&mut v, 0.5);
    let p95 = percentile(&mut v, 0.95);
    let max = v.last().copied().unwrap_or(0);
    println!(
        "{label:<34} n={:<5} p50={p50:<6} p95={p95:<6} max={max}",
        values.len()
    );
}

struct Decided {
    legacy: Vec<usize>,
    new: Vec<usize>,
    scores: Vec<(usize, f32)>,
}

fn decide_both(
    quality: &mut FourMProvider,
    candidates: &[Candidate],
    raw: &str,
    m: SyncFilterMargins,
) -> Decided {
    let lscan = legacy_scan(candidates, raw);
    let nscan = new_scan(candidates, raw);
    let mut union: Vec<usize> = lscan.iter().chain(&nscan).copied().collect();
    union.sort_unstable();
    union.dedup();
    let texts: Vec<&str> = union.iter().map(|&i| candidates[i].text.as_str()).collect();
    let all = if texts.len() >= 2 {
        quality.log_probabilities("", &texts)
    } else {
        Vec::new()
    };
    let score_of = |i: usize| {
        union
            .iter()
            .position(|&u| u == i)
            .and_then(|p| all.get(p).copied())
            .unwrap_or(f32::NAN)
    };
    let legacy = if lscan.len() >= 2 {
        let s: Vec<f32> = lscan.iter().map(|&i| score_of(i)).collect();
        legacy_drop(candidates, &lscan, &s, m)
    } else {
        Vec::new()
    };
    let scored: Vec<(usize, f32)> = nscan.iter().map(|&i| (i, score_of(i))).collect();
    let new = if nscan.len() >= 2 && family_count(candidates, &nscan) >= 2 {
        decide(candidates, &scored, m)
    } else {
        Vec::new()
    };
    let scores = union.iter().map(|&i| (i, score_of(i))).collect();
    Decided {
        legacy,
        new,
        scores,
    }
}

fn show_case(
    engine: &DecodeEngine,
    cfg: &CoreConfig,
    quality: &mut FourMProvider,
    raw: &str,
    m: SyncFilterMargins,
) {
    let (candidates, decode_us) = decode(engine, cfg, raw);
    let d = decide_both(quality, &candidates, raw, m);
    println!("\n## {raw}  (decode {decode_us} us)");
    let best = d
        .scores
        .iter()
        .map(|(_, s)| *s)
        .fold(f32::NEG_INFINITY, f32::max);
    for (i, c) in candidates.iter().enumerate().take(12) {
        let a = &c.sentence_axis;
        let score = d.scores.iter().find(|(j, _)| *j == i).map(|(_, s)| *s);
        let mark = |set: &[usize]| {
            if set.binary_search(&i).is_ok() {
                "DROP"
            } else {
                "keep"
            }
        };
        println!(
            "  {i:>2} {:<14} wc={} {:?}/f{}r{} prot={} full={} {:?} 4m={} legacy={} new={}",
            c.text,
            c.word_count,
            a.replacement,
            a.family_key,
            a.last_key,
            u8::from(a.protected),
            u8::from(a.full_sentence),
            c.match_quality,
            score.map_or("-".into(), |s| format!("{s:.3}(Δ{:+.3})", s - best)),
            mark(&d.legacy),
            mark(&d.new),
        );
    }
    let before = apply(&candidates, &d.legacy);
    let after = apply(&candidates, &d.new);
    println!("  legacy → {:?}", &before[..before.len().min(8)]);
    println!("  new    → {:?}", &after[..after.len().min(8)]);
}

#[derive(Default)]
struct Timing {
    decode: Vec<u64>,
    positions: Vec<u64>,
    filter: Vec<u64>,
    total: Vec<u64>,
    over_frame: usize,
}

#[derive(Default)]
struct Gate {
    us_per_position: f64,
    decisions: u64,
    last: String,
    applied: usize,
    cold: usize,
    paste: usize,
    budget: usize,
    too_few: usize,
    over_budget: usize,
}

struct Sim {
    timing_provider: FourMProvider,
    legacy_provider: FourMProvider,
    new_t: Timing,
    legacy_t: Timing,
    gate: Gate,
    legacy_discard: usize,
}

fn type_through(engine: &DecodeEngine, cfg: &CoreConfig, sim: &mut Sim, pinyin: &str) {
    let Sim {
        timing_provider,
        legacy_provider,
        new_t,
        legacy_t,
        gate,
        legacy_discard,
    } = sim;
    for end in 1..=pinyin.len() {
        let raw = &pinyin[..end];
        let (candidates, decode_us) = decode(engine, cfg, raw);

        // 旧路径：照付成本，超 16 ms 后丢结果（fail-open）。
        let lscan = legacy_scan(&candidates, raw);
        let mut legacy_us = 0;
        if lscan.len() >= 2 {
            let texts: Vec<&str> = lscan.iter().map(|&i| candidates[i].text.as_str()).collect();
            let planned = legacy_provider.planned_positions("", &texts);
            let started = Instant::now();
            legacy_provider.log_probabilities("", &texts);
            legacy_us = started.elapsed().as_micros() as u64;
            legacy_t.positions.push(planned as u64);
            legacy_t.filter.push(legacy_us);
            if legacy_us > FRAME_US.min(cfg.fast_filter_budget_us) {
                *legacy_discard += 1;
            }
        }
        legacy_t.decode.push(decode_us);
        legacy_t.total.push(decode_us + legacy_us);
        if decode_us + legacy_us > FRAME_US {
            legacy_t.over_frame += 1;
        }

        // 新路径：与 shim 同一套门控（预算 = 帧剩余，计划成本先于推理）。
        let nscan = new_scan(&candidates, raw);
        let budget = FRAME_US
            .saturating_sub(decode_us)
            .saturating_sub(RESERVE_US)
            .min(cfg.fast_filter_budget_us.max(1))
            .max(1);
        let keystroke = {
            let (s, l) = if gate.last.len() <= raw.len() {
                (gate.last.as_str(), raw)
            } else {
                (raw, gate.last.as_str())
            };
            l.starts_with(s) && l.len() - s.len() <= 2
        };
        let mut filter_us = 0;
        if nscan.len() < 2 || family_count(&candidates, &nscan) < 2 {
            gate.too_few += 1;
        } else {
            let texts: Vec<&str> = nscan.iter().map(|&i| candidates[i].text.as_str()).collect();
            let planned = timing_provider.planned_positions("", &texts);
            let estimate = (planned as f64 * gate.us_per_position).ceil() as u64;
            if estimate > budget {
                if gate.decisions == 0 {
                    gate.cold += 1;
                } else if !keystroke {
                    gate.paste += 1;
                } else {
                    gate.budget += 1;
                }
            } else {
                let started = Instant::now();
                timing_provider.log_probabilities("", &texts);
                filter_us = started.elapsed().as_micros() as u64;
                gate.decisions += 1;
                gate.applied += 1;
                if filter_us > budget {
                    gate.over_budget += 1;
                }
                if planned >= 4 {
                    gate.us_per_position = (0.8 * gate.us_per_position
                        + 0.2 * filter_us as f64 / planned as f64)
                        .clamp(150.0, 3000.0);
                }
                new_t.positions.push(planned as u64);
                new_t.filter.push(filter_us);
            }
        }
        gate.last = raw.to_string();
        new_t.decode.push(decode_us);
        new_t.total.push(decode_us + filter_us);
        if decode_us + filter_us > FRAME_US {
            new_t.over_frame += 1;
        }
    }
}

fn main() -> Result<(), String> {
    let args = parse_args()?;
    let dir = resolve_pinyin_dict_path().ok_or("找不到拼音词库；设置 AURI_LEXICON_ROOT")?;
    let engine = DecodeEngine::new();
    engine
        .load_dict(dir.to_str().ok_or("词库路径不是 UTF-8")?)
        .map_err(|e| format!("加载词库失败: {e}"))?;
    let cfg = production_config();
    let m = margins_of(&cfg);
    println!(
        "config: fuzzy={} margins={m:?} budget_cap={}us frame={FRAME_US}us reserve={RESERVE_US}us",
        cfg.fuzzy_enabled, cfg.fast_filter_budget_us
    );
    let load = |name| FourMProvider::load(&args.model, name);
    let mut quality = load("4m-quality")?;

    println!("\n# 1. 用例");
    for raw in CASES {
        show_case(&engine, &cfg, &mut quality, raw, m);
    }

    let mut rows: Vec<(String, String)> = CASES
        .iter()
        .map(|c| (c.to_string(), String::new()))
        .collect();
    if let Some(corpus) = &args.corpus {
        let text =
            std::fs::read_to_string(corpus).map_err(|e| format!("{}: {e}", corpus.display()))?;
        rows.clear();
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 6 {
                rows.push((cols[3].split_whitespace().collect(), cols[4].to_string()));
            }
        }

        println!("\n# 2. 语料质量对照 ({} 行)", rows.len());
        let (mut fires, mut drops, mut gold_drops) = ([0usize; 2], [0usize; 2], [0usize; 2]);
        let (mut slot0, mut changed_rows) = ([0usize; 3], 0usize);
        for (pinyin, gold) in &rows {
            let (candidates, _) = decode(&engine, &cfg, pinyin);
            let d = decide_both(&mut quality, &candidates, pinyin, m);
            let lists = [apply(&candidates, &d.legacy), apply(&candidates, &d.new)];
            for (k, set) in [&d.legacy, &d.new].into_iter().enumerate() {
                fires[k] += usize::from(!set.is_empty());
                drops[k] += set.len();
                gold_drops[k] += set.iter().filter(|&&i| candidates[i].text == *gold).count();
            }
            slot0[0] += usize::from(candidates.first().is_some_and(|c| c.text == *gold));
            for k in 0..2 {
                slot0[k + 1] += usize::from(lists[k].first().is_some_and(|t| t == gold));
            }
            if lists[0] != lists[1] {
                changed_rows += 1;
                println!(
                    "  diff {pinyin}: gold={gold}\n    legacy {:?}\n    new    {:?}",
                    &lists[0][..lists[0].len().min(6)],
                    &lists[1][..lists[1].len().min(6)]
                );
            }
        }
        println!(
            "  fires legacy={} new={} | dropped legacy={} new={} | gold dropped legacy={} new={}",
            fires[0], fires[1], drops[0], drops[1], gold_drops[0], gold_drops[1]
        );
        println!(
            "  slot0==gold decoder={} legacy={} new={} | rows with different output={changed_rows}",
            slot0[0], slot0[1], slot0[2]
        );
    }

    println!("\n# 3. 逐键时延（解码 + 4M，µs）");
    let mut timing_provider = load("4m-timing")?;
    let mut legacy_provider = load("4m-legacy")?;
    let warm = ["今天天气很好", "今天天气不好"];
    let planned = timing_provider.planned_positions("", &warm);
    let started = Instant::now();
    timing_provider.log_probabilities("", &warm);
    legacy_provider.log_probabilities("", &warm);
    let gate = Gate {
        us_per_position: (started.elapsed().as_micros() as f64 / 2.0 / planned.max(1) as f64)
            .clamp(150.0, 3000.0),
        ..Gate::default()
    };
    let mut sim = Sim {
        timing_provider,
        legacy_provider,
        new_t: Timing::default(),
        legacy_t: Timing::default(),
        gate,
        legacy_discard: 0,
    };
    for (pinyin, _) in &rows {
        type_through(&engine, &cfg, &mut sim, pinyin);
    }
    let Sim {
        new_t,
        legacy_t,
        gate,
        legacy_discard,
        ..
    } = sim;
    summary("decode", &new_t.decode);
    summary("legacy 4m positions", &legacy_t.positions);
    summary("legacy 4m us", &legacy_t.filter);
    summary("legacy decode+4m us", &legacy_t.total);
    println!(
        "legacy: over 16ms frame={} | paid then discarded={legacy_discard}",
        legacy_t.over_frame
    );
    summary("new 4m positions (applied)", &new_t.positions);
    summary("new 4m us (applied)", &new_t.filter);
    summary("new decode+4m us", &new_t.total);
    println!(
        "new: over 16ms frame={} | applied={} over_budget={} | skipped too_few={} cold={} paste={} budget={} | us/pos={:.0}",
        new_t.over_frame,
        gate.applied,
        gate.over_budget,
        gate.too_few,
        gate.cold,
        gate.paste,
        gate.budget,
        gate.us_per_position
    );
    Ok(())
}
