//! Per-application Chinese/English memory (REQ-4).
//!
//! Process memory only. The configuration plane owns alias tables. This type
//! does not read them and does not touch composition.

use std::collections::HashMap;

use auri_protocol::{InputMode, ResolvedIdentity};

/// App records. Context records and grace records share the other cap.
pub const APP_RECORD_CAP: usize = 128;
pub const CONTEXT_RECORD_CAP: usize = 256;
/// How long a destroyed input context keeps its mode for the next new context.
pub const GRACE_MS: u64 = 1_000;

/// How far a mode is remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeScope {
    Shared,
    PerApp,
    PerContext,
}

/// One focus, already normalized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget {
    pub identity: ResolvedIdentity,
    pub context_id: Option<String>,
    /// Password / Secret. Does not read or write mode records.
    pub secret: bool,
}

impl FocusTarget {
    pub fn business(id: impl Into<String>) -> Self {
        Self {
            identity: ResolvedIdentity::Business(id.into()),
            context_id: None,
            secret: false,
        }
    }

    pub fn context(app: impl Into<String>, context: impl Into<String>) -> Self {
        Self {
            identity: ResolvedIdentity::Business(app.into()),
            context_id: Some(context.into()),
            secret: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusEffect {
    pub mode: InputMode,
    pub log_unavailable: bool,
}

#[derive(Debug, Clone, Copy)]
struct Record {
    mode: InputMode,
    tick: u64,
    /// User toggle, baseline, or a grace handoff. A seen-but-untoggled
    /// context stays `false` so it does not absorb another context's grace.
    explicit: bool,
}

#[derive(Debug, Clone)]
struct Grace {
    app: String,
    mode: InputMode,
    until_ms: u64,
    tick: u64,
}

/// In-memory Chinese/English map for one input-method process.
#[derive(Debug, Clone)]
pub struct ModeMemory {
    scope: ModeScope,
    shared: InputMode,
    displayed: InputMode,
    apps: HashMap<String, Record>,
    contexts: HashMap<(String, String), Record>,
    grace: Vec<Grace>,
    baseline: Option<InputMode>,
    last_business: Option<InputMode>,
    fallback: InputMode,
    fallback_live: bool,
    unavailable_open: bool,
    current: ResolvedIdentity,
    current_context: Option<String>,
    in_secret: bool,
    tick: u64,
    pinned_app: Option<String>,
    pinned_context: Option<(String, String)>,
}

impl Default for ModeMemory {
    fn default() -> Self {
        Self::new(ModeScope::Shared)
    }
}

impl ModeMemory {
    pub fn new(scope: ModeScope) -> Self {
        Self {
            scope,
            shared: InputMode::Native,
            displayed: InputMode::Native,
            apps: HashMap::new(),
            contexts: HashMap::new(),
            grace: Vec::new(),
            baseline: None,
            last_business: None,
            fallback: InputMode::Native,
            fallback_live: false,
            unavailable_open: false,
            current: ResolvedIdentity::Unavailable,
            current_context: None,
            in_secret: false,
            tick: 0,
            pinned_app: None,
            pinned_context: None,
        }
    }

    pub fn scope(&self) -> ModeScope {
        self.scope
    }

    pub fn displayed(&self) -> InputMode {
        self.displayed
    }

    pub fn app_len(&self) -> usize {
        self.apps.len()
    }

    pub fn context_len(&self) -> usize {
        self.contexts.len() + self.grace.len()
    }

    pub fn focus_in(&mut self, now_ms: u64, target: FocusTarget) -> FocusEffect {
        self.expire_grace(now_ms);
        if target.secret {
            self.in_secret = true;
            return FocusEffect {
                mode: self.displayed,
                log_unavailable: false,
            };
        }
        self.in_secret = false;
        self.current_context = target.context_id.clone();
        match &target.identity {
            ResolvedIdentity::Unavailable => self.focus_unavailable(),
            ResolvedIdentity::Surface(id) => {
                self.note_available();
                self.pinned_context = None;
                self.pinned_app = Some(id.clone());
                let mode = self.lookup_named(id, false);
                self.displayed = mode;
                self.current = target.identity;
                FocusEffect {
                    mode,
                    log_unavailable: false,
                }
            }
            ResolvedIdentity::Business(id) => {
                self.note_available();
                let mode = match self.scope {
                    ModeScope::Shared => self.shared,
                    ModeScope::PerApp => self.lookup_named(id, true),
                    ModeScope::PerContext => match target.context_id.as_deref() {
                        Some(context) => self.lookup_context(id, context, now_ms),
                        None => self.lookup_named(id, true),
                    },
                };
                self.displayed = mode;
                self.current = target.identity;
                FocusEffect {
                    mode,
                    log_unavailable: false,
                }
            }
        }
    }

    pub fn focus_out(&mut self, target: FocusTarget) {
        if target.secret {
            self.in_secret = false;
            return;
        }
        if let ResolvedIdentity::Business(_) = &target.identity {
            self.last_business = Some(self.displayed);
        }
        self.pinned_app = None;
        self.pinned_context = None;
    }

    /// Apply `[ui].init_chinese` without erasing a user's per-app toggle.
    ///
    /// Shared: writes the shared slot. Per-app / per-context: revises the
    /// baseline and non-explicit records; explicit toggles stay.
    pub fn adopt_startup_preference(&mut self, mode: InputMode) -> InputMode {
        match self.scope {
            ModeScope::Shared => {
                self.shared = mode;
                self.displayed = mode;
            }
            ModeScope::PerApp | ModeScope::PerContext => {
                self.baseline = Some(mode);
                for record in self.apps.values_mut() {
                    if !record.explicit {
                        record.mode = mode;
                    }
                }
                for record in self.contexts.values_mut() {
                    if !record.explicit {
                        record.mode = mode;
                    }
                }
                if !self.current_is_explicit() {
                    self.displayed = mode;
                }
            }
        }
        self.displayed
    }

    fn current_is_explicit(&self) -> bool {
        match &self.current {
            ResolvedIdentity::Unavailable => false,
            ResolvedIdentity::Business(id) | ResolvedIdentity::Surface(id) => {
                if let Some(context) = self.current_context.as_deref() {
                    if let Some(record) = self.contexts.get(&(id.clone(), context.to_string())) {
                        return record.explicit;
                    }
                }
                self.apps.get(id).is_some_and(|r| r.explicit)
            }
        }
    }

    /// User toggle. Password focus does not change the stored mode.
    pub fn toggle(&mut self) -> InputMode {
        if self.in_secret {
            return self.displayed;
        }
        let next = match self.displayed {
            InputMode::Native => InputMode::Direct,
            InputMode::Direct => InputMode::Native,
        };
        self.set_mode(next)
    }

    pub fn set_mode(&mut self, mode: InputMode) -> InputMode {
        if self.in_secret {
            return self.displayed;
        }
        self.displayed = mode;
        if self.scope == ModeScope::Shared || matches!(self.current, ResolvedIdentity::Unavailable)
        {
            if self.scope == ModeScope::Shared {
                self.shared = mode;
            } else {
                self.fallback = mode;
                self.fallback_live = true;
            }
            return self.displayed;
        }
        let id = match &self.current {
            ResolvedIdentity::Business(id) | ResolvedIdentity::Surface(id) => id.clone(),
            ResolvedIdentity::Unavailable => return self.displayed,
        };
        let context = self.current_context.clone();
        match self.scope {
            ModeScope::Shared => self.shared = mode,
            ModeScope::PerApp => self.insert_app(&id, mode),
            ModeScope::PerContext => match context {
                Some(context) => self.insert_context(&id, &context, mode),
                None => self.insert_app(&id, mode),
            },
        }
        self.displayed
    }

    /// Switch sharing policy. Samples before dropping per-app records.
    pub fn set_scope(&mut self, scope: ModeScope, current: &FocusTarget) -> InputMode {
        if scope == self.scope {
            return self.displayed;
        }
        if scope == ModeScope::Shared {
            let sampled = match &current.identity {
                ResolvedIdentity::Business(_) => self.displayed,
                ResolvedIdentity::Surface(_) | ResolvedIdentity::Unavailable => {
                    self.last_business.unwrap_or(InputMode::Native)
                }
            };
            self.apps.clear();
            self.contexts.clear();
            self.grace.clear();
            self.baseline = None;
            self.shared = sampled;
            self.displayed = sampled;
            self.scope = ModeScope::Shared;
            self.pinned_app = None;
            self.pinned_context = None;
            return sampled;
        }
        if self.scope == ModeScope::Shared {
            let snapshot = self.shared;
            self.baseline = Some(snapshot);
            self.displayed = snapshot;
            // Baseline handoff is not a user toggle: init_chinese reload may revise it.
            if let ResolvedIdentity::Business(id) = &current.identity {
                match scope {
                    ModeScope::PerContext => {
                        if let Some(context) = current.context_id.as_deref() {
                            self.insert_baseline_context(id, context, snapshot);
                        } else {
                            self.insert_baseline_app(id, snapshot);
                        }
                    }
                    ModeScope::PerApp => self.insert_baseline_app(id, snapshot),
                    ModeScope::Shared => {}
                }
            }
        }
        self.scope = scope;
        self.displayed
    }

    /// Fcitx destroyed an input context. The mode stays available for `GRACE_MS`.
    pub fn destroy_context(&mut self, now_ms: u64, app: &str, context: &str) {
        self.expire_grace(now_ms);
        let key = (app.to_string(), context.to_string());
        let Some(record) = self.contexts.remove(&key) else {
            return;
        };
        if self.pinned_context.as_ref() == Some(&key) {
            self.pinned_context = None;
        }
        if !record.explicit {
            return;
        }
        self.grace.push(Grace {
            app: app.to_string(),
            mode: record.mode,
            until_ms: now_ms.saturating_add(GRACE_MS),
            tick: record.tick,
        });
        self.evict_contexts();
    }

    fn focus_unavailable(&mut self) -> FocusEffect {
        let log_unavailable = !self.unavailable_open;
        self.unavailable_open = true;
        self.pinned_app = None;
        self.pinned_context = None;
        self.current = ResolvedIdentity::Unavailable;
        if self.scope == ModeScope::Shared {
            self.displayed = self.shared;
        } else {
            if !self.fallback_live {
                self.fallback = self.displayed;
                self.fallback_live = true;
            }
            self.displayed = self.fallback;
        }
        FocusEffect {
            mode: self.displayed,
            log_unavailable,
        }
    }

    fn note_available(&mut self) {
        self.unavailable_open = false;
        self.fallback_live = false;
    }

    fn lookup_named(&mut self, id: &str, allow_baseline: bool) -> InputMode {
        if let Some(record) = self.apps.get(id).copied() {
            if record.explicit {
                self.touch_app(id);
                return record.mode;
            }
            if allow_baseline {
                if let Some(baseline) = self.baseline {
                    // Baseline inheritance is not a user toggle; init_chinese reload may revise it.
                    self.insert_baseline_app(id, baseline);
                    return baseline;
                }
            }
            self.touch_app(id);
            return record.mode;
        }
        if allow_baseline {
            if let Some(baseline) = self.baseline {
                self.insert_baseline_app(id, baseline);
                return baseline;
            }
        }
        self.insert_seen_app(id);
        InputMode::Native
    }

    fn touch_app(&mut self, id: &str) {
        let tick = self.bump();
        if let Some(record) = self.apps.get_mut(id) {
            record.tick = tick;
        }
        self.pinned_app = Some(id.to_string());
        self.pinned_context = None;
    }

    fn lookup_context(&mut self, app: &str, context: &str, now_ms: u64) -> InputMode {
        let key = (app.to_string(), context.to_string());
        if let Some(record) = self.contexts.get(&key).copied() {
            if record.explicit {
                self.touch_context(&key);
                return record.mode;
            }
            if let Some(baseline) = self.baseline {
                self.insert_baseline_context(app, context, baseline);
                return baseline;
            }
            self.touch_context(&key);
            return record.mode;
        }
        if let Some(mode) = self.take_grace(app, now_ms) {
            self.insert_context(app, context, mode);
            return mode;
        }
        if let Some(baseline) = self.baseline {
            self.insert_baseline_context(app, context, baseline);
            return baseline;
        }
        self.insert_seen_context(app, context);
        InputMode::Native
    }

    fn touch_context(&mut self, key: &(String, String)) {
        let tick = self.bump();
        if let Some(record) = self.contexts.get_mut(key) {
            record.tick = tick;
        }
        self.pinned_context = Some(key.clone());
        self.pinned_app = None;
    }

    fn take_grace(&mut self, app: &str, now_ms: u64) -> Option<InputMode> {
        let index = self
            .grace
            .iter()
            .enumerate()
            .filter(|(_, grace)| grace.app == app && grace.until_ms >= now_ms)
            .max_by_key(|(_, grace)| grace.tick)
            .map(|(index, _)| index)?;
        Some(self.grace.remove(index).mode)
    }

    fn insert_app(&mut self, id: &str, mode: InputMode) {
        let tick = self.bump();
        self.apps.insert(
            id.to_string(),
            Record {
                mode,
                tick,
                explicit: true,
            },
        );
        self.pinned_app = Some(id.to_string());
        self.pinned_context = None;
        self.evict_apps();
    }

    fn insert_baseline_app(&mut self, id: &str, mode: InputMode) {
        let tick = self.bump();
        self.apps.insert(
            id.to_string(),
            Record {
                mode,
                tick,
                explicit: false,
            },
        );
        self.pinned_app = Some(id.to_string());
        self.pinned_context = None;
        self.evict_apps();
    }

    fn insert_context(&mut self, app: &str, context: &str, mode: InputMode) {
        let tick = self.bump();
        let key = (app.to_string(), context.to_string());
        self.contexts.insert(
            key.clone(),
            Record {
                mode,
                tick,
                explicit: true,
            },
        );
        self.pinned_context = Some(key);
        self.pinned_app = None;
        self.evict_contexts();
    }

    fn insert_baseline_context(&mut self, app: &str, context: &str, mode: InputMode) {
        let tick = self.bump();
        let key = (app.to_string(), context.to_string());
        self.contexts.insert(
            key.clone(),
            Record {
                mode,
                tick,
                explicit: false,
            },
        );
        self.pinned_context = Some(key);
        self.pinned_app = None;
        self.evict_contexts();
    }

    fn insert_seen_app(&mut self, id: &str) {
        let tick = self.bump();
        self.apps.insert(
            id.to_string(),
            Record {
                mode: InputMode::Native,
                tick,
                explicit: false,
            },
        );
        self.pinned_app = Some(id.to_string());
        self.pinned_context = None;
        self.evict_apps();
    }

    fn insert_seen_context(&mut self, app: &str, context: &str) {
        let tick = self.bump();
        let key = (app.to_string(), context.to_string());
        self.contexts.insert(
            key.clone(),
            Record {
                mode: InputMode::Native,
                tick,
                explicit: false,
            },
        );
        self.pinned_context = Some(key);
        self.pinned_app = None;
        self.evict_contexts();
    }

    fn bump(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn expire_grace(&mut self, now_ms: u64) {
        self.grace.retain(|grace| grace.until_ms >= now_ms);
    }

    fn evict_apps(&mut self) {
        while self.apps.len() > APP_RECORD_CAP {
            let pinned = self.pinned_app.clone();
            let victim = self
                .apps
                .iter()
                .filter(|(id, _)| Some((*id).as_str()) != pinned.as_deref())
                .min_by_key(|(_, record)| record.tick)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                break;
            };
            self.apps.remove(&victim);
        }
    }

    fn evict_contexts(&mut self) {
        while self.contexts.len() + self.grace.len() > CONTEXT_RECORD_CAP {
            let pinned = self.pinned_context.clone();
            let oldest_context = self
                .contexts
                .iter()
                .filter(|(key, _)| Some(*key) != pinned.as_ref())
                .min_by_key(|(_, record)| record.tick)
                .map(|(key, record)| (key.clone(), record.tick));
            let oldest_grace = self
                .grace
                .iter()
                .enumerate()
                .min_by_key(|(_, grace)| grace.tick)
                .map(|(index, grace)| (index, grace.tick));
            match (oldest_context, oldest_grace) {
                (None, None) => break,
                (Some((key, tick)), Some((index, grace_tick))) => {
                    if tick <= grace_tick {
                        self.contexts.remove(&key);
                    } else {
                        self.grace.remove(index);
                    }
                }
                (Some((key, _)), None) => {
                    self.contexts.remove(&key);
                }
                (None, Some((index, _))) => {
                    self.grace.remove(index);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect(memory: &mut ModeMemory, now: u64, target: FocusTarget) -> InputMode {
        memory.focus_in(now, target).mode
    }

    #[test]
    fn shared_toggle_follows_every_focus() {
        let mut memory = ModeMemory::new(ModeScope::Shared);
        let ide = FocusTarget::business("code");
        effect(&mut memory, 0, ide.clone());
        assert_eq!(memory.toggle(), InputMode::Direct);
        assert_eq!(
            effect(&mut memory, 1, FocusTarget::business("wechat")),
            InputMode::Direct
        );
    }

    #[test]
    fn per_app_keeps_ide_english_and_wechat_chinese() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        let wechat = FocusTarget::business("wechat");
        assert_eq!(effect(&mut memory, 0, ide.clone()), InputMode::Native);
        assert_eq!(memory.toggle(), InputMode::Direct);
        memory.focus_out(ide.clone());
        assert_eq!(effect(&mut memory, 1, wechat.clone()), InputMode::Native);
        memory.focus_out(wechat);
        assert_eq!(effect(&mut memory, 2, ide), InputMode::Direct);
    }

    #[test]
    fn fresh_memory_starts_native() {
        let memory = ModeMemory::new(ModeScope::PerApp);
        assert_eq!(memory.displayed(), InputMode::Native);
    }

    #[test]
    fn secret_focus_does_not_write() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        effect(&mut memory, 0, ide.clone());
        memory.toggle();
        memory.focus_out(ide.clone());
        let mut secret = ide.clone();
        secret.secret = true;
        assert_eq!(effect(&mut memory, 1, secret.clone()), InputMode::Direct);
        assert_eq!(memory.toggle(), InputMode::Direct);
        memory.focus_out(secret);
        assert_eq!(effect(&mut memory, 2, ide), InputMode::Direct);
    }

    #[test]
    fn unavailable_toggle_does_not_replace_the_app_record() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        effect(&mut memory, 0, ide.clone());
        memory.toggle();
        memory.focus_out(ide.clone());
        let missing = FocusTarget {
            identity: ResolvedIdentity::Unavailable,
            context_id: None,
            secret: false,
        };
        let entered = memory.focus_in(1, missing.clone());
        assert!(entered.log_unavailable);
        assert!(!memory.focus_in(2, missing.clone()).log_unavailable);
        memory.toggle();
        memory.focus_out(missing);
        assert_eq!(effect(&mut memory, 3, ide), InputMode::Direct);
    }

    #[test]
    fn policy_round_trip_keeps_the_snapshot() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        let wechat = FocusTarget::business("wechat");
        effect(&mut memory, 0, ide.clone());
        memory.toggle();
        assert_eq!(memory.set_scope(ModeScope::Shared, &ide), InputMode::Direct);
        assert_eq!(memory.app_len(), 0);
        memory.focus_out(ide);
        assert_eq!(effect(&mut memory, 1, wechat.clone()), InputMode::Direct);
        assert_eq!(
            memory.set_scope(ModeScope::PerApp, &wechat),
            InputMode::Direct
        );
        memory.toggle();
        memory.focus_out(wechat);
        assert_eq!(
            effect(&mut memory, 2, FocusTarget::business("code")),
            InputMode::Direct
        );
    }

    #[test]
    fn shared_chinese_before_leaving_shared_is_the_snapshot() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        let wechat = FocusTarget::business("wechat");
        effect(&mut memory, 0, ide.clone());
        memory.toggle();
        memory.set_scope(ModeScope::Shared, &ide);
        memory.focus_out(ide);
        effect(&mut memory, 1, wechat.clone());
        memory.toggle();
        memory.set_scope(ModeScope::PerApp, &wechat);
        memory.focus_out(wechat);
        assert_eq!(
            effect(&mut memory, 2, FocusTarget::business("code")),
            InputMode::Native
        );
    }

    #[test]
    fn settings_focus_does_not_supply_the_shared_sample() {
        let mut memory = ModeMemory::new(ModeScope::PerApp);
        let ide = FocusTarget::business("code");
        effect(&mut memory, 0, ide.clone());
        memory.toggle();
        memory.focus_out(ide);
        let settings = FocusTarget {
            identity: ResolvedIdentity::Surface("gnome-control-center".into()),
            context_id: None,
            secret: false,
        };
        assert_eq!(effect(&mut memory, 1, settings.clone()), InputMode::Native);
        assert_eq!(
            memory.set_scope(ModeScope::Shared, &settings),
            InputMode::Direct
        );
        assert_eq!(
            effect(&mut memory, 2, FocusTarget::business("wechat")),
            InputMode::Direct
        );
    }

    #[test]
    fn two_contexts_keep_different_modes_and_grace_is_one_shot() {
        let mut memory = ModeMemory::new(ModeScope::PerContext);
        let english = FocusTarget::context("browser", "a");
        let chinese = FocusTarget::context("browser", "b");
        effect(&mut memory, 0, english.clone());
        memory.toggle();
        memory.focus_out(english.clone());
        assert_eq!(effect(&mut memory, 1, chinese.clone()), InputMode::Native);
        memory.focus_out(chinese.clone());
        memory.destroy_context(2, "browser", "a");
        assert_eq!(
            effect(&mut memory, 2, FocusTarget::context("browser", "b")),
            InputMode::Native
        );
        assert_eq!(
            effect(&mut memory, 500, FocusTarget::context("browser", "c")),
            InputMode::Direct
        );
        assert_eq!(
            effect(&mut memory, 600, FocusTarget::context("browser", "d")),
            InputMode::Native
        );
        memory.destroy_context(700, "browser", "c");
        assert_eq!(
            effect(&mut memory, 1_701, FocusTarget::context("browser", "e")),
            InputMode::Native
        );
    }

    #[test]
    fn context_cache_does_not_grow_past_the_cap_and_keeps_the_focus() {
        let mut memory = ModeMemory::new(ModeScope::PerContext);
        for index in 0..CONTEXT_RECORD_CAP {
            let target = FocusTarget::context("browser", format!("c{index}"));
            effect(&mut memory, index as u64, target);
            memory.toggle();
        }
        let extra = FocusTarget::context("browser", "extra");
        effect(&mut memory, 10_000, extra.clone());
        memory.toggle();
        assert!(memory.context_len() <= CONTEXT_RECORD_CAP);
        assert_eq!(memory.displayed(), InputMode::Direct);
        assert_eq!(effect(&mut memory, 10_001, extra), InputMode::Direct);
    }

    #[test]
    fn adopt_startup_preference_rewrites_baseline_not_explicit_toggles() {
        let mut memory = ModeMemory::new(ModeScope::Shared);
        let ide = FocusTarget::business("code");
        let wechat = FocusTarget::business("wechat");
        effect(&mut memory, 0, ide.clone());
        memory.set_mode(InputMode::Direct);
        memory.set_scope(ModeScope::PerApp, &ide);
        assert_eq!(effect(&mut memory, 1, wechat.clone()), InputMode::Direct);
        assert_eq!(memory.toggle(), InputMode::Native);
        memory.focus_out(wechat.clone());
        assert_eq!(effect(&mut memory, 2, ide.clone()), InputMode::Direct);
        assert_eq!(
            memory.adopt_startup_preference(InputMode::Native),
            InputMode::Native
        );
        assert_eq!(memory.displayed(), InputMode::Native);
        assert_eq!(effect(&mut memory, 3, wechat), InputMode::Native);
        memory.focus_out(FocusTarget::business("wechat"));
        assert_eq!(effect(&mut memory, 4, ide), InputMode::Native);
    }

    #[test]
    fn shared_to_per_app_baseline_handoff_is_not_explicit() {
        let mut memory = ModeMemory::new(ModeScope::Shared);
        let ide = FocusTarget::business("code");
        effect(&mut memory, 0, ide.clone());
        memory.set_mode(InputMode::Direct);
        memory.set_scope(ModeScope::PerApp, &ide);
        assert_eq!(
            memory.adopt_startup_preference(InputMode::Native),
            InputMode::Native
        );
        memory.focus_out(ide);
        assert_eq!(
            effect(&mut memory, 1, FocusTarget::business("wechat")),
            InputMode::Native
        );
    }
}
