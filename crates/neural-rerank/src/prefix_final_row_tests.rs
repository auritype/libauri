use super::*;

/// 与生产同序的 V2 前缀参考：RMSNorm、无 bias 线性、RoPE、入口混合、末层只算末查询。
#[inline(never)]
fn baseline_prefix(model: &SentenceModel, tokens: &[u32]) -> Prefix<'static> {
    let n_embd = model.config.n_embd;
    let mut x = model.embed(tokens, 0);
    model.apply_input_mix(&mut x, tokens, None);
    let mut feed_forward = FeedForwardScratch::default();
    let mut keys = Vec::with_capacity(model.blocks.len());
    let mut values = Vec::with_capacity(model.blocks.len());
    for (layer, block) in model.blocks.iter().enumerate() {
        let normed = rms_norm(&x, &block.ln1_weight, n_embd);
        let qkv = linear(&normed, &block.qkv_weight, n_embd, 3 * n_embd);
        let mut query = Vec::new();
        let (k, v) = split_qkv_with_suffix_into(
            &qkv,
            tokens.len(),
            n_embd,
            &[],
            &[],
            None,
            &mut query,
            model.rope_tables(),
            0,
        );
        let first = if layer + 1 == model.blocks.len() {
            tokens.len() - 1
        } else {
            0
        };
        let start = first * n_embd;
        let attended = model.attention(
            &query[start..],
            &k,
            &v,
            tokens.len() - first,
            first,
        );
        let projected = linear(&attended, &block.proj_weight, n_embd, n_embd);
        for (slot, value) in x[start..].iter_mut().zip(projected) {
            *slot += value;
        }
        model.feed_forward(&mut x[start..], block, &mut feed_forward);
        keys.push(k);
        values.push(v);
    }
    let last = (tokens.len() - 1) * n_embd;
    let last_hidden = Arc::new(HiddenState::new(rms_norm(
        &x[last..],
        &model.final_weight,
        n_embd,
    )));
    Prefix {
        length: tokens.len(),
        keys: Cow::Owned(keys),
        values: Cow::Owned(values),
        terminal: None,
        last_hidden,
        last_token: *tokens.last().expect("前缀非空"),
    }
}

#[test]
fn prefix_computes_only_the_last_query_in_the_final_layer() {
    let model = std::sync::Arc::new(model(8, 2, 1, true));
    let tokens = [BOS, 3, 4, 5];
    ATTENTION_POSITIONS.with(|count| count.set(0));
    let prefix = model.run_prefix(&tokens);
    assert_eq!(ATTENTION_POSITIONS.with(std::cell::Cell::get), 1);
    assert_eq!(prefix.keys[0].len(), tokens.len() * model.config.n_embd);
    assert_eq!(prefix.values[0].len(), tokens.len() * model.config.n_embd);
}

pub(super) fn model(width: usize, heads: usize, layers: usize, quantized: bool) -> SentenceModel {
    let matrix = |rows: usize, inputs: usize, salt: usize| Matrix {
        inner: if quantized {
            Tensor::Quantized {
                values: (0..rows * inputs)
                    .map(|i| ((i * 7 + salt) % 23) as i8 - 11)
                    .collect(),
                scales: (0..rows).map(|i| (i % 7 + 1) as f32 / 128.0).collect(),
            }
        } else {
            Tensor::Float(
                (0..rows * inputs)
                    .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                    .collect(),
            )
        },
    };
    let vector = |count, salt| {
        (0..count)
            .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 32.0)
            .collect()
    };
    let context = 64;
    let head_half = width / heads / 2;
    let table = context * head_half;
    SentenceModel {
        config: Config {
            vocab: 8,
            n_layer: layers,
            n_head: heads,
            n_embd: width,
            context,
        },
        index: HashMap::new(),
        token: matrix(8, width, 1),
        blocks: (0..layers)
            .map(|layer| Block {
                ln1_weight: vector(width, layer + 1),
                qkv_weight: matrix(3 * width, width, layer + 3),
                proj_weight: matrix(width, width, layer + 5),
                ln2_weight: vector(width, layer + 7),
                fc_weight: matrix(4 * width, width, layer + 9),
                out_weight: matrix(width, 4 * width, layer + 11),
            })
            .collect(),
        final_weight: vector(width, 13),
        arch: ArchV2 {
            rope_cos: (0..table)
                .map(|i| (((i * 5) % 17) as f32 - 8.0) / 16.0)
                .collect(),
            rope_sin: (0..table)
                .map(|i| (((i * 7) % 19) as f32 - 9.0) / 20.0)
                .collect(),
            input_mix_alpha: vector(width, 15),
        },
        info: ModelInfo::default(),
    }
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

fn equal_prefix(a: &Prefix<'_>, b: &Prefix<'_>) {
    assert_eq!(a.length, b.length);
    assert_eq!(a.keys.len(), b.keys.len());
    assert_eq!(a.values.len(), b.values.len());
    for (a, b) in a
        .keys
        .iter()
        .chain(a.values.iter())
        .zip(b.keys.iter().chain(b.values.iter()))
    {
        assert_eq!(bits(a), bits(b));
    }
    assert_eq!(bits(&a.last_hidden.values), bits(&b.last_hidden.values));
}

#[test]
fn final_prefix_row_preserves_all_kv_hidden_and_continuations() {
    for quantized in [false, true] {
        // 头维须为偶数以容纳 RoPE 通道对；奇数宽用头数 1 时取 floor，合成表仍可跑。
        for (width, heads) in [(2, 1), (8, 2), (12, 3), (192, 4)] {
            for layers in [0, 1, 3] {
                let model = model(width, heads, layers, quantized);
                for rows in [1, 4, 12] {
                    let tokens: Vec<_> = (0..rows).map(|i| i as u32 % 8).collect();
                    let old = baseline_prefix(&model, &tokens);
                    ATTENTION_POSITIONS.with(|count| count.set(0));
                    let new = model.run_prefix(&tokens);
                    let expected = if layers == 0 {
                        0
                    } else {
                        (layers - 1) * rows + 1
                    };
                    assert_eq!(ATTENTION_POSITIONS.with(std::cell::Cell::get), expected);
                    equal_prefix(&old, &new);
                    assert_eq!(
                        bits(&model.distribution(&old.last_hidden.values)),
                        bits(&model.distribution(&new.last_hidden.values))
                    );
                    for tail in [&[3][..], &[3, 4, 5][..]] {
                        let a = model.run_tail(&old, tail);
                        let b = model.run_tail(&new, tail);
                        assert_eq!(bits(&a.cumulative), bits(&b.cumulative));
                        for (a, b) in a
                            .keys
                            .iter()
                            .chain(a.values.iter())
                            .zip(b.keys.iter().chain(b.values.iter()))
                        {
                            assert_eq!(bits(a), bits(b));
                        }
                        for (a, b) in a.hidden.iter().zip(&b.hidden) {
                            assert_eq!(bits(&a.values), bits(&b.values));
                        }
                    }
                }
            }
        }
    }
}
