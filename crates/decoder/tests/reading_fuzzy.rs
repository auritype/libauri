//! **模糊音输入的显示读音验收**——用户原始目标：
//! 「声调用于模糊音输入时显示正确拼音」。
//!
//! 与 `c-abi/src/tests/reading_e2e.rs`（精确输入，跑在 C ABI 层）互补：本文件在**解码器层**
//! 直接开启模糊音（`zh↔z`），断言打在**最终用于显示的 `SentenceResult::reading`** 上——
//! 即接线后真正上行的那个字段，而不是中间码元。
//!
//! 语义边界（字节规范 §6.4 决策 A + `lattice.rs` 的模糊边设计）：
//! - 单音节模糊输入（`zang` → 张）是**整词命中全长** ⇒ 携带该词正确读音 `zhāng`；
//! - 多音节模糊输入直接查精确词条（`zongguo` → 中国，`word_count == 1`）⇒ 读音是该行的 `zhōngguó`；
//! - 含模糊边的组合路径不出候选；没有对应整词行的组合读音仍为空。

use auri_decoder::lattice::{FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use auri_lexical::dict_handle::DictHandle;
use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};
use std::sync::Arc;

/// 无词库时 SKIP（与 decoder 其它产物依赖用例同口径）。
fn open_dict() -> Option<Arc<DictHandle>> {
    let dir = match resolve_pinyin_dict_path() {
        Some(d) => d,
        None => {
            eprintln!("SKIP: 需要 AURI_LEXICON_ROOT 指向词库（模糊音读音验收）");
            return None;
        }
    };
    Some(DictHandle::open(&dir).expect("open dict"))
}

fn decoder_with_zh_z<'a>(
    dict: &'a DictHandle,
    trie: &'a SyllableTrie,
    matcher: &'a FuzzyMatcher,
) -> ViterbiDecoder<'a> {
    ViterbiDecoder::new(dict, trie).with_fuzzy(FuzzyDecodeConfig::from_penalty(matcher, -2.5))
}

/// 用户键入模糊串 `zhei`（zh→z），命中的是词典行「贼」（`zei`）：
/// 显示读音 MUST 是**该行自己的正确带调拼音** `zéi`，**不是**键入串 `zhei`。
///
/// 这条正是用户目标的字面验收：模糊音输入下显示"正确拼音"（含声调），
/// 即读音取自**命中的词条行**，而非用户键入的字母。
#[test]
fn fuzzy_input_shows_correct_toned_reading_of_the_word() {
    let Some(dict) = open_dict() else { return };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "zh", b: "z" }]);
    let decoder = decoder_with_zh_z(&dict, &trie, &matcher);

    let results = decoder.decode("zhei", 20);
    let hit = results.iter().find(|r| r.text == "贼").unwrap_or_else(|| {
        panic!(
            "模糊输入 `zhei` 必须召回「贼」（行码 `zei`），实际: {:?}",
            results
                .iter()
                .map(|r| (&r.text, r.reading.as_deref()))
                .collect::<Vec<_>>()
        )
    });
    eprintln!(
        "[reading_fuzzy] 键入 zhei → 命中 贼(zei): reading={:?}",
        hit.reading
    );

    assert_eq!(hit.word_count, 1, "「贼」必须是整词命中（单行词典）");
    assert_eq!(
        hit.consumed_end, 4,
        "「贼」必须覆盖整个输入跨度（zhei = 4 字节）"
    );
    assert_eq!(
        hit.reading.as_deref(),
        Some("zéi"),
        "显示读音必须取自命中行（zéi），而不是键入的模糊串（zhei）"
    );
}

/// 同一词经模糊/精确两条输入路径，显示读音 MUST 一致。
#[test]
fn fuzzy_and_exact_input_agree_on_reading() {
    let Some(dict) = open_dict() else { return };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "zh", b: "z" }]);
    let decoder = decoder_with_zh_z(&dict, &trie, &matcher);

    let read_of = |input: &str| -> Option<String> {
        decoder
            .decode(input, 20)
            .into_iter()
            .find(|r| r.text == "贼")
            .and_then(|r| r.reading)
    };
    eprintln!(
        "[reading_fuzzy] 贼: 模糊(zhei)={:?} 精确(zei)={:?}",
        read_of("zhei"),
        read_of("zei")
    );
    assert_eq!(
        read_of("zhei"),
        read_of("zei"),
        "同一词经模糊/精确两条输入路径得到的显示读音必须一致"
    );
}

/// **WI-27**：多音节模糊输入的整词读音回填。
///
/// `zongguo`（`zh↔z`）⇒「中国」：按模糊音节键精确查到词典行，
/// 显示读音 MUST 是该行的**正确带调拼音** `zhōngguó`，且与精确输入 `zhongguo` 一致。
#[test]
fn fuzzy_multisyllable_word_shows_correct_toned_reading() {
    let Some(dict) = open_dict() else { return };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "zh", b: "z" }]);
    // δ_fuzzy = 0：本用例要观察的是**组合路径**（模糊边只展开单音节跨度 ⇒ 多音节词靠"中+国"抵达），
    // 默认 -2.5 的模糊惩罚会把「中国」压出视窗，掩盖回填路径。惩罚分本身不改变回填语义。
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, 0.0));

    let probe = |input: &str| -> (usize, usize, Option<String>) {
        let rs = decoder.decode(input, 40);
        let r = rs.iter().find(|r| r.text == "中国").unwrap_or_else(|| {
            panic!(
                "{input:?} 必须召回「中国」，实际: {:?}",
                rs.iter()
                    .map(|r| (&r.text, r.word_count))
                    .collect::<Vec<_>>()
            )
        });
        (r.word_count, r.consumed_end, r.reading.clone())
    };

    let fuzzy = probe("zongguo");
    let exact = probe("zhongguo");
    eprintln!(
        "[WI-27] 中国: 模糊(zongguo) wc={} end={} reading={:?} | 精确(zhongguo) wc={} end={} reading={:?}",
        fuzzy.0, fuzzy.1, fuzzy.2, exact.0, exact.1, exact.2
    );

    assert_eq!(
        fuzzy.1, 7,
        "「中国」必须覆盖整个输入跨度（zongguo = 7 字节）"
    );
    assert_eq!(
        fuzzy.2.as_deref(),
        Some("zhōngguó"),
        "模糊输入下「中国」MUST 显示命中行的正确带调读音，而不是键入串"
    );
    assert_eq!(
        fuzzy.2, exact.2,
        "同一词经模糊/精确两条路径的显示读音必须一致"
    );
}

/// **反例**：组合候选若**没有**对应的整词行，`reading` MUST 仍为空（不得拼出伪读音）。
///
/// `nhao` 是经典混输组合（`n`+`hao`），其组合结果（如「嗯哈哦」这类多词拼接）
/// 在词典中不存在同（文本 + canonical 拼音）的整词行 ⇒ 必须保持空。
/// 同时兜底候选（`text == 输入`）也 MUST 为空。
#[test]
fn composed_without_whole_word_row_stays_empty() {
    let Some(dict) = open_dict() else { return };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "zh", b: "z" }]);
    let decoder = decoder_with_zh_z(&dict, &trie, &matcher);

    // 1) 具体组合候选：`nhao`（n + hao 混输）的组合结果在词典中**无**同 (文本, 拼音) 整词行
    let nhao = decoder.decode("nhao", 40);
    // 防"真空真"：打印真实存在的组合候选，便于确认下面命中的是**确实存在**的候选
    let composed: Vec<(&str, usize, Option<&str>)> = nhao
        .iter()
        .filter(|r| r.word_count >= 2)
        .map(|r| (r.text.as_str(), r.word_count, r.reading.as_deref()))
        .collect();
    eprintln!(
        "[WI-27] nhao 的组合候选（前 8）：{:?}",
        &composed[..composed.len().min(8)]
    );
    assert!(
        !composed.is_empty(),
        "反例前提：nhao 必须存在组合候选（否则本用例是真空真）"
    );
    // 不绑定组合噪声的具体数量或文本：lexical whole-word lane 会稳定提供整词，
    // Stage C 因而可能只保留一个组合反例。上面的非空断言已经排除真空真；这里
    // 直接检查所有实际可见组合候选，约束更贴近“组合路径不得伪造读音”的契约。
    for (text, word_count, reading) in &composed {
        assert!(
            reading.is_none(),
            "组合候选 {text:?} 无对应整词行，reading 必须为空，got {reading:?}（wc={word_count}）"
        );
    }

    // 2) 兜底候选（原始拼音回显）恒空——对多个输入检查
    for input in ["nhao", "zongguo", "zzzz"] {
        let results = decoder.decode(input, 40);
        if let Some(r) = results.iter().find(|r| r.text == input) {
            assert!(
                r.reading.is_none(),
                "兜底候选 {input:?} 不是整词行，reading 必须为空，got {:?}",
                r.reading
            );
        }
    }

    // 3) 逐候选核对：**没有**整词行的组合候选（wc≥2）MUST 为空。
    //    用词典精确查询复核"该 (文本, 拼音) 是否存在整词行"——查询键取候选文本对应的
    //    词典行：若同一文本在词典中**存在**且其 canonical 拼音与候选读音一致则允许非空。
    //    这里采用更保守的口径：对 `zongguo` 只放行「中国」，其余组合候选一律须为空。
    let zg = decoder.decode("zongguo", 40);
    for r in &zg {
        if r.word_count >= 2 && r.text != "中国" {
            assert!(
                r.reading.is_none(),
                "组合候选（input=\"zongguo\", text={:?}, wc={}）无同形整词行，reading 必须为空，got {:?}",
                r.text,
                r.word_count,
                r.reading
            );
        }
    }
}

/// **不变量**：模糊输入下任何**组合路径**（`word_count ≥ 2`）候选 `reading` MUST 为空。
///
/// 多音节模糊输入（如 `zongguo`）无法命中单个多音节词典行——模糊边只展开单音节跨度——
/// 只能经"中 + 国"组合抵达，故按 §6.4 决策 A 不得拼出伪读音。
///
/// **WI-27 更新**：该不变量已细化为"**无对应整词行**的组合候选为空"——
/// 像「中国」这类**确实存在同 (文本, canonical 拼音) 整词行**的组合候选，
/// 现在会回填该行读音（见 `fuzzy_multisyllable_word_shows_correct_toned_reading`）。
#[test]
fn fuzzy_composed_candidates_have_empty_reading() {
    let Some(dict) = open_dict() else { return };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "zh", b: "z" }]);
    let decoder = decoder_with_zh_z(&dict, &trie, &matcher);

    for input in ["zongguo", "zhei", "zang"] {
        let results = decoder.decode(input, 40);
        for r in &results {
            if r.word_count >= 2 {
                assert!(
                    r.reading.is_none(),
                    "组合候选（input={input:?}, text={:?}, wc={}）不得携带读音，got {:?}",
                    r.text,
                    r.word_count,
                    r.reading
                );
            }
        }
    }
}
