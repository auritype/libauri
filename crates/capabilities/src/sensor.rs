//! 硬件传感器实现（E4-A）—— `HardwareSensor` 契约的生产/测试实现
//!
//! 契约：`kernel::protocol::hardware::{HardwareSensor, HardwareGateSnapshot, ThermalState}`。
//! - `SysfsBatterySensor`：Linux sysfs 只读（`/sys/class/power_supply/BAT*/capacity` +
//!   `/sys/class/thermal/thermal_zone*/temp`）；**无传感器/无权限/非 Linux → 优雅 None**
//!   （不额外限制，由平台兜底）；
//! - `MockSensor`：确定性测试实现（CI 可复现）；
//! - 零新依赖（std::fs 只读）；不 panic、不阻塞（读取失败即 None）。

use kernel::protocol::hardware::{HardwareGateSnapshot, HardwareSensor, ThermalState};

/// Linux sysfs 电池/热传感器（生产实现）
///
/// 桌面无电池环境 → `battery_level = None`（不额外限制）；容器/无权限 → None。
#[derive(Debug, Clone, Copy, Default)]
pub struct SysfsBatterySensor;

impl SysfsBatterySensor {
    pub fn new() -> Self {
        Self
    }

    fn read_capacity() -> Option<f32> {
        for bat in ["BAT0", "BAT1", "BAT2"] {
            let path = format!("/sys/class/power_supply/{bat}/capacity");
            if let Ok(s) = std::fs::read_to_string(&path) {
                if let Ok(cap) = s.trim().parse::<f32>() {
                    return Some((cap / 100.0).clamp(0.0, 1.0));
                }
            }
        }
        None
    }

    fn read_thermal() -> Option<ThermalState> {
        for zone in 0..3 {
            let path = format!("/sys/class/thermal/thermal_zone{zone}/temp");
            if let Ok(s) = std::fs::read_to_string(&path) {
                // 单位：µ°C
                if let Ok(t) = s.trim().parse::<f32>() {
                    let celsius = t / 1000.0;
                    return Some(if celsius < 60.0 {
                        ThermalState::Nominal
                    } else if celsius < 80.0 {
                        ThermalState::Elevated
                    } else {
                        ThermalState::Critical
                    });
                }
            }
        }
        None
    }
}

impl HardwareSensor for SysfsBatterySensor {
    fn battery_level(&self) -> Option<f32> {
        Self::read_capacity()
    }

    fn thermal_state(&self) -> Option<ThermalState> {
        Self::read_thermal()
    }
}

/// 确定性 Mock 传感器（CI/单测；N5 禁不可复现向量同源纪律）
#[derive(Debug, Clone, Copy)]
pub struct MockSensor {
    battery: Option<f32>,
    thermal: Option<ThermalState>,
}

impl MockSensor {
    /// 构造（battery ∈ [0,1] 钳制；None = 无传感器）
    pub fn new(battery: Option<f32>, thermal: Option<ThermalState>) -> Self {
        Self {
            battery: battery.map(|b| b.clamp(0.0, 1.0)),
            thermal,
        }
    }

    /// 无传感器 Mock（不额外限制）
    pub fn unknown() -> Self {
        Self {
            battery: None,
            thermal: None,
        }
    }
}

impl Default for MockSensor {
    fn default() -> Self {
        Self::unknown()
    }
}

impl HardwareSensor for MockSensor {
    fn battery_level(&self) -> Option<f32> {
        self.battery
    }

    fn thermal_state(&self) -> Option<ThermalState> {
        self.thermal
    }
}

/// 组合快照便捷函数（测试/接线用）
pub fn snapshot_of(sensor: &dyn HardwareSensor) -> HardwareGateSnapshot {
    sensor.snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_sensor_deterministic() {
        let m = MockSensor::new(Some(0.5), Some(ThermalState::Nominal));
        assert_eq!(m.battery_level(), Some(0.5));
        assert_eq!(m.thermal_state(), Some(ThermalState::Nominal));
        let s1 = snapshot_of(&m);
        let s2 = snapshot_of(&m);
        assert_eq!(s1, s2, "确定性可复现");
    }

    #[test]
    fn mock_sensor_clamps_battery() {
        let m = MockSensor::new(Some(1.7), None);
        assert_eq!(m.battery_level(), Some(1.0), "电量钳制 [0,1]");
        let m2 = MockSensor::new(Some(-0.5), None);
        assert_eq!(m2.battery_level(), Some(0.0));
    }

    #[test]
    fn sysfs_sensor_graceful_on_absent_sensor() {
        // 桌面/容器无电池/热区文件 → None（不额外限制，不 panic 不阻塞）
        let s = SysfsBatterySensor::new();
        let snap = s.snapshot();
        assert!(
            snap.hard_gate_ok(0.15),
            "无传感器 → Hard Gate 放行（平台兜底）"
        );
        // 资源可用性：无传感器 → 1.0（不惩罚）
        assert_eq!(snap.resource_availability(), 1.0);
    }
}
