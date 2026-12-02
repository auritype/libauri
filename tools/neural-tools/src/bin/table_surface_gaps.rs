//! Measure 4M mean-logprob gaps for Wubi exact multi-char surface rerank.
//!
//! Deadband calibration only needs character surfaces + left context — not the
//! Wubi code that produced the pair. Pick pairs where the second surface should
//! clearly win under the given context, plus a few noise pairs that should not
//! swap.
//!
//! ```bash
//! cd runtime
//! cargo run --release --offline -p auri-neural-tools --bin table_surface_gaps -- \
//!   --model /usr/share/auritype/models/auri-rerank-4m.safetensors
//! ```

use std::path::PathBuf;

use auri_neural::FourMProvider;

struct Case {
    label: &'static str,
    context: &'static str,
    /// Frequency-first (or baseline) surface.
    ahead: &'static str,
    /// Surface that should rank higher under `context` when `expect_swap`.
    behind: &'static str,
    expect_swap: bool,
}

/// Hand-picked character-surface pairs. Codes are irrelevant to the scorer.
const CASES: &[Case] = &[
    Case {
        label: "weather-good",
        context: "今天天气",
        ahead: "很坏",
        behind: "很好",
        expect_swap: true,
    },
    Case {
        label: "china-people",
        context: "中国",
        ahead: "人名",
        behind: "人民",
        expect_swap: true,
    },
    Case {
        label: "input-method",
        context: "汉字输入",
        ahead: "防蚊",
        behind: "方法",
        expect_swap: true,
    },
    Case {
        label: "we-together",
        context: "我们",
        ahead: "一气",
        behind: "一起",
        expect_swap: true,
    },
    // Model prefers 开始 here (measured negative delta); keep as non-swap.
    Case {
        label: "work-already-start",
        context: "今天的工作已经",
        ahead: "开始",
        behind: "完成",
        expect_swap: false,
    },
    // Noise: small positive gap that must stay inside the deadband.
    Case {
        label: "noise-near",
        context: "他",
        ahead: "说道",
        behind: "说话",
        expect_swap: false,
    },
    Case {
        label: "noise-emptyish",
        context: "的",
        ahead: "东西",
        behind: "事项",
        expect_swap: false,
    },
];

fn main() {
    let model = parse_model();
    let mut provider = FourMProvider::load(&model, "auri-rerank-4m")
        .unwrap_or_else(|e| panic!("load {}: {e}", model.display()));

    println!("model={}", model.display());
    println!("label\tcontext\tahead\tbehind\tscore_ahead\tscore_behind\tdelta\tknows\texpect_swap");

    let mut swap_deltas = Vec::new();
    let mut noise_abs = Vec::new();

    for case in CASES {
        let knows = provider.knows_all(case.ahead) && provider.knows_all(case.behind);
        let scores = provider.log_probabilities(case.context, &[case.ahead, case.behind]);
        let (sa, sb) = (scores[0], scores[1]);
        let delta = sb - sa;
        println!(
            "{}\t{}\t{}\t{}\t{sa:.6}\t{sb:.6}\t{delta:.6}\t{knows}\t{}",
            case.label, case.context, case.ahead, case.behind, case.expect_swap
        );
        if !knows {
            eprintln!("WARN: {} has out-of-vocab chars; skip for deadband", case.label);
            continue;
        }
        if case.expect_swap {
            swap_deltas.push((case.label, delta));
        } else if delta > 0.0 {
            // Only positive noise can cause an unwanted promotion.
            noise_abs.push((case.label, delta));
        }
    }

    let positive: Vec<_> = swap_deltas
        .iter()
        .copied()
        .filter(|(_, d)| *d > 0.0)
        .collect();
    println!();
    if positive.is_empty() {
        println!("RESULT: no stable positive swap gap; keep TABLE_SURFACE_DEADBAND = 0");
        return;
    }
    let min_swap = positive
        .iter()
        .map(|(_, d)| *d)
        .fold(f32::INFINITY, f32::min);
    let max_noise = noise_abs
        .iter()
        .map(|(_, d)| *d)
        .fold(0.0_f32, f32::max);
    // Midpoint between largest unwanted promotion and smallest clear swap.
    let suggested = if max_noise > 0.0 && max_noise < min_swap {
        (max_noise + min_swap) * 0.5
    } else {
        min_swap * 0.5
    };
    println!("positive_swaps={positive:?}");
    println!("min_swap_delta={min_swap:.6}");
    println!("max_positive_noise={max_noise:.6}");
    println!("suggested_deadband={suggested:.6}");
    if suggested <= 0.0 || suggested >= min_swap {
        println!("RESULT: cannot separate swap from noise; keep deadband = 0");
    } else {
        println!(
            "RESULT: set TABLE_SURFACE_DEADBAND ≈ {suggested:.4} (shipped constant may round)"
        );
    }
}

fn parse_model() -> PathBuf {
    let mut model = std::env::var("AURI_4M_MODEL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from("/usr/share/auritype/models/auri-rerank-4m.safetensors")
        });
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--model" => {
                model = it
                    .next()
                    .expect("--model needs a path")
                    .into();
            }
            other => panic!("unknown argument {other}"),
        }
    }
    model
}
