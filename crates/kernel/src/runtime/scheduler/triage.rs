//! Scheduler sub-module: Event Triage & Key Interceptors (Caps Lock, Shift Tap, Hotkeys, Mode Switches).

use super::*;

impl Scheduler {
    pub(super) fn mode_switch_blocked(&self) -> bool {
        self.store.get().password_mode || self.effective_policy().suppresses_ime_engagement()
    }

    /// ContextObserved: write \(L\) into KeyboardContext. This is the only
    /// lamp fact; Scheduler MUST NOT keep a parallel bool / Atomic.
    pub(super) fn publish_keyboard_caps(&self, caps_on: bool) {
        let prev = self.context_mirror.lock().unwrap().last_known().cloned();
        if prev.as_ref().and_then(|s| s.keyboard.lock_keys.caps_lock) == Some(caps_on) {
            return;
        }
        let epoch = ContextEpoch(
            prev.as_ref()
                .map(|s| s.epoch.0.saturating_add(1))
                .unwrap_or(1),
        );
        let focus = prev
            .as_ref()
            .map(|s| s.focus_generation)
            .unwrap_or_else(|| self.current_focus_generation());
        let freshness = prev
            .as_ref()
            .map(|s| s.freshness)
            .unwrap_or(ContextFreshness::Fresh);
        let host = prev.as_ref().map(|s| s.host.clone()).unwrap_or_default();
        let text = prev.as_ref().map(|s| s.text.clone()).unwrap_or_default();
        let mut keyboard = prev
            .as_ref()
            .map(|s| s.keyboard.clone())
            .unwrap_or_else(KeyboardContext::default);
        keyboard.lock_keys.caps_lock = Some(caps_on);
        let mut snap = ContextSnapshot::new(epoch, focus, 0, freshness, host, text);
        snap.keyboard = keyboard;
        self.update_context(snap);
    }

    /// Publish a lamp held back by the Caps flush. The flush frame keeps the
    /// pre-toggle lamp (the confirmed prefix was composed while L=0); the new
    /// lamp belongs to Caps release / the next key.
    pub(super) fn publish_pending_caps_lamp(&self) {
        match self.caps_lamp_pending.swap(0, Ordering::AcqRel) {
            1 => self.publish_keyboard_caps(true),
            2 => self.publish_keyboard_caps(false),
            _ => {}
        }
    }

    /// Sample this event's LOCK bit into KeyboardContext (0006 P1).
    /// Caps key LOCK is pre-toggle — do not publish it (0006 §8).
    pub(super) fn observe_lamp_from_key(&self, k: &ProtocolKey) {
        if caps_overlay::is_caps_key(k.keyval) {
            return;
        }
        // A lost Caps release must not strand the pending lamp. The logical
        // post-toggle value from the press is authoritative for this key.
        if self.caps_lamp_pending.load(Ordering::Acquire) != 0 {
            self.publish_pending_caps_lamp();
            return;
        }
        self.publish_keyboard_caps(k.modifiers.caps_lock);
    }

    /// Overlay (D1) from PolicyEvaluator after KeyboardContext was published.
    /// Caps key: overlay is undefined on this event's LOCK (0006 §8).
    pub(super) fn overlay_from_key(&self, k: &ProtocolKey) -> bool {
        if self.mode_switch_blocked() || caps_overlay::is_caps_key(k.keyval) {
            return false;
        }
        self.effective_policy().latin_overlay_active()
    }

    pub(super) fn reset_ephemeral_key_machines(&self) {
        self.shift_click_armed.store(false, Ordering::Release);
        self.shift_armed_generation.store(0, Ordering::Release);
        self.pending_tap_deadline.store(0, Ordering::Release);
        self.consuming_double_tap.store(false, Ordering::Release);
        self.shift_down_held.store(false, Ordering::Release);
        self.shift_held_generation.store(0, Ordering::Release);
        self.caps_down_held.store(false, Ordering::Release);
        self.caps_held_generation.store(0, Ordering::Release);
        self.caps_lamp_pending.store(0, Ordering::Release);
        self.consumed_key_lifecycle.lock().unwrap().clear_all();
    }

    pub(super) fn apply_lifecycle_cancel(&self, arm_keysym: u32, now: u64) {
        self.disarm_shift_tap();
        self.drop_ghost_if_any();
        let output = reduce_cancel(&self.store.get());
        self.publish_mode_switch(output);
        let epoch = self.store.get().epoch;
        self.cancel_in_flight_ai(epoch);
        self.consumed_key_lifecycle
            .lock()
            .unwrap()
            .arm(arm_keysym, now);
    }

    /// SEM-KEY-LIFECYCLE + A9 Ctrl+C / Native Esc cancel arm.
    ///
    /// Matched armed keysyms stay Consumed (no-op) until KeyRelease / Focus /
    /// failsafe. Unrelated keys do not disarm while TTL is live.
    pub(super) fn intercept_consumed_key_lifecycle(&self, k: &ProtocolKey) -> Option<bool> {
        let now = now_ms();
        {
            let mut life = self.consumed_key_lifecycle.lock().unwrap();
            if let Some(consumed) = life.intercept_key(k.keyval, k.is_key_release, now) {
                return Some(consumed);
            }
        }
        if k.is_key_release {
            return None;
        }

        // A9: composing Ctrl+C → cancel + arm XK_c
        if k.modifiers.ctrl
            && !k.modifiers.alt
            && !k.modifiers.super_key
            && ConsumedKeyLifecycle::normalize_suppress_keysym(k.keyval) == XK_C
        {
            let state = self.store.get();
            if !state.preedit.is_empty() {
                self.apply_lifecycle_cancel(XK_C, now);
                return Some(true);
            }
            return None;
        }

        // Native Esc cancel → arm XK_Escape (Direct Esc stays mode-hotkey path)
        let is_esc = k.keyval == XK_ESCAPE || k.key_char == '\u{001b}';
        if is_esc {
            let state = self.store.get();
            if state.is_native()
                && (!state.preedit.is_empty()
                    || !state.candidates().is_empty()
                    || has_active_composition(&state))
            {
                self.apply_lifecycle_cancel(XK_ESCAPE, now);
                return Some(true);
            }
        }
        None
    }

    pub(super) fn disarm_shift_tap(&self) {
        self.shift_click_armed.store(false, Ordering::Release);
        self.shift_armed_generation.store(0, Ordering::Release);
        self.pending_tap_deadline.store(0, Ordering::Release);
        self.consuming_double_tap.store(false, Ordering::Release);
    }

    /// Caps first press while composing: commit the confirmed prefix
    /// (`accumulated_chars`) and drop the unconfirmed pinyin tail.
    pub(super) fn apply_caps_flush(&self) {
        self.drop_ghost_if_any();
        let output = reduce_caps_flush(&self.store.get());
        self.publish_mode_switch(output);
    }

    pub(super) fn overlay_commit_glyph(&self, text: &str) {
        self.drop_ghost_if_any();
        let state = self.store.get();
        if has_active_composition(&state) {
            self.publish_mode_switch(reduce_cancel(&state));
        }
        let current = self.store.get();
        self.commit_text(text, &current);
    }

    /// Caps Lock key: always PassedThrough. First press edge flushes the
    /// composition: confirmed prefix commits, unconfirmed pinyin tail drops.
    pub(super) fn intercept_caps_key(&self, k: &ProtocolKey) -> Option<bool> {
        if !caps_overlay::is_caps_key(k.keyval) {
            return None;
        }
        self.disarm_shift_tap();
        let g = self.current_focus.load(Ordering::Relaxed);
        if k.is_key_release {
            self.caps_down_held.store(false, Ordering::Release);
            self.publish_pending_caps_lamp();
            return Some(false);
        }
        let is_repeat = self.caps_down_held.load(Ordering::Acquire)
            && self.caps_held_generation.load(Ordering::Acquire) == g;
        if is_repeat {
            return Some(false);
        }
        self.caps_down_held.store(true, Ordering::Release);
        self.caps_held_generation.store(g, Ordering::Release);
        // Event LOCK is pre-toggle (0006 §8). Publish post-toggle \(L\) into
        // KeyboardContext (ContextObserved) so PolicyEvaluator sees the lamp
        // for a following panel ToggleInputMode that has no LOCK bit.
        let now_on = !k.modifiers.caps_lock;
        if self.mode_switch_blocked() {
            self.publish_keyboard_caps(now_on);
            return Some(false);
        }
        let state = self.store.get();
        if state.is_native() && has_active_composition(&state) {
            // Confirmed prefix = chars the user already picked (per-char /
            // frozen prefix). Committing Chinese on the same frame that paints
            // the new Caps badge would violate INV-24, so keep this frame on
            // the old lamp and publish the new one on release.
            let has_confirmed = !state.accumulated_chars.is_empty();
            if has_confirmed {
                self.caps_lamp_pending
                    .store(if now_on { 1 } else { 2 }, Ordering::Release);
            } else {
                self.publish_keyboard_caps(now_on);
            }
            self.apply_caps_flush();
        } else {
            self.publish_keyboard_caps(now_on);
        }
        Some(false)
    }

    /// Overlay printable is PassedThrough (host owns repeat). CtrlK PT.
    /// Native composition / full-width / digit-select do not run.
    pub(super) fn intercept_latin_overlay(&self, k: &ProtocolKey) -> Option<bool> {
        if k.is_key_release || k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key {
            return None;
        }
        if self.mode_switch_blocked() {
            return None;
        }
        let overlay = self.overlay_from_key(k);
        if overlay {
            self.disarm_shift_tap();
            self.drop_ghost_if_any();
            if caps_overlay::is_shift_key(k.keyval) {
                return Some(false);
            }
            if caps_overlay::is_ctrlk(k.keyval, k.key_char) {
                return Some(false);
            }
            if caps_overlay::overlay_glyph(true, k.modifiers.shift, k.keyval, k.key_char).is_some()
            {
                // Printable Overlay (letter/digit/punct): PassedThrough, no IME
                // Commit. Consume+Commit lets Wayland/IBus keep auto-repeating
                // after release (8888… until the next key). Host/XKB owns xor
                // case and repeat. Routing still skips pinyin / full-width /
                // digit-as-candidate because we return before FactTransition.
                return Some(false);
            }
            return None;
        }

        // L=0 Native：Shift+字母由组合吸收（空组合开英文词，拼音中保留大写并
        // 走小写解码）。不提交、不切换模式。解除 Shift 点按武装，避免松手后被
        // 当成单击切到 Direct；这里不能只覆盖“空组合/拉丁词”，否则拼音中
        // Shift+字母会在松手时误触模式切换。
        let state = self.store.get();
        if state.is_native() && k.modifiers.shift && caps_overlay::is_latin_letter(k.key_char) {
            self.disarm_shift_tap();
            return None;
        }
        None
    }

    /// 时间驱动的到期决议（`advance` 调用；幂等）：
    /// - 突发模式（连击）到期 → 结束突发（清 consuming_double_tap），不 toggle；
    /// - 否则 pending Single Tap 到期 → 确认 Single Tap（toggle）。
    /// 返回 true 表示发生了模式切换。
    pub(super) fn resolve_single_tap_if_due(&self, now: u64) -> bool {
        if self.consuming_double_tap.load(Ordering::Acquire) {
            let deadline = self.pending_tap_deadline.load(Ordering::Acquire);
            if deadline != 0 && now >= deadline {
                // 连击静默超时 → 结束突发，不 toggle
                self.disarm_shift_tap();
            }
            return false;
        }
        let deadline = self.pending_tap_deadline.load(Ordering::Acquire);
        if deadline == 0 || now < deadline {
            return false;
        }
        self.pending_tap_deadline.store(0, Ordering::Release);
        self.apply_toggle_input_mode()
    }

    /// 事件驱动的 pending Shift Tap 决议（在 `observe_lamp_from_key` 之前执行，
    /// 用上一事件的 L 状态决议，避免当前事件 L=1 阻断 toggle）。
    /// - 突发模式（consuming_double_tap）：
    ///     * 静默超时（deadline 到期）→ 惰性解除突发（宿主无定时器也不卡死）
    ///     * 非 Shift 键按下 → 结束突发（不 toggle）
    /// - Double Tap（窗口内第二个 Shift DOWN）：进入突发，透传宿主
    /// - Single Tap（窗口内其他键 / 到期）：执行 toggle，继续处理当前事件
    pub(super) fn resolve_pending_tap(&self, k: &ProtocolKey) -> bool {
        let now = now_ms();
        // 突发模式：惰性超时或非 Shift 键按下 → 解除突发后按当前按键继续决议
        if self.consuming_double_tap.load(Ordering::Acquire) {
            let deadline = self.pending_tap_deadline.load(Ordering::Acquire);
            if deadline != 0 && now >= deadline {
                // 连击静默超时：宿主未调用 advance() 时，必须由下一事件惰性解除——
                // 否则突发永不退出，后续 Shift 单击全被当连击透传，切换永久失效。
                self.disarm_shift_tap();
            } else if !k.is_key_release && !caps_overlay::is_shift_key(k.keyval) {
                self.disarm_shift_tap();
            } else {
                // 仍在连击窗口内 → 透传宿主
                return false;
            }
        }
        let deadline = self.pending_tap_deadline.load(Ordering::Acquire);
        if deadline == 0 {
            return false;
        }
        // 第二个 Shift DOWN 在窗口内 → Double Tap：进入突发，透传宿主
        if caps_overlay::is_shift_key(k.keyval) && !k.is_key_release && now < deadline {
            // 先解除单击臂与 deadline（disarm 会顺带清零 consuming_double_tap），
            // 再置 consuming_double_tap 标记突发——顺序不能反，否则标记被抹掉。
            self.disarm_shift_tap();
            self.consuming_double_tap.store(true, Ordering::Release);
            // 突发初始窗口：Shift UP 时续期；宿主无定时器时由下一事件惰性过期
            self.pending_tap_deadline
                .store(now + DOUBLE_TAP_WINDOW_MS, Ordering::Release);
            return false; // 透传第二个 Shift DOWN，宿主收到完整双击
        }
        if now >= deadline {
            // 到期 → Single Tap（时间驱动决议）
            self.resolve_single_tap_if_due(now);
        } else if !k.is_key_release && !caps_overlay::is_shift_key(k.keyval) {
            // 任意其他键按下（非 Shift，窗口内）→ Single Tap 确认
            self.pending_tap_deadline.store(0, Ordering::Release);
            self.apply_toggle_input_mode();
        }
        // 仍在窗口内且非决议事件（其他键 KeyRelease 等）→ 透传
        false
    }

    pub(super) fn intercept_mode_hotkeys(&self, k: &ProtocolKey) -> Option<bool> {
        // ── 突发（Double Tap 第二击及后续连击）：透传宿主，不武装，不切换 ──
        if self.consuming_double_tap.load(Ordering::Acquire) && caps_overlay::is_shift_key(k.keyval)
        {
            if k.is_key_release {
                // 每次 Shift UP 重置突发结束 deadline（连击期间持续透传，不 toggle）
                self.pending_tap_deadline
                    .store(now_ms() + DOUBLE_TAP_WINDOW_MS, Ordering::Release);
            }
            return Some(false);
        }

        if self.mode_switch_blocked() {
            if caps_overlay::is_shift_key(k.keyval) {
                self.disarm_shift_tap();
            }
            return None;
        }
        if caps_overlay::is_shift_key(k.keyval) {
            // L from EffectivePolicy (KeyboardContext), not the event bit.
            if !self.effective_policy().input_mode_toggle_allowed {
                self.disarm_shift_tap();
                self.shift_down_held.store(false, Ordering::Release);
                return Some(false);
            }
            let g = self.current_focus.load(Ordering::Relaxed);
            if !k.is_key_release {
                let is_repeat = self.shift_down_held.load(Ordering::Acquire)
                    && self.shift_held_generation.load(Ordering::Acquire) == g;
                if is_repeat {
                    return Some(false);
                }
                self.shift_down_held.store(true, Ordering::Release);
                self.shift_held_generation.store(g, Ordering::Release);
                self.shift_click_armed.store(true, Ordering::Release);
                self.shift_armed_generation.store(g, Ordering::Release);
                return Some(false);
            }
            self.shift_down_held.store(false, Ordering::Release);
            let armed = self.shift_click_armed.swap(false, Ordering::AcqRel);
            let armed_g = self.shift_armed_generation.swap(0, Ordering::AcqRel);
            if armed && armed_g == g {
                // 延迟确认：设 deadline，事件或定时器到期后决议
                self.pending_tap_deadline
                    .store(now_ms() + DOUBLE_TAP_WINDOW_MS, Ordering::Release);
            }
            return Some(false);
        }
        if !k.is_key_release {
            self.disarm_shift_tap();
        }
        None
    }

    /// `[hotkeys]` 全/半、简/繁。按下切换，抬起只消费。空绑定视为关闭。
    pub(super) fn intercept_command_hotkeys(&self, k: &ProtocolKey) -> Option<bool> {
        if self.mode_switch_blocked() || self.store.get().is_direct() {
            return None;
        }
        let (punct_spec, script_spec) = {
            let cfg = self.config.read().unwrap();
            (
                cfg.hotkey_punct_width.clone(),
                cfg.hotkey_output_script.clone(),
            )
        };
        let kind = command_hotkey(
            k.key_char,
            k.keyval,
            k.modifiers.ctrl,
            k.modifiers.alt,
            k.modifiers.shift,
            k.modifiers.super_key,
            &punct_spec,
            &script_spec,
        )?;
        if k.is_key_release {
            // IBus 对已吞噬键再送 KeyRelease；不呈现会交出空 I 帧把候选窗藏掉。
            self.present_current_candidate_page(UpdateFlag::FullRefresh);
            return Some(true);
        }
        let consumed = match kind {
            CommandHotkey::TogglePunctWidth => self.apply_toggle_punct_width(),
            CommandHotkey::ToggleOutputScript => self.apply_toggle_output_script(),
        };
        self.present_current_candidate_page(UpdateFlag::FullRefresh);
        Some(consumed)
    }

    /// PageUp/PageDown always; extra pairs from `[ui]` (`-`/`=`, `,`/`.`, `[`/`]`).
    /// Rewrite physical keys into `FlipCandidatePage` without re-decoding.
    pub(super) fn intercept_page_turn(&self, k: &ProtocolKey) -> Option<bool> {
        if k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key {
            return None;
        }
        let state = self.store.get();
        if state.password_mode
            || self.effective_policy().suppresses_ime_engagement()
            || state.active_candidates().is_empty()
        {
            return None;
        }
        // PerCharSelecting 不是 Composition/Conversion，但仍有可翻页候选窗。
        if !state.is_composing() && !state.is_per_char_selecting() {
            return None;
        }
        let cfg = self.config.read().unwrap();
        let delta = page_turn_delta(
            k.key_char,
            k.keyval,
            &cfg.page_prev_keys,
            &cfg.page_next_keys,
        )?;
        drop(cfg);
        if k.is_key_release {
            // IBus 对已吞噬键再送 KeyRelease。只消费、不呈现会交出空 I 帧，
            // 前端按全量替换把刚翻开的候选窗藏掉；数字键仍能上屏。
            self.present_current_candidate_page(UpdateFlag::FullRefresh);
            return Some(true);
        }
        Some(self.flip_page(delta))
    }

    /// Shift+←/→ 移动当前转换段，不记成 Shift 单击。
    ///
    /// 裸方向键仍是候选焦点。单独按下并释放 Shift 才切换中英。
    pub(super) fn intercept_segment_chord(&self, k: &ProtocolKey) -> Option<bool> {
        if k.is_key_release
            || !k.modifiers.shift
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
        {
            return None;
        }
        let dir: isize = match k.keyval {
            crate::runtime::keyval::XK_LEFT => -1,
            crate::runtime::keyval::XK_RIGHT => 1,
            _ => return None,
        };
        let state = self.store.get();
        if state.preedit.is_empty()
            || state.password_mode
            || self.effective_policy().suppresses_ime_engagement()
            || (state.is_per_char_selecting() && !state.segment_adjusted)
        {
            return None;
        }
        let raw = state.preedit_str();
        let mut bounds = Vec::new();
        let mut acc = 0usize;
        for syl in self.split_syllables(&raw) {
            acc += syl.len();
            bounds.push(acc);
        }
        // 整段切不出音节（如 jiangsussheng）时不能停在串尾：按字符移动光标，才能改错拼。
        if bounds.last().copied() != Some(raw.len()) {
            return Some(self.nudge_caret_by_char(dir));
        }
        // 从光标所在字节起跳，不从 segment_end 起跳。删掉中间字母后 segment_end
        // 被清成 0，若把它当成串尾，Shift+→ 不会把 she|n 移到 shen|，下一键又插回缺口。
        let caret_chars = state.caret.offset.min(raw.chars().count());
        let current: usize = raw.chars().take(caret_chars).map(|c| c.len_utf8()).sum();
        let next = if dir < 0 {
            bounds
                .iter()
                .rev()
                .copied()
                .find(|b| *b < current && *b > 0)
        } else {
            bounds.iter().copied().find(|b| *b > current)
        };
        let Some(next) = next else {
            return Some(true);
        };
        let mut next_state = (*state).clone();
        next_state.candidate.set_candidate_selection(None);
        next_state.candidate.set_current_page(0);
        // 光标跟到这一段的音节边界。segment_end 只改候选范围，不改 caret 时
        // 组合区插入点仍停在串尾。
        let caret_chars = raw[..next].chars().count();
        next_state.caret = crate::protocol::event::CaretPosition::new(
            next_state.caret.coordinate_space,
            caret_chars,
        );
        if next >= raw.len() {
            // 扩回整段仍算用户改过段，避免下一帧又缩回第一个词。
            next_state.segment_adjusted = true;
            next_state.segment_end = raw.len();
            next_state.segment_surface.clear();
        } else {
            next_state.segment_adjusted = true;
            next_state.segment_end = next;
        }
        let out = self.execute_pipeline(next_state);
        self.present.fast_freeze(
            page_candidates_for_present(&out.freeze_candidates, 0, out.state.page_size()),
            out.state.epoch,
            out.preedit.clone(),
        );
        self.sync_composition_generation(&state, &out.state);
        self.store.set(Arc::new(out.state));
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
        self.publish_preedit_caret();
        Some(true)
    }

    /// 无修饰 `←/→`：在活跃候选间移动焦点（恢复传统「左右选词」）。
    ///
    /// - 有候选时吞噬并更新 `candidate_selection` / 页码，再重画高亮。
    /// - 按下和抬起都要吞噬。只吞按下时，宿主仍收到抬起，会挪光标并结束组合上屏
    ///   （`lujing` 退格成 `lujin` 后按 → 即此现象）。
    /// - 组合中无候选时仍吞噬，改为移动 preedit 内光标。
    /// - 有候选时 `→` 不采纳续写建议（见 `try_accept_ghost_key`），只选下一个候选。
    /// - `Ctrl + ←/→` 留给分词边界跳转（见 `intercept_caret_navigation`）。
    /// - `Alt + ←/→` 不移动光标，落到后面的透传。
    pub(super) fn intercept_candidate_focus(&self, k: &ProtocolKey) -> Option<bool> {
        if k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key || k.modifiers.shift {
            return None;
        }
        let delta: isize = match k.keyval {
            crate::runtime::keyval::XK_LEFT | 0xFF96 => -1,
            crate::runtime::keyval::XK_RIGHT | 0xFF98 => 1,
            _ => return None,
        };
        let state = self.store.get();
        if state.password_mode || self.effective_policy().suppresses_ime_engagement() {
            return None;
        }
        if !state.is_composing() && !state.is_per_char_selecting() {
            return None;
        }
        // 抬起不再改焦点，但必须消费，否则宿主用这次抬起结束组合。
        if k.is_key_release {
            return Some(true);
        }
        if state.active_candidates().is_empty() {
            if state.preedit.is_empty() {
                return Some(true);
            }
            return Some(self.nudge_caret_by_char(delta));
        }
        if self.move_candidate_focus(delta as isize) {
            return Some(true);
        }
        let new_state = state.with_focus_delta(delta);
        self.store.set(Arc::new(new_state));
        self.present_current_candidate_page(UpdateFlag::FullRefresh);
        Some(true)
    }

    /// REQ-2 FR-1/FR-4：组合内光标移动（Home / End；修饰 + ←/→）。
    ///
    /// - 无修饰 `←/→` **不**走此路径（见 `intercept_candidate_focus` 选词）。
    /// - `Ctrl + ←/→`：按**分词边界**跳转（FR-4）。展示串里的音节分隔符 `'` 由
    ///   `layout_pinyin` 把光标放到分隔符之后，这里仍按 raw 音节边界走。
    /// - `Alt + ←/→`：不拦截，透传宿主。
    /// - `Home/End`：跳到 preedit 首/尾。
    /// - 仅在有 preedit 时吞噬；空闲态一律透传（保持「空闲方向键给宿主」既有行为）。
    /// - 只改 `CoreState.caret`；宿主真实 cursor 与候选框锚点分别由适配层 / 面板处理。
    pub(super) fn intercept_caret_navigation(&self, k: &ProtocolKey) -> Option<bool> {
        if k.is_key_release {
            return None;
        }
        let state = self.store.get();
        if state.preedit.is_empty()
            || state.password_mode
            || self.effective_policy().suppresses_ime_engagement()
        {
            return None;
        }
        // 逐字选择相位由 reducer 的 per-char 分支处理，不在此抢键。
        if state.is_per_char_selecting() {
            return None;
        }
        let direction = match k.keyval {
            crate::runtime::keyval::XK_HOME => MoveDirection::Home,
            crate::runtime::keyval::XK_END => MoveDirection::End,
            crate::runtime::keyval::XK_LEFT | crate::runtime::keyval::XK_RIGHT
                if k.modifiers.ctrl && !k.modifiers.alt && !k.modifiers.super_key =>
            {
                if k.keyval == crate::runtime::keyval::XK_LEFT {
                    MoveDirection::Left
                } else {
                    MoveDirection::Right
                }
            }
            _ => return None,
        };
        // §31B：不支持的平台配置下，方向键按 ConsumeNoOp 消费（不移动、不融化）。
        let editing = *self.composition_editing_caps.lock().unwrap();
        let disposition = decode_policy::cursor_move_disposition(
            editing,
            decode_policy::CursorMoveConfig::ConsumeNoOp,
        );
        // FR-4：Ctrl 修饰 → 分词边界粒度；边界计算失败退化为逐字符。
        let boundary =
            k.modifiers.ctrl && matches!(direction, MoveDirection::Left | MoveDirection::Right);
        let output = if boundary {
            crate::runtime::reducer::reduce_move_caret_by_boundary(&state, direction, disposition)
        } else {
            crate::runtime::reducer::reduce_move_caret_with_disposition(
                &state,
                direction,
                disposition,
            )
        };
        self.publish_mode_switch(output);
        // 本路径早退（不经 dispatch_and_frame 收尾），必须在此把新 caret 写进帧，
        // 否则本帧 preedit.cursor 仍是旧值、行内高亮不动。
        self.publish_preedit_caret();
        self.present_current_preedit_after_caret();
        Some(true)
    }

    /// Native idle punct → 中文标点（[`punct_full_width`] / `HALF_TO_CN_PUNCT`）。
    /// Native 字母数字与表外符号（`@` `#` 等）不在此拦截（半角组拼音 / 透传）。
    /// 数字键盘 `KP_Decimal` 保持半角小数点 `.`，不映射「。」（与主键盘 `.` 区分）。
    pub(super) fn intercept_output_width(&self, k: &ProtocolKey) -> Option<bool> {
        if k.is_key_release {
            return None;
        }
        if k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key {
            return None;
        }
        let state = self.store.get();
        if state.password_mode || self.effective_policy().suppresses_ime_engagement() {
            return None;
        }
        // Native 中文标点是 OutputPolicy，不是 Overlay。
        // INV-24: lamp on forbids Chinese punctuation (policy field).
        if !self.effective_policy().chinese_composition_allowed {
            return None;
        }
        let typed = resolve_shifted_key_char(k);
        if state.is_native() {
            if !state.preedit.is_empty() {
                return None;
            }
            let keep_kp_decimal =
                k.keyval == crate::runtime::keyval::XK_KP_DECIMAL && typed == '.';
            let text = if keep_kp_decimal {
                "."
            } else {
                punct_full_width(typed)?
            };
            // 提交须走事务纪律：CoreEpoch 递增 + sync_composition_generation
            // （Commit → 新组合，composition_generation++），并收尾 Deferred 配置。
            let mut new_state = (*state).clone();
            new_state.epoch = state.epoch.saturating_add(1);
            new_state.revision = state.revision.saturating_add(1);
            self.sync_composition_generation(&state, &new_state);
            self.store.set(Arc::new(new_state));
            let current = self.store.get();
            self.commit_text(text, &current);
            self.maybe_apply_pending_config();
            return Some(true);
        }
        // Direct 模式：全角 ASCII 不适用。按键透传宿主。
        None
    }

    pub(super) fn publish_mode_switch(&self, output: ReduceOutput) {
        let old = self.store.get();
        let mode_changed = old.mode != output.state.mode;
        self.sync_composition_generation(&old, &output.state);
        self.store.set(Arc::new(output.state));
        let current = self.store.get();
        if mode_changed {
            // RFC R1：切 Direct / 中英切换清除 Ready，不提交未确认文本。
            self.clear_continuation_hold();
        }
        for cmd in &output.commands {
            match cmd {
                Command::Commit(text) => self.commit_text(text, &current),
                Command::SetInputMode { is_direct } => {
                    // 模式切换断开单字提交学习链：空 preedit 的 Native⇄Direct 切换
                    // 仅发 SetInputMode（无 ClearUI），不断链会使 3s 内跨模式单字被
                    // 误拼接组词（中→你 / 英 / 中→好 误学「你好」）。
                    let proto = if *is_direct {
                        InputMode::Direct
                    } else {
                        InputMode::Native
                    };
                    self.input.set_mode(proto);
                    self.present.send_input_mode(*is_direct, current.epoch);
                }
                Command::ClearUI => {
                    // 取消/清空 = 单字链中断（Esc、Ctrl+C、删空、reset 等共用此处）。
                    self.present.clear(current.epoch);
                    self.slab_advance_generation();
                }
                _ => {}
            }
        }
        self.maybe_apply_pending_config();
    }

    pub(super) fn apply_toggle_input_mode(&self) -> bool {
        if self.mode_switch_blocked() || !self.effective_policy().input_mode_toggle_allowed {
            return false;
        }
        let output = reduce_toggle_mode(&self.store.get());
        self.publish_mode_switch(output);
        self.remember_displayed_mode();
        true
    }

    pub(super) fn apply_toggle_punct_width(&self) -> bool {
        // OutputOnly. MUST NOT write InputMode (Amendment 0004).
        let mut cfg = self.config.read().unwrap().clone();
        cfg.output.punct_width = cfg.output.punct_width.toggle();
        let _ = self.set_config(cfg);
        true
    }

    pub(super) fn apply_toggle_output_script(&self) -> bool {
        let mut cfg = self.config.read().unwrap().clone();
        cfg.output.output_script = cfg.output.output_script.toggle();
        let _ = self.set_config(cfg);
        true
    }

    /// Explicit alternate syllable split (`piao` → `pi'ao`). Composition rewrite + redecode.
    pub(super) fn apply_split_syllable(&self) -> bool {
        if self.is_table() {
            return false;
        }
        let old_state = self.store.get();
        if old_state.password_mode
            || !old_state.is_native()
            || old_state.preedit.is_empty()
            || old_state.is_per_char_selecting()
        {
            return false;
        }
        let preedit = old_state.preedit_str();
        let caret = if old_state.caret.offset == 0 && !preedit.is_empty() {
            preedit.chars().count()
        } else {
            old_state.caret.offset.min(preedit.chars().count())
        };
        let trie = crate::foundation::syllables::build_syllable_trie();
        let Some(rewritten) =
            crate::foundation::syllables::apply_split_syllable(&trie, &preedit, caret)
        else {
            return false;
        };
        // InsertOrDelete 纯迁移：caret 跨插入点重锚（pia|o → pi'a|o）+ epoch/revision 递增
        let fact_state = reduce_split_syllable(&old_state, &rewritten).state;

        let out = self.execute_pipeline(fact_state);
        self.sync_composition_generation(&old_state, &out.state);
        self.store.set(Arc::new(out.state));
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
        // 分词重解码与常规按键同幅：装配后帧增强（异步精排 / 云端），
        // 否则切分音节后的帧丢失 Enhancement 能力。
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
        true
    }
}
