//! Scheduler sub-module: Async Admission & Lifecycle Fences (Neural/Cloud Refinement, Slabs, Provenance).

use super::*;

/// 4M 逐候选事实：只有 Scheduler 同时看得到 `CandidateEntry` 与 raw preedit 长度。
///
/// `answers_key`：覆盖整条键入串（`consumed_end == raw_len`；旧数据 0 时退回等长）。
/// `trusted_dictionary_hit`：单词典整词 + 精确匹配 + 非纠错/非 ASCII 兜底；
/// 为真时 4M MUST 让位给引擎顺序（可信词典命中携带语料词频）。
///
/// 异步端侧池已移除；本函数仅供同步路径 / 单测事实钉扎保留。
#[cfg(test)]
fn four_m_candidate_facts(
    current: &CompositionState,
    local_pool: &[(String, f32)],
) -> Vec<crate::protocol::neural::NeuralCandidateFacts> {
    use crate::foundation::candidate::{CandidateSource, MatchQuality};
    use crate::protocol::neural::NeuralCandidateFacts;

    // `preedit_str()` 可能带音节撇号（`ai'hua'bing`），而 `consumed_end`
    // 是解码输入的字节跨度（无撇号）；必须去掉撇号再比，否则多音节候选
    // 全部被误判为 answers_key=false，4M 拿不到分数。
    let raw_len: usize = current
        .preedit_str()
        .chars()
        .filter(|c| *c != '\'')
        .map(char::len_utf8)
        .sum();
    let width = local_pool
        .first()
        .map(|(text, _)| text.chars().count())
        .unwrap_or(0);
    local_pool
        .iter()
        .map(|(text, _)| {
            let Some(entry) = current.candidates().iter().find(|c| c.text == *text) else {
                return NeuralCandidateFacts {
                    answers_key: text.chars().count() == width,
                    trusted_dictionary_hit: false,
                };
            };
            let answers_key = entry.consumed_end == raw_len
                || (entry.consumed_end == 0 && entry.text.chars().count() == width);
            let trusted_dictionary_hit = answers_key
                && entry.word_count <= 1
                && entry.match_quality == MatchQuality::Exact
                && matches!(
                    entry.source,
                    CandidateSource::UserDict | CandidateSource::Viterbi
                )
                && !entry.text.chars().any(|c| c.is_ascii_alphabetic());
            NeuralCandidateFacts {
                answers_key,
                trusted_dictionary_hit,
            }
        })
        .collect()
}

impl Scheduler {
    /// 云整句投递（独立 mailbox；ADR-0019 交叉禁令 2：不经本地 neural admit）。
    pub fn cloud_sentence_admit_poster(&self) -> crate::protocol::stage::CloudSentenceAdmit {
        let mailbox = Arc::clone(&self.cloud_sentences);
        Arc::new(move |text, score, epoch, stamp| {
            mailbox.push(crate::runtime::admission::QueuedCloudSentence {
                text,
                score,
                epoch,
                stamp,
            });
        })
    }

    /// Drain cloud sentence results (post-frame, after Base Frame paint).
    pub(super) fn drain_cloud_sentences(&self) {
        for item in self.cloud_sentences.drain() {
            if self.cloud_effects_closed() {
                continue;
            }
            let ev = if let Some(st) = &item.stamp {
                AsyncResultEvent::CloudResult {
                    intent: st.captured_fence.intent_token,
                    revision: st.captured_fence.composition_revision,
                    core_epoch: st.captured_fence.core_epoch,
                    effect_level: Some(EffectLevel::L0CurrentUi),
                    candidates: vec![(item.text, item.score)],
                    ttl_ms: None,
                }
            } else {
                let state = self.store.get();
                AsyncResultEvent::CloudResult {
                    intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
                    revision: CompositionRevision(state.revision),
                    core_epoch: CoreEpoch(item.epoch),
                    effect_level: Some(EffectLevel::L0CurrentUi),
                    candidates: vec![(item.text, item.score)],
                    ttl_ms: None,
                }
            };
            let _ = self.apply_async_result_with_provenance(
                ev,
                item.stamp,
                crate::foundation::candidate::CandidateProvenance::CLOUD_SENTENCE,
            );
        }
    }

    pub(super) fn drain_neural_admissions(&self) {
        while self.drain_one_neural_admission().is_some() {}
    }

    /// Apply one mailbox neural result. `None` = empty. `Some(applied)` = AdmissionApply.
    pub fn drain_one_neural_admission(&self) -> Option<bool> {
        let item = self.async_admissions.pop_front()?;
        let provenance = item.provenance;
        let ev = if let Some(st) = &item.stamp {
            crate::protocol::event::AsyncResultEvent::NeuralResult {
                intent: st.captured_fence.intent_token,
                revision: st.captured_fence.composition_revision,
                core_epoch: st.captured_fence.core_epoch,
                candidates: item.candidates,
            }
        } else {
            let state = self.store.get();
            crate::protocol::event::AsyncResultEvent::NeuralResult {
                intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
                revision: CompositionRevision(state.revision),
                core_epoch: CoreEpoch(item.epoch),
                candidates: item.candidates,
            }
        };
        Some(self.apply_async_result_with_provenance(ev, item.stamp, provenance))
    }

    pub(super) fn drain_ghost_mailbox(&self) {
        let overlay = self.effective_policy().latin_overlay_active();
        for g in self.ghost_mailbox.drain() {
            match g {
                crate::protocol::stage::GhostDelivery::Text {
                    text,
                    confidence,
                    streaming,
                    epoch,
                } => {
                    if overlay {
                        // INV-24 Lemma 6: no Han/pinyin Ghost while the lamp is on.
                        self.present.clear_ghost(epoch);
                        self.present
                            .send_suggestions([None, None, None, None, None], epoch);
                        self.clear_ghost_state();
                        continue;
                    }
                    // Arrival bank: continuation fills the next free slot (or drops if full).
                    self.activate_ghost_channel(
                        &text,
                        confidence,
                        streaming,
                        epoch,
                        crate::runtime::admission::SuggestionChannel::Continuation,
                    );
                }
                crate::protocol::stage::GhostDelivery::Clear { epoch } => {
                    self.present.clear_ghost(epoch);
                    self.present
                        .send_suggestions([None, None, None, None, None], epoch);
                    self.clear_ghost_state();
                    self.mark_continuation_done(epoch);
                }
            }
        }
    }

    /// After Base Frame paint: admit mailbox overlays and deliver Ghost.
    /// Must not run before BaseProjectionApply (INV-05 would wipe the overlay).
    pub fn drain_post_frame_admissions(&self) {
        // continuation → neural → legacy Ghost（prefix 已改为键路径同步写银行）
        self.drain_continuation_mailbox();
        self.drain_neural_admissions();
        self.drain_cloud_sentences();
        self.drain_ghost_mailbox();
    }

    /// Queue a neural result for post-frame AdmissionApply (INV-08 mailbox).
    pub fn enqueue_neural_admission(&self, candidates: Vec<(String, f32)>, epoch: u64) {
        self.enqueue_neural_admission_prov(
            candidates,
            epoch,
            None,
            crate::foundation::candidate::CandidateProvenance::NeuralLocal,
        );
    }

    pub(super) fn enqueue_neural_admission_prov(
        &self,
        candidates: Vec<(String, f32)>,
        epoch: u64,
        stamp: Option<ResultStamp>,
        provenance: crate::foundation::candidate::CandidateProvenance,
    ) {
        self.async_admissions
            .push(crate::runtime::admission::QueuedNeural {
                candidates,
                epoch,
                stamp,
                provenance,
            });
    }

    pub(super) fn note_composition_semantic(&self) {
        self.composition_generation.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn sync_composition_generation(
        &self,
        old: &CompositionState,
        new: &CompositionState,
    ) {
        if crate::runtime::generation::composition_semantic_changed(old, new) {
            self.note_composition_semantic();
        }
    }

    /// P3-D G10：物化当前 ApplicabilitySnapshot（统一观察点；核心 epoch/revision +
    /// 候选集代次 + 配置/模型代次 + 上下文代次）。业务模块只能经此观察点获取，禁止分散拼装。
    pub fn materialize_applicability_snapshot(&self) -> ApplicabilitySnapshot {
        let st = self.store.get();
        let ctx = self.context_mirror.lock().unwrap();
        ApplicabilitySnapshot {
            core_epoch: CoreEpoch(st.epoch),
            intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
            revision: CompositionRevision(st.revision),
            composition_config_epoch: self.composition_semantics_epoch(),
            // A1 §4.4：ConfigEpoch / OutputConfigEpoch 由配置热更新代次驱动（不再是常数 0）
            config_epoch: self.config_epoch(),
            model_epoch: ModelEpoch(0),
            context_epoch: ctx.last_epoch().unwrap_or(ContextEpoch(0)),
            candidate_set_revision: st.candidate_set_revision(),
            output_config_epoch: self.output_epoch(),
            // ★ Amendment 002：Focus 代次（G5；结果侧焦点栅栏维度）
            focus_generation: self.current_focus_generation(),
        }
    }

    /// P3-D G10：捕获 ResultStamp（统一观察点；`dependency_mask` 决定 can_apply 校验维度）
    pub fn capture_result_stamp(&self, mask: DependencyMask) -> ResultStamp {
        let snap = self.materialize_applicability_snapshot();
        ResultStamp {
            captured_fence: LifecycleFence::capture(
                snap.core_epoch,
                snap.intent,
                snap.revision,
                CompositionConfigEpoch(snap.composition_config_epoch),
                ConfigEpoch(snap.config_epoch),
                snap.model_epoch,
            ),
            dependency_mask: mask,
            context_epoch: Some(snap.context_epoch),
            candidate_set_revision: Some(snap.candidate_set_revision),
            output_config_epoch: Some(snap.output_config_epoch),
            focus_generation: Some(snap.focus_generation),
        }
    }

    /// P3-D G15：最近一次 Commit 原子捕获（提交正确性绑定 anchor，不依赖 UI 时序巧合）
    pub fn last_commit_anchor(&self) -> Option<CommitAnchor> {
        self.last_commit_anchor.lock().unwrap().clone()
    }

    /// P3-D §6.5：精排缓存命中（None = 未命中）
    pub fn refinement_cache_get(&self, key: &RefinementKey) -> Option<CachedRefinement> {
        self.refinement_cache.lock().unwrap().get(key).cloned()
    }

    /// P3-D §6.5：精排缓存写入（pairs + provenance）
    pub fn refinement_cache_insert(&self, key: RefinementKey, value: CachedRefinement) {
        self.refinement_cache.lock().unwrap().insert(key, value);
    }

    /// P3-D §6.5：精排缓存大小（测试/诊断）
    pub fn refinement_cache_len(&self) -> usize {
        self.refinement_cache.lock().unwrap().len()
    }

    /// P3-E G17.2：Commit/Clear → generation++ → 该 Intent 槽位 eligible / 释放复用
    pub fn slab_advance_generation(&self) {
        self.candidate_slab.lock().unwrap().advance_generation();
    }

    /// P3-E G17.4：Commit 候选晋升持久区（零分配槽位标记迁移）→ Persistent 句柄
    pub fn slab_promote_committed(&self, text: &str, score: f32) -> Option<SlabRef> {
        let mut slab = self.candidate_slab.lock().unwrap();
        let gen = slab.generation;
        slab.promote(
            gen,
            CompactCandidate::new(
                score,
                crate::protocol::candidate::CandidateSource::Lexical,
                compact_payload_for(text),
            ),
        )
        .ok()
    }

    /// 当前环形代次
    pub fn slab_ring_generation(&self) -> u16 {
        self.candidate_slab.lock().unwrap().ring_generation()
    }

    /// 持久区条目数
    pub fn slab_persistent_len(&self) -> usize {
        self.candidate_slab.lock().unwrap().persistent.len()
    }

    /// 设置用户焦点锁定：用户正在与候选列表交互 → 禁止动态调序区重排（仅追加）
    pub fn set_focus_locked(&self, locked: bool) {
        self.present.set_focus_locked(locked);
    }

    /// 注册/取消 AI 结果完成回调
    pub fn set_ai_callback(&self, cb: Option<Arc<dyn Fn(Vec<(String, f32)>, u64) + Send + Sync>>) {
        *self.ai_callback.lock().unwrap() = cb;
    }

    /// 注册/取消 AI 开始回调（异步精排启动时通知 UI）
    pub fn set_ai_start_callback(&self, cb: Option<Arc<dyn Fn(&str, u64) + Send + Sync>>) {
        *self.ai_start_callback.lock().unwrap() = cb;
    }

    /// 注入外部 AI 结果（前端/AI Daemon 回调）
    ///
    /// 将候选词追加到 PresentSink（仅 append，绝不修改冻结槽位）。
    /// `source_epoch` 用于 Epoch 栅栏校验，过期结果被静默丢弃。
    /// 同时触发已注册的 AI 完成回调（主动推送前端）。
    pub fn inject_ai_result(&self, candidates: Vec<(String, f32)>, source_epoch: u64) {
        let state = self.store.get();
        let _ = self.apply_async_result(
            crate::protocol::event::AsyncResultEvent::NeuralResult {
                intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
                revision: CompositionRevision(state.revision),
                core_epoch: CoreEpoch(source_epoch),
                candidates,
            },
            None,
        );
    }

    /// P4-D：外部 AI 结果注入（stamped 变体；`ResultStamp::can_apply` 依赖掩码准入）
    pub fn inject_ai_result_stamped(
        &self,
        candidates: Vec<(String, f32)>,
        source_epoch: u64,
        stamp: ResultStamp,
    ) {
        let state = self.store.get();
        let _ = self.apply_async_result(
            crate::protocol::event::AsyncResultEvent::NeuralResult {
                intent: IntentToken(self.intent_token.load(Ordering::Relaxed)),
                revision: CompositionRevision(state.revision),
                core_epoch: CoreEpoch(source_epoch),
                candidates,
            },
            Some(stamp),
        );
    }

    /// P4-E G16：异步注入路径构建合并索引（SurfaceTextHash；不在 Critical Path）
    pub fn provenance_register(&self, text: &str) {
        let key = CandidateEquivalenceKey::new(
            text.to_string(),
            hash_surface(text),
            crate::protocol::candidate::SegmentationCompatibility::new(true, true, true),
        );
        self.multi_provenance.lock().unwrap().build_index(key);
    }

    /// P4-E G16：同形异源判定（Merge / KeepParallelEdges）
    pub fn provenance_resolve(&self, text: &str) -> MergeDecision {
        let key = CandidateEquivalenceKey::new(
            text.to_string(),
            hash_surface(text),
            crate::protocol::candidate::SegmentationCompatibility::new(true, true, true),
        );
        self.multi_provenance.lock().unwrap().resolve(&key)
    }

    /// P4-E §6.8：生成候选先验折价（G16.3 校准锚点）——`log_prior + lm − |penalty|`
    pub fn generative_synthetic_score(&self, log_prior: f32, lm_score: f32) -> f32 {
        synthetic_score(log_prior, lm_score, GENERATIVITY_PENALTY_DEFAULT)
    }

    pub(super) fn apply_runtime_cloud(&self, event: RuntimeEvent) {
        let Some(async_ev) = crate::runtime::admission::async_from_runtime(&event) else {
            return;
        };
        let AsyncResultEvent::CloudResult {
            intent,
            revision,
            core_epoch,
            effect_level,
            candidates,
            ttl_ms,
        } = async_ev
        else {
            return;
        };
        if self.cloud_effects_closed() {
            return;
        }
        let level = effect_level.unwrap_or(EffectLevel::L0CurrentUi);
        match level {
            EffectLevel::L0CurrentUi | EffectLevel::L0DependencyScoped => {
                if !self.cloud_overlay_stamp_current(intent, revision, core_epoch) {
                    return;
                }
                for (t, _) in &candidates {
                    self.provenance_register(t);
                }
                let stamp = self.capture_result_stamp(DependencyMask::local_candidate_rerank());
                let _ = self.apply_async_result_with_provenance(
                    AsyncResultEvent::CloudResult {
                        intent,
                        revision,
                        core_epoch,
                        effect_level,
                        candidates,
                        ttl_ms,
                    },
                    Some(stamp),
                    crate::foundation::candidate::CandidateProvenance::NeuralCloud,
                );
            }
            EffectLevel::L1SpeculativeContext => {
                // P2：Memory 已删除；弱上下文不再进入词汇层，仅保留事件分支。
            }
            EffectLevel::L2ObservedMemory => {
                // 云端猜测不能自己变成用户记忆。确认发生在 Tab / 提交。
            }
        }
    }

    pub(super) fn cloud_effects_closed(&self) -> bool {
        self.reconciliation_barrier()
            || self.store.get().password_mode
            || !self.effective_policy().cloud_allowed
    }

    pub(super) fn cloud_intent_current(&self, intent: IntentToken) -> bool {
        intent == IntentToken(self.intent_token.load(Ordering::Relaxed))
    }

    /// 云端事件自带的栅栏。和当前组合不一致就丢掉，不用到达时刻的新戳把它洗成有效。
    pub(super) fn cloud_overlay_stamp_current(
        &self,
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
    ) -> bool {
        if !self.cloud_intent_current(intent) {
            return false;
        }
        let state = self.store.get();
        revision.as_u64() == state.revision && core_epoch.as_u64() == state.epoch
    }

    /// 触发 AI 完成回调（若已注册）
    pub(super) fn fire_ai_callback(&self, candidates: Vec<(String, f32)>, epoch: u64) {
        let cb = self.ai_callback.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb(candidates, epoch);
        }
    }

    /// ★ D-21（A17 Early Exit）：取消在途 AI 任务——发送 cancel-only 请求
    /// （preedit 为空 → worker 置 cancel_flag 并跳过，推理循环提前退出）。
    /// 调用点：Idle 归约后（组合清空）与 FocusOut Revoke 后。
    ///
    /// 若 Tab 续写正处于 `Requesting`，只丢弃精排 pending，**不**发 cancel-only：
    /// 否则同通道上的精排/空闲取消会把刚武装的续写一并掐死（面板「续写中…」闪灭）。
    /// 续写取消必须先经 `invalidate_continuation_request`（会先把 hold 置 Idle）。
    pub(super) fn cancel_in_flight_ai(&self, _epoch: u64) {
        let had_pending = self.pending_enhancement.lock().unwrap().is_some();
        let had_inflight = self.enhancement_inflight.swap(false, Ordering::AcqRel);
        if had_pending || had_inflight {
            self.enhancement_telemetry
                .cancelled
                .fetch_add(1, Ordering::Relaxed);
        }
        self.drop_pending_enhancement();
        if self.continuation_hold.lock().unwrap().is_requesting() {
            return;
        }
        // 云端：置位在途旗并通知 mux 取消该会话在途任务（cancel-only，无载荷）。
        let flag = self
            .cloud_cancel
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
        flag.store(true, Ordering::Release);
        let _ = self.ai_tx.lock().unwrap().send(CloudJob {
            session_id: self.session_id(),
            generation: self.composition_generation.load(Ordering::Relaxed),
            ticket: self.cloud_ticket.load(Ordering::Relaxed),
            cancel_flag: flag,
            endpoint: Arc::new(LlmConfig::default()),
            sentence_post: None,
            payload: CloudPayload::CancelInFlight,
        });
    }

    /// Admission family: overlay only. Never FactTransition / Reducer / PassedThrough.
    /// P4-B3: apply the highest non-expired stored role after a role result
    /// expires or is invalidated. Returns false when no state change was needed.
    pub(super) fn apply_best_suggestion_role(&self) -> bool {
        let state = self.store.get();
        let best = {
            let store = self.suggestion_roles.lock().unwrap();
            store
                .best()
                .map(|entry| (entry.overlay.model_role, entry.overlay.clone()))
        };
        let mut next = (*state).clone();
        match best {
            Some((role, overlay)) => {
                next = crate::runtime::admission::admission_apply(next, overlay);
                *self.refinement_role.lock().unwrap() = Some(role);
            }
            None => {
                next.candidate.clear_refinement_overlay();
                next.candidate.set_speculative_slot(None);
                *self.refinement_role.lock().unwrap() = None;
            }
        }
        self.store.set(Arc::new(next));
        true
    }

    /// P4-B3: drop expired role results, then fall back if the displayed role
    /// disappeared. The caller is the scheduler tick path.
    pub(super) fn expire_suggestion_roles(&self, now_ms: u64) -> bool {
        let (changed, displayed_gone) = {
            let mut store = self.suggestion_roles.lock().unwrap();
            let displayed = *self.refinement_role.lock().unwrap();
            let changed = store.expire(now_ms);
            let displayed_gone = displayed.is_some_and(|role| !store.contains(role));
            (changed, displayed_gone)
        };
        if !changed {
            return false;
        }
        if displayed_gone {
            self.apply_best_suggestion_role();
        }
        true
    }

    /// P5-B: configuration rollback must remove disabled role results
    /// immediately and fall back if the displayed role disappeared.
    pub(super) fn reconcile_suggestion_roles_after_config(&self) -> bool {
        let cloud_sentence = {
            let cfg = self.config.read().unwrap();
            cfg.neural_cloud_sentence_enabled
        };
        let (changed, displayed_gone) = {
            let mut store = self.suggestion_roles.lock().unwrap();
            let displayed = *self.refinement_role.lock().unwrap();
            let changed = store.retain_enabled(cloud_sentence);
            let displayed_gone = displayed.is_some_and(|role| !store.contains(role));
            (changed, displayed_gone)
        };
        if !changed {
            return false;
        }
        if displayed_gone {
            self.apply_best_suggestion_role();
            self.present_current_candidate_page(UpdateFlag::FullRefresh);
        }
        true
    }

    pub(super) fn apply_async_result(
        &self,
        event: crate::protocol::event::AsyncResultEvent,
        stamp: Option<ResultStamp>,
    ) -> bool {
        self.apply_async_result_with_provenance(
            event,
            stamp,
            crate::foundation::candidate::CandidateProvenance::NeuralLocal,
        )
    }

    pub(super) fn apply_async_result_with_provenance(
        &self,
        event: crate::protocol::event::AsyncResultEvent,
        stamp: Option<ResultStamp>,
        provenance: crate::foundation::candidate::CandidateProvenance,
    ) -> bool {
        if self.reconciliation_barrier() {
            return false;
        }
        // G10：存在 ResultStamp 时必须通过 ApplicabilitySnapshot 校验依赖维度
        if let Some(ref s) = stamp {
            let snap = self.materialize_applicability_snapshot();
            if !s.can_apply(&snap) {
                return false;
            }
        }
        let old = self.store.get();
        let policy = self.effective_policy();
        let (experimental_unfiltered, fuzzy_enabled, fuzzy_pairs) = {
            let cfg = self.config.read().unwrap();
            let pairs: Vec<crate::foundation::fuzzy::FuzzyPair> = cfg
                .fuzzy_pairs
                .iter()
                .filter_map(|k| crate::foundation::fuzzy::parse_pair(k))
                .collect();
            (
                cfg.neural_experimental_unfiltered,
                cfg.fuzzy_enabled,
                if pairs.is_empty() {
                    crate::foundation::fuzzy::DEFAULT_FUZZY_PAIRS.to_vec()
                } else {
                    pairs
                },
            )
        };
        let decision = crate::runtime::admission::admit_with_options(
            &old,
            &event,
            &policy,
            experimental_unfiltered,
            fuzzy_enabled,
            &fuzzy_pairs,
        );
        if decision.internal != crate::protocol::event::InternalEventOutcome::Applied {
            return false;
        }
        let Some(overlay) = decision.overlay else {
            return false;
        };
        if overlay.channel == crate::runtime::admission::SuggestionChannel::CloudSentence {
            return self.apply_cloud_sentence_overlay(&old, overlay);
        }
        self.apply_role_overlay(
            old,
            overlay,
            matches!(&event, AsyncResultEvent::NeuralResult { .. }),
            provenance,
        )
    }

    /// Role-arbitrated overlay apply (4M/25M store, state overlay, RefinementCache,
    /// ROW3 speculative). Split out so role arbitration stays unit-testable now that
    /// the cloud no longer produces role overlays (ADR-0019).
    pub(super) fn apply_role_overlay(
        &self,
        old: Arc<CompositionState>,
        overlay: crate::runtime::admission::RefinementOverlay,
        is_neural_event: bool,
        provenance: crate::foundation::candidate::CandidateProvenance,
    ) -> bool {
        let role_enabled = {
            let cfg = self.config.read().unwrap();
            match overlay.model_role {
                crate::runtime::frame_shadow::SuggestionModelRole::CloudSentence => {
                    cfg.neural_cloud_sentence_enabled
                }
                crate::runtime::frame_shadow::SuggestionModelRole::SyncNoise => true,
            }
        };
        if !role_enabled {
            return false;
        }
        let mut store = self.suggestion_roles.lock().unwrap();
        store.sync_generation(old.candidate_set_revision());
        store.put(overlay.model_role, overlay.clone(), now_ms());
        let current_role = *self.refinement_role.lock().unwrap();
        if !old.refinement_overlay().is_empty() {
            if let Some(current) = current_role {
                if !crate::runtime::admission::role_arbitrates(overlay.model_role, current) {
                    // P4-B2: retain the lower-role result independently; it is
                    // not displayed while a higher role owns the overlay.
                    return false;
                }
            }
        }
        // If the state overlay was cleared without changing the generation,
        // restore the highest stored role rather than the arriving result.
        let mut overlay = if old.refinement_overlay().is_empty() {
            store
                .best()
                .map(|entry| entry.overlay.clone())
                .unwrap_or(overlay)
        } else {
            overlay
        };
        // Arrival bank: generative fills a free slot even when rerank is already present.
        // Mailbox / worker nails Local vs Cloud; direct inject keeps NeuralLocal default.
        if provenance.is_neural() {
            overlay.provenance = provenance;
        }
        *self.refinement_role.lock().unwrap() = Some(overlay.model_role);
        let new_state = crate::runtime::admission::admission_apply((*old).clone(), overlay.clone());
        self.store.set(Arc::new(new_state));
        // 结果落地：在途精排完成（非 cancel）
        self.enhancement_inflight.store(false, Ordering::Release);
        // Phase D：命中路径与 worker 回写共用同一 cache 键
        if is_neural_event && (!overlay.slot1n.is_empty() || overlay.speculative.is_some()) {
            let st = self.store.get();
            let (left, right) = self.cloud_rerank_context(&st.context);
            let key = RefinementKey::new(
                &st.display_preedit_str(),
                st.candidate_set_revision(),
                self.config_epoch(),
            )
            .with_context(&left, &right);
            let mut cached = overlay.slot1n.clone();
            if let Some((ref text, score)) = overlay.speculative {
                cached.insert(0, (text.clone(), score));
            }
            if !cached.is_empty() {
                self.refinement_cache_insert(
                    key,
                    CachedRefinement::new(cached, overlay.provenance),
                );
            }
        }
        self.present.set_enhancement_provenance(overlay.provenance);
        self.present_enhancement_projection();
        if !overlay.slot1n.is_empty() {
            let epoch = self.store.get().epoch;
            self.fire_ai_callback(overlay.slot1n.clone(), epoch);
        }
        // SpeculativeSlot → ROW3 bank + activate for digit/GhostAdoption (ADS Phase A).
        // Space remains CommitAnchor / StableSlot; never swaps Slot 0 here.
        if let Some((text, confidence)) = overlay.speculative {
            let emphasize = self.evaluate_speculative_emphasis(confidence);
            let display_confidence = if emphasize {
                confidence.max(0.85)
            } else {
                confidence
            };
            {
                let old = self.store.get();
                if emphasize != old.speculative_emphasized {
                    let mut next = (*old).clone();
                    next.speculative_emphasized = emphasize;
                    self.store.set(Arc::new(next));
                }
            }
            self.present.set_speculative_visual_focus(emphasize);
            let epoch = self.store.get().epoch;
            self.activate_ghost_channel(&text, display_confidence, false, epoch, overlay.channel);
            // G7∨G9 强调 → 强制 FullRefresh（可感知淡入；仍不写 Stable）
            if emphasize {
                self.present_enhancement_projection();
            }
        } else {
            self.present.set_speculative_visual_focus(false);
        }
        self.enhancement_pending.store(true, Ordering::Release);
        true
    }

    /// 云整句只进 ROW3 银行：不写 `speculative_slot` / Slot 1..N / `suggestion_roles` /
    /// RefinementCache，也不改 ROW2 角标 provenance（云句不属于 ROW2 候选）。
    /// 用户正在翻页（page ≠ 0）时不抢槽（ADR-0019 §5 静止覆盖）。
    /// ROW3 延迟保护锁见 [`publish_suggestion_bank`] / [`commit_suggestion_slot`]。
    fn apply_cloud_sentence_overlay(
        &self,
        old: &CompositionState,
        overlay: crate::runtime::admission::RefinementOverlay,
    ) -> bool {
        let Some((text, _score)) = overlay.speculative else {
            return false;
        };
        if old.current_page() != 0 {
            return false;
        }
        let epoch = old.epoch;
        let changed = self.ghost_state.lock().unwrap().replace_channel_inplace(
            crate::runtime::admission::SuggestionChannel::CloudSentence,
            std::slice::from_ref(&text),
            epoch,
        );
        if changed {
            self.publish_suggestion_bank(epoch);
        }
        self.enhancement_inflight.store(false, Ordering::Release);
        self.enhancement_pending.store(true, Ordering::Release);
        changed
    }

    /// Phase C：G7 Quiescent ∨ G9 ConfidencePreemption → Speculative 视觉强调准入。
    /// **不**授权 StableSlot / CommitAnchor 更新。
    pub(super) fn evaluate_speculative_emphasis(&self, neural_score: f32) -> bool {
        use crate::protocol::quiescent::{
            may_emphasize_speculative, ConfidencePreemption, QuiescentState,
        };
        let gap_ms = self.last_key_gap_ms(now_ms());
        let g7 = QuiescentState {
            idle_elapsed: std::time::Duration::from_millis(gap_ms),
            idle_threshold: std::time::Duration::from_millis(100),
            has_pending_input_event: false,
            has_active_focus_boundary: self.reconciliation_barrier(),
            has_updated_composition_revision: false,
            has_pending_commit_candidate: false,
        };
        let (local_margin, local_top1) = *self.last_local_margin.lock().unwrap();
        let mut g9 = ConfidencePreemption::new(0.5, 0.15);
        g9.top1_minus_top2 = local_margin;
        g9.neural_score_delta = (neural_score - local_top1).max(0.0);
        g9.has_pending_input = false;
        g9.has_pending_commit = false;
        g9.active_tail_being_edited = gap_ms < 50;
        g9.animation_gradual = true;
        may_emphasize_speculative(&g7, &g9)
    }

    /// Materialize StableSlot + Slot 1..N overlay into PresentSink for FrameReady.
    ///
    /// Phase B：击键间隙 ≥200ms（CadenceBurst 停顿）→ `FullRefresh` 可感知刷新；
    /// 高速输入 → `SilentReorder` 静默重排。
    /// Phase C：`speculative_emphasized` → 强制 `FullRefresh`。
    pub(super) fn neural_fusion_lambda(&self) -> f32 {
        let cfg = self.config.read().unwrap();
        if cfg.neural_rerank.mode == NeuralMode::Disabled || !self.effective_policy().neural_allowed
        {
            return 0.0;
        }
        cfg.score_weight_neural as f32
    }

    pub(super) fn invalidate_enhancement(&self) {
        self.enhancement_pending.store(false, Ordering::Release);
        self.drop_pending_enhancement();
        // 新 Base 投影会重建候选；允许同简拼串再次尝试 L1。
        *self.abbrev_l1_attempted.lock().unwrap() = String::new();
    }

    pub(super) fn drop_pending_enhancement(&self) {
        self.refining_mask.store(0, Ordering::Release);
        *self.pending_enhancement.lock().unwrap() = None;
    }

    /// 云语句触发谓词（ADR-0019 §5 触发错开）：长整句、完整音节、非冻结中间态、
    /// 键隙停顿、普通文本用途。隐私闸（barrier / password / cloud_allowed / llm）已在
    /// `post_frame_arming` 与 `InferencePlan::cloud_sentence` 前置。
    fn cloud_sentence_trigger(
        &self,
        preedit: &str,
        syl_est: usize,
        gap_ms: u64,
        current: &CompositionState,
    ) -> bool {
        if preedit.is_empty()
            || syl_est < CLOUD_SENTENCE_MIN_SYLLABLES
            || current.frozen_prefix_byte_end() > 0
            || !preedit
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '\'')
            || !enhancement_cadence_permits(gap_ms, true)
        {
            return false;
        }
        match self.context_snapshot_accepting_focus() {
            Some(snapshot) => {
                matches!(snapshot.host.field_purpose.trim(), "" | "normal")
            }
            None => true,
        }
    }

    pub(super) fn arm_post_frame_enhancement(
        &self,
        plan: &InferencePlan,
        local_pool: Vec<(String, f32)>,
        preedit: &str,
        current: &CompositionState,
    ) {
        let policy = self.effective_policy();
        let barrier = self.reconciliation_barrier();
        let cfg = self.config.read().unwrap().clone();
        let llm_ready = cfg.llm.is_ready();
        let arming = post_frame_arming(plan, &policy, preedit, barrier, llm_ready);
        if !arming.any() {
            self.drop_pending_enhancement();
            return;
        }
        let mask = DependencyMask::local_candidate_rerank().0 as u32;

        self.enhancement_telemetry
            .consider
            .fetch_add(1, Ordering::Relaxed);

        // Keep margin telemetry for diagnostics even though async on-device is gone.
        {
            let (margin, top1) = if local_pool.len() >= 2 {
                ((local_pool[0].1 - local_pool[1].1).abs(), local_pool[0].1)
            } else if let Some((_, s)) = local_pool.first() {
                (0.0, *s)
            } else {
                (0.0, 0.0)
            };
            *self.last_local_margin.lock().unwrap() = (margin, top1);
        }

        let gap = self.inter_key_gap_ms();
        let syl_est = self.estimate_syllables(preedit);
        let cloud_wanted =
            arming.cloud_sentence && self.cloud_sentence_trigger(preedit, syl_est, gap, current);
        if !cloud_wanted {
            self.drop_pending_enhancement();
            return;
        }

        let (left, right) = self.cloud_rerank_context(&current.context);
        let cloud = Some(CloudJob {
            session_id: self.session_id(),
            generation: 0,
            ticket: 0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            endpoint: Arc::new(cfg.llm.clone()),
            sentence_post: Some(self.cloud_sentence_admit_poster()),
            payload: CloudPayload::SentenceRecommend {
                left: left.clone(),
                right: right.clone(),
                normalized_pinyin: self.normalized_pinyin_for_cloud(preedit),
                stamp: None,
            },
        });

        self.refining_mask.store(mask, Ordering::Release);
        *self.pending_enhancement.lock().unwrap() = Some(PendingEnhancement {
            cloud,
            cache_left: left,
            cache_right: right,
        });
        self.enhancement_telemetry
            .armed
            .fetch_add(1, Ordering::Relaxed);
    }

    /// 归一化作用域拼音：小写、音节以 `'` 分隔（拿不到切分时退回 preedit）。
    fn normalized_pinyin_for_cloud(&self, preedit: &str) -> String {
        let syllables = self.split_syllables(preedit);
        let joined = if syllables.is_empty() {
            preedit.to_string()
        } else {
            syllables.join("'")
        };
        joined.to_ascii_lowercase()
    }

    /// Amendment 0001: issue Enhancement from one post-frame fence observation.
    pub fn issue_post_frame_enhancement(&self) {
        // 续写 Requesting 时不得再向云端平面投递语句推荐：新云任务会取代（取消）续写。
        if self.continuation_hold.lock().unwrap().is_requesting() {
            self.drop_pending_enhancement();
            self.refining_mask.store(0, Ordering::Release);
            return;
        }
        let Some(pending) = self.pending_enhancement.lock().unwrap().take() else {
            self.refining_mask.store(0, Ordering::Release);
            return;
        };
        self.refining_mask.store(0, Ordering::Release);
        if self.reconciliation_barrier() {
            return;
        }
        let PendingEnhancement {
            cloud,
            cache_left: _,
            cache_right: _,
        } = pending;
        if let Some(job) = cloud {
            self.issue_cloud_sentence_job(job);
        }
    }

    fn issue_cloud_sentence_job(&self, mut job: CloudJob) {
        job.generation = self.composition_generation.load(Ordering::Relaxed);
        job.ticket = self.cloud_ticket.fetch_add(1, Ordering::Relaxed) + 1;
        let stamp = self.capture_result_stamp(DependencyMask::prefix_completion());
        if let CloudPayload::SentenceRecommend { stamp: slot, .. } = &mut job.payload {
            *slot = Some(stamp);
        }
        if let Some(prev) = self
            .cloud_cancel
            .lock()
            .unwrap()
            .replace(Arc::clone(&job.cancel_flag))
        {
            prev.store(true, Ordering::Release);
        }
        let _ = self.ai_tx.lock().unwrap().send(job);
    }

    /// Tier1 空转观测快照（测试 / 运维）。
    pub fn enhancement_telemetry_snapshot(
        &self,
    ) -> crate::runtime::diagnostics::EnhancementTelemetrySnapshot {
        self.enhancement_telemetry.snapshot()
    }
}

#[cfg(test)]
mod four_m_facts_tests {
    use super::*;
    use crate::foundation::candidate::CandidateProvenance;

    fn state_with(candidates: Vec<CandidateEntry>) -> CompositionState {
        let mut state = CompositionState::new();
        state.preedit = "zai".chars().collect();
        state.candidate.set_candidates(Arc::from(candidates));
        state
    }

    #[test]
    fn apostrophe_preedit_still_answers_whole_key() {
        let mut state = state_with(vec![dictionary("爱滑冰", 9, 2)]);
        state.preedit = "ai'hua'bing".chars().collect();
        let pool = vec![("爱滑冰".to_string(), 0.0)];
        let facts = four_m_candidate_facts(&state, &pool);
        assert!(facts[0].answers_key, "撇号不应让整句候选变成前缀");
    }

    fn dictionary(text: &str, consumed_end: usize, word_count: usize) -> CandidateEntry {
        CandidateEntry::new(text, 1, 0)
            .with_origin(CandidateSource::Viterbi, CandidateProvenance::Lexical)
            .with_consumed_end(consumed_end)
            .with_word_count(word_count)
    }

    #[test]
    fn zai_single_character_dictionary_hits_are_trusted() {
        let state = state_with(vec![
            dictionary("载", 3, 1),
            dictionary("在", 3, 1),
            dictionary("𠕅", 3, 1),
        ]);
        let pool: Vec<(String, f32)> = ["载", "在", "𠕅"]
            .into_iter()
            .map(|t| (t.to_string(), 0.0))
            .collect();
        let facts = four_m_candidate_facts(&state, &pool);
        assert_eq!(facts.len(), 3);
        assert!(facts.iter().all(|f| f.answers_key));
        assert!(
            facts.iter().all(|f| f.trusted_dictionary_hit),
            "整键单词典命中必须让 4M 让位"
        );
    }

    #[test]
    fn lattice_path_is_answer_but_not_trusted_dictionary_hit() {
        let state = state_with(vec![dictionary("在", 3, 2)]);
        let pool = vec![("在".to_string(), 0.0)];
        let facts = four_m_candidate_facts(&state, &pool);
        assert!(facts[0].answers_key);
        assert!(!facts[0].trusted_dictionary_hit);
    }

    #[test]
    fn prefix_candidate_does_not_answer_key() {
        let state = state_with(vec![dictionary("在", 1, 1)]);
        let pool = vec![("在".to_string(), 0.0)];
        let facts = four_m_candidate_facts(&state, &pool);
        assert!(!facts[0].answers_key);
        assert!(!facts[0].trusted_dictionary_hit);
    }
}
