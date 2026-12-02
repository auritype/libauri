//! Scheduler sub-module: Commit Authorization & Host Mutation Delivery (Clause Commit, Per-Char Choose, Compensation).

use super::*;

impl Scheduler {
    /// 音节切分失败时，Shift+←/→ 按一个字符移动组合区光标。
    pub(super) fn nudge_caret_by_char(&self, dir: isize) -> bool {
        let state = self.store.get();
        let len = state.preedit_str().chars().count();
        let caret = state.caret.offset.min(len);
        let next = if dir < 0 {
            if caret == 0 {
                return true;
            }
            caret - 1
        } else if caret >= len {
            return true;
        } else {
            caret + 1
        };
        let mut next_state = (*state).clone();
        next_state.caret =
            crate::protocol::event::CaretPosition::new(next_state.caret.coordinate_space, next);
        self.store.set(std::sync::Arc::new(next_state));
        self.present_current_preedit_after_caret();
        self.publish_preedit_caret();
        true
    }

    /// 逐字选择：进入相位 —— 左起音节队列，查询首音节单字候选。
    pub(super) fn handle_enter_per_char(&self, pinyin: &str, epoch: u64) {
        let syllables = self.split_syllables(pinyin);
        let old_state = self.store.get();
        if syllables.is_empty() {
            // 退化上屏同样是 Commit：走 commit_text 统一记簿（G15/G17）。
            self.commit_text(pinyin, &old_state);
            let mut new_state = (*old_state).clone();
            new_state.preedit.clear();
            new_state.candidate.set_candidates(std::sync::Arc::new([]));
            new_state.remaining_syllables.clear();
            new_state.accumulated_chars.clear();
            new_state
                .candidate
                .set_char_candidates(std::sync::Arc::new([]));
            new_state.segment_model = SegmentModel::new();
            new_state.mode = InputMode::Native;
            new_state.epoch = epoch;
            self.sync_composition_generation(&old_state, &new_state);
            self.store.set(std::sync::Arc::new(new_state));
            // 退化提交 + 清空后刷新统一观察点快照（旧异步结果依赖维度立即失效）。
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            return;
        }

        let first_syl = syllables[0].clone();
        let mut entries = self.query_char(&first_syl);
        if entries.is_empty() {
            entries.push(
                Candidate::new(first_syl.clone(), 0.0, CandidateSource::Viterbi, 0)
                    .with_word_count(0)
                    .with_consumed_end(first_syl.len()),
            );
        }

        let cands: Vec<Candidate> = entries
            .iter()
            .map(|e| Candidate::new(e.text.clone(), e.weight, CandidateSource::Jianpin, 1))
            .collect();
        let candidates: Vec<CandidateEntry> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| CandidateEntry::from_char_candidate(e, i))
            .collect();

        let page_size = self.store.get().page_size();
        let mut new_state = (*old_state).clone();
        new_state.mode = InputMode::Native;
        new_state.remaining_syllables = syllables;
        new_state
            .candidate
            .set_char_candidates(std::sync::Arc::from(candidates));
        new_state.candidate.set_candidates(std::sync::Arc::new([]));
        new_state.epoch = epoch;
        new_state.candidate.set_current_page(0);

        self.present.fast_freeze(
            page_candidates_for_present(&cands, 0, page_size),
            epoch,
            self.paint_preedit(&new_state.display_preedit_str()),
        );

        // 进入逐字填充 remaining_syllables 是语义变更（G10）；若 reducer FT
        // 已同步过同值，则 diff 为空不会双计数。
        self.sync_composition_generation(&old_state, &new_state);
        self.store.set(std::sync::Arc::new(new_state));
        // 进入逐字后候选集改变，同步统一观察点快照（否则单字候选帧与快照不匹配）。
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
    }

    /// 逐字选择：选完一字，查询下一个（最左未锁定）音节候选
    pub(super) fn handle_next_per_char(
        &self,
        accumulated: &[String],
        remaining: &[String],
        epoch: u64,
    ) {
        if remaining.is_empty() {
            return;
        }
        let next_syl = &remaining[0];
        let mut entries = self.query_char(next_syl);
        if entries.is_empty() {
            entries.push(
                Candidate::new(next_syl.clone(), 0.0, CandidateSource::Viterbi, 0)
                    .with_word_count(0)
                    .with_consumed_end(next_syl.len()),
            );
        }

        let cands: Vec<Candidate> = entries
            .iter()
            .map(|e| Candidate::new(e.text.clone(), e.weight, CandidateSource::Jianpin, 1))
            .collect();

        let candidates: Vec<CandidateEntry> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| CandidateEntry::from_char_candidate(e, i))
            .collect();

        let page_size = self.store.get().page_size();
        let mut new_state = (*self.store.get()).clone();
        new_state.accumulated_chars = accumulated.to_vec();
        new_state.remaining_syllables = remaining.to_vec();
        new_state
            .candidate
            .set_char_candidates(std::sync::Arc::from(candidates));
        new_state.candidate.set_current_page(0);
        new_state.epoch = epoch;

        self.present.fast_freeze(
            page_candidates_for_present(&cands, 0, page_size),
            epoch,
            self.paint_preedit(&new_state.display_preedit_str()),
        );

        self.store.set(std::sync::Arc::new(new_state));
        // 逐字中间相位呈现新单字候选：与进入逐字同幅刷新统一观察点快照。
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
    }

    /// 分段提交：上屏 `text`，并把 `raw[consumed_end..]` 残部放回组合态
    /// （`consumed_end >= raw.len()` 时退化为整段提交 + 学习路径）。
    ///
    /// 唯一 CommitClause 收尾：数字键 / 鼠标 click / 空格页首前缀 同幅——
    /// 先取消旧完整拼音的在途 AI，再 commit，再 reinstate 残部并刷新 snapshot。
    pub(super) fn commit_clause_span(
        &self,
        old_state: &CompositionState,
        text: &str,
        consumed_end: usize,
        current: &CompositionState,
    ) {
        let raw = old_state.preedit_str();
        let mut clauses = old_state.committed_clauses.clone();
        clauses.push(text.to_string());
        let anchor = if old_state.learning_raw_anchor.is_empty() {
            raw.clone()
        } else {
            old_state.learning_raw_anchor.clone()
        };
        let mut context: Vec<String> = old_state.context.to_vec();
        context.push(text.to_string());
        if context.len() > CompositionState::MAX_CONTEXT_LEN {
            context.remove(0);
        }
        if consumed_end < raw.len() {
            // 半截前缀：key = 当前段实际消耗的拼音，不含残部。
            let selected_surface = Self::clause_selected_surface(old_state, text);
            self.record_clause_prefix_learning(old_state, selected_surface, consumed_end);
            // 先 cancel（与 click 同序）：避免旧 ResultStamp 命中残部脏精排。
            self.cancel_in_flight_ai(current.epoch);
            // 分段提交（残部继续组合）不参与单字链 → 断链。
            self.commit_text(text, current);
            let mut pre_st = (*self.store.get()).clone();
            pre_st.committed_clauses = clauses;
            pre_st.learning_raw_anchor = anchor;
            pre_st.context = std::sync::Arc::from(context);
            pre_st.revision = pre_st.revision.saturating_add(1);
            let new_state = std::sync::Arc::new(pre_st);
            self.sync_composition_generation(current, &new_state);
            self.store.set(new_state);

            self.reinstate_composing_remainder(&raw[consumed_end..], current.epoch);
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
        } else {
            self.commit_text(text, current);
            // 末段提交：`clauses` 已包含本次上屏文本，且锚点是整段原始拼音。
            // 造词进输入历史（不写用户词典）——只记最后一段会把「xiangmendou→陡」记错。
            self.record_composed_learning(&anchor, &clauses.concat());
        }
    }

    /// Absolute byte end of a CommitClause selection, or `None` if not clause.
    /// Used so digit SelectionActivate shares `commit_clause_span` with click/Space.
    pub(super) fn clause_commit_absolute_end(
        old_state: &CompositionState,
        commit_text: &str,
    ) -> Option<usize> {
        let acc = old_state.accumulated_chars.concat();
        let entry = old_state.candidates().iter().find(|c| {
            if acc.is_empty() {
                c.text == commit_text
            } else {
                format!("{acc}{}", c.text) == commit_text
            }
        })?;
        let raw = old_state.preedit_str();
        let frozen_end = old_state.frozen_prefix_byte_end();
        let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
            &raw[frozen_end..]
        } else {
            &raw
        };
        match decode_policy::selection_commit_action(decode_raw, &entry.text, entry.consumed_end) {
            SpaceAction::CommitClause { consumed_end }
                if consumed_end > 0 && consumed_end < decode_raw.len() =>
            {
                Some(frozen_end.saturating_add(consumed_end))
            }
            _ => None,
        }
    }

    /// 逐字选择：锁定 `absolute_index`（`char_candidates` 绝对索引）指向的单字。
    /// 返回是否消费（越界 / 无剩余音节 → false）。
    pub(super) fn apply_per_char_choose(&self, absolute_index: usize, epoch: u64) -> bool {
        let state = self.store.get();
        if absolute_index >= state.char_candidates().len() || state.remaining_syllables.is_empty() {
            return false;
        }
        let chosen = state.char_candidates()[absolute_index].text.clone();
        let mut accumulated = state.accumulated_chars.clone();
        accumulated.push(chosen);
        let span = current_remaining_span(&state.preedit, &state.remaining_syllables);
        let mut remaining = state.remaining_syllables.clone();
        remaining.remove(0);
        let segment_model = match span {
            Some(span) => state
                .segment_model
                .freeze(span, crate::protocol::segment::SpanSource::UserSelection),
            None => state.segment_model.clone(),
        };
        if remaining.is_empty() {
            let text = accumulated.join("");
            let pinyin = state.preedit_str();
            // 逐字最终提交同样是 Commit：走 commit_text 统一记簿
            // （G15 原子捕获 anchor + G17.4 晋升 + G17.2 代次推进 + 上屏）。
            self.commit_text(&text, &state);
            self.record_composed_learning(&pinyin, &text);
            let mut new_state = (*state).clone();
            new_state.preedit.clear();
            new_state.candidate.set_candidates(std::sync::Arc::new([]));
            new_state.remaining_syllables.clear();
            new_state.accumulated_chars.clear();
            new_state
                .candidate
                .set_char_candidates(std::sync::Arc::new([]));
            new_state.segment_model = crate::protocol::segment::SegmentModel::new();
            new_state.epoch = epoch;
            self.sync_composition_generation(&state, &new_state);
            self.store.set(std::sync::Arc::new(new_state));
            self.present.clear(epoch);
            // 逐字提交清空后刷新快照，使旧 ResultStamp 依赖维度失效。
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            return true;
        }
        self.handle_next_per_char(&accumulated, &remaining, epoch);
        let mut new_state = (*self.store.get()).clone();
        new_state.segment_model = segment_model;
        new_state.accumulated_chars = accumulated;
        new_state.remaining_syllables = remaining;
        // accumulated/remaining 是 composition_semantic_changed 的显式维度；
        // handle_next_per_char 的同值重写不产生额外 diff，此处每用户动作计一次。
        self.sync_composition_generation(&state, &new_state);
        self.store.set(std::sync::Arc::new(new_state));
        true
    }

    pub(super) fn reinstate_composing_remainder(&self, remainder: &str, epoch: u64) {
        if remainder.is_empty() {
            return;
        }
        let mut new_state = (*self.store.get()).clone();
        new_state.preedit = remainder.chars().collect();
        new_state.caret = crate::protocol::event::CaretPosition::new(
            new_state.caret.coordinate_space,
            new_state.preedit.len(),
        );
        new_state.candidate.set_candidates(std::sync::Arc::new([]));
        new_state
            .candidate
            .set_char_candidates(std::sync::Arc::new([]));
        new_state.remaining_syllables.clear();
        new_state.accumulated_chars.clear();
        new_state.sentence.clear();
        new_state.segment_surface.clear();
        new_state.segment_end = 0;
        new_state.segment_adjusted = false;
        // Keep committed_clauses / learning_raw_anchor across CommitClause residual.
        new_state.segment_model = crate::protocol::segment::SegmentModel::new();
        new_state.epoch = epoch;
        new_state.candidate.set_current_page(0);
        let out = self.execute_pipeline(new_state);
        self.store.set(std::sync::Arc::new(out.state));
        let current = self.store.get();
        self.present.fast_freeze(
            page_candidates_for_present(&out.freeze_candidates, 0, current.page_size()),
            epoch,
            self.paint_preedit(&out.preedit),
        );
        // 残部重新进入组合与常规按键同幅：刷新统一观察点快照（G2）并
        // 装配后帧增强（异步精排 / 云端）；否则残部首帧丢失 Enhancement 能力。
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
    }

    /// 提交文本（G15 原子捕获 + G17 Slab 晋升 + G10 L2 观察 + 上屏事件）——
    /// 按键 Commit / 全角标点上屏等多提交路径共用同一套记簿。
    /// 无全跨度词条的多音节组合由调用方改为进入逐字，不走本函数。
    pub(super) fn commit_text(&self, text: &str, current: &CompositionState) {
        self.commit_text_with_candidate(text, text, current);
    }

    /// Commit `candidate + suffix` while anchoring the intent on the candidate
    /// (table selection keys and 6–0 digit commit). The suffix is part of the
    /// single host commit but is not a candidate and is not learned.
    pub(super) fn commit_candidate_with_suffix(
        &self,
        candidate: &str,
        suffix: &str,
        current: &CompositionState,
    ) {
        let text = format!("{candidate}{suffix}");
        self.commit_text_with_candidate(&text, candidate, current);
    }

    fn commit_text_with_candidate(
        &self,
        text: &str,
        candidate_text: &str,
        current: &CompositionState,
    ) {
        let t0 = Instant::now();
        // P10: remember only a real table candidate base, never a suffix,
        // raw Enter, AI/punctuation-only commit. Repeat itself passes an empty
        // state and therefore cannot overwrite this slot.
        if self.is_table()
            && current
                .candidates()
                .iter()
                .any(|candidate| candidate.text == candidate_text)
        {
            *self.last_committed_surface.lock().unwrap() = Some(candidate_text.to_string());
        }
        // P4-C: CommitIntent payload is derived from the target, never supplied
        // by the caller. Only candidate-backed commits get an intent.
        if let Some(target) = current
            .candidates()
            .iter()
            .position(|candidate| candidate.text == candidate_text)
            .map(|index| {
                if index == 0 {
                    crate::runtime::commit_frame::CommitTarget::Full { anchor: 0 }
                } else {
                    crate::runtime::commit_frame::CommitTarget::Focused { index }
                }
            })
        {
            let mut machine = self.commit_intents.lock().unwrap();
            if let Ok(mut intent) = machine.prepare(
                current.candidate_generation(),
                current.revision,
                target,
                current,
            ) {
                if machine.dispatch(&mut intent).is_ok() {
                    *self.last_commit_intent.lock().unwrap() = Some(intent);
                }
            }
        }
        *self.last_commit_anchor.lock().unwrap() = Some(CommitAnchor::new(
            current.candidate_generation(),
            CompositionRevision(current.revision),
            CandidateHandle::Inline,
            current.epoch,
        ));
        self.slab_promote_committed(text, 1.0);
        self.slab_advance_generation();
        self.present.send_commit(text.to_string(), current.epoch);
        // AURI_DEBUG 提交上屏节点：耗时 + 提交前 preedit（secret → 整行静默）。
        if crate::runtime::diagnostics::debug_timing_enabled()
            && crate::runtime::diagnostics::text_diagnostics_allowed(&self.effective_policy())
        {
            crate::runtime::diagnostics::emit_timing(
                &crate::runtime::diagnostics::format_commit_text_timing(
                    current.epoch,
                    &current.preedit_str(),
                    text,
                    t0.elapsed().as_micros(),
                ),
            );
        }
    }

    /// Host Mutation compensation. Never replays a key. Never blindly resends Commit.
    pub(super) fn apply_compensation(&self, event: CompensationEvent) -> bool {
        let secret = self.effective_policy().is_secret() || self.store.get().password_mode;
        let decision = {
            let rec = self.host_op_record.lock().unwrap();
            crate::runtime::compensation::compensate(rec.as_ref(), &event, secret)
        };
        self.apply_compensation_decision(decision);
        false
    }

    pub(super) fn apply_host_rejection(&self, serial: u64) {
        let secret = self.effective_policy().is_secret() || self.store.get().password_mode;
        let decision = {
            let rec = self.host_op_record.lock().unwrap();
            crate::runtime::compensation::compensate_host_rejection(rec.as_ref(), serial, secret)
        };
        self.apply_compensation_decision(decision);
    }

    pub(super) fn apply_compensation_decision(
        &self,
        decision: crate::runtime::compensation::CompensationDecision,
    ) {
        match decision {
            crate::runtime::compensation::CompensationDecision::RetrySameSerial => {
                let replay = {
                    let mut rec = self.host_op_record.lock().unwrap();
                    if let Some(rec) = rec.as_mut() {
                        rec.retry_attempt = 1;
                        rec.mutation
                            .map(|mutation| crate::runtime::compensation::PendingHostOp {
                                serial: rec.serial,
                                mutation,
                            })
                    } else {
                        None
                    }
                };
                if let Some(op) = replay {
                    self.pending_host_ops.lock().unwrap().push(op);
                }
                self.cancel_in_flight_ai(self.store.epoch());
            }
            crate::runtime::compensation::CompensationDecision::Reobserve => {
                let step = self
                    .reconciliation
                    .lock()
                    .unwrap()
                    .on_event(&ReconciliationEvent::HostReobserveRequested, now_ms());
                self.note_q_reobserve();
                self.cancel_in_flight_ai(self.store.epoch());
                if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
                    self.apply_fail_closed_reset();
                }
            }
            crate::runtime::compensation::CompensationDecision::FailClosedReset => {
                *self.host_op_record.lock().unwrap() = None;
                self.apply_fail_closed_reset();
            }
            crate::runtime::compensation::CompensationDecision::Drop
            | crate::runtime::compensation::CompensationDecision::Ignore => {}
        }
    }

    /// Register a frozen Host Mutation for later compensation. Not a Composition write.
    pub fn note_host_operation(&self, record: crate::runtime::compensation::HostOperationRecord) {
        *self.host_op_record.lock().unwrap() = Some(record);
    }

    /// Drain H ops for post-return dispatch. Base Frame must already be published.
    pub fn drain_pending_host_ops(&self) -> Vec<crate::runtime::compensation::PendingHostOp> {
        std::mem::take(&mut *self.pending_host_ops.lock().unwrap())
    }

    /// Queue an H mutation as if FactTransition produced it. Test and C-ABI harness.
    pub fn queue_host_mutation(
        &self,
        serial: u64,
        mutation: crate::runtime::compensation::HostMutation,
    ) {
        let secret = self.effective_policy().is_secret() || self.store.get().password_mode;
        self.pending_host_ops
            .lock()
            .unwrap()
            .push(crate::runtime::compensation::PendingHostOp { serial, mutation });
        self.note_host_operation(crate::runtime::compensation::HostOperationRecord {
            serial,
            captured_epoch: self.store.get().epoch,
            kind: crate::runtime::compensation::HostOpKind::Idempotent,
            retry_attempt: 0,
            secret,
            mutation: Some(mutation),
            issued_at_ms: None,
        });
    }

    pub fn host_op_retry_attempt(&self) -> Option<u8> {
        self.host_op_record
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.retry_attempt)
    }

    /// Arm the INV-21 hard timeout after the H callback returns Submitted.
    pub fn mark_host_op_submitted(&self, serial: u64) {
        self.mark_host_op_submitted_at(serial, now_ms());
    }

    pub fn mark_host_op_submitted_at(&self, serial: u64, now_ms: u64) {
        let mut rec = self.host_op_record.lock().unwrap();
        if let Some(r) = rec.as_mut() {
            if r.serial == serial && r.kind == crate::runtime::compensation::HostOpKind::Idempotent
            {
                r.issued_at_ms = Some(now_ms);
            }
        }
    }

    pub fn host_op_issued_at(&self) -> Option<u64> {
        self.host_op_record
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| r.issued_at_ms)
    }

    /// Capability skip: drop a queued H that was never Submitted.
    pub fn drop_unissued_host_op(&self, serial: u64) {
        let mut rec = self.host_op_record.lock().unwrap();
        if rec
            .as_ref()
            .is_some_and(|r| r.serial == serial && r.issued_at_ms.is_none())
        {
            *rec = None;
        }
    }

    /// SEM-SESSINT-01 / INV-22: FocusOut or host reset discards unfinished H.
    /// Not FailClosed — composition revoke/clear is the explicit discard.
    pub fn discard_host_mutations(&self) {
        self.pending_host_ops.lock().unwrap().clear();
        *self.host_op_record.lock().unwrap() = None;
    }

    pub fn pending_host_op_count(&self) -> usize {
        self.pending_host_ops.lock().unwrap().len()
    }

    /// Put unissued H back in front (binding-limit leftover). Does not evict in-flight.
    pub fn requeue_pending_host_ops(&self, ops: Vec<crate::runtime::compensation::PendingHostOp>) {
        if ops.is_empty() {
            return;
        }
        let mut pending = self.pending_host_ops.lock().unwrap();
        let mut rest = std::mem::take(&mut *pending);
        let mut all = ops;
        all.append(&mut rest);
        *pending = all;
    }

    /// Outcome / Reconciliation family. FailClosedReset revokes Composition; never PassedThrough.
    pub(super) fn apply_outcome_event(&self, event: CoreEvent) -> bool {
        let now = now_ms();
        let result = crate::runtime::outcome::outcome_transition(&event);
        if let Some(id) = result.presented_frame_id {
            self.present.present_frame_acked(id);
            self.last_acked_frame_id.store(id, Ordering::Release);
        }
        let timed_out = {
            let mut machine = self.reconciliation.lock().unwrap();
            machine.tick(now) == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset
        };
        if timed_out {
            self.apply_fail_closed_reset();
            return false;
        }
        if let Some(ev) = result.reconciliation {
            let step = self.reconciliation.lock().unwrap().on_event(&ev, now);
            if matches!(
                ev,
                ReconciliationEvent::HostReobserveRequested
                    | ReconciliationEvent::SplitBrainDetected
            ) {
                self.cancel_in_flight_ai(self.store.epoch());
            }
            if matches!(ev, ReconciliationEvent::HostReobserveRequested) {
                self.note_q_reobserve();
            }
            if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
                self.apply_fail_closed_reset();
            }
        } else if let CoreEvent::Outcome(OutcomeEvent::CommitIntentOutcome { commit_id, success }) =
            &event
        {
            let mut machine = self.commit_intents.lock().unwrap();
            let _ = machine.resolve_commit_outcome(
                crate::runtime::commit_intent::CommitId(*commit_id),
                *success,
            );
        } else if let CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome { serial, success }) =
            &event
        {
            if *success {
                {
                    let mut rec = self.host_op_record.lock().unwrap();
                    if rec.as_ref().is_some_and(|r| r.serial == serial.as_u64()) {
                        *rec = None;
                    }
                }
                let step = self.reconciliation.lock().unwrap().on_observed_success(now);
                if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
                    self.apply_fail_closed_reset();
                }
            } else {
                self.apply_host_rejection(serial.as_u64());
            }
        }
        false
    }

    /// Context family: Focus / Purpose / Security go through FactTransition.
    pub(super) fn apply_context_event(&self, event: ContextEvent) -> bool {
        self.observe_context(&event);
        let cancel_ai = matches!(
            event,
            ContextEvent::FocusOut
                | ContextEvent::PurposeChanged { .. }
                | ContextEvent::SecurityContextChanged {
                    envelope: PrivacyEnvelope::Secret
                }
                | ContextEvent::PlatformSafetyChanged {
                    exclusive_capture: true
                }
        );
        // Leave host Direct before Secret / ordinary purpose / FocusOut so
        // password_mode and ModeMemory see the restored user InputMode.
        let enter_host_direct = matches!(
            &event,
            ContextEvent::PurposeChanged { purpose }
                if crate::runtime::ingress::is_host_direct_purpose(purpose)
        );
        let leave_host_direct = match &event {
            ContextEvent::FocusOut => true,
            ContextEvent::SecurityContextChanged { envelope } if envelope.is_secret() => true,
            ContextEvent::PurposeChanged { purpose }
                if !crate::runtime::ingress::is_host_direct_purpose(purpose) =>
            {
                true
            }
            _ => false,
        };
        if leave_host_direct {
            self.leave_host_direct_overlay();
        }
        match &event {
            ContextEvent::FocusOut => {
                self.reset_ephemeral_key_machines();
                self.set_stashing(true);
                // 空闲 FocusOut 不产生 ClearUI（D-21），故单字链在此显式断开。
            }
            ContextEvent::FocusIn { focus_generation } => {
                self.reset_ephemeral_key_machines();
                self.set_stashing(false);
                self.current_focus
                    .store(focus_generation.0, Ordering::Relaxed);
            }
            _ => {}
        }
        let old_state = self.store.get();
        let policy = self.effective_policy();
        let temporal = self.temporal_snapshot();
        let ft = fact_transition(&old_state, &CoreEvent::Context(event), &policy, &temporal);
        self.commit_temporal(&ft);
        let changed = ft.state.epoch != old_state.epoch
            || !ft.effects.is_empty()
            || ft.state.preedit != old_state.preedit
            || ft.state.password_mode != old_state.password_mode;
        if changed {
            self.sync_composition_generation(&old_state, &ft.state);
            self.store.set(Arc::new(ft.state));
        }
        if enter_host_direct {
            self.enter_host_direct_overlay();
        }
        let current = self.store.get();
        for cmd in &ft.effects {
            if let Command::ClearUI = cmd {
                self.present.clear(current.epoch);
                self.slab_advance_generation();
                self.present
                    .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            }
        }
        if cancel_ai {
            // RFC R1：焦点/用途/安全/平台安全收紧同样作废续写票据与 Ready。
            self.invalidate_continuation_request();
            self.cancel_in_flight_ai(current.epoch);
        }
        self.maybe_apply_pending_config();
        changed
    }

    /// Publish ContextMirror first (INV-06). Snapshot publication is not a CoreState write.
    pub(super) fn observe_context(&self, event: &ContextEvent) {
        let prev = self.context_snapshot();
        let mut host = prev.as_ref().map(|s| s.host.clone()).unwrap_or_default();
        let mut text = prev.as_ref().map(|s| s.text.clone()).unwrap_or_default();
        let keyboard = prev
            .as_ref()
            .map(|s| s.keyboard.clone())
            .unwrap_or_default();
        match event {
            ContextEvent::SecurityContextChanged { envelope } => {
                if envelope.is_secret() {
                    host.privacy_flags |= HostContext::PRIVACY_PASSWORD;
                }
            }
            ContextEvent::PurposeChanged { purpose } => {
                host.field_purpose = purpose.clone();
            }
            ContextEvent::PlatformSafetyChanged { exclusive_capture } => {
                if *exclusive_capture {
                    host.platform_hints |= HostContext::HINT_EXCLUSIVE_CAPTURE;
                } else {
                    host.platform_hints &= !HostContext::HINT_EXCLUSIVE_CAPTURE;
                }
            }
            ContextEvent::SurroundingTextChanged {
                text: surrounding,
                caret,
                anchor,
            } => {
                let (before, after) = split_surrounding_at_byte(surrounding, *caret);
                let (selection, selected) =
                    slice_surrounding_selection(surrounding, *caret, *anchor);
                // 宿主延迟回声（上屏后 / 面板弹出后）常重复同一 surrounding。
                // 文本与选区未变时不得推进 ContextEpoch，否则会误杀在途的 Tab 续写。
                if text.surrounding_before == before
                    && text.surrounding_after == after
                    && text.selection == selection
                    && text.selected_text == selected
                {
                    return;
                }
                text.surrounding_before = before;
                text.surrounding_after = after;
                text.selection = selection;
                text.selected_text = selected;
            }
            ContextEvent::FocusOut => {
                // SEM-SESSINT-01: field-scoped observations do not survive FocusOut.
                text = TextContext::default();
                host.field_purpose.clear();
                host.privacy_flags = 0;
                host.platform_hints = 0;
            }
            ContextEvent::ContextObserved { .. } | ContextEvent::FocusIn { .. } => {
                return;
            }
        }
        let epoch = ContextEpoch(prev.map(|s| s.epoch.0.saturating_add(1)).unwrap_or(1));
        let mut snap = ContextSnapshot::new(
            epoch,
            self.current_focus_generation(),
            0,
            ContextFreshness::Fresh,
            host,
            text,
        );
        snap.keyboard = keyboard;
        self.update_context(snap);
    }
}
