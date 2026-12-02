//! 硬件传感器契约（E4-A）—— Thermal / Battery 观察（N6 AsyncQoS Hard Gate 输入源）
//!
//! 权威依据：§8.1（resource 三字段 Thermal/Battery）· 第十八论 N6（Hard Gate 增
//! Thermal / Battery 维度）· §4.3-15（三级 Gate 最高优先 Hard Gate）。
//!
//! 语义：
//! - **无传感器 / 平台不支持 → None = 不额外限制**（保守方向是「不 fail-closed」，
//!   由平台 password_mode 兜底；Hard Gate 只在**确证** Critical/低电量时收紧）；
//! - 本模块只落**契约类型 + 纯判定**（`HardwareGateSnapshot`）；具体读取（sysfs / 平台
//!   API）由 `auri-capabilities::sensor` 实现（Provider Plane）。
//!
//! 纯值类型 + trait，无 IO / 无锁 / 无全局状态（protocol-preserving，additive）。

use serde::{Deserialize, Serialize};

/// 热状态（N6 Hard Gate Thermal 维度；§8.1 resource）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ThermalState {
    /// 正常（无节流风险）
    Nominal = 0,
    /// 升温（保守：仅本地，禁云端提权）
    Elevated = 1,
    /// 临界（禁神经/云端，仅同步路径）
    Critical = 2,
}

impl ThermalState {
    /// 是否处于临界（Hard Gate 否决）
    pub fn is_critical(&self) -> bool {
        matches!(self, ThermalState::Critical)
    }
}

/// 硬件观察快照（纯值；Hard Gate 判定输入）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HardwareGateSnapshot {
    /// 电量水平 [0,1]（None = 无传感器）
    pub battery_level: Option<f32>,
    /// 热状态（None = 无传感器）
    pub thermal: Option<ThermalState>,
}

impl HardwareGateSnapshot {
    /// 无传感器快照（不额外限制）
    pub fn unknown() -> Self {
        Self {
            battery_level: None,
            thermal: None,
        }
    }

    /// **Hard Gate 判定（N6）**：Critical 热 / 电量低于阈值 → 禁云端+神经（仅本地同步）。
    ///
    /// - 无传感器 → `true`（不额外限制；由平台兜底）；
    /// - 确证 Critical / 低电量 → `false`（Hard Gate 最高优先，可否决 Burst 提权）。
    pub fn hard_gate_ok(&self, battery_threshold: f32) -> bool {
        if let Some(t) = self.thermal {
            if t.is_critical() {
                return false;
            }
        }
        if let Some(b) = self.battery_level {
            if b < battery_threshold {
                return false;
            }
        }
        true
    }

    /// 资源可用性 [0,1]（AIUtility 六因子之一；N3 `resource_availability`）
    pub fn resource_availability(&self) -> f32 {
        let thermal_factor = match self.thermal {
            None | Some(ThermalState::Nominal) => 1.0,
            Some(ThermalState::Elevated) => 0.6,
            Some(ThermalState::Critical) => 0.0,
        };
        let battery_factor = match self.battery_level {
            None => 1.0,
            Some(b) => b.clamp(0.0, 1.0),
        };
        thermal_factor * battery_factor
    }
}

impl Default for HardwareGateSnapshot {
    fn default() -> Self {
        Self::unknown()
    }
}

/// 硬件传感器契约（E4-A）：实现位于 `auri-capabilities::sensor`
/// （`SysfsBatterySensor` 生产实现 + `MockSensor` CI 确定性实现）。
pub trait HardwareSensor: Send + Sync {
    /// 电量水平 [0,1]（None = 无传感器/不可用）
    fn battery_level(&self) -> Option<f32>;
    /// 热状态（None = 无传感器/不可用）
    fn thermal_state(&self) -> Option<ThermalState>;

    /// 组合快照（默认实现）
    fn snapshot(&self) -> HardwareGateSnapshot {
        HardwareGateSnapshot {
            battery_level: self.battery_level(),
            thermal: self.thermal_state(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_gate_unknown_is_permissive() {
        // 无传感器 → 不额外限制（平台兜底；确证才收紧）
        assert!(HardwareGateSnapshot::unknown().hard_gate_ok(0.15));
        assert_eq!(HardwareGateSnapshot::unknown().resource_availability(), 1.0);
    }

    #[test]
    fn hard_gate_thermal_critical_vetoes() {
        let s = HardwareGateSnapshot {
            battery_level: Some(0.9),
            thermal: Some(ThermalState::Critical),
        };
        assert!(
            !s.hard_gate_ok(0.15),
            "Critical 热否决（Hard Gate 最高优先）"
        );
        assert_eq!(s.resource_availability(), 0.0, "Critical → 资源可用性 0");
    }

    #[test]
    fn hard_gate_low_battery_vetoes() {
        let s = HardwareGateSnapshot {
            battery_level: Some(0.10),
            thermal: Some(ThermalState::Nominal),
        };
        assert!(!s.hard_gate_ok(0.15), "低于电量阈值否决");
        assert!(HardwareGateSnapshot {
            battery_level: Some(0.16),
            thermal: Some(ThermalState::Nominal),
        }
        .hard_gate_ok(0.15));
    }

    #[test]
    fn hard_gate_elevated_degrades_but_permits() {
        let s = HardwareGateSnapshot {
            battery_level: Some(0.5),
            thermal: Some(ThermalState::Elevated),
        };
        assert!(s.hard_gate_ok(0.15), "Elevated 不禁派发（仅降资源可用性）");
        assert!(
            (s.resource_availability() - 0.3).abs() < 1e-6,
            "0.6 × 0.5 = 0.3"
        );
    }

    #[test]
    fn hardware_gate_snapshot_serde_roundtrip() {
        let s = HardwareGateSnapshot {
            battery_level: Some(0.8),
            thermal: Some(ThermalState::Elevated),
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: HardwareGateSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }
}
