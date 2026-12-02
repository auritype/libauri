//! auri-lifecycle —— P Lifecycle / Upgrade Plane（G0.12 落位 + E7 完善）
//!
//! 权威依据：`docs/architecture/crate-map.md` §1（crate `lifecycle` = P）。
//! 负责：VersionRegistry（七类版本分离）/ Startup 链 / Compatibility /
//! Migration（Config / Data / Model）/ Activation / Rollback / GC。
//! 版本栅栏（ConfigEpoch / ModelEpoch）取自 `auri-protocol` 身份类型；
//! 本 crate 不持有 Session Actor / live CoreState。
//! 权威源：`docs/protocol/lifecycle-protocol.md` + Gate LG-01–13。
//!
//! E7（2026-08-17，LG 冻结）：VersionRegistry（LG-01/02 多版本并存）+ Manifest（LG-03 L1）
//! + Compatibility::evaluate（LG-04 三态）+ AtomicMigration/DataMigration（LG-06/08）
//! + ModelActivation（LG-07 fallback）+ GarbageCollector（LG-09）+ StartupFlow（LG-03 L1–L5）。

pub mod activation;
pub mod compatibility;
pub mod gc;
pub mod manifest;
pub mod migration;
pub mod startup;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use activation::{ActivationOutcome, ModelRegistry, ModelVersion};
pub use compatibility::{evaluate as evaluate_compatibility, MigrationCapability};
pub use gc::GarbageCollector;
pub use manifest::{Manifest, ManifestRead};
pub use migration::{
    atomic_migrate, migrate_user_lexicon_v1_to_v2, MigrationOutcome, MigrationPlan, MigrationStep,
    MigrationStore, VersionClass,
};
pub use startup::{startup_flow, StartupOutcome};

/// 七类版本分离（lifecycle-protocol §1，LG-01）
///
/// 升级对象至少七类，版本必须彻底分开（不得混用一个版本号）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct VersionRegistry {
    /// App（产品/运行时版本，如 "2.4.0"）
    pub app: String,
    /// Runtime Protocol（Runtime Protocol 版本）
    pub core_protocol: u32,
    /// Static Dictionary（v6.3）
    pub static_dictionary: u32,
    /// User Lexicon Schema
    pub user_lexicon_schema: u32,
    /// Ngram Model
    pub ngram_model: u32,
    /// Neural Model（多版本共存 fallback）
    pub neural_model: u32,
    /// Config Schema
    pub config_schema: u32,
}

impl VersionRegistry {
    pub fn new() -> Self {
        Self {
            app: String::new(),
            core_protocol: 0,
            static_dictionary: 0,
            user_lexicon_schema: 0,
            ngram_model: 0,
            neural_model: 0,
            config_schema: 0,
        }
    }
}

impl Default for VersionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 兼容判定三态（lifecycle-protocol §4，LG-04）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Compatibility {
    Compatible,
    MigrationRequired,
    Incompatible,
}

/// 版本栅栏（VersionRegistry 对外导出，供 Runtime 消费）
///
/// ConfigEpoch / ModelEpoch 与 LifecycleFence 六元中的对应维度联动（§9）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct VersionFences {
    pub config_epoch: auri_protocol::ConfigEpoch,
    pub model_epoch: auri_protocol::ModelEpoch,
}

/// Startup 链（lifecycle-protocol §3，LG-03）：Startup → Manifest → Compatibility
/// → Migration Plan → Atomic Migration → Activate；失败 → Rollback（禁静默降级）。
pub const STARTUP_CHAIN: &[&str] = &[
    "Startup",
    "Manifest",
    "Compatibility",
    "Migration Plan",
    "Atomic Migration",
    "Activate",
    "Rollback",
];

/// Version Store（lifecycle-protocol §2，LG-02）—— 全部七类的**当前激活版本 + 可用版本列表**
///
/// - 多版本并存：每类别保留可用版本列表；激活新版时旧版继续作为 fallback（§2.1）；
/// - 版本号各自独立单调（禁止一刀切）；
/// - `fallback(class)`：激活版之外的最高可用旧版（模型/词典升级回退用）。
#[derive(Debug, Clone, Default)]
pub struct VersionStore {
    /// 当前激活版本组合
    pub active: VersionRegistry,
    /// 可用版本列表（class 名 → 版本号集合；独立单调）
    pub available: BTreeMap<&'static str, Vec<u32>>,
}

impl VersionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册某类别的可用版本（独立单调：插入即排序去重）
    pub fn add_available(&mut self, class: &'static str, version: u32) {
        let list = self.available.entry(class).or_default();
        if !list.contains(&version) {
            list.push(version);
            list.sort_unstable();
        }
    }

    /// 当前激活版本的某类别版本号（缺省 0）
    pub fn active_version(&self, class: &'static str) -> u32 {
        match class {
            "app" => 0, // App 为语义字符串，不参与数值栅栏
            "core_protocol" => self.active.core_protocol,
            "static_dictionary" => self.active.static_dictionary,
            "user_lexicon_schema" => self.active.user_lexicon_schema,
            "ngram_model" => self.active.ngram_model,
            "neural_model" => self.active.neural_model,
            "config_schema" => self.active.config_schema,
            _ => 0,
        }
    }

    /// fallback：激活版之外的最高可用旧版（多版本并存；无 → None）
    pub fn fallback(&self, class: &'static str) -> Option<u32> {
        let active = self.active_version(class);
        self.available
            .get(class)
            .and_then(|list| list.iter().rev().copied().find(|v| *v != active))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_registry_seven_classes() {
        let r = VersionRegistry::new();
        assert_eq!(r.core_protocol, 0);
        assert_eq!(r.config_schema, 0);
    }

    #[test]
    fn startup_chain_order() {
        assert_eq!(STARTUP_CHAIN[0], "Startup");
        assert_eq!(STARTUP_CHAIN.last(), Some(&"Rollback"));
    }

    #[test]
    fn version_store_multi_version_fallback() {
        let mut store = VersionStore::new();
        store.active.neural_model = 3;
        store.add_available("neural_model", 2);
        store.add_available("neural_model", 3);
        store.add_available("neural_model", 1);
        // 激活 3，fallback = 2（激活版之外最高）
        assert_eq!(store.fallback("neural_model"), Some(2));
        assert_eq!(store.active_version("neural_model"), 3);
    }
}
