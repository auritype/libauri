//! INV-17 diagnostic construction — canonical formatters live in `auri-protocol`.
//!
//! Runtime gate: `AURI_DEBUG=1` (also `true` / `yes` / `on`) enables
//! stderr timing lines on the key → candidate hot path. Off by default.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub use auri_protocol::diagnostics::*;

static DEBUG_TIMING: OnceLock<bool> = OnceLock::new();

/// Global switch for hot-path timing logs. Read once from `AURI_DEBUG`.
pub fn debug_timing_enabled() -> bool {
    *DEBUG_TIMING.get_or_init(|| match std::env::var("AURI_DEBUG") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    })
}

/// Post-frame Neural/云精排空转观测（操作计数；无文本）。
///
/// - `consider`：能力门闩通过、进入武装评估
/// - `armed`：写入 pending（键隙×歧义×G20 全过）
/// - `skip_cadence`：键隙不足或本地无歧义 → 不武装
/// - `skip_gate`：G20 `dispatch_permits=false` → 不武装
/// - `issued`：post-frame 真正投递 Worker / 缓存命中投递
/// - `cancelled`：已武装或在途时被 `cancel_in_flight_ai` 打断
/// - `ghost_accept`：ROW3 数字 / → Ghost 采纳次数
#[derive(Debug, Default)]
pub struct EnhancementTelemetry {
    pub consider: AtomicU64,
    pub armed: AtomicU64,
    pub skip_cadence: AtomicU64,
    pub skip_gate: AtomicU64,
    pub issued: AtomicU64,
    pub cancelled: AtomicU64,
    pub ghost_accept: AtomicU64,
}

/// 只读快照（测试 / AURI_DEBUG）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnhancementTelemetrySnapshot {
    pub consider: u64,
    pub armed: u64,
    pub skip_cadence: u64,
    pub skip_gate: u64,
    pub issued: u64,
    pub cancelled: u64,
    pub ghost_accept: u64,
}

impl EnhancementTelemetry {
    pub fn snapshot(&self) -> EnhancementTelemetrySnapshot {
        EnhancementTelemetrySnapshot {
            consider: self.consider.load(Ordering::Relaxed),
            armed: self.armed.load(Ordering::Relaxed),
            skip_cadence: self.skip_cadence.load(Ordering::Relaxed),
            skip_gate: self.skip_gate.load(Ordering::Relaxed),
            issued: self.issued.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
            ghost_accept: self.ghost_accept.load(Ordering::Relaxed),
        }
    }
}

/// 无文本的空转观测行（cancel/armed/issued/accept）。
pub fn format_enhancement_telemetry(s: &EnhancementTelemetrySnapshot) -> String {
    format!(
        "enhancement: consider={} armed={} skip_cadence={} skip_gate={} issued={} cancelled={} ghost_accept={}",
        s.consider,
        s.armed,
        s.skip_cadence,
        s.skip_gate,
        s.issued,
        s.cancelled,
        s.ghost_accept
    )
}

/// Emit a duration-only timing line when the switch is on and `total_us` ≥ threshold.
pub fn emit_timing_if_slow(total_us: u128, threshold_us: u128, line: &str) {
    if debug_timing_enabled() && total_us >= threshold_us {
        eprintln!("⏱ {line}");
    }
}

/// Emit whenever the switch is on (for nested spans under an already-slow parent).
pub fn emit_timing(line: &str) {
    if debug_timing_enabled() {
        eprintln!("⏱ {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_key_formatter_omits_text_fields() {
        let line = format_process_key_timing(100, 2500, 80, 2700);
        assert!(line.contains("key=2.5ms"));
        assert!(!line.contains("preedit"));
        assert!(!line.contains("candidate"));
    }

    #[test]
    fn detail_formatter_omits_text_fields() {
        let line = format_protocol_key_detail_timing(12, 1500, 40, 30, 20, 2000);
        assert!(line.contains("pipeline=1.5ms"));
        assert!(line.contains("process_protocol_key:"));
        assert!(!line.contains("preedit"));
    }

    #[test]
    fn memory_fusion_formatter_is_count_only() {
        let skip = format_memory_fusion_skip("empty_snapshot");
        let applied = format_memory_fusion_applied(4, 2, 0);
        assert!(skip.contains("empty_snapshot"));
        assert!(applied.contains("candidates=4") && applied.contains("observed=2"));
        assert!(!skip.contains("preedit") && !applied.contains("preedit"));
    }

    #[test]
    fn enhancement_telemetry_formatter_is_count_only() {
        let line = format_enhancement_telemetry(&EnhancementTelemetrySnapshot {
            consider: 3,
            armed: 1,
            skip_cadence: 2,
            skip_gate: 0,
            issued: 1,
            cancelled: 1,
            ghost_accept: 1,
        });
        assert!(line.contains("skip_cadence=2"));
        assert!(line.contains("ghost_accept=1"));
        assert!(!line.contains("preedit"));
    }
}
