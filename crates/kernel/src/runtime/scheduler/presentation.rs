//! Scheduler sub-module: Presentation & Projection (Candidate Display, Page Navigation, Caret Painting).

use super::*;

impl Scheduler {
    /// 把 CoreState 的组合内逻辑光标写进当前帧（REQ-2 行内高亮用）。
    ///
    /// 下发值为 **display_preedit** 上的 UTF-8 字节偏移（非 raw 字符下标）。
    pub fn publish_preedit_caret(&self) {
        let state = self.store.get();
        self.present
            .set_preedit_caret(state.display_caret_utf8_offset());
        self.present
            .set_preedit_spans(&state.display_preedit_spans());
    }

    /// 光标移动后重画组合窗（caret 变了 → 属性高亮位置变），
    /// 不新增提交 / H（复用翻页重画同一条 PresentSink 通道）。
    pub(super) fn present_current_preedit_after_caret(&self) {
        self.present_current_candidate_page(UpdateFlag::FullRefresh);
    }

    /// OutputOnly re-render. Composition Fact is unchanged.
    pub fn rerender_output_projection(&self) {
        if has_active_composition(&self.store.get()) {
            self.present_current_candidate_page(UpdateFlag::FullRefresh);
        }
    }

    /// 用户翻页锁定：通知 UI 整页候选进入锁定态（PageTurnLock）
    pub fn page_lock(&self) {
        let epoch = self.store.epoch();
        self.present.page_lock(epoch);
    }

    /// 翻页导航：更新 CompositionState 的 current_page
    pub fn page_navigate(&self, delta: i32) {
        let state = self.store.get();
        if let Some(frame) = self.live_presentation_frame(&state) {
            let page_size = frame.page_size.max(1);
            let total = frame.projection.order.len();
            let pages = total.div_ceil(page_size);
            let new_page = if delta > 0 {
                (frame.page + delta as usize).min(pages.saturating_sub(1))
            } else {
                frame.page.saturating_sub((-delta) as usize)
            };
            let start = new_page.saturating_mul(page_size);
            let canonical = frame.projection.order.get(start).copied();
            let mut next = (*state).clone();
            next.candidate.set_current_page(new_page);
            next.candidate
                .set_candidate_selection(canonical.map(|canonical| (canonical, canonical + 1)));
            self.store.set(Arc::new(next));
            self.present_current_candidate_page(UpdateFlag::PageTurnLock);
            return;
        }
        let new_state = state.with_page(delta as isize);
        self.store.set(Arc::new(new_state));
    }

    fn frame_page_size(state: &CompositionState) -> usize {
        state.page_size().max(1)
    }

    fn entry_to_candidate(entry: &CandidateEntry) -> Candidate {
        let source = CandidateSource::from_u8(entry.source_id);
        let mut candidate = Candidate::new(
            entry.text.clone(),
            entry.weight,
            source,
            entry.consumed_syllable_count,
        )
        .with_match_quality(entry.match_quality)
        .with_provenance(entry.provenance)
        .with_consumed_end(entry.consumed_end)
        .with_word_count(entry.word_count)
        .with_multi_char_word(entry.has_multi_char_word)
        .with_singles_confident(entry.singles_confident)
        .with_syllable_ends(entry.syllable_ends.clone());
        if !entry.reading.is_empty() {
            candidate = candidate.with_reading(entry.reading.clone());
        }
        candidate
    }

    fn live_presentation_frame(
        &self,
        state: &CompositionState,
    ) -> Option<crate::runtime::commit_frame::PresentationFrame> {
        if state.is_per_char_selecting() {
            return None;
        }
        let candidates: Vec<Candidate> = state
            .candidates()
            .iter()
            .map(Self::entry_to_candidate)
            .collect();
        let anchor = (!state.sentence.is_empty() && !state.segment_adjusted).then_some(0);
        let page_size = state.page_size().max(1);
        let projection = crate::runtime::commit_frame::presentation_projection(&candidates, anchor);
        let page_start = state.current_page().saturating_mul(page_size);
        let focus = state
            .candidate_selection()
            .map(|(flat, _)| flat)
            .and_then(|flat| {
                // O(N)：先找包含 flat 的唯一组，再在 order 里定位其代表下标。
                let target_canonical = projection
                    .groups
                    .iter()
                    .find(|group| group.members.contains(&flat))
                    .map(|group| group.canonical)?;
                projection
                    .order
                    .iter()
                    .position(|&canonical| canonical == target_canonical)
            })
            .or_else(|| (page_start < projection.order.len()).then_some(page_start));
        Some(
            crate::runtime::commit_frame::build_presentation_frame_from_projection(
                projection,
                state.current_page(),
                page_size,
                state.candidate_set_revision(),
                focus,
            ),
        )
    }

    pub(super) fn move_candidate_focus(&self, delta: isize) -> bool {
        let state = self.store.get();
        let Some(frame) = self.live_presentation_frame(&state) else {
            return false;
        };
        let total = frame.projection.order.len();
        if total == 0 {
            return false;
        }
        let page_size = frame.page_size.max(1);
        let current = frame
            .focus
            .unwrap_or_else(|| state.current_page().saturating_mul(page_size))
            .min(total.saturating_sub(1));
        let next = (current as isize + delta).clamp(0, total as isize - 1) as usize;
        let canonical = frame.projection.order[next];
        let mut next_state = (*state).clone();
        next_state.candidate.set_current_page(next / page_size);
        next_state
            .candidate
            .set_candidate_selection(Some((canonical, canonical + 1)));
        self.store.set(Arc::new(next_state));
        self.present_current_candidate_page(UpdateFlag::FullRefresh);
        true
    }

    pub(super) fn space_action_for(&self, composing: &CompositionState) -> SpaceAction {
        if self.is_table() {
            return SpaceAction::CommitFull;
        }
        let raw = composing.preedit_str();
        let interaction =
            crate::runtime::commit_frame::InteractionState::from_composition(composing);
        let focus = interaction.focus.unwrap_or(
            composing
                .current_page()
                .saturating_mul(composing.page_size().max(1)),
        );
        // P3-B: explicit target resolver. The anchor is only the eligible
        // full-span candidate selected by CommitAnchorSelector; focus 0/None
        // means Full, a later focused candidate remains Focused.
        // P3 anchor selection already fixed the committed full-span candidate
        // at index 0; the action resolver only needs that anchor identity.
        let anchor = if composing.sentence.is_empty() || composing.segment_adjusted {
            None
        } else {
            Some(0usize)
        };
        let target = crate::runtime::commit_frame::resolve_space_target(
            anchor,
            Some(focus),
            composing.segment_adjusted,
        );
        if matches!(
            target,
            crate::runtime::commit_frame::CommitTarget::Full { .. }
        ) {
            return SpaceAction::CommitFull;
        }
        // Legacy fallback for a sentence with no eligible candidate row.
        if anchor.is_none() && composing.commits_composition_sentence() {
            return SpaceAction::CommitFull;
        }
        let frozen_end = composing
            .segment_model
            .constraints
            .iter()
            .filter(|c| {
                c.mode == crate::protocol::segment::SpanMode::Frozen
                    && c.source == crate::protocol::segment::SpanSource::UserSelection
            })
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
            &raw[frozen_end..]
        } else {
            &raw
        };
        let slot = composing.candidates().get(focus);
        let (text, end, wc, multi, singles) = match slot {
            Some(c) => (
                c.text.as_str(),
                c.consumed_end,
                c.word_count,
                c.has_multi_char_word,
                c.singles_confident,
            ),
            None => (decode_raw, decode_raw.len(), 0, false, false),
        };
        let has_abbrev = composing.candidates().iter().any(|c| {
            let src = CandidateSource::from_u8(c.source_id);
            src.is_abbrev_or_correction()
        });
        let abbrev_hit = has_abbrev
            || (self.split_syllables(decode_raw).is_empty()
                && composing.candidates().iter().any(|c| {
                    !c.text.is_empty() && !c.text.chars().any(|ch| ch.is_ascii_alphabetic())
                }));
        decode_policy::space_action(
            &self.decode_trie(),
            decode_raw,
            text,
            end,
            wc,
            multi,
            singles,
            abbrev_hit,
        )
    }

    pub fn present_enhancement_projection(&self) {
        let state = self.store.get();
        let mut freeze = crate::runtime::admission::enhancement_projection(&state);
        if !state.candidates().is_empty() && !state.refinement_overlay().is_empty() {
            let lambda = self.neural_fusion_lambda();
            let local: Vec<(String, f32)> = state
                .candidates()
                .iter()
                .map(|entry| (entry.text.clone(), entry.weight))
                .collect();
            let neural: Vec<(String, f32)> = state
                .refinement_overlay()
                .iter()
                .map(|entry| (entry.text.clone(), entry.weight))
                .collect();
            let tail = fuse_enhancement_tail(&local, &neural, lambda);
            let stable = freeze.first().cloned().unwrap_or_else(|| {
                Candidate::new(local[0].0.clone(), local[0].1, CandidateSource::Viterbi, 0)
                    .with_provenance(CandidateProvenance::Lexical)
            });
            // INV-07：overlay 必须是 Slot 1..N。`fuse_enhancement_tail` 只对 local tail
            // 重排，不会带回 local 里不存在的 overlay 行，故需在此补齐。
            let mut rows: Vec<(String, bool)> = tail
                .into_iter()
                .map(|text| {
                    let from_neural = neural.iter().any(|(surface, _)| surface == &text);
                    (text, from_neural)
                })
                .collect();
            for (surface, _) in &neural {
                if *surface == stable.text {
                    continue;
                }
                if !rows.iter().any(|(text, _)| text == surface) {
                    rows.push((surface.clone(), true));
                }
            }
            let mut fused = Vec::with_capacity(rows.len() + 1);
            fused.push(stable);
            for (text, from_neural) in rows {
                let provenance = if from_neural {
                    state.enhancement_provenance
                } else {
                    CandidateProvenance::Lexical
                };
                let source = if from_neural {
                    CandidateSource::AiRerank
                } else {
                    CandidateSource::Viterbi
                };
                fused.push(Candidate::new(text, 1.0, source, 0).with_provenance(provenance));
            }
            freeze = fused;
        }
        if freeze.is_empty() {
            return;
        }
        let gap = self.last_key_gap_ms(now_ms());
        let flag = if state.speculative_emphasized || gap >= 200 {
            UpdateFlag::FullRefresh
        } else {
            UpdateFlag::SilentReorder
        };
        self.present.fast_freeze_with_flag(
            page_candidates_for_present(&freeze, state.current_page(), state.page_size()),
            state.epoch,
            self.paint_preedit(&state.display_preedit_str()),
            flag,
        );
        self.publish_candidate_highlight();
    }

    /// True when a post-frame AdmissionApply still needs FrameReady.
    ///
    /// Neural path: Slot 1..N overlay and/or SpeculativeSlot.
    /// ROW3 side-car (prefix / ghost bank): non-empty suggestion bank.
    pub fn take_enhancement_pending(&self) -> bool {
        if !self.enhancement_pending.swap(false, Ordering::AcqRel) {
            return false;
        }
        let s = self.store.get();
        if !s.refinement_overlay().is_empty() || s.speculative_slot().is_some() {
            return true;
        }
        !self.ghost_state.lock().unwrap().is_empty()
    }

    /// Base Frame execution_state. Orthogonal to Consumed | PassedThrough.
    pub fn paint_execution_state(&self) -> u32 {
        let mut mask = self.refining_mask.load(Ordering::Acquire);
        if self.continuation_pending() {
            mask |= AURI_EXEC_CONTINUATION_REQUESTING;
        }
        mask
    }

    /// Last presented-frame id confirmed by OutcomeTransition.
    pub fn last_acked_frame_id(&self) -> u64 {
        self.last_acked_frame_id.load(Ordering::Acquire)
    }

    /// Base Frame paint identity. Uses the FactTransition reservation when present.
    pub fn take_paint_frame_id(&self) -> u64 {
        self.frame_ids.take_paint()
    }

    /// FrameReady identity. Never steals a reserved Base Frame id.
    pub fn allocate_frame_id(&self) -> u64 {
        self.frame_ids.allocate()
    }

    /// ABI 候选选择（SEM-CAND-01）：按当前呈现页的相对索引选择候选。
    ///
    /// 呈现帧只包含当前页，宿主 click / 数字键回传的是页内索引。
    /// §31A：click = SelectionActivate → 与数字键/Space 同一 `space_action` 分类：
    /// - 前缀候选（CommitClause）→ 分段提交：提交前缀、残部重解码继续组合（不 clear）；
    /// - 其余（Full/RawAscii/PerChar 分类）→ `reduce_select` 全量提交 + clear。
    /// 索引越界 → 透传（返回 false，不消费）。
    ///
    /// 逐字选择相位候选在 `char_candidates`（`candidates` 为空）：走
    /// `apply_per_char_choose` 锁定单字（与数字键/Space 同一路径）。
    pub fn select_candidate(&self, index: usize) -> bool {
        let state = self.store.get();
        if state.is_per_char_selecting() {
            let Some(global) = state.page_local_to_global(index) else {
                return false;
            };
            return self.apply_per_char_choose(global, state.epoch);
        }
        let global = if let Some(frame) = self.live_presentation_frame(&state) {
            match crate::runtime::commit_frame::resolve_display_index(&frame.action_map, index) {
                Some(global) => global,
                None => return false,
            }
        } else {
            match state.page_local_to_global(index) {
                Some(global) => global,
                None => return false,
            }
        };
        let Some(entry) = state.candidates().get(global) else {
            return false;
        };
        let raw = state.preedit_str();
        let selected_text = entry.text.clone();
        let frozen_end = state
            .segment_model
            .constraints
            .iter()
            .filter(|c| {
                c.mode == crate::protocol::segment::SpanMode::Frozen
                    && c.source == crate::protocol::segment::SpanSource::UserSelection
            })
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
            &raw[frozen_end..]
        } else {
            &raw
        };
        // ★ §31A：click = SelectionActivate → 与数字键同一 selection_commit_action 分类。
        //   前缀候选 → Clause-commit：提交前缀、残部继续组合；
        //   只有最终提交才清 UI（回归：无条件 present.clear 会隐藏残部输入条）。
        let act =
            decode_policy::selection_commit_action(decode_raw, &selected_text, entry.consumed_end);
        if let SpaceAction::CommitClause { consumed_end } = act {
            if consumed_end > 0 && consumed_end < decode_raw.len() {
                // 与数字键 / 空格同幅：统一走 commit_clause_span。
                let epoch = state.epoch + 1;
                let commit_text = if state.accumulated_chars.is_empty() {
                    selected_text.clone()
                } else {
                    format!("{}{}", state.accumulated_chars.join(""), selected_text)
                };
                let mut bridge = (*state).clone();
                bridge.epoch = epoch;
                self.sync_composition_generation(&state, &bridge);
                self.store.set(std::sync::Arc::new(bridge));
                let current = self.store.get();
                self.commit_clause_span(
                    &state,
                    &commit_text,
                    frozen_end.saturating_add(consumed_end),
                    &current,
                );
                return true;
            }
        }
        let token = OpaqueToken::from_index(entry.index, entry.source_id, state.epoch);
        let old_preedit = raw;
        let output = reduce_select(&state, token, state.epoch);
        // clause 提交（reduce_select 的 CommitClause）preedit 仍有残部，
        // 不能当作整段组合提交去学习；只有整段清空的 Commit 才学习。
        let full_commit = output.state.preedit.is_empty() && output.state.candidates().is_empty();
        let committed = output.commands.iter().find_map(|c| match c {
            Command::Commit(text) => Some(text.clone()),
            _ => None,
        });
        if committed.is_none() {
            // Path B: 行内冻结（FrozenSpan）
            let new_state = output.state;
            let out = self.execute_pipeline(new_state);
            self.sync_composition_generation(&state, &out.state);
            self.store.set(std::sync::Arc::new(out.state));
            let current = self.store.get();
            self.present.fast_freeze(
                page_candidates_for_present(
                    &out.freeze_candidates,
                    current.current_page(),
                    current.page_size(),
                ),
                current.epoch,
                self.paint_preedit(&out.preedit),
            );
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            if !self.is_table() {
                self.arm_post_frame_enhancement(&out.plan, out.local_pool, &out.preedit, &current);
                let page_texts: Vec<String> = page_candidates_for_present(
                    &out.freeze_candidates,
                    current.current_page(),
                    current.page_size(),
                )
                .into_iter()
                .map(|c| c.text)
                .collect();
                self.sync_post_frame_emoji_suggestion(&current);
                self.sync_post_frame_prefix_completion(&current, &page_texts);
            }
            return true;
        }
        self.publish_mode_switch(output);
        if let Some(text) = committed {
            let explicit = index != 0 || state.current_page() > 0;
            self.record_commit_learning_with_explicit(&text, &state, full_commit, Some(explicit));
            let mut assembled = state.assembled_draft();
            if !assembled.ends_with(text.as_str()) {
                if text.starts_with(&assembled) {
                    assembled = text.clone();
                } else {
                    assembled.push_str(&text);
                }
            }
            let raw_anchor = if !state.learning_raw_anchor.is_empty() {
                state.learning_raw_anchor.clone()
            } else {
                old_preedit.clone()
            };
            // 用户拼出的整词进历史；单次点选静态整词不写用户词典。
            if !state.assembled_draft().is_empty() {
                self.record_composed_learning(&raw_anchor, &assembled);
            }
        }
        let epoch = self.store.get().epoch;
        self.cancel_in_flight_ai(epoch);
        // Select emits Commit only; mirror precomposition clear after commit.
        self.present.clear(epoch);
        true
    }

    /// ABI 候选翻页（SEM-CAND-01）：direction > 0 = Next，< 0 = Previous。
    ///
    /// 复用 `CompositionState::with_page` 的钳制语义（边界饱和，不越界）。
    /// 有候选时始终消费按键（避免 PageDown 漏到应用）；翻页后呈现当前页并高亮第一项。
    /// direction == 0 由 ABI 层拒绝。
    ///
    /// 向后翻且接近末页时，触发简拼整词 L1（谓词查库追加），不抬 sidecar Top-N。
    pub fn flip_page(&self, direction: i32) -> bool {
        let state = self.store.get();
        if state.active_candidates().is_empty()
            || state.password_mode
            || self.effective_policy().suppresses_ime_engagement()
        {
            return false;
        }
        let delta: isize = if direction > 0 {
            1
        } else if direction < 0 {
            -1
        } else {
            return false;
        };
        if delta > 0 {
            self.maybe_expand_abbrev_wholes_l1();
        }
        let state = self.store.get();
        if state.is_per_char_selecting() {
            let new_state = state.with_page(delta);
            self.store.set(Arc::new(new_state));
            self.present_current_candidate_page(UpdateFlag::PageTurnLock);
            return true;
        }
        self.page_navigate(direction);
        true
    }

    /// 纯简拼组合接近末页时，追加 L1 整词（`query_prefix_filtered`），保持当前页码。
    pub(super) fn maybe_expand_abbrev_wholes_l1(&self) {
        let state = self.store.get();
        if state.is_per_char_selecting() || state.password_mode {
            return;
        }
        let raw: String = state.preedit.iter().collect();
        if raw.len() < 2 || raw.len() > 12 || !raw.bytes().all(|b| b.is_ascii_lowercase()) {
            return;
        }
        let active = state.active_candidates();
        let full_len = active
            .iter()
            .take_while(|e| e.consumed_end == 0 || e.consumed_end >= raw.len())
            .count();
        let page_size = state.page_size().max(1);
        let full_pages = full_len.div_ceil(page_size);
        // 接近全长简拼整词末两页才拉 L1，不被后续前缀阶梯与首声母全量单字档推迟。
        if full_pages > 0 && state.current_page() + 2 < full_pages {
            return;
        }
        {
            let attempted = self.abbrev_l1_attempted.lock().unwrap();
            if *attempted == raw {
                return;
            }
        }
        let cfg = self.config.read().unwrap().clone();
        let pool =
            crate::foundation::decode_policy::candidate_pool_limit(false, cfg.max_candidates);
        let phrase_count = active
            .iter()
            .filter(|e| {
                !(e.text.chars().count() == 1 && e.consumed_end > 0 && e.consumed_end < raw.len())
            })
            .count();
        let room = pool.saturating_sub(phrase_count);
        if room == 0 {
            *self.abbrev_l1_attempted.lock().unwrap() = raw;
            return;
        }
        let exclude: Vec<String> = active.iter().map(|e| e.text.clone()).collect();
        let more = self.expand_abbrev_wholes(&raw, &exclude, room);
        *self.abbrev_l1_attempted.lock().unwrap() = raw.clone();
        if more.is_empty() {
            return;
        }
        let mut next_entries: Vec<CandidateEntry> = active.to_vec();
        // L1 全长整词插在既有全长段末尾，保持「全长整词 → 前缀阶梯 → 首声母单字」桶序。
        let tail = next_entries.split_off(full_len);
        for (i, c) in more.into_iter().enumerate() {
            // 追加路径不携带 consumed syllable 数（与既有行为一致）；其余字段由
            // `from_candidate` 统一映射。
            next_entries.push(CandidateEntry::from_candidate(&c, full_len + i).with_consumed(0));
        }
        next_entries.extend(tail);
        for (idx, entry) in next_entries.iter_mut().enumerate() {
            entry.index = idx;
        }
        let mut next = (*state).clone();
        next.candidate.set_candidates(Arc::from(next_entries));
        // 追加不得把用户踢回首页。
        next.candidate
            .set_current_page(state.candidate.current_page());
        next.candidate.advance_set_revision();
        self.sync_composition_generation(&state, &next);
        self.store.set(Arc::new(next));
    }

    pub(super) fn present_current_candidate_page(&self, flag: UpdateFlag) {
        let state = self.store.get();
        // 发**全部**展示组（宿主自行分页 → 有 ▲/▼ 按钮）；label 用组序号。
        let frame = self.live_presentation_frame(&state);
        let cands: Vec<Candidate> = if let Some(frame) = &frame {
            frame
                .projection
                .order
                .iter()
                .enumerate()
                .filter_map(|(i, canonical)| {
                    state.candidates().get(*canonical).map(|entry| {
                        labeled_page_candidate(Self::entry_to_candidate(entry), i % 10)
                    })
                })
                .collect()
        } else {
            state
                .active_candidates()
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let mut candidate = Candidate::new(
                        e.text.clone(),
                        0.0,
                        CandidateSource::from_u8(e.source_id),
                        1,
                    )
                    .with_match_quality(e.match_quality);
                    if !e.reading.is_empty() {
                        candidate = candidate.with_reading(e.reading.clone());
                    }
                    labeled_page_candidate(candidate, i % 10)
                })
                .collect()
        };
        self.present.fast_freeze_with_flag(
            cands,
            state.epoch,
            self.paint_preedit(&state.display_preedit_str()),
            flag,
        );
        // fast_freeze 默认 highlighted=0；覆盖为当前焦点（页内相对下标）。
        self.publish_candidate_highlight();
        if flag == UpdateFlag::PageTurnLock {
            self.page_lock();
        }
    }

    /// 统计当前候选按表面去重后的总项数（等价于 `presentation_projection.order.len()`），
    /// 避免在渲染/高亮热路径克隆全部 `Candidate` 与构造完整 `PresentationFrame`。
    fn unique_candidate_count(state: &CompositionState) -> usize {
        let cands = state.candidates();
        if cands.len() <= 1 {
            return cands.len();
        }
        let mut seen: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(cands.len());
        for c in cands.iter() {
            seen.insert(c.text.as_str());
        }
        seen.len()
    }

    /// 把 CoreState 的候选焦点写进帧（页内相对；宿主叠 page×page_size）。
    pub(super) fn publish_candidate_highlight(&self) {
        let state = self.store.get();
        let hi = if state.is_per_char_selecting() {
            state.focused_page_local_index().map(|i| i as u32)
        } else if state.candidate_selection().is_none() {
            let page_size = state.page_size().max(1);
            let page_start = state.current_page().saturating_mul(page_size);
            let has_focus = if page_start == 0 {
                !state.candidates().is_empty()
            } else {
                page_start < Self::unique_candidate_count(&state)
            };
            if has_focus {
                Some((page_start % page_size) as u32)
            } else {
                state.focused_page_local_index().map(|i| i as u32)
            }
        } else {
            self.live_presentation_frame(&state)
                .and_then(|frame| frame.focus)
                .map(|focus| (focus % Self::frame_page_size(&state)) as u32)
                .or_else(|| state.focused_page_local_index().map(|i| i as u32))
        };
        self.present.set_highlighted(hi);
    }

    /// 当前候选页索引（`ime_candidates_t.page` 来源）。
    pub fn current_page(&self) -> usize {
        self.store.get().current_page()
    }

    /// 当前作用域候选总数（跨页），供适配层构造可分页的 IBus LookupTable。
    ///
    /// 呈现用只读派生量，不进 CoreState。宿主只有知道总数才能判断
    /// 「是否还有下一页」，进而画出 ▲/▼ 翻页按钮。
    pub fn active_candidate_total(&self) -> usize {
        let state = self.store.get();
        if state.is_per_char_selecting() {
            state.active_candidates().len()
        } else {
            Self::unique_candidate_count(&state)
        }
    }

    /// 当前页容量（候选窗每页条数）。
    pub fn candidate_page_size(&self) -> usize {
        let state = self.store.get();
        if state.is_per_char_selecting() {
            state.page_size()
        } else {
            state.page_size().max(1)
        }
    }

    /// ABI 候选删除（SEM-CAND-01）：按绝对索引删除用户词。
    ///
    /// 复用 `remove_user_word`（用户词典删除）。索引越界或非用户词 → false（透传）。
    /// 注：删除后不立即重解码，候选窗口由宿主在随后输入时刷新（保守语义）。
    pub fn delete_candidate(&self, index: usize) -> bool {
        let state = self.store.get();
        // ABI passes the absolute display index. With grouped presentation it
        // must resolve through the same order before touching the candidate.
        let global = self
            .live_presentation_frame(&state)
            .and_then(|frame| frame.projection.order.get(index).copied())
            .unwrap_or(index);
        let Some(entry) = state.candidates().get(global) else {
            return false;
        };
        let surface = entry.text.clone();
        let removed_word = self.remove_user_word(&surface);
        // P6 Dismiss：删除候选同时对当前键下的 History 记录表达“不喜欢”，
        // 停止召回并清除派生近期证据；不是 Forget（记录仍在，可再次提交解除）。
        let key = state.preedit_str();
        let dismissed = !key.is_empty()
            && self
                .input_history
                .dismiss_scoped(self.current_input_scheme(), &key, &surface);
        let habit_dismissed = !key.is_empty()
            && self
                .segment_habit
                .dismiss_scoped(self.current_input_scheme(), &key, &surface);
        removed_word || dismissed || habit_dismissed
    }
}
