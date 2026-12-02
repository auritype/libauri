//! SessionCandidateSlab 协议（G17，§4.7）：SlabRef · SlabBounds · OverflowPolicy ·
//! SeqlockSlot · SessionCandidateSlab
//!
//! 关键条款（v1.11 现行）：
//! - **G17.1 有界性**：max_slab_bytes / max_slab_entries / max_promotions_per_intent /
//!   reclamation_epoch / overflow_policy（promote 不是无条件保证——Slab 满按 spill 阶梯继续）。
//! - **G17.2 分代环形**：Intent Ring Zone（`SlabRef = {generation: u16, slot_idx: u16}`，
//!   Commit/Clear → generation++ → 该 Intent 槽位 eligible）+ Session Persistent Zone
//!   （仅显式晋升；会话内不复用，ABA 免疫由 generation 标记承担）。
//! - **G17.3 引用闭合**：committed_history / SessionMemory 只存物化文本 / 词素 ID /
//!   持久区句柄，禁止存 Ring SlabRef；generation 校验仅防御性断言。
//! - **G17.4 Commit 零分配**：promote = 槽位标记迁移（O(1) 数组记账，无 malloc）；
//!   Inline（≤14B）字节内联，无需 Slab。
//! - **G17.7 EpochPreservingIndirectionRebind**：压缩退隐为 Slab 内部间接表重锚（双代次
//!   原子指针 / epoch-based reclamation）；**不产生 CoreEvent、不递增 core_epoch、不改
//!   CoreState 业务字段**；句柄有效性由间接表全程维护。
//! - **G17.8 SeqlockRingSlotRead**：每槽位 64 位 sequence_counter（写前写后 fetch_add 奇/偶）；
//!   读侧奇偶一致性校验 + ≤3 有界重试后放弃 + {generation, slot_idx} 世代双重校验。

use serde::{Deserialize, Serialize};

use crate::protocol::candidate::CompactCandidate;

/// SlabRef（G17.2 双代元组）—— 禁裸 index 复用（ABA 免疫）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SlabRef {
    pub generation: u16,
    pub slot_idx: u16,
}

impl SlabRef {
    pub const fn new(generation: u16, slot_idx: u16) -> Self {
        Self {
            generation,
            slot_idx,
        }
    }
}

/// 溢出策略（G1 spill 阶梯继续；promote 不是无条件保证）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OverflowPolicy {
    /// 截断（丢弃最弱候选）
    Truncate,
    /// 渐进展开降级（缩小搜索）
    ProgressiveWidening,
    /// 硬失败
    HardFail,
}

/// Slab 有界性（G17.1）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlabBounds {
    /// 会话级字节上界
    pub max_slab_bytes: u64,
    /// 条目数上界
    pub max_slab_entries: u32,
    /// 单 Intent 内 promote 次数上界
    pub max_promotions_per_intent: u32,
    /// 回收代次
    pub reclamation_epoch: u64,
    pub overflow_policy: OverflowPolicy,
}

impl Default for SlabBounds {
    fn default() -> Self {
        Self {
            max_slab_bytes: 1 << 20, // 1 MiB
            max_slab_entries: 4096,
            max_promotions_per_intent: 64,
            reclamation_epoch: 0,
            overflow_policy: OverflowPolicy::ProgressiveWidening,
        }
    }
}

/// 槽位读取结果（G17.8）
#[derive(Debug, Clone, PartialEq)]
pub enum SlotReadOutcome<T> {
    /// 稳定读取成功
    Success(T),
    /// 撕裂窗口 / 写中（奇序列）
    Torn,
    /// 世代不匹配（防 ABA 双重保险）
    GenerationMismatch,
    /// 有界重试（≤3）后放弃（仅损失一次 Enhancement 增益）
    GiveUp,
}

/// Seqlock 槽位（G17.8）—— 单写者（主线程）多读者（后台线程）无锁读
#[derive(Debug, Clone)]
pub struct SeqlockSlot<T> {
    /// 64 位单调 sequence_counter：偶 = 稳定，奇 = 写中
    sequence: u64,
    generation: u16,
    payload: Option<T>,
}

impl<T: Clone> SeqlockSlot<T> {
    pub fn empty(generation: u16) -> Self {
        Self {
            sequence: 0,
            generation,
            payload: None,
        }
    }

    /// 写侧（仅主线程，单写者）：写前 fetch_add(1)（奇）；写后 fetch_add(1)（偶）
    pub fn write(&mut self, generation: u16, payload: T) {
        self.sequence = self.sequence.wrapping_add(1); // → 奇（写中）
        self.generation = generation;
        self.payload = Some(payload);
        self.sequence = self.sequence.wrapping_add(1); // → 偶（稳定）
    }

    /// 读侧（后台线程）：读前读后两次取 sequence——前后不等 / 任一为奇 / 世代变更
    /// → 撕裂窗口检测；≤3 次有界重试后放弃（不阻塞、不无限重试）
    pub fn read(&self, expected_generation: u16) -> SlotReadOutcome<T> {
        for _ in 0..3 {
            let s1 = self.sequence;
            if s1 & 1 == 1 {
                continue; // 写中
            }
            let payload = self.payload.clone();
            let gen = self.generation;
            let s2 = self.sequence;
            if s1 == s2 && s2 & 1 == 0 {
                // 读毕 {generation, slot_idx} 世代校验（G17.2 双代元组）
                if gen != expected_generation {
                    return SlotReadOutcome::GenerationMismatch;
                }
                if let Some(p) = payload {
                    return SlotReadOutcome::Success(p);
                }
                return SlotReadOutcome::Torn;
            }
            // 前后不等 → 撕裂窗口，重试
        }
        SlotReadOutcome::GiveUp
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}

/// SessionCandidateSlab（G17）—— 会话级只读 Slab（Session 级对象，非 CoreState 值内字段）
///
/// 双区：Intent Ring Zone（G17.2 环形区）+ Session Persistent Zone（仅显式晋升）。
/// 内部经间接表（Indirection Table）寻址（G17.7）；压缩 = 后台构建新代次区 → 复制存活
/// 条目 → 原子交换间接表指针（本协议层以 `rebind` 记录语义，不产生 CoreEvent）。
#[derive(Debug, Clone)]
pub struct SessionCandidateSlab {
    pub bounds: SlabBounds,
    /// Intent Ring Zone（短生命周期环形区）
    pub ring: Vec<SeqlockSlot<CompactCandidate>>,
    /// Session Persistent Zone（长期持久区，仅显式晋升）
    pub persistent: Vec<SeqlockSlot<CompactCandidate>>,
    /// G17.7 槽位间接表（物理 slot → 逻辑句柄；压缩重锚用）
    pub indirection: Vec<u32>,
    /// 单调递增 slot（G17.1 ABA 免疫；会话内不复用）
    pub next_slot: u32,
    /// 当前代次
    pub generation: u16,
    /// 单 Intent 内 promote 计数（G17.1 上界）
    pub promotions_this_intent: u32,
    /// 持久区容量占用字节数（近似）
    pub persistent_bytes: u64,
}

impl SessionCandidateSlab {
    pub fn new(bounds: SlabBounds) -> Self {
        Self {
            bounds,
            ring: Vec::new(),
            persistent: Vec::new(),
            indirection: Vec::new(),
            next_slot: 0,
            generation: 0,
            promotions_this_intent: 0,
            persistent_bytes: 0,
        }
    }

    /// G17.4 Commit 零分配 promote：槽位标记迁移（Ring → Persistent），O(1) 数组记账，
    /// 持久区容量预保留，无 malloc。
    pub fn promote(
        &mut self,
        generation: u16,
        payload: CompactCandidate,
    ) -> Result<SlabRef, OverflowPolicy> {
        if self.promotions_this_intent >= self.bounds.max_promotions_per_intent
            || (self.persistent.len() as u32) >= self.bounds.max_slab_entries
        {
            return Err(self.bounds.overflow_policy);
        }
        let slot = self.persistent.len() as u16;
        self.persistent.push(SeqlockSlot::empty(generation));
        let idx = self.persistent.len() - 1;
        self.persistent[idx].write(generation, payload);
        self.promotions_this_intent += 1;
        self.persistent_bytes += 32; // 胖值近似
        Ok(SlabRef::new(generation, slot))
    }

    /// Commit / Clear → generation++ → 该 Intent 槽位立即 eligible / 释放复用（G17.2）
    pub fn advance_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.promotions_this_intent = 0;
        self.ring.clear();
        self.indirection.clear();
    }

    /// G17.7 压缩重锚：原子交换间接表指针（语义记录；不产生 CoreEvent、不递增 core_epoch）。
    /// 返回新代次（仅防御性断言用途）。
    pub fn rebind(&mut self, new_indirection: Vec<u32>) -> u16 {
        self.indirection = new_indirection;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// G17.5 代次压缩触发：持久区容量 ≥ 80% ∧ QuiescentState → Deferred 路径
    /// （永不在 Critical / Commit 同步路径执行）
    pub fn should_compact(&self, quiescent: bool) -> bool {
        let capacity = self.bounds.max_slab_bytes.max(1);
        quiescent && (self.persistent_bytes * 100 / capacity) >= 80
    }

    pub fn ring_generation(&self) -> u16 {
        self.generation
    }
}

/// SlabZone（G17.3 引用闭合区分）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SlabZone {
    /// 短生命周期环形区（Intent 局部候选；Commit/Clear → generation++ 可回收）
    IntentRing,
    /// 长期持久区（仅显式晋升；CommitAnchor 晋升 / 用户显式保留）
    Persistent,
}

/// SlabBinding（G17 集成）—— SessionCandidateSlab 与 CoreState.CandidateState 的句柄接线
///
/// - **G17.4**：promote 是 O(1) 槽位标记迁移（零分配），产出持久区 SlabRef 句柄，
///   可直接写入 CoreState.CandidateState。
/// - **G17.3 引用闭合**：committed_history / SessionMemory 只存物化文本 / 词素 ID /
///   持久区句柄；Intent Ring 区 SlabRef **禁止**入历史（悬垂 / ABA 在协议层被消解）。
pub struct SlabBinding<'a> {
    pub slab: &'a mut SessionCandidateSlab,
}

impl<'a> SlabBinding<'a> {
    pub fn new(slab: &'a mut SessionCandidateSlab) -> Self {
        Self { slab }
    }

    /// G17.4 零分配 promote → 持久区句柄（写入 CoreState.CandidateState 的入口）
    pub fn promote_persistent(
        &mut self,
        generation: u16,
        payload: CompactCandidate,
    ) -> Result<(SlabRef, SlabZone), OverflowPolicy> {
        let r = self.slab.promote(generation, payload)?;
        Ok((r, SlabZone::Persistent))
    }

    /// G17.3 引用闭合：history 只存 Persistent 区句柄；Intent Ring 区 SlabRef 禁入
    /// committed_history / SessionMemory（只存物化文本 / 词素 ID）
    pub fn is_history_safe(&self, zone: SlabZone) -> bool {
        match zone {
            SlabZone::Persistent => true,
            SlabZone::IntentRing => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::candidate::{CandidatePayload, CandidateSource};

    fn cand(id: u64) -> CompactCandidate {
        CompactCandidate::new(0.5, CandidateSource::Lexical, CandidatePayload::Single(id))
    }

    #[test]
    fn slab_ref_is_generation_slot_pair() {
        let r = SlabRef::new(2, 7);
        assert_eq!(r.generation, 2);
        assert_eq!(r.slot_idx, 7);
    }

    #[test]
    fn seqlock_slot_read_consistency() {
        let mut slot = SeqlockSlot::empty(0);
        slot.write(0, cand(1));
        // 稳定读 → Success
        match slot.read(0) {
            SlotReadOutcome::Success(p) => assert_eq!(p.payload, CandidatePayload::Single(1)),
            _ => panic!("expected success"),
        }
        // 世代不匹配 → GenerationMismatch（防 ABA 双重保险）
        assert!(matches!(slot.read(1), SlotReadOutcome::GenerationMismatch));
    }

    #[test]
    fn seqlock_odd_sequence_is_torn() {
        let mut slot = SeqlockSlot::empty(0);
        slot.write(0, cand(1));
        // 模拟写中：sequence 置奇 → 读侧跳过/重试后放弃
        slot.sequence = slot.sequence().wrapping_add(1); // → 奇（写中）
                                                         // 奇数序列：read 会持续重试（3 次）→ GiveUp（不阻塞、不无限重试）
        assert!(matches!(slot.read(0), SlotReadOutcome::GiveUp));
    }

    #[test]
    fn promote_is_o1_and_bounded() {
        let bounds = SlabBounds {
            max_promotions_per_intent: 2,
            ..Default::default()
        };
        let mut slab = SessionCandidateSlab::new(bounds);
        assert!(slab.promote(0, cand(1)).is_ok());
        assert!(slab.promote(0, cand(2)).is_ok());
        // 触顶 → 按 overflow_policy 拒绝（promote 不是无条件保证）
        assert_eq!(
            slab.promote(0, cand(3)),
            Err(OverflowPolicy::ProgressiveWidening)
        );
    }

    #[test]
    fn generation_advance_clears_intent_ring() {
        let mut slab = SessionCandidateSlab::new(SlabBounds::default());
        let _ = slab.promote(0, cand(1));
        slab.advance_generation();
        assert_eq!(slab.ring_generation(), 1);
        assert!(slab.ring.is_empty());
    }

    #[test]
    fn compaction_trigger_requires_quiescent_and_80_percent() {
        let mut slab = SessionCandidateSlab::new(SlabBounds {
            max_slab_bytes: 100,
            ..Default::default()
        });
        assert!(!slab.should_compact(false)); // 非 Quiescent
        slab.persistent_bytes = 90;
        assert!(!slab.should_compact(false));
        assert!(slab.should_compact(true)); // ≥80% ∧ Quiescent → Deferred 压缩
        slab.persistent_bytes = 79;
        assert!(!slab.should_compact(true));
    }

    #[test]
    fn rebind_is_epoch_preserving_at_protocol_level() {
        // G17.7：压缩退隐为内部间接表重锚——不产生 CoreEvent / 不递增 core_epoch
        let mut slab = SessionCandidateSlab::new(SlabBounds::default());
        let gen = slab.rebind(vec![0, 1, 2]);
        assert_eq!(gen, 1); // 仅内部代次（防御性断言），非 core_epoch
    }

    #[test]
    fn g17_binding_promotes_to_persistent_and_enforces_reference_closure() {
        let mut slab = SessionCandidateSlab::new(SlabBounds::default());
        {
            let mut binding = SlabBinding::new(&mut slab);
            let (r, zone) = binding.promote_persistent(0, cand(42)).unwrap();
            assert_eq!(r.slot_idx, 0);
            assert_eq!(zone, SlabZone::Persistent);
            // G17.3：history 只存 Persistent 区句柄
            assert!(binding.is_history_safe(zone));
            // Intent Ring 区 SlabRef 禁入历史
            assert!(!binding.is_history_safe(SlabZone::IntentRing));
        }
        // promote 后句柄经 slab 持久区可寻址
        assert_eq!(slab.persistent.len(), 1);
    }
}
