use super::*;

/// V2：仅 token 嵌入，无绝对位置表。与生产 `embed` 逐位对照。
fn reference_embed(model: &SentenceModel, tokens: &[u32], _offset: usize) -> Vec<f32> {
    FORWARD_POSITIONS.with(|count| count.set(count.get() + tokens.len()));
    let n_embd = model.config.n_embd;
    let mut x = vec![0.0; tokens.len() * n_embd];
    for (step, &token) in tokens.iter().enumerate() {
        let token = (token as usize).min(model.config.vocab - 1);
        let row = &mut x[step * n_embd..(step + 1) * n_embd];
        let span = token * n_embd..(token + 1) * n_embd;
        match &model.token.inner {
            Tensor::Float(values) => row.copy_from_slice(&values[span]),
            Tensor::Quantized { values, scales } => {
                let scale = scales[token];
                for (out, &v) in row.iter_mut().zip(&values[span]) {
                    *out = f32::from(v) * scale;
                }
            }
        }
    }
    x
}

fn fixture(width: usize, quantized: bool) -> SentenceModel {
    let config = Config {
        vocab: 17,
        n_layer: 0,
        n_head: 1,
        n_embd: width,
        context: 64,
    };
    let integers: Vec<i8> = (0..config.vocab * width)
        .map(|i| ((i * 31 % 255) as i16 - 127) as i8)
        .collect();
    let inner = if quantized {
        Tensor::Quantized {
            values: integers,
            scales: (0..config.vocab).map(|i| (i + 1) as f32 / 1301.0).collect(),
        }
    } else {
        Tensor::Float(integers.iter().map(|&v| f32::from(v) / 1301.0).collect())
    };
    let head_half = width / config.n_head / 2;
    SentenceModel {
        final_weight: vec![1.0; width],
        config,
        index: HashMap::new(),
        token: Matrix { inner },
        blocks: Vec::new(),
        arch: ArchV2 {
            rope_cos: vec![1.0; 64 * head_half],
            rope_sin: vec![0.0; 64 * head_half],
            input_mix_alpha: vec![0.0; width],
        },
        info: ModelInfo::default(),
    }
}

fn assert_same(model: &SentenceModel, tokens: &[u32], offset: usize) {
    let old = reference_embed(model, tokens, offset);
    let new = model.embed(tokens, offset);
    assert_eq!(
        old.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
        new.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
}

#[test]
fn embedding_matches_frozen_bits() {
    for width in [1, 7, 8, 9, 192] {
        for quantized in [false, true] {
            let model = fixture(width, quantized);
            for rows in [0, 1, 4, 12, 64] {
                let mut tokens: Vec<_> =
                    (0..rows).map(|i| (i % model.config.vocab) as u32).collect();
                if let Some(last) = tokens.last_mut() {
                    *last = u32::MAX;
                }
                for offset in [0, 19, 63, 100] {
                    assert_same(&model, &tokens, offset);
                }
            }
        }
    }
}
