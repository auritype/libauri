//! 全保真哨兵：词库门禁（lexicon-gate）以 `--ignored` 运行，缺词典必须红
//! （防"缺词典静默降级假绿"）；普通 CI 无词库时默认忽略，与 decoder 侧同约定。
//!
//! 判定链与 `Session::assemble` → `load_lexicons_from_config` 一致
//! （`resolve_lexicon_root`，见 `abi/shim/session.rs`）：
//! env 显式覆盖 → 仓库向上探测 → `config.lexicon_root` 兜底。
//! 唯一豁免：`AURI_LEXICON_ROOT=""`（显式冒烟模式，见 `make test-fast`）。

use std::path::PathBuf;

use crate::abi::shim::session::{
    resolve_lexicon_root, resolve_lexicon_root_inner, LexiconResolution,
};

/// 哨兵失败消息（`should_panic` 断言与哨兵本体共用前缀）。
const FIDELITY_ERR: &str = "全保真词典不可用：解析链未找到词典\
（AURI_LEXICON_ROOT / 仓库 data/lexicons / config.lexicon_root）。\
修复：放置词典、设置 AURI_LEXICON_ROOT，或显式冒烟模式：\
AURI_LEXICON_ROOT=（空串） 或 make test-fast。";

/// 哨兵核心判定（纯函数便于单测）。
fn check_full_fidelity(res: LexiconResolution) -> Result<(), String> {
    match res {
        LexiconResolution::Found(_) => Ok(()),
        LexiconResolution::Disabled => {
            eprintln!("NOTE: AURI_LEXICON_ROOT=\"\"（显式冒烟模式），跳过全保真检查");
            Ok(())
        }
        LexiconResolution::Missing => Err(FIDELITY_ERR.to_string()),
    }
}

/// 独立 tempdir（c-abi 无 tempfile dev-dep；沿用 native_test_session 的命名风格）。
fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "auri-fidelity-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 造一个"有效词典根"：`{root}/pinyin/{manifest.json, segments/base-1.alx}`
///（解析链只看存在性，空文件即可）。
fn make_valid_lexicon_root(tag: &str) -> PathBuf {
    let root = unique_temp_dir(tag);
    let release = root.join("pinyin");
    std::fs::create_dir_all(release.join("segments")).unwrap();
    std::fs::write(release.join("manifest.json"), b"").unwrap();
    std::fs::write(release.join("segments").join("base-1.alx"), b"").unwrap();
    root
}

/// 造向上探测夹具：`{top}/data/lexicons/pinyin/manifest.json`，
/// 返回（探测起点 `{top}/deep/nested`，期望命中根 `{top}/data/lexicons`）。
fn make_walk_up_fixture(tag: &str) -> (PathBuf, PathBuf) {
    let top = unique_temp_dir(tag);
    let root = top.join("data").join("lexicons");
    let release = root.join("pinyin");
    std::fs::create_dir_all(release.join("segments")).unwrap();
    std::fs::write(release.join("manifest.json"), b"").unwrap();
    std::fs::write(release.join("segments").join("base-1.alx"), b"").unwrap();
    let walk_start = top.join("deep").join("nested");
    std::fs::create_dir_all(&walk_start).unwrap();
    (walk_start, root)
}

// ── resolve_lexicon_root_inner 五相单测（见 spec §3.2 解析顺序）──

#[test]
fn resolve_env_empty_means_disabled() {
    let walk = unique_temp_dir("disabled");
    let res = resolve_lexicon_root_inner(Ok(String::new()), &walk, "");
    assert!(matches!(res, LexiconResolution::Disabled));
}

#[test]
fn resolve_env_valid_found() {
    let valid = make_valid_lexicon_root("env-found");
    let walk = unique_temp_dir("env-found-walk");
    let res = resolve_lexicon_root_inner(Ok(valid.display().to_string()), &walk, "");
    match res {
        LexiconResolution::Found(p) => assert_eq!(p, valid),
        other => panic!("期望 Found，got {other:?}"),
    }
}

#[test]
fn resolve_env_invalid_is_missing_without_fallback() {
    let (walk_start, _root) = make_walk_up_fixture("env-invalid");
    let res = resolve_lexicon_root_inner(
        Ok("/definitely/not/a/lexicon/root".to_string()),
        &walk_start,
        "",
    );
    assert!(
        matches!(res, LexiconResolution::Missing),
        "env 显式覆盖为最终裁决：无效不得回落（walk-up 本可命中）"
    );
}

#[test]
fn resolve_walk_up_finds_data_lexicons() {
    let (walk_start, root) = make_walk_up_fixture("walk-up");
    let res = resolve_lexicon_root_inner(Err(std::env::VarError::NotPresent), &walk_start, "");
    match res {
        LexiconResolution::Found(p) => assert_eq!(p, root),
        other => panic!("期望 Found，got {other:?}"),
    }
}

#[test]
fn resolve_walk_up_missing_is_missing() {
    let walk = unique_temp_dir("walk-miss");
    let res = resolve_lexicon_root_inner(Err(std::env::VarError::NotPresent), &walk, "");
    assert!(matches!(res, LexiconResolution::Missing));
}

#[test]
fn resolve_walk_up_finds_sibling_auritype_data() {
    // 工作区布局：{top}/auritype-data/lexicons 为同级数据仓暂存区，
    // 探测起点在另一前端仓深处，最终应在工作区根命中同级数据仓。
    let top = unique_temp_dir("walk-sibling");
    let root = top.join("auritype-data").join("lexicons");
    let release = root.join("pinyin");
    std::fs::create_dir_all(release.join("segments")).unwrap();
    std::fs::write(release.join("manifest.json"), b"").unwrap();
    std::fs::write(release.join("segments").join("base-1.alx"), b"").unwrap();
    let walk_start = top.join("ibus-auritype").join("deep").join("nested");
    std::fs::create_dir_all(&walk_start).unwrap();
    let res = resolve_lexicon_root_inner(Err(std::env::VarError::NotPresent), &walk_start, "");
    match res {
        LexiconResolution::Found(p) => assert_eq!(p, root),
        other => panic!("期望 Found(同级 auritype-data)，got {other:?}"),
    }
}

#[test]
fn resolve_manifest_only_root_is_not_found() {
    // 新鲜克隆的 auritype-data：只有追踪的 manifest.json、无拉取后的段文件，
    // 不得当作有效词库根（会延迟到加载时才失败）。
    let top = unique_temp_dir("manifest-only");
    let release = top.join("data").join("lexicons").join("pinyin");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(release.join("manifest.json"), b"").unwrap();
    let res = resolve_lexicon_root_inner(Err(std::env::VarError::NotPresent), &top, "");
    assert!(matches!(res, LexiconResolution::Missing));
}

#[test]
fn resolve_walk_up_prefers_repo_over_config() {
    let (walk_start, root) = make_walk_up_fixture("walk-pref");
    let valid_cfg = make_valid_lexicon_root("walk-pref-cfg");
    let res = resolve_lexicon_root_inner(
        Err(std::env::VarError::NotPresent),
        &walk_start,
        &valid_cfg.display().to_string(),
    );
    match res {
        LexiconResolution::Found(p) => assert_eq!(p, root, "walk-up 命中优先于 config 兜底"),
        other => panic!("期望 Found，got {other:?}"),
    }
}

#[test]
fn resolve_config_fallback_found() {
    let walk = unique_temp_dir("cfg-fallback");
    let valid_cfg = make_valid_lexicon_root("cfg-fallback-root");
    let res = resolve_lexicon_root_inner(
        Err(std::env::VarError::NotPresent),
        &walk,
        &valid_cfg.display().to_string(),
    );
    match res {
        LexiconResolution::Found(p) => assert_eq!(p, valid_cfg),
        other => panic!("期望 Found，got {other:?}"),
    }
}

#[test]
fn resolve_all_phases_fail_is_missing() {
    let walk = unique_temp_dir("all-fail");
    let res = resolve_lexicon_root_inner(
        Err(std::env::VarError::NotPresent),
        &walk,
        "/definitely/not/a/configured/root",
    );
    assert!(matches!(res, LexiconResolution::Missing));
}

// ── check_full_fidelity 单测（spec §5.3：Found/Disabled → Ok；Missing → 红）──

#[test]
fn fidelity_check_accepts_found_and_disabled() {
    assert!(check_full_fidelity(LexiconResolution::Found(PathBuf::from("/x"))).is_ok());
    assert!(check_full_fidelity(LexiconResolution::Disabled).is_ok());
}

#[test]
#[should_panic(expected = "全保真词典不可用")]
fn fidelity_check_rejects_missing() {
    check_full_fidelity(LexiconResolution::Missing).unwrap();
}

/// 哨兵本体：缺词典必须红（防假绿）。薄包装，判定在 `check_full_fidelity`。
#[ignore = "需词库（AURI_LEXICON_ROOT / data/lexicons）；词库就绪后以 --ignored 运行（见 lexicon-gate）"]
#[test]
fn full_fidelity_lexicon_available() {
    let res = resolve_lexicon_root(&auri_config::ConfigContext::open());
    if let Err(msg) = check_full_fidelity(res) {
        panic!("{msg}");
    }
}
