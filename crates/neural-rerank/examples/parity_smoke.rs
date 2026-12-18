//! Release-gate smoke binary: loads a `.safetensors` model through the real `auri-neural-rerank`
//! runtime, scores JSON candidate sets read from stdin, and reports numerical parity plus real
//! load time, P50/P95/P99 scoring latency, model byte size, and Linux resident memory (RSS/HWM).
//!
//! Usage:
//!   cargo run --quiet --release --manifest-path crates/neural-rerank/Cargo.toml \
//!     --example parity_smoke -- --model path/to/model.safetensors [--bench-iters 3] < cases.json

use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Instant;

use auri_neural_rerank::SentenceModel;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct InputCase {
    #[serde(default)]
    id: String,
    #[serde(default)]
    context: String,
    candidates: Vec<String>,
}

#[derive(Serialize)]
struct OutputCase {
    id: String,
    scores: Vec<f32>,
}

#[derive(Serialize)]
struct LatencyStats {
    samples: usize,
    mean: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

#[derive(Serialize)]
struct RssStats {
    vm_rss_kb: Option<u64>,
    vm_hwm_kb: Option<u64>,
}

#[derive(Serialize)]
struct OutputReport {
    ok: bool,
    model_name: String,
    model_version: String,
    schema_version: String,
    min_runtime_version: String,
    precision: String,
    quantization_scheme: String,
    license: String,
    attribution: String,
    context_length: usize,
    model_bytes: usize,
    load_ms: f64,
    latency_ms: LatencyStats,
    rss_kb: RssStats,
    results: Vec<OutputCase>,
}

struct CliArgs {
    model: PathBuf,
    bench_iters: usize,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut model: Option<PathBuf> = None;
    let mut bench_iters: usize = 3;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--model" {
            let path = args
                .next()
                .ok_or_else(|| "--model requires a file path".to_string())?;
            model = Some(PathBuf::from(path));
        } else if let Some(rest) = arg.strip_prefix("--model=") {
            model = Some(PathBuf::from(rest));
        } else if arg == "--bench-iters" {
            let val = args
                .next()
                .ok_or_else(|| "--bench-iters requires an integer".to_string())?;
            bench_iters = val
                .parse::<usize>()
                .map_err(|_| format!("invalid --bench-iters value: {val}"))?
                .max(1);
        } else if let Some(rest) = arg.strip_prefix("--bench-iters=") {
            bench_iters = rest
                .parse::<usize>()
                .map_err(|_| format!("invalid --bench-iters value: {rest}"))?
                .max(1);
        }
    }
    let model = model.ok_or_else(|| {
        "usage: parity_smoke --model <path.safetensors> [--bench-iters N]".to_string()
    })?;
    Ok(CliArgs { model, bench_iters })
}

fn read_linux_rss_kb() -> RssStats {
    let mut vm_rss_kb = None;
    let mut vm_hwm_kb = None;
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                vm_rss_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                vm_hwm_kb = rest.split_whitespace().next().and_then(|v| v.parse().ok());
            }
        }
    }
    RssStats {
        vm_rss_kb,
        vm_hwm_kb,
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() {
    let cli = match parse_args() {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };

    let bytes = match std::fs::read(&cli.model) {
        Ok(data) => data,
        Err(err) => {
            eprintln!("error reading {}: {err}", cli.model.display());
            std::process::exit(1);
        }
    };
    let model_bytes = bytes.len();

    let load_start = Instant::now();
    let model = match SentenceModel::load(&bytes) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error loading {}: {err}", cli.model.display());
            std::process::exit(1);
        }
    };
    let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;

    let mut stdin_buf = String::new();
    if let Err(err) = io::stdin().read_to_string(&mut stdin_buf) {
        eprintln!("error reading stdin: {err}");
        std::process::exit(1);
    }

    let cases: Vec<InputCase> = if stdin_buf.trim().is_empty() {
        Vec::new()
    } else {
        match serde_json::from_str(&stdin_buf) {
            Ok(parsed) => parsed,
            Err(err) => {
                eprintln!("error parsing stdin JSON: {err}");
                std::process::exit(1);
            }
        }
    };

    // Pass 1: compute exact scores for numerical parity (also serves as cache warmup).
    let mut results = Vec::with_capacity(cases.len());
    for case in &cases {
        let refs: Vec<&str> = case.candidates.iter().map(String::as_str).collect();
        let scores = model.score(&case.context, &refs);
        results.push(OutputCase {
            id: case.id.clone(),
            scores,
        });
    }

    // Pass 2: measure steady-state per-case scoring latency across `bench_iters` rounds.
    let mut latencies_ms = Vec::with_capacity(cases.len() * cli.bench_iters);
    for _ in 0..cli.bench_iters {
        for case in &cases {
            let refs: Vec<&str> = case.candidates.iter().map(String::as_str).collect();
            let t0 = Instant::now();
            let _ = std::hint::black_box(model.score(&case.context, &refs));
            latencies_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let mean = if latencies_ms.is_empty() {
        0.0
    } else {
        latencies_ms.iter().sum::<f64>() / latencies_ms.len() as f64
    };
    let latency_ms = LatencyStats {
        samples: latencies_ms.len(),
        mean,
        p50: percentile(&latencies_ms, 0.50),
        p95: percentile(&latencies_ms, 0.95),
        p99: percentile(&latencies_ms, 0.99),
        max: latencies_ms.last().copied().unwrap_or(0.0),
    };
    let rss_kb = read_linux_rss_kb();

    let info = model.info();
    let report = OutputReport {
        ok: true,
        model_name: info.model_name.clone(),
        model_version: info.model_version.clone(),
        schema_version: info.schema_version.clone(),
        min_runtime_version: info.min_runtime_version.clone(),
        precision: info.precision.clone(),
        quantization_scheme: info.quantization_scheme.clone(),
        license: model.license().to_owned(),
        attribution: model.attribution().to_owned(),
        context_length: model.context_length(),
        model_bytes,
        load_ms,
        latency_ms,
        rss_kb,
        results,
    };

    match serde_json::to_string(&report) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("error serializing output: {err}");
            std::process::exit(1);
        }
    }
}
