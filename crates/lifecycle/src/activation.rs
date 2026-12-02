//! Model Activation（lifecycle-protocol §5.3/§7，LG-07）—— 多版本共存 fallback + 激活回退
//!
//! 激活流程：校验 → 原子切换 → 生效；激活失败 → 回退旧版（fallback，§2.1 多版本并存）。
//! 激活以 `ModelEpoch` 栅栏发布（`auri-protocol` 身份类型）；不阻塞 Critical Path（LG-12）。

use std::collections::BTreeMap;

use auri_protocol::ModelEpoch;

/// 模型版本（多版本并存：激活版 + fallback 列表）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelVersion {
    pub version: u32,
    /// 模型句柄（E7 阶段以版本号占位；真实侧为 ONNX/Candle 会话句柄）
    pub handle: String,
}

/// 激活结果（LG-07）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// 激活成功（新版本生效，旧版保留为 fallback）
    Activated(ModelEpoch),
    /// 激活失败，已回退旧版（fallback 生效；附原因）
    RolledBackToFallback {
        fallback_version: u32,
        reason: String,
    },
}

/// 模型注册表（LG-02 多版本并存 + LG-07 激活）
#[derive(Debug, Clone, Default)]
pub struct ModelRegistry {
    /// 全部可用版本（version → 句柄）
    pub available: BTreeMap<u32, ModelVersion>,
    /// 当前激活版本
    pub active: Option<u32>,
}

impl ModelRegistry {
    pub fn new() -> Self {
        Self {
            available: BTreeMap::new(),
            active: None,
        }
    }

    pub fn add_available(&mut self, version: u32, handle: String) {
        self.available
            .insert(version, ModelVersion { version, handle });
    }

    /// 激活新版本（§7）：校验可用 → 原子切换 → 生效；失败 → 回退旧版（fallback 保留）
    pub fn activate(
        &mut self,
        target: u32,
        validate: fn(&ModelVersion) -> bool,
    ) -> ActivationOutcome {
        let Some(new_ver) = self.available.get(&target).cloned() else {
            let fb = self.active.unwrap_or(0);
            return ActivationOutcome::RolledBackToFallback {
                fallback_version: fb,
                reason: format!("目标模型 v{target} 不可用"),
            };
        };
        if !validate(&new_ver) {
            // 校验失败 → 回退旧版（旧版仍在 available，多版本并存 fallback）
            let fb = self.active.unwrap_or(0);
            return ActivationOutcome::RolledBackToFallback {
                fallback_version: fb,
                reason: format!("模型 v{target} 校验失败"),
            };
        }
        // 原子切换：旧版保留在 available（fallback），激活指向新版
        let old = self.active;
        self.active = Some(target);
        // 激活失败模拟（真实侧加载模型句柄失败）：回退
        if !self.available.contains_key(&target) {
            self.active = old;
            return ActivationOutcome::RolledBackToFallback {
                fallback_version: old.unwrap_or(0),
                reason: "加载失败".into(),
            };
        }
        // ModelEpoch 栅栏发布（E7：auri-protocol 身份；此处以 target 版本代次表示）
        ActivationOutcome::Activated(ModelEpoch(target as u64))
    }

    /// 当前 fallback（激活版之外的最高可用旧版；LG-02 多版本并存）
    pub fn fallback(&self) -> Option<u32> {
        self.available
            .keys()
            .rev()
            .copied()
            .find(|v| Some(*v) != self.active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_validate(_v: &ModelVersion) -> bool {
        true
    }
    fn bad_validate(_v: &ModelVersion) -> bool {
        false
    }

    #[test]
    fn activate_success_keeps_fallback() {
        let mut reg = ModelRegistry::new();
        reg.add_available(2, "v2".into());
        reg.add_available(3, "v3".into());
        reg.active = Some(2);
        assert_eq!(
            reg.activate(3, ok_validate),
            ActivationOutcome::Activated(ModelEpoch(3))
        );
        assert_eq!(reg.active, Some(3));
        assert_eq!(reg.fallback(), Some(2)); // 旧版保留 fallback
    }

    #[test]
    fn activate_validate_failure_rolls_back() {
        let mut reg = ModelRegistry::new();
        reg.add_available(2, "v2".into());
        reg.add_available(3, "v3".into());
        reg.active = Some(2);
        assert!(matches!(
            reg.activate(3, bad_validate),
            ActivationOutcome::RolledBackToFallback {
                fallback_version: 2,
                ..
            }
        ));
        assert_eq!(reg.active, Some(2)); // 回退旧版
    }

    #[test]
    fn activate_missing_target_rolls_back() {
        let mut reg = ModelRegistry::new();
        reg.add_available(2, "v2".into());
        reg.active = Some(2);
        assert!(matches!(
            reg.activate(99, ok_validate),
            ActivationOutcome::RolledBackToFallback {
                fallback_version: 2,
                ..
            }
        ));
    }
}
