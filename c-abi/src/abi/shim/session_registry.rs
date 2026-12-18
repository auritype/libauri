//! Process-wide live-session registry for the shared enhancement workers.
//!
//! Workers outlive every `Session`; a job queued for a session that has since been
//! dropped must be discarded instead of computed / delivered (ADR-0019 §6: Session
//! drop → `CancelSession`). Ids are allocated here, monotonically from 1 (0 means
//! "unbound" in kernel tests and is never live).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use kernel::protocol::epoch::SessionId;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn live() -> &'static Mutex<HashSet<u64>> {
    static LIVE: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Allocate a fresh id and mark it live.
pub fn register() -> SessionId {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    live().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
    SessionId(id)
}

pub fn unregister(id: SessionId) {
    live()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id.0);
}

pub fn is_live(id: SessionId) -> bool {
    live()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&id.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_unregister_roundtrip() {
        let a = register();
        let b = register();
        assert_ne!(a, b);
        assert!(is_live(a) && is_live(b));
        unregister(a);
        assert!(!is_live(a) && is_live(b));
        unregister(b);
        assert!(!is_live(SessionId(0)));
    }
}
