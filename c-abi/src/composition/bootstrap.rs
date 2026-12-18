//! 装配引导（Composition Root）—— 会话装配与词典解析引导。
//!
//! 规则（P0-3）：
//! 1. 装配职责归一：集中管理词法存储加载、配置注入与依赖装配，不参与会话运行时的业务状态推进。
//! 2. 纯粹依赖注入：显式将 Service Registry 与 Profile Registry 创建的服务对象注入 Scheduler。

use std::sync::{Arc, OnceLock};

use auri_capabilities::emoji::{embedded_catalog, EmojiCatalog};
use auri_config::ConfigContext;
use kernel::protocol::{CodeSpace, DecodeService};
use kernel::runtime::Scheduler;

use crate::composition::profile_registry;

/// 词典根解析结果（`load_lexicons_from_config` 与守卫测试 / 哨兵共用）。
#[derive(Debug)]
pub(crate) enum LexiconResolution {
    /// 解析到有效词典根（`pinyin/manifest.json` 与 `segments/base-1.alx` 存在，即 AURILEX 发布根）。
    Found(std::path::PathBuf),
    /// `AURI_LEXICON_ROOT=""` 显式禁用（唯一冒烟入口，见 `make test-fast`）。
    Disabled,
    /// 解析链全部失败。
    Missing,
}

/// `root` 是否为有效词典根：镜像 `load_lexicons` 的接受条件（`pinyin/` 是 AURILEX 发布根）。
/// A lexicon root is valid for a code space when it has both `manifest.json`
/// and `segments/base-1.alx`. The segment requirement matters: a fresh
/// `auritype-data` clone tracks `manifest.json` before any fetch, and picking
/// such a manifest-only root would only fail later at load time.
pub(crate) fn lexicon_root_valid_for(root: &std::path::Path, code_space: CodeSpace) -> bool {
    let space = root.join(code_space.as_str());
    space.join("manifest.json").is_file() && space.join("segments").join("base-1.alx").is_file()
}

/// 从 `walk_start` 起向上 ≤8 层查找仓库布局的词库根（dev 布局）：本仓
/// `{ancestor}/data/lexicons`（构建/拉取产物），以及同级 `auritype-data` 仓的
/// 暂存区 `{ancestor}/../auritype-data/lexicons`（与本仓平级时）或工作区容器
/// `{ancestor}/auritype-data/lexicons`（cwd 在同级前端仓内时，向上走到工作区根）。
pub(crate) fn discover_repo_lexicon_root_for(
    walk_start: &std::path::Path,
    code_space: CodeSpace,
) -> Option<std::path::PathBuf> {
    let mut cur = Some(walk_start.to_path_buf());
    for _ in 0..8 {
        let dir = cur?;
        let candidates = [
            dir.join("data").join("lexicons"),
            dir.join("..").join("auritype-data").join("lexicons"),
            dir.join("auritype-data").join("lexicons"),
        ];
        for candidate in candidates {
            if lexicon_root_valid_for(&candidate, code_space) {
                // Sibling candidates contain `..`; normalize for stable logs/env.
                return Some(candidate.canonicalize().unwrap_or(candidate));
            }
        }
        cur = dir.parent().map(|p| p.to_path_buf());
    }
    None
}

/// 解析链核心（参数化以便单测，见 `crate::tests::fidelity`）：
/// 1. env 非空有效 → Found；非空无效 → Missing（**不回落**，显式覆盖为最终裁决：
///    写错路径由哨兵置红，而非悄悄换用其他词典）；
/// 2. env 显式空串 → Disabled；
/// 3. CWD 向上 ≤8 层 `data/lexicons`（含同级 `auritype-data` 仓暂存区）→ Found；
/// 4. `configured_root` 非空有效 → Found（config 兜底）；
/// 5. 否则 Missing。
pub(crate) fn resolve_lexicon_root_inner(
    env: Result<String, std::env::VarError>,
    walk_start: &std::path::Path,
    configured_root: &str,
) -> LexiconResolution {
    resolve_lexicon_root_inner_for(env, walk_start, configured_root, CodeSpace::Pinyin)
}

pub(crate) fn resolve_lexicon_root_inner_for(
    env: Result<String, std::env::VarError>,
    walk_start: &std::path::Path,
    configured_root: &str,
    code_space: CodeSpace,
) -> LexiconResolution {
    if let Ok(root) = env {
        if root.is_empty() {
            return LexiconResolution::Disabled;
        }
        let p = std::path::PathBuf::from(root);
        return if lexicon_root_valid_for(&p, code_space) {
            LexiconResolution::Found(p)
        } else {
            LexiconResolution::Missing
        };
    }
    if let Some(found) = discover_repo_lexicon_root_for(walk_start, code_space) {
        return LexiconResolution::Found(found);
    }
    if !configured_root.is_empty() {
        let p = std::path::PathBuf::from(configured_root);
        if lexicon_root_valid_for(&p, code_space) {
            return LexiconResolution::Found(p);
        }
    }
    LexiconResolution::Missing
}

/// 以真实进程环境解析词典根（env + CWD + config 兜底）。
pub(crate) fn resolve_lexicon_root(config_ctx: &ConfigContext) -> LexiconResolution {
    resolve_lexicon_root_for(config_ctx, CodeSpace::Pinyin)
}

pub(crate) fn resolve_lexicon_root_for(
    config_ctx: &ConfigContext,
    code_space: CodeSpace,
) -> LexiconResolution {
    resolve_lexicon_root_inner_for(
        std::env::var("AURI_LEXICON_ROOT"),
        &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        &config_ctx.core_config().lexicon_root,
        code_space,
    )
}

/// 按解析链加载所有可用词库（pinyin + wubi）：env 覆盖 / 仓库 `data/lexicons` /
/// `config.lexicon_root`（best-effort：加载失败仅告警，不阻断会话）。
pub(crate) fn load_lexicons_from_config(decode: &dyn DecodeService, config_ctx: &ConfigContext) {
    match resolve_lexicon_root(config_ctx) {
        LexiconResolution::Found(root) => {
            let root = root.to_string_lossy();
            if let Err(e) = decode.load_lexicons(&root) {
                eprintln!("[auri] 词库加载失败 (root={root}): {e}");
            }
        }
        LexiconResolution::Disabled => {}
        LexiconResolution::Missing => {
            tracing::info!(
                "未发现词典（AURI_LEXICON_ROOT / 仓库 data/lexicons（含同级 auritype-data）/ config.lexicon_root 均未命中）"
            );
        }
    }
}

/// Emoji 运行时目录解析结果。
#[derive(Debug)]
pub(crate) enum EmojiResolution {
    Found(std::path::PathBuf),
    /// `AURI_EMOJI_PATH=""` 显式关闭（冒烟/诊断）。
    Disabled,
    Missing,
}

/// 从 `walk_start` 起向上 ≤8 层查找运行时或拆仓后的 emoji 目录。
pub(crate) fn discover_repo_emoji_path(walk_start: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut cur = Some(walk_start.to_path_buf());
    for _ in 0..8 {
        let dir = cur?;
        for candidate in [
            dir.join("runtime")
                .join("data")
                .join("emoji")
                .join("emoji.bin"),
            dir.join("data").join("emoji").join("emoji.bin"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        cur = dir.parent().map(|p| p.to_path_buf());
    }
    None
}

/// 参数化解析链（便于单测）：
/// 1. `AURI_EMOJI_PATH` 非空有效 → Found；空串 → Disabled；非空无效 → Missing；
/// 2. CWD 向上开发树探测；
/// 3. `configured`（CoreConfig 默认 `/usr/share/auritype/emoji/emoji.bin`）；
/// 4. 否则 Missing。
pub(crate) fn resolve_emoji_path_inner(
    env: Result<String, std::env::VarError>,
    walk_start: &std::path::Path,
    configured: &str,
) -> EmojiResolution {
    if let Ok(path) = env {
        if path.is_empty() {
            return EmojiResolution::Disabled;
        }
        let path = std::path::PathBuf::from(path);
        return if path.is_file() {
            EmojiResolution::Found(path)
        } else {
            EmojiResolution::Missing
        };
    }
    if let Some(path) = discover_repo_emoji_path(walk_start) {
        return EmojiResolution::Found(path);
    }
    if !configured.is_empty() {
        let path = std::path::PathBuf::from(configured);
        if path.is_file() {
            return EmojiResolution::Found(path);
        }
    }
    EmojiResolution::Missing
}

pub(crate) fn resolve_emoji_path(config_ctx: &ConfigContext) -> EmojiResolution {
    resolve_emoji_path_inner(
        std::env::var("AURI_EMOJI_PATH"),
        &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        &config_ctx.core_config().emoji_dict_path,
    )
}

fn load_emoji_catalog(config_ctx: &ConfigContext) -> Arc<EmojiCatalog> {
    match resolve_emoji_path(config_ctx) {
        EmojiResolution::Found(path) => match EmojiCatalog::from_path(&path) {
            Ok(catalog) => Arc::new(catalog),
            Err(err) => {
                tracing::warn!(
                    "emoji catalog load failed at {}: {err}; using embedded catalog",
                    path.display()
                );
                Arc::new(embedded_catalog())
            }
        },
        EmojiResolution::Disabled => Arc::new(EmojiCatalog::empty()),
        EmojiResolution::Missing => {
            tracing::info!(
                "emoji catalog not found (AURI_EMOJI_PATH / repo runtime data / config); using embedded catalog"
            );
            Arc::new(embedded_catalog())
        }
    }
}

/// Process-wide catalog: the first session resolves and loads; all later
/// sessions share the same `Arc` (no per-focus parse/allocation).
pub(crate) fn shared_emoji_catalog(config_ctx: &ConfigContext) -> Arc<EmojiCatalog> {
    static CATALOG: OnceLock<Arc<EmojiCatalog>> = OnceLock::new();
    CATALOG
        .get_or_init(|| load_emoji_catalog(config_ctx))
        .clone()
}

/// 为调度器注入当前 Profile 的配置与个性化服务。
pub(crate) fn inject_profile_config(scheduler: &mut Scheduler, ctx: &ConfigContext) {
    let cfg = ctx.core_config().clone();
    let user_dict_path = cfg.user_dict_path.clone();
    scheduler.flush_personalization();
    let personalization = profile_registry::personalization_for(
        cfg.segment_habit_path.as_deref(),
        cfg.input_history_path.as_deref(),
    );
    scheduler.bind_segment_habit(personalization.habit());
    scheduler.bind_input_history(personalization.history());
    let drained = scheduler.drain_personalization_inbox();
    if drained > 0 {
        tracing::info!("personalization inbox applied {drained} request(s)");
    }
    let _ = scheduler.set_config(cfg.clone());
    // Bind after set_config so a deferred variant keeps the committed code space.
    // apply_config_fields rebinds only when that committed space actually changes.
    if let Some(dir) = user_dict_path.as_deref() {
        let space = if scheduler.is_table() {
            scheduler.config().wubi.variant.code_space()
        } else {
            CodeSpace::Pinyin
        };
        scheduler.bind_user_dict(dir, space);
    }
    if scheduler.is_table() {
        install_table_surface_scorer(scheduler, &cfg);
    } else {
        install_sync_filter(scheduler, &cfg);
    }
}

fn install_table_surface_scorer(
    scheduler: &mut Scheduler,
    cfg: &kernel::protocol::config::CoreConfig,
) {
    scheduler.clear_table_surface_scorer();
    let Some(path) = cfg.fast_filter_model_path.as_deref() else {
        return;
    };
    let Some(scorer) = crate::abi::shim::table_surface::TableFourMScorer::new_verified(
        path,
        cfg.fast_filter_model_sha256.as_deref(),
        crate::abi::shim::table_surface::TABLE_SURFACE_DEADBAND,
    ) else {
        // Deadband 0 or missing model: leave table order alone.
        return;
    };
    scheduler.set_table_surface_scorer(Arc::new(scorer));
}

fn install_sync_filter(scheduler: &mut Scheduler, cfg: &kernel::protocol::config::CoreConfig) {
    let signature = sync_filter_signature(cfg);
    // Unrelated config changes must not rebuild the filter or reset its
    // per-session prefix/EWMA state.
    if scheduler.sync_filter_signature() == Some(signature) {
        return;
    }
    // Always clear first: a failed/missing model or `margin = 0` must not leave
    // a previous filter running with stale weights or margins.
    scheduler.clear_sync_filter();
    let Some(path) = cfg.fast_filter_model_path.as_deref() else {
        return;
    };
    let margin = if cfg.fast_filter_margin > 0.0 {
        cfg.fast_filter_margin
    } else {
        cfg.neural_filter_margin
    };
    let stable_margin = if cfg.fast_filter_stable_margin > 0.0 {
        cfg.fast_filter_stable_margin
    } else {
        margin
    };
    let stable_first_char_margin = if cfg.fast_filter_stable_first_char_margin > 0.0 {
        cfg.fast_filter_stable_first_char_margin
    } else {
        stable_margin
    };
    let stable_cross_margin = if cfg.fast_filter_stable_cross_margin > 0.0 {
        cfg.fast_filter_stable_cross_margin
    } else {
        stable_margin
    };
    let stable_prefix_margin = if cfg.fast_filter_stable_prefix_margin > 0.0 {
        cfg.fast_filter_stable_prefix_margin
    } else {
        stable_margin
    };
    let first_char_margin = if cfg.fast_filter_first_char_margin > 0.0 {
        cfg.fast_filter_first_char_margin
    } else {
        margin
    };
    let row_margin = if cfg.fast_filter_row_margin >= 0.0 {
        cfg.fast_filter_row_margin
    } else {
        margin
    };
    let Some(filter) = crate::abi::shim::sync_filter::SyncFourMFilter::new_verified(
        path,
        margin,
        stable_margin,
        stable_first_char_margin,
        stable_cross_margin,
        stable_prefix_margin,
        first_char_margin,
        row_margin,
        cfg.fast_filter_local_margin,
        cfg.fast_filter_model_sha256.as_deref(),
    )
    .map(|filter| filter.with_stable_override(cfg.fast_filter_sync_slot0_experiment)) else {
        tracing::warn!(
            path,
            "4M sync filter unavailable; key path stays unfiltered"
        );
        return;
    };
    scheduler.set_sync_filter_with_signature(Arc::new(filter), signature);
}

fn sync_filter_signature(cfg: &kernel::protocol::config::CoreConfig) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cfg.fast_filter_model_path.hash(&mut hasher);
    cfg.fast_filter_margin.to_bits().hash(&mut hasher);
    cfg.fast_filter_stable_margin.to_bits().hash(&mut hasher);
    cfg.fast_filter_stable_first_char_margin
        .to_bits()
        .hash(&mut hasher);
    cfg.fast_filter_stable_cross_margin
        .to_bits()
        .hash(&mut hasher);
    cfg.fast_filter_stable_prefix_margin
        .to_bits()
        .hash(&mut hasher);
    cfg.fast_filter_first_char_margin
        .to_bits()
        .hash(&mut hasher);
    cfg.fast_filter_row_margin.to_bits().hash(&mut hasher);
    cfg.fast_filter_local_margin.to_bits().hash(&mut hasher);
    cfg.fast_filter_model_sha256.hash(&mut hasher);
    cfg.fast_filter_sync_slot0_experiment.hash(&mut hasher);
    cfg.fast_filter_budget_us.hash(&mut hasher);
    hasher.finish()
}

/// 全进程共享的中/英状态记录。
#[cfg(not(test))]
pub(crate) fn process_mode_memory(
) -> Arc<std::sync::Mutex<kernel::runtime::mode_memory::ModeMemory>> {
    static CELL: std::sync::OnceLock<
        Arc<std::sync::Mutex<kernel::runtime::mode_memory::ModeMemory>>,
    > = std::sync::OnceLock::new();
    CELL.get_or_init(|| {
        Arc::new(std::sync::Mutex::new(
            kernel::runtime::mode_memory::ModeMemory::default(),
        ))
    })
    .clone()
}

#[cfg(test)]
mod emoji_tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "auri-emoji-resolution-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_bin(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("emoji.bin");
        std::fs::write(&path, b"placeholder").unwrap();
        path
    }

    #[test]
    fn emoji_env_empty_disables() {
        let dir = temp_dir("disabled");
        let res = resolve_emoji_path_inner(Ok(String::new()), &dir, "/missing");
        assert!(matches!(res, EmojiResolution::Disabled));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn emoji_env_valid_and_invalid() {
        let dir = temp_dir("env");
        let path = write_bin(&dir);
        let res = resolve_emoji_path_inner(Ok(path.display().to_string()), &dir, "/missing");
        match res {
            EmojiResolution::Found(found) => assert_eq!(found, path),
            other => panic!("unexpected: {other:?}"),
        }
        let res = resolve_emoji_path_inner(Ok("/definitely/missing".into()), &dir, "/missing");
        assert!(matches!(res, EmojiResolution::Missing));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn emoji_dev_walk_finds_runtime_data() {
        let top = temp_dir("walk");
        let runtime_dir = top.join("runtime").join("data").join("emoji");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let path = write_bin(&runtime_dir);
        let start = top.join("deep").join("nested");
        std::fs::create_dir_all(&start).unwrap();
        let res = resolve_emoji_path_inner(Err(std::env::VarError::NotPresent), &start, "/missing");
        match res {
            EmojiResolution::Found(found) => assert_eq!(found, path),
            other => panic!("unexpected: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(top);
    }

    #[test]
    fn shared_emoji_catalog_is_process_wide() {
        let ctx = auri_config::ConfigContext::open();
        let first = shared_emoji_catalog(&ctx);
        let second = shared_emoji_catalog(&ctx);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn emoji_config_fallback_and_missing() {
        let dir = temp_dir("config");
        let path = write_bin(&dir);
        let res = resolve_emoji_path_inner(
            Err(std::env::VarError::NotPresent),
            &dir,
            &path.display().to_string(),
        );
        match res {
            EmojiResolution::Found(found) => assert_eq!(found, path),
            other => panic!("unexpected: {other:?}"),
        }
        let res = resolve_emoji_path_inner(
            Err(std::env::VarError::NotPresent),
            &dir,
            "/definitely/missing",
        );
        assert!(matches!(res, EmojiResolution::Missing));
        let _ = std::fs::remove_dir_all(dir);
    }
}
