//! auri-context — Context Plane (provider).
//!
//! Authority: `runtime/docs/runtime-architecture.md`. This crate produces
//! `ContextSnapshot` values. Types live in `auri-protocol`.
//!
//! Session Actor `ContextMirror` stays in kernel. This crate must not re-export
//! or depend on that writer.

pub use auri_protocol::identities::{ContextEpoch, FocusGeneration};
pub use auri_protocol::snapshots::{ContextFreshness, ContextSnapshot, HostContext, TextContext};

/// Plane-local last-known snapshot cache for producers.
///
/// Not the Session Actor `ContextMirror`. Critical path still reads kernel's
/// last-known mirror; this handle only holds snapshots the plane has published.
pub struct ContextMirrorHandle {
    last_known: Option<ContextSnapshot>,
}

impl ContextMirrorHandle {
    pub fn new() -> Self {
        Self { last_known: None }
    }

    /// 异步通道更新（平台事件 / 后台刷新 / 宿主通知）
    pub fn update(&mut self, snapshot: ContextSnapshot) {
        self.last_known = Some(snapshot);
    }

    /// Last snapshot this plane published.
    pub fn last_known(&self) -> Option<&ContextSnapshot> {
        self.last_known.as_ref()
    }
}

impl Default for ContextMirrorHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// FocusContextCache（G12 / L9）—— 按 application_id 预热的「上次已知 HostContext + 保守 Policy」
///
/// FocusIn 常见情形（A→B→A 快速切换 / 打开大型 IDE CPU 冲高）命中缓存时无需 IPC。
pub struct FocusContextCache {
    entries: std::collections::HashMap<String, ContextSnapshot>,
}

impl FocusContextCache {
    pub fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
        }
    }

    pub fn insert(&mut self, app_id: &str, snapshot: ContextSnapshot) {
        self.entries.insert(app_id.to_string(), snapshot);
    }

    pub fn get(&self, app_id: &str) -> Option<&ContextSnapshot> {
        self.entries.get(app_id)
    }
}

impl Default for FocusContextCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_mirror_update_and_read() {
        let mut h = ContextMirrorHandle::new();
        let snap = ContextSnapshot::new(
            ContextEpoch(1),
            FocusGeneration(1),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        h.update(snap.clone());
        assert_eq!(h.last_known().map(|s| s.epoch), Some(ContextEpoch(1)));
    }

    #[test]
    fn focus_cache_hit() {
        let mut c = FocusContextCache::new();
        let snap = ContextSnapshot::new(
            ContextEpoch(1),
            FocusGeneration(1),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        c.insert("test.app", snap);
        assert!(c.get("test.app").is_some());
        assert!(c.get("other").is_none());
    }
}
