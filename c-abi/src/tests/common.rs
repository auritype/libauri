//! 共享测试设施：进程级配置隔离 + Runtime 构造。
//!
//! `alignment` / `caps_overlay` 两个模块都通过环境变量（`AURI_CONFIG_PATH` /
//! `AURI_SYSTEM_CONFIG_PATH`）隔离配置，因此共用同一把 `CFG_LOCK`，
//! 串行化 `set_env → auri_create` 临界区，避免跨模块并发互踩。

use core::mem::size_of;
use std::sync::Mutex;

use crate::abi::*;
use crate::ffi::*;

/// Serialize discover()-based FFI tests so AURI_CONFIG_PATH isolation sticks.
static CFG_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn empty_callbacks() -> auri_host_callbacks_t {
    auri_host_callbacks_t {
        size: size_of::<auri_host_callbacks_t>() as u32,
        _reserved0: 0,
        delete_surrounding: None,
        set_selection: None,
        set_composing_region: None,
        set_candidate_window: None,
        get_surrounding_text: None,
        get_text_range: None,
        get_caret_bounds: None,
        get_selection: None,
        get_content_type: None,
        get_capability: None,
        is_candidate_popup_open: None,
        frame_ready: None,
    }
}

/// 创建带隔离配置的 Runtime；持锁覆盖 `set_env → auri_create` 临界区。
pub(super) unsafe fn mk_runtime() -> *mut auri_runtime_t {
    let _guard = CFG_LOCK.lock().unwrap();
    let root = std::env::temp_dir().join(format!(
        "auri-cabi-test-cfg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let cfg = root.join("config.toml");
    // Isolate from ~/.config — Shift persist may leave init_chinese=false.
    // 用户词库目录同样必须隔离：`ProfilePaths::discover()` 从 `XDG_DATA_HOME` 推导，
    // 否则测试会读写开发者**真实**的 `~/.local/share/auritype/userdict`
    // （既让用例结果依赖个人学习数据，也会把测试提交写进真实词库）。
    // 用户词库同样必须隔离：`Session::assemble` 在 `auri_create_session` 才执行，
    // 只改 `XDG_DATA_HOME` 已经来不及（且会与并行用例抢环境变量）。用配置项
    // `[userdict].path` 给每个 runtime 一个独立目录——`apply_auri_config_file`
    // 优先于 `fill_userdict_default`，因此不会被 `~/.local/share/auritype/userdict` 覆盖。
    let userdict_dir = root.join("userdict");
    let segment_habit_dir = root.join("segment_habit");
    let input_history_dir = root.join("input_history");
    // 段习惯 / 输入历史也必须隔离，否则会读开发者真实
    // `~/.local/share/auritype/{segment_habit,input_history}`，短码前缀插队搅乱金标。
    std::fs::write(
        &cfg,
        format!(
            "[ui]\ninit_chinese = true\npunct_width = 0\n\n\
             [userdict]\npath = {:?}\n\n\
             [segment_habit]\npath = {:?}\n\n\
             [input_history]\npath = {:?}\n",
            userdict_dir.to_string_lossy(),
            segment_habit_dir.to_string_lossy(),
            input_history_dir.to_string_lossy(),
        ),
    )
    .unwrap();
    std::env::set_var("AURI_CONFIG_PATH", &cfg);
    std::env::set_var("AURI_SYSTEM_CONFIG_PATH", root.join("missing-system.toml"));

    let cb = Box::leak(Box::new(empty_callbacks()));
    let mut rt: *mut auri_runtime_t = core::ptr::null_mut();
    assert_eq!(
        auri_create(cb, core::ptr::null_mut(), &mut rt),
        AURI_SUCCESS
    );
    assert!(!rt.is_null());
    // Leak root path for process lifetime of this runtime (config env points into it).
    std::mem::forget(root);
    rt
}
