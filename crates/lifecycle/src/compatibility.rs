//! Compatibility Check（lifecycle-protocol §4，LG-04）—— 三态判定矩阵
//!
//! 判定目标版本组合（七类）的兼容性：COMPATIBLE / MIGRATION_REQUIRED / INCOMPATIBLE。
//! - Core Protocol 差异 → INCOMPATIBLE（协议面不可迁移，须显式升级路径）；
//! - Static Dict / User Lexicon Schema / Ngram / Neural / Config Schema 差异 →
//!   MIGRATION_REQUIRED（格式/schema/模型/配置可迁移，且模型多版本共存 fallback）；
//! - 全部一致 → COMPATIBLE（直接 Activate）。

use crate::{Compatibility, VersionRegistry};

/// 兼容判定（LG-04）
pub fn evaluate(current: &VersionRegistry, target: &VersionRegistry) -> Compatibility {
    // Core Protocol 面：不同 → INCOMPATIBLE（核心协议版本不可静默迁移）
    if current.core_protocol != target.core_protocol {
        return Compatibility::Incompatible;
    }
    // 其余类别：任一不同 → MIGRATION_REQUIRED（可迁移：dict/schema/model/config）
    let same = current.static_dictionary == target.static_dictionary
        && current.user_lexicon_schema == target.user_lexicon_schema
        && current.ngram_model == target.ngram_model
        && current.neural_model == target.neural_model
        && current.config_schema == target.config_schema;
    if same {
        Compatibility::Compatible
    } else {
        Compatibility::MigrationRequired
    }
}

/// 兼容矩阵的各类别迁移能力（LG-04 细化；供 Migration Plan 决定涉及类别）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationCapability {
    /// Static Dictionary 格式可迁移（v6.x 格式升级）
    pub static_dict: bool,
    /// User Lexicon Schema 可迁移
    pub user_lexicon: bool,
    /// Ngram / Neural 模型可切换（多版本共存 fallback）
    pub model: bool,
    /// Config Schema 可迁移（分域 epoch）
    pub config: bool,
}

impl Default for MigrationCapability {
    fn default() -> Self {
        Self {
            static_dict: true,
            user_lexicon: true,
            model: true,
            config: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> VersionRegistry {
        VersionRegistry::new()
    }

    #[test]
    fn compatible_when_all_same() {
        let v = base();
        assert_eq!(evaluate(&v, &v), Compatibility::Compatible);
    }

    #[test]
    fn core_protocol_diff_is_incompatible() {
        let cur = base();
        let mut target = base();
        target.core_protocol = cur.core_protocol + 1;
        assert_eq!(evaluate(&cur, &target), Compatibility::Incompatible);
    }

    #[test]
    fn schema_diff_is_migration_required() {
        let cur = base();
        let mut target = base();
        target.user_lexicon_schema += 1;
        assert_eq!(evaluate(&cur, &target), Compatibility::MigrationRequired);
        target = base();
        target.config_schema += 1;
        assert_eq!(evaluate(&cur, &target), Compatibility::MigrationRequired);
    }

    #[test]
    fn model_diff_is_migration_required_with_fallback() {
        let cur = base();
        let mut target = base();
        target.neural_model += 1;
        // 模型多版本共存：可迁移（fallback 保留旧版）
        assert_eq!(evaluate(&cur, &target), Compatibility::MigrationRequired);
        let _ = MigrationCapability::default();
    }
}
