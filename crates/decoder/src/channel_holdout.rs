//! 信道代价矩阵 holdout：自包含夹具词典上的排序/召回约束。
//!
//! 文件格式见仓库 `runtime/crates/decoder/tests/fixtures/channel-cost-v1.holdout.tsv`。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use auri_lexical::dict_handle::DictHandle;
use auri_lexical::LexEntry;
use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};

use crate::channel::PhoneticCostMatrix;
use crate::lattice::{FuzzyDecodeConfig, ViterbiDecoder};

/// 一条 holdout 约束。
#[derive(Debug, Clone)]
pub enum HoldoutCase {
    /// 精确词必须排在模糊词之前，且分差 ≥ margin。
    Rank {
        pinyin: String,
        exact: String,
        exact_freq: u16,
        fuzzy: String,
        fuzzy_pinyin: String,
        fuzzy_freq: u16,
        margin: f64,
    },
    /// 模糊输入下目标词进入 Top-K。
    Recall {
        pinyin: String,
        target: String,
        target_pinyin: String,
        target_freq: u16,
        max_rank: usize,
    },
}

#[derive(Debug, Clone)]
pub struct HoldoutReport {
    pub passed: usize,
    pub failed: Vec<String>,
}

impl HoldoutReport {
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }
}

/// 解析 holdout TSV（`#` 注释与空行跳过）。
pub fn parse_holdout(path: &Path) -> Result<Vec<HoldoutCase>, String> {
    let file = File::open(path).map_err(|e| format!("打开 {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (lineno, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| format!("读 {}: {e}", path.display()))?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let kind = cols.first().copied().unwrap_or("");
        match kind {
            "rank" if cols.len() >= 8 => {
                out.push(HoldoutCase::Rank {
                    pinyin: cols[1].into(),
                    exact: cols[2].into(),
                    exact_freq: parse_u16(cols[3], lineno)?,
                    fuzzy: cols[4].into(),
                    fuzzy_pinyin: cols[5].into(),
                    fuzzy_freq: parse_u16(cols[6], lineno)?,
                    margin: cols[7]
                        .parse()
                        .map_err(|_| format!("L{}: margin 非法", lineno + 1))?,
                });
            }
            "recall" if cols.len() >= 6 => {
                out.push(HoldoutCase::Recall {
                    pinyin: cols[1].into(),
                    target: cols[2].into(),
                    target_pinyin: cols[3].into(),
                    target_freq: parse_u16(cols[4], lineno)?,
                    max_rank: cols[5]
                        .parse()
                        .map_err(|_| format!("L{}: max_rank 非法", lineno + 1))?,
                });
            }
            other => {
                return Err(format!(
                    "L{}: 无法解析（kind={other:?} cols={}）",
                    lineno + 1,
                    cols.len()
                ));
            }
        }
    }
    if out.is_empty() {
        return Err("holdout 没有可用约束".into());
    }
    Ok(out)
}

fn parse_u16(s: &str, lineno: usize) -> Result<u16, String> {
    s.parse()
        .map_err(|_| format!("L{}: 频次非法 {s}", lineno + 1))
}

/// 在自建夹具词典上评估一整份 holdout。
pub fn evaluate_holdout(cases: &[HoldoutCase], costs: PhoneticCostMatrix) -> HoldoutReport {
    let mut passed = 0usize;
    let mut failed = Vec::new();
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    for case in cases {
        match evaluate_one(case, costs, &trie, &matcher) {
            Ok(()) => passed += 1,
            Err(msg) => failed.push(msg),
        }
    }
    HoldoutReport { passed, failed }
}

fn evaluate_one(
    case: &HoldoutCase,
    costs: PhoneticCostMatrix,
    trie: &SyllableTrie,
    matcher: &FuzzyMatcher,
) -> Result<(), String> {
    match case {
        HoldoutCase::Rank {
            pinyin,
            exact,
            exact_freq,
            fuzzy,
            fuzzy_pinyin,
            fuzzy_freq,
            margin,
        } => {
            let dict = fixture_dict(&[
                (pinyin.as_str(), exact.as_str(), *exact_freq),
                (fuzzy_pinyin.as_str(), fuzzy.as_str(), *fuzzy_freq),
            ])?;
            let decoder =
                ViterbiDecoder::new(&dict, trie).with_fuzzy(FuzzyDecodeConfig { matcher, costs });
            let results = decoder.decode(pinyin, 20);
            let pos_e = results
                .iter()
                .position(|r| r.text == *exact)
                .ok_or_else(|| format!("rank {pinyin}: 精确「{exact}」未召回"))?;
            let pos_f = results
                .iter()
                .position(|r| r.text == *fuzzy)
                .ok_or_else(|| format!("rank {pinyin}: 模糊「{fuzzy}」未召回"))?;
            if pos_e >= pos_f {
                return Err(format!(
                    "rank {pinyin}: 「{exact}」@{pos_e} 应在「{fuzzy}」@{pos_f} 之前"
                ));
            }
            // margin > 0：额外要求 score(exact) ≥ score(fuzzy)+margin（分数域，非仅锚点序）。
            // margin ≤ 0：只验收呈现序 + 信道税符号（Exact Anchor 不改写原始分）。
            if *margin > 0.0 {
                let se = results[pos_e].score;
                let sf = results[pos_f].score;
                if se + 1e-9 < sf + *margin {
                    return Err(format!(
                        "rank {pinyin}: 分差不足 exact={se:.4} fuzzy={sf:.4} margin={margin}"
                    ));
                }
            }
            if results[pos_e].score_vector.channel_cost > 1e-6 {
                return Err(format!(
                    "rank {pinyin}: 精确词信道税应为 0，got {}",
                    results[pos_e].score_vector.channel_cost
                ));
            }
            if results[pos_f].score_vector.channel_cost <= 0.0 {
                return Err(format!("rank {pinyin}: 模糊词信道税应 > 0"));
            }
            Ok(())
        }
        HoldoutCase::Recall {
            pinyin,
            target,
            target_pinyin,
            target_freq,
            max_rank,
        } => {
            let dict = fixture_dict(&[(target_pinyin.as_str(), target.as_str(), *target_freq)])?;
            let decoder =
                ViterbiDecoder::new(&dict, trie).with_fuzzy(FuzzyDecodeConfig { matcher, costs });
            let results = decoder.decode(pinyin, (*max_rank).saturating_mul(2).max(8));
            let pos = results
                .iter()
                .position(|r| r.text == *target)
                .ok_or_else(|| format!("recall {pinyin}: 「{target}」未召回"))?;
            if pos >= *max_rank {
                return Err(format!(
                    "recall {pinyin}: 「{target}」@{pos} 应在 Top-{max_rank}"
                ));
            }
            Ok(())
        }
    }
}

fn fixture_dict(entries: &[(&str, &str, u16)]) -> Result<Arc<DictHandle>, String> {
    DictHandle::from_entries(
        entries
            .iter()
            .map(|(p, t, f)| LexEntry::new(*p, *t, *f))
            .collect(),
    )
    .map_err(|e| format!("build dict: {e}"))
}

/// 仓库内默认 holdout 路径（crate 内 fixture；不随 deb 安装）。
pub fn default_holdout_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/channel-cost-v1.holdout.tsv")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_asset_passes_holdout() {
        let path = default_holdout_path();
        let cases = parse_holdout(&path).expect("parse holdout");
        let asset = std::env::var("AURI_CHANNEL_COST")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/channel-cost-v1.txt")
            });
        let costs = PhoneticCostMatrix::load(asset.to_str().unwrap()).expect("load asset");
        let report = evaluate_holdout(&cases, costs);
        assert!(
            report.ok(),
            "校准资产必须通过 holdout（含 margin>0）：passed={} failed={:?}",
            report.passed,
            report.failed
        );
    }

    /// 关模糊时信道表不得改写 Exact 序（验收：fuzzy off bit-identical）。
    #[test]
    fn fuzzy_off_channel_matrix_does_not_reorder_exact() {
        let dict = fixture_dict(&[
            ("shixian", "实现", 80),
            ("shixian", "事先", 200),
            ("shixian", "时限", 40),
        ])
        .expect("fixture");
        let trie = build_syllable_trie();
        let plain = ViterbiDecoder::new(&dict, &trie);
        let mut noisy = PhoneticCostMatrix::default();
        noisy.set_pair_nll("sh-s", 20.0).unwrap();
        noisy.soft_initial_nll = 20.0;
        noisy.temperature = 3.0;
        let taxed = ViterbiDecoder::new(&dict, &trie).with_channel_costs(noisy);
        let a = plain.decode("shixian", 8);
        let b = taxed.decode("shixian", 8);
        let ta: Vec<&str> = a.iter().map(|r| r.text.as_str()).collect();
        let tb: Vec<&str> = b.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(ta, tb, "关模糊时 pair/温度不得改序");
        for (x, y) in a.iter().zip(b.iter()) {
            assert!((x.score - y.score).abs() < 1e-9);
            assert!(x.score_vector.channel_cost <= 1e-6);
        }
    }

    /// 搜索不变量：词典存在 Exact 全长整词时，终束至少一条
    /// `!fuzzy ∧ word_count==1 ∧ consumed_end==len`（否则 Stage C 锚点救不回来）。
    #[test]
    fn exact_full_cover_reaches_final_beam_under_fuzzy() {
        let dict =
            fixture_dict(&[("shixian", "实现", 50), ("sixian", "丝线", 60000)]).expect("fixture");
        let trie = build_syllable_trie();
        let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
        let costs = PhoneticCostMatrix::from_legacy_penalty(-0.4);
        let decoder = ViterbiDecoder::new(&dict, &trie).with_fuzzy(FuzzyDecodeConfig {
            matcher: &matcher,
            costs,
        });
        let pinyin = "shixian";
        let results = decoder.decode(pinyin, 20);
        let hit = results.iter().any(|r| {
            r.text == "实现"
                && !r.has_fuzzy_edge
                && r.word_count == 1
                && r.consumed_end == pinyin.len()
                && r.score_vector.channel_cost <= 1e-6
        });
        let top: Vec<_> = results
            .iter()
            .take(8)
            .map(|r| {
                format!(
                    "{}(fuzzy={} wc={} ch={:.2})",
                    r.text, r.has_fuzzy_edge, r.word_count, r.score_vector.channel_cost
                )
            })
            .collect();
        assert!(hit, "Exact 全长整词「实现」必须进终束，got {top:?}");
    }
}
