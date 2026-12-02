use crate::{ArchV2, Config, Matrix, ModelInfo, SentenceModel, Tensor};

// 固定 362bf56 的完整投影正文，只把方法接收者改为显式参数。
#[inline(never)]
fn reference(model: &SentenceModel, hidden: &[f32]) -> (Vec<f32>, f32) {
    crate::VOCABULARY_PROJECTIONS.with(|count| count.set(count.get() + 1));
    let n_embd = model.config.n_embd;
    let mut logits = Vec::with_capacity(model.config.vocab);
    let mut highest = f32::NEG_INFINITY;
    for row in 0..model.config.vocab {
        let logit = model.token.dot_row(hidden, row, n_embd);
        highest = highest.max(logit);
        logits.push(logit);
    }
    let sum: f32 = logits.iter().map(|logit| (logit - highest).exp()).sum();
    let offset = highest + sum.ln();
    (logits, offset)
}

#[inline(never)]
fn production(model: &SentenceModel, hidden: &[f32]) -> (Vec<f32>, f32) {
    model.project(hidden)
}

fn fixture(width: usize, vocab: usize, quantized: bool) -> (SentenceModel, Vec<f32>) {
    let weights = if quantized {
        Tensor::Quantized {
            values: (0..vocab * width)
                .map(|index| ((index * 29 + 7) % 255) as i16 as i8)
                .collect(),
            scales: (0..vocab)
                .map(|index| ((index % 11) as f32 + 1.0) / 128.0)
                .collect(),
        }
    } else {
        Tensor::Float(
            (0..vocab * width)
                .map(|index| ((index * 29 % 251) as f32 - 125.0) / 128.0)
                .collect(),
        )
    };
    let n_head = 1;
    let context = 1;
    let head_half = width / n_head / 2;
    let model = SentenceModel {
        config: Config {
            vocab,
            n_layer: 0,
            n_head,
            n_embd: width,
            context,
        },
        index: Default::default(),
        token: Matrix { inner: weights },
        blocks: Vec::new(),
        final_weight: vec![1.0; width],
        arch: ArchV2 {
            rope_cos: vec![1.0; context * head_half],
            rope_sin: vec![0.0; context * head_half],
            input_mix_alpha: vec![0.0; width],
        },
        info: ModelInfo::default(),
    };
    model.check_geometry().expect("合成投影模型几何正确");
    let hidden = (0..width)
        .map(|index| ((index * 13 % 37) as f32 - 18.0) / 17.0)
        .collect();
    (model, hidden)
}

fn same_projection(model: &SentenceModel, hidden: &[f32]) {
    let expected = reference(model, hidden);
    let actual = production(model, hidden);
    assert_eq!(actual.0.len(), expected.0.len());
    for (actual, expected) in actual.0.iter().zip(&expected.0) {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "词表 logit 位模式变化"
        );
    }
    assert_eq!(actual.1.to_bits(), expected.1.to_bits(), "归一化位模式变化");
}

#[test]
fn projection_preserves_every_logit_and_the_normalizer() {
    for width in [1, 7, 8, 9, 192] {
        for vocab in [3, 9, 257] {
            for quantized in [false, true] {
                let (model, hidden) = fixture(width, vocab, quantized);
                same_projection(&model, &hidden);
            }
        }
    }
}
