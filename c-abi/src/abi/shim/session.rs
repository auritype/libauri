//! Session —— 一个 ABI 会话绑定一台 `Scheduler` + 一个帧聚合器。
//!
//! 旧核心是单会话设计（单例 Scheduler + StateStore）；v2 ABI 是多会话。最省事
//! 且语义清晰的做法：**每 sid 一套独立的 Scheduler**（每会话独立状态推进者），
//! 与 `auri_create_session` 一一对应。云端增强任务（`CloudJob`）经 Scheduler 通道投递
//! 到**进程级**共享 dispatcher（`ondevice_worker` → `cloud_mux`；本地 4M 仅同步路径），
//! 结果回 Session Actor mailbox（INV-08/09）。Session 在 `session_registry` 登记，
//! Drop 时注销并发 `CancelSession`。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use core::ffi::c_void;

use auri_capabilities::platform::CapabilitySnapshot;
use auri_config::{AppIdentityPaths, AppIdentityTables, ConfigContext};

use auri_decoder::TableDecodeService;
use kernel::protocol::epoch::{EventId, EventIdWindow, SessionId};
use kernel::protocol::event::{CommandEvent, CoreEvent};
use kernel::protocol::stage::{DecodeService, PhoneticOps};
use kernel::protocol::table::WUBI_PROFILE;
use kernel::runtime::scheduler::{CompositionPipeline, PENDING_FRAME_READY_LIMIT};
use kernel::runtime::Scheduler;
use kernel::state::StateStore;

use crate::abi::{
    auri_bool_t, auri_disposition_t, auri_host_callbacks_t, auri_mode_t, auri_output_t,
    auri_rect_t, auri_serial_t, AURI_CAUSE_IM, AURI_DISPO_CONSUMED, AURI_DISPO_PASSED_THROUGH,
    AURI_EXEC_COMPLETE, AURI_LOCK_OBS_CAPS, AURI_MODE_DIRECT, AURI_MODE_FULL_WIDTH,
    AURI_MODE_NATIVE, AURI_MODE_TRADITIONAL, AURI_SUCCESS,
};

use super::arena::FrameArena;
use super::frame::{FrameAccumulator, FrameState};
use super::host::{HostCommand, HostDispatchResult};
use super::services;

struct PendingReady {
    frame_id: u64,
    state: FrameState,
}

/// SEM-AVAIL-01: unavailable → available cycles that may resume H.
/// Same termination spirit as compensation `retry_attempt ≤ 1`. Not FailClosed.
pub const AVAIL_RECONNECT_LIMIT: u8 = 1;

pub use crate::adapters::callbacks::HostState;

pub struct Session {
    pub scheduler: Scheduler,
    pub accumulator: Arc<FrameAccumulator>,
    /// Configuration Plane last-known (profile overlay). Not CoreState.
    config_ctx: ConfigContext,
    /// Alias and system-surface tables. Replacing them does not clear mode records.
    app_identity: AppIdentityTables,
    /// Runtime-issued hard Focus generation (internal unless projected by a future field).
    pub focus_generation: u64,
    /// Last accepted Wrapper-issued ContextGeneration (mirrored from Scheduler).
    pub context_generation: u64,
    /// Last accepted Wrapper-issued platform object generation (E-mirror; no Q).
    pub platform_object_generation: u64,
    pub frontend_instance_id: u64,
    pub seat_or_display_id: u64,
    event_ids: EventIdWindow,
    monotonic_seq: u32,
    pub host: HostState,
    pub host_cmd: HostCommand,
    pub platform_caps: Option<CapabilitySnapshot>,
    frame_arena: Option<Box<FrameArena>>,
    ready_arenas: [Option<Box<FrameArena>>; 2],
    ready_slot: usize,
    ready_queue: VecDeque<PendingReady>,
    /// Process-unique id registered in `session_registry` (shared workers drop jobs of
    /// dead sessions; `Drop` unregisters and cancels cloud work).
    enhancement_session: SessionId,
    /// SEM-ECHO-01 Runtime token: a host-visible mutation may echo into E.
    /// One-shot; consumed on the next surrounding/selection observation.
    echo_pending: bool,
    /// Completed unavailable→available transitions since last FocusIn/reset.
    reconnect_count: u8,
    /// Reconnect budget exhausted: refuse H even if `available == true`.
    reconnect_exhausted: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // 尽力在 Session/进程退出前同步 Habit/History dirty 快照。
        self.scheduler.flush_personalization();
        // Cloud plane: cancel whatever this session still has in flight, then make
        // queued jobs for it undeliverable.
        super::session_registry::unregister(self.enhancement_session);
        super::cloud_mux::cancel_session(self.enhancement_session);
    }
}

impl Session {
    /// RFC R1：把「宿主可见 preedit + FrameReady」发布给 Scheduler；未知即不支持。
    pub fn refresh_continuation_host_profile(&self) {
        let visible = self.host.caps[crate::abi::AURI_CAP_PREEDIT as usize]
            == crate::abi::AURI_CAP_FULL as i32;
        self.scheduler
            .set_continuation_host_profile(visible, self.host_cmd.has_frame_ready());
    }

    /// Publish platform CapabilitySnapshot and bind §31B editing caps on Scheduler.
    pub fn publish_platform_caps(&mut self, snap: CapabilitySnapshot) {
        self.scheduler
            .set_composition_editing_caps(snap.composition_editing_caps());
        self.scheduler
            .set_host_field_type_usable(snap.host_field_type_usable());
        // WI-P2-1d：HOST 呈现面由 Capability 门控，不再在 Frame 写入口硬编码 true。
        self.accumulator
            .set_host_preedit_writable(snap.host_preedit_writable());
        self.platform_caps = Some(snap);
    }

    pub fn new(callbacks: *const auri_host_callbacks_t, ctx: *mut c_void) -> Self {
        Self::with_identity(callbacks, ctx, 1, 0, crate::abi::AURI_INPUT_METHOD_PINYIN)
    }

    pub fn with_identity(
        callbacks: *const auri_host_callbacks_t,
        ctx: *mut c_void,
        frontend_instance_id: u64,
        seat_or_display_id: u64,
        input_method: u32,
    ) -> Self {
        Self::assemble(
            callbacks,
            ctx,
            frontend_instance_id,
            seat_or_display_id,
            ConfigContext::open(),
            input_method,
        )
    }

    fn assemble(
        callbacks: *const auri_host_callbacks_t,
        ctx: *mut c_void,
        frontend_instance_id: u64,
        seat_or_display_id: u64,
        config_ctx: ConfigContext,
        input_method: u32,
    ) -> Self {
        let accumulator = Arc::new(FrameAccumulator::new());
        let store = Arc::new(StateStore::new());
        let enhancement_session = super::session_registry::register();
        let ai_tx = super::ondevice_worker::shared_sender();

        let emoji_catalog = crate::composition::bootstrap::shared_emoji_catalog(&config_ctx);
        let is_table = input_method == crate::abi::AURI_INPUT_METHOD_WUBI;
        let (decode_service, pipeline): (Arc<dyn DecodeService>, CompositionPipeline) = if is_table
        {
            let table = config_ctx.core_config().wubi.variant;
            let root = match crate::composition::bootstrap::resolve_lexicon_root_for(
                &config_ctx,
                table.code_space(),
            ) {
                crate::composition::bootstrap::LexiconResolution::Found(root) => root,
                _ => PathBuf::new(),
            };
            let service = Arc::new(TableDecodeService::new(root.clone(), table));
            if !root.as_os_str().is_empty() {
                if let Err(e) = service.load_lexicons(&root.to_string_lossy()) {
                    eprintln!("[auri] 五笔词库加载失败 (root={}): {e}", root.display());
                }
            }
            let decode: Arc<dyn DecodeService> = service;
            (decode, CompositionPipeline::Table(WUBI_PROFILE))
        } else {
            let decode = services::decode();
            load_lexicons_from_config(decode.as_ref(), &config_ctx);
            let decode_service: Arc<dyn DecodeService> = decode.clone();
            let phonetic: Arc<dyn PhoneticOps> = decode;
            (decode_service, CompositionPipeline::Phonetic(phonetic))
        };

        // 真服务适配（替代 Noop 桩）：decoder/input/capabilities。
        // P2：独立 Memory 实现已删除，调度器内部只保留 Noop 协议 seam。
        let mut scheduler = Scheduler::new(
            store,
            decode_service,
            pipeline,
            accumulator.clone(),
            services::input(),
            services::capability_with_catalog(emoji_catalog),
            ai_tx,
        );
        // Each IBus focus builds a new engine. Per-app records live on the process.
        #[cfg(not(test))]
        {
            scheduler.bind_mode_memory(crate::composition::bootstrap::process_mode_memory());
        }
        inject_profile_config(&mut scheduler, &config_ctx);
        scheduler.bind_session_id(enhancement_session);
        scheduler.apply_init_input_mode();
        let app_identity = AppIdentityTables::open(AppIdentityPaths::discover());
        scheduler.replace_app_identity(app_identity.snapshot().clone());

        Self {
            scheduler,
            accumulator,
            config_ctx,
            app_identity,
            focus_generation: 0,
            context_generation: 0,
            platform_object_generation: 0,
            frontend_instance_id,
            seat_or_display_id,
            event_ids: EventIdWindow::new(),
            monotonic_seq: 0,
            host: HostState::default(),
            host_cmd: HostCommand::new(callbacks, ctx),
            platform_caps: None,
            frame_arena: None,
            ready_arenas: [None, None],
            ready_slot: 0,
            ready_queue: VecDeque::new(),
            enhancement_session,
            echo_pending: false,
            reconnect_count: 0,
            reconnect_exhausted: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_config_context(
        callbacks: *const auri_host_callbacks_t,
        ctx: *mut c_void,
        config_ctx: ConfigContext,
    ) -> Self {
        Self::assemble(
            callbacks,
            ctx,
            1,
            0,
            config_ctx,
            crate::abi::AURI_INPUT_METHOD_PINYIN,
        )
    }

    /// Re-read profile overlay when the user or system file mtime changed.
    pub fn reload_config_if_changed(&mut self) {
        match self.config_ctx.reload_if_changed() {
            Ok(true) => self.apply_reloaded_config(),
            Ok(false) => {}
            Err(err) => tracing::error!("config reload failed, keeping last-known: {err}"),
        }
    }

    /// Re-read `app-identity.d`. A failed read keeps the previous snapshot.
    pub fn reload_app_identity(&mut self) {
        match self.app_identity.reload() {
            Ok(true) => {
                self.scheduler
                    .replace_app_identity(self.app_identity.snapshot().clone());
            }
            Ok(false) => {}
            Err(err) => {
                tracing::error!("app identity reload failed, keeping last snapshot: {err}")
            }
        }
    }

    /// Re-read profile overlay regardless of mtime (settings UI / tests).
    pub fn reload_config(&mut self) {
        match self.config_ctx.reload() {
            Ok(true) => self.apply_reloaded_config(),
            Ok(false) => {}
            Err(err) => tracing::error!("config reload failed, keeping last-known: {err}"),
        }
    }

    fn apply_reloaded_config(&mut self) {
        let before_init = self.scheduler.config().init_chinese;
        inject_profile_config(&mut self.scheduler, &self.config_ctx);
        let _ = self
            .scheduler
            .on_core_event(CoreEvent::Command(CommandEvent::ReloadConfig));
        if before_init != self.scheduler.config().init_chinese {
            self.scheduler.apply_init_input_mode();
        }
    }

    /// Flip Direct ASCII width (`punct_width`) and persist the user overlay.
    pub fn toggle_punct_width(&mut self) {
        let _ = self
            .scheduler
            .on_core_event(CoreEvent::Command(CommandEvent::TogglePunctWidth));
        let width = self.scheduler.config().output.punct_width;
        if let Err(err) = self.config_ctx.persist_punct_width(width) {
            tracing::error!("persist punct_width failed: {err}");
        }
    }

    /// Flip 简/繁 (`output_script`) and persist the user overlay.
    pub fn toggle_output_script(&mut self) {
        let _ = self
            .scheduler
            .on_core_event(CoreEvent::Command(CommandEvent::ToggleOutputScript));
        let script = self.scheduler.config().output.output_script;
        if let Err(err) = self.config_ctx.persist_output_script(script) {
            tracing::error!("persist output_script failed: {err}");
        }
    }

    /// Flip Native ↔ Direct for the current session.
    ///
    /// 2026-11-01：不再写回 `[ui].init_chinese`。Shift/面板切换只影响当前会话；
    /// 默认模式由配置单独管理，切换输入法/激活时重新采用配置值。
    ///
    /// Panel 中/英 MUST use this command, not a synthetic Shift tap (FocusOut
    /// stash swallows Shift). Caps lamp on still blocks the command (0005/0006:
    /// no ToggleInputMode into Native while \(L=1\)).
    pub fn toggle_input_mode(&mut self) {
        let _ = self
            .scheduler
            .on_core_event(CoreEvent::Command(CommandEvent::ToggleInputMode));
    }

    /// Persist overlay if a physical-key intercept flipped Output policy.
    /// Keyboard path cannot call `toggle_*` (those re-dispatch the Command).
    pub(crate) fn persist_output_policy_if_changed(
        &mut self,
        before_width: kernel::protocol::config::PunctWidth,
        before_script: kernel::protocol::config::OutputScript,
    ) {
        let current = self.scheduler.config().output;
        if current.punct_width != before_width {
            if let Err(err) = self.config_ctx.persist_punct_width(current.punct_width) {
                tracing::error!("persist punct_width failed: {err}");
            }
        }
        if current.output_script != before_script {
            if let Err(err) = self.config_ctx.persist_output_script(current.output_script) {
                tracing::error!("persist output_script failed: {err}");
            }
        }
    }

    /// Accept a session-local EventId scalar against the bounded window.
    /// Zero skips validation (reduced profile). Duplicate, regression, and
    /// jumps larger than `EVENT_ID_DEDUP_WINDOW` are rejected.
    pub fn accept_event_id(&mut self, event_id: u64) -> bool {
        self.event_ids
            .accept(EventId::new(0, self.frontend_instance_id, event_id))
    }

    /// Wrapper-issued ContextGeneration; 0 means "not a hard boundary".
    pub fn accept_context_generation(&mut self, generation: u64) -> bool {
        if generation == 0 {
            return true;
        }
        if generation < self.context_generation {
            return false;
        }
        self.context_generation = generation;
        self.scheduler.accept_context_generation(generation);
        true
    }

    /// Wrapper-issued platform object generation; 0 skips. Regression is stale.
    pub fn accept_platform_object_generation(&mut self, generation: u64) -> bool {
        if generation == 0 {
            return true;
        }
        if generation < self.platform_object_generation {
            return false;
        }
        self.platform_object_generation = generation;
        true
    }

    /// SEM-AVAIL-01: record availability. Unavailable → available is a reconnect.
    /// First observation of `true` is not a reconnect. Exhaustion refuses H
    /// without FailClosed. FocusIn / reset restore the budget.
    pub fn note_availability(&mut self, available: bool) {
        let was_unavailable = self.host.available == Some(false);
        self.host.available = Some(available);
        if available && was_unavailable {
            if self.reconnect_count >= AVAIL_RECONNECT_LIMIT {
                self.reconnect_exhausted = true;
            } else {
                self.reconnect_count = self.reconnect_count.saturating_add(1);
            }
        }
    }

    /// FocusIn / `auri_reset` restore the reconnect budget. Observation stays.
    pub fn reset_availability_reconnect(&mut self) {
        self.reconnect_count = 0;
        self.reconnect_exhausted = false;
    }

    /// SEM-SESSINT-01 / INV-22: explicit field discard on FocusOut / reset.
    /// Caps, availability, repeat, and generation/EventId clocks stay.
    pub fn discard_field_integrity(&mut self) {
        self.scheduler.discard_host_mutations();
        self.host_cmd.discard_in_flight();
        self.echo_pending = false;
        self.host.content_type = None;
        self.host.caret_bounds = None;
        self.host.change_cause = None;
        self.host.surrounding_text = None;
        self.host.selection = None;
        self.host.candidate_action = None;
    }

    fn mutations_refused_by_availability(&self) -> bool {
        self.host.available == Some(false) || self.reconnect_exhausted
    }

    /// SEM-ECHO-01: arm the one-shot token after a Runtime-issued host mutation.
    pub fn arm_echo_suppression(&mut self) {
        self.echo_pending = true;
    }

    /// SEM-ECHO-01 / SEM-CHANGECAUSE-01.
    ///
    /// Explicit IM is echo. Explicit HOST or UNKNOWN is host-sourced
    /// (unknown → treat as host). Missing cause uses the Runtime token
    /// (IBus has no native cause field; UNKNOWN ≠ missing).
    pub fn document_observation_is_echo(&self) -> bool {
        match self.host.change_cause {
            Some(AURI_CAUSE_IM) => true,
            Some(_) => false,
            None => self.echo_pending,
        }
    }

    /// Cache surrounding and refresh ContextMirror. Never FactTransition input.
    /// Consumes the echo token so a later unattributed selection is not sticky.
    pub fn apply_surrounding_observation(&mut self, text: String, cursor: u32, anchor: u32) {
        self.host.surrounding_text = Some((text.clone(), cursor, anchor));
        let _ = self
            .scheduler
            .on_core_event(kernel::protocol::event::CoreEvent::Context(
                kernel::protocol::event::ContextEvent::SurroundingTextChanged {
                    text,
                    caret: cursor as usize,
                    anchor: anchor as usize,
                },
            ));
        self.consume_echo_token();
    }

    /// Cache host selection. Returns true if this is echo (not new input).
    /// Caller must not run SelectRange FactTransition when true.
    pub fn apply_selection_observation(&mut self, start: u32, end: u32) -> bool {
        self.host.selection = Some((start, end));
        let echo = self.document_observation_is_echo();
        self.consume_echo_token();
        echo
    }

    fn consume_echo_token(&mut self) {
        self.echo_pending = false;
    }

    /// 取下一个会话内单调序号（每帧调用一次）。
    pub fn next_seq(&mut self) -> u32 {
        let s = self.monotonic_seq;
        self.monotonic_seq += 1;
        s
    }

    /// 方案 2（Borrow）+ 零分配 Arena：渲染当前聚合帧到会话帧池，返回借用指针。
    ///
    /// 返回指针在**下一次同 sid 调用**前有效；宿主 MUST NOT 释放。
    /// 首次调用惰性分配 `FrameArena`，之后每键零分配复用。
    ///
    /// `mode` 取自 CoreState 快照（Direct / Native），不是本帧是否
    /// 触发了 `send_input_mode`。未触达的帧若画 PASSTHROUGH(0)，IBus 会把指示器
    /// 打回「中」，而真实状态仍是 Direct。
    /// 渲染在 `snapshot()` 的锁守卫内借用读取，**零 clone**。
    ///
    /// 只物化 Base Frame。H/Q/Enhancement 不得在此签发；由下一次 ABI
    /// 进入的 `dispatch_host_ops_after_frame` 执行。
    pub fn render_current(
        &mut self,
        disposition: auri_disposition_t,
        sid: u64,
    ) -> *const auri_output_t {
        let paint = self.paint_meta(
            sid,
            self.scheduler.take_paint_frame_id(),
            self.scheduler.paint_execution_state(),
        );
        let mode = paint_mode_from_core(&self.scheduler);
        let composing = self.scheduler.store().get().preedit_str();
        self.accumulator.set_composing_pinyin(&composing);
        let mutates_host;
        let frame = {
            let state = self.accumulator.snapshot();
            mutates_host = frame_mutates_host(&state);
            let arena = self
                .frame_arena
                .get_or_insert_with(|| Box::new(FrameArena::new()));
            unsafe { arena.render(disposition, mode, AURI_SUCCESS, &state, &paint) }
        };
        if mutates_host {
            self.arm_echo_suppression();
        }
        frame
    }

    pub fn render_passthrough(&mut self, sid: u64) -> *const auri_output_t {
        // surrounding / caret 等观察回执也走这里。若硬编码 COMPLETE，会把
        // CONTINUATION_REQUESTING 抹掉 → IBus 清掉「续写中…」并停 pump。
        let paint = self.paint_meta(
            sid,
            self.scheduler.take_paint_frame_id(),
            self.scheduler.paint_execution_state(),
        );
        let mode = paint_mode_from_core(&self.scheduler);
        let frame = {
            let state = self.accumulator.snapshot();
            let arena = self
                .frame_arena
                .get_or_insert_with(|| Box::new(FrameArena::new()));
            unsafe {
                arena.render(
                    AURI_DISPO_PASSED_THROUGH,
                    mode,
                    AURI_SUCCESS,
                    &state,
                    &paint,
                )
            }
        };
        frame
    }

    /// Enhancement slot: never overwrites the synchronous borrow.
    /// Ping-pong two arenas so two pending FrameReady frames do not share a buffer.
    pub fn publish_ready(
        &mut self,
        sid: u64,
        disposition: auri_disposition_t,
    ) -> *const auri_output_t {
        self.enqueue_ready_snapshot();
        self.flush_ready_queue(sid, disposition)
            .unwrap_or(core::ptr::null())
    }

    /// RFC R1：无输入副作用的 async pump。Actor 排空终态后才物化 hold ready。
    pub fn pump_async(&mut self, sid: u64, now_ms: u64) -> *const auri_output_t {
        if self.scheduler.pump_continuation(now_ms) {
            // Publish via the FrameReady callback only; the host applies that copy.
            self.enqueue_ready_snapshot();
            let _ = self.flush_ready_queue(sid, AURI_DISPO_CONSUMED);
            return core::ptr::null();
        }
        if self.scheduler.continuation_pending() {
            return core::ptr::null();
        }
        // Terminal ended without Ready (empty/failed/cancelled/timeout): return a
        // paint frame so the host clears its preedit and pending bit.
        self.accumulator.begin_frame();
        self.scheduler.publish_continuation_projection();
        self.render_current(AURI_DISPO_PASSED_THROUGH, sid)
    }

    fn enqueue_ready_snapshot(&mut self) {
        self.scheduler.present_enhancement_projection();
        let state = {
            let snap = self.accumulator.snapshot();
            let mut state = snap.clone();
            state.commit = None;
            state
        };
        let has_prediction = state.prediction.as_ref().is_some_and(|t| !t.is_empty());
        let has_suggestions = state
            .suggestions
            .iter()
            .any(|s| s.as_ref().is_some_and(|t| !t.is_empty()));
        let is_hold = state.preedit_kind == crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD
            && state.preedit.as_ref().is_some_and(|t| !t.is_empty());
        if state.candidates.is_empty() && !has_prediction && !has_suggestions && !is_hold {
            // Preedit-only / empty overlay is not a FrameReady. Publishing it
            // made IBus treat missing candidates as hide and stuck the popup.
            // Speculative-only Ghost / ROW3 suggestions（有 prediction 或 suggestions）
            // 或显式 CONTINUATION_HOLD preedit 仍须 FrameReady。
            return;
        }
        let item = PendingReady {
            frame_id: self.scheduler.allocate_frame_id(),
            state,
        };
        if self.ready_queue.len() < PENDING_FRAME_READY_LIMIT {
            self.ready_queue.push_back(item);
        } else if let Some(last) = self.ready_queue.back_mut() {
            *last = item;
        }
    }

    /// RFC R1：hold 已确认/取消后，丢弃尚未回调的 hold ready snapshot。
    pub fn drop_stale_hold_ready(&mut self) {
        if self.scheduler.continuation_hold().ready_text().is_some() {
            return;
        }
        self.ready_queue.retain(|item| {
            item.state.preedit_kind != crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD
        });
    }

    fn flush_ready_queue(
        &mut self,
        sid: u64,
        disposition: auri_disposition_t,
    ) -> Option<*const auri_output_t> {
        let mut last = None;
        while let Some(item) = self.ready_queue.pop_front() {
            last = Some(self.render_ready_item(sid, disposition, item));
        }
        last
    }

    fn render_ready_item(
        &mut self,
        sid: u64,
        disposition: auri_disposition_t,
        item: PendingReady,
    ) -> *const auri_output_t {
        let mut paint = self.paint_meta(sid, item.frame_id, AURI_EXEC_COMPLETE);
        paint.omit_commit = true;
        let slot = self.ready_slot;
        self.ready_slot = (self.ready_slot + 1) % PENDING_FRAME_READY_LIMIT;
        let mode = paint_mode_from_core(&self.scheduler);
        let frame = {
            let arena = self.ready_arenas[slot].get_or_insert_with(|| Box::new(FrameArena::new()));
            unsafe { arena.render(disposition, mode, AURI_SUCCESS, &item.state, &paint) }
        };
        self.host_cmd.invoke_frame_ready(sid, paint.frame_id, frame);
        frame
    }

    fn paint_meta(
        &mut self,
        sid: u64,
        frame_id: u64,
        execution_state: u32,
    ) -> super::arena::FramePaint {
        let lock_obs = if self.scheduler.caps_lamp_known_on() {
            AURI_LOCK_OBS_CAPS
        } else {
            0
        };
        super::arena::FramePaint {
            sid,
            context_generation: self.context_generation,
            composition_generation: self.scheduler.composition_generation().as_u64(),
            monotonic_seq: self.next_seq(),
            page: self.scheduler.current_page() as u32,
            candidate_total: self.scheduler.active_candidate_total() as u32,
            page_size: self.scheduler.candidate_page_size() as u32,
            frame_id,
            execution_state,
            lock_obs,
            omit_commit: false,
            output_script: self.scheduler.config().output.output_script,
        }
    }

    /// Post-return H / Q / FrameReady / candidate window.
    ///
    /// Amendment 0001: Base Frame returns first; this runs on the next Session
    /// Actor turn (the next ABI entry), before `begin_frame` clears the snapshot.
    /// SEM-AVAIL-01: explicit `available=false` refuses H and candidate-window writes.
    pub fn dispatch_host_ops_after_frame(&mut self, sid: u64) {
        self.drop_stale_hold_ready();
        self.issue_pending_host_ops(sid);
        self.dispatch_q_reobserve(sid);
        // Prefix suggestions are produced synchronously on the key path (same-turn
        // sync I frame); nothing to issue here.
        self.publish_enhancement_if_pending(sid);
        self.present_candidate_window(sid);
        self.scheduler.issue_post_frame_enhancement();
    }

    fn can_issue_host_mutation(
        &self,
        mutation: &kernel::runtime::compensation::HostMutation,
    ) -> bool {
        use kernel::runtime::compensation::HostMutation;
        if self.mutations_refused_by_availability() {
            return false;
        }
        match mutation {
            HostMutation::DeleteSurrounding { .. } => true,
            HostMutation::SetSelection { .. } => self
                .platform_caps
                .as_ref()
                .and_then(|c| c.selection.detail())
                .is_some_and(|d| d.mutable),
            HostMutation::SetComposingRegion { .. } => false,
        }
    }

    fn issue_pending_host_ops(&mut self, sid: u64) {
        use kernel::runtime::compensation::HostMutation;
        let gen = self.scheduler.composition_generation().as_u64();
        let mut leftover = Vec::new();
        let mut hit_limit = false;
        for op in self.scheduler.drain_pending_host_ops() {
            if self.host_cmd.at_binding_limit() {
                leftover.push(op);
                hit_limit = true;
                continue;
            }
            let serial = op.serial as auri_serial_t;
            if !self.can_issue_host_mutation(&op.mutation) {
                self.scheduler.drop_unissued_host_op(op.serial);
                continue;
            }
            let result = match op.mutation {
                HostMutation::DeleteSurrounding { before, after } => self
                    .host_cmd
                    .delete_surrounding_at(sid, serial, before, after, gen),
                HostMutation::SetSelection { start, end } => {
                    self.host_cmd.set_selection_at(sid, serial, start, end, gen)
                }
                HostMutation::SetComposingRegion { start, end } => self
                    .host_cmd
                    .set_composing_region_at(sid, serial, start, end, gen),
            };
            match result {
                HostDispatchResult::Rejected => {
                    let _ =
                        self.scheduler
                            .on_core_event(kernel::protocol::event::CoreEvent::Outcome(
                                kernel::protocol::event::OutcomeEvent::HostOperationOutcome {
                                    serial: kernel::protocol::epoch::Serial(op.serial),
                                    success: false,
                                },
                            ));
                }
                HostDispatchResult::Submitted => {
                    self.scheduler.mark_host_op_submitted(op.serial);
                    self.arm_echo_suppression();
                }
                HostDispatchResult::BindingLimit => {
                    leftover.push(op);
                    hit_limit = true;
                }
                HostDispatchResult::Skipped => {}
            }
        }
        if !leftover.is_empty() {
            self.scheduler.requeue_pending_host_ops(leftover);
        }
        if hit_limit {
            self.scheduler.on_protocol_binding_limit();
        }
    }

    /// Presentation-only: show/hide the candidate popup after Base Frame / FrameReady.
    /// Never allocates a Host serial. Missing callback is a silent skip.
    /// Unavailable host (SEM-AVAIL-01) also skips — it is a mutation-adjacent write.
    ///
    /// An empty accumulator is "no new projection this turn" (presented ACK /
    /// caret / surrounding after `begin_frame`), not "hide". Page-turn does not
    /// re-arm enhancement, so treating empty as hide closed the popup on the
    /// next ABI entry. Visibility follows `clear_requested` or live composition.
    fn present_candidate_window(&mut self, sid: u64) {
        if self.mutations_refused_by_availability() {
            return;
        }
        let (show, rect) = {
            let snap = self.accumulator.snapshot();
            let composing_has_candidates = !self.scheduler.store().get().candidates().is_empty();
            let show =
                !snap.clear_requested && (!snap.candidates.is_empty() || composing_has_candidates);
            if !show {
                (0 as auri_bool_t, None)
            } else {
                let rect = self.host.caret_bounds.map(|(x, y, w, h)| auri_rect_t {
                    size: core::mem::size_of::<auri_rect_t>() as u32,
                    x,
                    y,
                    width: w,
                    height: h,
                    scale: 1.0,
                });
                (1 as auri_bool_t, rect)
            }
        };
        let rect_ptr = match &rect {
            Some(r) => r as *const auri_rect_t,
            None => core::ptr::null(),
        };
        self.host_cmd.set_candidate_window(sid, show, rect_ptr);
    }

    /// AdmissionApply → FrameReady. Never issues H. v4 hosts skip the callback.
    fn publish_enhancement_if_pending(&mut self, sid: u64) {
        if !self.host_cmd.has_frame_ready() {
            self.scheduler.drain_post_frame_admissions();
            let _ = self.scheduler.take_enhancement_pending();
            return;
        }
        let mut published = false;
        loop {
            match self.scheduler.drain_one_neural_admission() {
                None => break,
                Some(true) => {
                    self.enqueue_ready_snapshot();
                    published = true;
                }
                Some(false) => {}
            }
        }
        if published {
            let _ = self.scheduler.take_enhancement_pending();
        } else if self.scheduler.take_enhancement_pending() {
            self.enqueue_ready_snapshot();
        }
        // RFC R1：续写终态可能在本 turn 才安装为 Ready；必须在 flush 前入队，
        // 否则只有 async pump 能画出 CONTINUATION_HOLD（pump 未武装时永久不可见）。
        let hold_was_ready = self.scheduler.continuation_hold().ready_text().is_some();
        self.scheduler.drain_post_frame_admissions();
        if !hold_was_ready && self.scheduler.continuation_hold().ready_text().is_some() {
            self.enqueue_ready_snapshot();
        }
        // Prefix / ghost drain may set enhancement_pending after the earlier take;
        // without this gate the bank updates but the panel never refreshes.
        if self.scheduler.take_enhancement_pending() {
            self.enqueue_ready_snapshot();
        }
        let _ = self.flush_ready_queue(sid, AURI_DISPO_CONSUMED);
    }

    fn dispatch_q_reobserve(&mut self, sid: u64) {
        if !self.scheduler.take_q_reobserve() {
            return;
        }
        let allow = self.scheduler.q_reobserve_allows_surrounding();
        let prior_ct = self.host.content_type;
        let snap = self.host_cmd.query_reobserve(sid, allow);
        if let Some((hint, purpose, dir)) = snap.content_type {
            let changed = prior_ct != Some((hint, purpose, dir));
            self.host.content_type = Some((hint, purpose, dir));
            if changed {
                let safety = kernel::runtime::ingress::assemble_platform_safety(hint);
                let _ = self
                    .scheduler
                    .on_core_event(kernel::protocol::event::CoreEvent::Context(safety));
                let event = kernel::runtime::ingress::assemble_content_type(hint, purpose);
                if matches!(
                    event,
                    kernel::protocol::event::ContextEvent::SecurityContextChanged { .. }
                ) {
                    let _ = self
                        .scheduler
                        .on_core_event(kernel::protocol::event::CoreEvent::Context(event));
                }
            }
        }
        if let Some(sel) = snap.selection {
            self.host.selection = Some(sel);
        }
        if let Some(caret) = snap.caret {
            self.host.caret_bounds = Some(caret);
        }
        if let Some((text, cursor, anchor)) = snap.surrounding.clone() {
            self.host.surrounding_text = Some((text.clone(), cursor, anchor));
            let _ = self
                .scheduler
                .on_core_event(kernel::protocol::event::CoreEvent::Context(
                    kernel::protocol::event::ContextEvent::SurroundingTextChanged {
                        text,
                        caret: cursor as usize,
                        anchor: anchor as usize,
                    },
                ));
        }
        let field_matches = match (prior_ct, snap.content_type) {
            (_, None) | (None, Some(_)) => true,
            (Some(a), Some(b)) => a == b,
        };
        let has_focus = self.focus_generation != 0;
        let has_generation = self.platform_object_generation != 0 || self.context_generation != 0;
        self.scheduler
            .conclude_reobserve(kernel::runtime::reconciliation::HostFactSample {
                has_content_type: snap.content_type.is_some(),
                field_matches,
                has_selection: snap.selection.is_some(),
                has_caret: snap.caret.is_some(),
                has_surrounding: snap.surrounding.is_some(),
                has_focus,
                focus_matches: has_focus && !self.scheduler.is_stashing(),
                has_generation,
                generation_matches: has_generation,
            });
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new(core::ptr::null(), core::ptr::null_mut())
    }
}

fn frame_mutates_host(state: &FrameState) -> bool {
    state.clear_requested
        || state.commit.as_deref().is_some_and(|t| !t.is_empty())
        || state.preedit.as_deref().is_some_and(|t| !t.is_empty())
}

fn paint_mode_from_core(scheduler: &Scheduler) -> auri_mode_t {
    let is_direct = scheduler.store().get().is_direct();
    let mut mode = if is_direct {
        AURI_MODE_DIRECT
    } else {
        AURI_MODE_NATIVE
    };
    // 全/半角标点切换仅在 Native 模式下有意义；Direct 下不设 FULL_WIDTH 位。
    if !is_direct
        && scheduler.config().output.punct_width == kernel::protocol::config::PunctWidth::Full
    {
        mode |= AURI_MODE_FULL_WIDTH;
    }
    if scheduler.config().output.output_script
        == kernel::protocol::config::OutputScript::Traditional
    {
        mode |= AURI_MODE_TRADITIONAL;
    }
    tracing::debug!(
        "[shift-debug] paint_mode_from_core: is_direct={is_direct} raw_mode=0x{mode:04X}"
    );
    mode
}

#[allow(unused_imports)]
pub(crate) use crate::composition::bootstrap::{
    inject_profile_config, load_lexicons_from_config, resolve_lexicon_root,
    resolve_lexicon_root_inner, LexiconResolution,
};

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::size_of;
    use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    use auri_capabilities::platform::{Feature, SelectionCapability, IBUS_DEFAULT_LEVELS};
    use kernel::foundation::candidate::{Candidate, CandidateSource};
    use kernel::foundation::trace::TraceId;
    use kernel::protocol::epoch::{
        CompositionRevision, CoreEpoch, IntentToken, Serial, EVENT_ID_DEDUP_WINDOW,
    };
    use kernel::protocol::event::{
        AsyncResultEvent, CoreEvent, EffectLevel, InputEvent, KeyEvent, KeyModifiers, OutcomeEvent,
        ReconciliationEvent,
    };
    use kernel::protocol::PresentSink;
    use kernel::runtime::compensation::{HostMutation, HOST_OP_TIMEOUT_MS, PROTOCOL_BINDING_LIMIT};
    use kernel::state::{CandidateEntry, CompositionState, InputMode};

    use crate::abi::{
        auri_bool_t, auri_input_hint_t, auri_input_purpose_t, auri_len_t, auri_rect_t,
        auri_session_id_t, auri_status_t, auri_text_direction_t, AURI_CAUSE_HOST, AURI_CAUSE_IM,
        AURI_CAUSE_UNKNOWN, AURI_DISPO_CONSUMED, AURI_DISPO_PASSED_THROUGH, AURI_ERR_INTERNAL,
        AURI_ERR_UNSUPPORTED, AURI_EXEC_CONTINUATION_REQUESTING, AURI_HOST_CALLBACKS_V4_SIZE,
        AURI_MODE_DIRECT, AURI_MODE_FULL_WIDTH, AURI_MODE_NATIVE, AURI_MODE_TRADITIONAL,
    };

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static READY_COUNT: AtomicU32 = AtomicU32::new(0);
    static READY_FRAME_ID: AtomicU64 = AtomicU64::new(0);
    static READY_FIRST_FRAME_ID: AtomicU64 = AtomicU64::new(0);
    static READY_HAS_COMMIT: AtomicU32 = AtomicU32::new(0);
    static READY_CAND_NUM: AtomicU32 = AtomicU32::new(0);
    static READY_HAS_PRED: AtomicU32 = AtomicU32::new(0);
    static READY_PRED_LEN: AtomicU32 = AtomicU32::new(0);
    static READY_SUGG_COUNT: AtomicU32 = AtomicU32::new(0);
    static READY_SUGG_FIRST_LEN: AtomicU32 = AtomicU32::new(0);
    static READY_PREEDIT_LEN: AtomicU32 = AtomicU32::new(0);
    static READY_PREEDIT_KIND: AtomicU32 = AtomicU32::new(0);
    static READY_FIRST_CAND_NUM: AtomicU32 = AtomicU32::new(0);
    static READY_FIRST_PTR: AtomicUsize = AtomicUsize::new(0);
    static READY_LAST_PTR: AtomicUsize = AtomicUsize::new(0);
    static DELETE_COUNT: AtomicU32 = AtomicU32::new(0);
    static LAST_H_SERIAL: AtomicU32 = AtomicU32::new(0);
    static SELECT_COUNT: AtomicU32 = AtomicU32::new(0);
    static WINDOW_COUNT: AtomicU32 = AtomicU32::new(0);
    static WINDOW_SHOW: AtomicU32 = AtomicU32::new(0);
    static WINDOW_HAS_RECT: AtomicU32 = AtomicU32::new(0);
    static WINDOW_X: AtomicI32 = AtomicI32::new(0);

    unsafe extern "C" fn fake_ready(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        frame_id: u64,
        borrowed_frame: *const auri_output_t,
    ) {
        READY_COUNT.fetch_add(1, Ordering::SeqCst);
        let n = READY_COUNT.load(Ordering::SeqCst);
        READY_FRAME_ID.store(frame_id, Ordering::SeqCst);
        READY_LAST_PTR.store(borrowed_frame as usize, Ordering::SeqCst);
        if n == 1 {
            READY_FIRST_FRAME_ID.store(frame_id, Ordering::SeqCst);
            READY_FIRST_PTR.store(borrowed_frame as usize, Ordering::SeqCst);
        }
        if borrowed_frame.is_null() {
            return;
        }
        let frame = &*borrowed_frame;
        READY_HAS_COMMIT.store(u32::from(!frame.commit.is_null()), Ordering::SeqCst);
        if !frame.preedit.is_null() {
            READY_PREEDIT_LEN.store((*frame.preedit).text.len, Ordering::SeqCst);
            READY_PREEDIT_KIND.store((*frame.preedit)._reserved0, Ordering::SeqCst);
        } else {
            READY_PREEDIT_LEN.store(0, Ordering::SeqCst);
            READY_PREEDIT_KIND.store(0, Ordering::SeqCst);
        }
        if !frame.candidates.is_null() {
            let num = (*frame.candidates).num;
            READY_CAND_NUM.store(num, Ordering::SeqCst);
            if n == 1 {
                READY_FIRST_CAND_NUM.store(num, Ordering::SeqCst);
            }
        }
        if !frame.prediction.is_null() {
            READY_HAS_PRED.store(1, Ordering::SeqCst);
            READY_PRED_LEN.store((*frame.prediction).text.len, Ordering::SeqCst);
        } else {
            READY_HAS_PRED.store(0, Ordering::SeqCst);
            READY_PRED_LEN.store(0, Ordering::SeqCst);
        }
        let sc = frame.suggestion_count;
        READY_SUGG_COUNT.store(sc, Ordering::SeqCst);
        if !frame.suggestions.is_null() && sc > 0 {
            let arr = frame.suggestions;
            READY_SUGG_FIRST_LEN.store((*arr).len, Ordering::SeqCst);
        } else {
            READY_SUGG_FIRST_LEN.store(0, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn fake_delete(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        serial: auri_serial_t,
        _before: auri_len_t,
        _after: auri_len_t,
    ) -> auri_status_t {
        DELETE_COUNT.fetch_add(1, Ordering::SeqCst);
        LAST_H_SERIAL.store(serial, Ordering::SeqCst);
        AURI_SUCCESS
    }

    unsafe extern "C" fn fake_delete_reject(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        serial: auri_serial_t,
        _before: auri_len_t,
        _after: auri_len_t,
    ) -> auri_status_t {
        DELETE_COUNT.fetch_add(1, Ordering::SeqCst);
        LAST_H_SERIAL.store(serial, Ordering::SeqCst);
        AURI_ERR_INTERNAL
    }

    unsafe extern "C" fn fake_set_selection(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        _serial: auri_serial_t,
        _start: auri_len_t,
        _end: auri_len_t,
    ) -> auri_status_t {
        SELECT_COUNT.fetch_add(1, Ordering::SeqCst);
        AURI_SUCCESS
    }

    unsafe extern "C" fn fake_set_selection_unsupported(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        _serial: auri_serial_t,
        _start: auri_len_t,
        _end: auri_len_t,
    ) -> auri_status_t {
        SELECT_COUNT.fetch_add(1, Ordering::SeqCst);
        AURI_ERR_UNSUPPORTED
    }

    unsafe extern "C" fn fake_window(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        show: auri_bool_t,
        rect: *const auri_rect_t,
    ) -> auri_status_t {
        WINDOW_COUNT.fetch_add(1, Ordering::SeqCst);
        WINDOW_SHOW.store(u32::from(show), Ordering::SeqCst);
        if rect.is_null() {
            WINDOW_HAS_RECT.store(0, Ordering::SeqCst);
        } else {
            WINDOW_HAS_RECT.store(1, Ordering::SeqCst);
            WINDOW_X.store((*rect).x, Ordering::SeqCst);
        }
        AURI_SUCCESS
    }

    unsafe extern "C" fn fake_content_type(
        _ctx: *mut c_void,
        _sid: auri_session_id_t,
        out_hint: *mut auri_input_hint_t,
        out_purpose: *mut auri_input_purpose_t,
        out_dir: *mut auri_text_direction_t,
    ) -> auri_status_t {
        *out_hint = 0;
        *out_purpose = 0;
        *out_dir = 0;
        AURI_SUCCESS
    }

    fn empty_callbacks() -> auri_host_callbacks_t {
        auri_host_callbacks_t {
            size: size_of::<auri_host_callbacks_t>() as u32,
            _reserved0: 0,
            delete_surrounding: None,
            set_selection: None,
            set_composing_region: None,
            set_candidate_window: None,
            get_surrounding_text: None,
            get_text_range: None,
            get_caret_bounds: None,
            get_selection: None,
            get_content_type: None,
            get_capability: None,
            is_candidate_popup_open: None,
            frame_ready: None,
        }
    }

    fn composing_state() -> CompositionState {
        let mut s = CompositionState::new();
        s.preedit = "ni".chars().collect();
        s.mode = InputMode::Native;
        s.revision = 2;
        s.epoch = 7;
        s.caret = kernel::protocol::event::CaretPosition::new(
            kernel::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            s.preedit.len(),
        );
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("你", 1, 0).with_weight(1.0),
            CandidateEntry::new("泥", 1, 1).with_weight(0.8),
            CandidateEntry::new("尼", 1, 2).with_weight(0.7),
        ]));
        s
    }

    /// 合成夹具：已进入逐字选择相位（等价于键入后投影 `PerCharFirstSlot` 的结果）。
    ///
    /// 不依赖具体词库内容——真实词库现在可能已有覆盖整串的词条（如「测奥」），
    /// 逐字相位未必由输入本身触发；ABI 层的职责是"该相位下的选择/翻页必须被消费"。
    fn per_char_state(preedit: &str, remaining: &[&str]) -> CompositionState {
        let mut s = CompositionState::new();
        s.mode = InputMode::Native;
        s.preedit = preedit.chars().collect();
        s.epoch = 7;
        s.remaining_syllables = remaining.iter().map(|v| (*v).to_string()).collect();
        s.candidate.set_char_candidates(Arc::from(
            ["测", "侧", "策", "册"]
                .iter()
                .enumerate()
                .map(|(i, text)| CandidateEntry::new(*text, 0, i).with_consumed(1))
                .collect::<Vec<_>>(),
        ));
        s
    }

    fn paged_composing_state() -> CompositionState {
        let mut s = composing_state();
        s.candidate.set_page_size(5);
        s.candidate.set_candidates(Arc::from(
            (0..12)
                .map(|i| CandidateEntry::new(format!("c{i}"), 1, i))
                .collect::<Vec<_>>(),
        ));
        s
    }

    fn proto_key(
        key_char: char,
        keyval: u32,
        modifiers: kernel::protocol::event::KeyModifiers,
        is_key_release: bool,
    ) -> kernel::protocol::event::KeyEvent {
        kernel::protocol::event::KeyEvent {
            key_char,
            keyval,
            key_code: 0,
            modifiers,
            is_key_release,
        }
    }

    fn page_next_key(release: bool) -> kernel::protocol::event::KeyEvent {
        proto_key(
            '\0',
            0xFF56,
            kernel::protocol::event::KeyModifiers::none(),
            release,
        )
    }

    fn leak_cb(cb: auri_host_callbacks_t) -> *const auri_host_callbacks_t {
        Box::leak(Box::new(cb)) as *const _
    }

    fn lock_host_callbacks() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Session::new uses ConfigContext::open() -> user ~/.config.
    /// Shift persistence may set init_chinese=false; tests need Native.
    fn native_test_config_context() -> ConfigContext {
        let root = std::env::temp_dir().join(format!(
            "auri-shim-native-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&root);
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n",
        )
        .unwrap();
        std::mem::forget(root);
        ConfigContext::open_with(paths)
    }

    fn native_test_session(callbacks: *const auri_host_callbacks_t) -> Session {
        Session::new_with_config_context(
            callbacks,
            core::ptr::null_mut(),
            native_test_config_context(),
        )
    }

    /// 词库不可用（无 AURILEX 发布 / 冒烟模式 / 加载失败）时返回 true，用例应 SKIP。
    ///
    /// `LexiconResolution::Found` 只证明目录形状像词库根（有 `pinyin/manifest.json` 与段文件）；发布损坏时
    /// `load_lexicons` 返回 Err，候选恒空。故解析命中后再做一次真实探测：临时 session 喂 "nihao"，任一中间态出现**词库候选**即可用
    /// （ni / 你好 是任何拼音词库的最低命中面）。无词库时解码器仍会给「原始拼音兜底
    /// 候选」（text == 当前 preedit，如实测 `nih` → `"nih"`），必须排除。探测会话用完即销毁。
    fn lexicon_unavailable() -> bool {
        let resolved = matches!(
            resolve_lexicon_root(&native_test_config_context()),
            LexiconResolution::Found(_)
        );
        let mut usable = false;
        if resolved {
            let _g = lock_host_callbacks();
            let probe = native_test_session(leak_cb(empty_callbacks()));
            for c in ['n', 'i', 'h', 'a', 'o'] {
                probe.accumulator.begin_frame();
                probe
                    .scheduler
                    .process_protocol_key(kernel::protocol::event::KeyEvent {
                        key_char: c,
                        keyval: c as u32,
                        key_code: c as u32,
                        modifiers: kernel::protocol::event::KeyModifiers::none(),
                        is_key_release: false,
                    });
                let st = probe.scheduler.store().get();
                let preedit = st.preedit_str();
                usable |= st
                    .candidates()
                    .iter()
                    .any(|x| !x.text.is_empty() && x.text != preedit);
            }
        }
        if !usable {
            eprintln!(
                "SKIP: 词库不可用（nihao 探测无候选；AURI_LEXICON_ROOT={:?}）",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
        }
        !usable
    }

    fn reset_ready() {
        READY_COUNT.store(0, Ordering::SeqCst);
        READY_FRAME_ID.store(0, Ordering::SeqCst);
        READY_FIRST_FRAME_ID.store(0, Ordering::SeqCst);
        READY_HAS_COMMIT.store(0, Ordering::SeqCst);
        READY_CAND_NUM.store(0, Ordering::SeqCst);
        READY_FIRST_CAND_NUM.store(0, Ordering::SeqCst);
        READY_HAS_PRED.store(0, Ordering::SeqCst);
        READY_PRED_LEN.store(0, Ordering::SeqCst);
        READY_PREEDIT_LEN.store(0, Ordering::SeqCst);
        READY_PREEDIT_KIND.store(0, Ordering::SeqCst);
        READY_FIRST_PTR.store(0, Ordering::SeqCst);
        READY_LAST_PTR.store(0, Ordering::SeqCst);
        DELETE_COUNT.store(0, Ordering::SeqCst);
        LAST_H_SERIAL.store(0, Ordering::SeqCst);
        SELECT_COUNT.store(0, Ordering::SeqCst);
        WINDOW_COUNT.store(0, Ordering::SeqCst);
        WINDOW_SHOW.store(0, Ordering::SeqCst);
        WINDOW_HAS_RECT.store(0, Ordering::SeqCst);
        WINDOW_X.store(0, Ordering::SeqCst);
    }

    #[test]
    fn mailbox_waits_until_post_frame_drain() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .enqueue_neural_admission(vec![("泥".into(), 0.9)], 7);
        assert!(session
            .scheduler
            .store()
            .get()
            .refinement_overlay()
            .is_empty());
        session.scheduler.drain_post_frame_admissions();
        let state = session.scheduler.store().get();
        // 端侧异步已移除：NeuralResult mailbox 恒 Ignored，Stable 不动。
        assert!(state.speculative_slot().is_none());
        assert!(state.refinement_overlay().is_empty());
        assert_eq!(state.candidates()[0].text, "你");
        assert!(!session.scheduler.take_enhancement_pending());
    }

    #[test]
    fn neural_result_is_ignored() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        let applied = session.scheduler.on_core_event(CoreEvent::AsyncResult(
            AsyncResultEvent::NeuralResult {
                intent: IntentToken(0),
                revision: CompositionRevision(2),
                core_epoch: CoreEpoch(7),
                candidates: vec![("泥".into(), 0.9)],
            },
        ));
        assert!(!applied, "NeuralResult admits as Ignored");
        let state = session.scheduler.store().get();
        assert_eq!(state.candidates()[0].text, "你");
        assert!(state.speculative_slot().is_none());
        assert!(state.refinement_overlay().is_empty());
    }

    #[test]
    fn caps_revoke_rejects_inflight_neural_han() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .enqueue_neural_admission(vec![("泥".into(), 0.9)], 7);
        let consumed = session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: '\0',
            keyval: 0xFFE5,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }));
        assert!(!consumed, "Caps is PassedThrough");
        session.scheduler.drain_post_frame_admissions();
        let state = session.scheduler.store().get();
        assert!(state.preedit.is_empty());
        assert!(state.refinement_overlay().is_empty());
        assert!(state.speculative_slot().is_none());
        assert_eq!(state.mode, InputMode::Native);
    }

    #[test]
    fn pump_async_publishes_continuation_hold_preedit() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        session.host.caps[crate::abi::AURI_CAP_PREEDIT as usize] = crate::abi::AURI_CAP_FULL as i32;
        session.refresh_continuation_host_profile();

        let mut cfg = session.scheduler.config();
        cfg.llm.enabled = true;
        cfg.continuation.enabled = true;
        let _ = session.scheduler.set_config(cfg);
        let id = session
            .scheduler
            .begin_continuation_request()
            .expect("idle Native + cloud enabled");
        session.scheduler.enqueue_continuation_terminal(
            kernel::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "杭州".into(),
            },
        );

        let frame = session.pump_async(1, 0);
        assert!(
            frame.is_null(),
            "Ready is published through the FrameReady callback, not the return slot"
        );
        assert_eq!(READY_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(
            READY_PREEDIT_KIND.load(Ordering::SeqCst),
            crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD
        );
        assert_eq!(
            READY_PREEDIT_LEN.load(Ordering::SeqCst),
            "杭州".len() as u32
        );
        assert_eq!(READY_CAND_NUM.load(Ordering::SeqCst), 0);
        assert_eq!(READY_HAS_COMMIT.load(Ordering::SeqCst), 0);
        assert_eq!(READY_HAS_PRED.load(Ordering::SeqCst), 0);
        assert_eq!(
            session.scheduler.continuation_hold().ready_text(),
            Some("杭州")
        );
    }

    #[test]
    fn next_abi_entry_publishes_hold_when_terminal_already_queued() {
        // 宿主下一拍 ABI 进入时排空终态，也必须 FrameReady（不单靠 pump）。
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        session.host.caps[crate::abi::AURI_CAP_PREEDIT as usize] = crate::abi::AURI_CAP_FULL as i32;
        session.refresh_continuation_host_profile();

        let mut cfg = session.scheduler.config();
        cfg.llm.enabled = true;
        cfg.continuation.enabled = true;
        let _ = session.scheduler.set_config(cfg);
        let id = session
            .scheduler
            .begin_continuation_request()
            .expect("idle Native + cloud enabled");
        session.scheduler.enqueue_continuation_terminal(
            kernel::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "西湖".into(),
            },
        );

        session.dispatch_host_ops_after_frame(1);
        assert_eq!(READY_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(
            READY_PREEDIT_KIND.load(Ordering::SeqCst),
            crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD
        );
        assert_eq!(
            session.scheduler.continuation_hold().ready_text(),
            Some("西湖")
        );
    }

    /// Release-gate smoke: real DeepSeek credential + network → one terminal →
    /// pump → FrameReady with CONTINUATION_HOLD. Opt-in so CI stays hermetic.
    #[test]
    #[ignore = "requires AURI_TEST_REAL_API=1, Secret Service credential and network"]
    fn real_continuation_hold_smoke() {
        if std::env::var("AURI_TEST_REAL_API").as_deref() != Ok("1") {
            eprintln!("SKIP: set AURI_TEST_REAL_API=1");
            return;
        }
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        session.host.caps[crate::abi::AURI_CAP_PREEDIT as usize] = crate::abi::AURI_CAP_FULL as i32;
        session.refresh_continuation_host_profile();

        let mut cfg = session.scheduler.config();
        cfg.llm.enabled = true;
        cfg.llm.provider = "deepseek".into();
        cfg.llm.api_url = "https://api.deepseek.com/v1/chat/completions".into();
        cfg.llm.model = "deepseek-chat".into();
        cfg.llm.timeout_secs = 10;
        cfg.continuation.enabled = true;
        cfg.continuation.idle_trigger_ms = 50;
        cfg.continuation.anonymize_context = false;
        let _ = session.scheduler.set_config(cfg);

        let mut st = CompositionState::new();
        st.preedit = "ni".chars().collect();
        st.mode = InputMode::Native;
        st.caret = kernel::protocol::event::CaretPosition::new(
            kernel::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            2,
        );
        st.epoch = 1;
        st.candidate.set_page_size(5);
        st.candidate
            .set_candidates(Arc::from(vec![CandidateEntry::new("你", 1, 0)
                .with_consumed_end(2)
                .with_word_count(1)]));
        session.scheduler.store().set(Arc::new(st));

        session.accumulator.begin_frame();
        assert!(session.scheduler.process_protocol_key(KeyEvent {
            key_char: ' ',
            keyval: 0x0020,
            key_code: 0x0020,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut ready = None;
        while std::time::Instant::now() < deadline {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let _ = session.pump_async(1, now_ms);
            if let Some(text) = session.scheduler.continuation_hold().ready_text() {
                ready = Some(text.to_string());
                break;
            }
            if session.scheduler.continuation_hold().is_idle()
                && !session.scheduler.continuation_pending()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let text = ready.expect("real continuation must end in Ready");
        assert!(!text.trim().is_empty(), "hold text must not be blank");
        assert!(
            READY_COUNT.load(Ordering::SeqCst) >= 1,
            "FrameReady must fire"
        );
        assert_eq!(
            READY_PREEDIT_KIND.load(Ordering::SeqCst),
            crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD
        );
    }

    /// Press must carry ROW3 prefix suggestions in the **same sync I frame**:
    /// the async FrameReady id is always smaller than the presented ack frame,
    /// so the host's monotonic gate would drop it.
    #[test]
    fn prefix_completion_same_turn_sync_frame() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        for c in "gaoxing".chars() {
            session.accumulator.begin_frame();
            assert!(session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                }));
        }
        let filled: Vec<String> = session
            .accumulator
            .snapshot()
            .suggestions
            .iter()
            .filter_map(|s| s.clone())
            .filter(|t| !t.is_empty())
            .collect();
        assert!(
            !filled.is_empty(),
            "按键同步帧必须带 ROW3 前缀补全: {filled:?}"
        );
        assert_eq!(
            READY_COUNT.load(Ordering::SeqCst),
            0,
            "同步路径不得再排 FrameReady"
        );

        // Next ABI must not emit a prefix FrameReady either.
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(READY_COUNT.load(Ordering::SeqCst), 0);
    }

    fn cloud_composing_state() -> CompositionState {
        let mut s = CompositionState::new();
        s.preedit = "nihaoma".chars().collect();
        s.mode = InputMode::Native;
        s.revision = 2;
        s.epoch = 7;
        s.caret = kernel::protocol::event::CaretPosition::new(
            kernel::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            s.preedit.len(),
        );
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("你好吗", 1, 0).with_weight(1.0),
            CandidateEntry::new("你好嘛", 1, 1).with_weight(0.8),
        ]));
        s
    }

    fn enable_session_cloud(session: &Session) {
        let mut cfg = session.scheduler.config();
        cfg.llm.enabled = true;
        cfg.privacy.allow_cloud = true;
        let _ = session.scheduler.set_config(cfg);
    }

    fn inject_cloud_sentence(session: &Session, text: &str, score: f32) -> bool {
        session
            .scheduler
            .on_core_event(CoreEvent::AsyncResult(AsyncResultEvent::CloudResult {
                intent: IntentToken(0),
                revision: CompositionRevision(2),
                core_epoch: CoreEpoch(7),
                effect_level: Some(EffectLevel::L0CurrentUi),
                candidates: vec![(text.into(), score)],
                ttl_ms: None,
            }))
    }

    #[test]
    fn frame_ready_omits_commit_and_keeps_stable_slot() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        cb.delete_surrounding = Some(fake_delete);
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        enable_session_cloud(&session);
        session
            .scheduler
            .store()
            .set(Arc::new(cloud_composing_state()));
        session.host.caret_bounds = Some((12, 34, 1, 16));
        // 云整句与 Stable「你好吗」相同会被忽略；用覆盖键入的分歧句。
        assert!(inject_cloud_sentence(&session, "你好嘛", 0.9));
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(READY_COUNT.load(Ordering::SeqCst), 1);
        assert_ne!(READY_FRAME_ID.load(Ordering::SeqCst), 0);
        assert_eq!(READY_HAS_COMMIT.load(Ordering::SeqCst), 0);
        // 云整句只进 ROW3 prediction；StableSlot 不动、无 speculative_slot。
        assert_eq!(READY_CAND_NUM.load(Ordering::SeqCst), 1);
        assert_eq!(READY_HAS_PRED.load(Ordering::SeqCst), 1, "prediction 出帧");
        assert_eq!(
            READY_PRED_LEN.load(Ordering::SeqCst),
            "你好嘛".len() as u32,
            "prediction 为云整句「你好嘛」"
        );
        let state = session.scheduler.store().get();
        assert_eq!(state.candidates()[0].text, "你好吗");
        assert!(state.speculative_slot().is_none());
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_HAS_RECT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_X.load(Ordering::SeqCst), 12);
    }

    #[test]
    fn v4_callbacks_skip_frame_ready() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.size = AURI_HOST_CALLBACKS_V4_SIZE;
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        enable_session_cloud(&session);
        session
            .scheduler
            .store()
            .set(Arc::new(cloud_composing_state()));
        assert!(inject_cloud_sentence(&session, "你好嘛", 0.9));
        assert!(session.scheduler.take_enhancement_pending());
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(
            READY_COUNT.load(Ordering::SeqCst),
            0,
            "v4 无 frame_ready 回调"
        );
        let state = session.scheduler.store().get();
        assert_eq!(state.candidates()[0].text, "你好吗");
        assert!(state.speculative_slot().is_none());
        assert!(state.refinement_overlay().is_empty());
    }

    #[test]
    fn default_base_frame_execution_state_is_complete() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(frame.execution_state, AURI_EXEC_COMPLETE);
            assert_ne!(frame.frame_id, 0);
        }
        assert_eq!(session.scheduler.paint_execution_state(), 0);
    }

    #[test]
    fn passthrough_observation_preserves_continuation_requesting_bit() {
        // surrounding / caret 走 render_passthrough；不得抹掉 REQUESTING，
        // 否则宿主会清掉「续写中…」并停 async pump。
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        session.host.caps[crate::abi::AURI_CAP_PREEDIT as usize] = crate::abi::AURI_CAP_FULL as i32;
        session.refresh_continuation_host_profile();
        let mut cfg = session.scheduler.config();
        cfg.llm.enabled = true;
        cfg.continuation.enabled = true;
        let _ = session.scheduler.set_config(cfg);
        let _id = session
            .scheduler
            .begin_continuation_request()
            .expect("Requesting");
        assert_ne!(
            session.scheduler.paint_execution_state() & AURI_EXEC_CONTINUATION_REQUESTING,
            0
        );
        session.accumulator.begin_frame();
        session.scheduler.publish_continuation_projection();
        unsafe {
            let frame = &*session.render_passthrough(1);
            assert_ne!(
                frame.execution_state & AURI_EXEC_CONTINUATION_REQUESTING,
                0,
                "passthrough must keep CONTINUATION_REQUESTING while hold is Requesting"
            );
        }
    }

    #[test]
    fn english_corestate_paints_direct_without_mode_callback() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let mut s = CompositionState::new();
        s.mode = InputMode::Direct;
        session.scheduler.store().set(Arc::new(s));
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_PASSED_THROUGH, 1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_DIRECT
            );
        }
    }

    #[test]
    fn idle_corestate_paints_native_without_mode_callback() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_NATIVE
            );
        }
    }

    #[test]
    fn observation_passthrough_render_keeps_english_mode() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let mut s = CompositionState::new();
        s.mode = InputMode::Direct;
        session.scheduler.store().set(Arc::new(s));
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_passthrough(1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_DIRECT
            );
        }
    }

    #[test]
    fn base_frame_paint_does_not_issue_host_ops() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        let _ = session.render_current(AURI_DISPO_CONSUMED, 1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 11);
    }

    #[test]
    fn next_abi_turn_issues_queued_host_ops() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        unsafe {
            let _ = session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
            let _ = crate::frame::dispatch_and_frame(&mut session, |_| false, 1);
        }
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 11);
    }

    #[test]
    fn candidate_window_shows_with_caret_rect() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        session.accumulator.fast_freeze(
            vec![Candidate::new("你", 1.0, CandidateSource::Viterbi, 1)],
            1,
            "ni".into(),
        );
        session.host.caret_bounds = Some((40, 8, 2, 18));
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_HAS_RECT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_X.load(Ordering::SeqCst), 40);
    }

    #[test]
    fn candidate_window_hides_when_empty() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 0);
        assert_eq!(WINDOW_HAS_RECT.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn candidate_window_stays_open_after_empty_ack_while_composing() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.accumulator.fast_freeze(
            vec![Candidate::new("你", 1.0, CandidateSource::Viterbi, 1)],
            1,
            "ni".into(),
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 1);
        session.accumulator.begin_frame();
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 2);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn candidate_window_hides_on_clear_even_if_store_has_candidates() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.accumulator.clear(1);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 0);
    }

    /// 退格删空预编辑须关候选窗（工业 IME 惯例；不得残留旧候选）。
    #[test]
    fn backspace_to_empty_hides_candidate_window() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_candidate_window = Some(fake_window);
        let mut session = native_test_session(leak_cb(cb));
        let mut s = CompositionState::new();
        s.preedit = "n".chars().collect();
        s.mode = InputMode::Native;
        s.epoch = 7;
        // REQ-2 FR-3：退格删除**光标前**字符；夹具必须把光标放到串尾，否则无可删。
        s.caret = kernel::protocol::event::CaretPosition::new(
            kernel::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            s.preedit.len(),
        );
        s.candidate
            .set_candidates(Arc::from(vec![CandidateEntry::new("你", 1, 0)]));
        session.scheduler.store().set(Arc::new(s));
        session.accumulator.fast_freeze(
            vec![Candidate::new("你", 1.0, CandidateSource::Viterbi, 1)],
            7,
            "n".into(),
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_SHOW.load(Ordering::SeqCst), 1);

        session.accumulator.begin_frame();
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: '\u{0008}',
                keyval: 0xFF08,
                key_code: 0xFF08,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            }));
        session.dispatch_host_ops_after_frame(1);
        assert!(session.scheduler.store().get().preedit.is_empty());
        assert!(session.scheduler.store().get().candidates().is_empty());
        assert_eq!(
            WINDOW_SHOW.load(Ordering::SeqCst),
            0,
            "删空预编辑后候选窗须关闭"
        );
    }

    #[test]
    fn page_key_release_represents_current_page() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session
            .scheduler
            .store()
            .set(Arc::new(paged_composing_state()));
        session.accumulator.begin_frame();
        assert!(session.scheduler.process_protocol_key(page_next_key(false)));
        assert!(!session.accumulator.snapshot().candidates.is_empty());
        session.accumulator.begin_frame();
        assert!(session.scheduler.process_protocol_key(page_next_key(true)));
        assert!(
            !session.accumulator.snapshot().candidates.is_empty(),
            "PageDown release must re-present the current page so IBus does not hide"
        );
    }

    #[test]
    fn candidate_window_skips_null_callback() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.accumulator.fast_freeze(
            vec![Candidate::new("你", 1.0, CandidateSource::Viterbi, 1)],
            1,
            "ni".into(),
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(WINDOW_COUNT.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn h_callback_reject_retries_same_serial() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete_reject);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 2,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(session.scheduler.host_op_retry_attempt(), Some(1));
        assert_eq!(session.scheduler.pending_host_op_count(), 1);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn h_callback_reject_twice_fail_closes() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete_reject);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 2,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 2);
        assert!(session.scheduler.host_op_retry_attempt().is_none());
        assert_eq!(session.scheduler.pending_host_op_count(), 0);
        assert!(session.scheduler.store().get().preedit.is_empty());
    }

    #[test]
    fn h_callback_null_skips_without_fail_close() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 2,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.scheduler.host_op_retry_attempt(), Some(0));
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn host_reject_unknown_serial_does_not_reset() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 2,
                after: 0,
            },
        );
        let _ = session.scheduler.on_core_event(CoreEvent::Outcome(
            OutcomeEvent::HostOperationOutcome {
                serial: Serial(99),
                success: false,
            },
        ));
        assert_eq!(session.scheduler.host_op_retry_attempt(), Some(0));
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn host_observed_clears_matching_record() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 2,
                after: 0,
            },
        );
        let _ = session.scheduler.on_core_event(CoreEvent::Outcome(
            OutcomeEvent::HostOperationOutcome {
                serial: Serial(11),
                success: true,
            },
        ));
        assert!(session.scheduler.host_op_retry_attempt().is_none());
    }

    #[test]
    fn binding_limit_stops_issue_and_reconciles() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        for serial in 1..=PROTOCOL_BINDING_LIMIT as u64 {
            session.scheduler.queue_host_mutation(
                serial,
                HostMutation::DeleteSurrounding {
                    before: 1,
                    after: 0,
                },
            );
        }
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(
            DELETE_COUNT.load(Ordering::SeqCst),
            PROTOCOL_BINDING_LIMIT as u32
        );
        assert_eq!(session.host_cmd.in_flight_count(), PROTOCOL_BINDING_LIMIT);
        assert_eq!(session.scheduler.pending_host_op_count(), 0);
        assert!(!session.scheduler.reconciliation_required());

        session.scheduler.queue_host_mutation(
            33,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(
            DELETE_COUNT.load(Ordering::SeqCst),
            PROTOCOL_BINDING_LIMIT as u32
        );
        assert_eq!(session.scheduler.pending_host_op_count(), 1);
        assert!(session.scheduler.reconciliation_required());
        assert_eq!(session.host_cmd.in_flight_count(), PROTOCOL_BINDING_LIMIT);

        assert_eq!(session.host_cmd.ack(1, AURI_SUCCESS), AURI_SUCCESS);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(
            DELETE_COUNT.load(Ordering::SeqCst),
            PROTOCOL_BINDING_LIMIT as u32 + 1
        );
        assert_eq!(session.scheduler.pending_host_op_count(), 0);
        assert_eq!(session.host_cmd.in_flight_count(), PROTOCOL_BINDING_LIMIT);
    }

    #[test]
    fn frame_ready_queue_merges_to_latest_of_two() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.frame_ready = Some(fake_ready);
        let mut session = native_test_session(leak_cb(cb));
        enable_session_cloud(&session);
        session
            .scheduler
            .store()
            .set(Arc::new(cloud_composing_state()));
        // 云整句 mailbox：后到者原位替换；两次 drain 各出一帧，候选窗仍只有 Stable。
        let epoch = 7;
        let post = session.scheduler.cloud_sentence_admit_poster();
        post("你好呀".into(), 0.9, epoch, None);
        post("你好啊".into(), 0.8, epoch, None);
        session.scheduler.drain_post_frame_admissions();
        session.dispatch_host_ops_after_frame(1);
        assert!(READY_COUNT.load(Ordering::SeqCst) >= 1);
        assert_eq!(READY_CAND_NUM.load(Ordering::SeqCst), 1);
        assert_eq!(READY_HAS_COMMIT.load(Ordering::SeqCst), 0);
        assert_eq!(
            READY_PRED_LEN.load(Ordering::SeqCst),
            "你好啊".len() as u32,
            "后到云整句应覆盖 prediction"
        );
    }

    #[test]
    fn q_reobserve_content_type_only_keeps_composition() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.get_content_type = Some(fake_content_type);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.host.content_type = Some((0, 0, 0));
        let _ = session.scheduler.on_core_event(CoreEvent::Reconciliation(
            ReconciliationEvent::HostReobserveRequested,
        ));
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
    }

    #[test]
    fn q_reobserve_stash_mismatches_focus() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.get_content_type = Some(fake_content_type);
        let mut session = native_test_session(leak_cb(cb));
        session.focus_generation = session.scheduler.focus_in().0;
        session.scheduler.store().set(Arc::new(composing_state()));
        session.host.content_type = Some((0, 0, 0));
        session.scheduler.set_stashing(true);
        let _ = session.scheduler.on_core_event(CoreEvent::Reconciliation(
            ReconciliationEvent::HostReobserveRequested,
        ));
        session.dispatch_host_ops_after_frame(1);
        assert!(session.scheduler.store().get().preedit.is_empty());
        assert!(!session.scheduler.reconciliation_required());
    }

    #[test]
    fn platform_object_generation_regression_is_rejected() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        assert!(session.accept_platform_object_generation(4));
        assert!(!session.accept_platform_object_generation(3));
        assert_eq!(session.platform_object_generation, 4);
        assert!(session.accept_platform_object_generation(0));
        assert!(session.accept_platform_object_generation(4));
    }

    #[test]
    fn submitted_h_timeout_enters_reconciliation() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        let issued = session.scheduler.host_op_issued_at().expect("submitted");
        session
            .scheduler
            .tick_reconciliation_at(issued + HOST_OP_TIMEOUT_MS - 1);
        assert!(!session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        session
            .scheduler
            .tick_reconciliation_at(issued + HOST_OP_TIMEOUT_MS);
        assert!(session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn observed_h_does_not_time_out() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        let issued = session.scheduler.host_op_issued_at().expect("submitted");
        assert_eq!(session.host_cmd.ack(11, AURI_SUCCESS), AURI_SUCCESS);
        let _ = session.scheduler.on_core_event(CoreEvent::Outcome(
            OutcomeEvent::HostOperationOutcome {
                serial: Serial(11),
                success: true,
            },
        ));
        session
            .scheduler
            .tick_reconciliation_at(issued + HOST_OP_TIMEOUT_MS);
        assert!(!session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(session.scheduler.host_op_issued_at().is_none());
    }

    #[test]
    fn skipped_h_does_not_arm_timeout() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert!(session.scheduler.host_op_issued_at().is_none());
        session.scheduler.tick_reconciliation_at(HOST_OP_TIMEOUT_MS);
        assert!(!session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    fn mutable_selection_caps() -> CapabilitySnapshot {
        let mut caps = CapabilitySnapshot::default();
        caps.selection = Feature::Supported(SelectionCapability {
            readable: true,
            mutable: true,
        });
        caps
    }

    #[test]
    fn ibus_selection_full_does_not_issue_set_selection() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_selection = Some(fake_set_selection);
        let mut session = native_test_session(leak_cb(cb));
        session.platform_caps = Some(CapabilitySnapshot::from_abi_levels(&IBUS_DEFAULT_LEVELS, 1));
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .queue_host_mutation(11, HostMutation::SetSelection { start: 0, end: 2 });
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(SELECT_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
        assert!(session.scheduler.host_op_retry_attempt().is_none());
    }

    #[test]
    fn composing_region_is_never_issued() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_composing_region = Some(fake_set_selection);
        let mut session = native_test_session(leak_cb(cb));
        session.platform_caps = Some(mutable_selection_caps());
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .queue_host_mutation(11, HostMutation::SetComposingRegion { start: 0, end: 2 });
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(SELECT_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(session.scheduler.host_op_retry_attempt().is_none());
    }

    #[test]
    fn mutable_selection_issues_set_selection() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_selection = Some(fake_set_selection);
        let mut session = native_test_session(leak_cb(cb));
        session.platform_caps = Some(mutable_selection_caps());
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .queue_host_mutation(11, HostMutation::SetSelection { start: 0, end: 2 });
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(SELECT_COUNT.load(Ordering::SeqCst), 1);
        assert!(session.scheduler.host_op_issued_at().is_some());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn set_selection_unsupported_skips_without_fail_close() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.set_selection = Some(fake_set_selection_unsupported);
        let mut session = native_test_session(leak_cb(cb));
        session.platform_caps = Some(mutable_selection_caps());
        session.scheduler.store().set(Arc::new(composing_state()));
        session
            .scheduler
            .queue_host_mutation(11, HostMutation::SetSelection { start: 0, end: 2 });
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(SELECT_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.host_op_retry_attempt(), Some(0));
    }

    #[test]
    fn session_issues_kernel_serial_without_minting() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            42,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 42);
        assert_eq!(session.host_cmd.ack(42, AURI_SUCCESS), AURI_SUCCESS);
        session.scheduler.queue_host_mutation(
            7,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn unavailable_host_does_not_issue_h() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.host.available = Some(false);
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
        assert!(session.scheduler.host_op_retry_attempt().is_none());
    }

    #[test]
    fn unknown_availability_still_issues_h() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        assert_eq!(session.host.available, None);
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 11);
    }

    fn queue_delete(session: &mut Session, serial: u64) {
        session.scheduler.queue_host_mutation(
            serial,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
    }

    #[test]
    fn reconnect_resumes_new_h_without_replaying_dropped() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.note_availability(false);
        queue_delete(&mut session, 11);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        session.note_availability(true);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        queue_delete(&mut session, 12);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 12);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
    }

    #[test]
    fn second_reconnect_refuses_h_without_fail_closed() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.note_availability(false);
        session.note_availability(true);
        session.note_availability(false);
        session.note_availability(true);
        assert_eq!(session.host.available, Some(true));
        queue_delete(&mut session, 11);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert!(!session.scheduler.reconciliation_required());
        assert!(session.scheduler.host_op_retry_attempt().is_none());
    }

    #[test]
    fn focus_in_restores_reconnect_budget() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.note_availability(false);
        session.note_availability(true);
        session.note_availability(false);
        session.note_availability(true);
        session.reset_availability_reconnect();
        queue_delete(&mut session, 11);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 11);
    }

    #[test]
    fn missing_change_cause_is_not_echo() {
        let session = native_test_session(leak_cb(empty_callbacks()));
        assert_eq!(session.host.change_cause, None);
        assert!(!session.document_observation_is_echo());
    }

    #[test]
    fn unknown_change_cause_is_host_sourced() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.host.change_cause = Some(AURI_CAUSE_UNKNOWN);
        session.arm_echo_suppression();
        assert!(!session.document_observation_is_echo());
    }

    #[test]
    fn im_selection_is_not_candidate_select_range() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.host.change_cause = Some(AURI_CAUSE_IM);
        assert!(session.apply_selection_observation(0, 1));
        assert_eq!(session.host.selection, Some((0, 1)));
        assert_eq!(session.scheduler.store().get().candidate_selection(), None);
        assert_eq!(session.scheduler.store().get().epoch, 7);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert_eq!(session.host.change_cause, Some(AURI_CAUSE_IM));
    }

    #[test]
    fn host_selection_is_select_range_input() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        // 用**真实解码结果**作为夹具候选：`with_candidates` 在候选集内容变化时会清空
        // 选区（绝对下标防错位，见 composition.rs `content_changed`）。若夹具自带
        // 假候选，事件后的重解码必然改变集合 → 选区被合法清空，无法验证 SelectRange。
        for c in "ni".chars() {
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let before = session.scheduler.store().get();
        assert!(
            before.candidates().len() >= 2,
            "需要至少 2 条真实候选，实际 {}",
            before.candidates().len()
        );
        let epoch_before = before.epoch;
        drop(before);
        session.host.change_cause = Some(AURI_CAUSE_HOST);
        assert!(!session.apply_selection_observation(0, 1));
        let consumed = session
            .scheduler
            .on_semantic_event(InputEvent::SelectRange { start: 0, end: 1 }, TraceId::new());
        assert!(consumed);
        assert_eq!(
            session.scheduler.store().get().candidate_selection(),
            Some((0, 1)),
            "候选集未变化时 SelectRange 必须记录选区"
        );
        assert_eq!(session.scheduler.store().get().epoch, epoch_before + 1);
    }

    #[test]
    fn im_surrounding_observes_without_rewriting_preedit() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.host.change_cause = Some(AURI_CAUSE_IM);
        session.apply_surrounding_observation("hello".into(), 5, 5);
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
        assert_eq!(session.scheduler.store().get().epoch, 7);
        let snap = session.scheduler.context_snapshot().expect("mirror");
        assert_eq!(snap.text.surrounding_before, "hello");
        assert_eq!(session.host.change_cause, Some(AURI_CAUSE_IM));
    }

    /// 回归：组合态 Ctrl+C 取消后，同键 auto-repeat（裸 `c`）须继续吞噬，
    /// 不得透传刷屏 `cccc…`（Consume→PassedThrough / 修饰键丢失竞态）。
    #[test]
    fn ctrl_c_cancel_suppresses_letter_repeat_until_release() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");

        let ctrl_c = |release: bool| kernel::protocol::event::KeyEvent {
            key_char: 'c',
            keyval: 0x0063,
            key_code: 0x0063,
            modifiers: kernel::protocol::event::KeyModifiers {
                ctrl: true,
                ..kernel::protocol::event::KeyModifiers::none()
            },
            is_key_release: release,
        };
        let bare_c = |release: bool, keyval: u32| kernel::protocol::event::KeyEvent {
            key_char: if keyval == 0x0043 { 'C' } else { 'c' },
            keyval,
            key_code: keyval,
            modifiers: kernel::protocol::event::KeyModifiers::none(),
            is_key_release: release,
        };

        assert!(session.scheduler.process_protocol_key(ctrl_c(false)));
        assert!(
            session.scheduler.store().get().preedit.is_empty(),
            "A9：组合态 Ctrl+C 应清空拼音"
        );

        // Case-fold: XK_C press still suppressed
        assert!(session
            .scheduler
            .process_protocol_key(bare_c(false, 0x0043)));
        assert!(session.scheduler.store().get().preedit.is_empty());

        // Still-Ctrl repeat also Consumed
        assert!(session.scheduler.process_protocol_key(ctrl_c(false)));
        assert!(session.scheduler.store().get().preedit.is_empty());

        // Unrelated key must NOT disarm (TTL live)
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'a',
                keyval: 0x0061,
                key_code: 0x0061,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            }));
        assert_eq!(session.scheduler.store().get().preedit_str(), "a");
        assert!(session
            .scheduler
            .process_protocol_key(bare_c(false, 0x0063)));
        assert_eq!(
            session.scheduler.store().get().preedit_str(),
            "a",
            "它键不清 suppress：裸 c 仍须 Consumed"
        );

        assert!(session.scheduler.process_protocol_key(bare_c(true, 0x0063)));

        assert!(session
            .scheduler
            .process_protocol_key(bare_c(false, 0x0063)));
        assert_eq!(
            session.scheduler.store().get().preedit_str(),
            "ac",
            "KeyRelease 后裸 c 应恢复正常拼音"
        );
    }

    /// 空闲 Ctrl+C 不 Arm，须透传。
    #[test]
    fn idle_ctrl_c_passthrough_does_not_arm_lifecycle() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        assert!(!session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'c',
                keyval: 0x0063,
                key_code: 0x0063,
                modifiers: kernel::protocol::event::KeyModifiers {
                    ctrl: true,
                    ..kernel::protocol::event::KeyModifiers::none()
                },
                is_key_release: false,
            }));
        // Following bare c must compose (not stuck in suppress)
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'c',
                keyval: 0x0063,
                key_code: 0x0063,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            }));
        assert_eq!(session.scheduler.store().get().preedit_str(), "c");
    }

    /// FocusOut 清 lifecycle；之后裸 c 可组字。
    #[test]
    fn ctrl_c_suppress_cleared_on_focus_out() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'c',
                keyval: 0x0063,
                key_code: 0x0063,
                modifiers: kernel::protocol::event::KeyModifiers {
                    ctrl: true,
                    ..kernel::protocol::event::KeyModifiers::none()
                },
                is_key_release: false,
            }));
        session.scheduler.focus_out();
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'c',
                keyval: 0x0063,
                key_code: 0x0063,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            }));
        assert_eq!(session.scheduler.store().get().preedit_str(), "c");
    }

    /// Native Esc cancel 后 Esc repeat 须 Consumed，不得漏给宿主。
    #[test]
    fn esc_cancel_suppresses_until_release() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        let esc = |release: bool| kernel::protocol::event::KeyEvent {
            key_char: '\u{001b}',
            keyval: 0xFF1B,
            key_code: 0xFF1B,
            modifiers: kernel::protocol::event::KeyModifiers::none(),
            is_key_release: release,
        };
        assert!(session.scheduler.process_protocol_key(esc(false)));
        assert!(session.scheduler.store().get().preedit.is_empty());
        assert!(session.scheduler.process_protocol_key(esc(false)));
        assert!(session.scheduler.store().get().preedit.is_empty());
        assert!(session.scheduler.process_protocol_key(esc(true)));
    }

    #[test]
    fn painted_preedit_arms_echo_token() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.accumulator.fast_freeze(Vec::new(), 7, "ni".into());
        let _ = session.render_current(AURI_DISPO_CONSUMED, 1);
        assert!(session.document_observation_is_echo());
        assert!(session.apply_selection_observation(0, 1));
        assert_eq!(session.scheduler.store().get().candidate_selection(), None);
        assert_eq!(session.scheduler.store().get().epoch, 7);
        assert!(!session.document_observation_is_echo());
    }

    #[test]
    fn submitted_h_arms_echo_token() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert!(session.document_observation_is_echo());
        session.apply_surrounding_observation("x".into(), 1, 1);
        assert!(!session.document_observation_is_echo());
        assert_eq!(session.scheduler.store().get().preedit_str(), "ni");
    }

    #[test]
    fn skipped_h_does_not_arm_echo_token() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.scheduler.store().set(Arc::new(composing_state()));
        session.scheduler.queue_host_mutation(
            11,
            HostMutation::DeleteSurrounding {
                before: 1,
                after: 0,
            },
        );
        session.dispatch_host_ops_after_frame(1);
        assert!(!session.document_observation_is_echo());
    }

    #[test]
    fn event_id_window_rejects_duplicate_and_jump() {
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        assert!(session.accept_event_id(0));
        assert!(session.accept_event_id(0));
        assert!(session.accept_event_id(3));
        assert!(!session.accept_event_id(3));
        assert!(!session.accept_event_id(2));
        assert!(session.accept_event_id(4));
        assert!(!session.accept_event_id(4 + EVENT_ID_DEDUP_WINDOW + 1));
        assert!(session.accept_event_id(4 + EVENT_ID_DEDUP_WINDOW));
    }

    fn seed_field_observations(session: &mut Session) {
        session.scheduler.store().set(Arc::new(composing_state()));
        session.host.caps[0] = 5;
        session.host.cap_revision = 2;
        session.host.available = Some(true);
        session.host.repeat_info = Some((30, 400));
        session.host.content_type = Some((1, 2, 0));
        session.host.caret_bounds = Some((12, 34, 1, 16));
        session.host.change_cause = Some(AURI_CAUSE_IM);
        session.host.selection = Some((0, 1));
        session.host.candidate_action = Some((0, 3));
        session.context_generation = 9;
        session.apply_surrounding_observation("hello".into(), 5, 5);
        session.arm_echo_suppression();
        assert!(session.accept_event_id(7));
    }

    /// 回归：typing 进入 PerCharFirstSlot 投影（如 `pi'a`）时，候选窗不得消失。
    /// 首音节单字候选必须经 fast_freeze 落到帧里（历史 bug：早期 return 跳过渲染）。
    /// 无真实词典时优雅 SKIP（CI 环境）。
    #[test]
    fn per_char_first_slot_projection_still_renders() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let type_key = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in ['p', 'i', '\'', 'a'] {
            type_key(&mut session, c);
        }
        let snap = session.accumulator.snapshot();
        assert!(
            !snap.candidates.is_empty(),
            "pi'a 进入 PerCharFirstSlot 后帧候选不得为空（候选窗消失回归）"
        );
        assert_eq!(session.scheduler.store().get().preedit_str(), "pi'a");
    }

    /// `zh` 走到面板的候选。解码器单字档若在这里被收成词组，用户就只看到几页词。
    #[test]
    fn zh_frame_keeps_single_chars() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        for c in ['z', 'h'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        // UI snapshot 由帧提交驱动；并行测试负载下可能比按键处理晚一帧。
        // 等待有界时间，避免把调度延迟误判成候选丢失。
        let mut snap = session.accumulator.snapshot();
        for _ in 0..200 {
            if !snap.candidates.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            snap = session.accumulator.snapshot();
        }
        let shown: Vec<String> = snap
            .candidates
            .iter()
            .take(14)
            .map(|c| format!("{}:{}", c.text, c.text.chars().count()))
            .collect();
        let singles = snap
            .candidates
            .iter()
            .take(7)
            .filter(|c| c.text.chars().count() == 1)
            .count();
        assert!(
            singles >= 3,
            "面板第一页应有单字，实际 {singles}/{}: {shown:?}",
            snap.candidates.len()
        );
        assert!(
            snap.candidates.iter().any(|c| c.text == "这个"),
            "词组「这个」仍应在窗口里: {shown:?}"
        );
    }

    /// 用户词典里的高权重 `js` 词不得把静态「结束」挤出候选窗。
    /// `yixiu`：整键 Phrase，但左端 `yi` 须完整枚举（可翻到远超 FROZEN 的同音字）。
    #[test]
    fn yixiu_leading_yi_enumerates_full_block() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['y', 'i', 'x', 'i', 'u'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let st = session.scheduler.store().get();
        let active = st.active_candidates();
        let yi_chars: Vec<_> = active
            .iter()
            .filter(|c| c.consumed_end == 2 && c.text.chars().count() == 1)
            .collect();
        eprintln!(
            "yixiu: total={} yi_first_syl_chars={}",
            active.len(),
            yi_chars.len()
        );
        assert!(
            yi_chars.len() > kernel::protocol::stage::FROZEN_SLOT_COUNT,
            "leading yi must exceed FROZEN; got {} of {}",
            yi_chars.len(),
            active.len()
        );
        assert!(
            yi_chars.len() > 500,
            "leading yi should approach full block (~827 singles), got {}",
            yi_chars.len()
        );
    }

    /// `fdsf`（纯简拼）：对齐全拼工业标准 —— 全长词 → `fds` 阶梯 → `fd` 阶梯 → `f` 全量单字，
    /// 且翻页按空格选首声母单字后残部 `dsf` 继续行内组合。
    #[test]
    fn fdsf_jianpin_has_syllable_ladder_and_full_leading_char_block() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['f', 'd', 's', 'f'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let st = session.scheduler.store().get();
        let active = st.active_candidates();
        let full_end = active
            .iter()
            .rposition(|c| c.consumed_end == 4)
            .expect("fdsf 须有全长候选");
        let tier3_pos = active
            .iter()
            .position(|c| c.consumed_end == 3 && c.word_count == 1 && c.text.chars().count() >= 2)
            .expect("fdsf 须有 fds 三音节真词阶梯");
        let tier2_pos = active
            .iter()
            .position(|c| c.consumed_end == 2 && c.word_count == 1 && c.text.chars().count() >= 2)
            .expect("fdsf 须有 fd 双音节真词阶梯");
        let char_pos = active
            .iter()
            .position(|c| c.consumed_end == 1 && c.text.chars().count() == 1)
            .expect("fdsf 须有首声母 f 单字档");
        let f_chars: Vec<_> = active
            .iter()
            .filter(|c| c.consumed_end == 1 && c.text.chars().count() == 1)
            .collect();
        eprintln!(
            "fdsf: total={} full_end={full_end} tier3@{tier3_pos}({}) tier2@{tier2_pos}({}) char@{char_pos} f_chars={}",
            active.len(),
            active[tier3_pos].text,
            active[tier2_pos].text,
            f_chars.len(),
        );
        assert!(
            full_end < tier3_pos && tier3_pos < tier2_pos && tier2_pos < char_pos,
            "fdsf 桶序必须严格遵循 4音节 → 3音节(fds) → 2音节(fd) → 首声母(f)单字"
        );
        assert!(
            f_chars.len() > kernel::protocol::stage::FROZEN_SLOT_COUNT,
            "首声母 f 单字必须突破旧 36/200 上限完整枚举，实际 {} 条",
            f_chars.len()
        );
        assert!(
            f_chars.len() > 400,
            "首声母 f 全量单字块应覆盖全部 f* 音节单字，实际 {} 条",
            f_chars.len()
        );

        // 翻页直达首声母单字页并按空格选择：行内冻结该字，残部 dsf 继续组合解码。
        let page_size = st.page_size().max(1);
        let target_page = char_pos.div_ceil(page_size);
        drop(st);
        for _ in 0..target_page {
            assert!(session.scheduler.flip_page(1));
        }
        let page_head = session.scheduler.store().get().page_candidates()[0].clone();
        assert_eq!(page_head.consumed_end, 1);
        assert_eq!(page_head.text.chars().count(), 1);
        session.accumulator.begin_frame();
        assert!(session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: ' ',
                keyval: 0x0020,
                key_code: 0x0020,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            }));
        let after = session.scheduler.store().get();
        assert_eq!(after.accumulated_chars, vec![page_head.text]);
        assert_eq!(after.frozen_prefix_byte_end(), 1);
        assert!(
            !after.active_candidates().is_empty(),
            "残部 dsf 必须继续生成简拼候选"
        );
    }

    /// `shng` 选「上」后：残部 `hng`/`ng` 必须继续作为简拼组合（不落入空逐字态），
    /// 再按空格必须由 IME 消费并把「上…」一并上屏，绝不向宿主透传空格。
    #[test]
    fn shng_select_shang_keeps_tail_composing_and_space_never_leaks() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['s', 'h', 'n', 'g'] {
            session.accumulator.begin_frame();
            assert!(session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                }));
        }
        let st = session.scheduler.store().get();
        let page_size = st.page_size().max(1);
        let shang_idx = st
            .active_candidates()
            .iter()
            .position(|c| c.text == "上")
            .expect("shng 候选须包含「上」");
        let target_page = shang_idx / page_size;
        let slot_in_page = shang_idx % page_size;
        drop(st);
        for _ in 0..target_page {
            assert!(session.scheduler.flip_page(1));
        }
        let digit_char = char::from_digit((slot_in_page + 1) as u32, 10).unwrap();
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: digit_char,
                    keyval: digit_char as u32,
                    key_code: digit_char as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                }),
            "数字键选「上」必须由 IME 消费"
        );
        let mid = session.scheduler.store().get();
        assert_eq!(mid.accumulated_chars, vec!["上".to_string()]);
        assert!(
            !mid.active_candidates().is_empty(),
            "选「上」后残部必须继续组合产出候选，不得落入空候选死锁"
        );
        drop(mid);

        session.accumulator.begin_frame();
        let space_consumed =
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: ' ',
                    keyval: 0x0020,
                    key_code: 0x0020,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        assert!(
            space_consumed,
            "组合期间按空格必须由 IME 消费，绝不能透传给宿主"
        );
        let committed = session
            .accumulator
            .snapshot()
            .commit
            .clone()
            .unwrap_or_default();
        assert!(
            committed.starts_with("上"),
            "空格上屏内容必须包含已选的「上」，实际: {committed:?}"
        );
        assert!(
            session.scheduler.store().get().preedit.is_empty(),
            "上屏后组合区应清空"
        );
    }

    /// `nihao`（双音节）：左端 `ni` 完整枚举；短语整词仍有界。
    #[test]
    fn nihao_phrase_words_bounded_leading_ni_may_exceed_frozen() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['n', 'i', 'h', 'a', 'o'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let st = session.scheduler.store().get();
        let active = st.active_candidates();
        let phrase_cap = kernel::foundation::decode_policy::candidate_pool_limit(
            false,
            session.scheduler.config().max_candidates,
        );
        let phrase_like = active
            .iter()
            .filter(|c| !(c.consumed_end == 2 && c.text.chars().count() == 1))
            .count();
        let ni_chars = active
            .iter()
            .filter(|c| c.consumed_end == 2 && c.text.chars().count() == 1)
            .count();
        eprintln!(
            "nihao: total={} phrase_like={phrase_like} ni_chars={ni_chars} phrase_cap={phrase_cap}",
            active.len()
        );
        assert!(
            phrase_like <= phrase_cap.max(kernel::protocol::stage::FROZEN_SLOT_COUNT),
            "non-leading-char phrase portion must stay bounded, got {phrase_like}"
        );
        assert!(
            ni_chars > 20,
            "leading ni should surface a real homophone block, got {ni_chars}"
        );
    }

    /// Atomic+Complete：`yi` 活动候选 = 词库 exact 块去重后全量（远超旧 FROZEN=200）。
    #[test]
    fn yi_atomic_enumerates_full_homophone_block() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['y', 'i'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let mut n = 0usize;
        for _ in 0..200 {
            n = session.scheduler.store().get().active_candidates().len();
            if n > 200 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let page_size = session.scheduler.candidate_page_size().max(1);
        let total = session.scheduler.active_candidate_total();
        let pages = total.div_ceil(page_size);
        eprintln!("yi atomic: active={n} total={total} page_size={page_size} pages={pages}");
        assert_eq!(
            n, total,
            "active_candidates must equal candidate_total snapshot"
        );
        assert!(
            n > kernel::protocol::stage::FROZEN_SLOT_COUNT,
            "yi must exceed Phrase FROZEN_SLOT_COUNT={}, got {n}",
            kernel::protocol::stage::FROZEN_SLOT_COUNT
        );
        // Materialized set is stable LexicalEnumerationOrder; first page non-empty.
        let st = session.scheduler.store().get();
        let active = st.active_candidates();
        assert!(!active.is_empty());
        assert_eq!(
            pages,
            total.div_ceil(page_size),
            "page count = ceil(materialized/page_size)"
        );
        // Last global index must be addressable (token / selection lifecycle).
        let last = active.len() - 1;
        assert!(!active[last].text.is_empty());
    }

    #[test]

    fn js_keeps_jieshu_with_userdict() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = Session::new(leak_cb(empty_callbacks()), core::ptr::null_mut());
        // 用户 config 的 init_chinese 可能被 Shift 持久化成 false；测试显式回 Native。
        session
            .scheduler
            .set_input_mode(kernel::protocol::mode::InputMode::Native);
        for c in ['j', 's'] {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        // UI snapshot 由帧提交驱动；等待有界时间，避免把调度延迟误判成候选丢失。
        // 注意：snapshot() 返回 MutexGuard，必须在 sleep 前释放，否则与帧写入互锁。
        let mut all = Vec::new();
        for _ in 0..200 {
            {
                let snap = session.accumulator.snapshot();
                all = snap.candidates.iter().map(|c| c.text.clone()).collect();
            }
            if !all.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let page_size = session.scheduler.candidate_page_size().max(1);
        // 旧逻辑：present_cap = page_size×6（page_size=7 → 42 = 6 页）。
        // 候选池已与 page_size 解耦；js 必须明显超过该旧帽。
        let old_present_cap = page_size.saturating_mul(6).max(40).min(80);
        let pages = all.len().div_ceil(page_size);
        eprintln!(
            "js pool: n={} page_size={} pages≈{} (old ×6 cap={})",
            all.len(),
            page_size,
            pages,
            old_present_cap
        );
        assert!(
            all.len() > old_present_cap,
            "js 不得再被旧 present_cap=page_size×6（{old_present_cap}）截断，实际 {} 条≈{} 页: {:?}",
            all.len(),
            pages,
            &all[..all.len().min(21)]
        );
        assert!(
            kernel::foundation::decode_policy::candidate_pool_limit(
                false,
                session.scheduler.config().max_candidates,
            ) >= 80,
            "非单字池上限须 ≥ 80，不得退回 page_size 耦合"
        );
        let pos = all.iter().position(|t| t == "结束");
        assert!(
            pos.is_some(),
            "js 候选须含「结束」（用户词不得挤掉静态简拼整词）: {:?}",
            &all[..all.len().min(21)]
        );
        let pos = pos.unwrap();
        assert!(
            pos < page_size * 4,
            "「结束」应在前四页内（page_size={page_size}），实际第 {} 位: {:?}",
            pos + 1,
            &all[..all.len().min(page_size * 3)]
        );
    }

    /// 回归：连打 `mianb` 不得重排 preedit（历史 bug：末键被插到倒数第二位，上屏 `miabn`）。
    #[test]
    fn typing_mianb_keeps_preedit_order() {
        if !matches!(
            resolve_lexicon_root(&native_test_config_context()),
            LexiconResolution::Found(_)
        ) {
            eprintln!("SKIP: 词典不可用（AURI_LEXICON_ROOT / 仓库 data/lexicons 均未命中）");
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let type_key = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in ['m', 'i', 'a', 'n', 'b'] {
            type_key(&mut session, c);
        }
        assert_eq!(session.scheduler.store().get().preedit_str(), "mianb");
    }

    /// 回归：逐字相位续打隔音符再续字母，caret 必须跟随尾插（同类错序：`mia` 后打 `'n`）。
    #[test]
    fn typing_apostrophe_then_letter_keeps_preedit_order() {
        if !matches!(
            resolve_lexicon_root(&native_test_config_context()),
            LexiconResolution::Found(_)
        ) {
            eprintln!("SKIP: 词典不可用（AURI_LEXICON_ROOT / 仓库 data/lexicons 均未命中）");
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let type_key = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in ['m', 'i', 'a', '\'', 'n'] {
            type_key(&mut session, c);
        }
        assert_eq!(session.scheduler.store().get().preedit_str(), "mia'n");
    }

    /// 回归（用户报障 `guo`）：单音节段习惯推荐只与 ROW2 **可见页**去重。
    ///
    /// - 偏好字已在 1–5：不重复占建议槽（冻结设计「不重复显示」）。
    /// - 偏好字在词库块里但不在 1–5：必须进入建议区。
    /// 历史 bug 用全量候选去重，单音节块（guo 有 133 条）里的字永远进不了建议区。
    #[test]
    fn guo_habit_preference_only_dedupes_visible_page() {
        if lexicon_unavailable() {
            return;
        }
        struct H(String);
        impl kernel::protocol::stage::SegmentHabitService for H {
            fn record(&self, _k: &str, _s: &str, _n: u64) {}
            fn reorder(&self, _k: &str, _c: &mut Vec<kernel::foundation::candidate::Candidate>) {}
            fn top_surface_scoped(
                &self,
                _scheme: kernel::protocol::mode::InputScheme,
                key: &str,
            ) -> Option<String> {
                (key == "guo").then(|| self.0.clone())
            }
        }

        let _g = lock_host_callbacks();
        let type_guo = |session: &mut Session| {
            for c in ['g', 'u', 'o'] {
                session.accumulator.begin_frame();
                session
                    .scheduler
                    .process_protocol_key(kernel::protocol::event::KeyEvent {
                        key_char: c,
                        keyval: c as u32,
                        key_code: c as u32,
                        modifiers: kernel::protocol::event::KeyModifiers::none(),
                        is_key_release: false,
                    });
                // 真实按键路径在帧渲染前同步发习惯建议；此处同样补上。
                let current = session.scheduler.store().get();
                session
                    .scheduler
                    .sync_post_frame_habit_personalization(&current);
            }
        };

        // 探针会话：确定当前词库下 guo 的可见页与页外同音字。
        let mut probe = native_test_session(leak_cb(empty_callbacks()));
        type_guo(&mut probe);
        let st = probe.scheduler.store().get();
        let page_size = st.page_size().max(1);
        let visible: Vec<String> = st
            .page_candidates()
            .iter()
            .map(|c| c.text.clone())
            .collect();
        let off_page = st
            .active_candidates()
            .get(page_size)
            .map(|c| c.text.clone())
            .expect("guo 词库块应有第 6 个同音字");
        assert!(!visible.is_empty(), "guo 应有可见候选");
        assert!(!visible.contains(&off_page));

        // 1) 偏好字在可见页：不得重复占建议槽。
        let mut on_page_session = native_test_session(leak_cb(empty_callbacks()));
        on_page_session
            .scheduler
            .bind_segment_habit(std::sync::Arc::new(H(visible[0].clone())));
        type_guo(&mut on_page_session);
        on_page_session.dispatch_host_ops_after_frame(1);
        let snap = on_page_session.accumulator.snapshot();
        assert!(
            !snap.suggestions.iter().flatten().any(|s| s == &visible[0]),
            "已在 1–5 的偏好字不得重复占建议槽: {:?}",
            snap.suggestions
        );

        // 2) 偏好字不在可见页：必须进入建议区。
        let mut off_page_session = native_test_session(leak_cb(empty_callbacks()));
        off_page_session
            .scheduler
            .bind_segment_habit(std::sync::Arc::new(H(off_page.clone())));
        type_guo(&mut off_page_session);
        off_page_session.dispatch_host_ops_after_frame(1);
        let snap = off_page_session.accumulator.snapshot();
        assert!(
            snap.suggestions.iter().flatten().any(|s| s == &off_page),
            "页外习惯字应占建议槽（可见页 {:?}）: {:?}",
            visible,
            snap.suggestions
        );
    }

    /// 回归（用户报障）：连续输入 `shenme` 必须给出短语候选（「什么」）。
    #[test]
    fn typing_shenme_shows_phrase_candidates() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let type_key = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in ['s', 'h', 'e', 'n', 'm', 'e'] {
            type_key(&mut session, c);
        }
        let st = session.scheduler.store().get();
        assert_eq!(st.preedit_str(), "shenme");
        assert!(
            st.candidates().iter().any(|x| x.text == "什么"),
            "shenme 候选须含「什么」，got {:?}",
            st.candidates()
                .iter()
                .map(|x| x.text.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn typing_jinguo_and_xian_candidates() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let trie = kernel::foundation::syllables::build_syllable_trie();
        assert_eq!(
            kernel::foundation::syllables::split_syllables(&trie, "jinguo"),
            vec!["jin", "guo"]
        );
        assert_eq!(
            kernel::foundation::syllables::split_syllables(&trie, "xi'an"),
            vec!["xi", "an"]
        );

        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let type_key = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in "jinguo".chars() {
            type_key(&mut session, c);
        }
        let st = session.scheduler.store().get();
        let texts: Vec<&str> = st.candidates().iter().map(|x| x.text.as_str()).collect();
        assert!(
            texts.contains(&"巾帼"),
            "jinguo candidates should contain 巾帼, got: {:?}",
            &texts[..texts.len().min(10)]
        );
        assert!(
            st.char_candidates().is_empty(),
            "jinguo should not degrade to char_candidates"
        );

        let mut session2 = native_test_session(leak_cb(empty_callbacks()));
        for c in "xi'an".chars() {
            type_key(&mut session2, c);
        }
        let st2 = session2.scheduler.store().get();
        let texts2: Vec<&str> = st2.candidates().iter().map(|x| x.text.as_str()).collect();
        assert!(
            !texts2.is_empty() && texts2[0] == "西安",
            "xi'an top candidate should be 西安, got: {:?}",
            &texts2[..texts2.len().min(5)]
        );
        assert!(
            st2.char_candidates().is_empty(),
            "xi'an should not degrade to char_candidates"
        );
    }

    /// 回归（用户报障 jingguan）：FullPhrase 翻页后空格 ≡ Number(1)，
    /// 一次按键直接上屏当前页首候选（曾：页首「精关」→ 冻结「经」→ 提交「经关」）。
    #[test]
    fn paged_space_commits_displayed_page_head() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        let press = |session: &mut Session, c: char| {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        };
        for c in ['j', 'i', 'n', 'g', 'g', 'u', 'a', 'n'] {
            press(&mut session, c);
        }
        press(&mut session, '=');
        press(&mut session, '=');
        let (head, head_span) = {
            let st = session.scheduler.store().get();
            assert_eq!(st.current_page(), 2, "两次 '=' 应到第 3 页");
            let e = st
                .candidates()
                .get(st.current_page() * st.page_size())
                .expect("页首候选存在");
            (e.text.clone(), e.consumed_end)
        };

        press(&mut session, ' ');
        let snap = session.accumulator.snapshot();
        assert_eq!(
            snap.commit.as_deref(),
            Some(head.as_str()),
            "翻页后首次空格须一次上屏页首候选 {head:?}"
        );
        drop(snap);
        let st = session.scheduler.store().get();
        // 空格必须消费页首候选的**整个跨度**（`consumed_end`），而不是它的一部分：
        //   - 页首为全长候选 ⇒ 组合清空；
        //   - 页首为前缀候选（真词阶梯/首字档）⇒ 行内冻结，残部恰为 span 之后的部分。
        // 曾报障：页首「精关」却冻结「经」后提交成「经关」（消费了错误跨度）。
        // 此处按跨度断言，不再假设页首一定是全长候选。
        let expected_residual = &"jingguan"[head_span.min("jingguan".len())..];
        assert_eq!(
            st.preedit_str(),
            expected_residual,
            "翻页后空格必须消费页首候选 {head:?} 的整个跨度 span={head_span}，\
             残部应为 {expected_residual:?}"
        );
        assert!(
            !st.is_per_char_selecting(),
            "提交后不得退化为逐字相位，got preedit={:?}",
            st.preedit_str()
        );
    }

    /// 回归：`ce'ao`（无整词的多音节切分）→ 空格锁定首字后，第二音节逐字相位翻页（`=`）必须消费按键并保留候选窗，
    /// 不得透传出全角「＝」。
    #[test]
    fn per_char_second_syllable_page_turn_keeps_candidates() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        // 合成夹具：直接进入逐字相位。真实词库现在有覆盖 `ce'ao` 整串的「测奥」，
        // 逐字相位不再由输入本身触发，故此处不再依赖词表内容。
        session
            .scheduler
            .store()
            .set(Arc::new(per_char_state("ce'ao", &["ce", "ao"])));
        let before_space = session.scheduler.store().get();
        assert!(
            before_space.is_per_char_selecting() || !before_space.char_candidates().is_empty(),
            "合成状态应收窄为首音节单字/逐字相位"
        );
        drop(before_space);
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: ' ',
                    keyval: 0x0020,
                    key_code: 0x0020,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                }),
            "逐字相位空格必须消费"
        );
        let after_space = session.scheduler.store().get();
        assert!(
            after_space.is_per_char_selecting(),
            "空格锁定首字后应仍在逐字相位（第二音节）"
        );
        assert!(
            !after_space.char_candidates().is_empty(),
            "第二音节须有单字候选"
        );
        assert!(
            after_space.candidates().is_empty(),
            "逐字相位 phrase candidates 应为空（翻页须走 char_candidates）"
        );
        let snap_after_space = session.accumulator.snapshot();
        // 宿主自行分页：帧里发**全量**候选（IBus 据 num/page_size 计算页数、
        // 画出 ▲/▼），不再由 Runtime 切成单页。
        assert_eq!(
            snap_after_space.candidates.len(),
            after_space.char_candidates().len(),
            "帧应携带全量逐字候选，分页交由宿主"
        );
        // snapshot guard 持帧锁至作用域结束；后续 begin_frame / process 需要同一把锁，
        // 不显式释放会自锁死（strace：测试线程 futex 自等，值 2）。
        drop(snap_after_space);
        let pages = after_space.total_pages();
        if pages < 2 {
            eprintln!("SKIP: ao 单字候选不足两页（page_size 过大）");
            return;
        }
        session.accumulator.begin_frame();
        let consumed = session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: '=',
                keyval: b'=' as u32,
                key_code: b'=' as u32,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            });
        assert!(consumed, "`=` 翻页必须消费，不得透传");
        let after_page = session.scheduler.store().get();
        assert_eq!(after_page.current_page(), 1);
        assert!(after_page.is_per_char_selecting());
        let snap = session.accumulator.snapshot();
        assert!(
            !snap.candidates.is_empty(),
            "翻页后帧候选不得为空（候选窗消失 / 出「＝」回归）"
        );
        assert!(
            !snap
                .commit
                .as_deref()
                .is_some_and(|c| c.contains('＝') || c.contains('=')),
            "翻页不得提交等号，got commit={:?}",
            snap.commit
        );
    }

    /// 回归：逐字选择相位下 ABI `select_candidate`（鼠标点击候选窗 / 触摸 / 无数字键前端）
    /// 必须消费并锁定单字；不得在空 `candidates` 上索引导致恒 false。
    #[test]
    fn per_char_select_candidate_consumes_char_candidates() {
        use kernel::protocol::segment::{Span, SpanSource};
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        // 合成夹具：直接构造逐字相位（真实词库可能已覆盖整串，输入不再必然进入该相位）。
        session
            .scheduler
            .store()
            .set(Arc::new(per_char_state("ce'ao", &["ce", "ao"])));
        let st = session.scheduler.store().get();
        assert!(st.is_per_char_selecting(), "合成状态应处于逐字选择相位");
        assert!(!st.char_candidates().is_empty(), "逐字相位单字候选不得为空");
        assert!(st.candidates().is_empty(), "逐字相位短语候选应为空");
        let first = st.char_candidates()[0].text.clone();
        drop(st);
        // 模拟鼠标点击候选窗第 0 项：与 ABI handler 相同入口
        // （candidate_selected_impl → CoreEvent::Command(SelectCandidate)）。
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                    index: 0
                })),
            "逐字选择相位下 select_candidate 必须消费（回归：恒返回 false）"
        );
        let after_first = session.scheduler.store().get();
        assert_eq!(
            after_first.accumulated_chars,
            vec![first.clone()],
            "首字应被锁定到 accumulated_chars"
        );
        assert_eq!(
            after_first.remaining_syllables,
            vec!["ao".to_string()],
            "剩余音节队列应推进到 ao"
        );
        assert!(
            after_first
                .segment_model
                .constraints
                .iter()
                .any(|c| c.span == Span::new(0, 2) && c.source == SpanSource::UserSelection),
            "首音节 ce 的冻结 span 必须为 [0,2)（不得被 `'` 顶偏），got {:?}",
            after_first
                .segment_model
                .constraints
                .iter()
                .map(|c| c.span)
                .collect::<Vec<_>>()
        );
        assert!(
            !after_first.char_candidates().is_empty(),
            "锁定首字后应立即投影第二音节单字候选"
        );
        let second = after_first.char_candidates()[0].text.clone();
        drop(after_first);
        // 第二个音节是最后一段：选择后 assembled 提交并退出逐字相位。
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                    index: 0
                })),
            "第二音节 select_candidate 必须消费"
        );
        let after_second = session.scheduler.store().get();
        assert!(
            !after_second.is_per_char_selecting(),
            "全部音节锁定后应退出逐字相位"
        );
        assert!(after_second.preedit.is_empty(), "提交后 preedit 必须清空");
        drop(after_second);
        let snap = session.accumulator.snapshot();
        let expected = format!("{first}{second}");
        assert_eq!(
            snap.commit.as_deref(),
            Some(expected.as_str()),
            "逐字选择应提交 assembled 文本"
        );
        drop(snap);
    }

    #[test]
    fn incremental_aini_does_not_emit_zini_correction() {
        use kernel::protocol::event::KeyEvent;
        use kernel::protocol::event::KeyModifiers;
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-aini-correction-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n[pinyin]\ncorrection_enabled = true\nfuzzy_enabled = true\n",
        )
        .unwrap();
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(paths.clone()),
        );
        for c in "aini".chars() {
            session.accumulator.begin_frame();
            session.scheduler.process_protocol_key(KeyEvent {
                key_char: c,
                keyval: c as u32,
                key_code: c as u32,
                modifiers: KeyModifiers::none(),
                is_key_release: false,
            });
        }
        let snap = session.accumulator.snapshot();
        let texts: Vec<&str> = snap.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts.first().copied(), Some("爱你"), "{texts:?}");
        for unwanted in ["自拟", "子女", "紫泥", "滋腻", "害你", "在你", "爱您"] {
            assert!(
                !texts.contains(&unwanted),
                "增量输入 aini 不得缓存自动纠错，实际: {texts:?}"
            );
        }
        assert!(
            snap.candidates.iter().all(|candidate| {
                candidate.source != kernel::foundation::candidate::CandidateSource::Correction
            }),
            "精确输入 aini 不得出现 Correction 候选: {:?}",
            snap.candidates
                .iter()
                .map(|c| (c.text.clone(), c.source))
                .collect::<Vec<_>>()
        );

        // 同一配置下 Fuzzy f-h 仍必须工作：funan → 湖南。
        let funan_session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(paths),
        );
        for c in "funan".chars() {
            funan_session.accumulator.begin_frame();
            funan_session.scheduler.process_protocol_key(KeyEvent {
                key_char: c,
                keyval: c as u32,
                key_code: c as u32,
                modifiers: KeyModifiers::none(),
                is_key_release: false,
            });
        }
        let funan_snap = funan_session.accumulator.snapshot();
        assert!(
            funan_snap.candidates.iter().any(|c| c.text == "湖南"),
            "f-h Fuzzy 必须保留湖南: {:?}",
            funan_snap
                .candidates
                .iter()
                .map(|c| c.text.clone())
                .collect::<Vec<_>>()
        );
    }

    /// 现场回归（用户实机操作）：输入 `xiangmendou` → **按数字键**依次选 祥/门/陡。
    ///
    /// 丙方案：第一次明确选择就落库（微软拼音 / Mozc / 搜狗一致），不再需要"打两遍"。
    /// 分段提交的单字（祥/门）不入库，只学最终拼接的整词。
    #[test]
    fn digit_flow_records_word_in_history_and_survives_restart() {
        use kernel::protocol::event::KeyEvent;
        use kernel::protocol::event::KeyModifiers;

        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-learn-digit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n[userdict]\nlearning_enabled = true\n",
        )
        .unwrap();
        let wal_path = paths.userdict_dir.join("WAL.ldb");
        let mirror_path = paths.userdict_dir.join("userdict.txt");
        let typed = "xiangmendou";

        let new_session = || {
            Session::new_with_config_context(
                leak_cb(empty_callbacks()),
                core::ptr::null_mut(),
                ConfigContext::open_with(paths.clone()),
            )
        };
        let type_input = |session: &mut Session| {
            for c in typed.chars() {
                session.accumulator.begin_frame();
                assert!(
                    session.scheduler.process_protocol_key(KeyEvent {
                        key_char: c,
                        keyval: c as u32,
                        key_code: c as u32,
                        modifiers: KeyModifiers::none(),
                        is_key_release: false,
                    }),
                    "键入 {c} 应被消费"
                );
            }
        };
        let candidate_texts = |session: &Session| -> Vec<String> {
            session
                .scheduler
                .store()
                .get()
                .active_candidates()
                .iter()
                .map(|candidate| candidate.text.clone())
                .collect()
        };
        // 用户视角：翻到目标页，记住这一页的「第几个」，按键选择。
        let page_of = |session: &Session, word: &str| -> Option<(usize, usize)> {
            let state = session.scheduler.store().get();
            let global = state
                .active_candidates()
                .iter()
                .position(|candidate| candidate.text == word)?;
            let page_size = state.page_size().max(1);
            Some((global / page_size, global % page_size))
        };
        let select_at = |session: &mut Session, (target_page, local): (usize, usize)| -> String {
            let current = session.scheduler.store().get().current_page();
            let mut cur = current;
            while cur < target_page {
                session.scheduler.flip_page(1);
                cur += 1;
            }
            while cur > target_page {
                session.scheduler.flip_page(-1);
                cur -= 1;
            }
            // 必须走**真实数字键**：现场用户是按 1..9 选词，走 `process_protocol_key`；
            // 早先这条用例用 `Command::SelectCandidate`（点击路径），漏掉了按键路径
            // 完全不学习的缺陷。
            session.accumulator.begin_frame();
            let key_char = char::from_digit(local as u32 + 1, 10).expect("digit");
            assert!(
                session.scheduler.process_protocol_key(KeyEvent {
                    key_char,
                    keyval: 0x0031 + local as u32,
                    key_code: 0x0031 + local as u32,
                    modifiers: KeyModifiers::none(),
                    is_key_release: false,
                }),
                "数字键 {key_char} 应被消费"
            );
            session
                .accumulator
                .snapshot()
                .commit
                .clone()
                .unwrap_or_default()
        };

        let mut session = new_session();
        // 用户逐字找到 祥/门/陡（翻页 + 数字键），提交两次：
        // 单次历史不足以进入 History tier（HISTORY_MIN_COMMIT_COUNT=2）。
        for _ in 0..2 {
            type_input(&mut session);
            let mut committed = String::new();
            for word in ["祥", "门", "陡"] {
                let slot = page_of(&session, word).unwrap_or_else(|| {
                    panic!(
                        "候选里应有「{word}」，前 12 条: {:?}",
                        candidate_texts(&session)
                            .iter()
                            .take(12)
                            .collect::<Vec<_>>()
                    )
                });
                committed.push_str(&select_at(&mut session, slot));
            }
            assert_eq!(committed, "祥门陡", "按键逐字选择提交文本");
        }

        // 造词进输入历史，不自动写用户词典。
        let history_path = paths.input_history_dir.join("history.bin");
        for _ in 0..400 {
            if std::fs::read(&history_path).is_ok_and(|raw| {
                raw.windows("祥门陡".len())
                    .any(|w| w == "祥门陡".as_bytes())
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let history = std::fs::read(&history_path).unwrap_or_default();
        assert!(
            history
                .windows("祥门陡".len())
                .any(|w| w == "祥门陡".as_bytes()),
            "造词必须写入输入历史: {history:?}"
        );
        let mirror = std::fs::read_to_string(&mirror_path).unwrap_or_default();
        assert!(
            !mirror.contains("\t祥门陡\t"),
            "造词不得自动写入用户词典，镜像: {mirror:?}"
        );
        let wal = std::fs::read(&wal_path).unwrap_or_default();
        assert!(
            !wal.windows("祥门陡".len())
                .any(|w| w == "祥门陡".as_bytes()),
            "造词不得写用户词典 WAL"
        );

        // 重启后仍能从输入历史召回。
        drop(session);
        let mut restarted = new_session();
        type_input(&mut restarted);
        let recalled = candidate_texts(&restarted);
        // P3-C：History 不再是硬 Tier；只要求同键历史仍被召回，不再要求抢占首槽。
        assert!(
            recalled.iter().any(|text| text == "祥门陡"),
            "重启后同一拼音下历史词必须可召回，实际: {:?}",
            recalled.iter().take(12).collect::<Vec<_>>()
        );
        drop(restarted);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 空闲 `@`：前文是中文/空白/无观察时立即上屏（不做邮箱内容猜测）。
    #[test]
    fn idle_at_for_mention_still_commits_immediately() {
        use kernel::protocol::event::KeyEvent;
        use kernel::protocol::event::KeyModifiers;

        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-email-mention-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n",
        )
        .unwrap();

        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(paths.clone()),
        );
        session.apply_surrounding_observation("说：".into(), 6, 6);
        session.accumulator.begin_frame();
        assert!(session.scheduler.process_protocol_key(KeyEvent {
            key_char: '@',
            keyval: 0x40,
            key_code: 0x40,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }));
        assert_eq!(
            session.accumulator.snapshot().commit.as_deref(),
            Some("@"),
            "前文是中文时 `@` 必须立即上屏（@某人）"
        );

        drop(session);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tmp_probe_nihao() {
        use kernel::protocol::event::KeyEvent;
        use kernel::protocol::event::KeyModifiers;
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-probe-nihao-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n",
        )
        .unwrap();
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(paths.clone()),
        );
        for c in "nihao".chars().chain(std::iter::once(' ')) {
            session.accumulator.begin_frame();
            let consumed = session.scheduler.process_protocol_key(KeyEvent {
                key_char: c,
                keyval: c as u32,
                key_code: c as u32,
                modifiers: KeyModifiers::none(),
                is_key_release: false,
            });
            let st = session.scheduler.store().get();
            println!(
                "PROBE key={c:?} consumed={consumed} preedit={:?} cands={:?} commit={:?}",
                st.preedit_str(),
                st.active_candidates()
                    .iter()
                    .take(3)
                    .map(|x| x.text.clone())
                    .collect::<Vec<_>>(),
                session.accumulator.snapshot().commit
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 回归：短语模式点击「前缀候选」（CommitClause）不得无条件 `present.clear`——
    /// 提交前缀后，剩余未输入的拼音必须保留在输入条继续编辑（§4.5 Clause-commit；
    /// 与数字键/Space 同一 `space_action` Auth 分类路径），后续候选重新解码呈现。
    ///
    /// 构造态直接复现 CommitClause 相位：raw=ceshiy 全拼不可切分（残部 y），
    /// Slot0=「测试」consumed_end=5 → space_action → CommitClause{5}。
    #[test]
    fn phrase_select_candidate_prefix_clause_keeps_residual() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let mut st = CompositionState::new();
        st.preedit = "ceshiy".chars().collect();
        st.epoch = 7;
        let st = st.with_candidates(vec![CandidateEntry::new("测试", 1, 0)
            .with_consumed_end(5)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        session.scheduler.store().set(Arc::new(st));
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                    index: 0
                })),
            "CommitClause 前缀候选点击必须消费"
        );
        let after = session.scheduler.store().get();
        assert_eq!(
            after.preedit_str(),
            "y",
            "残部音节必须保留继续编辑（回归：被无条件清除）"
        );
        assert_eq!(
            after.committed_clauses,
            vec!["测试".to_string()],
            "已提交前缀必须计入 committed_clauses（最终学习锚）"
        );
        assert_eq!(
            after.learning_raw_anchor, "ceshiy",
            "learning_raw_anchor 必须记录原始输入（Clause-commit 保留）"
        );
        assert_eq!(
            after.context.as_ref(),
            &["测试".to_string()],
            "已提交前缀必须追加 SessionContext"
        );
        assert_eq!(after.epoch, 8, "Clause-commit → CoreEpoch +1");
        assert_eq!(
            after.revision, 1,
            "Clause-commit → CompositionRevision +1（冻结意图表）"
        );
        assert!(
            !after.is_per_char_selecting(),
            "Clause-commit 后仍为短语模式（不进入逐字相位）"
        );
        drop(after);
        let snap = session.accumulator.snapshot();
        assert_eq!(
            snap.commit.as_deref(),
            Some("测试"),
            "点击前缀候选须提交该短语"
        );
        // 行内呈现契约（composition.rs `confirmed_han`，本地提交 84d9214）：
        // 分段上屏后组合区仍把该子句留在未覆盖拼音前面，配合宿主按 Cause=IM 重选，
        // 因此帧 preedit 是「测试y」而不是只剩「y」（回归：曾直接 present.clear 隐藏输入条）。
        assert_eq!(
            snap.preedit.as_deref(),
            Some("测试y"),
            "帧必须保留残部 preedit 且行内保留已确认子句（回归：present.clear 隐藏输入条）"
        );
        drop(snap);
    }

    /// 现代工业标准（Path B 行内冻结）：短语模式点击「前缀局部确认候选」
    /// 输入 jiangsushengkunshanshiyushanzhen，选中「江苏省」（consumed_end=12）
    /// 残部 kunshanshiyushanzhen 具闭合音节，触发 FreezeSpan：
    /// 1. 不向宿主提前提交（snap.commit == None）
    /// 2. 行内显示「江苏省kunshanshiyushanzhen」
    /// 3. accumulated_chars 记为 ["江苏省"]
    /// 4. 残部拼音继续重解码并在候选窗提供后续短语候选
    #[test]
    fn phrase_select_candidate_prefix_frozen_span_keeps_inline_residual() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let mut st = CompositionState::new();
        st.preedit = "jiangsushengkunshanshiyushanzhen".chars().collect();
        st.epoch = 7;
        let st = st.with_candidates(vec![CandidateEntry::new("江苏省", 1, 0)
            .with_consumed_end(12)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        session.scheduler.store().set(Arc::new(st));
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                    index: 0
                })),
            "FreezeSpan 前缀候选点击必须消费"
        );
        let after = session.scheduler.store().get();
        assert_eq!(
            after.accumulated_chars,
            vec!["江苏省".to_string()],
            "选中的前缀短语必须记入 accumulated_chars"
        );
        assert_eq!(
            after.learning_raw_anchor, "jiangsushengkunshanshiyushanzhen",
            "learning_raw_anchor 必须记录原始输入"
        );
        drop(after);
        let snap = session.accumulator.snapshot();
        assert_eq!(
            snap.commit.as_deref(),
            None,
            "行内冻结模式严禁提前向宿主发送提交"
        );
        assert_eq!(
            snap.preedit.as_deref(),
            Some("江苏省kun'shan'shi'yu'shan'zhen"),
            "帧呈现必须展示「冻结短语 + 带音节分隔的残部拼音」"
        );
        drop(snap);

        // 5. 模拟用户按翻页键（PageDown / 下一页）
        session.accumulator.begin_frame();
        assert!(session.scheduler.flip_page(1), "翻页必须成功消费");
        let snap2 = session.accumulator.snapshot();
        assert_eq!(
            snap2.preedit.as_deref(),
            Some("江苏省kun'shan'shi'yushanzhen"),
            "翻页后 Preedit 必须依然展示「冻结短语 + 残部拼音」；残部可无逐音节撇号"
        );
        drop(snap2);
    }

    /// 数字键选中长句里的前缀词后，没盖住的拼音必须还能继续组。
    #[test]
    fn digit_select_hunan_keeps_changsha_composing() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let raw = "hunanshengchangshashi";
        for ch in raw.chars() {
            assert!(
                session.scheduler.process_protocol_key(proto_key(
                    ch,
                    ch as u32,
                    kernel::protocol::event::KeyModifiers::none(),
                    false,
                )),
                "字母 {ch} 应进入组合"
            );
        }
        let before = session.scheduler.store().get();
        let pos = before
            .candidates()
            .iter()
            .position(|c| c.text == "湖南省")
            .expect("湖南省 应在候选里");
        // 数字键按当前页槽位选词：先翻到「湖南省」所在页再选。
        // lexicons-v20261218 / model-4m-v2.3.0 快照：pos=5、页大小 5
        // （第二页首槽，数字 '1'）。
        let page_size = before.page_size();
        let page = pos / page_size;
        let slot = pos % page_size;
        let digit = (slot as u8 + b'1') as char;
        drop(before);
        for _ in 0..page {
            session.accumulator.begin_frame();
            assert!(session.scheduler.flip_page(1), "翻页必须成功消费");
        }
        session.accumulator.begin_frame();
        let consumed = session.scheduler.on_core_event(CoreEvent::Key(proto_key(
            digit,
            digit as u32,
            kernel::protocol::event::KeyModifiers::none(),
            false,
        )));
        assert!(consumed, "数字 {digit} 必须选中湖南省");
        let after = session.scheduler.store().get();
        let shown: Vec<String> = after
            .candidates()
            .iter()
            .take(8)
            .map(|c| format!("{}:{}", c.text, c.consumed_end))
            .collect();
        assert!(
            after.preedit_str().contains("changshashi"),
            "changshashi 必须留在组合里，实际 preedit={}",
            after.preedit_str()
        );
        assert_eq!(after.display_preedit_str(), "湖南省chang'sha'shi");
        assert_eq!(after.accumulated_chars, vec!["湖南省".to_string()]);
        assert!(
            after.candidates().iter().any(|c| c.text == "长沙市"),
            "残部必须还能出候选，实际 {shown:?}"
        );
        drop(after);
        let snap = session.accumulator.snapshot();
        assert!(
            snap.commit.is_none(),
            "选前缀不应结束组合，实际提交了 {:?}",
            snap.commit
        );
        assert!(!snap.clear_requested, "选前缀不得清掉组合");
        assert_eq!(snap.preedit.as_deref(), Some("湖南省chang'sha'shi"));
        assert!(
            snap.candidates.iter().any(|c| c.text == "长沙市"),
            "帧里要带着长沙的候选"
        );
    }

    /// 焦点在「湖南省」且残部 `changshashi` 可闭合 → 空格走**行内冻结**：
    /// 不向宿主提交（整句一次提交），组合与残部候选都保留。
    ///
    /// 产品语义（2026-10-29 确认）：维持"行内冻结、整句一次提交"，
    /// 因此这里断言 `commit == None`，而不是旧版的"立即上屏前缀"。
    #[test]
    fn space_on_focused_hunan_freezes_inline_and_keeps_changsha_composing() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        // 合成夹具：不依赖词库是否恰好把「湖南省」排在第几页。
        let mut st = CompositionState::new();
        st.mode = InputMode::Native;
        st.preedit = "hunanshengchangshashi".chars().collect();
        st.epoch = 7;
        st.caret = kernel::protocol::event::CaretPosition::new(
            kernel::protocol::event::CaretCoordinateSpace::PinyinSyllable,
            st.preedit.len(),
        );
        let st = st
            .with_candidates(vec![
                CandidateEntry::new("湖南省长沙市", 1, 0)
                    .with_consumed_end(21)
                    .with_word_count(2),
                CandidateEntry::new("湖南省", 1, 1)
                    .with_consumed_end(10)
                    .with_word_count(1)
                    .with_multi_char_word(true),
            ])
            .with_candidate_selection(Some((1, 2)));
        session.scheduler.store().set(Arc::new(st));
        session.accumulator.begin_frame();
        assert!(session.scheduler.process_protocol_key(proto_key(
            ' ',
            0x0020,
            kernel::protocol::event::KeyModifiers::none(),
            false
        )));
        let after = session.scheduler.store().get();
        assert!(
            after.preedit_str().contains("changshashi"),
            "空格后 changshashi 必须仍在组合里，实际 preedit={}",
            after.preedit_str()
        );
        assert_eq!(
            after.accumulated_chars,
            vec!["湖南省".to_string()],
            "行内冻结须把「湖南省」记为已确认前缀"
        );
        assert!(
            after.display_preedit_str().starts_with("湖南省"),
            "行内显示须包含冻结前缀，实际 {:?}",
            after.display_preedit_str()
        );
        let shown: Vec<String> = after
            .candidates()
            .iter()
            .take(6)
            .map(|c| c.text.clone())
            .collect();
        assert!(!shown.is_empty(), "残部仍须有候选（否则输入条会只剩拼音）");
        drop(after);
        let snap = session.accumulator.snapshot();
        assert!(
            snap.commit.is_none(),
            "行内冻结不得向宿主提前提交，实际 {:?}",
            snap.commit
        );
        assert!(!snap.clear_requested, "残部还在时不得把组合清掉");
        assert!(
            snap.preedit.as_deref().unwrap_or("").contains("chang"),
            "帧里应留下长沙的拼音，实际 {:?}",
            snap.preedit
        );
    }

    /// 回归对照：全量覆盖候选点击仍为最终提交——提交后组合清空（保持既有语义）。
    #[test]
    fn phrase_select_candidate_full_cover_still_commits_and_clears() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let mut st = CompositionState::new();
        st.preedit = "nihao".chars().collect();
        st.epoch = 3;
        let st = st.with_candidates(vec![CandidateEntry::new("你好", 1, 0)
            .with_consumed_end(5)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        session.scheduler.store().set(Arc::new(st));
        session.accumulator.begin_frame();
        assert!(
            session
                .scheduler
                .on_core_event(CoreEvent::Command(CommandEvent::SelectCandidate {
                    index: 0
                })),
            "全量覆盖候选点击必须消费"
        );
        let after = session.scheduler.store().get();
        assert!(after.preedit.is_empty(), "最终提交后 preedit 必须清空");
        assert!(
            after.committed_clauses.is_empty(),
            "最终提交清空 clause 记账"
        );
        drop(after);
        let snap = session.accumulator.snapshot();
        assert_eq!(snap.commit.as_deref(), Some("你好"));
        assert_eq!(
            snap.preedit, None,
            "全量提交后帧不得保留 preedit（组合结束）"
        );
        drop(snap);
    }

    #[test]
    fn focus_out_discards_field_observations_and_unissued_h() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        seed_field_observations(&mut session);
        queue_delete(&mut session, 11);
        session.scheduler.focus_out();
        session.discard_field_integrity();
        assert!(session.scheduler.store().get().preedit.is_empty());
        assert_eq!(session.scheduler.store().get().preedit_str(), "");
        assert_eq!(session.host.surrounding_text, None);
        assert_eq!(session.host.content_type, None);
        assert_eq!(session.host.caret_bounds, None);
        assert_eq!(session.host.change_cause, None);
        assert_eq!(session.host.selection, None);
        assert_eq!(session.host.candidate_action, None);
        assert!(!session.document_observation_is_echo());
        assert_eq!(session.host.caps[0], 5);
        assert_eq!(session.host.cap_revision, 2);
        assert_eq!(session.host.available, Some(true));
        assert_eq!(session.host.repeat_info, Some((30, 400)));
        assert_eq!(session.context_generation, 9);
        assert!(!session.accept_event_id(7));
        assert_eq!(session.scheduler.pending_host_op_count(), 0);
        assert_eq!(session.host_cmd.in_flight_count(), 0);
        let snap = session.scheduler.context_snapshot().expect("mirror");
        assert!(snap.text.surrounding_before.is_empty());
        assert!(snap.text.surrounding_after.is_empty());
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert!(!session.scheduler.reconciliation_required());
    }

    #[test]
    fn publish_ibus_caps_enables_composition_caret() {
        use kernel::foundation::decode_policy::{
            cursor_move_disposition, CapSupport, CursorMoveConfig, CursorMoveDisposition,
        };
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        session.publish_platform_caps(CapabilitySnapshot::from_abi_levels(&IBUS_DEFAULT_LEVELS, 1));
        let caps = session.scheduler.composition_editing_caps();
        assert_eq!(caps.composition_editing, CapSupport::Supported);
        assert_eq!(caps.composition_cursor, CapSupport::Supported);
        assert_eq!(
            cursor_move_disposition(caps, CursorMoveConfig::ConsumeNoOp),
            CursorMoveDisposition::Relocate
        );
    }

    #[test]
    fn ime_disable_focus_out_revokes_composition_no_commit() {
        use kernel::protocol::segment::{Span, SpanSource};
        let _g = lock_host_callbacks();
        reset_ready();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let mut st = composing_state();
        st.accumulated_chars = vec!["快".into()];
        st.segment_model = st
            .segment_model
            .freeze(Span::new(0, 2), SpanSource::UserSelection);
        session.scheduler.store().set(Arc::new(st));
        // §31A IMEDisable / deactivate → same Revoke as FocusOut.
        session.scheduler.focus_out();
        let after = session.scheduler.store().get();
        assert!(after.preedit.is_empty());
        assert!(after.accumulated_chars.is_empty());
        assert!(after.segment_model.constraints.is_empty());
    }

    #[test]
    fn focus_out_discards_inflight_h_without_timeout_fail_closed() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        queue_delete(&mut session, 11);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        let issued = session.scheduler.host_op_issued_at().expect("submitted");
        session.scheduler.focus_out();
        session.discard_field_integrity();
        assert!(session.scheduler.host_op_issued_at().is_none());
        assert_eq!(session.host_cmd.in_flight_count(), 0);
        session
            .scheduler
            .tick_reconciliation_at(issued + HOST_OP_TIMEOUT_MS);
        assert!(!session.scheduler.reconciliation_required());
        assert_eq!(session.scheduler.store().get().preedit_str(), "");
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn focus_out_flushes_previous_h_then_discards_binding() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        session.scheduler.store().set(Arc::new(composing_state()));
        queue_delete(&mut session, 11);
        session.dispatch_host_ops_after_frame(1);
        session.scheduler.focus_out();
        session.discard_field_integrity();
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_H_SERIAL.load(Ordering::SeqCst), 11);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(session.scheduler.store().get().preedit_str(), "");
    }

    #[test]
    fn reset_discards_field_observations_and_pending_h() {
        let _g = lock_host_callbacks();
        reset_ready();
        let mut cb = empty_callbacks();
        cb.delete_surrounding = Some(fake_delete);
        let mut session = native_test_session(leak_cb(cb));
        seed_field_observations(&mut session);
        queue_delete(&mut session, 11);
        let _ = session.scheduler.on_core_event(CoreEvent::Command(
            kernel::protocol::event::CommandEvent::Clear,
        ));
        session.discard_field_integrity();
        assert_eq!(session.host.surrounding_text, None);
        assert_eq!(session.host.content_type, None);
        assert_eq!(session.scheduler.pending_host_op_count(), 0);
        session.dispatch_host_ops_after_frame(1);
        assert_eq!(DELETE_COUNT.load(Ordering::SeqCst), 0);
        assert_eq!(session.host.caps[0], 5);
        assert_eq!(session.host.available, Some(true));
    }

    #[test]
    fn profile_overlay_is_injected_and_reload_applies() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\npunct_width = 0\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Half
        );
        assert_eq!(
            session.scheduler.config().user_dict_path.as_deref(),
            Some(paths.userdict_dir.to_string_lossy().as_ref())
        );
        assert!(session.scheduler.config_epoch() >= 1);
        assert_eq!(session.scheduler.output_epoch(), 1);

        std::fs::write(&paths.config_file, "[ui]\npunct_width = 1\n").unwrap();
        session.reload_config();
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Full
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn page_size_and_scheme_apply_from_overlay() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-page-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        // ① 未写 [ui].page_size → 引擎唯一默认值直达 CompositionState。
        std::fs::write(&paths.config_file, "[pinyin]\nscheme = 1\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert_eq!(
            session.scheduler.config().page_size,
            kernel::protocol::config::DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            session.scheduler.store().get().page_size(),
            kernel::protocol::config::DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            session.scheduler.current_input_scheme(),
            kernel::protocol::mode::InputScheme::Shuangpin
        );

        // ② ADR-0011 三行面板钉死 ROW2 每页 5 条；[ui].page_size 是历史覆盖键，
        // 必须被接受但不改变 store/呈现页容量。
        std::fs::write(
            &paths.config_file,
            "[ui]\npage_size = 3\n[pinyin]\nscheme = 0\n",
        )
        .unwrap();
        session.reload_config();
        assert_eq!(
            session.scheduler.config().page_size,
            kernel::protocol::config::DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            session.scheduler.store().get().page_size(),
            kernel::protocol::config::DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            session.scheduler.candidate_page_size(),
            kernel::protocol::config::DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            session.scheduler.current_input_scheme(),
            kernel::protocol::mode::InputScheme::FullPinyin
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shuangpin_scheme_overlay_is_applied() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-xiaohe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[pinyin]\nscheme = 1\nshuangpin_scheme = 5\n",
        )
        .unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert_eq!(
            session.scheduler.current_input_scheme(),
            kernel::protocol::mode::InputScheme::Shuangpin
        );
        assert_eq!(
            session.scheduler.config().shuangpin_scheme,
            kernel::protocol::mode::ShuangpinScheme::Xiaohe
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn init_chinese_false_starts_direct_and_paints_mode() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-init-en-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = false\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(!session.scheduler.config().init_chinese);
        assert!(session.scheduler.store().get().is_direct());
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_DIRECT
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn init_chinese_reload_applies_when_idle_not_when_composing() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-init-reload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = true\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(session.scheduler.store().get().is_native());

        session.scheduler.store().set(Arc::new(composing_state()));
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = false\n").unwrap();
        session.reload_config();
        assert!(!session.scheduler.config().init_chinese);
        assert!(
            session.scheduler.store().get().is_native(),
            "live composition must not be rewritten by init_chinese"
        );

        session
            .scheduler
            .store()
            .set(Arc::new(CompositionState::new()));
        session.scheduler.apply_init_input_mode();
        assert!(session.scheduler.store().get().is_direct());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apply_init_input_mode_restores_idle_native() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        assert!(session.scheduler.config().init_chinese);
        let _ = session.scheduler.set_input_mode(InputMode::Direct);
        assert!(session.scheduler.store().get().is_direct());
        session.scheduler.apply_init_input_mode();
        assert!(session.scheduler.store().get().is_native());
    }

    /// P2 IBus 路径抽检：Session（与 ibus-auritype 同管线）+ 真词库 + inbox 导入 +
    /// `size_penalty` 开/关 + 精确同键 promote。自绘面板无 LookupTable，故在此验候选序。
    #[test]
    fn ibus_path_userdict_f1_and_promote_smoke() {
        if lexicon_unavailable() {
            return;
        }
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-ibus-userdict-smoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("userdict")).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };

        // 1k fixture（若缺失则合成头词 + 垫条）
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/decoder/tests/fixtures/game.userdict.1k.tsv");
        // 精确同键 promote 探针（拼音可音节化；与 §5.9 金标同形）
        let mut inbox_body = String::from("xiangmendou\t祥门陡\t500\n");
        if fixture.is_file() {
            inbox_body.push_str(&std::fs::read_to_string(&fixture).unwrap());
        } else {
            for i in 0..999 {
                inbox_body.push_str(&format!("smokepad{i}\t垫{i}\t100\n"));
            }
        }
        std::fs::write(paths.userdict_dir.join("inbox.tsv"), &inbox_body).unwrap();
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n[userdict]\nsize_penalty = true\nlearning_enabled = true\n",
        )
        .unwrap();

        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(
            session.scheduler.config().user_dict_size_penalty,
            "TOML size_penalty=true 须注入 CoreConfig"
        );
        // set_user_dict_path 异步抽干 inbox → 轮询等待
        let inbox = paths.userdict_dir.join("inbox.tsv");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while inbox.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!inbox.exists(), "Session 打开后须在数秒内抽干 inbox");

        // 异步 absorb 可能略晚于删 inbox；轮询到 promote 生效
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let (top, top5) = loop {
            session.scheduler.reset();
            for c in "xiangmendou".chars() {
                session.accumulator.begin_frame();
                session
                    .scheduler
                    .process_protocol_key(kernel::protocol::event::KeyEvent {
                        key_char: c,
                        keyval: c as u32,
                        key_code: c as u32,
                        modifiers: kernel::protocol::event::KeyModifiers::none(),
                        is_key_release: false,
                    });
            }
            let st = session.scheduler.store().get();
            let top5: Vec<String> = st
                .candidates()
                .iter()
                .take(5)
                .map(|c| c.text.clone())
                .collect();
            let top = top5.first().cloned();
            if top.as_deref() == Some("祥门陡") || std::time::Instant::now() >= deadline {
                break (top, top5);
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        };
        assert_eq!(
            top.as_deref(),
            Some("祥门陡"),
            "精确同键 promote 须置顶（F1 开），实际 top5={top5:?}"
        );

        // 关惩罚并 reload：配置翻转；静态「他」仍可用
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n[userdict]\nsize_penalty = false\nlearning_enabled = true\n",
        )
        .unwrap();
        session.reload_config();
        assert!(
            !session.scheduler.config().user_dict_size_penalty,
            "size_penalty=false 须热更新"
        );

        session.scheduler.reset();
        for c in "ta".chars() {
            session.accumulator.begin_frame();
            session
                .scheduler
                .process_protocol_key(kernel::protocol::event::KeyEvent {
                    key_char: c,
                    keyval: c as u32,
                    key_code: c as u32,
                    modifiers: kernel::protocol::event::KeyModifiers::none(),
                    is_key_release: false,
                });
        }
        let st = session.scheduler.store().get();
        assert!(
            st.candidates().iter().any(|c| c.text == "他"),
            "满用户库关惩罚后静态「他」仍须可达 top={:?}",
            st.candidates()
                .iter()
                .take(5)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn per_app_init_chinese_reload_revises_baseline_not_toggle() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-per-app-init-reload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = false\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(session.scheduler.store().get().is_direct());
        session
            .scheduler
            .set_mode_scope(kernel::runtime::mode_memory::ModeScope::PerApp);
        session
            .scheduler
            .set_raw_app_identity_parts(None, Some("code".into()), None, None);
        let _ = session.scheduler.focus_in();
        assert!(session.scheduler.store().get().is_direct());

        session.toggle_input_mode();
        assert!(session.scheduler.store().get().is_native());
        assert!(!session.scheduler.config().init_chinese);

        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = true\n").unwrap();
        session.reload_config();
        assert!(session.scheduler.config().init_chinese);
        // Explicit toggle on the focused app must survive the preference reload.
        assert!(session.scheduler.store().get().is_native());

        let _ = session.scheduler.focus_out();
        session
            .scheduler
            .set_raw_app_identity_parts(None, Some("wechat".into()), None, None);
        let _ = session.scheduler.focus_in();
        assert!(
            session.scheduler.store().get().is_native(),
            "apps that only inherited the old Direct baseline should follow init_chinese=true"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn toggle_input_mode_while_stashing_paints_direct() {
        let _g = lock_host_callbacks();
        let mut session = native_test_session(leak_cb(empty_callbacks()));
        assert!(session.scheduler.store().get().is_native());
        session.scheduler.set_stashing(true);
        session.toggle_input_mode();
        assert!(
            session.scheduler.store().get().is_direct(),
            "panel ToggleInputMode must not be swallowed by FocusOut stash"
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_DIRECT
            );
        }
    }

    #[test]
    fn toggle_input_mode_does_not_rewrite_init_chinese() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-init-chinese-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = true\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(session.scheduler.config().init_chinese);
        assert!(session.scheduler.store().get().is_native());
        session.toggle_input_mode();
        assert!(session.scheduler.store().get().is_direct());
        assert!(
            session.scheduler.config().init_chinese,
            "Shift/面板切换只影响当前会话，不得改写 init_chinese"
        );
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(
            text.contains("init_chinese") && text.contains("true"),
            "user config 必须保持 init_chinese=true: {text}"
        );
        // 切换输入法/激活时重新采用配置文件默认值。
        session.scheduler.apply_init_input_mode();
        assert!(session.scheduler.store().get().is_native());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn per_app_toggle_does_not_rewrite_init_chinese() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-per-app-init-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\ninit_chinese = false\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert!(session.scheduler.store().get().is_direct());
        session
            .scheduler
            .set_mode_scope(kernel::runtime::mode_memory::ModeScope::PerApp);
        session.toggle_input_mode();
        assert!(session.scheduler.store().get().is_native());
        assert!(!session.scheduler.config().init_chinese);
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(
            text.contains("init_chinese") && text.contains("false"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn toggle_input_mode_letter_is_host_passthrough() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-mode-letter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\ninit_chinese = true\npunct_width = 0\n",
        )
        .unwrap();
        let ctx = ConfigContext::open_with(paths);
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        session.toggle_input_mode();
        assert!(session.scheduler.store().get().is_direct());
        let consumed = session
            .scheduler
            .process_protocol_key(kernel::protocol::event::KeyEvent {
                key_char: 'a',
                keyval: 0x0061,
                key_code: 0x0061,
                modifiers: kernel::protocol::event::KeyModifiers::none(),
                is_key_release: false,
            });
        let after = session.scheduler.store().get();
        assert!(
            !consumed && after.is_direct() && after.preedit.is_empty(),
            "Direct half-width letter must pass through; consumed={consumed} mode={:?} preedit={:?}",
            after.mode,
            after.preedit_str()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn toggle_punct_width_paints_full_width_bit_and_persists() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-width-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\npunct_width = 0\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(frame.mode & AURI_MODE_FULL_WIDTH, 0);
        }
        session.toggle_punct_width();
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Full
        );
        assert!(
            session.scheduler.store().get().is_native(),
            "TogglePunctWidth must not write InputMode"
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_ne!(frame.mode & AURI_MODE_FULL_WIDTH, 0);
            assert_ne!(frame.mode & AURI_MODE_NATIVE, 0);
            assert_eq!(frame.mode & AURI_MODE_DIRECT, 0);
        }
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("punct_width = 1"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn toggle_output_script_paints_traditional_bit_and_persists() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-script-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_eq!(frame.mode & AURI_MODE_TRADITIONAL, 0);
        }
        session.toggle_output_script();
        assert_eq!(
            session.scheduler.config().output.output_script,
            kernel::protocol::config::OutputScript::Traditional
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_ne!(frame.mode & AURI_MODE_TRADITIONAL, 0);
        }
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("output_script"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn traditional_mode_converts_commit_at_abi_boundary() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-script-convert-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        let ctx = ConfigContext::open_with(paths);
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        session.toggle_output_script();
        session.accumulator.begin_frame();
        session.accumulator.send_commit("中国".into(), 1);
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_ne!(frame.mode & AURI_MODE_TRADITIONAL, 0);
            assert!(!frame.commit.is_null());
            let commit = crate::frame::read_auri_string(&(*frame.commit).text);
            assert_eq!(commit.as_deref(), Some("中國"));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shift_space_toggles_punct_width_paints_and_persists() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-shift-space-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(&paths.config_file, "[ui]\npunct_width = 0\n").unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        let before_w = session.scheduler.config().output.punct_width;
        let before_s = session.scheduler.config().output.output_script;
        let shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::none()
        };
        // Shift Down arms mode-tap; Space with Shift must toggle width and disarm.
        assert!(!session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: '\0',
            keyval: 0xFFE1,
            key_code: 0xFFE1,
            modifiers: shift,
            is_key_release: false,
        })));
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ' ',
            keyval: 0x0020,
            key_code: 0x0020,
            modifiers: shift,
            is_key_release: false,
        })));
        session.persist_output_policy_if_changed(before_w, before_s);
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Full
        );
        let before_w = session.scheduler.config().output.punct_width;
        let before_s = session.scheduler.config().output.output_script;
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ' ',
            keyval: 0x0020,
            key_code: 0x0020,
            modifiers: shift,
            is_key_release: true,
        })));
        session.persist_output_policy_if_changed(before_w, before_s);
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Full,
            "KeyRelease must not toggle a second time"
        );
        // Shift Up after Space must not ToggleInputMode (disarmed by Space).
        let mode_before = session.scheduler.store().get().mode;
        assert!(!session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: '\0',
            keyval: 0xFFE1,
            key_code: 0xFFE1,
            modifiers: KeyModifiers::none(),
            is_key_release: true,
        })));
        assert_eq!(
            session.scheduler.store().get().mode,
            mode_before,
            "Shift+Space must not also toggle InputMode"
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_ne!(frame.mode & AURI_MODE_FULL_WIDTH, 0);
        }
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("punct_width = 1"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rebound_ctrl_comma_toggles_punct_width_not_ctrl_period() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-rebind-comma-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        std::fs::write(
            &paths.config_file,
            "[ui]\npunct_width = 0\n[hotkeys]\npunct_width = \"ctrl+comma\"\n",
        )
        .unwrap();
        let ctx = ConfigContext::open_with(paths.clone());
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        assert_eq!(session.scheduler.config().hotkey_punct_width, "ctrl+comma");
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::none()
        };
        let before = session.scheduler.config().output.punct_width;
        let _ = session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: '.',
            keyval: 0x002E,
            key_code: 0x002E,
            modifiers: ctrl,
            is_key_release: false,
        }));
        assert_eq!(
            session.scheduler.config().output.punct_width,
            before,
            "old Ctrl+. must not toggle after rebind"
        );
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ',',
            keyval: 0x002C,
            key_code: 0x002C,
            modifiers: ctrl,
            is_key_release: false,
        })));
        assert_eq!(
            session.scheduler.config().output.punct_width,
            kernel::protocol::config::PunctWidth::Full
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ctrl_shift_f_toggles_output_script_paints_and_persists() {
        let _g = lock_host_callbacks();
        let root = std::env::temp_dir().join(format!(
            "auri-session-ctrl-shift-f-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = auri_config::ProfilePaths {
            config_file: root.join("config.toml"),
            userdict_dir: root.join("userdict"),
            segment_habit_dir: root.join("segment_habit"),
            input_history_dir: root.join("input_history"),
            system_template: root.join("missing-system.toml"),
        };
        let ctx = ConfigContext::open_with(paths.clone());
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ctx,
        );
        let before_w = session.scheduler.config().output.punct_width;
        let before_s = session.scheduler.config().output.output_script;
        let mods = KeyModifiers {
            ctrl: true,
            shift: true,
            ..KeyModifiers::none()
        };
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: 'f',
            keyval: 0x0066,
            key_code: 0x0066,
            modifiers: mods,
            is_key_release: false,
        })));
        session.persist_output_policy_if_changed(before_w, before_s);
        assert_eq!(
            session.scheduler.config().output.output_script,
            kernel::protocol::config::OutputScript::Traditional
        );
        let before_w = session.scheduler.config().output.punct_width;
        let before_s = session.scheduler.config().output.output_script;
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: 'f',
            keyval: 0x0066,
            key_code: 0x0066,
            modifiers: mods,
            is_key_release: true,
        })));
        session.persist_output_policy_if_changed(before_w, before_s);
        assert_eq!(
            session.scheduler.config().output.output_script,
            kernel::protocol::config::OutputScript::Traditional,
            "KeyRelease must not toggle a second time"
        );
        session.accumulator.begin_frame();
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_CONSUMED, 1);
            assert_ne!(frame.mode & AURI_MODE_TRADITIONAL, 0);
        }
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(text.contains("output_script"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ctrl_f_without_shift_does_not_toggle_output_script() {
        let _g = lock_host_callbacks();
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(auri_config::ProfilePaths {
                config_file: std::env::temp_dir()
                    .join(format!("auri-ctrl-f-{}.toml", std::process::id())),
                userdict_dir: std::env::temp_dir().join("auri-ctrl-f-ud"),
                segment_habit_dir: std::env::temp_dir().join("auri-seg-habit"),
                input_history_dir: std::env::temp_dir().join("auri-input-hist"),
                system_template: std::env::temp_dir().join("auri-ctrl-f-missing.toml"),
            }),
        );
        let _ = session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: 'f',
            keyval: 0x0066,
            key_code: 0x0066,
            modifiers: KeyModifiers {
                ctrl: true,
                ..KeyModifiers::none()
            },
            is_key_release: false,
        }));
        assert_eq!(
            session.scheduler.config().output.output_script,
            kernel::protocol::config::OutputScript::Simplified
        );
    }

    /// Direct 模式下全角 ASCII 不适用：字母与标点透传宿主，不提交全角形式。
    #[test]
    fn direct_full_width_config_does_not_commit_fullwidth_ascii() {
        let _g = lock_host_callbacks();
        let mut session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(auri_config::ProfilePaths {
                config_file: std::env::temp_dir()
                    .join(format!("auri-direct-width-{}.toml", std::process::id())),
                userdict_dir: std::env::temp_dir().join("auri-direct-width-ud"),
                segment_habit_dir: std::env::temp_dir().join("auri-seg-habit"),
                input_history_dir: std::env::temp_dir().join("auri-input-hist"),
                system_template: std::env::temp_dir().join("auri-direct-width-missing.toml"),
            }),
        );
        let mut cfg = session.scheduler.config();
        cfg.output.punct_width = kernel::protocol::config::PunctWidth::Full;
        let _ = session.scheduler.set_config(cfg);
        let _ = session.scheduler.set_input_mode(InputMode::Direct);
        session.accumulator.begin_frame();
        // Direct 下字母透传，不提交全角 ａ
        let consumed = session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: 'a',
            keyval: 0x61,
            key_code: 0x61,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }));
        assert!(!consumed, "Direct 下字母应透传宿主");
        assert_eq!(session.accumulator.snapshot().commit.as_deref(), None);
        session.accumulator.begin_frame();
        // Direct 下标点透传，不提交全角 ，
        let consumed = session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ',',
            keyval: 0x2c,
            key_code: 0x2c,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }));
        assert!(!consumed, "Direct 下标点应透传宿主");
        assert_eq!(session.accumulator.snapshot().commit.as_deref(), None);
        // 帧上 Direct 不带 FULL_WIDTH 位
        unsafe {
            let frame = &*session.render_current(AURI_DISPO_PASSED_THROUGH, 1);
            assert_eq!(
                frame.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
                AURI_MODE_DIRECT
            );
            assert_eq!(frame.mode & AURI_MODE_FULL_WIDTH, 0);
        }
    }

    #[test]
    fn native_composing_comma_commits_fullwidth_punct() {
        let _g = lock_host_callbacks();
        let session = Session::new_with_config_context(
            leak_cb(empty_callbacks()),
            core::ptr::null_mut(),
            ConfigContext::open_with(auri_config::ProfilePaths {
                config_file: std::env::temp_dir()
                    .join(format!("auri-compose-comma-{}.toml", std::process::id())),
                userdict_dir: std::env::temp_dir().join("auri-compose-comma-ud"),
                segment_habit_dir: std::env::temp_dir().join("auri-seg-habit"),
                input_history_dir: std::env::temp_dir().join("auri-input-hist"),
                system_template: std::env::temp_dir().join("auri-compose-comma-missing.toml"),
            }),
        );
        for ch in ['n', 'i'] {
            session.accumulator.begin_frame();
            assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
                key_char: ch,
                keyval: ch as u32,
                key_code: ch as u32,
                modifiers: KeyModifiers::none(),
                is_key_release: false,
            })));
        }
        assert_eq!(
            session.scheduler.store().get().preedit_str(),
            "ni",
            "letters must still be in composition before comma"
        );
        session.accumulator.begin_frame();
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ',',
            keyval: 0x2c,
            key_code: 0x2c,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        })));
        let committed = session.accumulator.snapshot().commit.clone();
        assert!(
            committed.as_deref().is_some_and(|t| t.ends_with('，')),
            "composing comma must commit full-width punct, got {committed:?}"
        );
    }

    /// 回归：Native 空闲全角标点提交必须走事务纪律——CoreEpoch(state.epoch) 与
    /// CompositionGeneration 同步递增（identity-temporal：Commit 后新组合 →
    /// composition_generation++），不得裸 commit_text 绕过事务管道。
    #[test]
    fn native_idle_fullwidth_punct_advances_epoch_and_composition_generation() {
        let _g = lock_host_callbacks();
        let session = native_test_session(leak_cb(empty_callbacks()));
        let epoch0 = session.scheduler.store().get().epoch;
        let gen0 = session.scheduler.composition_generation().as_u64();

        session.accumulator.begin_frame();
        assert!(session.scheduler.on_core_event(CoreEvent::Key(KeyEvent {
            key_char: ',',
            keyval: 0x2c,
            key_code: 0x2c,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        })));

        assert_eq!(
            session.scheduler.store().get().epoch,
            epoch0 + 1,
            "Native 空闲全角标点提交后 CoreEpoch(state.epoch) 必须递增"
        );
        assert!(
            session.scheduler.composition_generation().as_u64() > gen0,
            "Native 空闲全角标点提交后 CompositionGeneration 必须递增"
        );
    }
}
