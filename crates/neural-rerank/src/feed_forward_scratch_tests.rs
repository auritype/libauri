use super::*;

// V2 参考路径：RMSNorm、无 bias 线性、ReLU²。
fn reference_feed_forward(model: &SentenceModel, x: &mut [f32], block: &Block) {
    let n_embd = model.config.n_embd;
    let normed = reference_rms_norm(x, &block.ln2_weight, n_embd);
    let mut hidden = reference_linear(&normed, &block.fc_weight, n_embd, 4 * n_embd);
    for value in &mut hidden {
        *value = relu_square(*value);
    }
    let out = reference_linear(&hidden, &block.out_weight, 4 * n_embd, n_embd);
    for (slot, value) in x.iter_mut().zip(out) {
        *slot += value;
    }
}

fn reference_linear(x: &[f32], w: &Matrix, inputs: usize, outputs: usize) -> Vec<f32> {
    let rows = x.len() / inputs;
    let mut out = vec![0.0; rows * outputs];
    for row in 0..rows {
        let source = &x[row * inputs..(row + 1) * inputs];
        let target = &mut out[row * outputs..(row + 1) * outputs];
        for (index, slot) in target.iter_mut().enumerate() {
            *slot = w.dot_row(source, index, inputs);
        }
    }
    out
}

fn reference_rms_norm(x: &[f32], weight: &[f32], width: usize) -> Vec<f32> {
    fn lanes(source: &[f32], map: impl Fn(f32) -> f32) -> f32 {
        let mut partial = [0.0f32; 8];
        let mut chunks = source.chunks_exact(8);
        for chunk in chunks.by_ref() {
            for (lane, &value) in partial.iter_mut().zip(chunk) {
                *lane += map(value);
            }
        }
        let mut total = partial.iter().sum::<f32>();
        for &value in chunks.remainder() {
            total += map(value);
        }
        total
    }
    let mut out = vec![0.0; x.len()];
    for (source, target) in x.chunks_exact(width).zip(out.chunks_exact_mut(width)) {
        let mean_square = lanes(source, |value| value * value) / width as f32;
        let inverse = 1.0 / (mean_square + 1e-5).sqrt();
        for (index, slot) in target.iter_mut().enumerate() {
            *slot = source[index] * inverse * weight[index];
        }
    }
    out
}

/// The per-dot QK^T implementation the row kernel replaced, kept bit-for-bit
/// comparable: batching must not change a single score.
#[inline(never)]
fn reference_attention(
    model: &SentenceModel,
    q: &[f32],
    k: &[f32],
    v: &[f32],
    rows: usize,
    offset: usize,
) -> Vec<f32> {
    let n_embd = model.config.n_embd;
    let heads = model.config.n_head;
    let width = n_embd / heads;
    let scale = 1.0 / (width as f32).sqrt();
    let total = k.len() / n_embd;
    let mut out = vec![0.0; rows * n_embd];
    let mut scores = vec![0.0; total];
    for row in 0..rows {
        let visible = offset + row + 1;
        for head in 0..heads {
            let base = head * width;
            let query = &q[row * n_embd + base..row * n_embd + base + width];
            let mut highest = f32::NEG_INFINITY;
            for (step, score) in scores[..visible].iter_mut().enumerate() {
                let key = &k[step * n_embd + base..step * n_embd + base + width];
                *score = dot(query, key) * scale;
                highest = highest.max(*score);
            }
            let mut sum = 0.0;
            for score in &mut scores[..visible] {
                *score = (*score - highest).exp();
                sum += *score;
            }
            let target = &mut out[row * n_embd + base..row * n_embd + base + width];
            for (step, &score) in scores[..visible].iter().enumerate() {
                let weight = score / sum;
                let value = &v[step * n_embd + base..step * n_embd + base + width];
                for (slot, &item) in target.iter_mut().zip(value) {
                    *slot += weight * item;
                }
            }
        }
    }
    out
}

fn matrix(rows: usize, width: usize, quantized: bool, salt: usize) -> Matrix {
    Matrix {
        inner: if quantized {
            Tensor::Quantized {
                values: (0..rows * width)
                    .map(|i| ((i * 7 + salt) % 23) as i8 - 11)
                    .collect(),
                scales: (0..rows).map(|i| ((i % 7 + 1) as f32) / 128.0).collect(),
            }
        } else {
            Tensor::Float(
                (0..rows * width)
                    .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                    .collect(),
            )
        },
    }
}

fn model(width: usize, layers: usize, quantized: bool) -> SentenceModel {
    let vector = |count, salt| {
        (0..count)
            .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 32.0)
            .collect()
    };
    let context = 64;
    let n_head = 1;
    let head_half = width / n_head / 2;
    let table = context * head_half;
    SentenceModel {
        config: Config {
            vocab: 3,
            n_layer: layers,
            n_head,
            n_embd: width,
            context,
        },
        index: HashMap::new(),
        token: matrix(3, width, quantized, 1),
        blocks: (0..layers)
            .map(|layer| Block {
                ln1_weight: vec![1.0; width],
                qkv_weight: matrix(0, width, quantized, 0),
                proj_weight: matrix(0, width, quantized, 0),
                ln2_weight: vector(width, layer),
                fc_weight: matrix(4 * width, width, quantized, layer),
                out_weight: matrix(width, 4 * width, quantized, layer + 9),
            })
            .collect(),
        final_weight: vec![1.0; width],
        arch: ArchV2 {
            rope_cos: vec![1.0; table],
            rope_sin: vec![0.0; table],
            input_mix_alpha: vec![0.0; width],
        },
        info: ModelInfo::default(),
    }
}

fn input(width: usize, rows: usize) -> Vec<f32> {
    (0..width * rows)
        .map(|i| {
            if i % 11 == 0 {
                -0.0
            } else {
                ((i * 11 % 31) as f32 - 15.0) / 16.0
            }
        })
        .collect()
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|v| v.to_bits()).collect()
}

#[test]
fn warmed_feed_forward_keeps_both_buffers() {
    let model = model(8, 1, true);
    let mut x = input(8, 4);
    let mut scratch = FeedForwardScratch::default();
    model.feed_forward(&mut x, &model.blocks[0], &mut scratch);
    let pointers = (scratch.normalized.as_ptr(), scratch.hidden.as_ptr());
    let capacities = (scratch.normalized.capacity(), scratch.hidden.capacity());
    model.feed_forward(&mut x, &model.blocks[0], &mut scratch);
    assert_eq!(
        pointers,
        (scratch.normalized.as_ptr(), scratch.hidden.as_ptr()),
        "同形状前馈仍替换已有缓冲"
    );
    assert_eq!(
        capacities,
        (scratch.normalized.capacity(), scratch.hidden.capacity())
    );
}

#[test]
fn attention_projection_reuses_normalized_buffer() {
    let mut model = model(8, 3, true);
    model.blocks[0].proj_weight = matrix(8, 8, true, 13);
    let attended = input(8, 4);
    let mut scratch = FeedForwardScratch::default();
    scratch.normalized.resize(attended.len(), 0.0);
    let pointer = scratch.normalized.as_ptr();
    model.project_attention_into(&attended, &model.blocks[0], &mut scratch);
    let expected = reference_linear(&attended, &model.blocks[0].proj_weight, 8, 8);
    assert_eq!(bits(&scratch.normalized), bits(&expected));
    assert!(
        pointer == scratch.normalized.as_ptr(),
        "attention projection should reuse feed-forward scratch"
    );
}

#[test]
fn attention_rms_norm_reuses_normalized_buffer() {
    let model = model(8, 3, true);
    let x = input(8, 4);
    let mut scratch = FeedForwardScratch::default();
    scratch.normalized.resize(x.len(), 0.0);
    let pointer = scratch.normalized.as_ptr();
    model.normalize_attention_into(&x, &model.blocks[0], &mut scratch);
    let expected = reference_rms_norm(&x, &model.blocks[0].ln1_weight, 8);
    assert_eq!(bits(&scratch.normalized), bits(&expected));
    assert_eq!(pointer, scratch.normalized.as_ptr());
}

#[test]
fn qkv_projection_reuses_hidden_buffer() {
    let mut model = model(8, 3, true);
    model.blocks[0].qkv_weight = matrix(24, 8, true, 17);
    let normalized = input(8, 4);
    let mut scratch = FeedForwardScratch::default();
    scratch.hidden.resize(normalized.len() * 3, 0.0);
    let pointer = scratch.hidden.as_ptr();
    scratch.normalized.clone_from(&normalized);
    model.qkv_into(&model.blocks[0], &mut scratch);
    let expected = reference_linear(&normalized, &model.blocks[0].qkv_weight, 8, 24);
    assert_eq!(bits(&scratch.hidden[..expected.len()]), bits(&expected));
    assert_eq!(pointer, scratch.hidden.as_ptr());
}

#[test]
fn query_split_reuses_normalized_buffer() {
    let qkv = [
        1.0, -0.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0,
    ];
    let prefix_keys = [21.0, 22.0];
    let prefix_values = [31.0, 32.0];
    let suffix_keys = [41.0, 42.0];
    let suffix_values = [51.0, 52.0];
    let expected = split_qkv_with_suffix(
        &qkv,
        2,
        2,
        &prefix_keys,
        &prefix_values,
        Some((&suffix_keys, &suffix_values)),
    );
    let mut scratch = FeedForwardScratch::default();
    scratch.normalized.resize(4, 0.0);
    let pointer = scratch.normalized.as_ptr();
    let (keys, values) = split_qkv_with_suffix_into(
        &qkv,
        2,
        2,
        &prefix_keys,
        &prefix_values,
        Some((&suffix_keys, &suffix_values)),
        &mut scratch.normalized,
        None,
        0,
    );
    assert_eq!(bits(&scratch.normalized), bits(&expected.0));
    assert_eq!(bits(&keys), bits(&expected.1));
    assert_eq!(bits(&values), bits(&expected.2));
    assert_eq!(pointer, scratch.normalized.as_ptr());
}

#[test]
fn complete_feed_forward_matches_legacy_bits() {
    for quantized in [false, true] {
        for width in [2, 8, 12, 192] {
            let model = model(width, 3, quantized);
            let mut scratch = FeedForwardScratch::default();
            for rows in [0, 1, 4, 12, 4, 1, 0] {
                let mut old = input(width, rows);
                let mut new = old.clone();
                for block in &model.blocks {
                    reference_feed_forward(&model, &mut old, block);
                    model.feed_forward(&mut new, block, &mut scratch);
                    assert_eq!(
                        bits(&old),
                        bits(&new),
                        "quantized={quantized} width={width} rows={rows}"
                    );
                    assert_eq!(scratch.normalized.len(), rows * width);
                    assert_eq!(scratch.hidden.len(), rows * 4 * width);
                }
            }
        }
    }
}

#[test]
fn attention_row_kernel_matches_per_dot_bits() {
    for quantized in [false, true] {
        let mut model_instance = model(16, 1, quantized);
        model_instance.config.n_head = 4;
        for rows in [1usize, 3] {
            for offset in [0usize, 5] {
                let total = offset + rows;
                let q = input(16, rows);
                let k = input(16, total);
                let v = input(16, total);
                assert_eq!(
                    bits(&model_instance.attention(&q, &k, &v, rows, offset)),
                    bits(&reference_attention(
                        &model_instance,
                        &q,
                        &k,
                        &v,
                        rows,
                        offset
                    )),
                    "quantized={quantized} rows={rows} offset={offset}"
                );
            }
        }
    }
}
