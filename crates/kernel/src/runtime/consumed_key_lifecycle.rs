//! Consumed-key lifecycle suppress (SEM-KEY-LIFECYCLE).
//!
//! Scheduler-ephemeral only — MUST NOT enter `CoreState`, ABI, or Wrapper FSM.
//! Identity is X11 keysym with Latin case-fold. Regular disarm is KeyRelease of
//! the normalized keysym or Focus/reset. Failsafe is TTL + hit-cap only.

use tracing::warn;

/// Max concurrent suppress slots (Ctrl+C, Esc, headroom).
pub const SLOT_COUNT: usize = 4;
/// Failsafe: clear slot if no KeyRelease within this window.
pub const ARMED_TTL_MS: u64 = 3000;
/// Failsafe: clear after this many Consumed presses on the armed keysym.
pub const MAX_HITS: u32 = 256;

pub const XK_C: u32 = 0x0063;
pub const XK_ESCAPE: u32 = 0xFF1B;

#[derive(Clone, Copy, Debug, Default)]
pub struct SuppressSlot {
    /// 0 = empty. Latin letters stored as lowercase (`XK_a`..=`XK_z`).
    pub keysym: u32,
    pub armed_at_ms: u64,
    pub hit_count: u32,
}

#[derive(Debug, Default)]
pub struct ConsumedKeyLifecycle {
    slots: [SuppressSlot; SLOT_COUNT],
}

impl ConsumedKeyLifecycle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear_all(&mut self) {
        self.slots = [SuppressSlot::default(); SLOT_COUNT];
    }

    /// Latin `XK_A`..=`XK_Z` → `XK_a`..=`XK_z`; all other keysyms unchanged.
    pub fn normalize_suppress_keysym(keyval: u32) -> u32 {
        match keyval {
            0x0041..=0x005A => keyval + 0x20,
            _ => keyval,
        }
    }

    pub fn failsafe_sweep(&mut self, now_ms: u64) {
        for slot in &mut self.slots {
            if slot.keysym == 0 {
                continue;
            }
            let elapsed = now_ms.saturating_sub(slot.armed_at_ms);
            if elapsed > ARMED_TTL_MS || slot.hit_count >= MAX_HITS {
                warn!(
                    keysym = slot.keysym,
                    hit_count = slot.hit_count,
                    elapsed_ms = elapsed,
                    "SEM-KEY-LIFECYCLE failsafe cleared suppress slot (Release likely lost)"
                );
                *slot = SuppressSlot::default();
            }
        }
    }

    pub fn arm(&mut self, keyval: u32, now_ms: u64) {
        let keysym = Self::normalize_suppress_keysym(keyval);
        if keysym == 0 {
            return;
        }
        if let Some(slot) = self.slots.iter_mut().find(|s| s.keysym == keysym) {
            slot.armed_at_ms = now_ms;
            slot.hit_count = 1;
            return;
        }
        if let Some(slot) = self.slots.iter_mut().find(|s| s.keysym == 0) {
            *slot = SuppressSlot {
                keysym,
                armed_at_ms: now_ms,
                hit_count: 1,
            };
            return;
        }
        // Table full: evict oldest by armed_at_ms, then arm.
        let oldest = self
            .slots
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.armed_at_ms)
            .map(|(i, _)| i);
        if let Some(i) = oldest {
            warn!(
                evicted_keysym = self.slots[i].keysym,
                new_keysym = keysym,
                "SEM-KEY-LIFECYCLE suppress table full; evicting oldest slot"
            );
            self.slots[i] = SuppressSlot {
                keysym,
                armed_at_ms: now_ms,
                hit_count: 1,
            };
        }
    }

    /// Match armed keysym → Consumed (no command side effects).
    /// `Some(true)` = lifecycle handled; `None` = fall through.
    pub fn intercept_key(&mut self, keyval: u32, is_release: bool, now_ms: u64) -> Option<bool> {
        self.failsafe_sweep(now_ms);
        let norm = Self::normalize_suppress_keysym(keyval);
        let idx = self.slots.iter().position(|s| s.keysym == norm)?;
        if is_release {
            self.slots[idx] = SuppressSlot::default();
            return Some(true);
        }
        let slot = &mut self.slots[idx];
        slot.hit_count = slot.hit_count.saturating_add(1);
        if slot.hit_count >= MAX_HITS {
            let elapsed = now_ms.saturating_sub(slot.armed_at_ms);
            warn!(
                keysym = slot.keysym,
                hit_count = slot.hit_count,
                elapsed_ms = elapsed,
                "SEM-KEY-LIFECYCLE failsafe hit-cap; clearing after this Consumed"
            );
            *slot = SuppressSlot::default();
        }
        Some(true)
    }

    #[cfg(test)]
    pub fn is_armed(&self, keyval: u32) -> bool {
        let norm = Self::normalize_suppress_keysym(keyval);
        self.slots.iter().any(|s| s.keysym == norm)
    }

    #[cfg(test)]
    pub fn hit_count(&self, keyval: u32) -> u32 {
        let norm = Self::normalize_suppress_keysym(keyval);
        self.slots
            .iter()
            .find(|s| s.keysym == norm)
            .map(|s| s.hit_count)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folds_latin_only() {
        assert_eq!(
            ConsumedKeyLifecycle::normalize_suppress_keysym(0x0043),
            XK_C
        );
        assert_eq!(ConsumedKeyLifecycle::normalize_suppress_keysym(XK_C), XK_C);
        assert_eq!(
            ConsumedKeyLifecycle::normalize_suppress_keysym(XK_ESCAPE),
            XK_ESCAPE
        );
        assert_eq!(
            ConsumedKeyLifecycle::normalize_suppress_keysym(0xFF08),
            0xFF08
        );
    }

    #[test]
    fn arm_matches_upper_and_lower_release() {
        let mut life = ConsumedKeyLifecycle::new();
        life.arm(XK_C, 1000);
        assert!(life.is_armed(0x0043));
        assert_eq!(life.intercept_key(0x0043, false, 1001), Some(true));
        assert_eq!(life.intercept_key(0x0043, true, 1002), Some(true));
        assert!(!life.is_armed(XK_C));
    }

    #[test]
    fn unrelated_key_does_not_disarm() {
        let mut life = ConsumedKeyLifecycle::new();
        life.arm(XK_C, 1000);
        assert_eq!(life.intercept_key(0x0061, false, 1001), None);
        assert!(life.is_armed(XK_C));
    }

    #[test]
    fn ttl_failsafe_clears() {
        let mut life = ConsumedKeyLifecycle::new();
        life.arm(XK_C, 1000);
        life.failsafe_sweep(1000 + ARMED_TTL_MS + 1);
        assert!(!life.is_armed(XK_C));
    }

    #[test]
    fn hit_cap_clears_after_consumed() {
        let mut life = ConsumedKeyLifecycle::new();
        life.arm(XK_C, 1000);
        // arm sets hit_count=1; drive to MAX_HITS
        for _ in 0..(MAX_HITS - 1) {
            assert_eq!(life.intercept_key(XK_C, false, 1001), Some(true));
        }
        assert!(!life.is_armed(XK_C));
    }
}
