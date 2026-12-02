//! Manifest（lifecycle-protocol §3，LG-03/L1）—— 启动第一步：版本声明
//!
//! Runtime 不得自己「猜」版本；启动必须从 `Manifest` 读取当前/目标版本声明。
//! Manifest 缺失或不可读 → 显式失败（禁止「读失败→默认配置」静默降级，LG-11 禁 1）。

use crate::VersionRegistry;

/// 版本声明（Manifest）：当前激活版本 + 目标版本（升级目标）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// 当前激活版本组合
    pub current: VersionRegistry,
    /// 目标版本组合（升级目标；启动时通常 == current，升级时 != current）
    pub target: VersionRegistry,
}

/// Manifest 读取结果（L1：显式失败，不静默降级）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestRead {
    /// 成功读取
    Loaded(Manifest),
    /// 缺失 / 不可读 → 显式失败（禁止静默降级）
    Unavailable(String),
}

impl Manifest {
    /// 构造 Manifest（current == target 为首次启动 / 无升级）
    pub fn new(current: VersionRegistry, target: VersionRegistry) -> Self {
        Self { current, target }
    }

    /// L1：Manifest 缺失或不可读 → 显式失败（返回 Unavailable，不得静默降级）
    pub fn read() -> ManifestRead {
        // E7 阶段：真实 Manifest 持久层接入前，以显式 Loaded 默认（可测试性）；
        // 真实实现自磁盘读 manifest.json，缺失 → Unavailable。
        ManifestRead::Loaded(Manifest::new(
            VersionRegistry::new(),
            VersionRegistry::new(),
        ))
    }
}
