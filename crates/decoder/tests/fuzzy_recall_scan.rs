//! **WI-30：模糊音整词召回的量化测量**（只测量，**不改生产默认值**）
//!
//! 背景：显示层（`reading` 回填）已完成，但实测发现默认模糊惩罚 `δ_fuzzy = -2.5` 下
//! `zongguo`(zh↔z) 的结果里**根本没有**「中国」——**召回**才是瓶颈。
//!
//! 机制（`lattice.rs`）：模糊边**仅对单音节跨度展开**（`span_syllables == 1`，:1121），
//! 且惩罚**按每条模糊边施加**：`raw = unigram_log_prob(freq) + context_bonus(text) + fc.penalty`（:1145）。
//! ⇒ 多音节模糊词经"逐音节模糊边 + 组合"抵达，需付 **N × δ**，被压出视窗。
//!
//! 本用例对 δ ∈ {−2.5 … 0.0} 扫描，测三组指标：
//! 1. **整词召回**：探针目标是否出现、位次、`word_count`、`reading` 是否正确；
//! 2. **噪声**：结果总数、top-20 中"与目标无共享汉字的长拼接"占比、"组合但命中整词行"的候选数；
//! 3. **代价**：P50/P95/P99 延迟。
//!
//! 运行（需真实产物；`--test-threads=1`）：
//! ```bash
//! AURI_LEXICON_ROOT=$PWD/data/lexiconsb \
//!   cargo test --release -p auri-decoder --test fuzzy_recall_scan -- --ignored --nocapture --test-threads=1
//! ```

use std::sync::Arc;
use std::time::Instant;

use auri_decoder::lattice::{FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};

/// 一条探针：目标词 + 规范码 + 音节表 + 要被模糊化的音节下标 + 所属模糊对（便于归因）。
struct Probe {
    target: &'static str,
    code: &'static str,
    syllables: &'static [&'static str],
    fuzzy_idx: usize,
    pair: &'static str,
}

/// 10 条探针覆盖 `DEFAULT_FUZZY_PAIRS` 的 10 组（每条只模糊化**一个**音节，贴近真实输入）。
const PROBES: &[Probe] = &[
    Probe {
        target: "中国",
        code: "zhongguo",
        syllables: &["zhong", "guo"],
        fuzzy_idx: 0,
        pair: "zh↔z",
    },
    Probe {
        target: "长城",
        code: "changcheng",
        syllables: &["chang", "cheng"],
        fuzzy_idx: 0,
        pair: "ch↔c",
    },
    Probe {
        target: "时间",
        code: "shijian",
        syllables: &["shi", "jian"],
        fuzzy_idx: 0,
        pair: "sh↔s",
    },
    Probe {
        target: "你好",
        code: "nihao",
        syllables: &["ni", "hao"],
        fuzzy_idx: 0,
        pair: "n↔l",
    },
    Probe {
        target: "飞机",
        code: "feiji",
        syllables: &["fei", "ji"],
        fuzzy_idx: 0,
        pair: "f↔h",
    },
    Probe {
        target: "上海",
        code: "shanghai",
        syllables: &["shang", "hai"],
        fuzzy_idx: 0,
        pair: "an↔ang",
    },
    Probe {
        target: "生活",
        code: "shenghuo",
        syllables: &["sheng", "huo"],
        fuzzy_idx: 0,
        pair: "en↔eng",
    },
    Probe {
        target: "北京",
        code: "beijing",
        syllables: &["bei", "jing"],
        fuzzy_idx: 1,
        pair: "in↔ing",
    },
    Probe {
        target: "想法",
        code: "xiangfa",
        syllables: &["xiang", "fa"],
        fuzzy_idx: 0,
        pair: "ian↔iang",
    },
    Probe {
        target: "光明",
        code: "guangming",
        syllables: &["guang", "ming"],
        fuzzy_idx: 0,
        pair: "uan↔uang",
    },
];

const DELTAS: &[f64] = &[-2.5, -2.0, -1.5, -1.0, -0.5, 0.0];
const MAX_RESULTS: usize = 100;
const TOPN_NOISE: usize = 20;

fn open_dict() -> Option<Arc<DictHandle>> {
    let dir = resolve_pinyin_dict_path()?;
    Some(DictHandle::open(&dir).expect("open dict"))
}

/// 由音节表构造模糊输入：把 `fuzzy_idx` 处的音节替换为其**第一个 `fuzzy == true` 变体**。
fn fuzzy_input(m: &FuzzyMatcher, p: &Probe) -> Option<String> {
    let mut out = String::new();
    for (i, syl) in p.syllables.iter().enumerate() {
        if i == p.fuzzy_idx {
            let v = m.variants(syl)?.iter().find(|v| v.fuzzy)?;
            out.push_str(&v.pinyin);
        } else {
            out.push_str(syl);
        }
    }
    (out != p.code).then_some(out)
}

/// 目标词是否在库中（以规范码精确查询，逐字节比较文本）。返回词频。
fn target_freq(dict: &DictHandle, p: &Probe) -> Option<u16> {
    dict.query_exact(p.code, 8)
        .into_iter()
        .find(|c| c.text == p.target && c.pinyin == p.code)
        .map(|c| c.freq)
}

fn pct(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = (((sorted.len() - 1) as f64) * q).round() as usize;
    sorted[idx]
}

fn shares_char(a: &str, b: &str) -> bool {
    a.chars().any(|c| b.contains(c))
}

#[test]
#[ignore = "WI-30 测量：需真实产物 + --ignored --test-threads=1"]
fn fuzzy_recall_delta_scan() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie: SyllableTrie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);

    // ── 0. 探针核实：目标词必须在库中（否则测量无意义） ──
    println!("\n=== [0] 探针核实（目标词 = 规范码精确命中）===");
    let mut live: Vec<(&Probe, String, u16)> = Vec::new();
    for p in PROBES {
        let input = match fuzzy_input(&matcher, p) {
            Some(s) => s,
            None => {
                println!("  ✗ {:<4} {} 无模糊变体，跳过", p.target, p.code);
                continue;
            }
        };
        match target_freq(&dict, p) {
            Some(f) => {
                println!(
                    "  ✓ {:<4} {:<11} freq={:<6} → 模糊输入 {:<11} ({})",
                    p.target, p.code, f, input, p.pair
                );
                live.push((p, input, f));
            }
            None => println!("  ✗ {:<4} {:<11} 不在库中，跳过", p.target, p.code),
        }
    }
    assert!(!live.is_empty(), "探针全部失效，测量无意义");

    // ── 1..3. δ 扫描 ──
    struct Row {
        delta: f64,
        recall20: usize,
        recall100: usize,
        junk_ratio: f64,
        composed_whole: usize,
        p50: f64,
        p95: f64,
        p99: f64,
        target_rows: Vec<(String, Option<usize>, usize, Option<String>)>, // (目标, 位次, wc, reading)
    }
    let mut rows: Vec<Row> = Vec::new();

    for &delta in DELTAS {
        let decoder = ViterbiDecoder::new(&*dict, &trie)
            .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, delta));
        let mut recall20 = 0usize;
        let mut recall100 = 0usize;
        let mut junk_top = 0usize;
        let mut junk_den = 0usize;
        let mut composed_whole = 0usize;
        let mut lat: Vec<f64> = Vec::new();
        let mut target_rows = Vec::new();

        for (p, input, _freq) in &live {
            let t0 = Instant::now();
            let results = decoder.decode(input, MAX_RESULTS);
            lat.push(t0.elapsed().as_secs_f64() * 1000.0);

            let pos = results.iter().position(|r| r.text == p.target);
            if let Some(i) = pos {
                if i < TOPN_NOISE {
                    recall20 += 1;
                }
                recall100 += 1;
                let r = &results[i];
                target_rows.push((
                    p.target.to_string(),
                    Some(i),
                    r.word_count,
                    r.reading.clone(),
                ));
            } else {
                target_rows.push((p.target.to_string(), None, 0, None));
            }

            // 噪声代理：top-20 内"多字、多词拼接、且与目标无共享汉字"的候选
            for r in results.iter().take(TOPN_NOISE) {
                junk_den += 1;
                if r.word_count >= 2
                    && r.text.chars().count() >= 3
                    && !shares_char(&r.text, p.target)
                {
                    junk_top += 1;
                }
            }
            // 方案 (b) 的相关面：**组合路径但命中了整词行**（reading 非空 ⇔ 文本+规范化拼音 == 某整词行）
            composed_whole += results
                .iter()
                .filter(|r| r.word_count >= 2 && r.reading.is_some())
                .count();
        }

        lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
        rows.push(Row {
            delta,
            recall20,
            recall100,
            junk_ratio: if junk_den == 0 {
                0.0
            } else {
                junk_top as f64 / junk_den as f64
            },
            composed_whole,
            p50: pct(&lat, 0.50),
            p95: pct(&lat, 0.95),
            p99: pct(&lat, 0.99),
            target_rows,
        });
    }

    let n = live.len();
    println!("\n=== [1..3] δ 扫描（n={n} 探针，max_results={MAX_RESULTS}）===");
    println!(
        "| δ_fuzzy | 召回@20 | 召回@100 | 位次(中位) | 噪声占比(top20) | 组合整词候选数 | P50 | P95 | P99 |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for r in &rows {
        let mut poses: Vec<usize> = r.target_rows.iter().filter_map(|t| t.1).collect();
        poses.sort_unstable();
        let med = if poses.is_empty() {
            "—".to_string()
        } else {
            format!("{}", poses[poses.len() / 2])
        };
        println!(
            "| {:.1} | {}/{} | {}/{} | {} | {:.1}% | {} | {:.1}ms | {:.1}ms | {:.1}ms |",
            r.delta,
            r.recall20,
            n,
            r.recall100,
            n,
            med,
            r.junk_ratio * 100.0,
            r.composed_whole,
            r.p50,
            r.p95,
            r.p99
        );
    }

    // ── 逐探针明细（只打印"目标曾被召回"或"δ=0 仍无"的关键行，避免刷屏） ──
    println!("\n=== 逐探针位次矩阵（列 = δ，值 = 目标首次出现的位次；“—”=未出现）===");
    print!("| 目标 | 模糊对 |");
    for r in &rows {
        print!(" δ={:.1} |", r.delta);
    }
    println!();
    println!("|---|---|{}", "---|".repeat(rows.len()));
    for (i, (p, input, _)) in live.iter().enumerate() {
        print!("| {} ({}) | {} |", p.target, input, p.pair);
        for r in &rows {
            match r.target_rows[i].1 {
                Some(pos) => print!(" {pos} |"),
                None => print!(" — |"),
            }
        }
        println!();
    }

    // ── 目标被召回时的 wc / reading（验证"召回后显示层是否已正确"） ──
    println!("\n=== 被召回时的 word_count 与 reading（抽 δ=−2.5 与 δ=0.0）===");
    for r in rows.iter().filter(|r| r.delta == -2.5 || r.delta == 0.0) {
        println!("  δ={:.1}:", r.delta);
        for (t, pos, wc, reading) in &r.target_rows {
            match pos {
                Some(i) => println!(
                    "    {t}: pos={i} wc={wc} reading={:?}",
                    reading.as_deref().unwrap_or("<空>")
                ),
                None => println!("    {t}: 未出现"),
            }
        }
    }

    // ── 4. 精确输入参照（可达上界）：同一目标词在**精确码**下的位次与 wc ──
    println!("\n=== [4] 精确输入参照（同词精确码的位次 = 该词的可达上界）===");
    let exact_decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, DELTAS[0]));
    let mut exact_rows: Vec<(String, Option<usize>, usize, Option<String>)> = Vec::new();
    for (p, _input, _f) in &live {
        let results = exact_decoder.decode(p.code, MAX_RESULTS);
        let pos = results.iter().position(|r| r.text == p.target);
        let (wc, reading) = match pos {
            Some(i) => (results[i].word_count, results[i].reading.clone()),
            None => (0, None),
        };
        println!(
            "  {:<4} {:<11} 精确码 pos={:?} wc={} reading={:?}",
            p.target,
            p.code,
            pos,
            wc,
            reading.as_deref().unwrap_or("<空>")
        );
        exact_rows.push((p.target.to_string(), pos, wc, reading));
    }

    // ── 5. 噪声指标（两条更清晰的代理，替代先前过弱的"无共享汉字"判据）──
    println!("\n=== [5] 噪声代理（top-20 构成）===");
    println!("| δ_fuzzy | top20 内 wc≥2 条数(均) | top20 内与目标共享汉字条数(均) |");
    println!("|---|---|---|");
    for &delta in DELTAS {
        let decoder = ViterbiDecoder::new(&*dict, &trie)
            .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, delta));
        let mut wc2 = 0usize;
        let mut shared = 0usize;
        for (p, input, _f) in &live {
            let results = decoder.decode(input, MAX_RESULTS);
            for r in results.iter().take(TOPN_NOISE) {
                if r.word_count >= 2 {
                    wc2 += 1;
                }
                if shares_char(&r.text, p.target) {
                    shared += 1;
                }
            }
        }
        println!(
            "| {:.1} | {:.1} | {:.1} |",
            delta,
            wc2 as f64 / n as f64,
            shared as f64 / n as f64
        );
    }

    // ── 汇总判据（宽松；测量不设门禁） ──
    let at_default = rows.iter().find(|r| r.delta == -2.5).expect("δ=-2.5 行");
    let at_zero = rows.iter().find(|r| r.delta == 0.0).expect("δ=0.0 行");
    println!("\n=== 结论要点 ===");
    println!(
        "  默认 δ=-2.5：整词召回 @20 = {}/{n}，@100 = {}/{}；δ=0.0：@20 = {}/{n}，@100 = {}/{}",
        at_default.recall20, at_default.recall100, n, at_zero.recall20, at_zero.recall100, n
    );
    println!(
        "  噪声占比：δ=-2.5 {:.1}% → δ=0.0 {:.1}%；P99 延迟：{:.1}ms → {:.1}ms",
        at_default.junk_ratio * 100.0,
        at_zero.junk_ratio * 100.0,
        at_default.p99,
        at_zero.p99
    );
    println!(
        "  “组合但命中整词行”候选总数（方案 (b) 相关面）：δ=-2.5 {} → δ=0.0 {}",
        at_default.composed_whole, at_zero.composed_whole
    );

    assert!(rows.iter().all(|r| r.p99 < 2000.0), "存在 stall 级延迟");
}
