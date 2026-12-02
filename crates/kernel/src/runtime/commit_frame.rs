//! P3-A explicit commit frame contracts (pure selectors, no scheduler wiring).
//!
//! - `CommitAnchorSelector` chooses the default full-composition anchor only
//!   from eligible full-span candidates.
//! - `PresentationGroup`/`DisplayOrderBuilder` keep anchor first while allowing
//!   duplicate surfaces to be grouped for presentation.
//! - `CommitTargetResolver` makes the space target explicit instead of deriving
//!   it ad hoc at the key handler.

use std::collections::HashMap;

use crate::foundation::candidate::Candidate;
use crate::foundation::decode_policy;
use crate::state::composition::CompositionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorReason {
    FirstEligible,
    NoEligibleCandidate,
    BlockedByCompositionState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorSelection {
    pub index: Option<usize>,
    pub reason: AnchorReason,
}

/// Selects the default full-sentence anchor after ranking. It never looks at
/// UserDict/History provenance; those are evidence, not anchor priority.
pub fn select_commit_anchor(
    candidates: &[Candidate],
    raw_len: usize,
    segment_adjusted: bool,
    has_continuation: bool,
    scoped: bool,
) -> AnchorSelection {
    if segment_adjusted || has_continuation || scoped || raw_len == 0 {
        return AnchorSelection {
            index: None,
            reason: AnchorReason::BlockedByCompositionState,
        };
    }
    for (index, candidate) in candidates.iter().enumerate() {
        let end = if candidate.consumed_end == 0 {
            raw_len
        } else {
            candidate.consumed_end
        };
        if decode_policy::eligible_for_commit(
            end,
            raw_len,
            &candidate.text,
            candidate.word_count,
            candidate.has_multi_char_word,
            candidate.singles_confident,
        ) {
            return AnchorSelection {
                index: Some(index),
                reason: AnchorReason::FirstEligible,
            };
        }
    }
    AnchorSelection {
        index: None,
        reason: AnchorReason::NoEligibleCandidate,
    }
}

/// 展示分组的 identity key（当前是 surface 文本）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayGroupKey(String);

impl DisplayGroupKey {
    pub fn new(surface: impl Into<String>) -> Self {
        Self(surface.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DisplayGroupKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayGroup {
    pub key: DisplayGroupKey,
    pub canonical: usize,
    pub members: Vec<usize>,
}

impl DisplayGroup {
    pub fn surface(&self) -> &str {
        self.key.as_str()
    }
}

/// R1-C 之前的名字；保留别名，避免调用方被迫改名。
pub type PresentationGroup = DisplayGroup;

/// Surface-equivalence grouping. Canonical is the first member by the current
/// display order; the caller may replace it with the anchor before display.
pub fn group_candidates(candidates: &[Candidate]) -> Vec<DisplayGroup> {
    let mut groups: Vec<DisplayGroup> = Vec::with_capacity(candidates.len());
    let mut by_text: HashMap<&str, usize> = HashMap::with_capacity(candidates.len());
    for (index, candidate) in candidates.iter().enumerate() {
        if let Some(&group_idx) = by_text.get(candidate.text.as_str()) {
            groups[group_idx].members.push(index);
        } else {
            let group_idx = groups.len();
            by_text.insert(candidate.text.as_str(), group_idx);
            groups.push(DisplayGroup {
                key: DisplayGroupKey::new(candidate.text.clone()),
                canonical: index,
                members: vec![index],
            });
        }
    }
    groups
}

/// Identity projection used while the display index is not yet threaded
/// through every reducer path (notably number-key selection). It keeps one
/// group per candidate so display index == candidate index.
pub fn identity_projection(
    candidates: &[Candidate],
    anchor: Option<usize>,
) -> PresentationProjection {
    let groups: Vec<DisplayGroup> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| DisplayGroup {
            key: DisplayGroupKey::new(candidate.text.clone()),
            canonical: index,
            members: vec![index],
        })
        .collect();
    let order = display_order(candidates, &groups, anchor);
    PresentationProjection { groups, order }
}

/// Display order: anchor fixed at index 0, then the remaining groups in their
/// first-appearance order. The returned indices are candidate indices, so the
/// caller can keep one source of CandidateIdentity.
pub fn display_order(
    candidates: &[Candidate],
    groups: &[DisplayGroup],
    anchor: Option<usize>,
) -> Vec<usize> {
    let mut out = Vec::with_capacity(candidates.len());
    if let Some(anchor) = anchor {
        if anchor < candidates.len() {
            out.push(anchor);
            for group in groups {
                if group.members.contains(&anchor) {
                    continue;
                }
                out.push(group.canonical);
            }
            return out;
        }
    }
    groups.iter().map(|group| group.canonical).collect()
}

/// Interaction facts are derived from CompositionState, not duplicated by the
/// candidate list or the presentation projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionState {
    pub focus: Option<usize>,
    pub explicit_selection: Option<usize>,
}

impl InteractionState {
    pub fn from_composition(state: &CompositionState) -> Self {
        Self {
            focus: state.focused_candidate_index(),
            explicit_selection: state.candidate_selection().map(|(anchor, _)| anchor),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationProjection {
    pub groups: Vec<DisplayGroup>,
    pub order: Vec<usize>,
}

/// Presentation-only projection. It does not mutate CompositionState.candidates;
/// action-map wiring is a separate P3-B step.
pub fn presentation_projection(
    candidates: &[Candidate],
    anchor: Option<usize>,
) -> PresentationProjection {
    let groups = group_candidates(candidates);
    let order = display_order(candidates, &groups, anchor);
    PresentationProjection { groups, order }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationActionEntry {
    /// 0-based index within the current presentation page.
    pub display_index: usize,
    pub canonical: usize,
    pub members: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationActionMap {
    pub page: usize,
    pub page_size: usize,
    pub entries: Vec<PresentationActionEntry>,
}

/// R1-C：一页的展示窗口。
///
/// 统一表达 `page` / `page_size` / 本页 candidate slice / 本页 display groups /
/// `has_next`。它只描述呈现视图，不写 `CompositionState`，也不改变“面板推全量
/// 候选”的现状（`page_candidates_for_present` 仍推全部）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageWindow {
    pub page: usize,
    pub page_size: usize,
    /// 本页候选的 canonical 下标，按展示顺序排列。
    pub order: Vec<usize>,
    /// 本页可见的展示组（任一成员落在 `order` 内）。
    pub groups: Vec<DisplayGroup>,
    pub has_next: bool,
}

impl PageWindow {
    pub fn new(projection: &PresentationProjection, page: usize, page_size: usize) -> Self {
        let page_size = page_size.max(1);
        let start = page.saturating_mul(page_size);
        let total = projection.order.len();
        let end = start.saturating_add(page_size).min(total);
        let order = if start < total {
            projection.order[start..end].to_vec()
        } else {
            Vec::new()
        };
        let groups = projection
            .groups
            .iter()
            .filter(|group| order.iter().any(|index| group.members.contains(index)))
            .cloned()
            .collect();
        Self {
            page,
            page_size,
            order,
            groups,
            has_next: end < total,
        }
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// 本页候选（保持展示顺序）。只读切片，不复制候选对象。
    pub fn candidates<'a>(&self, candidates: &'a [Candidate]) -> Vec<&'a Candidate> {
        self.order
            .iter()
            .filter_map(|index| candidates.get(*index))
            .collect()
    }

    /// 本页 display index → canonical + members 映射。
    pub fn action_map(&self) -> PresentationActionMap {
        let entries = self
            .order
            .iter()
            .enumerate()
            .map(|(display_index, canonical)| {
                let members = self
                    .groups
                    .iter()
                    .find(|group| group.members.contains(canonical))
                    .map(|group| group.members.clone())
                    .unwrap_or_else(|| vec![*canonical]);
                PresentationActionEntry {
                    display_index,
                    canonical: *canonical,
                    members,
                }
            })
            .collect();
        PresentationActionMap {
            page: self.page,
            page_size: self.page_size,
            entries,
        }
    }
}

/// Build the page-local display -> candidate map. The table is presentation
/// state; it must not be folded into SyncFrame or CompositionState.candidates.
pub fn build_action_map(
    projection: &PresentationProjection,
    page: usize,
    page_size: usize,
) -> PresentationActionMap {
    PageWindow::new(projection, page, page_size).action_map()
}

/// Resolve a host display index to the canonical candidate index. Duplicate
/// surfaces remain in `members`; the action targets the canonical path.
pub fn resolve_display_index(map: &PresentationActionMap, display_index: usize) -> Option<usize> {
    map.entries
        .iter()
        .find(|entry| entry.display_index == display_index)
        .map(|entry| entry.canonical)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationFrame {
    pub base_revision: u64,
    pub page: usize,
    pub page_size: usize,
    pub projection: PresentationProjection,
    pub action_map: PresentationActionMap,
    pub focus: Option<usize>,
}

/// Immutable presentation view for one base revision. This is the migration
/// target: current_page/page_size/focus stay in CompositionState only until the
/// host-facing methods are switched to this frame.
impl PresentationFrame {
    /// 当前帧对应的页窗口；`page`/`page_size` 与 `action_map` 同源。
    pub fn page_window(&self) -> PageWindow {
        PageWindow::new(&self.projection, self.page, self.page_size)
    }
}

pub fn build_presentation_frame_from_projection(
    projection: PresentationProjection,
    page: usize,
    page_size: usize,
    base_revision: u64,
    focus: Option<usize>,
) -> PresentationFrame {
    let action_map = build_action_map(&projection, page, page_size);
    PresentationFrame {
        base_revision,
        page,
        page_size: page_size.max(1),
        projection,
        action_map,
        focus,
    }
}

pub fn build_presentation_frame(
    candidates: &[Candidate],
    anchor: Option<usize>,
    page: usize,
    page_size: usize,
    base_revision: u64,
    focus: Option<usize>,
) -> PresentationFrame {
    let projection = presentation_projection(candidates, anchor);
    build_presentation_frame_from_projection(
        projection,
        page,
        page_size,
        base_revision,
        focus,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitTarget {
    Full { anchor: usize },
    Focused { index: usize },
    None,
}

/// Space target: anchor only when focus is the first slot / no explicit focus.
/// A focused later candidate remains a focused-candidate commit.
pub fn resolve_space_target(
    anchor: Option<usize>,
    focus: Option<usize>,
    segment_adjusted: bool,
) -> CommitTarget {
    if segment_adjusted {
        return match focus {
            Some(index) => CommitTarget::Focused { index },
            None => CommitTarget::None,
        };
    }
    match focus {
        None | Some(0) => anchor
            .map(|anchor| CommitTarget::Full { anchor })
            .unwrap_or(CommitTarget::None),
        Some(index) => CommitTarget::Focused { index },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::{CandidateSource, MatchQuality, SentenceAxis};

    fn full(text: &str, head_end: usize, head_chars: usize) -> Candidate {
        Candidate::new(text, 1.0, CandidateSource::Viterbi, 2)
            .with_consumed_end(9)
            .with_word_count(2)
            .with_multi_char_word(true)
            .with_head(head_end, head_chars)
            .with_sentence_axis(SentenceAxis {
                full_sentence: true,
                ..SentenceAxis::default()
            })
    }

    fn partial(text: &str) -> Candidate {
        Candidate::new(text, 1.0, CandidateSource::UserDict, 1)
            .with_consumed_end(2)
            .with_word_count(1)
            .with_match_quality(MatchQuality::Exact)
    }

    #[test]
    fn anchor_selector_skips_partial_and_requires_eligibility() {
        let candidates = vec![partial("爱"), full("爱滑冰", 2, 1), full("唉滑冰", 2, 1)];
        let selection = select_commit_anchor(&candidates, 9, false, false, false);
        assert_eq!(selection.index, Some(1));
        assert_eq!(selection.reason, AnchorReason::FirstEligible);
    }

    #[test]
    fn anchor_selector_is_blocked_by_segment_or_continuation() {
        let candidates = vec![full("爱滑冰", 2, 1)];
        assert_eq!(
            select_commit_anchor(&candidates, 9, true, false, false).reason,
            AnchorReason::BlockedByCompositionState
        );
        assert_eq!(
            select_commit_anchor(&candidates, 9, false, true, false).reason,
            AnchorReason::BlockedByCompositionState
        );
    }

    #[test]
    fn display_order_pins_anchor_and_groups_duplicates() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
            full("爱滑冰", 2, 1),
        ];
        let groups = group_candidates(&candidates);
        assert_eq!(groups.len(), 2);
        let order = display_order(&candidates, &groups, Some(1));
        assert_eq!(order.first(), Some(&1));
        assert!(order.contains(&0));
    }

    #[test]
    fn identity_projection_keeps_display_index_equal_candidate_index() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
        ];
        let projection = identity_projection(&candidates, Some(1));
        assert_eq!(projection.order, vec![1, 0, 2]);
        assert_eq!(projection.groups.len(), 3);
    }

    #[test]
    fn action_map_maps_display_index_to_canonical_candidate() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
        ];
        let projection = presentation_projection(&candidates, Some(1));
        let map = build_action_map(&projection, 0, 5);
        assert_eq!(map.entries[0].canonical, 1);
        assert_eq!(map.entries[0].members, vec![0, 1]);
        assert_eq!(resolve_display_index(&map, 0), Some(1));
        assert_eq!(resolve_display_index(&map, 1), Some(2));
        assert_eq!(resolve_display_index(&map, 99), None);
    }

    #[test]
    fn presentation_frame_keeps_page_and_action_map_consistent() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
        ];
        let frame = build_presentation_frame(&candidates, Some(1), 0, 5, 7, Some(0));
        assert_eq!(frame.base_revision, 7);
        assert_eq!(frame.action_map.entries[0].canonical, 1);
        assert_eq!(frame.projection.order.first(), Some(&1));
    }

    #[test]
    fn interaction_state_is_derived_from_composition() {
        let mut state = CompositionState::default();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            crate::state::composition::CandidateEntry::new("爱", 1, 0)
                .with_consumed_end(2)
                .with_word_count(1),
            crate::state::composition::CandidateEntry::new("爱滑冰", 1, 1)
                .with_consumed_end(9)
                .with_word_count(2)
                .with_multi_char_word(true),
        ]));
        state.candidate.set_candidate_selection(Some((1, 2)));
        let interaction = InteractionState::from_composition(&state);
        assert_eq!(interaction.focus, Some(1));
        assert_eq!(interaction.explicit_selection, Some(1));
    }

    #[test]
    fn presentation_projection_pins_anchor_and_covers_groups() {
        let candidates = vec![full("爱滑冰", 2, 1), full("唉滑冰", 2, 1)];
        let projection = presentation_projection(&candidates, Some(1));
        assert_eq!(projection.order.first(), Some(&1));
        assert_eq!(projection.groups.len(), 2);
    }

    #[test]
    fn space_target_resolution_is_explicit() {
        assert_eq!(
            resolve_space_target(Some(0), None, false),
            CommitTarget::Full { anchor: 0 }
        );
        assert_eq!(
            resolve_space_target(Some(0), Some(2), false),
            CommitTarget::Focused { index: 2 }
        );
        assert_eq!(
            resolve_space_target(Some(0), Some(0), true),
            CommitTarget::Focused { index: 0 }
        );
    }

    /// R1-C oracle: the pre-extraction action-map body, kept test-local.
    fn legacy_action_map(
        projection: &PresentationProjection,
        page: usize,
        page_size: usize,
    ) -> PresentationActionMap {
        let page_size = page_size.max(1);
        let start = page.saturating_mul(page_size);
        let entries = projection
            .order
            .iter()
            .skip(start)
            .take(page_size)
            .enumerate()
            .map(|(display_index, canonical)| {
                let members = projection
                    .groups
                    .iter()
                    .find(|group| group.members.contains(canonical))
                    .map(|group| group.members.clone())
                    .unwrap_or_else(|| vec![*canonical]);
                PresentationActionEntry {
                    display_index,
                    canonical: *canonical,
                    members,
                }
            })
            .collect();
        PresentationActionMap {
            page,
            page_size,
            entries,
        }
    }

    #[test]
    fn display_group_parity() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
            full("爱", 2, 1),
        ];
        let groups: Vec<PresentationGroup> = group_candidates(&candidates);

        // 旧实现按 surface 首次出现分组；key/canonical/members 必须逐项一致。
        let legacy: Vec<(String, usize, Vec<usize>)> = {
            let mut legacy: Vec<(String, usize, Vec<usize>)> = Vec::new();
            for (index, candidate) in candidates.iter().enumerate() {
                if let Some(group) = legacy.iter_mut().find(|(s, _, _)| *s == candidate.text) {
                    group.2.push(index);
                } else {
                    legacy.push((candidate.text.clone(), index, vec![index]));
                }
            }
            legacy
        };
        assert_eq!(groups.len(), legacy.len());
        for (group, (surface, canonical, members)) in groups.iter().zip(&legacy) {
            assert_eq!(group.key.as_str(), surface.as_str());
            assert_eq!(group.surface(), surface.as_str());
            assert_eq!(group.canonical, *canonical);
            assert_eq!(group.members, *members);
        }
    }

    #[test]
    fn page_window_parity() {
        let candidates = vec![
            full("爱滑冰", 2, 1),
            full("唉滑冰", 2, 1),
            full("爱滑冰", 2, 1),
            full("爱情", 2, 1),
            full("爱", 2, 1),
            full("唉", 2, 1),
            full("矮", 2, 1),
        ];
        let projection = presentation_projection(&candidates, Some(1));
        let total = projection.order.len();

        for &(page, size) in &[(0usize, 5usize), (1, 5), (2, 5), (0, 0), (1, 2), (9, 5)] {
            let window = PageWindow::new(&projection, page, size);
            let page_size = size.max(1);
            let start = page.saturating_mul(page_size);
            let end = start.saturating_add(page_size).min(total);
            let want_order: Vec<usize> = if start < total {
                projection.order[start..end].to_vec()
            } else {
                Vec::new()
            };

            assert_eq!(window.page, page);
            assert_eq!(window.page_size, page_size);
            assert_eq!(window.order, want_order, "page={page} size={size}");
            assert_eq!(window.has_next, end < total, "page={page} size={size}");
            assert_eq!(window.len(), want_order.len());
            assert!(!window.has_next || !window.is_empty());
            assert_eq!(
                window.action_map(),
                legacy_action_map(&projection, page, size),
                "action map parity page={page} size={size}"
            );

            let page_candidates = window.candidates(&candidates);
            assert_eq!(page_candidates.len(), want_order.len());
            for (candidate, index) in page_candidates.iter().zip(&want_order) {
                assert_eq!(candidate.text, candidates[*index].text);
            }
        }

        let frame = build_presentation_frame(&candidates, Some(1), 1, 2, 7, Some(0));
        assert_eq!(
            frame.page_window(),
            PageWindow::new(&frame.projection, 1, 2)
        );
        assert_eq!(frame.page_window().action_map(), frame.action_map);
    }
}
