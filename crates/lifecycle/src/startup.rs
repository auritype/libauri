//! Startup Protocol（lifecycle-protocol §3，LG-03）—— 启动链执行器
//!
//! ```text
//! Startup → Manifest → Compatibility Check → Migration Plan → Atomic Migration → Activate
//!                     │                                     │
//!                     └──────────── 失败 → Rollback（禁「读失败→默认配置」静默降级）┘
//! ```
//!
//! 条款 L1–L5：L1 读 Manifest（不可读→显式失败）；L2 兼容判定（不兼容→拒绝/显式迁移）；
//! L3 生成迁移计划；L4 原子迁移；L5 全部提交后才 Activate（任一失败→Rollback）。

use crate::compatibility;
use crate::manifest::Manifest;
use crate::migration::{atomic_migrate, MigrationOutcome, MigrationPlan, MigrationStore};
use crate::{Compatibility, VersionRegistry};

/// 启动链结果（LG-03）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupOutcome {
    /// 启动成功（新版本组合激活）
    Activated(VersionRegistry),
    /// Manifest 缺失/不可读 → 显式失败（禁止静默降级，L1/LG-11 禁 1）
    ManifestUnavailable(String),
    /// 版本组合不兼容 → 拒绝启动（L2）
    Incompatible(VersionRegistry),
    /// 迁移失败 → 显式回滚（L4/L5），旧数据零丢失
    RolledBack(String),
}

/// 启动链执行（L1–L5）
///
/// - `manifest`：已读取的 Manifest（L1 读取由调用方经 `Manifest::read()` 完成；
///   不可读 → 调用方以 `ManifestUnavailable` 显式失败，不静默降级）；
/// - `migrate`：可选迁移函数（E7 阶段以默认空实现注入；真实侧由各 Plane 提供）
pub fn startup_flow(
    manifest: &Manifest,
    migrate: Option<&MigrationPlan>,
    store: &mut MigrationStore,
) -> StartupOutcome {
    // L1：Manifest 已由调用方读取（Manifest::read 缺失→Unavailable，禁静默降级）

    // L2：兼容判定
    match compatibility::evaluate(&manifest.current, &manifest.target) {
        Compatibility::Incompatible => {
            return StartupOutcome::Incompatible(manifest.target.clone())
        }
        Compatibility::Compatible => {
            // 无迁移 → 直接 Activate
            return StartupOutcome::Activated(manifest.target.clone());
        }
        Compatibility::MigrationRequired => {}
    }

    // L3/L4：迁移计划 + 原子迁移
    let Some(plan) = migrate else {
        // 需要迁移但无计划 → 显式回滚（不静默跳过）
        return StartupOutcome::RolledBack("需要迁移但无迁移计划".into());
    };
    match atomic_migrate(plan, store) {
        MigrationOutcome::Migrated => {
            // L5：全部提交后 Activate
            StartupOutcome::Activated(manifest.target.clone())
        }
        MigrationOutcome::RolledBack(reason) => StartupOutcome::RolledBack(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::{migrate_user_lexicon_v1_to_v2, VersionClass};

    fn manifest_same() -> Manifest {
        let v = VersionRegistry::new();
        Manifest::new(v.clone(), v)
    }

    fn manifest_target_newer() -> Manifest {
        let cur = VersionRegistry::new();
        let mut target = VersionRegistry::new();
        target.user_lexicon_schema = cur.user_lexicon_schema + 1;
        Manifest::new(cur, target)
    }

    #[test]
    fn startup_activates_when_compatible() {
        let m = manifest_same();
        let mut store = MigrationStore::new();
        assert_eq!(
            startup_flow(&m, None, &mut store),
            StartupOutcome::Activated(VersionRegistry::new())
        );
    }

    #[test]
    fn startup_migrates_when_required() {
        let m = manifest_target_newer();
        let mut plan = MigrationPlan::new();
        plan.add(
            VersionClass::UserLexiconSchema,
            migrate_user_lexicon_v1_to_v2,
        );
        let mut store = MigrationStore::new();
        store.insert(VersionClass::UserLexiconSchema, vec![1u8, 2]);
        // Activated 返回 target（user_lexicon_schema = 1）
        let target = VersionRegistry::new();
        let expected = VersionRegistry {
            user_lexicon_schema: target.user_lexicon_schema + 1,
            ..target
        };
        assert_eq!(
            startup_flow(&m, Some(&plan), &mut store),
            StartupOutcome::Activated(expected)
        );
        // 迁移生效（v2 前导）
        assert_eq!(store[&VersionClass::UserLexiconSchema][0], 2u8);
    }

    #[test]
    fn startup_rolls_back_on_migration_failure() {
        let m = manifest_target_newer();
        let failing: fn(&[u8]) -> Result<Vec<u8>, String> = |_| Err("损坏".into());
        let mut plan = MigrationPlan::new();
        plan.add(VersionClass::UserLexiconSchema, failing);
        let mut store = MigrationStore::new();
        store.insert(VersionClass::UserLexiconSchema, vec![1u8, 2]);
        assert!(matches!(
            startup_flow(&m, Some(&plan), &mut store),
            StartupOutcome::RolledBack(_)
        ));
        // 旧数据零丢失
        assert_eq!(store[&VersionClass::UserLexiconSchema], vec![1u8, 2]);
    }

    #[test]
    fn startup_requires_plan_when_migration_needed() {
        let m = manifest_target_newer();
        let mut store = MigrationStore::new();
        assert!(matches!(
            startup_flow(&m, None, &mut store),
            StartupOutcome::RolledBack(_)
        ));
    }
}
