//! 简拼整词 L0（initials Top-16）之外的 L1 谓词扩展。

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use auri_lexical::v8_segment_build::INITIAL_TOP_N;
use std::collections::HashSet;

#[test]
fn js_l1_expands_beyond_initial_top_n() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");

    let abbrev = "js";
    // 模拟已展示的 L0 窗口：先取 Top-N，再排除后继续拉。
    let l0 = engine.expand_abbrev_wholes(abbrev, &[], INITIAL_TOP_N);
    assert_eq!(
        l0.len(),
        INITIAL_TOP_N,
        "js 词库应至少填满 L0 窗口；got {:?}",
        l0.iter().map(|c| c.text.as_str()).collect::<Vec<_>>()
    );
    let exclude: Vec<String> = l0.iter().map(|c| c.text.clone()).collect();
    let exclude_set: HashSet<&str> = exclude.iter().map(String::as_str).collect();

    let more = engine.expand_abbrev_wholes(abbrev, &exclude, 24);
    assert!(
        !more.is_empty(),
        "排除 Top-{INITIAL_TOP_N} 后 L1 仍应召回更多整词；L0={exclude:?}"
    );
    assert!(
        more.iter().all(|c| !exclude_set.contains(c.text.as_str())),
        "L1 不得重复已展示文本"
    );
    assert!(
        more.iter().all(|c| c.text.chars().count() >= 2),
        "L1 只应追加多字词"
    );
    let pool: HashSet<&str> = l0
        .iter()
        .chain(more.iter())
        .map(|c| c.text.as_str())
        .collect();
    assert!(
        pool.contains("结束"),
        "js 扩展池应含「结束」；L0={:?} L1={:?}",
        l0.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        more.iter().map(|c| c.text.as_str()).collect::<Vec<_>>()
    );
}
