//! 网格搜索**绝对**音位代价矩阵（temperature=1），使 holdout 全过并写出校准产物。
//!
//! 注意：不可用 `PhoneticCostMatrix::from_config(penalty, …)` 做网格——它会把温度
//! 压成 `|penalty|/soft_i`，有效软声母代价恒为 `|penalty|`，分数域 margin 永远无解。
//!
//! ```bash
//! cd runtime && cargo run -p auri-decoder --example calibrate_channel_cost --offline -- \
//!   --holdout crates/decoder/tests/fixtures/channel-cost-v1.holdout.tsv \
//!   --out /path/to/channel-cost-v1.txt
//!
//! # 仅打印各 rank 行分差（不写文件）
//! cargo run -p auri-decoder --example calibrate_channel_cost --offline -- \
//!   --holdout crates/decoder/tests/fixtures/channel-cost-v1.holdout.tsv --probe
//! ```
//!
//! 退出码：0 写出/探测成功；1 holdout 无可行解；2 用法/IO 错误。

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use auri_decoder::channel::PhoneticCostMatrix;
use auri_decoder::channel_holdout::{evaluate_holdout, parse_holdout, HoldoutCase};
use auri_decoder::lattice::{FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::DictHandle;
use auri_lexical::LexEntry;
use kernel::foundation::fuzzy::{fuzzy_pair_key, FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::build_syllable_trie;
use std::sync::Arc;

fn main() -> ExitCode {
    let args = match Args::parse(env::args().skip(1)) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            eprintln!("用法: calibrate_channel_cost --holdout FILE [--out FILE] [--probe]");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(Some(costs)) => {
            let pairs = costs
                .pair_nll
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.map(|n| (fuzzy_pair_key(i).unwrap_or("?"), n)))
                .collect::<Vec<_>>();
            println!(
                "校准通过 soft_i={:.3} soft_f={:.3} hard={:.3} T={:.3} max_obs={:.3} pairs={pairs:?}",
                costs.soft_initial_nll,
                costs.soft_final_nll,
                costs.hard_step_nll,
                costs.temperature,
                costs.max_obs_nll,
            );
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS, // --probe only
        Err(CalibError::Holdout(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
        Err(CalibError::Usage(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(2)
        }
    }
}

struct Args {
    holdout: PathBuf,
    out: Option<PathBuf>,
    probe: bool,
}

impl Args {
    fn parse(mut raw: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut holdout = None;
        let mut out = None;
        let mut probe = false;
        while let Some(flag) = raw.next() {
            match flag.as_str() {
                "--holdout" => {
                    holdout = Some(PathBuf::from(
                        raw.next().ok_or_else(|| "--holdout 缺少路径".to_string())?,
                    ));
                }
                "--out" => {
                    out = Some(PathBuf::from(
                        raw.next().ok_or_else(|| "--out 缺少路径".to_string())?,
                    ));
                }
                "--probe" => probe = true,
                // 兼容旧调用；绝对校准不再使用 penalty 压温度
                "--penalty" => {
                    let _ = raw.next();
                }
                other => return Err(format!("未知参数 {other}")),
            }
        }
        let holdout = holdout.ok_or("缺少 --holdout")?;
        if !probe && out.is_none() {
            return Err("缺少 --out（或改用 --probe）".into());
        }
        Ok(Self {
            holdout,
            out,
            probe,
        })
    }
}

enum CalibError {
    Usage(String),
    Holdout(String),
}

fn absolute(si: f64, sf: f64, h: f64) -> PhoneticCostMatrix {
    PhoneticCostMatrix {
        soft_initial_nll: si,
        soft_final_nll: sf,
        hard_step_nll: h,
        abbrev_nll: 3.0,
        correction_nll: 3.0,
        temperature: 1.0,
        ..PhoneticCostMatrix::default()
    }
}

fn run(args: &Args) -> Result<Option<PhoneticCostMatrix>, CalibError> {
    let cases = parse_holdout(&args.holdout).map_err(CalibError::Usage)?;

    if args.probe {
        probe_margins(&cases, &absolute(0.4, 0.5, 0.9));
        // 若已有 out 旁路资产则也打一份
        if let Some(out) = &args.out {
            if out.exists() {
                if let Ok(text) = fs::read_to_string(out) {
                    if let Ok(m) = PhoneticCostMatrix::from_asset_text(&text) {
                        println!("--- asset {} ---", out.display());
                        probe_margins(&cases, &m);
                    }
                }
            }
        }
        return Ok(None);
    }

    // 覆盖「词频差 ~1200× ⇒ Δunigram≈4.2」所需量级；偏好最小 soft_i（召回友好）。
    let soft_i = [0.4, 1.0, 2.0, 3.0, 4.0, 4.5, 5.0, 5.5, 6.0, 7.0, 8.0];
    let soft_f = [0.5, 1.0, 2.0, 3.0, 4.0, 4.5, 5.0, 5.5, 6.0, 7.0, 8.0, 9.0];
    let hard = [0.9, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.0];

    let mut best: Option<(PhoneticCostMatrix, f64)> = None;
    for &si in &soft_i {
        for &sf in &soft_f {
            if sf + 1e-9 < si {
                continue;
            }
            for &h in &hard {
                if h + 1e-9 < sf {
                    continue;
                }
                let costs = absolute(si, sf, h);
                let report = evaluate_holdout(&cases, costs);
                if !report.ok() {
                    continue;
                }
                // 最小 soft_i，其次最小 soft_f/hard（召回与改动幅度）
                let rank = si * 100.0 + sf * 10.0 + h;
                match &best {
                    Some((_, r)) if rank >= *r => {}
                    _ => best = Some((costs, rank)),
                }
            }
        }
    }

    let Some((costs, _)) = best else {
        let baseline = absolute(0.4, 0.5, 0.9);
        let report = evaluate_holdout(&cases, baseline);
        println!("--- baseline margins ---");
        probe_margins(&cases, &baseline);
        return Err(CalibError::Holdout(format!(
            "无可行绝对矩阵。baseline 失败: {:?}",
            report.failed
        )));
    };

    println!(
        "--- tier ok soft_i={:.3} soft_f={:.3} hard={:.3}; refine pairs ---",
        costs.soft_initial_nll, costs.soft_final_nll, costs.hard_step_nll
    );
    let costs = refine_pairs(costs, &cases);

    let out = args.out.as_ref().unwrap();
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| CalibError::Usage(e.to_string()))?;
    }
    fs::write(out, costs.to_asset_text()).map_err(|e| CalibError::Usage(e.to_string()))?;
    println!("--- calibrated margins ---");
    probe_margins(&cases, &costs);
    Ok(Some(costs))
}

/// 在 Soft/Hard 档位已过 holdout 后，精修瓶颈模糊对。
///
/// 1. 找出当前 `minΔ` 对应的 rank 用例所涉 pair；
/// 2. 对这些 pair **同步**抬高同一偏移，最大化 `minΔ`（仍须 holdout 全过）；
/// 3. 其余对保持档位（不写覆盖）。
fn refine_pairs(mut costs: PhoneticCostMatrix, cases: &[HoldoutCase]) -> PhoneticCostMatrix {
    let (min0, bottleneck) = bottleneck_pair_indices(cases, &costs);
    println!("  bottleneck minΔ={min0:.3} pairs={bottleneck:?}");
    if bottleneck.is_empty() {
        return costs;
    }
    let offsets = [0.0_f64, 0.5, 1.0, 1.5, 2.0];
    let mut best_off = 0.0;
    let mut best_min = min0;
    for &off in &offsets {
        let trial = apply_pair_offset(&costs, &bottleneck, off);
        if !evaluate_holdout(cases, trial).ok() {
            continue;
        }
        let (m, _) = rank_margin_stats(cases, &trial);
        if m > best_min + 1e-9 {
            best_min = m;
            best_off = off;
        }
    }
    costs = apply_pair_offset(&costs, &bottleneck, best_off);
    for &i in &bottleneck {
        let key = fuzzy_pair_key(i).unwrap_or("?");
        match costs.pair_nll[i] {
            None => println!("  {key}: tier"),
            Some(nll) => println!("  {key}: {nll:.3} (minΔ→{best_min:.3})"),
        }
    }
    costs
}

fn apply_pair_offset(base: &PhoneticCostMatrix, indices: &[usize], off: f64) -> PhoneticCostMatrix {
    let mut trial = *base;
    if off.abs() < 1e-12 {
        for &i in indices {
            trial.pair_nll[i] = None;
        }
        return trial;
    }
    for &i in indices {
        let tier = if i < 6 {
            base.soft_initial_nll
        } else {
            base.soft_final_nll
        };
        trial.pair_nll[i] = Some((tier + off).max(0.1));
    }
    trial
}

/// 返回 `(minΔ, 涉及的 pair 下标)`；下标按出现去重。
fn bottleneck_pair_indices(cases: &[HoldoutCase], costs: &PhoneticCostMatrix) -> (f64, Vec<usize>) {
    use kernel::foundation::fuzzy::syllable_edit_pair_index;
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let mut worst = f64::INFINITY;
    let mut rows: Vec<(f64, String, String)> = Vec::new();
    for case in cases {
        let HoldoutCase::Rank {
            pinyin,
            exact,
            exact_freq,
            fuzzy,
            fuzzy_pinyin,
            fuzzy_freq,
            ..
        } = case
        else {
            continue;
        };
        let dict = fixture(&[
            (pinyin.as_str(), exact.as_str(), *exact_freq),
            (fuzzy_pinyin.as_str(), fuzzy.as_str(), *fuzzy_freq),
        ]);
        let decoder = ViterbiDecoder::new(&dict, &trie).with_fuzzy(FuzzyDecodeConfig {
            matcher: &matcher,
            costs: *costs,
        });
        let results = decoder.decode(pinyin, 20);
        let (Some(ie), Some(iz)) = (
            results.iter().position(|r| r.text == *exact),
            results.iter().position(|r| r.text == *fuzzy),
        ) else {
            continue;
        };
        let d = results[ie].score - results[iz].score;
        worst = worst.min(d);
        rows.push((d, pinyin.clone(), fuzzy_pinyin.clone()));
    }
    if !worst.is_finite() {
        return (0.0, Vec::new());
    }
    let mut idxs = Vec::new();
    for (d, obs, tgt) in rows {
        if d > worst + 0.05 {
            continue;
        }
        // 多音节：逐音节对齐取 pair（长度不等则跳过）
        let os = split_greedy(&obs);
        let ts = split_greedy(&tgt);
        if os.len() != ts.len() {
            continue;
        }
        for (o, t) in os.iter().zip(ts.iter()) {
            if let Some(i) = syllable_edit_pair_index(o, t) {
                if !idxs.contains(&i) {
                    idxs.push(i);
                }
            }
        }
    }
    idxs.sort_unstable();
    (worst, idxs)
}

fn split_greedy(pinyin: &str) -> Vec<String> {
    use kernel::foundation::syllables::{build_syllable_trie, split_syllables};
    let trie = build_syllable_trie();
    split_syllables(&trie, pinyin)
}

fn rank_margin_stats(cases: &[HoldoutCase], costs: &PhoneticCostMatrix) -> (f64, f64) {
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let mut worst = f64::INFINITY;
    let mut sum = 0.0;
    let mut n = 0usize;
    for case in cases {
        let HoldoutCase::Rank {
            pinyin,
            exact,
            exact_freq,
            fuzzy,
            fuzzy_pinyin,
            fuzzy_freq,
            ..
        } = case
        else {
            continue;
        };
        let dict = fixture(&[
            (pinyin.as_str(), exact.as_str(), *exact_freq),
            (fuzzy_pinyin.as_str(), fuzzy.as_str(), *fuzzy_freq),
        ]);
        let decoder = ViterbiDecoder::new(&dict, &trie).with_fuzzy(FuzzyDecodeConfig {
            matcher: &matcher,
            costs: *costs,
        });
        let results = decoder.decode(pinyin, 20);
        let (Some(ie), Some(iz)) = (
            results.iter().position(|r| r.text == *exact),
            results.iter().position(|r| r.text == *fuzzy),
        ) else {
            return (f64::NEG_INFINITY, f64::NEG_INFINITY);
        };
        let d = results[ie].score - results[iz].score;
        worst = worst.min(d);
        sum += d;
        n += 1;
    }
    if n == 0 {
        (0.0, 0.0)
    } else {
        (worst, sum)
    }
}

fn fixture(entries: &[(&str, &str, u16)]) -> Arc<DictHandle> {
    DictHandle::from_entries(
        entries
            .iter()
            .map(|(p, t, f)| LexEntry::new(*p, *t, *f))
            .collect(),
    )
    .expect("build")
}

fn probe_margins(cases: &[HoldoutCase], costs: &PhoneticCostMatrix) {
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    for case in cases {
        let HoldoutCase::Rank {
            pinyin,
            exact,
            exact_freq,
            fuzzy,
            fuzzy_pinyin,
            fuzzy_freq,
            margin,
        } = case
        else {
            continue;
        };
        let dict = fixture(&[
            (pinyin.as_str(), exact.as_str(), *exact_freq),
            (fuzzy_pinyin.as_str(), fuzzy.as_str(), *fuzzy_freq),
        ]);
        let decoder = ViterbiDecoder::new(&dict, &trie).with_fuzzy(FuzzyDecodeConfig {
            matcher: &matcher,
            costs: *costs,
        });
        let results = decoder.decode(pinyin, 20);
        let (Some(ie), Some(iz)) = (
            results.iter().position(|r| r.text == *exact),
            results.iter().position(|r| r.text == *fuzzy),
        ) else {
            println!("{pinyin}: missing");
            continue;
        };
        let se = results[ie].score;
        let sf = results[iz].score;
        println!(
            "{pinyin}: {exact}@{ie} se={se:.4} | {fuzzy}@{iz} sf={sf:.4} | Δ={:.4} need≥{margin} ch_f={:.3}",
            se - sf,
            results[iz].score_vector.channel_cost
        );
    }
}
