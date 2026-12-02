//! 真机向烟雾：game 用户词典 TSV + 真实词库，对比规模惩罚开/关。
//!
//! # 结论（详见 RFC §5.12）
//!
//! 1. **导入可用**：20k inbox → `UserDictStore` 约 0.3s 装满硬上限并持久化。
//! 2. **F1 可观测**：用户独有长词展示分差 ≈ `Δ_N · L^0.25`（`L`=词条汉字数，α=0.75）。
//! 3. **同音对抗**：大库内注入高权用户同音后，惩罚开须护住静态常用 Top；关则用户更易抢位。
//! 4. **探针陷阱**：无用户同音的 `ta`、同形静态、可拼碎词**不能**单独证明 F1。
//! 5. **非 IBus**：无前端 / Promote。
//!
//! # 测什么
//!
//! | 用例 | 覆盖 |
//! | --- | --- |
//! | `smoke_import_1k_and_20k_against_real_lexicon` | fixture 1k/20k；独有词罚分；弱静态烟雾 |
//! | `smoke_10k_homophone_competition_penalty_on_vs_off` | **可靠 F1**：N≈1万 + `ta`/`nihao` 高权用户同音 |
//! | `smoke_userdict_store_inbox_20k_persists_capped` | §6 inbox、`MAX_ENTRIES`、落盘重开 |
//!
//! 与 `user_dict_size_penalty_gate` 互补：夹具证公式；本文件证产品尺度。
//!
//! # 展示分
//!
//! `score = raw · L^(1−α)`，α=0.75 ⇒ 观测分差 ≈ `Δ_N · L^0.25`。
//!
//! # 复跑
//!
//! ```bash
//! cd runtime
//! AURI_LEXICON_ROOT=data/lexicons \
//!   cargo test -p auri-decoder --test game_userdict_smoke -- --nocapture --test-threads=1
//! ```
//!
//! 可选 20k 真文件：`python3 scripts/convert_rime_game_dict.py`（需本地 `data/temp/game.dict.yaml`）。
//! 无词库 / 无 1k fixture → SKIP。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use auri_decoder::delta::DeltaLayer;
use auri_decoder::lattice::{DecodeConfig, SentenceResult, ViterbiDecoder};
use auri_decoder::user_size_penalty_log;
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use auri_lexical::userdict::{parse_userdict_text, UserDictStore, INBOX_FILENAME};
use kernel::foundation::syllables::build_syllable_trie;
use tempfile::TempDir;

/// 用户独有长词探针（fixture 1k 尾部；难合理静态拼出）。
const USER_ONLY: (&str, &str) = ("aigendechongjiqixiaoguo", "埃根的冲击器效果");

/// 同音对抗：高权用户词抢常用静态键（权重远高于缺省导入 100）。
const HOMOPHONE_TA: (&str, &str, u32) = ("ta", "牠", 50_000);
const HOMOPHONE_NIHAO: (&str, &str, u32) = ("nihao", "泥壕", 50_000);

fn lexicon_root_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(root) = std::env::var("AURI_LEXICON_ROOT") {
        if !root.is_empty() {
            v.push(PathBuf::from(root));
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    v.push(manifest.join("../../data/lexicons"));
    v.push(manifest.join("../../../data/lexicons"));
    v
}

fn open_dict() -> Option<Arc<DictHandle>> {
    if let Some(dir) = resolve_pinyin_dict_path() {
        return DictHandle::open(&dir).ok();
    }
    for root in lexicon_root_candidates() {
        std::env::set_var("AURI_LEXICON_ROOT", &root);
        if let Some(dir) = resolve_pinyin_dict_path() {
            if let Ok(d) = DictHandle::open(&dir) {
                return Some(d);
            }
        }
    }
    None
}

fn fixture_1k() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/game.userdict.1k.tsv")
}

fn optional_20k() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/temp/game.userdict.20k.tsv"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/game.userdict.20k.tsv"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn optional_10k() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/temp/game.userdict.10k.tsv"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/game.userdict.10k.tsv"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn load_tsv_into_delta(path: &Path) -> (DeltaLayer, usize) {
    let text = std::fs::read_to_string(path).expect("read tsv");
    let entries = parse_userdict_text(&text);
    let n = entries.len();
    let mut delta = DeltaLayer::new();
    for e in entries {
        delta.insert(&e.pinyin, &e.text, e.weight);
    }
    (delta, n)
}

/// 用假条目把 delta 垫到目标 N（保留已有头词；仅测规模惩罚量级）。
fn pad_delta_to(delta: &mut DeltaLayer, target: usize) {
    let mut i = 0usize;
    while delta.len() < target {
        delta.insert(format!("pad{i}"), format!("垫{i}"), 100u32);
        i += 1;
    }
}

fn decode(
    dict: &DictHandle,
    delta: &DeltaLayer,
    pinyin: &str,
    penalty: bool,
) -> Vec<SentenceResult> {
    let trie = build_syllable_trie();
    ViterbiDecoder::new(dict, &trie)
        .with_config(DecodeConfig {
            user_dict_size_penalty: penalty,
            ..DecodeConfig::default()
        })
        .with_delta(delta)
        .decode(pinyin, 24)
}

fn top_texts(results: &[SentenceResult], n: usize) -> Vec<&str> {
    results.iter().take(n).map(|r| r.text.as_str()).collect()
}

fn report_probe(dict: &DictHandle, delta: &DeltaLayer, label: &str, pinyin: &str, needle: &str) {
    let off = decode(dict, delta, pinyin, false);
    let on = decode(dict, delta, pinyin, true);
    let pos_off = off.iter().position(|r| r.text == needle);
    let pos_on = on.iter().position(|r| r.text == needle);
    let score_off = pos_off.map(|i| off[i].score);
    let score_on = pos_on.map(|i| on[i].score);
    eprintln!(
        "[{label}] {pinyin} →「{needle}」 off_pos={pos_off:?} on_pos={pos_on:?} \
         off_score={score_off:?} on_score={score_on:?}"
    );
    eprintln!("  top5_off={:?}", top_texts(&off, 5));
    eprintln!("  top5_on ={:?}", top_texts(&on, 5));
    if let (Some(a), Some(b)) = (score_off, score_on) {
        assert!(
            b <= a + 1e-9,
            "开启惩罚后用户词分不得升高 {pinyin}/{needle}: off={a} on={b}"
        );
    }
}

fn assert_user_only_penalty(dict: &DictHandle, delta: &DeltaLayer, n: usize, label: &str) {
    report_probe(dict, delta, label, USER_ONLY.0, USER_ONLY.1);
    let off = decode(dict, delta, USER_ONLY.0, false);
    let on = decode(dict, delta, USER_ONLY.0, true);
    let s_off = off
        .iter()
        .find(|r| r.text == USER_ONLY.1)
        .map(|r| r.score)
        .unwrap_or_else(|| panic!("{label}: 用户独有词须可达"));
    let s_on = on
        .iter()
        .find(|r| r.text == USER_ONLY.1)
        .map(|r| r.score)
        .unwrap_or_else(|| panic!("{label}: 施罚后用户独有词仍须可达"));
    let chars = USER_ONLY.1.chars().count() as f64;
    let expected = user_size_penalty_log(0.6, n) * chars.powf(0.25);
    assert!(
        (s_off - s_on - expected).abs() < 0.25,
        "{label}: 展示分差应≈{expected:.4}，实际 off={s_off} on={s_on} Δ={}",
        s_off - s_on
    );
    eprintln!(
        "[{label}] Δ_observed={:.4} Δ_display≈{:.4} (raw Δ_N={:.4})",
        s_off - s_on,
        expected,
        user_size_penalty_log(0.6, n)
    );
}

#[test]
fn smoke_import_1k_and_20k_against_real_lexicon() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT 或构建 runtime/data/lexicons）");
        return;
    };

    let tsv_1k = fixture_1k();
    if !tsv_1k.is_file() {
        eprintln!("SKIP: missing fixture {tsv_1k:?}");
        return;
    }

    let t0 = Instant::now();
    let (delta_1k, n1) = load_tsv_into_delta(&tsv_1k);
    eprintln!("loaded 1k fixture → delta N={n1} in {:?}", t0.elapsed());
    assert!(n1 >= 900 && n1 <= 1000, "1k 条数异常 N={n1}");
    assert!((user_size_penalty_log(0.6, n1) - 0.6 * ((n1 as f64) + 1.0).ln()).abs() < 1e-9);

    report_probe(dict.as_ref(), &delta_1k, "1k", "cikexintiao", "刺客信条");
    assert_user_only_penalty(dict.as_ref(), &delta_1k, n1, "1k-user");

    let nihao_on = decode(dict.as_ref(), &delta_1k, "nihao", true);
    assert!(
        nihao_on.iter().any(|r| r.text == "你好"),
        "导入后静态「你好」仍应可达 top={:?}",
        top_texts(&nihao_on, 8)
    );

    // 20k：优先真文件；否则由 1k 垫满（证 N 与 Δ，不证游戏词覆盖率）
    let (delta_20k, n20, src_label) = if let Some(p) = optional_20k() {
        let t1 = Instant::now();
        let (d, n) = load_tsv_into_delta(&p);
        eprintln!("loaded 20k tsv {:?} → N={n} in {:?}", p, t1.elapsed());
        (d, n, "20k-file")
    } else {
        let mut d = delta_1k;
        pad_delta_to(&mut d, 20_000);
        eprintln!("no 20k tsv; padded 1k → N={}", d.len());
        let n = d.len();
        (d, n, "20k-padded")
    };
    assert_eq!(n20, 20_000);

    let t2 = Instant::now();
    let on = decode(dict.as_ref(), &delta_20k, "cikexintiao", true);
    eprintln!("decode cikexintiao @N=20k penalty=on in {:?}", t2.elapsed());
    assert!(
        on.iter().any(|r| r.text == "刺客信条"),
        "N=20k 「刺客信条」须可达: {:?}",
        top_texts(&on, 12)
    );
    report_probe(
        dict.as_ref(),
        &delta_20k,
        src_label,
        "cikexintiao",
        "刺客信条",
    );
    assert_user_only_penalty(dict.as_ref(), &delta_20k, n20, &format!("{src_label}-user"));

    // 弱烟雾：无用户同音时只证解码非空（可靠对抗见 smoke_10k_homophone_*）
    let ta = decode(dict.as_ref(), &delta_20k, "ta", true);
    eprintln!("[20k] ta top5 (no user homophone)={:?}", top_texts(&ta, 5));
    assert!(!ta.is_empty(), "ta 解码不得为空");
}

fn load_approx_10k_delta() -> Option<(DeltaLayer, usize, String)> {
    if let Some(p) = optional_10k() {
        let (d, n) = load_tsv_into_delta(&p);
        return Some((d, n, format!("file:{p:?}")));
    }
    let tsv_1k = fixture_1k();
    if !tsv_1k.is_file() {
        return None;
    }
    let (mut d, _) = load_tsv_into_delta(&tsv_1k);
    pad_delta_to(&mut d, 10_000);
    let n = d.len();
    Some((d, n, "padded-1k→10k".into()))
}

fn inject_homophone_competitors(delta: &mut DeltaLayer) {
    delta.insert(HOMOPHONE_TA.0, HOMOPHONE_TA.1, HOMOPHONE_TA.2);
    delta.insert(HOMOPHONE_NIHAO.0, HOMOPHONE_NIHAO.1, HOMOPHONE_NIHAO.2);
}

fn pos_of(results: &[SentenceResult], text: &str) -> Option<usize> {
    results.iter().position(|r| r.text == text)
}

/// N≈1万 + 高权用户同音：惩罚开须护静态常用；关则用户同音名次不得差于开。
#[test]
fn smoke_10k_homophone_competition_penalty_on_vs_off() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let Some((mut delta, _n0, src)) = load_approx_10k_delta() else {
        eprintln!("SKIP: 无 10k/1k 样本");
        return;
    };
    inject_homophone_competitors(&mut delta);
    let n = delta.len();
    eprintln!("[10k-compete] src={src} N={n} (+ta/nihao 用户同音)");
    assert!(n >= 10_000, "N={n}");

    // --- ta：他 vs 牠 ---
    let ta_off = decode(dict.as_ref(), &delta, "ta", false);
    let ta_on = decode(dict.as_ref(), &delta, "ta", true);
    eprintln!("[10k-compete] ta off top5={:?}", top_texts(&ta_off, 5));
    eprintln!("[10k-compete] ta on  top5={:?}", top_texts(&ta_on, 5));

    let ta_static_on = pos_of(&ta_on, "他").expect("惩罚开：「他」须在候选中");
    let ta_user_on = pos_of(&ta_on, HOMOPHONE_TA.1);
    let ta_user_off = pos_of(&ta_off, HOMOPHONE_TA.1).expect("惩罚关：用户同音「牠」须可达");
    assert!(
        ta_static_on == 0,
        "惩罚开+大库：静态「他」须 Top-1，实际第 {ta_static_on} 位 top={:?}",
        top_texts(&ta_on, 5)
    );
    if let Some(u_on) = ta_user_on {
        assert!(
            ta_user_off <= u_on,
            "关惩罚后用户同音名次不得更差：off={ta_user_off} on={u_on}"
        );
    }
    // 关惩罚时用户高权同音应能进可见区（证明探针真的在竞争）。
    // 现有词库前 8 名是「他/她/它/踏/塔/塌/挞/遢」；「牠」在第 9 名（index 8），
    // 仍证明用户差分参与竞争。词库更新时同步此探针上限。
    assert!(
        ta_user_off < 9,
        "关惩罚：高权「牠」应进前 9（否则探针无效）pos={ta_user_off} top={:?}",
        top_texts(&ta_off, 9)
    );

    // --- nihao：你好 vs 泥壕 ---
    let nh_off = decode(dict.as_ref(), &delta, "nihao", false);
    let nh_on = decode(dict.as_ref(), &delta, "nihao", true);
    eprintln!("[10k-compete] nihao off top5={:?}", top_texts(&nh_off, 5));
    eprintln!("[10k-compete] nihao on  top5={:?}", top_texts(&nh_on, 5));

    let nh_static_on = pos_of(&nh_on, "你好").expect("惩罚开：「你好」须在候选中");
    let nh_user_off = pos_of(&nh_off, HOMOPHONE_NIHAO.1).expect("惩罚关：「泥壕」须可达");
    let nh_user_on = pos_of(&nh_on, HOMOPHONE_NIHAO.1);
    assert!(
        nh_static_on < 3,
        "惩罚开：静态「你好」须在前 3，实际第 {nh_static_on} 位 top={:?}",
        top_texts(&nh_on, 5)
    );
    if let Some(u_on) = nh_user_on {
        assert!(
            nh_user_off <= u_on,
            "关惩罚后「泥壕」名次不得更差：off={nh_user_off} on={u_on}"
        );
    }
    assert!(
        nh_user_off < 8,
        "关惩罚：高权「泥壕」应进前 8 pos={nh_user_off} top={:?}",
        top_texts(&nh_off, 8)
    );
}

#[test]
fn smoke_userdict_store_inbox_20k_persists_capped() {
    let dir = TempDir::new().unwrap();
    let inbox = dir.path().join(INBOX_FILENAME);

    if let Some(tsv_20k) = optional_20k() {
        std::fs::copy(&tsv_20k, &inbox).unwrap();
        eprintln!("inbox from {:?}", tsv_20k);
    } else {
        // 无真 20k 时合成：头词 + 垫条，仍验硬上限与落盘
        let mut body = String::from("# synthetic inbox\ncikexintiao\t刺客信条\t2413\n");
        for i in 0..19_999 {
            body.push_str(&format!("pad{i}\t垫{i}\t100\n"));
        }
        std::fs::write(&inbox, body).unwrap();
        eprintln!("inbox synthetic 20000 lines");
    }

    let t0 = Instant::now();
    let store = UserDictStore::open(dir.path()).expect("open store + drain inbox");
    eprintln!(
        "UserDictStore open+inbox → len={} in {:?}",
        store.len(),
        t0.elapsed()
    );
    assert!(store.len() <= 20_000, "硬上限 20000，实际 {}", store.len());
    assert!(store.len() >= 19_000, "应接近装满，实际 {}", store.len());
    assert!(
        store
            .query_prefix("cikexintiao")
            .iter()
            .any(|e| e.text == "刺客信条"),
        "inbox 导入后应能查到刺客信条"
    );
    drop(store);
    let reopened = UserDictStore::open(dir.path()).unwrap();
    assert!(reopened.len() >= 19_000);
    assert!(reopened
        .query_prefix("cikexintiao")
        .iter()
        .any(|e| e.text == "刺客信条"));
}
