use super::*;

// 固定 03b3b5d 的物化恢复；只适配私有终末行参数和 Prefix 新字段。
#[inline(never)]
fn materialized_resume<'a>(
    run: &'a TailRun,
    taken: usize,
    model: &SentenceModel,
) -> (Prefix<'a>, f32) {
    let n_embd = model.config.n_embd;
    debug_assert!(taken > 0 && taken <= run.cumulative.len());
    if taken > run.hidden.len() {
        let prev = if taken >= 2 {
            run.tokens[taken - 2]
        } else {
            run.start_prev
        };
        let terminal = run.terminal.get_or_init(|| {
            let mut states = model.run_tail_states(
                run.base + run.hidden.len(),
                &run.keys,
                &run.values,
                None,
                &[run.pending],
                Some(prev),
            );
            let width = (run.base + run.hidden.len()) * n_embd;
            TerminalState {
                keys: states
                    .keys
                    .iter_mut()
                    .map(|row| row.split_off(width))
                    .collect(),
                values: states
                    .values
                    .iter_mut()
                    .map(|row| row.split_off(width))
                    .collect(),
                hidden: states.hidden.pop().expect("末位置已有前向结果"),
            }
        });
        let append = |prefix: &[Vec<f32>], last: &[Vec<f32>]| {
            prefix
                .iter()
                .zip(last)
                .map(|(prefix, last)| {
                    let mut row = prefix.clone();
                    row.extend_from_slice(last);
                    row
                })
                .collect()
        };
        return (
            Prefix {
                length: run.base + taken,
                keys: Cow::Owned(append(&run.keys, &terminal.keys)),
                values: Cow::Owned(append(&run.values, &terminal.values)),
                terminal: None,
                last_hidden: terminal.hidden.clone(),
                last_token: run.tokens[taken - 1],
            },
            run.cumulative[taken - 1],
        );
    }
    (
        Prefix {
            length: run.base + taken,
            keys: Cow::Borrowed(&run.keys),
            values: Cow::Borrowed(&run.values),
            terminal: None,
            last_hidden: run.hidden[taken - 1].clone(),
            last_token: run.tokens[taken - 1],
        },
        run.cumulative[taken - 1],
    )
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

fn equal_runs(actual: &TailRun, expected: &TailRun) {
    assert_eq!(actual.base, expected.base);
    assert_eq!(actual.pending, expected.pending);
    assert_eq!(bits(&actual.cumulative), bits(&expected.cumulative));
    assert_eq!(actual.keys.len(), expected.keys.len());
    assert_eq!(actual.values.len(), expected.values.len());
    for (left, right) in actual.keys.iter().zip(&expected.keys) {
        assert_eq!(bits(left), bits(right));
        assert_eq!(left.capacity(), left.len(), "最终 key 保留了额外容量");
    }
    for (left, right) in actual.values.iter().zip(&expected.values) {
        assert_eq!(bits(left), bits(right));
        assert_eq!(left.capacity(), left.len(), "最终 value 保留了额外容量");
    }
    assert_eq!(actual.hidden.len(), expected.hidden.len());
    for (left, right) in actual.hidden.iter().zip(&expected.hidden) {
        assert_eq!(bits(&left.values), bits(&right.values));
    }
}

type Resume = for<'a> fn(&'a TailRun, usize, &SentenceModel) -> (Prefix<'a>, f32);

#[inline(never)]
fn borrowed_resume<'a>(run: &'a TailRun, taken: usize, model: &SentenceModel) -> (Prefix<'a>, f32) {
    run.resume(taken, model)
}

fn continue_run(resume: Resume, model: &SentenceModel, run: &TailRun, tail: &[u32]) -> TailRun {
    let taken = run.cumulative.len();
    let (prefix, carried) = resume(run, taken, model);
    let rest = model.run_tail(&prefix, tail);
    run.joined(taken, carried, rest)
}

fn check_continuations(model: &SentenceModel, prefix_rows: usize, original_rows: usize) {
    let prefix = model.run_prefix(&vec![BOS; prefix_rows]);
    let tokens: Vec<_> = (0..original_rows).map(|i| 3 + i as u32 % 5).collect();
    let run = model.run_tail(&prefix, &tokens);
    assert!(run.terminal.get().is_none());
    let (resumed, _) = run.resume(tokens.len(), model);
    assert_eq!(resumed.keys.as_ptr(), run.keys.as_ptr());
    assert_eq!(resumed.values.as_ptr(), run.values.as_ptr());
    assert!(std::ptr::eq(
        resumed.terminal.unwrap(),
        run.terminal.get().unwrap()
    ));
    let before = FORWARD_POSITIONS.with(std::cell::Cell::get);
    run.resume(tokens.len(), model);
    assert_eq!(FORWARD_POSITIONS.with(std::cell::Cell::get), before);
    for row in run
        .terminal
        .get()
        .unwrap()
        .keys
        .iter()
        .chain(&run.terminal.get().unwrap().values)
    {
        assert_eq!(row.len(), model.config.n_embd);
        assert_eq!(row.capacity(), model.config.n_embd);
    }
    for tail in [&[3][..], &[4, 5][..], &[5, 6, 7][..]] {
        let mut actual = continue_run(borrowed_resume, model, &run, tail);
        let mut expected = continue_run(materialized_resume, model, &run, tail);
        equal_runs(&actual, &expected);
        for _ in 0..2 {
            actual = continue_run(borrowed_resume, model, &actual, &[6, 4]);
            expected = continue_run(materialized_resume, model, &expected, &[6, 4]);
            equal_runs(&actual, &expected);
        }
    }
}

#[test]
fn segmented_terminal_prefix_preserves_complete_continuations() {
    for width in [4, 12, 64] {
        for heads in [1, 2] {
            for layers in [0, 1, 3] {
                for quantized in [false, true] {
                    let model =
                        super::prefix_final_row_tests::model(width, heads, layers, quantized);
                    for prefix in [1, 4, 12] {
                        for original in [1, 3, 8] {
                            check_continuations(&model, prefix, original);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn split_qkv_appends_the_terminal_row_before_new_rows() {
    for prefix in [&[][..], &[1.0, -0.0][..]] {
        for last in [None, Some((&[2.0, -0.0][..], &[3.0, -0.0][..]))] {
            for qkv in [&[][..], &[4.0, -0.0, 5.0, -0.0, 6.0, -0.0][..]] {
                let rows = usize::from(!qkv.is_empty());
                let (q, k, v) = split_qkv_with_suffix(qkv, rows, 2, prefix, prefix, last);
                let (last_k, last_v) = last.unwrap_or((&[], &[]));
                let new_k = if rows == 0 { &[][..] } else { &qkv[2..4] };
                let new_v = if rows == 0 { &[][..] } else { &qkv[4..6] };
                assert_eq!(bits(&q), bits(&qkv[..rows * 2]));
                assert_eq!(bits(&k), bits(&[prefix, last_k, new_k].concat()));
                assert_eq!(bits(&v), bits(&[prefix, last_v, new_v].concat()));
                assert_eq!(k.capacity(), k.len());
                assert_eq!(v.capacity(), v.len());
            }
        }
    }
}
