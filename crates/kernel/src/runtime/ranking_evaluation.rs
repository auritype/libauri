//! Label-aware ranking metrics for deterministic CandidateRanker replay.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::candidate_rank::RankTier;
use super::ranking_replay::{
    DatasetKind, DatasetSplit, EnhancementProvider, RankingBaseline, RankingReplayCorpus,
    RankingReplayResult, RankingTask, RANKING_REPLAY_SCHEMA_VERSION,
};

pub const RANKING_EVALUATION_SCHEMA_VERSION: u16 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankingEvaluationReport {
    pub schema_version: u16,
    pub dataset_id: String,
    pub dataset_kind: DatasetKind,
    pub baseline: RankingBaseline,
    pub cutoff_k: usize,
    pub note: String,
    /// One row per ranking task and time-based split.
    pub groups: Vec<TaskEvaluation>,
    /// Async model output metrics; these are not part of the synchronous CandidateRanker groups.
    pub async_groups: Vec<AsyncTaskEvaluation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsyncTaskEvaluation {
    pub provider: EnhancementProvider,
    pub task: RankingTask,
    pub split: Option<DatasetSplit>,
    pub case_count: usize,
    pub gold_case_count: usize,
    pub gold_target_count: usize,
    /// Micro-average: accepted gold targets present in the exact local pool sent to the model.
    pub pool_gold_recall: Option<f64>,
    /// Micro-average: accepted gold targets present in the model response, including generated output.
    pub response_gold_recall: Option<f64>,
    /// Macro-average by gold-labeled async case, using model response order (not UI order).
    pub response_top1_accuracy: Option<f64>,
    pub response_mrr: Option<f64>,
    /// Micro-average: gold target visible in stable, projected-tail, or speculative output.
    pub projected_gold_recall: Option<f64>,
    /// Macro-average accuracy of the unchanged stable slot 0.
    pub stable_top1_accuracy: Option<f64>,
    /// Macro-average cases where the speculative suggestion matches any accepted gold target.
    pub speculative_gold_rate: Option<f64>,
    pub generated_response_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEvaluation {
    pub task: RankingTask,
    pub split: Option<DatasetSplit>,
    pub total_cases: usize,
    pub gold_case_count: usize,
    /// Micro-average across accepted gold targets: target present in the supplied candidate pool.
    pub candidate_recall: Option<f64>,
    /// Micro-average across accepted gold targets: target appears in the final top K.
    pub recall_at_k: Option<f64>,
    /// Macro-average across gold-labeled cases: any accepted target ranks first.
    pub top1_accuracy: Option<f64>,
    /// Macro-average across gold-labeled cases: reciprocal rank of the first accepted target.
    pub mrr: Option<f64>,
    pub graded_case_count: usize,
    /// Macro-average NDCG@K across cases with explicit graded relevance.
    pub ndcg_at_k: Option<f64>,
    /// Observed choices are B0 behavior evidence, not correctness labels.
    pub observed_choice_count: usize,
    pub observed_choice_in_output_count: usize,
    /// Conditional on the observed choice appearing in the replay output.
    pub observed_choice_top1_rate: Option<f64>,
    /// Conditional on the observed choice appearing in the replay output.
    pub observed_choice_mrr: Option<f64>,
    pub strata: Vec<TierEvaluation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierEvaluation {
    pub tier: Option<RankTier>,
    pub gold_target_count: usize,
    pub candidate_recall: f64,
    pub recall_at_k: f64,
    pub top1_accuracy: f64,
    pub mrr: f64,
}

#[derive(Default)]
struct TaskAccumulator {
    total_cases: usize,
    gold_case_count: usize,
    gold_target_count: usize,
    gold_candidate_recalled: usize,
    gold_top_k_recalled: usize,
    gold_top1_hits: usize,
    gold_reciprocal_rank_sum: f64,
    graded_case_count: usize,
    ndcg_sum: f64,
    observed_choice_count: usize,
    observed_choice_in_output_count: usize,
    observed_choice_top1_hits: usize,
    observed_choice_reciprocal_rank_sum: f64,
    tiers: BTreeMap<Option<RankTier>, TierAccumulator>,
}

#[derive(Default)]
struct TierAccumulator {
    target_count: usize,
    candidate_recalled: usize,
    top_k_recalled: usize,
    top1_hits: usize,
    reciprocal_rank_sum: f64,
}

#[derive(Default)]
struct AsyncAccumulator {
    case_count: usize,
    gold_case_count: usize,
    gold_target_count: usize,
    pool_gold_hits: usize,
    response_gold_hits: usize,
    response_top1_hits: usize,
    response_reciprocal_rank_sum: f64,
    projected_gold_hits: usize,
    stable_top1_hits: usize,
    speculative_gold_cases: usize,
    generated_response_count: usize,
}

/// Evaluate replay output without conflating gold targets, observed choices, and graded labels.
pub fn evaluate_ranking_replay(
    corpus: &RankingReplayCorpus,
    results: &[RankingReplayResult],
    cutoff_k: usize,
) -> Result<RankingEvaluationReport, String> {
    if corpus.schema_version != RANKING_REPLAY_SCHEMA_VERSION {
        return Err(format!(
            "unsupported ranking replay schema version {}",
            corpus.schema_version
        ));
    }
    if cutoff_k == 0 {
        return Err("metric cutoff K must be greater than zero".to_string());
    }
    let results_by_case: HashMap<_, _> = results
        .iter()
        .map(|result| (result.case_id.as_str(), result))
        .collect();
    if results_by_case.len() != results.len() || results.len() != corpus.cases.len() {
        return Err("replay results must contain exactly one result per corpus case".to_string());
    }

    let mut tasks: BTreeMap<(RankingTask, Option<DatasetSplit>), TaskAccumulator> = BTreeMap::new();
    let mut async_tasks: BTreeMap<
        (EnhancementProvider, RankingTask, Option<DatasetSplit>),
        AsyncAccumulator,
    > = BTreeMap::new();
    for case in &corpus.cases {
        let result = results_by_case
            .get(case.case_id.as_str())
            .ok_or_else(|| format!("missing replay result for case {}", case.case_id))?;
        if result.ordered_candidate_ids.len() != result.ordered_candidates.len() {
            return Err(format!(
                "case {} replay IDs and candidate records have different lengths",
                case.case_id
            ));
        }
        let acc = tasks.entry((case.task, case.split)).or_default();
        acc.total_cases += 1;

        let candidate_entries = case
            .candidates
            .iter()
            .chain(&case.history_candidates)
            .chain(&case.userdict_candidates)
            .chain(case.sentence_slot.iter())
            .collect::<Vec<_>>();
        let candidate_pool: HashSet<_> = candidate_entries
            .iter()
            .map(|candidate| candidate.candidate.text.as_str())
            .chain(
                case.continuation
                    .iter()
                    .map(|candidate| candidate.text.as_str()),
            )
            .collect();
        let id_by_surface: HashMap<_, _> = candidate_entries
            .iter()
            .map(|candidate| {
                (
                    candidate.candidate.text.as_str(),
                    candidate.candidate_id.as_str(),
                )
            })
            .chain(
                case.continuation
                    .iter()
                    .map(|candidate| (candidate.text.as_str(), candidate.candidate_id.as_str())),
            )
            .collect();
        let ranks: HashMap<_, _> = result
            .ordered_candidate_ids
            .iter()
            .enumerate()
            .map(|(rank, candidate_id)| (candidate_id.as_str(), rank))
            .collect();
        let surfaces_by_id: HashMap<_, _> = candidate_entries
            .iter()
            .map(|candidate| {
                (
                    candidate.candidate_id.as_str(),
                    candidate.candidate.text.as_str(),
                )
            })
            .chain(
                case.continuation
                    .iter()
                    .map(|candidate| (candidate.candidate_id.as_str(), candidate.text.as_str())),
            )
            .collect();
        let all_surfaces_by_id: HashMap<_, _> = surfaces_by_id
            .iter()
            .map(|(candidate_id, surface)| (*candidate_id, *surface))
            .chain(case.async_enhancement.iter().flat_map(|enhancement| {
                enhancement
                    .candidates
                    .iter()
                    .map(|candidate| (candidate.candidate_id.as_str(), candidate.text.as_str()))
            }))
            .collect();
        let mut seen_output_ids = HashSet::new();
        for (candidate_id, candidate) in result
            .ordered_candidate_ids
            .iter()
            .zip(&result.ordered_candidates)
        {
            if !seen_output_ids.insert(candidate_id.as_str())
                || surfaces_by_id
                    .get(candidate_id.as_str())
                    .is_none_or(|surface| *surface != candidate.text)
            {
                return Err(format!(
                    "case {} replay output has duplicate/unknown candidate identity {:?}",
                    case.case_id, candidate_id
                ));
            }
        }
        let tier_by_id: HashMap<_, _> = result
            .trace
            .entries
            .iter()
            .filter_map(|entry| {
                result
                    .ordered_candidate_ids
                    .get(entry.final_rank)
                    .filter(|candidate_id| {
                        surfaces_by_id
                            .get(candidate_id.as_str())
                            .is_some_and(|surface| *surface == entry.text)
                    })
                    .map(|candidate_id| (candidate_id.as_str(), entry.tier))
            })
            .collect();

        match (&case.async_enhancement, &result.async_enhancement) {
            (None, None) => {}
            (Some(input), Some(output)) => {
                let async_pool_ids: HashSet<_> = input
                    .candidate_pool
                    .iter()
                    .map(|candidate| candidate.candidate_id.as_str())
                    .collect();
                if output.provider != input.provider
                    || output.candidates.len() != input.candidates.len()
                {
                    return Err(format!(
                        "case {} async replay output does not match its input snapshot",
                        case.case_id
                    ));
                }
                if output
                    .candidates
                    .iter()
                    .zip(&input.candidates)
                    .any(|(actual, expected)| {
                        actual.candidate_id != expected.candidate_id
                            || actual.text != expected.text
                            || actual.score.to_bits() != expected.score.to_bits()
                            || actual.class
                                != if async_pool_ids.contains(actual.candidate_id.as_str()) {
                                    super::ranking_replay::EnhancementCandidateClass::Reranked
                                } else {
                                    super::ranking_replay::EnhancementCandidateClass::Generated
                                }
                    })
                {
                    return Err(format!(
                        "case {} async response classification does not match its input snapshot",
                        case.case_id
                    ));
                }
                if output
                    .projected_candidate_ids
                    .iter()
                    .any(|candidate_id| !all_surfaces_by_id.contains_key(candidate_id.as_str()))
                    || output
                        .projected_candidate_ids
                        .iter()
                        .collect::<HashSet<_>>()
                        .len()
                        != output.projected_candidate_ids.len()
                    || output
                        .speculative_candidate_id
                        .as_ref()
                        .is_some_and(|candidate_id| {
                            !all_surfaces_by_id.contains_key(candidate_id.as_str())
                        })
                {
                    return Err(format!(
                        "case {} async projection has invalid candidate identities",
                        case.case_id
                    ));
                }
                let acc = async_tasks
                    .entry((input.provider, case.task, case.split))
                    .or_default();
                acc.case_count += 1;
                acc.generated_response_count += output
                    .candidates
                    .iter()
                    .filter(|candidate| {
                        candidate.class
                            == super::ranking_replay::EnhancementCandidateClass::Generated
                    })
                    .count();

                if !case.labels.gold_targets.is_empty() {
                    acc.gold_case_count += 1;
                    let pool_surfaces: HashSet<_> = input
                        .candidate_pool
                        .iter()
                        .filter_map(|candidate| {
                            all_surfaces_by_id
                                .get(candidate.candidate_id.as_str())
                                .copied()
                        })
                        .collect();
                    let response_surfaces: HashSet<_> = output
                        .candidates
                        .iter()
                        .map(|candidate| candidate.text.as_str())
                        .collect();
                    let projected_surfaces: HashSet<_> = output
                        .projected_candidate_ids
                        .iter()
                        .chain(output.speculative_candidate_id.iter())
                        .filter_map(|candidate_id| {
                            all_surfaces_by_id.get(candidate_id.as_str()).copied()
                        })
                        .collect();
                    let response_ranks: HashMap<_, _> = output
                        .candidates
                        .iter()
                        .enumerate()
                        .map(|(rank, candidate)| (candidate.text.as_str(), rank))
                        .collect();
                    let stable_surface =
                        output
                            .projected_candidate_ids
                            .first()
                            .and_then(|candidate_id| {
                                all_surfaces_by_id.get(candidate_id.as_str()).copied()
                            });
                    let speculative_surface = output
                        .speculative_candidate_id
                        .as_deref()
                        .and_then(|candidate_id| all_surfaces_by_id.get(candidate_id).copied());
                    let mut first_response_gold_rank = None;
                    let mut has_speculative_gold = false;
                    for target in &case.labels.gold_targets {
                        acc.gold_target_count += 1;
                        acc.pool_gold_hits +=
                            usize::from(pool_surfaces.contains(target.surface.as_str()));
                        acc.response_gold_hits +=
                            usize::from(response_surfaces.contains(target.surface.as_str()));
                        acc.projected_gold_hits +=
                            usize::from(projected_surfaces.contains(target.surface.as_str()));
                        if let Some(rank) = response_ranks.get(target.surface.as_str()) {
                            first_response_gold_rank = Some(
                                first_response_gold_rank
                                    .map_or(*rank, |prior: usize| prior.min(*rank)),
                            );
                        }
                        has_speculative_gold |=
                            speculative_surface == Some(target.surface.as_str());
                    }
                    acc.response_top1_hits += usize::from(first_response_gold_rank == Some(0));
                    acc.response_reciprocal_rank_sum += first_response_gold_rank
                        .map(|rank| 1.0 / (rank + 1) as f64)
                        .unwrap_or(0.0);
                    acc.stable_top1_hits += usize::from(stable_surface.is_some_and(|surface| {
                        case.labels
                            .gold_targets
                            .iter()
                            .any(|target| target.surface == surface)
                    }));
                    acc.speculative_gold_cases += usize::from(has_speculative_gold);
                }
            }
            _ => {
                return Err(format!(
                    "case {} async replay output presence does not match its input snapshot",
                    case.case_id
                ));
            }
        }

        if !case.labels.gold_targets.is_empty() {
            acc.gold_case_count += 1;
            let mut first_gold_rank = None;
            for target in &case.labels.gold_targets {
                acc.gold_target_count += 1;
                let recalled = candidate_pool.contains(target.surface.as_str());
                if recalled {
                    acc.gold_candidate_recalled += 1;
                }
                let target_id = id_by_surface.get(target.surface.as_str()).copied();
                let rank = target_id.and_then(|candidate_id| ranks.get(candidate_id).copied());
                if let Some(rank) = rank {
                    first_gold_rank =
                        Some(first_gold_rank.map_or(rank, |prior: usize| prior.min(rank)));
                    if rank < cutoff_k {
                        acc.gold_top_k_recalled += 1;
                    }
                }

                let tier = target_id.and_then(|candidate_id| tier_by_id.get(candidate_id).copied());
                let tier_acc = acc.tiers.entry(tier).or_default();
                tier_acc.target_count += 1;
                tier_acc.candidate_recalled += usize::from(recalled);
                tier_acc.top_k_recalled += usize::from(rank.is_some_and(|rank| rank < cutoff_k));
                tier_acc.top1_hits += usize::from(rank == Some(0));
                tier_acc.reciprocal_rank_sum +=
                    rank.map(|rank| 1.0 / (rank + 1) as f64).unwrap_or(0.0);
            }
            acc.gold_top1_hits += usize::from(first_gold_rank == Some(0));
            acc.gold_reciprocal_rank_sum += first_gold_rank
                .map(|rank| 1.0 / (rank + 1) as f64)
                .unwrap_or(0.0);
        }

        if !case.labels.graded_relevance.is_empty() {
            let known_ids: HashSet<_> = surfaces_by_id.keys().copied().collect();
            if case
                .labels
                .graded_relevance
                .iter()
                .any(|label| !known_ids.contains(label.candidate_id.as_str()))
            {
                return Err(format!(
                    "case {} graded relevance references an unknown candidate",
                    case.case_id
                ));
            }
            acc.graded_case_count += 1;
            acc.ndcg_sum += ndcg_at_k(
                &case.labels.graded_relevance,
                &result.ordered_candidate_ids,
                cutoff_k,
            );
        }

        if let Some(choice_id) = &case.labels.observed_choice_id {
            acc.observed_choice_count += 1;
            if let Some(rank) = ranks.get(choice_id.as_str()).copied() {
                acc.observed_choice_in_output_count += 1;
                acc.observed_choice_top1_hits += usize::from(rank == 0);
                acc.observed_choice_reciprocal_rank_sum += 1.0 / (rank + 1) as f64;
            }
        }
    }

    let groups = tasks
        .into_iter()
        .map(|((task, split), acc)| {
            let strata = acc
                .tiers
                .into_iter()
                .map(|(tier, tier_acc)| TierEvaluation {
                    tier,
                    gold_target_count: tier_acc.target_count,
                    candidate_recall: ratio(tier_acc.candidate_recalled, tier_acc.target_count)
                        .unwrap_or(0.0),
                    recall_at_k: ratio(tier_acc.top_k_recalled, tier_acc.target_count)
                        .unwrap_or(0.0),
                    top1_accuracy: ratio(tier_acc.top1_hits, tier_acc.target_count).unwrap_or(0.0),
                    mrr: tier_acc.reciprocal_rank_sum / tier_acc.target_count.max(1) as f64,
                })
                .collect();
            TaskEvaluation {
                task,
                split,
                total_cases: acc.total_cases,
                gold_case_count: acc.gold_case_count,
                candidate_recall: ratio(acc.gold_candidate_recalled, acc.gold_target_count),
                recall_at_k: ratio(acc.gold_top_k_recalled, acc.gold_target_count),
                top1_accuracy: ratio(acc.gold_top1_hits, acc.gold_case_count),
                mrr: ratio_f64(acc.gold_reciprocal_rank_sum, acc.gold_case_count),
                graded_case_count: acc.graded_case_count,
                ndcg_at_k: ratio_f64(acc.ndcg_sum, acc.graded_case_count),
                observed_choice_count: acc.observed_choice_count,
                observed_choice_in_output_count: acc.observed_choice_in_output_count,
                observed_choice_top1_rate: ratio(
                    acc.observed_choice_top1_hits,
                    acc.observed_choice_in_output_count,
                ),
                observed_choice_mrr: ratio_f64(
                    acc.observed_choice_reciprocal_rank_sum,
                    acc.observed_choice_in_output_count,
                ),
                strata,
            }
        })
        .collect();
    let async_groups = async_tasks
        .into_iter()
        .map(|((provider, task, split), acc)| AsyncTaskEvaluation {
            provider,
            task,
            split,
            case_count: acc.case_count,
            gold_case_count: acc.gold_case_count,
            gold_target_count: acc.gold_target_count,
            pool_gold_recall: ratio(acc.pool_gold_hits, acc.gold_target_count),
            response_gold_recall: ratio(acc.response_gold_hits, acc.gold_target_count),
            response_top1_accuracy: ratio(acc.response_top1_hits, acc.gold_case_count),
            response_mrr: ratio_f64(acc.response_reciprocal_rank_sum, acc.gold_case_count),
            projected_gold_recall: ratio(acc.projected_gold_hits, acc.gold_target_count),
            stable_top1_accuracy: ratio(acc.stable_top1_hits, acc.gold_case_count),
            speculative_gold_rate: ratio(acc.speculative_gold_cases, acc.gold_case_count),
            generated_response_count: acc.generated_response_count,
        })
        .collect();

    Ok(RankingEvaluationReport {
        schema_version: RANKING_EVALUATION_SCHEMA_VERSION,
        dataset_id: corpus.dataset_id.clone(),
        dataset_kind: corpus.dataset_kind,
        baseline: corpus.baseline.clone(),
        cutoff_k,
        note: "Gold metrics evaluate reviewed targets; observed-choice metrics describe behavior and are not unbiased preference or correctness estimates. Candidate recall is measured against supplied source pools. Metrics are grouped by task and time split; legacy mixed compatibility is not a standalone conversion or continuation evaluation. Async groups are separate: response metrics use model-return order, projected recall uses displayable enhancement outputs, and generated surfaces are counted but not mixed into synchronous ranking metrics.".to_string(),
        groups,
        async_groups,
    })
}

fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator > 0).then(|| numerator as f64 / denominator as f64)
}

fn ratio_f64(numerator: f64, denominator: usize) -> Option<f64> {
    (denominator > 0).then(|| numerator / denominator as f64)
}

fn ndcg_at_k(
    relevance: &[super::ranking_replay::GradedRelevance],
    ordered_candidate_ids: &[String],
    cutoff_k: usize,
) -> f64 {
    let grades: HashMap<_, _> = relevance
        .iter()
        .map(|label| (label.candidate_id.as_str(), label.grade))
        .collect();
    let dcg = ordered_candidate_ids
        .iter()
        .take(cutoff_k)
        .enumerate()
        .map(|(rank, candidate_id)| {
            gain(
                grades.get(candidate_id.as_str()).copied().unwrap_or(0),
                rank,
            )
        })
        .sum::<f64>();
    let mut ideal_grades: Vec<_> = relevance.iter().map(|label| label.grade).collect();
    ideal_grades.sort_unstable_by(|left, right| right.cmp(left));
    let ideal_dcg = ideal_grades
        .into_iter()
        .take(cutoff_k)
        .enumerate()
        .map(|(rank, grade)| gain(grade, rank))
        .sum::<f64>();
    if ideal_dcg == 0.0 {
        0.0
    } else {
        dcg / ideal_dcg
    }
}

fn gain(grade: u8, rank: usize) -> f64 {
    (2f64.powi(i32::from(grade)) - 1.0) / ((rank + 2) as f64).log2()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ranking_replay::{
        replay_corpus, DatasetKind, DatasetSplit, EnhancementProvider, GoldTarget, GradedRelevance,
        ReplayAsyncEnhancement, ReplayAsyncPoolCandidate, ReplayEnhancementCandidate, ReplayLabels,
    };

    const FIXTURE: &str = include_str!("../../tests/fixtures/ranking-replay-v1.json");

    #[test]
    fn reports_gold_recall_and_observed_choice_separately() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        let case = &mut corpus.cases[0];
        case.labels = ReplayLabels {
            gold_targets: vec![
                GoldTarget {
                    target_id: "gold-history".into(),
                    surface: "历史".into(),
                },
                GoldTarget {
                    target_id: "gold-missing".into(),
                    surface: "未召回".into(),
                },
            ],
            observed_choice_id: Some("history-entry".into()),
            ..ReplayLabels::default()
        };
        let results = replay_corpus(&corpus).unwrap();
        let report = evaluate_ranking_replay(&corpus, &results, 3).unwrap();
        let metrics = &report.groups[0];

        assert_eq!(metrics.gold_case_count, 1);
        assert_eq!(metrics.candidate_recall, Some(0.5));
        assert_eq!(metrics.recall_at_k, Some(0.5));
        assert_eq!(metrics.top1_accuracy, Some(0.0));
        assert_eq!(metrics.mrr, Some(1.0 / 3.0));
        assert_eq!(metrics.observed_choice_count, 1);
        assert_eq!(metrics.observed_choice_in_output_count, 1);
        assert_eq!(metrics.observed_choice_top1_rate, Some(0.0));
        assert_eq!(metrics.observed_choice_mrr, Some(1.0 / 3.0));
        assert!(metrics.strata.iter().any(|stratum| {
            stratum.tier == Some(RankTier::History) && stratum.gold_target_count == 1
        }));
        assert!(report.note.contains("not unbiased"));
    }

    #[test]
    fn computes_ndcg_from_explicit_graded_relevance() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        corpus.cases[0].labels.graded_relevance = vec![
            GradedRelevance {
                candidate_id: "history-entry".into(),
                grade: 3,
            },
            GradedRelevance {
                candidate_id: "base-two".into(),
                grade: 2,
            },
            GradedRelevance {
                candidate_id: "userdict-entry".into(),
                grade: 1,
            },
        ];
        let results = replay_corpus(&corpus).unwrap();
        let report = evaluate_ranking_replay(&corpus, &results, 3).unwrap();
        let metrics = &report.groups[0];

        assert_eq!(metrics.graded_case_count, 1);
        assert!(metrics
            .ndcg_at_k
            .is_some_and(|score| score > 0.0 && score < 1.0));
    }

    #[test]
    fn rejects_zero_cutoff_and_incomplete_replay_results() {
        let corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        let results = replay_corpus(&corpus).unwrap();
        assert!(evaluate_ranking_replay(&corpus, &results, 0)
            .unwrap_err()
            .contains("greater than zero"));
        assert!(evaluate_ranking_replay(&corpus, &[], 5)
            .unwrap_err()
            .contains("exactly one result"));
    }

    #[test]
    fn rejects_replay_output_that_mismatches_candidate_identity() {
        let corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        let mut results = replay_corpus(&corpus).unwrap();
        results[0].ordered_candidate_ids[0] = "base-one".into();

        assert!(evaluate_ranking_replay(&corpus, &results, 5)
            .unwrap_err()
            .contains("duplicate/unknown candidate identity"));
    }

    #[test]
    fn async_metrics_separate_pool_response_projection_and_stable_slot() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        let case = &mut corpus.cases[0];
        case.async_enhancement = Some(ReplayAsyncEnhancement {
            provider: EnhancementProvider::NeuralCloud,
            candidate_pool: vec![
                ReplayAsyncPoolCandidate {
                    candidate_id: "base-one".into(),
                    local_score: 1.0,
                },
                ReplayAsyncPoolCandidate {
                    candidate_id: "base-two".into(),
                    local_score: 0.9,
                },
            ],
            candidates: vec![
                ReplayEnhancementCandidate {
                    candidate_id: "base-two".into(),
                    text: "乙".into(),
                    score: 0.9,
                },
                ReplayEnhancementCandidate {
                    candidate_id: "cloud-generated".into(),
                    text: "云端生成".into(),
                    score: 0.8,
                },
            ],
            score_weight_neural: 1.0,
        });
        case.labels.gold_targets = vec![
            GoldTarget {
                target_id: "gold-reranked".into(),
                surface: "乙".into(),
            },
            GoldTarget {
                target_id: "gold-generated".into(),
                surface: "云端生成".into(),
            },
            GoldTarget {
                target_id: "gold-missing".into(),
                surface: "未召回".into(),
            },
        ];

        let results = replay_corpus(&corpus).unwrap();
        let report = evaluate_ranking_replay(&corpus, &results, 5).unwrap();
        assert_eq!(report.dataset_id, corpus.dataset_id);
        assert_eq!(report.dataset_kind, corpus.dataset_kind);
        assert_eq!(report.baseline.git_revision, corpus.baseline.git_revision);
        assert_eq!(
            report.baseline.rank_policy_version,
            corpus.baseline.rank_policy_version
        );
        let metrics = &report.async_groups[0];
        assert_eq!(metrics.provider, EnhancementProvider::NeuralCloud);
        assert_eq!(metrics.case_count, 1);
        assert_eq!(metrics.gold_target_count, 3);
        assert_eq!(metrics.pool_gold_recall, Some(1.0 / 3.0));
        assert_eq!(metrics.response_gold_recall, Some(2.0 / 3.0));
        assert_eq!(metrics.response_top1_accuracy, Some(1.0));
        assert_eq!(metrics.response_mrr, Some(1.0));
        assert_eq!(metrics.projected_gold_recall, Some(2.0 / 3.0));
        assert_eq!(metrics.stable_top1_accuracy, Some(0.0));
        assert_eq!(metrics.speculative_gold_rate, Some(1.0));
        assert_eq!(metrics.generated_response_count, 1);
        assert!(report.note.contains("Async groups are separate"));
    }

    #[test]
    fn rejects_async_metrics_when_response_classification_is_tampered() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        corpus.cases[0].async_enhancement = Some(ReplayAsyncEnhancement {
            provider: EnhancementProvider::NeuralLocal,
            candidate_pool: vec![ReplayAsyncPoolCandidate {
                candidate_id: "base-one".into(),
                local_score: 1.0,
            }],
            candidates: vec![ReplayEnhancementCandidate {
                candidate_id: "base-one".into(),
                text: "甲".into(),
                score: 0.9,
            }],
            score_weight_neural: 0.5,
        });
        let mut results = replay_corpus(&corpus).unwrap();
        results[0].async_enhancement.as_mut().unwrap().candidates[0].class =
            super::super::ranking_replay::EnhancementCandidateClass::Generated;

        assert!(evaluate_ranking_replay(&corpus, &results, 5)
            .unwrap_err()
            .contains("classification does not match"));
    }

    #[test]
    fn async_generated_candidates_cannot_masquerade_as_synchronous_output() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        corpus.cases[0].async_enhancement = Some(ReplayAsyncEnhancement {
            provider: EnhancementProvider::NeuralCloud,
            candidate_pool: vec![ReplayAsyncPoolCandidate {
                candidate_id: "base-one".into(),
                local_score: 1.0,
            }],
            candidates: vec![ReplayEnhancementCandidate {
                candidate_id: "cloud-generated".into(),
                text: "云端生成".into(),
                score: 0.9,
            }],
            score_weight_neural: 0.5,
        });
        let mut results = replay_corpus(&corpus).unwrap();
        results[0].ordered_candidate_ids[0] = "cloud-generated".into();
        results[0].ordered_candidates[0].text = "云端生成".into();

        assert!(evaluate_ranking_replay(&corpus, &results, 5)
            .unwrap_err()
            .contains("duplicate/unknown candidate identity"));
    }

    #[test]
    fn reviewed_metrics_keep_time_splits_separate_and_reject_leakage() {
        let mut corpus: RankingReplayCorpus = serde_json::from_str(FIXTURE).unwrap();
        corpus.dataset_kind = DatasetKind::ReviewedGold;
        corpus.authorization_note = Some("approved local fixture review".into());
        corpus.baseline.config_sha256 = Some("a".repeat(64));
        corpus.baseline.lexicon_sha256 = Some("b".repeat(64));
        corpus.baseline.userdict_state_sha256 = Some("c".repeat(64));
        corpus.baseline.history_state_sha256 = Some("d".repeat(64));
        corpus.baseline.habit_state_sha256 = Some("e".repeat(64));
        corpus.baseline.captured_at_ms = Some(300);
        let mut cases = Vec::new();
        for (split, captured_at_ms) in [
            (DatasetSplit::Training, 100),
            (DatasetSplit::Validation, 200),
            (DatasetSplit::Holdout, 300),
        ] {
            let mut case = corpus.cases[0].clone();
            case.case_id = format!("{split:?}");
            case.captured_at_ms = Some(captured_at_ms);
            case.split = Some(split);
            case.labels.gold_targets = vec![GoldTarget {
                target_id: format!("gold-{split:?}"),
                surface: "历史".into(),
            }];
            cases.push(case);
        }
        corpus.cases = cases;

        let results = replay_corpus(&corpus).unwrap();
        let report = evaluate_ranking_replay(&corpus, &results, 5).unwrap();
        assert_eq!(report.schema_version, RANKING_EVALUATION_SCHEMA_VERSION);
        assert_eq!(report.groups.len(), 3);
        assert_eq!(
            report
                .groups
                .iter()
                .map(|group| group.split)
                .collect::<Vec<_>>(),
            vec![
                Some(DatasetSplit::Training),
                Some(DatasetSplit::Validation),
                Some(DatasetSplit::Holdout)
            ]
        );

        corpus.cases[0].captured_at_ms = Some(250);
        corpus.cases[1].captured_at_ms = Some(200);
        assert!(replay_corpus(&corpus)
            .unwrap_err()
            .contains("ranges overlap or are out of order"));
    }
}
