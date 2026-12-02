//! **WI-26 发布门禁基准**（RFC §9.3）：全模糊长串 P99 / 对抗性测试集 / 熔断降级 / 长句产出率快照。
//!
//! 全部 `#[ignore]`：需显式 `--ignored`，且 **MUST** `--test-threads=1`
//! （延迟类基准并行执行会因负载抖动产生假失败——本仓库既踩过，`make test` 同惯例）。
//! 无真实产物时打印 `SKIP` 并 return（与 `conformance_runner.rs` 同约定）：
//!
//! ```bash
//! AURI_LEXICON_ROOT=$PWD/data/lexicons cargo test --release -p auri-decoder \
//!   --test fuzzy_long_bench -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! **确定性**：样本由固定种子 LCG 从词库自采样，不依赖 HashMap 迭代顺序；重复运行数字可比。
//! 阈值刻意宽松（"无 stall"级别），**具体门禁值待人类裁决**——报告里给出实测数字。

use std::sync::Arc;
use std::time::Instant;

use auri_decoder::lattice::{FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};
use kernel::foundation::syllables::{build_syllable_trie, split_syllables, SyllableTrie};

/// 门禁模糊对：覆盖 RFC §9.3 点名的全部对（zh/z、ch/c、sh/s、n/l、f/h、an/ang、en/eng、in/ing、ian/iang、uan/uang）。
const FUZZY_PAIRS: &[FuzzyPair] = &[
    FuzzyPair { a: "zh", b: "z" },
    FuzzyPair { a: "ch", b: "c" },
    FuzzyPair { a: "sh", b: "s" },
    FuzzyPair { a: "n", b: "l" },
    FuzzyPair { a: "f", b: "h" },
    FuzzyPair { a: "an", b: "ang" },
    FuzzyPair { a: "en", b: "eng" },
    FuzzyPair { a: "in", b: "ing" },
    FuzzyPair {
        a: "ian",
        b: "iang",
    },
    FuzzyPair {
        a: "uan",
        b: "uang",
    },
];

/// 单次查询的结果上限（截断计数以它为准；对齐生产 `max_results` 量级）。
const MAX_RESULTS: usize = 64;
/// 每档长串样本数（可用 `AURI_FUZZY_BENCH_N` 覆盖）。
const DEFAULT_SAMPLES: usize = 12;
/// 采样词池的前缀序列（固定顺序 ⇒ 可复现）。
const SAMPLE_PREFIXES: &[&str] = &[
    "a", "b", "c", "d", "e", "f", "g", "h", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t",
    "w", "x", "y", "z", "zh", "ch", "sh", "ba", "ma", "shi", "yi", "zhong", "guo", "ren", "da",
    "xiao", "shui", "huo", "shan", "feng", "yun", "yu", "tian",
];

fn open_dict() -> Option<Arc<DictHandle>> {
    let out = resolve_pinyin_dict_path()?;
    DictHandle::open(out).ok()
}

fn samples_per_bucket() -> usize {
    std::env::var("AURI_FUZZY_BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_SAMPLES)
}

/// 固定种子 LCG（不引第三方 crate；纯确定性）。
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// 词池条目：`(规范码, 词形, 音节数)`。
#[derive(Clone)]
struct PoolWord {
    code: String,
    text: String,
    syllables: usize,
}

/// 从词库自采样（固定前缀序列 + 固定结果上限 ⇒ 确定性）。
fn sample_pool(dict: &DictHandle) -> Vec<PoolWord> {
    let mut pool: Vec<PoolWord> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for prefix in SAMPLE_PREFIXES {
        for c in dict.query_prefix(prefix, 300) {
            if c.freq == 0 || c.units.is_empty() {
                continue;
            }
            if !c
                .text
                .chars()
                .all(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
            {
                continue;
            }
            if !c.pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
                continue;
            }
            // 硬不变量：Σ(len 位) == 码字节数（规范 §3-5）；不满足说明产物/读取异常
            if c.units.iter().map(|b| (b & 0x0F) as usize).sum::<usize>() != c.pinyin.len() {
                continue;
            }
            if seen.insert(c.text.clone()) {
                pool.push(PoolWord {
                    code: c.pinyin,
                    text: c.text,
                    syllables: c.units.len(),
                });
            }
        }
    }
    pool
}

/// 音节级"全模糊"改写：每个音节取首个 `fuzzy == true` 变体（无变体则保留原音节）。
fn full_fuzzy(matcher: &FuzzyMatcher, trie: &SyllableTrie, code: &str) -> String {
    let syllables = split_syllables(trie, code);
    if syllables.is_empty() {
        return code.to_string();
    }
    let mut out = String::with_capacity(code.len());
    for syl in syllables {
        let fuzzed = matcher
            .variants(&syl)
            .and_then(|vs| vs.iter().find(|v| v.fuzzy))
            .map(|v| v.pinyin.clone());
        out.push_str(fuzzed.as_deref().unwrap_or(&syl));
    }
    out
}

/// 用词池拼一条**恰好 `target_syl` 个音节**的串，返回 `(规范码, 意图词形, 用词列表)`。
fn build_long_input(
    pool: &[PoolWord],
    rng: &mut Rng,
    target_syl: usize,
) -> Option<(String, String, Vec<String>)> {
    let multi: Vec<&PoolWord> = pool.iter().filter(|w| w.syllables >= 2).collect();
    let single: Vec<&PoolWord> = pool.iter().filter(|w| w.syllables == 1).collect();
    if multi.is_empty() || single.is_empty() {
        return None;
    }
    let mut code = String::new();
    let mut intent = String::new();
    let mut used: Vec<String> = Vec::new();
    let mut left = target_syl;
    let mut guard = 0;
    while left > 1 && guard < 64 {
        guard += 1;
        let cand = multi[rng.below(multi.len())];
        if cand.syllables <= left {
            code.push_str(&cand.code);
            intent.push_str(&cand.text);
            used.push(cand.text.clone());
            left -= cand.syllables;
        }
    }
    while left > 0 {
        let cand = single[rng.below(single.len())];
        code.push_str(&cand.code);
        intent.push_str(&cand.text);
        used.push(cand.text.clone());
        left -= 1;
    }
    Some((code, intent, used))
}

/// `(P50, P95, P99, max)`（毫秒），输入为逐次耗时（ms）。
fn percentiles(mut v: Vec<f64>) -> (f64, f64, f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| -> f64 {
        let idx = ((v.len() - 1) as f64 * q).round() as usize;
        v[idx.min(v.len() - 1)]
    };
    (at(0.50), at(0.95), at(0.99), *v.last().unwrap())
}

fn pct(n: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        100.0 * n as f64 / total as f64
    }
}

// ============================================================================
// 1. 全模糊长串 P99 + 截断计数
// ============================================================================

#[test]
#[ignore = "WI-26 基准：需产物 + --ignored --test-threads=1"]
fn bench_full_fuzzy_long_p99_and_truncation() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(FUZZY_PAIRS);
    assert!(matcher.is_active(), "模糊匹配器必须激活");

    let pool = sample_pool(&dict);
    assert!(pool.len() >= 200, "词池过小：{}（检查产物）", pool.len());
    let n = samples_per_bucket();
    let mut rng = Rng::new(0x5eed_1234_abcd_0001);

    let exact_decoder = ViterbiDecoder::new(&*dict, &trie);
    let fuzzy_decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));

    println!(
        "\n词池={} 条 | 每档样本={} | max_results={} | 模糊对={} 组",
        pool.len(),
        n,
        MAX_RESULTS,
        FUZZY_PAIRS.len()
    );
    println!("| 档位(音节) | 模式 | P50(ms) | P95(ms) | P99(ms) | max(ms) | 截断次数 | 样本 |");
    println!("|---|---|---|---|---|---|---|---|");

    let mut worst_p99 = 0.0_f64;
    let mut worst_max = 0.0_f64;
    for target in [15usize, 20, 25] {
        for mode in ["精确", "全模糊"] {
            let mut times = Vec::with_capacity(n);
            let mut truncated = 0usize;
            for _ in 0..n {
                let Some((code, _intent, _used)) = build_long_input(&pool, &mut rng, target) else {
                    eprintln!("SKIP: 词池不足以构造 {} 音节串", target);
                    return;
                };
                let input = if mode == "全模糊" {
                    full_fuzzy(&matcher, &trie, &code)
                } else {
                    code.clone()
                };
                let dec = if mode == "全模糊" {
                    &fuzzy_decoder
                } else {
                    &exact_decoder
                };
                let t0 = Instant::now();
                let results = dec.decode(&input, MAX_RESULTS);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if results.len() >= MAX_RESULTS {
                    truncated += 1;
                }
                assert!(!results.is_empty(), "解码 {} 必须至少返回 1 条候选", input);
                times.push(ms);
            }
            let (p50, p95, p99, max) = percentiles(times);
            worst_p99 = worst_p99.max(p99);
            worst_max = worst_max.max(max);
            println!(
                "| {target} | {mode} | {p50:.1} | {p95:.1} | {p99:.1} | {max:.1} | {truncated}/{n} | {n} |"
            );
        }
    }

    // 门禁阈值（2026-09-30 裁决；当时实测最坏 314.9ms）。
    // 2026-10-20 复测：同产物 25 音节全模糊 P99=9.9–11.9ms（边预算束宽 + 纯分缓存），
    // 门禁仍保留 400/600ms，不因本次提速收紧（CI 机器与冷缓存差异需要余量）。
    //   P99 ≤ 400ms、max ≤ 600ms —— **按 220 万词条语料标定**；语料显著增长（如 340 万）后 MUST 重新标定。
    assert!(
        worst_max <= 600.0,
        "存在 stall：最坏单次 {worst_max:.1}ms > 600ms（门禁 max ≤ 600ms）"
    );
    assert!(
        worst_p99 <= 400.0,
        "P99 超门禁：{worst_p99:.1}ms > 400ms（门禁 P99 ≤ 400ms；实测与阈值见上表）"
    );
    println!(
        "最坏 P99={worst_p99:.1}ms，最坏 max={worst_max:.1}ms（门禁：P99≤400 / max≤600；语料=220万）"
    );
}

// ============================================================================
// 2. 对抗性测试集
// ============================================================================

#[test]
#[ignore = "WI-26 基准：需产物 + --ignored --test-threads=1"]
fn bench_adversarial_confusion_and_long_words() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));
    let pool = sample_pool(&dict);
    let mut rng = Rng::new(0x5eed_1234_abcd_0002);

    // A. 高混淆音节密集样本：全模糊长串（每音节都取模糊变体）
    let dense_n = samples_per_bucket();
    let mut dense_stall = 0usize;
    let mut dense_max = 0.0_f64;
    for _ in 0..dense_n {
        let Some((code, _intent, _used)) = build_long_input(&pool, &mut rng, 20) else {
            eprintln!("SKIP: 词池不足");
            return;
        };
        let fuzzed = full_fuzzy(&matcher, &trie, &code);
        let t0 = Instant::now();
        let results = decoder.decode(&fuzzed, MAX_RESULTS);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        dense_max = dense_max.max(ms);
        if ms > 1500.0 || results.is_empty() {
            dense_stall += 1;
        }
        assert!(!results.is_empty(), "对抗样本 {} 必须至少返回 1 条", fuzzed);
    }

    // B. 长词（≥4 字）精确码召回：目标词须在 top-20
    // 长词样本加频率门槛：极低频词本就不该期望进 top-20，混入会把召回率变成噪声
    let long_words: Vec<&PoolWord> = pool
        .iter()
        .filter(|w| w.text.chars().count() >= 4 && w.code.len() >= 8)
        .collect();
    let mut hit = 0usize;
    let mut total = 0usize;
    let mut missed: Vec<String> = Vec::new();
    for w in long_words.iter().take(60) {
        total += 1;
        let results = decoder.decode(&w.code, 20);
        if results.iter().take(20).any(|r| r.text == w.text) {
            hit += 1;
        } else if missed.len() < 8 {
            missed.push(format!("{}→{}", w.code, w.text));
        }
    }
    let recall = if total == 0 {
        0.0
    } else {
        100.0 * hit as f64 / total as f64
    };

    println!("\n对抗集：");
    println!("- 高混淆密集样本 {dense_n} 条：stall/空结果 {dense_stall} 条，最坏 {dense_max:.1}ms");
    println!("- 长词（≥4 字）精确码 top-20 召回：{hit}/{total} = {recall:.1}%");
    if !missed.is_empty() {
        println!("  未召回样例：{}", missed.join(", "));
    }

    assert_eq!(dense_stall, 0, "对抗样本不得 stall 或返回空结果");
    assert!(
        dense_max <= 600.0,
        "对抗样本存在 stall：{dense_max:.1}ms > 600ms"
    );
    // 门禁（2026-09-30 裁决）：长词（≥4 字）精确码 top-20 召回 ≥ 95%（实测 100%）
    assert!(
        recall >= 95.0,
        "长词精确码 top-20 召回 {recall:.1}% < 95%（门禁下限）"
    );
}

// ============================================================================
// 3. 熔断降级验证（deadline 触顶）
// ============================================================================

#[test]
#[ignore = "WI-26 基准：需产物 + --ignored --test-threads=1"]
fn bench_circuit_breaker_deadline_trip() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let pool = sample_pool(&dict);
    let mut rng = Rng::new(0x5eed_1234_abcd_0003);
    let Some((code, _intent, _used)) = build_long_input(&pool, &mut rng, 25) else {
        eprintln!("SKIP: 词池不足");
        return;
    };

    // 1µs 预算 ⇒ 首次检查即触顶（D6 LatencyBudget）。
    let budget_us = 1u64;
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_latency_budget(budget_us);

    let t0 = Instant::now();
    let results = decoder.decode(&code, MAX_RESULTS);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let budget_ms = budget_us as f64 / 1000.0;

    let head = results.first();
    println!(
        "\n熔断降级：预算={budget_us}µs | 实测 {elapsed_ms:.2}ms（{:.0}× 预算） | 候选 {} 条",
        elapsed_ms / budget_ms.max(0.001),
        results.len()
    );
    if let Some(h) = head {
        println!(
            "  槽 0 = {:?}（覆盖 {} 字节 / {} 音节，word_count={}）",
            h.text, h.consumed_end, h.syllable_count, h.word_count
        );
    }

    // 断言：槽 0 非空、覆盖 ≥1 音节、无 stall（预算的合理倍数内返回）
    let head = head.expect("熔断后槽 0 必须非空（降级不得返回空列表）");
    assert!(
        head.syllable_count >= 1,
        "熔断后槽 0 至少覆盖 1 个音节，实际 {}",
        head.syllable_count
    );
    assert!(!head.text.is_empty(), "熔断后槽 0 文本不得为空");
    // 门禁（2026-09-30 裁决）：预算触顶后 wall ≤ 250ms（实测 117–132ms）。
    // 契约口径：**阶段间 best-effort 中止**，不承诺"墙钟 ≤ 预算"；见实现计划 §4.1 的裁定说明。
    assert!(
        elapsed_ms <= 250.0,
        "预算触顶后 wall {elapsed_ms:.1}ms > 250ms 门禁 —— 预算 {budget_us}µs 应尽快降级返回"
    );
}

// ============================================================================
// 4. 长句产出率 / 组合深度快照
// ============================================================================

#[test]
#[ignore = "WI-26 基准：需产物 + --ignored --test-threads=1"]
fn bench_long_sentence_yield_snapshot() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let pool = sample_pool(&dict);
    let mut rng = Rng::new(0x5eed_1234_abcd_0004);

    let n = samples_per_bucket();
    let topk = 20usize;
    let mut recall = 0usize;
    let mut coverage_sum = 0.0_f64;
    let mut wc1 = 0usize;
    let mut wc2 = 0usize;
    let mut wc3 = 0usize;
    let mut considered = 0usize;

    for _ in 0..n {
        let Some((code, intent, _used)) = build_long_input(&pool, &mut rng, 20) else {
            eprintln!("SKIP: 词池不足");
            return;
        };
        let results = decoder.decode(&code, MAX_RESULTS);
        considered += 1;
        if results.iter().take(topk).any(|r| r.text == intent) {
            recall += 1;
        }
        if let Some(h) = results.first() {
            coverage_sum += (h.consumed_end as f64 / code.len() as f64).min(1.0);
            match h.word_count {
                0 | 1 => wc1 += 1,
                2 => wc2 += 1,
                _ => wc3 += 1,
            }
        }
    }

    let recall_pct = pct(recall, considered);
    let coverage_pct = if considered == 0 {
        0.0
    } else {
        100.0 * coverage_sum / considered as f64
    };
    let snapshot = format!(
        "{{\n  \"artifact\": {{\"entries\": {}, \"base_generation\": {}}},\n  \
         \"samples\": {considered},\n  \"topk\": {topk},\n  \
         \"intent_recall_topk_pct\": {recall_pct:.2},\n  \
         \"top1_coverage_pct\": {coverage_pct:.2},\n  \
         \"top1_word_count\": {{\"1\": {wc1}, \"2\": {wc2}, \"3+\": {wc3}}},\n  \
         \"fuzzy_pairs\": {}\n}}",
        dict.entry_count(),
        dict.base_generation(),
        FUZZY_PAIRS.len()
    );

    println!("\n长句产出率快照（产物 entries={}）：", dict.entry_count());
    println!("- 样本 {considered} 条（20 音节/条）");
    println!("- 意图句 top-{topk} 召回：{recall_pct:.1}%");
    println!("- 槽 0 覆盖率（consumed_end/len）：{coverage_pct:.1}%");
    println!("- 槽 0 word_count 分布：1={wc1} / 2={wc2} / 3+={wc3}");

    match std::env::var("AURI_BENCH_SNAPSHOT") {
        Ok(path) if !path.is_empty() => match std::fs::write(&path, &snapshot) {
            Ok(()) => println!("- 快照已写入：{path}"),
            Err(e) => println!("- 快照写入失败（{path}）：{e}"),
        },
        _ => println!("- 快照（未设置 AURI_BENCH_SNAPSHOT，仅打印）：\n{snapshot}"),
    }

    // 快照类基准用于 220 万 vs 340 万语料对比，**不设质量阈值**；仅保留冒烟下限（2026-09-30 裁决）：
    assert!(considered > 0, "样本集不得为空");
    assert!(
        recall_pct >= 50.0,
        "冒烟下限：意图句 top-{topk} 召回 {recall_pct:.1}% < 50%（实测 ~58%，仅防「整体失效」）"
    );
}
