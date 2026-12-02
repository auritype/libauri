//! v6.3 LexicalRecord / LexicalRecordRef / PageInterval
//!
//! 依据：协议 §四（LexicalRecord 布局语义）、定义 3（PageInterval）。

use super::key::LexicalKey;

/// 协议层定位类型（协议定义 3，冻结）：minimal covering page interval。
///
/// 物理编码已裁决锁定 Strategy A（packed u64，协议 §9.4）；
/// 协议层任何接口只接触 `PageInterval`，不感知物理编码差异。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageInterval {
    pub first_page: u32,
    pub last_page: u32,
}

impl PageInterval {
    #[inline]
    pub fn new(first_page: u32, last_page: u32) -> Self {
        PageInterval {
            first_page,
            last_page,
        }
    }

    /// Snapshot Bounds（不变量 #26，冻结）：
    /// `0 <= first_page <= last_page < page_count`。
    #[inline]
    pub fn is_valid(&self, page_count: u32) -> bool {
        self.first_page <= self.last_page && self.last_page < page_count
    }

    /// 区间跨度（页数，含两端）。
    #[inline]
    pub fn span(&self) -> u32 {
        self.last_page - self.first_page
    }

    /// `P` 是否为纯内部页（`F < P < L`，协议定义 4 的 Scan All 区）。
    #[inline]
    pub fn is_interior(&self, page_id: u32) -> bool {
        self.first_page < page_id && page_id < self.last_page
    }

    /// 单页场景（`F == L` → 单页全页 Filter，协议 §五.1）。
    #[inline]
    pub fn is_single_page(&self) -> bool {
        self.first_page == self.last_page
    }
}

/// 对 Page 行的引用（协议 §四）：key + frequency。
///
/// - `frequency` 是 Lexical Record Attribute，**不是 Ranking Score**；
/// - **无行级类别**（v7 裁定 #4）：第 5 列是 `unit_len`（码元数），
///   属页层结构信息，不经本契约暴露；行的来源由查询层 `provenance` 携带；
/// - 生命周期受 `StaticSnapshot` 约束；禁止 `Candidate` 术语
///   （仅保留在上层 Retrieval / Ranking 语境）。
#[derive(Debug, Clone, Copy)]
pub struct LexicalRecordRef<'a> {
    pub pinyin: &'a [u8],
    pub text: &'a str,
    pub frequency: u16,
    /// 码元表原始字节（每字节 `len:4 | tone:3 | alt:1`）；形码产物为空切片。
    ///
    /// **仅"整词命中"（本行即候选）**时用于读音渲染（字节规范 §6.4 决策 A）；
    /// 组合路径不得据此拼接读音（组合由上层构造，其行视图为空）。
    pub units: &'a [u8],
    /// 异读扩展原始字节 `[n_readings][tone…]`；无扩展或形码产物为空切片。
    pub alt: &'a [u8],
}

impl<'a> LexicalRecordRef<'a> {
    /// 该行的完整 LexicalKey。
    #[inline]
    pub fn key(&self) -> LexicalKey<'a> {
        LexicalKey::new(self.pinyin, self.text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_interval_validity() {
        assert!(PageInterval::new(0, 0).is_valid(1));
        assert!(PageInterval::new(3, 7).is_valid(8));
        assert!(!PageInterval::new(3, 7).is_valid(7)); // last >= page_count
        assert!(!PageInterval::new(7, 3).is_valid(8)); // first > last
    }

    #[test]
    fn page_interval_geometry() {
        let iv = PageInterval::new(10, 14);
        assert_eq!(iv.span(), 4);
        assert!(iv.is_interior(11) && iv.is_interior(13));
        assert!(!iv.is_interior(10) && !iv.is_interior(14) && !iv.is_interior(9));
        assert!(!iv.is_single_page());
        assert!(PageInterval::new(5, 5).is_single_page());
    }

    #[test]
    fn record_ref_key() {
        let r = LexicalRecordRef {
            pinyin: b"shanghai",
            text: "上海",
            frequency: 100,
            units: &[],
            alt: &[],
        };
        assert_eq!(r.key().pinyin, b"shanghai");
        assert_eq!(r.key().text, "上海".as_bytes());
        assert_eq!(r.frequency, 100);
    }
}
