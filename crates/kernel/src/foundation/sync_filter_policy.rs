//! 同步 4M 过滤的判定规则（纯函数，无模型）。
//!
//! 解码器给整句打 [`SentenceAxis`] 标签；本模块只读标签与 4M 分数：
//!
//! - **Family**：`family_key` 相同（非 0）的整句共享首字轴锚点；
//!   `family_key == 0` 的候选各自成族，但未标注（`replacement = None`）
//!   的非稳定族不能当参照。
//! - **Row**：同 Family 内的末词变体。Row 之间**从不**互相比较，所以末词
//!   变体不能单独删除 StableSlot。
//! - 参照族 c*：含 Exact 成员、且 Exact 成员最高分最高的族（模糊/纠错
//!   候选不当参照）。c* 内所有 Row 保留。
//! - 其它族以族内最高分与 c* 的 Exact 最高分比较；**整族落败**才删除
//!   族内全部未受保护的成员。
//! - **NoiseFilter stable-slot protection**：默认不删除/替换当前同步槽 0。
//!   这是过滤器安全策略，不等同于 `DefaultCommitAnchor`；anchor 仍由
//!   `CommitAnchorSelector` 在 eligible 候选中重新选择。
//! - SyncSlot0：生产配置 v1.0.2 默认允许删除落败 stable family；
//!   `decide_with_reason` 本身仍是安全默认（不允许），需要显式传入
//!   `allow_stable_override=true`；预算降级路径仍保护槽 0。

use super::candidate::{Candidate, CandidateSource, MatchQuality, ReplacementKind};
use crate::protocol::stage::StableProtection;

/// 三档阈值（4M 平均每字 log-prob 差）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncFilterMargins {
    /// 普通独立整句、前缀锚定句。
    pub margin: f32,
    /// 含 StableSlot（候选 0）的族，未列出的对手类型使用它。
    pub stable_margin: f32,
    /// StableSlot 族输给 FirstChar 对手时的阈值。
    pub stable_first_char_margin: f32,
    /// StableSlot 族输给 Cross 对手时的阈值。
    pub stable_cross_margin: f32,
    /// StableSlot 族输给 PrefixAnchor 对手时的阈值。
    pub stable_prefix_margin: f32,
    /// 首字轴替代族（含双替换）与非 Exact 族。
    pub first_char_margin: f32,
    /// 参照族内部 LastWord 行的保留阈值。
    ///
    /// Cross/首字轴行与 StableSlot 不受这个阈值影响；它只删除参照族内
    /// 明显低于族内最佳行的末词变体（`好的指导了` 一类）。
    pub row_margin: f32,
}

/// 这条候选是否交给 4M 打分。只看解码器标签，不猜文本。
pub fn is_full_sentence_shape(candidate: &Candidate, raw_len: usize) -> bool {
    candidate.word_count > 1
        && candidate.consumed_end == raw_len
        && candidate.text.chars().nth(1).is_some()
        && !candidate.text.chars().any(|c| c.is_ascii_alphabetic())
}

pub fn is_scannable(candidate: &Candidate, raw_len: usize) -> bool {
    let axis = &candidate.sentence_axis;
    axis.full_sentence
        && !axis.protected
        && is_full_sentence_shape(candidate, raw_len)
        && !is_user_memory(candidate)
}

fn is_user_memory(candidate: &Candidate) -> bool {
    matches!(
        candidate.source,
        CandidateSource::UserDict | CandidateSource::History
    )
}

/// 「他/她/它/祂」单字符切换：两段文本长度相同、只在唯一一处不同、且那一处
/// 两个字符都在这四个代词之内。ta-pronoun 训练面向的就是这类句子；此时按
/// 音节桶的激进阈值走，不套 `EXACT_STABLE_DIFFSEG_FLOOR` 整词下限。
fn is_ta_pronoun_switch(stable: &str, opponent: &str) -> bool {
    let a: Vec<char> = stable.chars().collect();
    let b: Vec<char> = opponent.chars().collect();
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diffs = a.iter().zip(b.iter()).filter(|(x, y)| x != y);
    match (diffs.next(), diffs.next()) {
        (Some((x, y)), None) => {
            matches!(x, '他' | '她' | '它' | '祂') && matches!(y, '他' | '她' | '它' | '祂')
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FamilyId {
    Keyed(u32),
    Single(usize),
}

#[derive(Debug)]
struct Family {
    id: FamilyId,
    members: Vec<(usize, f32)>,
    best: f32,
    best_member: usize,
    exact_best: Option<f32>,
    stable: bool,
}

fn family_id(candidate: &Candidate, index: usize) -> FamilyId {
    match candidate.sentence_axis.family_key {
        0 => FamilyId::Single(index),
        key => FamilyId::Keyed(key),
    }
}

/// 返回要删除的候选下标（升序）。`scored` 是 `(候选下标, 4M 分数)`。
///
/// 少于两个族、或没有可比较分数时不删任何候选。未标注（`replacement =
/// None`）的非稳定族不能当参照；返回值永不包含槽 0。预算降级/截断路径
/// 应改用 [`decide_family_representatives`]，后者同样永不返回槽 0。
pub fn decide(
    candidates: &[Candidate],
    scored: &[(usize, f32)],
    margins: SyncFilterMargins,
) -> Vec<usize> {
    decide_with_reason(candidates, scored, margins).dropped
}

/// One full-run decision plus the evidence needed for diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterDecision {
    pub dropped: Vec<usize>,
    pub stable_protection: StableProtection,
    /// Best eligible reference candidate, when one was found.
    pub reference: Option<usize>,
}

/// Same decision as [`decide`], plus why slot 0 survived a challenge and which
/// candidate anchored the comparison.
pub fn decide_with_reason(
    candidates: &[Candidate],
    scored: &[(usize, f32)],
    margins: SyncFilterMargins,
) -> FilterDecision {
    decide_with_stable_override(candidates, scored, margins, false)
}

/// P4-C optional SyncSlot0 experiment. `allow_stable_override = true` permits
/// deleting the current synchronous slot 0 when its family loses; the default
/// path and budget fallback never do.
/// Lexical prior fused into sync display decisions.
///
/// Used both when guarding StableSlot against a weak neural override and when
/// the scheduler applies the 4M display order. A strong Exact whole-phrase
/// must not lose slot 0 to a slightly better mean-per-token neural score.
pub const SYNC_DISPLAY_LEXICAL_BLEND: f32 = 0.25;

/// 同音末字助词三选一（的/地/得）短词同步展示改序。
///
/// 只在 Exact 单词典整词、同干、末字 ∈ {的,地,得} 的变体之间改序；
/// 不删除候选，不放开短词整句过滤。空上文用较高 neural margin，避免
/// 微弱分差把多数类「的」错抬成「地/得」。
pub const DE_PARTICLE_CHARS: [char; 3] = ['的', '地', '得'];
/// 空上文：抬升槽 0 所需的 neural 分差（`gaoxingde` 实测 ≈0.22）。
pub const DE_PARTICLE_EMPTY_MARGIN: f32 = 0.2;
/// 非空上文：可略放宽（助词方向更稳）。
pub const DE_PARTICLE_CONTEXT_MARGIN: f32 = 0.1;

/// 末字是否为的/地/得。
#[inline]
pub fn is_de_particle_char(ch: char) -> bool {
    DE_PARTICLE_CHARS.contains(&ch)
}

/// Exact 单词典短词且末字为的/地/得。
pub fn is_de_particle_short(candidate: &Candidate) -> bool {
    if candidate.match_quality != MatchQuality::Exact || candidate.word_count > 1 {
        return false;
    }
    let count = candidate.text.chars().count();
    count >= 2
        && candidate
            .text
            .chars()
            .last()
            .is_some_and(is_de_particle_char)
}

fn de_particle_stem(text: &str) -> Option<&str> {
    let last = text.chars().last()?;
    if !is_de_particle_char(last) {
        return None;
    }
    let stem_len = text.len().checked_sub(last.len_utf8())?;
    if stem_len == 0 {
        return None;
    }
    Some(&text[..stem_len])
}

/// 与槽 0（或首个助词短词）同干的 Exact 的/地/得 变体下标；不足 2 个则空。
pub fn de_particle_peers(candidates: &[Candidate]) -> Vec<usize> {
    let shorts: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| is_de_particle_short(c))
        .map(|(i, _)| i)
        .collect();
    if shorts.len() < 2 {
        return Vec::new();
    }
    let anchor = shorts
        .iter()
        .copied()
        .find(|&i| i == 0)
        .unwrap_or(shorts[0]);
    let Some(stem) = de_particle_stem(&candidates[anchor].text) else {
        return Vec::new();
    };
    let peers: Vec<usize> = shorts
        .into_iter()
        .filter(|&i| de_particle_stem(&candidates[i].text) == Some(stem))
        .collect();
    if peers.len() < 2 {
        Vec::new()
    } else {
        peers
    }
}

/// 仅在助词同干变体的现有槽位上按 `neural + λ·lex` 改序。
///
/// `promote_margin`：若改序会换掉当前最靠前助词位的 surface，则要求
/// neural 分差 ≥ 该阈值；否则保持词法序（fail-closed）。
pub fn apply_de_particle_display_rerank(
    merged: &mut [Candidate],
    scores: &[(String, f32)],
    promote_margin: f32,
) -> bool {
    let score_of = |text: &str| -> Option<f32> {
        scores
            .iter()
            .find(|(t, s)| t == text && s.is_finite())
            .map(|(_, s)| *s)
    };
    let peers = de_particle_peers(merged);
    let mut positions: Vec<usize> = peers
        .into_iter()
        .filter(|&i| score_of(&merged[i].text).is_some())
        .collect();
    if positions.len() < 2 {
        return false;
    }
    positions.sort_unstable();
    let fused = |index: usize| -> f32 {
        score_of(&merged[index].text).unwrap_or(f32::NEG_INFINITY)
            + SYNC_DISPLAY_LEXICAL_BLEND * merged[index].weight
    };
    let mut order = positions.clone();
    order.sort_by(|&a, &b| {
        fused(b)
            .partial_cmp(&fused(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    if order == positions {
        return false;
    }
    let current_top = positions[0];
    let new_top = order[0];
    if new_top != current_top {
        let Some(new_neural) = score_of(&merged[new_top].text) else {
            return false;
        };
        let Some(old_neural) = score_of(&merged[current_top].text) else {
            return false;
        };
        if new_neural - old_neural < promote_margin {
            return false;
        }
    }
    let reordered: Vec<Candidate> = order.iter().map(|&index| merged[index].clone()).collect();
    for (position, candidate) in positions.into_iter().zip(reordered) {
        merged[position] = candidate;
    }
    true
}

/// Exact 多字 StableSlot 被 FirstChar / DifferentSegmentation 覆盖时的下限 margin。
///
/// 5+ 音节桶把 `stable_first_char_margin` 收到 0.1；`shurufahouxuan` 上轴标签把
/// 「输入法后选」标成 FirstChar，4M 只领先「输入法候选」约 0.36 就会删掉解码槽 0，
/// 窗里只剩阶梯「输入法/输入」。对 Exact 多字整词抬高门槛；真优势（如 妇女干部
/// 领先 >1）仍可覆盖。
///
/// 「他/她/它/祂」单字符切换（`is_ta_pronoun_switch`）不套该下限：那是
/// ta-pronoun 训练面向的产品场景，按音节桶的激进阈值判定。
pub const EXACT_STABLE_DIFFSEG_FLOOR: f32 = 0.4;

pub fn decide_with_stable_override(
    candidates: &[Candidate],
    scored: &[(usize, f32)],
    margins: SyncFilterMargins,
    allow_stable_override: bool,
) -> FilterDecision {
    let mut families: Vec<Family> = Vec::new();
    for &(index, score) in scored {
        let Some(candidate) = candidates.get(index) else {
            continue;
        };
        if !score.is_finite() {
            continue;
        }
        let id = family_id(candidate, index);
        let exact = (candidate.match_quality == MatchQuality::Exact).then_some(score);
        match families.iter_mut().find(|f| f.id == id) {
            Some(family) => {
                family.members.push((index, score));
                if score > family.best {
                    family.best = score;
                    family.best_member = index;
                }
                family.exact_best = match (family.exact_best, exact) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                family.stable |= index == 0;
            }
            None => families.push(Family {
                id,
                members: vec![(index, score)],
                best: score,
                best_member: index,
                exact_best: exact,
                stable: index == 0,
            }),
        }
    }
    // 有 Exact 时只用 Exact 成员当参照；全是模糊/纠错时退回族内最高分。
    let has_exact = families.iter().any(|f| f.exact_best.is_some());
    let reference_key = |f: &Family| {
        if has_exact {
            f.exact_best
        } else {
            Some(f.best)
        }
    };
    let mut protection = StableProtection::NotChallenged;
    let mut untyped_best: Option<f32> = None;
    let mut reference: Option<(usize, f32)> = None;
    for (at, family) in families.iter().enumerate() {
        let leader = &candidates[family.best_member];
        // An untyped fallback (replacement None, family_key 0) is not a trusted
        // challenger. Letting it become the reference lets a different
        // segmentation delete StableSlot with the smallest stable margin.
        // Only the stable family itself or an explicitly typed axis may anchor
        // the comparison.
        if !family.stable && !leader.sentence_axis.replacement.is_typed() {
            if let Some(score) = reference_key(family) {
                untyped_best = Some(untyped_best.map_or(score, |best| best.max(score)));
            }
            continue;
        }
        if let Some(score) = reference_key(family) {
            if reference.is_none_or(|(_, best)| score > best) {
                reference = Some((at, score));
            }
        }
    }
    let Some((reference, reference_score)) = reference else {
        return FilterDecision {
            dropped: Vec::new(),
            stable_protection: protection,
            reference: None,
        };
    };
    if untyped_best.is_some_and(|best| best > reference_score) {
        protection = StableProtection::UntypedOpponent;
    }

    let mut drop = Vec::new();
    // 首字轴高置信门：非 Cross 的首字替代必须至少不弱于槽 0 的
    // 4M 分数。`字体圈重` / `老板哎滑冰` 这类低于槽 0 的近音变体
    // 直接清掉；Cross 行（如 `爱画饼`）仍由 Family 规则保留。
    if let Some(base_score) = scored
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, score)| *score)
    {
        for &(index, score) in scored {
            if index == 0 || !score.is_finite() {
                continue;
            }
            let candidate = &candidates[index];
            if candidate.sentence_axis.replacement == ReplacementKind::FirstChar
                && !candidate.sentence_axis.protected
                && !is_user_memory(candidate)
                && score < base_score
            {
                drop.push(index);
            }
        }
    }
    for (at, family) in families.iter().enumerate() {
        if at == reference {
            continue;
        }
        let leader = &candidates[family.best_member];
        let margin = if family.stable {
            // 稳定族是否让位取决于“谁赢了它”，而不是稳定族自己的标签。
            let opponent = &candidates[families[reference].best_member];
            let stable = &candidates[family.best_member];
            match opponent.sentence_axis.replacement {
                ReplacementKind::FirstChar | ReplacementKind::DifferentSegmentation => {
                    let mut m = margins.stable_first_char_margin;
                    // Exact 多字整词：轴上的 FirstChar/DifferentSegmentation 近邻
                    // （实况「输入法后选」= FirstChar）不得靠 5+ 音节 0.1 激进桶
                    // 删掉解码槽 0 的「输入法候选」。
                    //
                    // 例外：只在「他/她/它/祂」一处不同时按音节桶阈值走，
                    // 不套整词下限（ta-pronoun 场景）。
                    if !is_ta_pronoun_switch(&stable.text, &opponent.text)
                        && stable.match_quality == MatchQuality::Exact
                        && (stable.has_multi_char_word || stable.word_count > 1)
                    {
                        m = m.max(EXACT_STABLE_DIFFSEG_FLOOR);
                    }
                    m
                }
                ReplacementKind::Cross => margins.stable_cross_margin,
                ReplacementKind::PrefixAnchor => margins.stable_prefix_margin,
                _ => margins.stable_margin,
            }
        } else if matches!(
            leader.sentence_axis.replacement,
            ReplacementKind::FirstChar | ReplacementKind::Cross
        ) || leader.match_quality != MatchQuality::Exact
        {
            margins.first_char_margin
        } else {
            margins.margin
        };
        if family.best < reference_score - margin {
            let keep_stable = family.stable && !allow_stable_override;
            if family.stable {
                protection = if allow_stable_override {
                    StableProtection::Overridden
                } else {
                    StableProtection::OverrideDisabled
                };
            }
            for &(index, _) in &family.members {
                if keep_stable && index == 0 {
                    continue;
                }
                if !candidates[index].sentence_axis.protected && !is_user_memory(&candidates[index])
                {
                    drop.push(index);
                }
            }
        } else if family.stable && reference_score > family.best {
            protection = StableProtection::Margin;
        }
    }
    // 参照族的所有 Row 都保留，但族内 LastWord 行若明显低于族内最佳行，
    // 作为弱末词变体删除。StableSlot 与 Cross/首字轴行豁免。
    if margins.row_margin > 0.0 {
        let reference_family = &families[reference];
        let family_best = reference_score;
        for &(index, score) in &reference_family.members {
            if index == reference_family.best_member {
                continue;
            }
            let candidate = &candidates[index];
            if candidate.sentence_axis.protected || is_user_memory(candidate) {
                continue;
            }
            if matches!(
                candidate.sentence_axis.replacement,
                ReplacementKind::FirstChar | ReplacementKind::LastWord
            ) && score < family_best - margins.row_margin
            {
                drop.push(index);
            }
        }
    }
    drop.sort_unstable();
    drop.dedup();
    // Lexical prior: a strong Exact StableSlot must not be deleted when the
    // neural margin that beat it is smaller than the configured stable margin
    // plus λ·Δweight. Length-calibrated scores alone still let same-length
    // DifferentSegmentation rows (e.g. 输入法后选词) override 输入法候选词.
    //
    // 「他/她/它/祂」单字符切换不套词法先验：代词纠正是 ta-pronoun 训练
    // 面向的产品场景，按音节桶阈值判定（见 is_ta_pronoun_switch）。
    if allow_stable_override
        && drop.binary_search(&0).is_ok()
        && candidates
            .first()
            .is_some_and(|c| c.match_quality == MatchQuality::Exact)
        && !is_ta_pronoun_switch(
            &candidates[0].text,
            &candidates[families[reference].best_member].text,
        )
    {
        let slot0_score = scored
            .iter()
            .find(|(index, _)| *index == 0)
            .map(|(_, score)| *score);
        let ref_member = families[reference].best_member;
        let ref_score = scored
            .iter()
            .find(|(index, _)| *index == ref_member)
            .map(|(_, score)| *score);
        if let (Some(slot0_score), Some(ref_score)) = (slot0_score, ref_score) {
            let lex_gap = (candidates[0].weight - candidates[ref_member].weight).max(0.0)
                * SYNC_DISPLAY_LEXICAL_BLEND;
            if lex_gap > 0.0 {
                let opponent = &candidates[ref_member];
                let margin = match opponent.sentence_axis.replacement {
                    ReplacementKind::FirstChar | ReplacementKind::DifferentSegmentation => {
                        margins.stable_first_char_margin
                    }
                    ReplacementKind::Cross => margins.stable_cross_margin,
                    ReplacementKind::PrefixAnchor => margins.stable_prefix_margin,
                    _ => margins.stable_margin,
                };
                if (ref_score - slot0_score) < margin + lex_gap {
                    drop.retain(|&index| index != 0);
                    protection = StableProtection::Margin;
                }
            }
        }
    }
    FilterDecision {
        dropped: drop,
        stable_protection: protection,
        reference: Some(families[reference].best_member),
    }
}

/// Budget fallback: one 4M score per Family. Drop a losing Family as a whole
/// instead of choosing a subset by decoder/StableSlot order before the model
/// has seen anything. `groups` and `reps` are aligned; `scores` is aligned
/// with `reps`. Never returns slot 0: this path is truncated by construction.
pub fn decide_family_representatives(
    candidates: &[Candidate],
    groups: &[Vec<usize>],
    reps: &[usize],
    scores: &[f32],
    margins: SyncFilterMargins,
) -> Vec<usize> {
    if groups.len() != reps.len() || reps.len() != scores.len() || groups.len() < 2 {
        return Vec::new();
    }
    let has_exact = groups.iter().any(|group| {
        group.iter().any(|&index| {
            candidates
                .get(index)
                .is_some_and(|c| c.match_quality == MatchQuality::Exact)
        })
    });
    let mut reference: Option<(usize, f32)> = None;
    for (at, group) in groups.iter().enumerate() {
        let score = scores[at];
        if !score.is_finite() {
            continue;
        }
        // Representative fallback is already a degraded (budget) run: never let
        // an untyped fallback anchor the comparison.
        let stable = group.contains(&0);
        let typed = candidates
            .get(reps[at])
            .is_some_and(|c| c.sentence_axis.replacement.is_typed());
        if !stable && !typed {
            continue;
        }
        let exact = group.iter().any(|&index| {
            candidates
                .get(index)
                .is_some_and(|c| c.match_quality == MatchQuality::Exact)
        });
        if has_exact && !exact {
            continue;
        }
        if reference.is_none_or(|(_, best)| score > best) {
            reference = Some((at, score));
        }
    }
    let Some((reference, reference_score)) = reference else {
        return Vec::new();
    };
    let opponent = &candidates[reps[reference]];
    let mut drop = Vec::new();
    for (at, group) in groups.iter().enumerate() {
        if at == reference {
            continue;
        }
        let stable = group.contains(&0);
        let leader = &candidates[reps[at]];
        let margin = if stable {
            match opponent.sentence_axis.replacement {
                ReplacementKind::FirstChar | ReplacementKind::DifferentSegmentation => {
                    margins.stable_first_char_margin
                }
                ReplacementKind::Cross => margins.stable_cross_margin,
                ReplacementKind::PrefixAnchor => margins.stable_prefix_margin,
                _ => margins.stable_margin,
            }
        } else if matches!(
            leader.sentence_axis.replacement,
            ReplacementKind::FirstChar | ReplacementKind::Cross
        ) || leader.match_quality != MatchQuality::Exact
        {
            margins.first_char_margin
        } else {
            margins.margin
        };
        if scores[at] < reference_score - margin {
            drop.extend(group.iter().copied().filter(|&index| {
                !candidates[index].sentence_axis.protected && !is_user_memory(&candidates[index])
            }));
        }
    }
    drop.sort_unstable();
    drop.dedup();
    // Budget-representative runs are truncated by construction. Keep the
    // stable slot: a degraded run must not change what the user sees first.
    drop.retain(|&index| index != 0);
    drop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::SentenceAxis;
    use ReplacementKind::{
        Cross, DifferentSegmentation, FirstChar, LastWord, None as Top, PrefixAnchor,
    };

    // 初始标定：0.4 由 涉及 0.1504 / 爱滑冰 0.519 / 内核 0.011 三个已知样本
    // 定；全量语料 ROC 与「槽 0 误删率 < 0.5%」标定仍待做。
    const MARGINS: SyncFilterMargins = SyncFilterMargins {
        margin: 0.5,
        stable_margin: 0.4,
        stable_first_char_margin: 0.4,
        stable_cross_margin: 0.4,
        stable_prefix_margin: 0.5,
        first_char_margin: 0.25,
        row_margin: 0.5,
    };

    /// `(text, kind, family_key, last_key, 4M score)`；分数取自真实词库解码 +
    /// 4M（`auri-neural-tools sync_filter_cases`，空 context）。
    type Row = (&'static str, ReplacementKind, u32, u32, f32);

    fn window(rows: &[Row]) -> (Vec<Candidate>, Vec<(usize, f32)>) {
        let candidates: Vec<Candidate> = rows
            .iter()
            .map(|&(text, replacement, family_key, last_key, _)| {
                Candidate::new(text, 0.0, CandidateSource::Viterbi, 1)
                    .with_word_count(2)
                    .with_sentence_axis(SentenceAxis {
                        replacement,
                        axis_char: Some(0),
                        family_key,
                        last_key,
                        protected: false,
                        full_sentence: true,
                    })
            })
            .collect();
        let scored = rows.iter().enumerate().map(|(i, row)| (i, row.4)).collect();
        (candidates, scored)
    }

    fn kept(candidates: &[Candidate], drop: &[usize]) -> Vec<String> {
        candidates
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(_, c)| c.text.clone())
            .collect()
    }

    fn run_with(rows: &[Row], margins: SyncFilterMargins) -> Vec<String> {
        let (candidates, scored) = window(rows);
        kept(&candidates, &decide(&candidates, &scored, margins))
    }

    fn run(rows: &[Row]) -> Vec<String> {
        run_with(rows, MARGINS)
    }

    /// 同 `window`，但把候选标成 Exact 多字整词、可指定权重，
    /// 用于触发整词下限与词法先验分支。
    fn window_exact(rows: &[Row], weights: &[f32]) -> (Vec<Candidate>, Vec<(usize, f32)>) {
        let candidates: Vec<Candidate> = rows
            .iter()
            .zip(weights.iter().copied())
            .map(|(&(text, replacement, family_key, last_key, _), weight)| {
                Candidate::new(text, weight, CandidateSource::Viterbi, 1)
                    .with_word_count(3)
                    .with_multi_char_word(true)
                    .with_match_quality(MatchQuality::Exact)
                    .with_sentence_axis(SentenceAxis {
                        replacement,
                        axis_char: Some(0),
                        family_key,
                        last_key,
                        protected: false,
                        full_sentence: true,
                    })
            })
            .collect();
        let scored = rows.iter().enumerate().map(|(i, row)| (i, row.4)).collect();
        (candidates, scored)
    }

    #[test]
    fn ta_pronoun_switch_skips_floor_and_lexical_prior() {
        // 5+ 音节桶把 stable_first_char_margin 收到 0.1；「姐姐她们回来了」只领先
        // 0.129，且槽 0 解码权重更高（词法先验会再加 λ·Δweight）。ta 场景必须
        // 同时豁免整词下限与词法先验，否则翻不了位。
        let mut margins = MARGINS;
        margins.stable_first_char_margin = 0.1;
        let rows: Vec<Row> = vec![
            ("姐姐他们回来了", Top, 1, 0, -3.228),
            ("姐姐她们回来了", FirstChar, 2, 0, -3.099),
            ("姐姐它们回来了", FirstChar, 3, 0, -3.839),
        ];
        let (candidates, scored) = window_exact(&rows, &[3.0, 1.0, 1.0]);
        let decision = decide_with_stable_override(&candidates, &scored, margins, true);
        assert_eq!(decision.dropped, vec![0, 2]);
        assert!(matches!(
            decision.stable_protection,
            StableProtection::Overridden
        ));
        assert_eq!(kept(&candidates, &decision.dropped), ["姐姐她们回来了"]);
    }

    #[test]
    fn non_ta_first_char_keeps_floor_and_lexical_prior() {
        // 「输入法后选词」领先 0.253 也不得顶掉「输入法候选词」：非 ta 近邻仍受
        // 0.4 整词下限与词法先验保护。
        let mut margins = MARGINS;
        margins.stable_first_char_margin = 0.1;
        let rows: Vec<Row> = vec![
            ("输入法候选词", Top, 1, 0, -6.120),
            ("输入法后选词", DifferentSegmentation, 2, 0, -6.374),
        ];
        let (candidates, scored) = window_exact(&rows, &[3.0, 1.0]);
        let decision = decide_with_stable_override(&candidates, &scored, margins, true);
        assert!(decision.dropped.is_empty(), "{:?}", decision.dropped);
    }

    #[test]
    fn ta_switch_with_extra_diff_keeps_floor_and_lexical_prior() {
        // 除代词外还有别的字不同（他们回来了 vs 她会来了）→ 不算纯 ta 切换，
        // 保持整词下限与词法先验保护。
        let mut margins = MARGINS;
        margins.stable_first_char_margin = 0.1;
        let rows: Vec<Row> = vec![
            ("姐姐他们回来了", Top, 1, 0, -3.228),
            ("姐姐她会来了", FirstChar, 2, 1, -3.199),
        ];
        let (candidates, scored) = window_exact(&rows, &[3.0, 1.0]);
        let decision = decide_with_stable_override(&candidates, &scored, margins, true);
        assert!(decision.dropped.is_empty(), "{:?}", decision.dropped);
    }

    #[test]
    fn aihuabing_keeps_the_ai_family_and_drops_the_others_whole() {
        let shown = run(&[
            ("唉滑冰", Top, 1, 0, -7.884),
            ("唉画饼", LastWord, 1, 1, -9.313),
            ("哎画饼", Cross, 2, 1, -8.938),
            ("爱画饼", Cross, 3, 1, -8.376),
            ("挨画饼", Cross, 4, 1, -10.224),
            ("哎滑冰", FirstChar, 2, 0, -7.682),
            ("爱滑冰", FirstChar, 3, 0, -7.365),
            ("挨滑冰", FirstChar, 4, 0, -8.218),
        ]);
        assert_eq!(shown, ["唉滑冰", "爱画饼", "爱滑冰"], "默认不动槽 0");
    }

    #[test]
    fn laobanaihuabing_drops_the_near_first_char_family() {
        let shown = run(&[
            ("老板唉滑冰", Top, 1, 0, -6.867),
            ("老板唉画饼", LastWord, 1, 1, -7.742),
            ("老板哎画饼", Cross, 2, 1, -7.562),
            ("老板爱画饼", Cross, 3, 1, -6.598),
            ("老板挨画饼", Cross, 4, 1, -7.608),
            ("老板哎滑冰", FirstChar, 2, 0, -6.784),
            ("老板爱滑冰", FirstChar, 3, 0, -6.151),
            ("老板挨滑冰", FirstChar, 4, 0, -6.462),
        ]);
        assert_eq!(
            shown,
            ["老板唉滑冰", "老板爱画饼", "老板爱滑冰"],
            "默认保留槽 0；挨 Δ−0.311 > 首字阈值"
        );
    }

    #[test]
    fn tongbu_prefix_anchor_wins_and_every_tongbuguo_family_goes() {
        let shown = run(&[
            ("通不过绿的路径", Top, 1, 0, -5.503),
            ("同步过滤的路径", PrefixAnchor, 5, 0, -4.862),
            ("通不过绿的路经", LastWord, 1, 1, -6.142),
            ("通不过率的路经", Cross, 2, 1, -6.196),
            ("通不过旅的路经", Cross, 3, 1, -6.363),
            ("通不过律的路经", Cross, 4, 1, -6.521),
            ("通不过率的路径", FirstChar, 2, 0, -5.458),
            ("通不过旅的路径", FirstChar, 3, 0, -5.735),
            ("通不过律的路径", FirstChar, 4, 0, -5.820),
        ]);
        assert_eq!(shown, ["通不过绿的路径", "同步过滤的路径"]);
    }

    #[test]
    fn zhongguo_drops_the_unfamilied_last_word_and_the_bad_anchor() {
        let shown = run(&[
            ("中国人民解放军", Top, 1, 0, -3.129),
            ("中古哦人民解放军", PrefixAnchor, 2, 0, -6.659),
            ("中国人民解放均", Top, 0, 0, -3.752),
        ]);
        assert_eq!(shown, ["中国人民解放军"]);
    }

    #[test]
    fn zitiquanzhong_keeps_the_stable_slot_in_slot_zero() {
        let rows = [
            ("字体权重", Top, 1, 0, -6.862),
            ("字体全中", LastWord, 1, 1, -6.172),
            ("肢体权重", FirstChar, 2, 0, -6.888),
        ];
        let (mut candidates, scored) = window(&rows);
        let drop = decide(&candidates, &scored, MARGINS);
        let mut index = 0;
        candidates.retain(|_| {
            let keep = !drop.contains(&index);
            index += 1;
            keep
        });
        let shown: Vec<&str> = candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(shown, ["字体权重", "字体全中"], "过滤后槽 0 仍是字体权重");
    }

    /// 回归：`shejidibadaicihuijiansuoyucunchuxitong` 的真实 8 条候选。
    ///
    /// 旧策略让未标注的「涉及」成为参照族，以 `0.1504 > stable_margin 0.01`
    /// 删掉「设计」。现在未标注的 fallback 不能当参照，槽 0 保留，六条
    /// 地/递/低 变体仍按 family margin 删除。
    #[test]
    fn sync_slot0_experiment_can_override_but_default_does_not() {
        let rows = [
            ("服女干部", Top, 1, 0, -6.680),
            ("妇女干部", DifferentSegmentation, 2, 0, -5.037),
            ("复女干部", FirstChar, 3, 0, -7.187),
        ];
        let (candidates, scored) = window(&rows);
        let default = decide_with_reason(&candidates, &scored, MARGINS);
        assert!(!default.dropped.contains(&0));
        assert_eq!(
            default.stable_protection,
            StableProtection::OverrideDisabled
        );

        let experimental = decide_with_stable_override(&candidates, &scored, MARGINS, true);
        assert!(experimental.dropped.contains(&0));
        assert_eq!(experimental.stable_protection, StableProtection::Overridden);
        assert_eq!(
            kept(&candidates, &experimental.dropped)
                .first()
                .map(String::as_str),
            Some("妇女干部")
        );
    }

    #[test]
    fn lexical_gap_blocks_weak_same_length_override() {
        // Length-calibrated scores: 后选词 leads by ~0.27, but 候选词 is far
        // stronger lexically. Override must not delete StableSlot.
        let rows = [
            ("输入法候选词", Top, 1, 0, -7.452),
            ("输入法后选词", DifferentSegmentation, 2, 0, -7.179),
            ("输入法后续按次", DifferentSegmentation, 3, 0, -7.553),
        ];
        let (mut candidates, scored) = window(&rows);
        candidates[0].weight = -5.505;
        candidates[1].weight = -8.559;
        candidates[2].weight = -9.315;
        let margins = SyncFilterMargins {
            margin: 0.1,
            stable_margin: 0.1,
            stable_first_char_margin: 0.1,
            stable_cross_margin: 0.1,
            stable_prefix_margin: 0.5,
            first_char_margin: 0.1,
            row_margin: 0.1,
        };
        let decision = decide_with_stable_override(&candidates, &scored, margins, true);
        assert!(
            !decision.dropped.contains(&0),
            "lexical gap must keep StableSlot: {:?}",
            decision.dropped
        );
        assert_eq!(decision.stable_protection, StableProtection::Margin);
        assert!(
            decision.dropped.contains(&2),
            "longer 按次 noise may still drop: {:?}",
            decision.dropped
        );
    }

    #[test]
    fn exact_diffseg_floor_keeps_shurufa_candidate_against_houxuan() {
        // 实况轴标签：后选 = FirstChar（不是 DifferentSegmentation）。
        // 4M 长度校准后 Δ≈0.36；5+ 音节桶 0.1 会覆盖；地板 0.4 必须保住候选。
        let rows = [
            ("输入法候选", Top, 1, 0, -7.142),
            ("输入法后选", FirstChar, 2, 0, -6.781),
            ("输入法后悬", LastWord, 1, 1, -7.229),
        ];
        let (mut candidates, scored) = window(&rows);
        candidates[0].weight = -4.557;
        candidates[0].has_multi_char_word = true;
        candidates[0].word_count = 2;
        candidates[1].weight = -4.558;
        candidates[1].has_multi_char_word = true;
        candidates[1].word_count = 2;
        candidates[2].weight = -4.65;
        candidates[2].has_multi_char_word = true;
        candidates[2].word_count = 2;
        let margins = SyncFilterMargins {
            margin: 0.1,
            stable_margin: 0.1,
            stable_first_char_margin: 0.1,
            stable_cross_margin: 0.1,
            stable_prefix_margin: 0.5,
            first_char_margin: 0.1,
            row_margin: 0.1,
        };
        let decision = decide_with_stable_override(&candidates, &scored, margins, true);
        assert!(
            !decision.dropped.contains(&0),
            "输入法候选 must survive weak 后选 override: dropped={:?} prot={:?}",
            decision.dropped,
            decision.stable_protection
        );
        assert_eq!(
            kept(&candidates, &decision.dropped)
                .first()
                .map(String::as_str),
            Some("输入法候选")
        );
    }

    #[test]
    fn sheji_input_keeps_stable_and_drops_broken_variants() {
        let shown = run(&[
            ("设计第八代词汇检索与存储系统", Top, 1, 0, -5.603481),
            ("涉及第八代词汇检索与存储系统", Top, 0, 0, -5.453061),
            ("涉及地八代词汇检索与存储系统", Cross, 0, 0, -5.949401),
            ("涉及递八代词汇检索与存储系统", Cross, 0, 0, -6.151590),
            ("涉及低八代词汇检索与存储系统", Cross, 0, 0, -5.910770),
            ("设计地八代词汇检索与存储系统", FirstChar, 2, 0, -6.061522),
            ("设计递八代词汇检索与存储系统", FirstChar, 3, 0, -6.164869),
            ("设计低八代词汇检索与存储系统", FirstChar, 4, 0, -6.010228),
        ]);
        assert_eq!(
            shown.first().map(String::as_str),
            Some("设计第八代词汇检索与存储系统"),
            "{shown:?}"
        );
        assert_eq!(
            shown.get(1).map(String::as_str),
            Some("涉及第八代词汇检索与存储系统"),
            "{shown:?}"
        );
        for gone in [
            "涉及地八代词汇检索与存储系统",
            "涉及递八代词汇检索与存储系统",
            "涉及低八代词汇检索与存储系统",
            "设计地八代词汇检索与存储系统",
            "设计递八代词汇检索与存储系统",
            "设计低八代词汇检索与存储系统",
        ] {
            assert!(
                !shown.iter().any(|text| text == gone),
                "{gone} 应删除: {shown:?}"
            );
        }
    }

    /// 未标注的高分 fallback 不能成为参照族；否则它可以用最小 margin
    /// 删掉稳定族。这是本 bug 的最小复现。
    #[test]
    fn untyped_high_score_fallback_cannot_delete_stable() {
        let shown = run(&[
            ("设计第八代词汇检索与存储系统", Top, 1, 0, -5.603),
            ("涉及第八代词汇检索与存储系统", Top, 0, 0, -5.453),
        ]);
        assert_eq!(
            shown,
            [
                "设计第八代词汇检索与存储系统",
                "涉及第八代词汇检索与存储系统"
            ],
            "未标注 fallback 不能当参照"
        );
    }

    fn protection_of(rows: &[Row], margins: SyncFilterMargins) -> StableProtection {
        let (candidates, scored) = window(rows);
        decide_with_reason(&candidates, &scored, margins).stable_protection
    }

    #[test]
    fn decide_reports_why_stable_was_protected() {
        let sheji = [
            ("设计第八代词汇检索与存储系统", Top, 1, 0, -5.603),
            (
                "涉及第八代词汇检索与存储系统",
                DifferentSegmentation,
                2,
                0,
                -5.453,
            ),
        ];
        assert_eq!(
            protection_of(&sheji, MARGINS),
            StableProtection::Margin,
            "typed 对手只领先 0.1504 < 0.4"
        );

        let untyped = [
            ("设计第八代词汇检索与存储系统", Top, 1, 0, -5.603),
            ("涉及第八代词汇检索与存储系统", Top, 0, 0, -5.453),
        ];
        assert_eq!(
            protection_of(&untyped, MARGINS),
            StableProtection::UntypedOpponent
        );

        let aihuabing = [
            ("唉滑冰", Top, 1, 0, -7.884),
            ("爱画饼", Cross, 3, 1, -8.376),
            ("爱滑冰", FirstChar, 3, 0, -7.365),
        ];
        assert_eq!(
            protection_of(&aihuabing, MARGINS),
            StableProtection::OverrideDisabled
        );

        let ziti = [
            ("字体权重", Top, 1, 0, -6.862),
            ("字体全中", LastWord, 1, 1, -6.172),
        ];
        assert_eq!(
            protection_of(&ziti, MARGINS),
            StableProtection::NotChallenged
        );
    }

    /// 不同切分现在是 typed，但仍必须走稳定族的 0.4 margin，而不是 0.01。
    #[test]
    fn different_segmentation_uses_stable_margin() {
        let shown = run(&[
            ("设计第八代词汇检索与存储系统", Top, 1, 0, -5.603),
            (
                "涉及第八代词汇检索与存储系统",
                DifferentSegmentation,
                2,
                0,
                -5.453,
            ),
        ]);
        assert_eq!(
            shown,
            [
                "设计第八代词汇检索与存储系统",
                "涉及第八代词汇检索与存储系统"
            ],
            "0.1504 < stable_first_char_margin 0.4"
        );
    }

    /// P0-B：typed Cross 即使明显领先也不得替换稳定族；同步过滤只删噪声。
    #[test]
    fn typed_cross_does_not_replace_stable_by_default() {
        let shown = run(&[
            ("内核为该", Top, 1, 0, -7.356),
            ("内核危改", LastWord, 1, 1, -8.322),
            ("内核为改", Cross, 1, 1, -7.513),
            ("内核未改", Cross, 2, 1, -6.9),
            ("内核未该", FirstChar, 2, 0, -8.095),
            ("内核位改", Cross, 3, 1, -8.059),
        ]);
        assert_eq!(
            shown.first().map(String::as_str),
            Some("内核为该"),
            "{shown:?}"
        );
        assert!(shown.iter().any(|text| text == "内核未改"), "{shown:?}");
    }

    /// 已知局限：4M 自己把「思华」排第一，同族也不会删。见 ISSUE。
    #[test]
    fn feichangdesihua_keeps_sihua_as_a_known_limitation() {
        let shown = run(&[
            ("非常地丝滑", Top, 1, 0, -6.172),
            ("肥肠的丝滑", PrefixAnchor, 2, 0, -6.886),
            ("非常地思华", LastWord, 1, 1, -5.755),
        ]);
        assert_eq!(shown, ["非常地丝滑", "非常地思华"]);
    }

    #[test]
    fn weak_last_word_rows_in_reference_family_are_dropped() {
        let shown = run(&[
            ("甲乙丙", Top, 1, 0, -5.0),
            ("甲乙丁", LastWord, 1, 1, -9.0),
            ("甲乙戊", Cross, 1, 2, -9.0),
        ]);
        assert_eq!(shown, ["甲乙丙", "甲乙戊"], "弱末词行删除，Cross 行保留");
    }

    #[test]
    fn weak_haode_last_word_row_is_dropped() {
        let shown = run(&[
            ("好的知道了", Top, 1, 0, -4.104),
            ("好的指导了", LastWord, 1, 1, -4.635),
        ]);
        assert_eq!(shown, ["好的知道了"], "Δ0.531 > row_margin 0.5");
    }

    #[test]
    fn representative_fallback_uses_opponent_type_for_stable() {
        let (candidates, _) =
            window(&[("甲乙丙", Top, 1, 0, 0.0), ("戊乙丙", FirstChar, 2, 0, 0.0)]);
        assert!(
            decide_family_representatives(
                &candidates,
                &[vec![0], vec![1]],
                &[0, 1],
                &[-5.1, -5.0],
                MARGINS
            )
            .is_empty(),
            "FirstChar 对手只领先 0.1，稳定族保留"
        );

        let (candidates, _) = window(&[("甲乙丙", Top, 1, 0, 0.0), ("己乙丙", Cross, 2, 0, 0.0)]);
        assert!(
            decide_family_representatives(
                &candidates,
                &[vec![0], vec![1]],
                &[0, 1],
                &[-5.02, -5.0],
                MARGINS
            )
            .is_empty(),
            "代表回退是预算降级路径：Cross 只领先 0.02，稳定族保留"
        );

        // 即使差距很大，代表回退也不删槽 0；这是截断运行的 fail-open 不变式。
        assert!(
            decide_family_representatives(
                &candidates,
                &[vec![0], vec![1]],
                &[0, 1],
                &[-9.0, -5.0],
                MARGINS
            )
            .is_empty(),
            "代表回退永不返回槽 0"
        );
    }

    #[test]
    fn representative_different_segmentation_uses_stable_margin() {
        let (candidates, _) = window(&[
            ("设计第八代词汇检索与存储系统", Top, 1, 0, 0.0),
            (
                "涉及第八代词汇检索与存储系统",
                DifferentSegmentation,
                2,
                0,
                0.0,
            ),
        ]);
        assert!(
            decide_family_representatives(
                &candidates,
                &[vec![0], vec![1]],
                &[0, 1],
                &[-5.603, -5.453],
                MARGINS
            )
            .is_empty(),
            "不同切分只领先 0.1504 < 0.4，代表回退保留槽 0"
        );
    }

    #[test]
    fn first_char_below_stable_is_dropped_even_within_family_margin() {
        let shown = run(&[
            ("甲乙丙", Top, 1, 0, -5.0),
            ("戊乙丙", FirstChar, 2, 0, -5.1),
        ]);
        assert_eq!(shown, ["甲乙丙"], "首字替代低于槽 0 时视为低置信噪声");
    }

    #[test]
    fn shuru_first_char_opponent_does_not_delete_stable_family() {
        let shown = run(&[
            ("输入法候选词", Top, 1, 0, -6.783),
            ("输入法后选词", FirstChar, 2, 0, -6.469),
        ]);
        assert_eq!(
            shown,
            ["输入法候选词", "输入法后选词"],
            "首字对手只领先 0.314 < stable_first_char_margin 0.4"
        );
    }

    #[test]
    fn last_word_row_never_removes_the_stable_slot_alone() {
        let shown = run(&[
            ("甲乙丙", Top, 1, 0, -12.0),
            ("甲乙丁", LastWord, 1, 1, -2.0),
        ]);
        assert_eq!(shown, ["甲乙丙", "甲乙丁"]);
    }

    #[test]
    fn a_family_survives_when_its_best_row_is_close() {
        let shown = run(&[
            ("甲乙丙", Top, 1, 0, -5.0),
            ("戊乙丙", FirstChar, 2, 0, -4.9),
            ("戊乙丁", Cross, 2, 1, -9.0),
        ]);
        assert_eq!(
            shown,
            ["甲乙丙", "戊乙丙", "戊乙丁"],
            "首字对手差 0.1 < stable_first_char_margin 0.4，稳定族保留"
        );
    }

    #[test]
    fn fuzzy_rows_never_act_as_the_reference() {
        let (mut candidates, scored) = window(&[
            ("甲乙丙", Top, 1, 0, -5.0),
            ("戊乙丙", FirstChar, 2, 0, -4.9),
            ("己乙丙", Top, 0, 0, -1.0),
        ]);
        candidates[2].match_quality = MatchQuality::Fuzzy;
        let shown = kept(&candidates, &decide(&candidates, &scored, MARGINS));
        assert_eq!(shown, ["甲乙丙", "戊乙丙", "己乙丙"]);

        candidates[2].match_quality = MatchQuality::Fuzzy;
        let scored = vec![(0, -5.0), (1, -4.9), (2, -5.3)];
        let shown = kept(&candidates, &decide(&candidates, &scored, MARGINS));
        assert_eq!(shown, ["甲乙丙", "戊乙丙"], "模糊族用首字阈值比较");
    }

    #[test]
    fn protected_and_user_memory_rows_survive_a_losing_family() {
        let (mut candidates, scored) = window(&[
            ("甲乙丙", Top, 1, 0, -5.0),
            ("戊乙丙", FirstChar, 2, 0, -9.0),
            ("戊乙丁", Cross, 2, 1, -9.5),
            ("庚乙丙", FirstChar, 3, 0, -9.0),
        ]);
        candidates[1].sentence_axis.protected = true;
        candidates[3].source = CandidateSource::UserDict;
        let shown = kept(&candidates, &decide(&candidates, &scored, MARGINS));
        assert_eq!(shown, ["甲乙丙", "戊乙丙", "庚乙丙"]);
    }

    #[test]
    fn one_family_or_unusable_scores_drop_nothing() {
        assert_eq!(
            run(&[
                ("甲乙丙", Top, 1, 0, -5.0),
                ("甲乙丁", LastWord, 1, 1, -5.2)
            ])
            .len(),
            2
        );
        let (candidates, _) =
            window(&[("甲乙丙", Top, 1, 0, 0.0), ("戊乙丙", FirstChar, 2, 0, 0.0)]);
        let scored = vec![(0, f32::NAN), (1, -9.0)];
        assert!(decide(&candidates, &scored, MARGINS).is_empty());
    }

    #[test]
    fn scannable_follows_tags_not_text() {
        let base = Candidate::new("爱滑冰", 0.0, CandidateSource::Viterbi, 3)
            .with_word_count(2)
            .with_consumed_end(9);
        assert!(!is_scannable(&base, 9), "无标签不扫描");
        let tagged = base.clone().with_sentence_axis(SentenceAxis {
            full_sentence: true,
            ..SentenceAxis::default()
        });
        assert!(is_scannable(&tagged, 9));
        assert!(!is_scannable(&tagged, 10));
        let mut protected = tagged.clone();
        protected.sentence_axis.protected = true;
        assert!(!is_scannable(&protected, 9));
        let mut history = tagged;
        history.source = CandidateSource::History;
        assert!(!is_scannable(&history, 9));
    }

    fn exact_short(text: &str, weight: f32) -> Candidate {
        Candidate::new(text, weight, CandidateSource::Viterbi, text.chars().count())
            .with_match_quality(MatchQuality::Exact)
            .with_word_count(1)
            .with_consumed_end(text.len())
    }

    #[test]
    fn de_particle_peers_group_by_stem() {
        let cands = vec![
            exact_short("高兴的", -0.77),
            exact_short("高兴地", -0.85),
            exact_short("高兴得", -0.90),
            exact_short("高新的", -6.4),
            exact_short("高兴", -0.40),
        ];
        assert_eq!(de_particle_peers(&cands), vec![0, 1, 2]);
    }

    #[test]
    fn de_particle_rerank_promotes_di_when_margin_met() {
        let mut merged = vec![
            exact_short("高兴的", -0.7691),
            exact_short("高兴地", -0.8509),
            exact_short("高兴得", -0.9037),
        ];
        let scores = vec![
            ("高兴的".into(), -4.5097),
            ("高兴地".into(), -4.2859),
            ("高兴得".into(), -4.5875),
        ];
        assert!(apply_de_particle_display_rerank(
            &mut merged,
            &scores,
            DE_PARTICLE_EMPTY_MARGIN
        ));
        assert_eq!(merged[0].text, "高兴地");
        assert_eq!(merged[1].text, "高兴的");
    }

    #[test]
    fn de_particle_rerank_keeps_de_when_neural_prefers_it() {
        let mut merged = vec![
            exact_short("开心的", -0.6694),
            exact_short("开心地", -0.7834),
            exact_short("开心得", -1.2561),
        ];
        let scores = vec![
            ("开心的".into(), -3.6682),
            ("开心地".into(), -4.6035),
            ("开心得".into(), -4.9887),
        ];
        assert!(!apply_de_particle_display_rerank(
            &mut merged,
            &scores,
            DE_PARTICLE_EMPTY_MARGIN
        ));
        assert_eq!(merged[0].text, "开心的");
    }

    #[test]
    fn de_particle_rerank_blocks_weak_margin() {
        let mut merged = vec![exact_short("高兴的", -0.77), exact_short("高兴地", -0.85)];
        let scores = vec![("高兴的".into(), -4.50), ("高兴地".into(), -4.40)];
        assert!(
            !apply_de_particle_display_rerank(&mut merged, &scores, DE_PARTICLE_EMPTY_MARGIN),
            "Δ0.10 < empty margin 0.2"
        );
        assert_eq!(merged[0].text, "高兴的");
    }
}
