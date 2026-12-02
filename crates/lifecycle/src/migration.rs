//! Migration Protocol（lifecycle-protocol §5/§6，LG-06/LG-08）—— 迁移计划 + 原子迁移 + 回滚
//!
//! - LG-06 Data Migration：User Lexicon Schema / Static Dict 格式迁移，可回滚边界内，旧数据零丢失；
//! - LG-08 Atomic Migration：事务边界（备份 → 逐项应用 → 任一失败全部回滚），以单一代次整体生效。

use std::collections::BTreeMap;

/// 迁移涉及的版本类别（§5.2/§5.3）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VersionClass {
    StaticDictionary,
    UserLexiconSchema,
    NgramModel,
    NeuralModel,
    ConfigSchema,
}

/// 单步迁移（旧数据 → 新格式；失败返回 Err，触发整体回滚）
#[derive(Debug, Clone)]
pub struct MigrationStep {
    pub class: VersionClass,
    /// 迁移函数：旧数据 → 新数据；Err = 迁移失败（触发回滚）
    pub migrate: fn(&[u8]) -> Result<Vec<u8>, String>,
}

/// 迁移计划（§5.4 原子性：涉及类别 + 执行顺序）
#[derive(Debug, Clone, Default)]
pub struct MigrationPlan {
    pub steps: Vec<MigrationStep>,
}

impl MigrationPlan {
    pub fn new() -> Self {
        Self { steps: Vec::new() }
    }

    pub fn add(&mut self, class: VersionClass, migrate: fn(&[u8]) -> Result<Vec<u8>, String>) {
        self.steps.push(MigrationStep { class, migrate });
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// 迁移结果（LG-08：失败显式回滚 + 旧数据零丢失）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// 全部迁移原子提交成功
    Migrated,
    /// 迁移失败，已显式回滚（保留旧数据）；附失败原因
    RolledBack(String),
}

/// 数据载荷（class_id → 持久数据；备份/恢复的单位）
pub type MigrationStore = BTreeMap<VersionClass, Vec<u8>>;

/// Atomic Migration（§6，LG-08）：备份 → 逐项应用 → 任一失败全部回滚（零丢失）
pub fn atomic_migrate(plan: &MigrationPlan, store: &mut MigrationStore) -> MigrationOutcome {
    if plan.is_empty() {
        return MigrationOutcome::Migrated;
    }
    // 备份全部涉及项（旧数据零丢失的前提）
    let backup: MigrationStore = plan
        .steps
        .iter()
        .filter_map(|s| store.get(&s.class).cloned().map(|d| (s.class, d)))
        .collect();
    for step in &plan.steps {
        let Some(data) = store.get(&step.class) else {
            return MigrationOutcome::RolledBack(format!(
                "class {:?} 数据缺失，无法迁移",
                step.class
            ));
        };
        match (step.migrate)(data) {
            Ok(new_data) => {
                store.insert(step.class, new_data);
            }
            Err(e) => {
                // 失败 → 恢复全部备份（零丢失）
                for (class, data) in &backup {
                    store.insert(*class, data.clone());
                }
                return MigrationOutcome::RolledBack(format!(
                    "class {:?} 迁移失败，已回滚：{e}",
                    step.class
                ));
            }
        }
    }
    MigrationOutcome::Migrated
}

/// User Lexicon Schema 迁移示例（LG-06）：v1 → v2 前导格式升级（header byte）
pub fn migrate_user_lexicon_v1_to_v2(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.is_empty() {
        return Err("空 User Lexicon 无法迁移".into());
    }
    let mut out = Vec::with_capacity(data.len() + 1);
    out.push(2u8); // schema v2 前导标记
    out.extend_from_slice(data);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with() -> MigrationStore {
        let mut m = MigrationStore::new();
        m.insert(VersionClass::UserLexiconSchema, vec![1u8, 2, 3]);
        m
    }

    #[test]
    fn atomic_migrate_success() {
        let mut plan = MigrationPlan::new();
        plan.add(
            VersionClass::UserLexiconSchema,
            migrate_user_lexicon_v1_to_v2,
        );
        let mut store = store_with();
        assert_eq!(
            atomic_migrate(&plan, &mut store),
            MigrationOutcome::Migrated
        );
        assert_eq!(store[&VersionClass::UserLexiconSchema][0], 2u8); // v2 前导
    }

    #[test]
    fn atomic_migrate_rollback_on_failure_zero_loss() {
        let failing: fn(&[u8]) -> Result<Vec<u8>, String> = |_| Err("损坏".into());
        let mut plan = MigrationPlan::new();
        plan.add(
            VersionClass::UserLexiconSchema,
            migrate_user_lexicon_v1_to_v2,
        );
        plan.add(VersionClass::StaticDictionary, failing);
        let mut store = store_with();
        store.insert(VersionClass::StaticDictionary, vec![9u8, 9]);
        assert!(matches!(
            atomic_migrate(&plan, &mut store),
            MigrationOutcome::RolledBack(_)
        ));
        // 旧数据零丢失（UserLexicon 未被部分生效——仍为 v1 原样）
        assert_eq!(store[&VersionClass::UserLexiconSchema], vec![1u8, 2, 3]);
        assert_eq!(store[&VersionClass::StaticDictionary], vec![9u8, 9]);
    }

    #[test]
    fn empty_plan_is_noop() {
        let mut store = store_with();
        let plan = MigrationPlan::new();
        assert_eq!(
            atomic_migrate(&plan, &mut store),
            MigrationOutcome::Migrated
        );
        assert_eq!(store[&VersionClass::UserLexiconSchema], vec![1u8, 2, 3]);
    }
}
