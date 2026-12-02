//! N1 Speculative Multi-Token 协议（P4-F，§6.8 注释 + Medusa 式）—— 4–8 token draft
//! + verify/accept。protocol-preserving 纯值类型前置（异步侧挂，Enhancement Path）。
//!
//! - **N1**：Medusa 式 4–8 token draft（仍异步仍 Synthetic，G14）；`verify_draft` 前缀匹配
//!   （draft 中与 target 前缀一致的 token 全接受，首个不匹配处重算——KV 增量复用）。
//! - 纪律：纯异步不落首屏；默认关停不影响既有行为（P4 Gate：接入验证与既有候选一致性）。
//! - P1-4 第一阶段已先行 1–4 token（`SyntheticDraft::within_stage1_budget`）；本类型为
//!   P4 升级的 4–8 token 协议面。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::protocol::stamp::AcceptanceMode;

/// Speculative draft（Medusa 式 4–8 token；仍异步仍 Synthetic）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeculativeDraft {
    /// draft token 序列（4–8 token）
    pub tokens: SmallVec<[u32; 8]>,
    /// draft 长度 k（4 ≤ k ≤ 8）
    pub k: u8,
    /// 接受粒度（Phrase = Tab 整短语 / Suffix = → 后缀）
    pub acceptance_mode: AcceptanceMode,
}

impl SpeculativeDraft {
    /// N1：draft 长度 4–8 校验
    pub fn valid_k(&self) -> bool {
        (4..=8).contains(&self.k) && self.tokens.len() == self.k as usize
    }

    /// 已验证前缀（verification 产出；供 KV 增量复用）
    pub fn verified_prefix(&self, accepted_count: usize) -> SmallVec<[u32; 8]> {
        self.tokens.iter().take(accepted_count).copied().collect()
    }
}

/// Draft verification 结果（Medusa verify）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DraftVerification {
    /// 被接受的 token 数（前缀匹配；0 = 首个即拒绝）
    pub accepted_count: usize,
    /// 首个不匹配索引（None = 全接受）
    pub rejected_index: Option<usize>,
}

/// N1 verify：前缀匹配——逐 token 对比 draft vs target，返回接受数 + 首个拒绝位。
///
/// 全接受（draft 是 target 前缀）→ `rejected_index = None`；否则首个不匹配索引处
/// 重算（KV 增量复用只重算被拒段）。
pub fn verify_draft(draft: &[u32], target: &[u32]) -> DraftVerification {
    let mut accepted = 0;
    for (i, &t) in draft.iter().enumerate() {
        if target.get(i) == Some(&t) {
            accepted += 1;
        } else {
            return DraftVerification {
                accepted_count: accepted,
                rejected_index: Some(i),
            };
        }
    }
    DraftVerification {
        accepted_count: accepted,
        rejected_index: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(tokens: &[u32]) -> SpeculativeDraft {
        SpeculativeDraft {
            tokens: SmallVec::from_slice(tokens),
            k: tokens.len() as u8,
            acceptance_mode: AcceptanceMode::Phrase,
        }
    }

    #[test]
    fn valid_k_4_to_8() {
        assert!(draft(&[1, 2, 3, 4]).valid_k(), "k=4 合法");
        assert!(draft(&[1, 2, 3, 4, 5, 6, 7, 8]).valid_k(), "k=8 合法");
        assert!(!draft(&[1, 2, 3]).valid_k(), "k=3 < 4 非法");
        let mut too_long = SmallVec::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        too_long.truncate(9);
        let d = SpeculativeDraft {
            tokens: too_long,
            k: 9,
            acceptance_mode: AcceptanceMode::Phrase,
        };
        assert!(!d.valid_k(), "k=9 > 8 非法");
    }

    #[test]
    fn verify_full_prefix_accept() {
        // draft 全为 target 前缀 → 全接受，rejected None
        let v = verify_draft(&[1, 2, 3, 4], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(v.accepted_count, 4);
        assert_eq!(v.rejected_index, None);
        // draft 与 target 完全一致
        let v2 = verify_draft(&[1, 2, 3, 4], &[1, 2, 3, 4]);
        assert_eq!(v2.accepted_count, 4);
        assert_eq!(v2.rejected_index, None);
    }

    #[test]
    fn verify_partial_reject() {
        // 首个不匹配在 index 2 → 接受前 2 个
        let v = verify_draft(&[1, 2, 9, 4], &[1, 2, 3, 4]);
        assert_eq!(v.accepted_count, 2);
        assert_eq!(v.rejected_index, Some(2));
        // 首个即拒绝
        let v2 = verify_draft(&[9, 2, 3, 4], &[1, 2, 3, 4]);
        assert_eq!(v2.accepted_count, 0);
        assert_eq!(v2.rejected_index, Some(0));
    }

    #[test]
    fn verified_prefix_truncates() {
        let d = draft(&[1, 2, 3, 4]);
        let v = verify_draft(&d.tokens, &[1, 2, 3, 4, 5, 6]);
        let prefix = d.verified_prefix(v.accepted_count);
        assert_eq!(prefix.as_slice(), &[1, 2, 3, 4]);
    }
}
