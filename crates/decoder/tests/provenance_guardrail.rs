//! §4 provenance 回归护栏（RFC R7 §5.1）
//!
//! **要防的回归**：v7 之前行来源由行内 `cat_id` 低位推断（`cat_id & 0x01 → is_user`），
//! 该位在真实语料上把 **56,697 行静态词条**误判为"用户词"，从而错误地套用
//! +2.0 打分 / 合并优先级 0 / "用户词"标签。v7 废除行内位，改由 `Provenance` 按层携带。
//!
//! 本文件是**护栏**：静态行必须非 user、用户侧行必须仍为 user，且 `source()` 映射正确。

use auri_decoder::DictEntry;
use auri_lexical::HotCandidate;
use auri_protocol::{CandidateSource, Provenance};

/// 静态词库行。
fn static_row(text: &str, pinyin: &str, freq: u16) -> DictEntry {
    DictEntry::from(HotCandidate::from_static_row(
        text.to_string(),
        pinyin.to_string(),
        freq,
        vec![0x32, 0x33],
        Vec::new(),
    ))
}

/// 差分层 / 用户侧行（`composed()` 是 delta-only 的生产构造）。
fn delta_row(text: &str, pinyin: &str, freq: u16) -> DictEntry {
    DictEntry::from(HotCandidate::composed(
        text.to_string(),
        pinyin.to_string(),
        freq,
    ))
}

/// **不变量 1**：静态核心产物行绝不是用户词（56,697 行误判不得复活）。
#[test]
fn static_core_rows_are_never_user() {
    let e = static_row("你好", "nihao", 42404);
    assert_eq!(e.provenance, Provenance::StaticCore);
    assert!(!e.provenance.is_user(), "静态行不得是用户词");
    assert_eq!(e.provenance.source(), CandidateSource::Viterbi);
    assert_eq!(
        e.provenance.source().as_u8(),
        1,
        "静态行优先级 = Viterbi(1)，不得是 UserDict(0)"
    );
    assert_ne!(e.provenance.source().label(), "用户词");
}

/// **不变量 2**：真实用户侧行仍是用户词（差分层 / 用户词典）。
#[test]
fn user_side_rows_stay_user() {
    for e in [
        delta_row("自造词", "zizaoci", 900),
        DictEntry::from(
            HotCandidate::composed("我的词".into(), "wodeci".into(), 700)
                .with_provenance(Provenance::UserDict),
        ),
    ] {
        assert!(e.provenance.is_user(), "{:?} 必须是用户词", e.provenance);
        assert_eq!(e.provenance.source(), CandidateSource::UserDict);
        assert_eq!(
            e.provenance.source().as_u8(),
            0,
            "用户词优先级 = 0（C-ABI 冻结）"
        );
        assert_eq!(e.provenance.source().label(), "用户词");
    }
}

/// 差分层候选的默认来源就是 `Delta`（`composed()` 的生产用途 = delta-only 新增词）。
#[test]
fn composed_candidates_are_delta_by_default() {
    assert_eq!(delta_row("甲", "jia", 1).provenance, Provenance::Delta);
    assert!(!HotCandidate::composed("甲".into(), "jia".into(), 1)
        .provenance
        .is_static());
}

/// Tombstone 既不参与展示也不得被判为用户词（仅用于屏蔽）。
#[test]
fn tombstone_rows_are_not_user() {
    let e = DictEntry::from(
        HotCandidate::composed("删掉的".into(), "diaode".into(), 0)
            .with_provenance(Provenance::Tombstone),
    );
    assert!(e.provenance.is_tombstone());
    assert!(!e.provenance.is_user());
    assert_eq!(e.provenance.source(), CandidateSource::Viterbi);
}

/// **不变量 3 的接口面**：`DictEntry` 不再有 `flags` 字段可读——
/// 本测试以"来源只能经 `provenance` 取得"的方式固化该契约。
#[test]
fn provenance_is_the_single_source_of_truth() {
    let rows = [
        static_row("北京", "beijing", 5000),
        static_row("上海", "shanghai", 4000),
        delta_row("用户词", "yonghuci", 300),
    ];
    let users: Vec<&str> = rows
        .iter()
        .filter(|e| e.provenance.is_user())
        .map(|e| e.text.as_str())
        .collect();
    assert_eq!(users, vec!["用户词"], "三段混合里只有差分层行是用户词");

    let sources: Vec<u8> = rows.iter().map(|e| e.provenance.source().as_u8()).collect();
    assert_eq!(
        sources,
        vec![1, 1, 0],
        "静态/分档 → Viterbi(1)；用户侧 → UserDict(0)"
    );
}

/// **端到端**（有词库时）：真实静态产物查询得到的候选 MUST 全部是 `StaticCore`。
///
/// 无产物时打印 SKIP（与仓库 `AURI_LEXICON_ROOT=` 冒烟约定一致）。
#[test]
fn real_static_lexicon_rows_are_all_static_core() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT 以启用本护栏）");
        return;
    };
    let handle = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open lexicon");
    let rows = handle.query_prefix("nihao", 32);
    assert!(!rows.is_empty(), "真实产物必须召回 nihao");
    for c in &rows {
        assert_eq!(
            c.provenance,
            Provenance::StaticCore,
            "静态产物候选 {:?} 的来源必须是 StaticCore（56,697 行误判不得复活）",
            c.text
        );
        assert!(!c.provenance.is_user());
    }
    eprintln!("OK: {} 条静态候选全部为 StaticCore", rows.len());
}
