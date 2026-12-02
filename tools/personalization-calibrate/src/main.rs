//! Replay-labelled calibration for RecentUsage β / U_max.
//!
//! Synthetic mode is a recovery/smoke test only; production values must come
//! from a real replay corpus (candidate set before personalization + chosen
//! surface). See docs/governance/personalization-calibration.md.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use kernel::runtime::calibration::{
    beta_grid, evaluate, grid_search, synthetic_corpus, u_max_grid, CalibrationCase,
    CalibrationCorpus, CalibrationPoint,
};

#[derive(Parser)]
#[command(name = "auri-personalization-calibrate")]
struct Cli {
    /// JSON corpus: {"version":1,"cases":[...]}
    #[arg(long)]
    corpus: Option<PathBuf>,

    /// Generate a deterministic synthetic corpus instead of reading a file.
    #[arg(long, default_value_t = 0)]
    synthetic: usize,

    #[arg(long, default_value_t = 42)]
    seed: u64,

    #[arg(long, default_value_t = 0.12)]
    latent_beta: f32,

    #[arg(long, default_value_t = 0.20)]
    latent_u_max: f32,

    #[arg(long, default_value_t = 0.04)]
    noise: f32,

    #[arg(long, default_value_t = 0.0)]
    beta_min: f32,

    #[arg(long, default_value_t = 0.30)]
    beta_max: f32,

    #[arg(long, default_value_t = 0.03)]
    beta_step: f32,

    #[arg(long, default_value_t = 0.05)]
    umax_min: f32,

    #[arg(long, default_value_t = 0.35)]
    umax_max: f32,

    #[arg(long, default_value_t = 0.05)]
    umax_step: f32,

    #[arg(long, default_value_t = 10)]
    top: usize,

    /// Hold out this fraction (0 = evaluate on all cases).
    #[arg(long, default_value_t = 0.2)]
    holdout: f32,

    /// `time` = last fraction by capture order; `key` = hash(raw) groups.
    #[arg(long, default_value = "time")]
    split_by: String,

    /// Write the full sorted grid as JSON.
    #[arg(long)]
    out: Option<PathBuf>,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(2)
        }
    }
}

fn split_cases(
    cases: &[CalibrationCase],
    holdout: f32,
    split_by: &str,
) -> (Vec<CalibrationCase>, Vec<CalibrationCase>) {
    let holdout = holdout.clamp(0.0, 0.9);
    if holdout <= 0.0 || cases.len() < 2 {
        return (cases.to_vec(), Vec::new());
    }
    match split_by {
        "key" => {
            let mut train = Vec::new();
            let mut test = Vec::new();
            // FNV-1a on raw; stable across runs, groups the same key together.
            for case in cases {
                let mut hash = 0xcbf29ce484222325u64;
                for byte in case.raw.as_bytes() {
                    hash ^= *byte as u64;
                    hash = hash.wrapping_mul(0x100000001b3);
                }
                if hash % 10_000 < (holdout * 10_000.0) as u64 {
                    test.push(case.clone());
                } else {
                    train.push(case.clone());
                }
            }
            if train.is_empty() || test.is_empty() {
                (cases.to_vec(), Vec::new())
            } else {
                (train, test)
            }
        }
        _ => {
            let split = ((cases.len() as f32) * (1.0 - holdout)).round() as usize;
            let split = split.clamp(1, cases.len() - 1);
            (cases[..split].to_vec(), cases[split..].to_vec())
        }
    }
}

fn parse_corpus(text: &str) -> Result<CalibrationCorpus, String> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        if let Ok(corpus) = serde_json::from_str::<CalibrationCorpus>(trimmed) {
            return Ok(corpus);
        }
    }
    let mut cases = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let case = serde_json::from_str(line)
            .map_err(|err| format!("line {}: {err}", line_no + 1))?;
        cases.push(case);
    }
    Ok(CalibrationCorpus { version: 1, cases })
}

fn run(cli: Cli) -> Result<(), String> {
    let corpus = if let Some(path) = &cli.corpus {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        parse_corpus(&text)
            .map_err(|err| format!("{}: {err}", path.display()))?
    } else if cli.synthetic > 0 {
        synthetic_corpus(
            cli.synthetic,
            cli.seed,
            cli.latent_beta,
            cli.latent_u_max,
            cli.noise,
        )
    } else {
        return Err("provide --corpus <json> or --synthetic <n>".into());
    };

    if corpus.cases.is_empty() {
        return Err("corpus has no cases".into());
    }
    let betas = beta_grid(cli.beta_min, cli.beta_max, cli.beta_step);
    let u_maxes = u_max_grid(cli.umax_min, cli.umax_max, cli.umax_step);
    if betas.is_empty() || u_maxes.is_empty() {
        return Err("empty beta/u_max grid".into());
    }

    let (train, test) = split_cases(&corpus.cases, cli.holdout, &cli.split_by);
    let points = grid_search(&train, &betas, &u_maxes);
    println!(
        "cases={} train={} test={} split_by={} beta={}..{} step={} u_max={}..{} step={}",
        corpus.cases.len(),
        train.len(),
        test.len(),
        cli.split_by,
        cli.beta_min,
        cli.beta_max,
        cli.beta_step,
        cli.umax_min,
        cli.umax_max,
        cli.umax_step
    );
    if test.is_empty() {
        println!("rank  beta  u_max  top1   mrr    ndcg@5  mean_rank");
        for (index, point) in points.iter().take(cli.top.max(1)).enumerate() {
            print_point(index + 1, point);
        }
    } else {
        println!(
            "rank  beta  u_max  train_top1  test_top1  train_mrr  test_mrr  test_ndcg@5  test_mean_rank"
        );
        for (index, point) in points.iter().take(cli.top.max(1)).enumerate() {
            let test_metrics = evaluate(&test, point.beta, point.u_max);
            println!(
                "{:>4}  {:.3}  {:.3}  {:.4}      {:.4}     {:.4}     {:.4}     {:.4}       {:.3}",
                index + 1,
                point.beta,
                point.u_max,
                point.top1,
                test_metrics.top1,
                point.mrr,
                test_metrics.mrr,
                test_metrics.ndcg5,
                test_metrics.mean_chosen_rank
            );
        }
    }
    if let Some(path) = cli.out {
        let text = serde_json::to_string_pretty(&points)
            .map_err(|err| format!("serialize: {err}"))?;
        std::fs::write(&path, text)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        println!("wrote {}", path.display());
    }
    Ok(())
}

fn print_point(rank: usize, point: &CalibrationPoint) {
    println!(
        "{rank:>4}  {:.3}  {:.3}  {:.4}  {:.4}  {:.4}  {:.3}",
        point.beta,
        point.u_max,
        point.top1,
        point.mrr,
        point.ndcg5,
        point.mean_chosen_rank
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_and_jsonl() {
        let object = r#"{"version":1,"cases":[{"id":"a","scheme":"full","raw":"nihao","candidates":[{"text":"你","weight":1.0}],"chosen":"你"}]}"#;
        assert_eq!(parse_corpus(object).unwrap().cases.len(), 1);
        let line = r#"{"id":"b","scheme":"full","raw":"nihao","candidates":[{"text":"你","weight":1.0}],"chosen":"你"}"#;
        assert_eq!(parse_corpus(line).unwrap().cases.len(), 1);
    }
}
