//! Scheduler sub-module: Continuation & Prediction Orchestration (Ghost Text, Hold, Speculative Tokens).

use super::*;

impl Scheduler {
    /// RFC R1：排空续写终态。只有当前 `Requesting.request_id` 的终态生效。
    pub fn drain_continuation_mailbox(&self) {
        for terminal in self.continuation_mailbox.drain() {
            let request_id = terminal.request_id();
            match terminal {
                ContinuationTerminal::Succeeded { delta, .. } => {
                    // install 内部复检 id/代次/deadline 与文本；失败即结束请求。
                    let _ = self.install_continuation_ready(request_id, &delta);
                }
                ContinuationTerminal::Empty { .. }
                | ContinuationTerminal::Failed { .. }
                | ContinuationTerminal::Cancelled { .. }
                | ContinuationTerminal::TimedOut { .. } => {
                    self.finish_continuation_request(request_id);
                }
            }
        }
        if !self.continuation_pending() {
            // A terminal ends the old polling exemption exactly once.
            self.continuation_in_flight.store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn finish_continuation_request(&self, request_id: ContinuationRequestId) {
        let epoch = self.store.get().epoch;
        let mut hold = self.continuation_hold.lock().unwrap();
        let matches_live = hold.accepts_terminal(request_id, now_ms());
        if !matches_live {
            return;
        }
        *hold = ContinuationHold::Idle;
        drop(hold);
        self.present.clear_continuation_hold(epoch);
    }

    /// Actor async pump: drain terminals, expire the deadline, and report whether
    /// a Ready hold is available for projection.
    pub fn pump_continuation(&self, now_ms: u64) -> bool {
        self.drain_continuation_mailbox();
        let expired_epoch = {
            let mut hold = self.continuation_hold.lock().unwrap();
            match &*hold {
                ContinuationHold::Requesting { deadline_ms, .. } if now_ms > *deadline_ms => {
                    *hold = ContinuationHold::Idle;
                    Some(self.store.get().epoch)
                }
                _ => None,
            }
        };
        if let Some(epoch) = expired_epoch {
            self.present.clear_continuation_hold(epoch);
        }
        self.continuation_hold.lock().unwrap().ready().is_some()
    }

    /// Re-materialize Ready into the current frame accumulator after `begin_frame`.
    pub fn publish_continuation_projection(&self) {
        let text = {
            let hold = self.continuation_hold.lock().unwrap();
            hold.ready_text().map(str::to_string)
        };
        if let Some(text) = text {
            self.present
                .show_continuation_hold(&text, self.store.get().epoch);
        }
    }

    /// Requesting or a queued terminal keeps the host pump armed.
    pub fn continuation_pending(&self) -> bool {
        self.continuation_hold.lock().unwrap().is_requesting()
            || self.continuation_mailbox.len() > 0
    }

    /// Test/adapter hook: enqueue one terminal exactly as the worker would.
    pub fn enqueue_continuation_terminal(&self, terminal: ContinuationTerminal) {
        self.continuation_mailbox.push(terminal);
    }

    pub(super) fn continuation_poster(&self) -> ContinuationPost {
        let mailbox = Arc::clone(&self.continuation_mailbox);
        Arc::new(move |terminal| mailbox.push(terminal))
    }

    pub(super) fn drop_ghost_if_any(&self) {
        if !self.ghost_state.lock().unwrap().is_empty() {
            let epoch = self.store.get().epoch;
            self.present.clear_ghost(epoch);
            self.present
                .send_suggestions([None, None, None, None, None], epoch);
            self.clear_ghost_state();
        }
    }

    /// P4-F §6.9：PredictionResult 消费（Prediction Channel 一等公民）——
    /// 记录最近预测结果（Ghost Text 输出；Tab/→ 接受依据）。
    /// protocol-preserving：仅记录，不改渲染/提交路径，默认不影响既有行为。
    pub fn record_prediction(&self, result: PredictionResult) {
        *self.last_prediction.lock().unwrap() = Some(result);
    }

    /// P4-F：最近预测结果（None = 尚无）
    pub fn last_prediction(&self) -> Option<PredictionResult> {
        self.last_prediction.lock().unwrap().clone()
    }

    /// P4-F：最近预测接受粒度（Phrase / Suffix = → 后缀）
    pub fn prediction_accept_mode(&self) -> Option<AcceptanceMode> {
        self.last_prediction
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.acceptance_mode)
    }

    /// P4-F：清除最近预测（过期/迟到丢弃）
    pub fn clear_prediction(&self) {
        *self.last_prediction.lock().unwrap() = None;
    }

    /// P4-F N1：Speculative KV 缓存访问（有界 LRU；verify 后 KV 增量复用）
    pub fn speculative_kv(&self) -> &Mutex<SpeculativeKV> {
        &self.speculative_kv
    }

    /// 激活组合内可见建议（精排通道）。写入银行首个空槽；满则丢弃。
    pub fn activate_ghost(&self, text: &str, confidence: f32, streaming: bool, epoch: u64) {
        self.activate_ghost_channel(
            text,
            confidence,
            streaming,
            epoch,
            crate::runtime::admission::SuggestionChannel::Rerank,
        );
    }

    pub(super) fn activate_ghost_channel(
        &self,
        text: &str,
        confidence: f32,
        streaming: bool,
        epoch: u64,
        channel: crate::runtime::admission::SuggestionChannel,
    ) {
        let inserted = self
            .ghost_state
            .lock()
            .unwrap()
            .insert_arrival(GhostSuggestion {
                text: text.to_string(),
                confidence,
                streaming,
                epoch,
                channel,
            });
        if inserted.is_some() {
            self.publish_suggestion_bank(epoch);
        }
    }

    /// Publish bank → PresentSink（首槽兼容 `send_ghost_text`，全槽 `send_suggestions`）。
    pub(super) fn publish_suggestion_bank(&self, epoch: u64) {
        let (texts, first) = {
            let bank = self.ghost_state.lock().unwrap();
            let texts = bank.snapshot_texts();
            let first = bank
                .iter_filled()
                .next()
                .map(|(_, g)| (g.text.clone(), g.confidence, g.streaming));
            (texts, first)
        };
        {
            let mut last = self.last_published_suggestions.lock().unwrap();
            if *last != texts {
                let prev_filled = last.iter().any(|t| t.as_ref().is_some_and(|s| !s.is_empty()));
                if prev_filled {
                    let mut lock = self.row3_digit_lock.lock().unwrap();
                    let now = now_ms();
                    let keep_existing = lock
                        .as_ref()
                        .is_some_and(|l| l.until_ms > now);
                    if !keep_existing {
                        *lock = Some(super::Row3DigitLock {
                            texts: last.clone(),
                            until_ms: now.saturating_add(super::ROW3_DIGIT_PROTECT_MS),
                        });
                    }
                }
                *last = texts.clone();
            }
        }
        self.present.send_suggestions(texts, epoch);
        match first {
            Some((text, confidence, streaming)) => {
                self.present
                    .send_ghost_text(text, confidence, streaming, epoch);
            }
            None => {
                self.present.clear_ghost(epoch);
            }
        }
    }

    /// P5：清除建议银行（继续打字 / Esc / 取消）
    pub fn clear_ghost_state(&self) {
        self.ghost_state.lock().unwrap().clear();
        *self.last_issued_prefix.lock().unwrap() = None;
        *self.last_published_suggestions.lock().unwrap() = [None, None, None, None, None];
        *self.row3_digit_lock.lock().unwrap() = None;
    }

    /// P5/轮询联动：是否有续写请求在途（防抖/网络等待期；前端轮询空闲自停的豁免依据）
    pub fn continuation_in_flight(&self) -> bool {
        self.continuation_in_flight.load(Ordering::Relaxed) != 0
    }

    /// P5/轮询联动：续写任务收尾标记（platform 物化 final GhostText / ClearGhost 时调用）。
    /// epoch 低于当前登记（旧任务迟到事件）→ 忽略，防旧任务误清新任务。
    pub fn mark_continuation_done(&self, epoch: u64) {
        let cur = self.continuation_in_flight.load(Ordering::Relaxed);
        if cur != 0 && epoch >= cur {
            self.continuation_in_flight.store(0, Ordering::Relaxed);
        }
    }

    /// Read-only diagnostics bitmask for the continuation gate.
    ///
    /// Low 2 bits: 0 idle, 1 requesting, 2 ready. Other bits are gate facts.
    /// Never contains context or secret material.
    pub fn continuation_diagnostics(&self) -> u64 {
        let hold = self.continuation_hold.lock().unwrap();
        let mut bits = match &*hold {
            ContinuationHold::Idle => 0,
            ContinuationHold::Requesting { .. } => 1,
            ContinuationHold::Ready { .. } => 2,
        };
        drop(hold);
        let profile = *self.continuation_host_profile.lock().unwrap();
        if profile.visible_preedit {
            bits |= 1 << 2;
        }
        if profile.has_frame_ready {
            bits |= 1 << 3;
        }
        let cfg = self.config.read().unwrap().clone();
        if cfg.continuation.enabled {
            bits |= 1 << 4;
        }
        if cfg.llm.is_ready() {
            bits |= 1 << 5;
        }
        let policy = self.effective_policy();
        if policy.cloud_allowed {
            bits |= 1 << 6;
        }
        if !self.ghost_state.lock().unwrap().is_empty() {
            bits |= 1 << 7;
        }
        let state = self.store.get();
        if !state.preedit.is_empty() {
            bits |= 1 << 8;
        }
        if !state.active_candidates().is_empty() {
            bits |= 1 << 9;
        }
        if !state.accumulated_chars.is_empty() || state.is_per_char_selecting() {
            bits |= 1 << 10;
        }
        if state.password_mode {
            bits |= 1 << 11;
        }
        if !state.is_native() {
            bits |= 1 << 12;
        }
        if self.reconciliation_barrier() {
            bits |= 1 << 13;
        }
        if policy.forbids_enhancement() {
            bits |= 1 << 14;
        }
        bits
    }

    /// Publish the host profile that gates request start and install.
    pub fn set_continuation_host_profile(&self, visible_preedit: bool, has_frame_ready: bool) {
        *self.continuation_host_profile.lock().unwrap() = ContinuationHostProfile {
            visible_preedit,
            has_frame_ready,
        };
        if !visible_preedit || !has_frame_ready {
            self.invalidate_continuation_request();
        }
    }

    /// Actor-owned canonical hold state (clone for diagnostics/tests).
    pub fn continuation_hold(&self) -> ContinuationHold {
        self.continuation_hold.lock().unwrap().clone()
    }

    /// Allocate a ticket and enter `Requesting`. No text is confirmable yet.
    ///
    /// Stage 2 wires this to the worker terminal mailbox; stage 1 keeps the
    /// state machine testable without network. Returns `None` when the runtime
    /// invariants (idle composition, Native, non-secret, cloud allowed) fail.
    pub fn begin_continuation_request(&self) -> Option<ContinuationRequestId> {
        let state = self.store.get();
        if !state.is_native()
            || state.password_mode
            || !state.preedit.is_empty()
            || !state.active_candidates().is_empty()
            || !state.char_candidates().is_empty()
            || !state.accumulated_chars.is_empty()
            || state.is_per_char_selecting()
            || !self.ghost_state.lock().unwrap().is_empty()
        {
            return None;
        }
        let cfg = self.config.read().unwrap().clone();
        let policy = self.effective_policy();
        if !cfg.continuation.enabled
            || !cfg.llm.is_ready()
            || policy.forbids_enhancement()
            || !policy.cloud_allowed
            || self.reconciliation_barrier()
            || !self.continuation_host_profile.lock().unwrap().is_ready()
        {
            return None;
        }
        if !self.continuation_hold.lock().unwrap().is_idle() {
            return None;
        }

        let id = ContinuationRequestId(
            self.next_continuation_request_id
                .fetch_add(1, Ordering::Relaxed)
                + 1,
        );
        let snapshot = self.context_snapshot();
        let ticket = ContinuationTicket {
            request_id: id,
            core_epoch: CoreEpoch(state.epoch),
            intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
            context_generation: self.context_generation(),
            context_epoch: snapshot
                .as_ref()
                .map(|s| s.epoch)
                .unwrap_or(ContextEpoch(0)),
            focus_generation: self.current_focus_generation(),
            input_mode: state.mode,
        };
        let deadline_ms = now_ms()
            .saturating_add(cfg.continuation.idle_trigger_ms)
            .saturating_add(cfg.llm.timeout_secs.saturating_mul(1000));
        *self.continuation_hold.lock().unwrap() = ContinuationHold::Requesting {
            ticket,
            deadline_ms,
        };
        Some(id)
    }

    /// Install one complete delta as `Ready`. Accepts only the live ticket id,
    /// rechecks every captured generation, and rejects invalid text whole.
    pub fn install_continuation_ready(
        &self,
        request_id: ContinuationRequestId,
        delta: &str,
    ) -> bool {
        let now = now_ms();
        let ticket = {
            let hold = self.continuation_hold.lock().unwrap();
            match hold.requesting() {
                Some((ticket, _deadline)) if ticket.request_id == request_id => *ticket,
                _ => return false,
            }
        };
        if !self
            .continuation_hold
            .lock()
            .unwrap()
            .accepts_terminal(request_id, now)
        {
            self.clear_continuation_hold();
            return false;
        }

        let state = self.store.get();
        let policy = self.effective_policy();
        // 注意：GTK/IBus 在上屏或弹出面板后会异步重发 do_set_surrounding_text，
        // 推进 ContextSnapshot.epoch。只要 core_epoch / intent / context_generation /
        // focus_generation 未变（说明用户未按键、未切换焦点、未产生新提交），
        // 不因异步 surrounding 观察推进了 context_epoch 而误杀在途续写。
        let valid_runtime = !state.password_mode
            && state.is_native()
            && state.preedit.is_empty()
            && state.active_candidates().is_empty()
            && state.char_candidates().is_empty()
            && state.accumulated_chars.is_empty()
            && !state.is_per_char_selecting()
            && state.epoch == ticket.core_epoch.0
            && IntentToken(self.intent_token.load(Ordering::Relaxed)) == ticket.intent
            && self.context_generation() == ticket.context_generation
            && self.current_focus_generation() == ticket.focus_generation
            && state.mode == ticket.input_mode
            && !policy.forbids_enhancement()
            && policy.cloud_allowed
            && self.ghost_state.lock().unwrap().is_empty();
        // 保留前导空格（英文词间/代码缩进）；只去掉尾部空白。
        let delta = delta.trim_end();
        if !valid_runtime || validate_delta(delta).is_err() {
            self.clear_continuation_hold();
            return false;
        }

        {
            let mut hold = self.continuation_hold.lock().unwrap();
            if !hold.accepts_terminal(request_id, now) {
                return false;
            }
            *hold = ContinuationHold::Ready {
                ticket,
                text: delta.to_string(),
            };
        }
        self.present.show_continuation_hold(delta, state.epoch);
        true
    }

    /// Dedicated commit origin: one host commit, no learning, no new request.
    pub fn commit_continuation_hold(&self, request_id: ContinuationRequestId) -> bool {
        let text = {
            let hold = self.continuation_hold.lock().unwrap();
            match hold.ready() {
                Some((ticket, text)) if ticket.request_id == request_id => text.to_string(),
                _ => return false,
            }
        };
        let old = self.store.get();
        if old.password_mode
            || !old.preedit.is_empty()
            || !old.active_candidates().is_empty()
            || !old.accumulated_chars.is_empty()
            || old.is_per_char_selecting()
        {
            self.clear_continuation_hold();
            return false;
        }

        let mut context: Vec<String> = old.context.to_vec();
        context.push(text.clone());
        while context.len() > CompositionState::MAX_CONTEXT_LEN {
            context.remove(0);
        }
        let mut new_state = (*old).clone();
        new_state.epoch = old.epoch.saturating_add(1);
        new_state.context = std::sync::Arc::from(context);
        new_state.preedit = im::Vector::new();
        new_state.candidate.clear_candidates();
        new_state.remaining_syllables.clear();
        new_state.accumulated_chars.clear();
        new_state.committed_clauses.clear();
        new_state.learning_raw_anchor.clear();
        new_state.sentence.clear();
        new_state.segment_surface.clear();
        new_state.segment_end = 0;
        new_state.segment_adjusted = false;
        new_state.segment_model = SegmentModel::new();
        new_state.candidate.clear_overlay();
        new_state.revision = old.revision.saturating_add(1);
        new_state.candidate.advance_generation();
        new_state.candidate.advance_set_revision();
        self.sync_composition_generation(&old, &new_state);
        self.store.set(std::sync::Arc::new(new_state));
        let current = self.store.get();
        *self.continuation_hold.lock().unwrap() = ContinuationHold::Idle;
        // Host order: clear the hold preedit first, then commit exactly once.
        self.present.clear_continuation_hold(old.epoch);
        self.present.send_commit(text, current.epoch);
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
        true
    }

    /// Ready Backspace: delete one Unicode scalar; empty text returns to Idle.
    pub fn delete_continuation_scalar(&self) -> bool {
        let epoch = self.store.get().epoch;
        let mut hold = self.continuation_hold.lock().unwrap();
        let ContinuationHold::Ready { text, .. } = &mut *hold else {
            return false;
        };
        let _ = text.pop();
        if text.is_empty() {
            *hold = ContinuationHold::Idle;
            drop(hold);
            self.present.clear_continuation_hold(epoch);
        } else {
            let remaining = text.clone();
            drop(hold);
            self.present.show_continuation_hold(&remaining, epoch);
        }
        true
    }

    /// Drop any Ready text without committing. No network side effect.
    pub fn clear_continuation_hold(&self) -> bool {
        let epoch = self.store.get().epoch;
        let mut hold = self.continuation_hold.lock().unwrap();
        if hold.is_idle() {
            return false;
        }
        *hold = ContinuationHold::Idle;
        drop(hold);
        self.present.clear_continuation_hold(epoch);
        true
    }

    /// Invalidate the ticket (best-effort worker cancel) and clear Ready.
    pub fn invalidate_continuation_request(&self) -> bool {
        let epoch = self.store.get().epoch;
        let (had, was_requesting) = {
            let mut hold = self.continuation_hold.lock().unwrap();
            let had = !hold.is_idle();
            let was_requesting = hold.is_requesting();
            *hold = ContinuationHold::Idle;
            (had, was_requesting)
        };
        if was_requesting {
            self.cancel_in_flight_ai(epoch);
        }
        if had {
            self.present.clear_continuation_hold(epoch);
        }
        had
    }

    /// 0.5 key transition. `None` = fall through to the normal reducer exactly
    /// once; `Some(consumed)` = terminal for this event.
    pub(super) fn handle_continuation_hold_key(&self, k: &ProtocolKey) -> Option<bool> {
        let directive = {
            let hold = self.continuation_hold.lock().unwrap();
            key_directive(&hold, classify_key(k))
        };
        match directive {
            HoldDirective::Ignore => None,
            HoldDirective::InvalidateThenContinue => {
                self.invalidate_continuation_request();
                None
            }
            HoldDirective::InvalidateThenPass => {
                self.invalidate_continuation_request();
                Some(false)
            }
            HoldDirective::ClearThenContinue => {
                self.clear_continuation_hold();
                None
            }
            HoldDirective::ClearThenPass => {
                self.clear_continuation_hold();
                Some(false)
            }
            HoldDirective::ClearThenConsume => {
                self.clear_continuation_hold();
                // Esc / Ctrl+C: suppress the release too (SEM-KEY-LIFECYCLE).
                self.consumed_key_lifecycle
                    .lock()
                    .unwrap()
                    .arm(k.keyval, now_ms());
                Some(true)
            }
            HoldDirective::KeepAndConsume => {
                // Requesting 期间吞掉 Tab/空格/回车，保持在途请求。
                self.consumed_key_lifecycle
                    .lock()
                    .unwrap()
                    .arm(k.keyval, now_ms());
                Some(true)
            }
            HoldDirective::CommitThenContinue => {
                let id = self.continuation_hold.lock().unwrap().request_id();
                if let Some(id) = id {
                    self.commit_continuation_hold(id);
                }
                None
            }
            HoldDirective::CommitThenConsume => {
                let id = self.continuation_hold.lock().unwrap().request_id();
                if let Some(id) = id {
                    self.commit_continuation_hold(id);
                }
                self.consumed_key_lifecycle
                    .lock()
                    .unwrap()
                    .arm(k.keyval, now_ms());
                Some(true)
            }
            HoldDirective::DeleteLastScalar => {
                self.delete_continuation_scalar();
                Some(true)
            }
        }
    }

    /// P5：建议银行是否活跃（非空且预测未过期；过期 → 视为不活跃，零污染）
    pub fn ghost_active(&self) -> bool {
        if self.ghost_state.lock().unwrap().is_empty() {
            return false;
        }
        if let Some(pred) = self.last_prediction.lock().unwrap().as_ref() {
            let now_ns = now_ms().saturating_mul(1_000_000);
            if now_ns >= pred.expiry_nanos {
                // 过期 → 丢弃（迟到结果零污染）
                return false;
            }
        }
        true
    }

    /// P5：KV 增量复用——`verify_draft`（协议前缀接受）+ 已验证前缀入 SpeculativeKV
    /// （N1：仅重算被拒段；accepted 前缀供下一轮 speculative 复用）。
    pub fn kv_verify_and_store(&self, draft: &[u32], target: &[u32]) -> DraftVerification {
        let v = verify_draft(draft, target);
        if v.accepted_count > 0 {
            let prefix: SmallVec<[u32; 8]> = draft.iter().take(v.accepted_count).copied().collect();
            let mut kv = self.speculative_kv.lock().unwrap();
            kv.insert(prefix_hash(&prefix), vec![v.accepted_count as f32]);
        }
        v
    }

    /// P5：KV 前缀查找（speculative 复用已缓存续接值；None = 未命中）
    pub fn kv_lookup(&self, prefix: &[u32]) -> Option<Vec<f32>> {
        self.speculative_kv
            .lock()
            .unwrap()
            .get(prefix_hash(prefix))
            .cloned()
    }

    /// P5 §6.9：→ 显式接受续写后缀——`try_accept_ghost_key` 判定 + 执行
    ///
    /// - →（Suffix）→ 接受银行中首个续写槽文本。
    /// - 接受 = GhostAdoption Commit 语义 → L2 Observed Memory 晋升 → KV 已验证前缀入缓存。
    /// - 过期/迟到 → 清除丢弃（零污染）；无续写槽 → 不消费（透传）。
    /// - Tab 键盘采纳已废除；`GhostAcceptKey::Tab` 仅兼容语义事件（取首个已填槽）。
    pub(super) fn accept_ghost(&self, key: GhostAcceptKey) -> bool {
        let ghost = {
            let bank = self.ghost_state.lock().unwrap();
            if bank.is_empty() {
                return false;
            }
            match key {
                GhostAcceptKey::Tab => bank
                    .iter_filled()
                    .find(|(_, g)| {
                        g.channel != crate::runtime::admission::SuggestionChannel::PrefixCompletion
                    })
                    .map(|(_, g)| g.clone()),
                GhostAcceptKey::ArrowRight => bank
                    .iter_filled()
                    .find(|(_, g)| {
                        g.channel == crate::runtime::admission::SuggestionChannel::Continuation
                    })
                    .map(|(_, g)| g.clone()),
            }
        };
        let Some(ghost) = ghost else {
            return false;
        };
        // 过期只约束续写。精排 / 生成的可见建议不因另一条预测的 TTL 被清掉。
        // ⚠️ 先克隆释放锁再清除（Mutex 不可重入——持锁调 clear_prediction 会自死锁）
        let expired = if ghost.channel == crate::runtime::admission::SuggestionChannel::Continuation
        {
            let guard = self.last_prediction.lock().unwrap();
            guard
                .as_ref()
                .map(|p| now_ms().saturating_mul(1_000_000) >= p.expiry_nanos)
                .unwrap_or(false)
        } else {
            false
        };
        if expired {
            self.clear_ghost_state();
            self.clear_prediction();
            return false;
        }

        // Tab（语义）采纳当前槽文本；续写才读 PredictionResult.surface_text。
        // → 只接受续写后缀；精排 / 生成在组合里留给候选移动 / ROW3 数字键。
        let accepted_text = match (key, ghost.channel) {
            (GhostAcceptKey::Tab, crate::runtime::admission::SuggestionChannel::Continuation) => {
                self.last_prediction
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|p| p.surface_text.clone())
                    .unwrap_or_else(|| ghost.text.clone())
            }
            (GhostAcceptKey::Tab, _) => ghost.text.clone(),
            (
                GhostAcceptKey::ArrowRight,
                crate::runtime::admission::SuggestionChannel::Continuation,
            ) => ghost.text.clone(),
            (GhostAcceptKey::ArrowRight, _) => return false,
        };
        if accepted_text.is_empty() {
            self.clear_ghost_state();
            return false;
        }
        self.accept_ghost_text(&accepted_text)
    }

    /// P5 §6.9：显式接受 Ghost 文本——**P5 生产路径（按键采纳 `accept_ghost` / ROW3 数字复用此路）**。
    ///
    /// 接受 = GhostAdoption Commit 语义；Ghost 是上下文/续写通道，不是普通词汇候选，
    /// 因此不写 L2 Lexical Memory，只保留建议交互 telemetry 与 KV 前缀缓存。
    /// 随后清除 Ghost/预测 → **清空组合态**（与 Space FinalCommit 同幅）。
    /// 由前端（ROW3 数字 / Ctrl+→ 等）显式传入采纳文本，不依赖内部银行探测。
    pub fn accept_ghost_text(&self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let old = self.store.get();
        let had_speculative = old.speculative_slot().is_some();
        let epoch = old.epoch;
        self.enhancement_telemetry
            .ghost_accept
            .fetch_add(1, Ordering::Relaxed);
        self.enhancement_inflight.store(false, Ordering::Release);

        // 1) GhostAdoption Commit（G15.1 采纳焦点；Space 提交不受影响）
        //    FrameAccumulator 侧会清 preedit/候选/prediction（与 send_commit 同幅）。
        //    Tab = AcceptSuggestion only（不在此拉取 AI）。
        self.present
            .send_ghost_adoption_commit(text.to_string(), epoch);

        // 2) Ghost 采纳属于上下文/建议交互通道；不得污染普通词汇 Memory。
        //    现有 enhancement_telemetry.ghost_accept 已记录接受次数。
        // 3) KV 已验证前缀入缓存（N1：verify/accept 后增量复用）
        let tokens: SmallVec<[u32; 8]> = text.chars().map(|c| c as u32).collect();
        let _ = self.kv_verify_and_store(&tokens, &tokens);

        // 4) 清除 Ghost + 预测 + Speculative + **整段组合**（曾只清 overlay，
        //    preedit/候选留在 CoreState → 宿主辅助区/候选窗不灭、下一键续打旧串）。
        self.present.clear_ghost(epoch);
        self.present
            .send_suggestions([None, None, None, None, None], epoch);
        self.clear_ghost_state();
        self.clear_prediction();
        self.drop_pending_enhancement();
        self.cancel_in_flight_ai(epoch);

        let mut next = (*old).clone();
        next.preedit.clear();
        next.caret = crate::protocol::event::CaretPosition::new(
            crate::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            0,
        );
        next.candidate.set_candidates(std::sync::Arc::new([]));
        next.candidate.set_char_candidates(std::sync::Arc::new([]));
        next.remaining_syllables.clear();
        next.accumulated_chars.clear();
        next.committed_clauses.clear();
        next.learning_raw_anchor.clear();
        // 整句是空格上屏的句子。只清 preedit 会留下「中华人民」，
        // 下一记空格仍走 commits_composition_sentence 再提交一次。
        next.sentence.clear();
        next.segment_surface.clear();
        next.segment_end = 0;
        next.segment_adjusted = false;
        next.candidate.set_candidate_selection(None);
        next.candidate.set_current_page(0);
        next.segment_model = crate::protocol::segment::SegmentModel::new();
        next.candidate.set_speculative_slot(None);
        next.candidate.clear_refinement_overlay();
        next.enhancement_provenance = crate::foundation::candidate::CandidateProvenance::Lexical;
        next.speculative_emphasized = false;
        next.epoch = epoch.saturating_add(1);
        next.revision = old.revision.saturating_add(1);
        self.sync_composition_generation(&old, &next);
        self.store.set(Arc::new(next));

        self.present.set_speculative_visual_focus(false);
        self.enhancement_pending.store(false, Ordering::Release);
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
        // Phase C：Speculative 被采纳 → G20 滞回窗口记正反馈
        if had_speculative {
            self.dispatch_record_outcome(true);
        }
        self.maybe_apply_pending_config();
        true
    }

    /// ROW3：按槽下标采纳建议（面板点选 / 数字键共用）。空槽 Consume+No-op。
    ///
    /// 保护窗口内数字键绑定更新前快照（ADR-0019 §5），避免云句后到抢槽造成误触。
    pub fn commit_suggestion_slot(&self, idx: usize) -> bool {
        let now = now_ms();
        let locked_text = {
            let mut lock = self.row3_digit_lock.lock().unwrap();
            match lock.as_ref() {
                Some(l) if l.until_ms > now => l.texts.get(idx).and_then(|t| t.clone()),
                Some(_) => {
                    *lock = None;
                    None
                }
                None => None,
            }
        };
        if let Some(text) = locked_text {
            if !text.is_empty() {
                let channel = self.suggestion_channel_for(&text);
                // Drop the live slot too so the bank stays consistent after adopt.
                let _ = self.ghost_state.lock().unwrap().take(idx);
                return self.adopt_suggestion(&text, channel);
            }
        }
        // Drop the bank lock before accept_ghost_text (it clears the bank).
        let taken = self.ghost_state.lock().unwrap().take(idx);
        if let Some(g) = taken {
            if !g.text.is_empty() {
                return self.adopt_suggestion(&g.text, Some(g.channel));
            }
        }
        true
    }

    /// 建议采纳统一入口：`PrefixCompletion` 被接受时写学习事件（History）。
    ///
    /// 完整码必须在 `accept_ghost_text` **之前**取：它会 `clear_ghost_state`，
    /// 连带清空 `last_issued_prefix`。拿不到完整码时放弃学习，
    /// 不得用键入前缀冒充 key（否则 history inject 会把多音节词当整段候选）。
    pub(super) fn adopt_suggestion(
        &self,
        text: &str,
        channel: Option<crate::runtime::admission::SuggestionChannel>,
    ) -> bool {
        let is_prefix =
            channel == Some(crate::runtime::admission::SuggestionChannel::PrefixCompletion);
        let code = is_prefix
            .then(|| self.prefix_completion_code_for(text))
            .flatten();
        let accepted = self.accept_ghost_text(text);
        if accepted {
            if let Some(code) = code {
                self.record_prefix_completion_learning(&code, text);
            }
        }
        accepted
    }

    /// 银行里是否存在该文本的建议槽，并返回其通道（`AcceptSuggestion { text }` 用）。
    pub(super) fn suggestion_channel_for(
        &self,
        text: &str,
    ) -> Option<crate::runtime::admission::SuggestionChannel> {
        self.ghost_state
            .lock()
            .unwrap()
            .iter_filled()
            .find(|(_, g)| g.text == text)
            .map(|(_, g)| g.channel)
    }

    /// ROW3：数字 6/7/8/9/0 采纳建议槽；空槽 Consume+No-op（不移位）。
    ///
    /// 拉丁词且候选 ≤1 时数字续写入词，留给 reducer，不在此拦截。
    pub(super) fn try_commit_suggestion_digit(&self, k: &ProtocolKey) -> bool {
        if self.is_table() {
            return false;
        }
        // Shift+6 等是中文标点（……），不得当 ROW3 槽键。
        if k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
            || k.modifiers.shift
        {
            return false;
        }
        let Some(idx) = crate::runtime::reducer::keyval_to_suggestion_index(k.keyval) else {
            return false;
        };
        let state = self.store.get();
        if state.is_latin_word() && state.candidates().len() <= 1 {
            return false;
        }
        // 无组合且银行空：不抢占，留给空闲数字/标点路径。
        if self.ghost_state.lock().unwrap().is_empty()
            && !state.is_composing()
            && !state.is_per_char_selecting()
        {
            return false;
        }
        // Consume regardless of empty slot (Composition Key Ownership).
        let _ = self.commit_suggestion_slot(idx);
        true
    }

    /// P5：按键 → Ghost 接受判定（仅 → 且续写槽活跃时消费；Tab 不再采纳）
    pub(super) fn try_accept_ghost_key(&self, k: &ProtocolKey) -> bool {
        if k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key {
            return false;
        }
        // Tab 键盘采纳已废除；仅 → 可作续写后缀采纳（有候选时留给焦点移动）。
        let accept = match (k.key_char, k.keyval) {
            ('\0', 0xFF53) => Some(GhostAcceptKey::ArrowRight),
            _ => None,
        };
        let accept = match accept {
            Some(a) => a,
            None => return false,
        };
        // 组合中已有候选时，→ 用来选下一个词，不采纳续写。
        // 否则 `lujin` 按 → 会把建议直接上屏。
        if matches!(accept, GhostAcceptKey::ArrowRight) {
            let state = self.store.get();
            if (state.is_composing() || state.is_per_char_selecting())
                && !state.active_candidates().is_empty()
            {
                return false;
            }
        }
        // 银行非空才评估；无建议 → → 透传。
        // 过期/迟到由 `accept_ghost` 内部判定 → 清除丢弃（零污染）。
        if self.ghost_state.lock().unwrap().is_empty() {
            return false;
        }
        self.accept_ghost(accept)
    }

    /// 空闲（无组合/无候选/无 Ghost）按 Tab：取光标前最大可用文本（宿主 `surrounding_before`，
    /// 缺失则回退会话已上屏历史）作为上下文触发 AI 续写；成功武装则消费 Tab，否则透传宿主。
    ///
    /// 续写生成进入 `Ready` 后，再按 Tab 由 `handle_continuation_hold_key`
    /// （`HoldKeyClass::Tab -> CommitThenConsume`）直接上屏。
    pub(super) fn try_tab_idle_continuation(&self, k: &ProtocolKey) -> bool {
        if self.is_table() {
            return false;
        }
        if k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
            || k.modifiers.shift
        {
            return false;
        }
        let is_tab = matches!((k.key_char, k.keyval), ('\t', _) | ('\0', 0xFF09));
        if !is_tab {
            return false;
        }

        let state = self.store.get();
        if !state.is_native()
            || state.password_mode
            || state.is_composing()
            || state.is_per_char_selecting()
            || !state.preedit.is_empty()
            || !state.active_candidates().is_empty()
            || !state.accumulated_chars.is_empty()
        {
            return false;
        }
        if !self.ghost_state.lock().unwrap().is_empty() {
            return false;
        }
        if !self.continuation_hold.lock().unwrap().is_idle() {
            return false;
        }

        let snapshot = self.context_snapshot();
        let surrounding = snapshot
            .as_ref()
            .map(|s| s.text.surrounding_before.clone())
            .unwrap_or_default();
        // 光标后原文：续写必须与后文兼容，不能只让模型看前文。
        let following = snapshot
            .as_ref()
            .map(|s| s.text.surrounding_after.clone())
            .unwrap_or_default();
        let context = if !surrounding.trim().is_empty() {
            surrounding
        } else {
            state.context.join("")
        };
        if context.trim().is_empty() {
            return false;
        }

        let epoch = state.epoch;
        self.submit_continuation_request_with_debounce(&context, &following, epoch, 0);
        if self.continuation_pending() {
            self.consumed_key_lifecycle
                .lock()
                .unwrap()
                .arm(k.keyval, now_ms());
            return true;
        }
        false
    }

    /// 实验：空闲（无组合/无候选/无 Ghost）时 Ctrl+Right 用宿主选区（优先）或
    /// surrounding 前文武装续写。
    ///
    /// 仅当 `AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION=1` 时启用。成功武装请求则消费
    /// Ctrl+Right；否则返回 false，保持既有透传（宿主按词跳转），避免无上下文时吞键。
    pub(super) fn try_experiment_ctrl_right_idle_continuation(&self, k: &ProtocolKey) -> bool {
        if k.is_key_release
            || !k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
            || k.modifiers.shift
        {
            return false;
        }
        if k.keyval != crate::runtime::keyval::XK_RIGHT {
            return false;
        }
        let enabled = match std::env::var("AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION") {
            Ok(v) => matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Err(_) => false,
        };
        if !enabled {
            return false;
        }

        let state = self.store.get();
        if !state.is_native()
            || state.password_mode
            || state.is_composing()
            || state.is_per_char_selecting()
            || !state.preedit.is_empty()
            || !state.active_candidates().is_empty()
            || !state.accumulated_chars.is_empty()
        {
            return false;
        }
        if !self.ghost_state.lock().unwrap().is_empty() {
            return false;
        }
        if !self.continuation_hold.lock().unwrap().is_idle() {
            // 已在 Requesting/Ready：仍消费按键，避免宿主按词跳转干扰实验观察。
            eprintln!("auri experiment: ctrl+right idle continuation skipped (hold not idle)");
            return true;
        }

        let text = self.context_snapshot().map(|s| s.text);
        let selected = text
            .as_ref()
            .map(|t| t.selected_text.as_str())
            .unwrap_or("")
            .trim();
        let before = text
            .as_ref()
            .map(|t| t.surrounding_before.as_str())
            .unwrap_or("")
            .trim();
        let following = text
            .as_ref()
            .map(|t| t.surrounding_after.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let (context, source) = if !selected.is_empty() {
            (selected.to_string(), "selected")
        } else if !before.is_empty() {
            (before.to_string(), "surrounding_before")
        } else {
            eprintln!(
                "auri experiment: ctrl+right idle continuation skipped (empty selection and surrounding_before)"
            );
            return false;
        };

        let epoch = state.epoch;
        let chars = context.chars().count();
        self.submit_continuation_request(&context, &following, epoch);
        if self.continuation_pending() {
            eprintln!("auri experiment: ctrl+right armed continuation ({source} chars={chars})");
            return true;
        }
        eprintln!("auri experiment: ctrl+right continuation submit failed closed");
        false
    }

    /// ★ 提交 AI 续写请求（使用配置的 `idle_trigger_ms` 防抖）
    pub(super) fn submit_continuation_request(&self, context: &str, following: &str, epoch: u64) {
        let debounce_ms = self.config.read().unwrap().continuation.idle_trigger_ms;
        self.submit_continuation_request_with_debounce(context, following, epoch, debounce_ms);
    }

    /// ★ 提交 AI 续写请求（显式指定防抖：Tab 主动触发传 `0` 立即发请求）
    pub(super) fn submit_continuation_request_with_debounce(
        &self,
        context: &str,
        following: &str,
        epoch: u64,
        debounce_ms: u64,
    ) {
        // ★ P2 §4.6 纪律 5：password + Stale/Unknown → 禁 AI 续写（Ghost Text）
        let policy = self.effective_policy();
        if policy.forbids_enhancement() || self.reconciliation_barrier() {
            return;
        }
        let cfg = self.config.read().unwrap().clone();
        // 与云精排武装对齐：continuation ∧ llm.is_ready ∧ cloud_allowed
        if !cfg.continuation.enabled || !cfg.llm.is_ready() || !policy.cloud_allowed {
            return;
        }

        // 光标前窗口：取末尾 N 字，并在截断落于句中时从下一句首开始。
        // 这样模型看到的是完整句子，而不是半句锚点。
        let truncated = if cfg.continuation.context_window_chars > 0 {
            continuation_left_window(context, cfg.continuation.context_window_chars)
        } else {
            context.to_string()
        };

        // 上下文脱敏
        let safe_context = if cfg.continuation.anonymize_context {
            anonymize_context(&truncated)
        } else {
            truncated
        };

        if safe_context.is_empty() {
            return;
        }

        // 后文窗口：只取光标后前 N 个字符，确保续写与右侧文本兼容。
        let after_truncated: String = if cfg.continuation.context_window_chars > 0 {
            following
                .chars()
                .take(cfg.continuation.context_window_chars)
                .collect()
        } else {
            following.to_string()
        };
        let safe_following = if cfg.continuation.anonymize_context {
            anonymize_context(&after_truncated)
        } else {
            after_truncated
        };

        // RFC R1：分配票据并进入 Requesting；失败即 fail closed，不发请求。
        let Some(request_id) = self.begin_continuation_request() else {
            return;
        };
        // 丢弃未发出的精排：随后的 post-frame fence 不得再向 worker 投递，
        // 否则会 cancel 刚入队的续写。
        self.drop_pending_enhancement();
        self.refining_mask.store(0, Ordering::Release);

        // ★ 续写属云端平面：`CloudJob`；防抖由 `continuation_config.idle_trigger_ms` 携带，
        //   mux 负责等待并响应 `cancel_flag`；`task_context` 取自宿主 `field_purpose`。
        let task_context = self
            .context_snapshot()
            .map(|s| s.host.field_purpose.trim().to_string())
            .filter(|p| !p.eq_ignore_ascii_case("normal"))
            .unwrap_or_default();
        let mut continuation_config = cfg.continuation.clone();
        continuation_config.idle_trigger_ms = debounce_ms;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self
            .cloud_cancel
            .lock()
            .unwrap()
            .replace(Arc::clone(&cancel_flag))
        {
            prev.store(true, Ordering::Release);
        }
        let job = CloudJob {
            session_id: self.session_id(),
            generation: self.composition_generation.load(Ordering::Relaxed),
            ticket: self.cloud_ticket.fetch_add(1, Ordering::Relaxed) + 1,
            cancel_flag,
            endpoint: Arc::new(cfg.llm.clone()),
            sentence_post: None,
            payload: CloudPayload::Continuation {
                left: safe_context,
                right: safe_following,
                task_context,
                request_id,
                continuation_config,
                continuation: self.continuation_poster(),
            },
        };
        // ★ P5/轮询联动：登记在途（前端空闲自停轮询的豁免依据；慢速 LLM 产出不丢失）
        self.continuation_in_flight.store(epoch, Ordering::Relaxed);
        let _ = self.ai_tx.lock().unwrap().send(job);
    }
}
