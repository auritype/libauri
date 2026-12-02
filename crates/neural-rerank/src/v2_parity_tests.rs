//! v2 跨语言对照：Python 端用导出后反量化的同一批权重跑 PyTorch 前向，
//! 这里比对前缀分布、候选累计分和分段续算。归约顺序两侧本就不同，按容差比；
//! Rust 内部「分段 vs 整段」则要求逐位一致（RoPE 绝对位置、入口混合的前一 token）。
//! fixture 由 neural-rank-model 的 tools/v2_parity_fixture.py 生成。

use super::*;
use serde::Deserialize;

const MODEL_BYTES: &[u8] = include_bytes!("../tests/fixtures/v2_tiny.safetensors");
const REFERENCE_JSON: &str = include_str!("../tests/fixtures/v2_tiny_reference.json");

const TOLERANCE: f32 = 1e-3;

#[derive(Deserialize)]
struct Scenario {
    prefix: Vec<u32>,
    tail: Vec<u32>,
    prefix_last_log_probs: Vec<f32>,
    cumulative: Vec<f32>,
}

#[derive(Deserialize)]
struct ResumeCase {
    prefix: Vec<u32>,
    first: Vec<u32>,
    taken: usize,
    rest: Vec<u32>,
    joined_cumulative: Vec<f32>,
}

#[derive(Deserialize)]
struct Reference {
    scenarios: Vec<Scenario>,
    resume_cases: Vec<ResumeCase>,
}

fn fixture() -> (SentenceModel, Reference) {
    let model = SentenceModel::load(MODEL_BYTES).expect("v2 fixture 应当可装载");
    let reference = serde_json::from_str(REFERENCE_JSON).expect("参考 JSON 应当可解析");
    (model, reference)
}

fn close(actual: &[f32], expected: &[f32], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: 长度不同");
    for (index, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (a - e).abs() <= TOLERANCE,
            "{what}[{index}]: rust={a} python={e} 差 {:.e}",
            (a - e).abs()
        );
    }
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

#[test]
fn v2_loads_arch_tables() {
    let (model, _) = fixture();
    assert_eq!(model.info().format, "char-rerank-lm");
    assert_eq!(model.info().schema_version, "2.1");
    assert_eq!(model.info().model_name, "v2-tiny-fixture");
    assert_eq!(model.info().precision, "int8");
    assert_eq!(model.info().quantization_scheme, "per_row_symmetric_int8");
    let half = model.config.n_embd / model.config.n_head / 2;
    assert_eq!(model.arch.rope_cos.len(), model.config.context * half);
    assert_eq!(model.arch.rope_sin.len(), model.config.context * half);
    assert_eq!(model.arch.input_mix_alpha.len(), model.config.n_embd);
}

#[test]
fn v2_prefix_distribution_matches_python() {
    let (model, reference) = fixture();
    for scenario in &reference.scenarios {
        let prefix = model.run_prefix(&scenario.prefix);
        let actual = model.distribution(&prefix.last_hidden.values);
        close(
            &actual,
            &scenario.prefix_last_log_probs,
            "前缀末位置分布",
        );
        let argmax = |values: &[f32]| {
            values
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap()
                .0
        };
        assert_eq!(
            argmax(&actual),
            argmax(&scenario.prefix_last_log_probs),
            "前缀末位置 argmax 不一致"
        );
    }
}

#[test]
fn v2_tail_cumulative_matches_python() {
    let (model, reference) = fixture();
    for scenario in &reference.scenarios {
        let prefix = model.run_prefix(&scenario.prefix);
        let run = model.run_tail(&prefix, &scenario.tail);
        close(&run.cumulative, &scenario.cumulative, "候选累计分");
    }
}

#[test]
fn v2_resume_joined_matches_python() {
    let (model, reference) = fixture();
    for case in &reference.resume_cases {
        let prefix = model.run_prefix(&case.prefix);
        let run = model.run_tail(&prefix, &case.first);
        let (resumed, carried) = run.resume(case.taken, &model);
        let rest = model.run_tail(&resumed, &case.rest);
        let joined = run.joined(case.taken, carried, rest);
        close(
            &joined.cumulative,
            &case.joined_cumulative,
            "分段续算累计分",
        );
    }
}


#[test]
fn v2_segmented_forward_is_bit_exact_with_full_prefix() {
    let (model, reference) = fixture();
    for scenario in &reference.scenarios {
        let full: Vec<u32> = scenario
            .prefix
            .iter()
            .chain(&scenario.tail)
            .copied()
            .collect();
        let whole = model.run_prefix(&full);
        let prefix = model.run_prefix(&scenario.prefix);
        let run = model.run_tail(&prefix, &scenario.tail);
        // run.keys 不含 pending 行；resume 把它物化在 Prefix.terminal 里，拼起来才与整段等长。
        let (resumed, _) = run.resume(scenario.tail.len(), &model);
        let terminal = resumed.terminal.expect("取到末位置必已物化末行");
        let joined_rows = |rows: &[Vec<f32>], last: &[Vec<f32>]| -> Vec<Vec<f32>> {
            rows.iter()
                .zip(last)
                .map(|(row, tail)| {
                    let mut row = row.clone();
                    row.extend_from_slice(tail);
                    row
                })
                .collect()
        };
        let keys = joined_rows(&resumed.keys, &terminal.keys);
        let values = joined_rows(&resumed.values, &terminal.values);
        for (layer, (a, b)) in keys.iter().zip(whole.keys.iter()).enumerate() {
            assert_eq!(bits(a), bits(b), "第 {layer} 层 key 分段与整段不一致");
        }
        for (layer, (a, b)) in values.iter().zip(whole.values.iter()).enumerate() {
            assert_eq!(bits(a), bits(b), "第 {layer} 层 value 分段与整段不一致");
        }
        assert_eq!(
            bits(&resumed.last_hidden.values),
            bits(&whole.last_hidden.values),
            "末位置隐状态分段与整段不一致"
        );
    }
}