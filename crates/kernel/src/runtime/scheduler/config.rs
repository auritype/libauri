//! Scheduler sub-module: Configuration, Context Mirror & Environment Management (Hot-reload, Stash, Hardware).

use super::*;

impl Scheduler {
    /// 设置引擎配置 —— Config 热更新（§4.4，P2）三语义 × 迁移裁决接线
    ///
    /// - `classify_engine_config_delta` 判定影响域（组分语义 / 推理域 / 非语义）；
    /// - `ConfigReloadDecision::decide(impact, has_active_composition)` 产出应用时机 + 迁移裁决；
    /// - NonSemantic / InferenceOnly → 立即（或下一推理边界）应用既有字段；
    /// - CompositionSemantic：活跃组合 → **Deferred**（挂起，等 Commit/Clear 后切换——§4.4 禁
    ///   「一刀切下一键生效」，新配置不得直接作用于旧 CompositionState）；
    ///   无活跃组合 → 空态迁移 = Migrated，立即应用。
    ///
    /// 返回决策（供调用方观察/测试；FFI 可忽略）。
    pub fn set_config(&self, config: CoreConfig) -> ConfigReloadDecision {
        let old = self.config.read().unwrap().clone();
        let impact = classify_engine_config_delta(&old, &config);
        let has_active = has_active_composition(&self.store.get());
        let decision = ConfigReloadDecision::decide(impact, has_active);
        match decision.timing {
            ApplyTiming::Immediate | ApplyTiming::NextInference => {
                self.commit_config(config, impact);
                if impact == ConfigImpact::OutputOnly && has_active {
                    self.present_current_candidate_page(UpdateFlag::FullRefresh);
                }
            }
            ApplyTiming::Deferred => {
                // 挂起：等组合清空（process_protocol_key 收尾 maybe_apply_pending_config）再切换
                *self.pending_config.write().unwrap() = Some(config);
            }
        }
        decision
    }

    /// Apply fields and bump ConfigEpoch plus the matching domain epoch.
    pub(super) fn commit_config(&self, config: CoreConfig, impact: ConfigImpact) {
        self.apply_config_fields(config);
        self.config_epoch.fetch_add(1, Ordering::Relaxed);
        match impact {
            ConfigImpact::CompositionSemantic => {
                self.composition_semantics_epoch
                    .fetch_add(1, Ordering::Relaxed);
            }
            ConfigImpact::InferenceOnly => {
                self.inference_epoch.fetch_add(1, Ordering::Relaxed);
            }
            ConfigImpact::OutputOnly => {
                self.output_epoch.fetch_add(1, Ordering::Relaxed);
            }
            ConfigImpact::NonSemantic => {}
        }
    }

    /// 实际应用配置字段（依赖倒置：present 同步 Merger 配置；decode 重建模糊匹配器）
    pub(super) fn apply_config_fields(&self, config: CoreConfig) {
        // 双拼键位在学习标签里。表码会话也写，因为拼音和五笔共用同一个个性化服务。
        self.input_history
            .set_learning_shuangpin(config.shuangpin_scheme);
        self.segment_habit
            .set_learning_shuangpin(config.shuangpin_scheme);
        // PresentSink still accepts MergerConfig (ABI/config compat). INV-07: Slot 0 unused.
        self.present.set_config(MergerConfig {
            first_slot_override_threshold: config.first_slot_override_threshold,
            max_override_latency_ms: config.max_override_latency_ms,
        });
        // 模糊音配置变更 → 通知解码服务重建音节级匹配器
        self.decode.apply_config(&config);
        if self.is_table() {
            {
                let mut profile = *self.table_profile.read().unwrap();
                profile.auto_commit_unique = config.wubi.auto_commit_unique;
                profile.top_commit_on_overflow = config.wubi.top_commit_on_overflow;
                profile.select_keys_enabled = config.wubi.select_keys_enabled;
                profile.z_behavior = config.wubi.z_behavior;
                *self.table_profile.write().unwrap() = profile;
            }
            self.input
                .set_scheme(crate::protocol::mode::InputScheme::Table(
                    config.wubi.variant,
                ));
            let space = config.wubi.variant.code_space();
            if *self.userdict_space.read().unwrap() != Some(space) {
                if let Some(root) = self.userdict_root.read().unwrap().clone() {
                    self.bind_user_dict(&root, space);
                }
            }
            // No shuangpin state for table sessions.
        } else {
            self.input.set_scheme(config.input_scheme);
            self.input.set_shuangpin_scheme(config.shuangpin_scheme);
        }
        self.apply_page_size(config.page_size);
        *self.config.write().unwrap() = config;
        self.reconcile_suggestion_roles_after_config();
    }

    /// 写入每页条数。三行面板冻结后强制 [`DEFAULT_PAGE_SIZE`]（5）。
    pub(super) fn apply_page_size(&self, _page_size: usize) {
        let page_size = crate::protocol::config::DEFAULT_PAGE_SIZE;
        let current = self.store.get();
        if current.page_size() == page_size {
            return;
        }
        let mut next = (*current).clone();
        next.candidate.set_page_size(page_size);
        let pages = next.total_pages();
        next.candidate.set_current_page(if pages == 0 {
            0
        } else {
            next.current_page().min(pages - 1)
        });
        self.store.set(Arc::new(next));
    }

    /// Apply `[ui].init_chinese` when idle. Does not rewrite a live composition.
    ///
    /// Shared: writes the preference into the shared slot.
    /// Per-app / per-context: revises the baseline and non-explicit records only;
    /// apps the user has toggled keep their mode.
    pub fn apply_init_input_mode(&self) {
        if has_active_composition(&self.store.get()) {
            return;
        }
        let init_chinese = self.config.read().unwrap().init_chinese;
        let want = if init_chinese {
            InputMode::Native
        } else {
            InputMode::Direct
        };
        let next = self
            .mode_memory
            .lock()
            .unwrap()
            .adopt_startup_preference(want);
        self.apply_mode_if_different(next);
    }

    /// Replace the mode map. Production binds one map for every engine in the process.
    pub fn bind_mode_memory(
        &mut self,
        memory: Arc<Mutex<crate::runtime::mode_memory::ModeMemory>>,
    ) {
        self.mode_memory = memory;
    }

    pub fn mode_scope_is_shared(&self) -> bool {
        self.mode_memory.lock().unwrap().scope() == crate::runtime::mode_memory::ModeScope::Shared
    }

    /// Axis C paint: Caps lamp Known(true) only. Unknown / Known(false) → false
    /// so the badge fail-closes (never shows 「A」 without a known lamp).
    pub fn caps_lamp_known_on(&self) -> bool {
        self.context_snapshot()
            .and_then(|s| s.keyboard.lock_keys.caps_lock)
            == Some(true)
    }

    /// 组合清空后应用挂起的配置（Deferred 裁决收尾，§4.4「等 Commit / Clear 后切换」）
    pub(super) fn maybe_apply_pending_config(&self) {
        let pending = self.pending_config.read().unwrap().clone();
        if let Some(cfg) = pending {
            if !has_active_composition(&self.store.get()) {
                *self.pending_config.write().unwrap() = None;
                let old = self.config.read().unwrap().clone();
                let impact = classify_engine_config_delta(&old, &cfg);
                self.commit_config(cfg, impact);
                info!("Deferred config applied after composition cleared");
            }
        }
    }

    /// Context Mirror 异步更新（§4.6 纪律 2/6）—— 平台事件 / 后台刷新 / 宿主通知
    ///
    /// - 只经异步通道更新；更新 MUST NOT 隐式改变 CoreState（观察态非交互态，纪律 6）——
    ///   本方法只写镜像，不触发 re-decode、不碰 store。
    /// - G5 焦点校验由消费方（`ContextSnapshot::is_accept_for_focus`）在推理时执行。
    pub fn update_context(&self, snapshot: ContextSnapshot) {
        self.context_mirror.lock().unwrap().update(snapshot);
    }

    /// Critical Path 只读 last known 镜像（§4.6 纪律 1）—— 克隆快照，非阻塞、不持锁
    pub fn context_snapshot(&self) -> Option<ContextSnapshot> {
        self.context_mirror.lock().unwrap().last_known().cloned()
    }

    /// 当前上下文新鲜度（无镜像 = Unknown）
    pub fn context_freshness(&self) -> ContextFreshness {
        self.context_snapshot()
            .map(|s| s.freshness)
            .unwrap_or(ContextFreshness::Unknown)
    }

    /// §4.6 纪律 5：安全相关 context 须 fail-closed（password + Stale/Unknown → 保守：
    /// 禁 cloud / 禁 memory / 禁个性化）。无镜像 → 不额外限制（由平台 password_mode 兜底，
    /// 保持既有行为——ContextMirror 为增强，缺席不破坏正常 AI）。
    pub fn context_requires_fail_closed(&self) -> bool {
        self.context_snapshot()
            .map(|s| s.requires_fail_closed())
            .unwrap_or(false)
    }

    /// 读取当前引擎配置
    pub fn config(&self) -> CoreConfig {
        self.config.read().unwrap().clone()
    }

    /// 用户配置代次（ConfigEpoch 侧计数，§4.4：每次配置应用递增）
    pub fn config_epoch(&self) -> u64 {
        self.config_epoch.load(Ordering::Relaxed)
    }

    /// Output 域代次（ConfigSnapshot.output_epoch 的写入方，§4.4 OutputOnly）
    pub fn output_epoch(&self) -> u64 {
        self.output_epoch.load(Ordering::Relaxed)
    }

    /// Composition-semantic domain epoch.
    pub fn composition_semantics_epoch(&self) -> u64 {
        self.composition_semantics_epoch.load(Ordering::Relaxed)
    }

    /// Inference-domain epoch.
    pub fn inference_epoch(&self) -> u64 {
        self.inference_epoch.load(Ordering::Relaxed)
    }

    /// A4 G5：FocusIn —— 分配新的 FocusGeneration（单调递增，首个为 1）
    ///
    /// Runtime 组装 `ContextEvent::FocusIn`。跨 Focus 的旧 context 观察由
    /// `context_snapshot_accepting_focus` 按 G5 拒绝。
    pub fn focus_in(&self) -> FocusGeneration {
        let gen = FocusGeneration(self.current_focus.load(Ordering::Relaxed) + 1);
        let _ = self.on_core_event(CoreEvent::Context(ContextEvent::FocusIn {
            focus_generation: gen,
        }));
        self.sync_mode_on_focus(true);
        gen
    }

    /// A4 G5：当前 FocusGeneration（G5 裁决输入）
    pub fn current_focus_generation(&self) -> FocusGeneration {
        FocusGeneration(self.current_focus.load(Ordering::Relaxed))
    }

    /// Runtime-issued composition semantic generation. Not `state.epoch`.
    pub fn composition_generation(&self) -> CompositionGeneration {
        CompositionGeneration(self.composition_generation.load(Ordering::Relaxed))
    }

    /// Last accepted Wrapper-issued ContextGeneration. Not FocusGeneration.
    pub fn context_generation(&self) -> ContextGeneration {
        ContextGeneration(self.accepted_context_generation.load(Ordering::Relaxed))
    }

    /// Wrapper ingress: 0 skips (not a hard boundary); regression is rejected.
    pub fn accept_context_generation(&self, generation: u64) -> bool {
        if generation == 0 {
            return true;
        }
        let current = self.accepted_context_generation.load(Ordering::Relaxed);
        if generation < current {
            return false;
        }
        self.accepted_context_generation
            .store(generation, Ordering::Relaxed);
        true
    }

    pub fn temporal_snapshot(&self) -> TemporalSnapshot {
        let state = self.store.get();
        crate::runtime::generation::temporal_snapshot(
            &state,
            self.composition_generation(),
            self.context_generation(),
            self.context_mirror
                .lock()
                .unwrap()
                .last_epoch()
                .unwrap_or(ContextEpoch(0)),
            self.current_focus_generation(),
            IntentToken(self.intent_token.load(Ordering::Relaxed)),
            Serial(self.next_serial.load(Ordering::Relaxed)),
            self.frame_ids.peek(),
        )
    }

    pub(super) fn commit_temporal(&self, ft: &crate::runtime::transaction::FactTransitionResult) {
        self.intent_token
            .store(ft.intent_token.as_u64(), Ordering::Relaxed);
        if ft.host_serial_count > 0 {
            self.next_serial
                .fetch_add(ft.host_serial_count as u64, Ordering::Relaxed);
        }
        if let Some(id) = ft.frame_id {
            self.frame_ids.reserve(id);
        }
        let secret = self.effective_policy().is_secret() || ft.state.password_mode;
        let mut serial = ft.serial;
        let mut queued_h = false;
        let block_h = self.reconciliation_barrier();
        for cmd in &ft.effects {
            let Some(mutation) = crate::runtime::compensation::HostMutation::from_command(cmd)
            else {
                continue;
            };
            let Some(s) = serial else {
                continue;
            };
            serial = Some(s.next());
            if block_h {
                continue;
            }
            if mutation.requires_optional_host_capability() {
                continue;
            }
            queued_h = true;
            self.pending_host_ops.lock().unwrap().push(
                crate::runtime::compensation::PendingHostOp {
                    serial: s.as_u64(),
                    mutation,
                },
            );
            self.note_host_operation(crate::runtime::compensation::HostOperationRecord {
                serial: s.as_u64(),
                captured_epoch: ft.state.epoch,
                kind: crate::runtime::compensation::HostOpKind::Idempotent,
                retry_attempt: 0,
                secret,
                mutation: Some(mutation),
                issued_at_ms: None,
            });
        }
        if !queued_h && ft.effects.iter().any(|c| matches!(c, Command::Commit(_))) {
            self.note_host_operation(crate::runtime::compensation::HostOperationRecord {
                serial: 0,
                captured_epoch: ft.state.epoch,
                kind: crate::runtime::compensation::HostOpKind::Commit,
                retry_attempt: 0,
                secret,
                mutation: None,
                issued_at_ms: None,
            });
        }
    }

    /// A4 G5：当前 Focus 下可接受的 context 快照（跨 Focus 旧观察 → None）
    pub fn context_snapshot_accepting_focus(&self) -> Option<ContextSnapshot> {
        let snap = self.context_snapshot()?;
        if snap.is_accept_for_focus(self.current_focus_generation()) {
            Some(snap)
        } else {
            None
        }
    }

    /// ★ D4（2026-08-19）：物化协议 `RuntimeSnapshot`（§4.2 组合观察点：
    ///   Capabilities + Config + Model + LatencyBudget + ResourceBudget）。
    ///   PolicyEvaluator 输入面由「散装参数」收敛为协议快照对象。
    pub fn runtime_snapshot(&self) -> RuntimeSnapshot {
        let cfg = self.config.read().unwrap().clone();
        RuntimeSnapshot {
            capabilities: CapabilitiesSnapshot {
                has_neural: !matches!(cfg.neural_rerank.mode, NeuralMode::Disabled),
                has_cloud: cfg.llm.enabled,
                observation_model: ObservationModelKind::HardwareKeyboard,
            },
            config: ConfigSnapshot {
                epoch: ConfigEpoch(self.config_epoch()),
                composition_semantics_epoch: CompositionConfigEpoch(
                    self.composition_semantics_epoch(),
                ),
                inference_epoch: self.inference_epoch(),
                output_epoch: self.output_epoch(),
            },
            model: ModelSnapshot {
                model_epoch: ModelEpoch(0), // Lifecycle 激活铺路（当前运行时代次恒 0）
                ngram_version: String::new(),
                neural_version: None,
            },
            latency_budget: LatencyBudget {
                // 按键→候选刷新交互预算（帧级）；Enhancement 异步另计。
                critical_us: 16_000,
                enhancement_us: 50_000,
            },
            resource_budget: ResourceBudget {
                max_async_tasks: 2,
                allow_gpu: true,
                allow_network: cfg.privacy.allow_cloud,
            },
        }
    }

    /// PolicyEvaluator → EffectivePolicySnapshot for this transition.
    pub fn effective_policy(&self) -> EffectivePolicySnapshot {
        let cfg = self.config.read().unwrap().clone();
        let mut policy = self.policy.evaluate(
            &self.hardware_snapshot(),
            &self.runtime_snapshot(),
            self.context_snapshot().as_ref(),
            cfg.fallback.battery_threshold,
            cfg.privacy.allow_cloud,
        );
        policy.learning_allowed &= cfg.user_learning_enabled;
        policy
    }

    /// Bind §31B CompositionEditingCaps from platform CapabilitySnapshot bridge.
    pub fn set_composition_editing_caps(&self, caps: CompositionEditingCaps) {
        *self.composition_editing_caps.lock().unwrap() = caps;
    }

    /// Current composition-plane editing caps (CursorMove / RangeReplace gate).
    pub fn composition_editing_caps(&self) -> CompositionEditingCaps {
        *self.composition_editing_caps.lock().unwrap()
    }

    /// 语义事件入暂存（G4：非阻塞，满 → Overflow + ResyncRequired，绝不阻塞 OS 线程）
    ///
    /// Platform 挂起派发期间（Focus 切换等）把按键先译为语义事件再缓冲；75% 水位 /
    /// Drain 边界由平台或本机消费。无锁 SPSC 环形（event_stash.rs）。
    pub fn stash_semantic_event(&self, ev: SemanticInputEvent) -> PushOutcome {
        self.event_stash.push(CoreEvent::Input(ev))
    }

    /// Drain 暂存（G4/G12）：取走缓冲的语义事件；`resync_required` 时由 Core 发起
    /// 确定性 resync（对齐语义事件流）。
    pub fn stash_drain(&self) -> (Vec<SemanticInputEvent>, bool) {
        // ★ Phase 1：Drain 即退出 Focus Stash 窗口（Drain 完成后按键恢复直接派发）。
        self.set_stashing(false);
        let (evs, resync) = self.event_stash.drain();
        let semantic: Vec<SemanticInputEvent> = evs
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::Input(i) => Some(i),
                _ => None,
            })
            .collect();
        (semantic, resync)
    }

    /// 是否达 75% 水位（平台侧发起优先 Drain）
    pub fn stash_is_high_watermark(&self) -> bool {
        self.event_stash.is_high_watermark()
    }

    /// 当前暂存长度
    pub fn stash_len(&self) -> usize {
        self.event_stash.len()
    }

    /// G12：stash_overflow_rate P99 遥测指标（overflow / total_pushed）
    pub fn stash_overflow_rate(&self) -> f64 {
        self.event_stash.overflow_rate()
    }

    /// ★ Phase 1（Wrapper State Authority）：进入/退出 Focus Stash 窗口（G4/G12）。
    ///   Core 唯一权威——替代原 Python `AuritypeRuntime._stashing`。
    pub fn set_stashing(&self, on: bool) {
        self.stashing.store(on, Ordering::Release);
    }

    /// ★ Phase 1：是否处于 Focus Stash 窗口
    pub fn is_stashing(&self) -> bool {
        self.stashing.load(Ordering::Acquire)
    }

    /// ★ Phase 1：FocusOut = 进入 Stash 窗口 + Revoke（D-21）。
    ///   冻结表 `FocusChange → revoke | reset | +1`；FocusOut 不得产生 Commit。
    ///   SEM-SESSINT-01 / INV-22: unfinished H bindings do not survive FocusOut.
    pub fn focus_out(&self) {
        // Restore user mode before ModeMemory.focus_out samples displayed mode.
        self.leave_host_direct_overlay();
        self.sync_mode_on_focus(false);
        self.reset_ephemeral_key_machines();
        let _ = self.on_core_event(CoreEvent::Context(ContextEvent::FocusOut));
        self.discard_host_mutations();
        // 焦点切换不是按键热路径，尽力把异步 dirty 快照落盘。
        self.flush_personalization();
    }

    /// Next focus uses these strings. Empty fields are FR-6 (no guessed name).
    pub fn set_raw_app_identity(&self, raw: auri_protocol::RawAppIdentity) {
        *self.raw_app_identity.lock().unwrap() = raw;
    }

    pub fn set_raw_app_identity_parts(
        &self,
        app_id: Option<String>,
        process_name: Option<String>,
        wm_class: Option<String>,
        appimage: Option<String>,
    ) {
        self.set_raw_app_identity(auri_protocol::RawAppIdentity {
            app_id,
            process_name,
            wm_class,
            appimage,
        });
    }

    /// Fcitx `No` context id. `None` remembers per application.
    pub fn set_mode_context_id(&self, id: Option<String>) {
        *self.mode_context_id.lock().unwrap() = id;
    }

    /// Drop-in tables changed. Does not clear Chinese/English records.
    pub fn replace_app_identity(&self, snapshot: auri_protocol::AppIdentitySnapshot) {
        *self.app_identity.write().unwrap() = snapshot;
    }

    /// Framework share policy. `0` shared, `1` per application, `2` per context.
    pub fn set_mode_scope_code(&self, code: u32) -> bool {
        let scope = match code {
            0 => crate::runtime::mode_memory::ModeScope::Shared,
            1 => crate::runtime::mode_memory::ModeScope::PerApp,
            2 => crate::runtime::mode_memory::ModeScope::PerContext,
            _ => return false,
        };
        self.set_mode_scope(scope);
        true
    }

    pub fn set_mode_scope(&self, scope: crate::runtime::mode_memory::ModeScope) -> InputMode {
        let target = self.mode_sample_target();
        let mode = self.mode_memory.lock().unwrap().set_scope(scope, &target);
        self.apply_mode_if_different(mode);
        mode
    }

    pub fn destroy_mode_context(&self, app: &str, context: &str) {
        self.mode_memory
            .lock()
            .unwrap()
            .destroy_context(now_ms(), app, context);
    }

    pub(super) fn remember_displayed_mode(&self) {
        // Host temporary Direct must not persist into ModeMemory / user config.
        if self.host_direct_overlay_active() {
            return;
        }
        let mode = self.store.get().mode;
        self.mode_memory.lock().unwrap().set_mode(mode);
    }

    /// Whether CONTENT_TYPE Capability allows trusting host field-type hints.
    pub fn host_field_type_usable(&self) -> bool {
        self.host_field_type_usable.load(Ordering::Relaxed)
    }

    /// Bind CONTENT_TYPE Feature availability from platform CapabilitySnapshot.
    /// Unsupported/Unknown clears any active host Direct overlay.
    pub fn set_host_field_type_usable(&self, usable: bool) {
        self.host_field_type_usable.store(usable, Ordering::Relaxed);
        if !usable {
            self.leave_host_direct_overlay();
        }
    }

    /// Host URL/Email temporary Direct overlay is active.
    pub fn host_direct_overlay_active(&self) -> bool {
        self.host_direct_overlay.lock().unwrap().is_some()
    }

    /// Enter temporary Direct for URL/Email when CONTENT_TYPE is usable.
    /// Does not write ModeMemory. Re-entry keeps the original stash.
    pub(super) fn enter_host_direct_overlay(&self) {
        if !self.host_field_type_usable() || self.mode_switch_blocked() {
            return;
        }
        {
            let mut guard = self.host_direct_overlay.lock().unwrap();
            if guard.is_none() {
                *guard = Some(self.store.get().mode);
            }
        }
        self.apply_mode_if_different(InputMode::Direct);
    }

    /// Restore stashed user InputMode and clear the host Direct overlay.
    ///
    /// Bypasses `mode_switch_blocked`: Secret observe may already suppress
    /// engagement before FactTransition sets `password_mode`, but the stash
    /// must still be restored (must not leave painted Direct under Secret).
    pub(super) fn leave_host_direct_overlay(&self) {
        let stashed = self.host_direct_overlay.lock().unwrap().take();
        if let Some(mode) = stashed {
            let old = self.store.get();
            if old.is_direct() != mode.is_direct() {
                self.publish_mode_switch(reduce_toggle_mode(&old));
            }
        }
    }

    pub(super) fn mode_target(&self) -> crate::runtime::mode_memory::FocusTarget {
        let raw = self.raw_app_identity.lock().unwrap().clone();
        let identity = self.app_identity.read().unwrap().resolve(&raw);
        let context_id = self.mode_context_id.lock().unwrap().clone();
        let secret = self.store.get().password_mode || self.effective_policy().is_secret();
        crate::runtime::mode_memory::FocusTarget {
            identity,
            context_id,
            secret,
        }
    }

    pub(super) fn mode_sample_target(&self) -> crate::runtime::mode_memory::FocusTarget {
        if self.mode_focus_held.load(Ordering::Relaxed) {
            self.mode_target()
        } else {
            crate::runtime::mode_memory::FocusTarget {
                identity: auri_protocol::ResolvedIdentity::Unavailable,
                context_id: None,
                secret: false,
            }
        }
    }

    pub(super) fn sync_mode_on_focus(&self, entering: bool) {
        let target = self.mode_target();
        if entering {
            let effect = self
                .mode_memory
                .lock()
                .unwrap()
                .focus_in(now_ms(), target.clone());
            self.mode_focus_held.store(true, Ordering::Relaxed);
            if effect.log_unavailable {
                info!("app identity unavailable; one shared input mode for this episode");
            }
            if !target.secret {
                self.apply_mode_if_different(effect.mode);
            }
        } else {
            self.mode_memory.lock().unwrap().focus_out(target);
            self.mode_focus_held.store(false, Ordering::Relaxed);
        }
    }

    /// Focus and policy apply a mode the memory already stored.
    /// Same mode does not touch composition.
    pub(super) fn apply_mode_if_different(&self, mode: InputMode) {
        let old = self.store.get();
        if old.is_direct() == mode.is_direct() {
            return;
        }
        if self.mode_switch_blocked() || !self.effective_policy().input_mode_toggle_allowed {
            return;
        }
        self.publish_mode_switch(reduce_toggle_mode(&old));
    }

    /// ★ Phase 1：按键的 Stash 窗口处置——stashing 期间可语义化无修饰键入暂存，
    ///   修饰组合/释放键/不可语义化键透传。返回 Some(disposition) 表示按键已在
    ///   窗口内处理（调用方不得再走正常归约）；None 表示不在窗口内。
    pub fn key_stash_window(&self, k: &ProtocolKey) -> Option<EventDisposition> {
        if !self.is_stashing() {
            return None;
        }
        if k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.shift
            || k.modifiers.super_key
        {
            return Some(EventDisposition::PassThrough);
        }
        const XK_BACKSPACE: u32 = 0xFF08;
        if k.keyval == XK_BACKSPACE {
            let _ = self.stash_semantic_event(SemanticInputEvent::DeleteBackward { count: 1 });
            return Some(EventDisposition::Stash);
        }
        if k.key_char.is_ascii_alphanumeric() {
            let _ = self.stash_semantic_event(SemanticInputEvent::InsertText {
                text: k.key_char.to_string(),
            });
            return Some(EventDisposition::Stash);
        }
        Some(EventDisposition::PassThrough)
    }

    /// ★ Phase 1：语义事件的 Stash 窗口处置——stashing 期间 InsertText/DeleteBackward
    ///   入暂存（与按键路径等价的 Backspace 语义），其余语义（DeleteForward/MoveCaret/
    ///   SelectRange/CommitClause）透传（保持既有行为等价）。
    pub fn semantic_stash_window(&self, ev: &SemanticInputEvent) -> Option<EventDisposition> {
        if !self.is_stashing() {
            return None;
        }
        match ev {
            SemanticInputEvent::InsertText { .. } | SemanticInputEvent::DeleteBackward { .. } => {
                let _ = self.stash_semantic_event(ev.clone());
                Some(EventDisposition::Stash)
            }
            _ => Some(EventDisposition::PassThrough),
        }
    }

    /// 注入硬件传感器（Thermal/Battery；None = 无传感器）
    pub fn set_hardware_sensor(&self, sensor: Option<std::sync::Arc<dyn HardwareSensor>>) {
        self.capability.set_hardware_sensor(sensor);
    }

    /// 硬件观察快照（Hard Gate 判定输入；无传感器 → unknown）
    pub fn hardware_snapshot(&self) -> HardwareGateSnapshot {
        self.capability.hardware_snapshot().unwrap_or_default()
    }

    /// N6 Hard Gate：确证 Critical 热 / 低电量 → 禁云端+神经（仅本地同步；E4-D 派发消费）
    pub fn hard_gate_ok(&self) -> bool {
        let threshold = self
            .config
            .read()
            .map(|c| c.fallback.battery_threshold)
            .unwrap_or(0.15);
        self.hardware_snapshot().hard_gate_ok(threshold)
    }

    /// 最近一次三级派发裁决（测试观察；None = 尚未裁决）
    pub fn dispatch_last_gate(&self) -> Option<crate::protocol::dispatch::NeuralDispatchGate> {
        self.dispatch.lock().unwrap().last_gate
    }

    /// 当前滞回状态（测试观察）
    pub fn dispatch_state(&self) -> crate::protocol::dispatch::ControlState {
        self.dispatch.lock().unwrap().state()
    }

    /// 派发结果反馈（G20.1 滞回输入：采纳 → 窗口统计 + 状态推进）
    pub fn dispatch_record_outcome(&self, accepted: bool) {
        self.dispatch.lock().unwrap().record_outcome(accepted);
    }

    /// 测试/降级：强制滞回状态（Gate 测试用；生产不调用）
    pub fn dispatch_force_state(&self, state: crate::protocol::dispatch::ControlState) {
        let mut dc = self.dispatch.lock().unwrap();
        dc.control.state = state;
        dc.control.time_in_state = std::time::Duration::ZERO;
    }

    /// E4-C N8：距上一击键的停顿（ms；无历史 → u64::MAX 视为长停顿）。
    /// 异步结果落地等「键后」路径用；同键 arm 请用 [`Self::inter_key_gap_ms`]。
    pub fn last_key_gap_ms(&self, now_ms: u64) -> u64 {
        let last = *self.last_key_ms.lock().unwrap();
        if last == 0 {
            return u64::MAX;
        }
        now_ms.saturating_sub(last)
    }

    /// 本键相对上一键的间隙（在 `process_protocol_key` 覆盖时间戳前捕获）。
    pub fn inter_key_gap_ms(&self) -> u64 {
        self.inter_key_gap_ms.load(Ordering::Relaxed)
    }

    /// INV-10: 32 in-flight bindings → stop new H and enter Reconciliation.
    pub fn on_protocol_binding_limit(&self) {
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

    pub(super) fn note_q_reobserve(&self) {
        self.q_reobserve.store(true, Ordering::Release);
    }

    /// After Base Frame: whether Reconciliation needs Q host queries.
    pub fn take_q_reobserve(&self) -> bool {
        self.q_reobserve.swap(false, Ordering::AcqRel)
    }

    /// Secret forbids surrounding-text acquisition (INV-21).
    pub fn q_reobserve_allows_surrounding(&self) -> bool {
        !self.effective_policy().is_secret() && !self.store.get().password_mode
    }

    /// After Q: keep Composition iff present focus, field, and generation match.
    pub fn conclude_reobserve(&self, sample: crate::runtime::reconciliation::HostFactSample) {
        if !self.reconciliation_barrier() {
            return;
        }
        match crate::runtime::reconciliation::adjudicate_reobserve(sample) {
            crate::runtime::reconciliation::ReobserveVerdict::Consistent => {
                let step = self
                    .reconciliation
                    .lock()
                    .unwrap()
                    .on_event(&ReconciliationEvent::Resynchronized, now_ms());
                if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
                    self.apply_fail_closed_reset();
                }
            }
            crate::runtime::reconciliation::ReobserveVerdict::FieldMismatch => {
                self.reconciliation.lock().unwrap().enter_fail_closed();
                self.apply_fail_closed_reset();
            }
            crate::runtime::reconciliation::ReobserveVerdict::Inconclusive => {}
        }
    }

    pub(super) fn tick_reconciliation(&self, now_ms: u64) {
        self.tick_host_op_timeout(now_ms);
        let step = self.reconciliation.lock().unwrap().tick(now_ms);
        if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
            self.apply_fail_closed_reset();
        }
    }

    /// Submitted H with no terminal evidence → Unknown / Reconciliation (INV-21).
    pub(super) fn tick_host_op_timeout(&self, now_ms: u64) {
        let expired = {
            let rec = self.host_op_record.lock().unwrap();
            rec.as_ref()
                .is_some_and(|r| crate::runtime::compensation::host_op_timed_out(r, now_ms))
        };
        if !expired || self.reconciliation_barrier() {
            return;
        }
        let step = self
            .reconciliation
            .lock()
            .unwrap()
            .on_event(&ReconciliationEvent::HostReobserveRequested, now_ms);
        self.note_q_reobserve();
        self.cancel_in_flight_ai(self.store.epoch());
        if step == crate::runtime::reconciliation::ReconciliationStep::FailClosedReset {
            self.apply_fail_closed_reset();
        }
    }

    pub(super) fn reconciliation_barrier(&self) -> bool {
        self.reconciliation.lock().unwrap().barrier_active()
    }

    /// FailClosedReset: revoke Composition (clear UI, no Commit). Not FocusOut stash.
    pub(super) fn apply_fail_closed_reset(&self) {
        // 失败关闭重置后旧 H 记录不得存活：否则后续 tick_host_op_timeout
        // 对同一记录重复误判超时，重复触发错误处理。
        *self.host_op_record.lock().unwrap() = None;
        self.pending_host_ops.lock().unwrap().clear();
        self.q_reobserve.store(false, Ordering::Release);
        self.invalidate_enhancement();
        self.invalidate_continuation_request();
        let old_state = self.store.get();
        let output = reduce_focus_out(&old_state);
        debug_assert!(
            !output
                .commands
                .iter()
                .any(|c| matches!(c, Command::Commit(_))),
            "FailClosedReset must not commit"
        );
        self.sync_composition_generation(&old_state, &output.state);
        self.store.set(Arc::new(output.state));
        let current = self.store.get();
        // 撤销纪律：失败关闭重置视为组合中断 → 断链（idle 时无 ClearUI 亦须断）。
        for cmd in &output.commands {
            if let Command::ClearUI = cmd {
                self.present.clear(current.epoch);
                self.slab_advance_generation();
                self.present
                    .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            }
        }
        self.cancel_in_flight_ai(current.epoch);
        self.maybe_apply_pending_config();
    }

    /// INV-21: Unknown host evidence opened a Reconciliation barrier.
    pub fn reconciliation_required(&self) -> bool {
        self.reconciliation_barrier()
    }

    pub fn reconciliation_state(&self) -> crate::runtime::reconciliation::ReconciliationState {
        self.reconciliation.lock().unwrap().state()
    }

    /// Test/timer hook: drive the 200 ms hard bound without sleeping.
    pub fn tick_reconciliation_at(&self, now_ms: u64) {
        self.tick_reconciliation(now_ms);
    }
}
