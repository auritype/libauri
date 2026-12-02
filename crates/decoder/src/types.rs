//! Engine-layer query result types.
//!
//! `DictEntry` is the engine's internal query result type, used by ViterbiDecoder
//! for span validation (pinyin_len / canonical_pinyin_len) and mixed-input
//! joined-pinyin whole-word promotion (canonical `pinyin` string).
//!
//! It is constructed from `HotCandidate` (storage layer) via `From` conversion.

use auri_lexical::HotCandidate;
use auri_protocol::Provenance;

/// 字典查询结果条目（engine 内部使用）
#[derive(Debug, Clone)]
pub struct DictEntry {
    pub text: String,
    pub frequency: u16,
    /// **行来源**（RFC R7 §5.1）。用户词判定唯一入口是 [`Provenance::is_user`]。
    ///
    /// v7 前此处是 `flags: u8` 且由行内 `cat_id` 低位推断来源；该位在真实语料上
    /// 误判 56,697 行静态条目为"用户词"。字段已删除（v7-only，不留兼容位）。
    pub provenance: Provenance,
    /// Canonical pinyin (no separators). Used for mixed Abbrev+Exact joined lookup.
    pub pinyin: String,
    /// 拼音字节长度（用于 Viterbi 跨度校验）
    pub pinyin_len: u16,
    /// 规范化拼音字节数（去除分隔符），v6 拼音已规范化故与 pinyin_len 相同
    pub canonical_pinyin_len: u16,
    /// 码元表原始字节（`len:4 | tone:3 | alt:1`；长度 = 产物 `unit_len` 列）。
    ///
    /// **整词命中**的行非空；差分层/用户词典条目与形码产物（`UNIT_TABLE = 0`）为空。
    /// 显示读音经 [`kernel::foundation::reading::render_bytes`] 由此渲染（§6.4 决策 A）。
    pub units: Vec<u8>,
    /// `alt` 异读扩展原始字节 `[n_readings][tones…]`；无扩展为空。
    pub alt: Vec<u8>,
}

impl From<HotCandidate> for DictEntry {
    fn from(c: HotCandidate) -> Self {
        let plen = c.pinyin.len() as u16;
        DictEntry {
            text: c.text,
            frequency: c.freq,
            // 来源随候选上行（静态产物 / 分档包 / 差分层 / 用户词典），
            // 不再有行内位推断（裁定 #4）。
            provenance: c.provenance,
            pinyin: c.pinyin,
            pinyin_len: plen,
            canonical_pinyin_len: plen,
            // 整词命中的码元表随候选上行 → 显示读音（§6.4 决策 A：仅整词命中填充）。
            // 直接**移动**引擎已分配的 Vec，不产生额外分配（热路径分配预算是硬约束）。
            units: c.units,
            alt: c.alt,
        }
    }
}
