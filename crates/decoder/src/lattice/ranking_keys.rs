//! Ranking / beam-pruning helpers.

use super::*;

pub(crate) fn effective_beam_width(
    config_beam: usize,
    boundary_cols: usize,
    input_len: usize,
    candidate_edges: usize,
) -> usize {
    if config_beam <= 1 {
        return config_beam.max(1);
    }
    // 长度档：短输入保召回，中长输入主动降束宽（release 经验：12 字节 @56 ≈18ms）。
    let len_cap = match input_len {
        0..=4 => config_beam.min(128),
        5..=8 => 64,
        9..=12 => 48,
        13..=18 => 40,
        _ => 28,
    };
    // 列档：歧义切分多时进一步收（旧逻辑仅在 cols>14 才 min(48)）。
    let col_cap = match boundary_cols {
        0..=8 => config_beam,
        9..=12 => 56,
        13..=16 => 40,
        _ => 28,
    };
    let budget_cap = if candidate_edges == 0 {
        config_beam
    } else {
        (DP_EXPANSION_BUDGET / candidate_edges).max(DP_BEAM_FLOOR)
    };
    config_beam.min(len_cap).min(col_cap).min(budget_cap).max(1)
}

pub(crate) fn text_parts_eq((a1, a2): (&str, &str), (b1, b2): (&str, &str)) -> bool {
    a1.len() + a2.len() == b1.len() + b2.len()
        && a1
            .bytes()
            .chain(a2.bytes())
            .eq(b1.bytes().chain(b2.bytes()))
}

pub(crate) fn prune_beam<S: BeamState>(
    states: Vec<S>,
    beam_width: usize,
    alpha: f64,
    wb_penalty: f64,
    unigram_bonus: f64,
    max_obs_nll: f64,
    mass_prune: bool,
    rank_by_raw: bool,
) -> Vec<S> {
    if states.is_empty() || beam_width == 0 {
        return Vec::new();
    }

    // score 是纯函数；旧实现把它放进排序/选择比较器，O(N log N) 次重复求值。
    // 现在每个候选态只求一次，比较器只读预计算键：比较次数不变，求值次数
    // 从 O(N log N) 降到 O(N)。这是本次长串 DP 时延下降的主要来源。
    let max_nc = states.iter().map(|s| s.num_chars()).max().unwrap_or(1);
    let factors: Vec<f64> = (0..=max_nc).map(|k| (k as f64).powf(1.0 - alpha)).collect();
    let score = |s: &S| {
        if rank_by_raw {
            return s.raw();
        }
        let wc = s.word_count();
        let penalty = wb_penalty * (wc.saturating_sub(1) as f64);
        let multi_bonus = if wc > 1 { 0.3 } else { 0.0 };
        let ch = s.channel_loglik();
        let ch_eff = if max_obs_nll <= 0.0 {
            ch.min(0.0)
        } else {
            -((-ch).max(0.0).min(max_obs_nll))
        };
        let language = s.raw() - ch;
        (language - penalty + multi_bonus) * factors[s.num_chars()] + unigram_bonus + ch_eff
    };

    // ★ 先去重：每文本取最优代表（完整尾优先，次为归一化分）。
    // 用扁平 2 的幂桶表（单次数组下标 + 冲突链）替代 HashMap：
    // 消除每列多次 mid_prune 的 HashMap 分配与 get+insert 双查，零常驻内存。
    const NO_SLOT: u32 = u32::MAX;
    let est = states.len().min(beam_width * 4).max(16);
    let mut dedup: Vec<(f64, S)> = Vec::with_capacity(est);
    let mut next_slot: Vec<u32> = Vec::with_capacity(est);
    let bucket_cap = (states.len().saturating_mul(2)).next_power_of_two().max(32);
    let mut buckets: Vec<u32> = vec![NO_SLOT; bucket_cap];
    let bucket_mask = bucket_cap - 1;
    for s in states {
        let parts = s.text_parts();
        let hash = text_parts_hash(parts);
        let sc = score(&s);
        let b = (hash.wrapping_mul(0x9e37_79b9_7f4a_7c15) as usize) & bucket_mask;
        let mut slot = buckets[b];
        while slot != NO_SLOT && !text_parts_eq(dedup[slot as usize].1.text_parts(), parts) {
            slot = next_slot[slot as usize];
        }
        if slot != NO_SLOT {
            // 同文去重：优先完整尾，其次归一化分（避免残键版锁死整词种子）。
            let take_new = {
                let old = &dedup[slot as usize];
                match (s.tail_complete(), old.1.tail_complete()) {
                    (true, false) => true,
                    (false, true) => false,
                    _ => sc > old.0,
                }
            };
            if take_new {
                dedup[slot as usize] = (sc, s);
            }
        } else {
            let idx = dedup.len() as u32;
            next_slot.push(buckets[b]);
            buckets[b] = idx;
            dedup.push((sc, s));
        }
    }

    fn pin_scored<S: BeamState>(
        dedup: &mut [(f64, S)],
        state: (f64, S),
        already: impl Fn(&S) -> bool,
        protect: impl Fn(&S) -> bool,
    ) {
        if dedup.iter().any(|(_, s)| already(s)) {
            return;
        }
        if let Some(slot) = (0..dedup.len()).rev().find(|&i| !protect(&dedup[i].1)) {
            dedup[slot] = state;
        }
    }

    // 再截断：大集合先 select_nth 再只排序幸存者，避免 O(N log N) 全排。
    if dedup.len() > beam_width {
        // 保底取**得分最高**的多词态（评审五.1：旧 find() 取插入序首个，
        // 可能把低分劣质路径强塞进 Top Beam）。
        let best_multi = dedup
            .iter()
            .filter(|(_, s)| {
                let (a, b) = s.text_parts();
                s.word_count() > 1 && !(a.is_empty() && b.is_empty())
            })
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        let best_user = dedup
            .iter()
            .filter(|(_, s)| s.keeps_user_edge())
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        let best_recent = dedup
            .iter()
            .filter(|(_, s)| s.keeps_recent_edge())
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        let mut correction_indices: Vec<usize> = dedup
            .iter()
            .enumerate()
            .filter_map(|(index, (_, state))| state.keeps_correction_edge().then_some(index))
            .collect();
        correction_indices.sort_by(|&a, &b| {
            dedup[b]
                .0
                .partial_cmp(&dedup[a].0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        correction_indices.truncate(MAX_CORRECTION_BEAM_RESERVE);
        let best_corrections: Vec<_> = correction_indices
            .into_iter()
            .map(|index| {
                let (score, state) = &dedup[index];
                let (first, second) = state.text_parts();
                (*score, state.clone(), format!("{first}{second}"))
            })
            .collect();
        dedup.select_nth_unstable_by(beam_width, |a, b| {
            b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
        });
        dedup.truncate(beam_width);
        dedup.sort_unstable_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        if let Some(user) = best_user {
            pin_scored(&mut dedup, user, |s| s.keeps_user_edge(), |_| false);
        }
        if let Some(recent) = best_recent {
            pin_scored(
                &mut dedup,
                recent,
                |s| s.keeps_recent_edge(),
                |s| s.keeps_user_edge(),
            );
        }
        for (score, correction, text) in best_corrections {
            pin_scored(
                &mut dedup,
                (score, correction),
                |s| s.keeps_correction_edge() && text_parts_eq(s.text_parts(), (&text, "")),
                |s| s.keeps_user_edge() || s.keeps_recent_edge() || s.keeps_correction_edge(),
            );
        }

        let all_single = dedup.iter().all(|(_, s)| s.word_count() == 1);
        if all_single && beam_width > 1 {
            if let Some(multi) = best_multi {
                if !dedup
                    .iter()
                    .any(|(_, s)| text_parts_eq(s.text_parts(), multi.1.text_parts()))
                {
                    if let Some(slot) = (0..dedup.len())
                        .rev()
                        .find(|&i| !dedup[i].1.keeps_user_edge() && !dedup[i].1.keeps_recent_edge())
                    {
                        dedup[slot] = multi;
                    }
                }
            }
        }
    } else {
        dedup.sort_unstable_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    }
    if mass_prune {
        let best_user = dedup
            .iter()
            .filter(|(_, s)| s.keeps_user_edge())
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        let best_recent = dedup
            .iter()
            .filter(|(_, s)| s.keeps_recent_edge())
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        let best_multi = dedup
            .iter()
            .filter(|(_, s)| {
                let (a, b) = s.text_parts();
                s.word_count() > 1 && !(a.is_empty() && b.is_empty())
            })
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(sc, s)| (*sc, s.clone()));
        // 未成词的拼音占位（整段 OOV = -13.5）和真句子不在同一把尺子上：
        // 真句子每多一次未见搭配还要再付一次 backoff。放进同一个 softmax，
        // 占位会吃掉 99.9% 的质量，句子被收成空。占位只填收束后剩下的席位。
        let (lexical, placeholders): (Vec<(f64, S)>, Vec<(f64, S)>) = dedup
            .into_iter()
            .partition(|(_, s)| lexical_path(s.text_parts()));
        let mut kept = truncate_language_mass(lexical, beam_width);
        let room = beam_width.saturating_sub(kept.len());
        kept.extend(placeholders.into_iter().take(room));
        dedup = kept;
        if let Some(user) = best_user {
            pin_scored(&mut dedup, user, |s| s.keeps_user_edge(), |_| false);
        }
        if let Some(recent) = best_recent {
            pin_scored(
                &mut dedup,
                recent,
                |s| s.keeps_recent_edge(),
                |s| s.keeps_user_edge(),
            );
        }
        let all_single = dedup.iter().all(|(_, s)| s.word_count() == 1);
        if all_single && beam_width > 1 {
            if let Some(multi) = best_multi {
                if !dedup
                    .iter()
                    .any(|(_, s)| text_parts_eq(s.text_parts(), multi.1.text_parts()))
                {
                    if let Some(slot) = (0..dedup.len())
                        .rev()
                        .find(|&i| !dedup[i].1.keeps_user_edge() && !dedup[i].1.keeps_recent_edge())
                    {
                        dedup[slot] = multi;
                    }
                }
            }
        }
    }
    dedup.into_iter().map(|(_, s)| s).collect()
}
