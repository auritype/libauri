use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::RwLock;

use kernel::foundation::candidate::{Candidate, CandidateSource, UpdateFlag};
use kernel::foundation::token::OpaqueToken;
use kernel::protocol::frame::{VisualCommitFocus, VisualCommitState};
use kernel::protocol::stamp::{ApplicabilitySnapshot, ResultStamp};
use kernel::protocol::{display_candidate_from, DisplayCandidate, PresentationEvent};

/// Merger —— 前缀稳定性算法（Slot Stability）+ 增量差分更新
///
/// # 核心协议（在 Epoch 栅栏之上补充稳定性层）
/// - **StableSlot（INV-07）**：Slot 0 is submission-locked. Async refinement
///   MUST NOT replace it. Distinct AI suggestions go to Slot 1..N or Ghost.
///   G7/G9 unlock is not this presentation slice.
/// - **动态调序区（Slot 1-N）**：AI 结果返回后按权重重排（Jaccard 相似度感知），
///   以 `SilentReorder` 平滑替换；用户聚焦（`focus_locked`）时禁止重排，仅追加。
/// - 双重 Epoch 栅栏仍是第一道防线：过期 AI 结果整体丢弃（防覆盖错误）。
/// - 每次候选更新携带 `UpdateFlag`，区分「静默权重调序 / 用户翻页锁定 / 全量刷新」。
pub struct Merger {
    /// 最后一次 Fast Freeze 的 Epoch
    last_fast_epoch: AtomicU64,
    /// 冻结槽位（索引 0..FROZEN_SLOT_COUNT）；Slot 0 = StableSlot（INV-07）
    frozen_candidates: RwLock<Vec<Option<DisplayCandidate>>>,
    /// 动态调序区（Slot 1-N）：可被 AI 重排/增量更新的候选
    dynamic: RwLock<Vec<DisplayCandidate>>,
    /// 用户焦点锁定：正在与候选列表交互 → 禁止动态重排（仅追加）
    focus_locked: AtomicBool,
    /// Compat snapshot. Slot 0 override thresholds are inert (INV-07).
    #[allow(dead_code)]
    config: RwLock<MergerConfig>,
    /// ★ P3-D G10：当前 ApplicabilitySnapshot（Scheduler 在统一观察点更新；
    ///   `refine_append_stamped` 的 `ResultStamp::can_apply` 输入）
    current_snapshot: RwLock<Option<ApplicabilitySnapshot>>,
    /// ★ P3-G G15.1/G15.2：视觉提交状态（rendered_focus 绑定最近已确认呈现帧）
    visual_commit: RwLock<VisualCommitState>,
    /// ★ P3-G G15.1：最近提交焦点（commit_focus 裁决；无 ack → 保守 StableSlot）
    last_commit_focus: RwLock<VisualCommitFocus>,
    /// Phase C：G7∨G9 Speculative 视觉焦点（非 Stable 写入；Space 仍绑 CommitAnchor）
    speculative_focused: AtomicBool,
    /// Presentation 事件发送通道
    tx: crossbeam::channel::Sender<PresentationEvent>,
}

/// 首候选锁（First-Slot Locking）的 AI 例外门限
///
/// 协议值类型（A11）：Phase C 迁入 `kernel/protocol/stage`，本处 re-export 兼容。
pub use kernel::protocol::stage::MergerConfig;

/// 默认冻结槽位数（协议常量，A11；Phase C 迁入 `kernel/protocol/stage`）
pub use kernel::protocol::stage::FROZEN_SLOT_COUNT;

/// 候选词来源 ID（用于 Token 生成）
pub mod source_id {
    pub const TRIE: u8 = 1;
    pub const EMOJI: u8 = 2;
    pub const AI: u8 = 3;
    pub const CLOUD_AI: u8 = 4;
}

impl Merger {
    pub fn new(tx: crossbeam::channel::Sender<PresentationEvent>) -> Self {
        Self {
            last_fast_epoch: AtomicU64::new(0),
            frozen_candidates: RwLock::new(vec![None; FROZEN_SLOT_COUNT]),
            dynamic: RwLock::new(Vec::new()),
            focus_locked: AtomicBool::new(false),
            config: RwLock::new(MergerConfig::default()),
            current_snapshot: RwLock::new(None),
            visual_commit: RwLock::new(VisualCommitState::new(0, 0, false)),
            last_commit_focus: RwLock::new(VisualCommitFocus::StableSlot),
            speculative_focused: AtomicBool::new(false),
            tx,
        }
    }

    /// Phase C：标记 Speculative 视觉焦点（G7∨G9）。升 `animation_complete` 以便
    /// 诊断轨 `commit_focus(true)` 可返回 SpeculativeSlot；**不**改 StableSlot 内容。
    pub fn set_speculative_visual_focus(&self, focused: bool) {
        self.speculative_focused.store(focused, Ordering::Release);
        if focused {
            let mut vc = self.visual_commit.write().unwrap();
            vc.animation_complete = true;
        }
    }

    /// P3-G G15.1/G15.2：Render 帧序递增（每次 Candidates DTO 发出 = 一帧）
    fn next_render_frame(&self) -> u64 {
        let mut vc = self.visual_commit.write().unwrap();
        let frame = vc.rendered_candidate_generation.wrapping_add(1);
        vc.rendered_candidate_generation = frame;
        frame
    }

    /// P3-G G15.2：Platform 帧呈现完成回传（vsync / present ack；无 ack 保守取上一帧）
    pub fn present_frame_acked(&self, last_presented_frame_id: u64) {
        let mut vc = self.visual_commit.write().unwrap();
        vc.last_presented_frame_id = last_presented_frame_id;
        if last_presented_frame_id != 0 {
            // 帧已确认呈现 → Speculative 晋升动画视为已完成（≥1 帧）
            vc.animation_complete = true;
        }
    }

    /// P3-G G15.1：最近提交焦点（commit_focus 裁决；无 ack → 保守 StableSlot，P2 一致）
    pub fn last_commit_focus(&self) -> VisualCommitFocus {
        *self.last_commit_focus.read().unwrap()
    }

    /// P3-D G10：设置当前 ApplicabilitySnapshot（Scheduler 统一观察点更新）
    pub fn set_current_snapshot(&self, snapshot: Option<ApplicabilitySnapshot>) {
        *self.current_snapshot.write().unwrap() = snapshot;
    }

    /// Accept MergerConfig (ABI/config compat). Slot 0 override fields are unused.
    pub fn set_config(&self, config: MergerConfig) {
        *self.config.write().unwrap() = config;
    }

    /// 设置用户焦点锁定（禁止动态重排，仅追加）
    pub fn set_focus_locked(&self, locked: bool) {
        self.focus_locked.store(locked, Ordering::Relaxed);
    }

    /// 是否处于用户焦点锁定
    pub fn is_focus_locked(&self) -> bool {
        self.focus_locked.load(Ordering::Relaxed)
    }

    /// Fast Path 调用：填充冻结槽位并立即发送 UI 更新（全量刷新）
    ///
    /// # Arguments
    /// * `candidates` - Fast Path 生成的多路候选（携带元数据：权重/来源/覆盖音节数）
    /// * `epoch` - 当前状态 Epoch
    /// * `preedit` - 当前预编辑文本
    pub fn fast_freeze(&self, candidates: Vec<Candidate>, epoch: u64, preedit: String) {
        self.fast_freeze_with_flag(candidates, epoch, preedit, UpdateFlag::FullRefresh);
    }

    /// Fast Path 调用（带更新标志）：填充冻结槽位并立即发送 UI 更新
    ///
    /// 冻结槽位被标记为 `is_slot_locked`（Slot 0 锁），来源优先级取自 `Candidate.source`。
    pub fn fast_freeze_with_flag(
        &self,
        candidates: Vec<Candidate>,
        epoch: u64,
        preedit: String,
        flag: UpdateFlag,
    ) {
        self.last_fast_epoch.store(epoch, Ordering::Relaxed);

        // 新输入 → 重建基线：清空动态调序区，重置用户焦点锁
        *self.dynamic.write().unwrap() = Vec::new();
        self.focus_locked.store(false, Ordering::Relaxed);

        // 动态冻结数量：min(candidates.len(), FROZEN_SLOT_COUNT)
        let freeze_count = candidates.len().min(FROZEN_SLOT_COUNT);

        let mut frozen = self.frozen_candidates.write().unwrap();

        // 清空旧冻结槽位
        for slot in frozen.iter_mut() {
            *slot = None;
        }

        // 填充新冻结槽位（全部标记槽位锁定，携带来源/权重/覆盖音节数元数据）
        for (idx, c) in candidates.into_iter().take(freeze_count).enumerate() {
            let token = OpaqueToken::from_index(idx, source_id_from(c.source), epoch);
            let mut dc = display_candidate_from(&c, token, epoch);
            dc.is_slot_locked = true; // 冻结槽位（Slot 0 锁）
            frozen[idx] = Some(dc);
        }

        // 发送 UI 更新：先发 Preedit，再发 Candidates（携带更新标志）
        let cursor_pos = preedit.chars().count();
        let _ = self.tx.send(PresentationEvent::Preedit {
            text: preedit,
            cursor_pos,
            epoch,
        });

        let _ = self.tx.send(PresentationEvent::Candidates {
            frozen: frozen.iter().flatten().cloned().collect(),
            append: vec![],
            epoch,
            flag,
            rendered_candidate_generation: self.next_render_frame(),
        });
    }

    /// Background Path 调用：AI 结果增量更新（StableSlot freeze + 动态调序区）
    ///
    /// # 约束
    /// - Epoch 栅栏：过期结果静默丢弃（防覆盖错误，第一道防线）
    /// - **StableSlot（Slot 0）**：never replaced by async refinement (INV-07)
    /// - **动态调序区（Slot 1-N）**：按权重重排（去重 + Jaccard 相似度感知）；
    ///   `focus_locked` 时仅追加不重排
    pub fn refine_append(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
    ) {
        // P3-D G10：无 stamp → 退化为既有 Epoch 栅栏（P2 行为）
        self.refine_append_stamped(ai_candidates, source_epoch, ai_latency_ms, None);
    }

    /// Background Path 调用（P3-D G10 stamped 变体）：Epoch 栅栏 + `ResultStamp::can_apply`
    /// 依赖掩码准入。`stamp = None` 时与 `refine_append` 完全一致（P2 兼容）。
    pub fn refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    ) {
        let _ = self.try_refine_append_stamped(ai_candidates, source_epoch, ai_latency_ms, stamp);
    }

    /// ★ 阶段 2（additive）：stamped 注入并返回准入判定（true=已合并入动态调序区）。
    /// 准入链 = Epoch 栅栏（第一道防线）+ `ResultStamp::can_apply`（G10 依赖掩码）。
    pub fn try_refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    ) -> bool {
        // 第一道防线：Epoch 栅栏
        let current_epoch = self.last_fast_epoch.load(Ordering::Relaxed);
        if source_epoch != current_epoch {
            tracing::debug!(
                "Merger: dropping stale AI results (src_epoch={}, current={})",
                source_epoch,
                current_epoch
            );
            return false;
        }

        // P3-D G10：ResultStamp 依赖掩码准入（strict_all 与栅栏等价；其他掩码只校验标注维度）
        if let Some(st) = stamp {
            let snap = self.current_snapshot.read().unwrap();
            if let Some(cur) = snap.as_ref() {
                if !st.can_apply(cur) {
                    tracing::debug!("Merger: dropping AI results (ResultStamp::can_apply failed)");
                    return false;
                }
            }
        }

        let _ = ai_latency_ms;
        let focus = self.focus_locked.load(Ordering::Relaxed);
        let mut frozen = self.frozen_candidates.write().unwrap();

        // 旧动态区（用于 Jaccard 平滑性判断）
        let old_dynamic = self.dynamic.read().unwrap().clone();

        // 动态池 = 旧动态区 + 原冻结槽 1..N + AI 候选。Slot 0 stays frozen (INV-07).
        let mut pool: Vec<DisplayCandidate> = old_dynamic.clone();
        for slot in frozen.iter_mut().skip(1) {
            if let Some(dc) = slot.take() {
                pool.push(dc);
            }
        }

        for (idx, c) in ai_candidates.into_iter().enumerate() {
            let token = OpaqueToken::from_index(
                FROZEN_SLOT_COUNT + idx,
                source_id_from(c.source),
                source_epoch,
            );
            let mut dc = display_candidate_from(&c, token, source_epoch);
            dc.is_slot_locked = false;
            // NG-8：来源用 label/角标（AiRerank → "AI"），禁止把置信度拼进 surface。
            pool.push(dc);
        }

        // 动态调序区合并：去重 + 按权重重排；聚焦锁定时保持顺序仅追加
        let new_dynamic: Vec<DisplayCandidate> = if focus {
            // 用户聚焦：禁止重排，保持顺序；仅去掉重复（保留首现）
            let mut seen: HashMap<String, ()> = HashMap::new();
            pool.into_iter()
                .filter(|d| seen.insert(d.text.clone(), ()).is_none())
                .collect()
        } else {
            dedup_rerank(pool)
        };

        // Jaccard 相似度（旧动态区 vs 新动态区）—— 平滑动画决策的可观测依据
        let old_texts: Vec<String> = old_dynamic.iter().map(|d| d.text.clone()).collect();
        let new_texts: Vec<String> = new_dynamic.iter().map(|d| d.text.clone()).collect();
        let sim = jaccard_similarity(&old_texts, &new_texts);
        tracing::debug!(
            "Merger: AI refine -> {} dynamic candidates, Jaccard={:.2}, focus={}",
            new_dynamic.len(),
            sim,
            focus
        );

        // 发送 UI 更新：frozen = [Slot 0]（绝对稳定），append = 动态调序区（平滑动画）
        let frozen_out: Vec<DisplayCandidate> = frozen.iter().flatten().cloned().collect();
        let _ = self.tx.send(PresentationEvent::Candidates {
            frozen: frozen_out,
            append: new_dynamic.clone(),
            epoch: current_epoch,
            flag: UpdateFlag::SilentReorder,
            rendered_candidate_generation: self.next_render_frame(),
        });

        // 持久化新动态区
        *self.dynamic.write().unwrap() = new_dynamic;
        true
    }

    /// 用户翻页锁定：将当前冻结槽位置为 PageTurnLock，整页随翻页滑动。
    ///
    /// 保持候选内容不变（含动态调序区），仅通知 UI 本次为「用户主动翻页锁定」。
    pub fn page_lock(&self, epoch: u64) {
        let frozen = self.frozen_candidates.read().unwrap();
        let dynamic = self.dynamic.read().unwrap().clone();
        let _ = self.tx.send(PresentationEvent::Candidates {
            frozen: frozen.iter().flatten().cloned().collect(),
            append: dynamic,
            epoch,
            flag: UpdateFlag::PageTurnLock,
            rendered_candidate_generation: self.next_render_frame(),
        });
    }

    /// 发送提交事件（用于上屏后通知 UI）
    pub fn send_commit(&self, text: String, epoch: u64) {
        // P3-G G15.1：提交焦点裁决。Space 路径仍绑 CommitAnchor/Stable 文本；
        // speculative_focused 仅影响焦点诊断（G7∨G9 强调后可为 SpeculativeSlot）。
        let speculative = self.speculative_focused.load(Ordering::Acquire);
        let vc = self.visual_commit.read().unwrap();
        let focus = vc.commit_focus(speculative);
        drop(vc);
        *self.last_commit_focus.write().unwrap() = focus;
        let _ = self.tx.send(PresentationEvent::Commit { text, epoch });
    }

    /// P5（§6.9）：Ghost Text 显式接受提交（Tab/→ 采纳）——记录 GhostAdoption 焦点
    /// （G15.1 采纳焦点；Space 提交不受影响）。additive：不触碰 `send_commit` 既有语义。
    pub fn send_ghost_adoption_commit(&self, text: String, epoch: u64) {
        let vc = self.visual_commit.read().unwrap();
        let focus = vc.ghost_commit_focus(true);
        drop(vc);
        *self.last_commit_focus.write().unwrap() = focus;
        let _ = self.tx.send(PresentationEvent::Commit { text, epoch });
    }

    /// 发送预编辑文本（用于显示模式指示器等无候选场景）
    pub fn send_preedit(&self, text: &str, epoch: u64) {
        let _ = self.tx.send(PresentationEvent::Preedit {
            text: text.to_string(),
            cursor_pos: text.chars().count(),
            epoch,
        });
    }

    /// Notify InputMode (true = Direct).
    pub fn send_input_mode(&self, is_direct: bool, epoch: u64) {
        let _ = self
            .tx
            .send(PresentationEvent::InputMode { is_direct, epoch });
    }

    /// 清除所有候选（用于取消/提交后）
    pub fn clear(&self, epoch: u64) {
        let mut frozen = self.frozen_candidates.write().unwrap();
        for slot in frozen.iter_mut() {
            *slot = None;
        }
        *self.dynamic.write().unwrap() = Vec::new();
        self.focus_locked.store(false, Ordering::Relaxed);
        self.speculative_focused.store(false, Ordering::Release);
        // ★ D-21：Clear（提交/撤销/密码态）后推进 Epoch 栅栏——revoke 前发起的在途
        //   AI 结果 source_epoch 不再匹配，迟到结果被静默丢弃（防跨组合污染）
        self.last_fast_epoch.store(epoch, Ordering::Relaxed);
        let _ = self.tx.send(PresentationEvent::Clear { epoch });
    }

    /// ★ 发送 Ghost Text 更新（AI 续写流式增量）
    ///
    /// 每次收到 LLM token 时调用，前端据此渲染/更新半透明内联预览。
    pub fn send_ghost_text(&self, text: String, confidence: f32, is_streaming: bool, epoch: u64) {
        let _ = self.tx.send(PresentationEvent::GhostText {
            text,
            confidence,
            is_streaming,
            epoch,
        });
    }

    /// ROW3：五个建议槽（与首槽 GhostText 并存，供三行面板）。
    pub fn send_suggestions(&self, texts: [Option<String>; 5], epoch: u64) {
        let _ = self
            .tx
            .send(PresentationEvent::Suggestions { texts, epoch });
    }

    /// ★ 清除 Ghost Text（用户继续打字 / Esc / 取消）
    pub fn clear_ghost(&self, epoch: u64) {
        self.speculative_focused.store(false, Ordering::Release);
        let _ = self.tx.send(PresentationEvent::ClearGhost { epoch });
    }
}

/// 动态调序区去重 + 按权重重排（稳定 Slot 0 之外的高权重项前置）
///
/// 同文本保留更高优先级来源（source_priority 小者）或同源更高权重；
/// 最终按权重降序排列，供 UI 做平滑动画（SilentReorder）。
fn dedup_rerank(list: Vec<DisplayCandidate>) -> Vec<DisplayCandidate> {
    let mut idx: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<DisplayCandidate> = Vec::new();

    for c in list {
        match idx.get(&c.text).copied() {
            Some(i) => {
                let e = &out[i];
                let replace = c.source_priority < e.source_priority
                    || (c.source_priority == e.source_priority && c.weight > e.weight);
                if replace {
                    out[i] = c;
                }
            }
            None => {
                idx.insert(c.text.clone(), out.len());
                out.push(c);
            }
        }
    }

    out.sort_by(|a, b| {
        b.weight
            .partial_cmp(&a.weight)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// 两个文本集合的 Jaccard 相似度（动态调序平滑性判断：
/// 相似度高 → 纯重排（平滑动画）；相似度低 → 内容增强（仍静默追加））
fn jaccard_similarity(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let sa: std::collections::HashSet<&str> = a.iter().map(|s| s.as_str()).collect();
    let sb: std::collections::HashSet<&str> = b.iter().map(|s| s.as_str()).collect();
    let union = sa.union(&sb).count();
    if union == 0 {
        return 1.0;
    }
    let inter = sa.intersection(&sb).count();
    inter as f64 / union as f64
}

/// 同步类来源共用一个 Token 桶（词典/简拼/用户词），AI 用独立桶
///
/// `pub`：scheduler 在把展示候选写回 reducer 状态时需使用同一套 Token 映射。
pub fn source_id_from(src: CandidateSource) -> u8 {
    match src {
        CandidateSource::AiRerank => source_id::AI,
        _ => source_id::TRIE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fast_freeze_updates_epoch() {
        let (tx, _rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        let candidates = vec![
            Candidate::new("候选1", 1.0, CandidateSource::Viterbi, 1),
            Candidate::new("候选2", 0.8, CandidateSource::UserDict, 1),
        ];
        merger.fast_freeze(candidates, 42, "test".to_string());

        assert_eq!(merger.last_fast_epoch.load(Ordering::Relaxed), 42);

        let frozen = merger.frozen_candidates.read().unwrap();
        assert!(frozen[0].is_some());
        assert!(frozen[1].is_some());
        assert!(frozen[2].is_none()); // 只有 2 个候选，第 3 个槽为空
                                      // 冻结槽位携带元数据：来源标签 + 锁定
        let dc = frozen[0].as_ref().unwrap();
        assert!(dc.is_slot_locked, "冻结槽位应锁定");
        assert_eq!(dc.source_label.as_deref(), Some("词典"));
        assert_eq!(dc.consumed_syllable_count, 1);
    }

    #[test]
    fn test_stale_ai_results_dropped() {
        let (tx, _rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.last_fast_epoch.store(100, Ordering::Relaxed);

        // 发送过期 epoch 的 AI 结果 → 应该被静默丢弃
        merger.refine_append(
            vec![Candidate::new("AI候选", 0.9, CandidateSource::AiRerank, 1)],
            50, // 过期 epoch
            0,  // 延迟
        );

        // 冻结槽位应未被修改
        let frozen = merger.frozen_candidates.read().unwrap();
        assert!(frozen[0].is_none());
    }

    /// D-21：clear() 推进 Epoch 栅栏——revoke 后旧 epoch 的迟到 AI 结果被丢弃
    #[test]
    fn test_clear_advances_epoch_fence_drops_late_ai() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![Candidate::new("候选", 1.0, CandidateSource::Viterbi, 1)],
            42,
            "x".to_string(),
        );
        merger.clear(43);

        // 排空既有事件（fast_freeze 的 Candidates + clear 的 Clear）
        while rx.try_recv().is_ok() {}

        // revoke 前 epoch 的 AI 结果迟到 → 栅栏拒绝
        merger.refine_append(
            vec![Candidate::new("AI候选", 0.9, CandidateSource::AiRerank, 1)],
            42,
            0,
        );

        let mut saw_candidates = false;
        while let Ok(evt) = rx.try_recv() {
            if let PresentationEvent::Candidates { .. } = evt {
                saw_candidates = true;
            }
        }
        assert!(
            !saw_candidates,
            "D-21：clear 后旧 epoch AI 结果不得产出 Candidates 事件"
        );
    }

    /// 阶段 2：try_refine_append_stamped 返回准入判定（true=接受 / false=拒绝）
    #[test]
    fn test_try_refine_append_stamped_reports_admission() {
        let (tx, _rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![Candidate::new("首选", 2.0, CandidateSource::Viterbi, 1)],
            7,
            "x".to_string(),
        );

        // 同代结果 → 接受
        let ok = merger.try_refine_append_stamped(
            vec![Candidate::new("AI候选", 0.9, CandidateSource::AiRerank, 1)],
            7,
            0,
            None,
        );
        assert!(ok, "同代结果应被接受");

        // 过期结果 → 拒绝
        let stale = merger.try_refine_append_stamped(
            vec![Candidate::new("旧AI", 0.9, CandidateSource::AiRerank, 1)],
            6,
            0,
            None,
        );
        assert!(!stale, "过期结果应被拒绝");
    }

    /// 从接收端收集最后一个 Candidates 事件（frozen, append）
    fn last_candidates(
        rx: &crossbeam::channel::Receiver<PresentationEvent>,
    ) -> Option<(Vec<DisplayCandidate>, Vec<DisplayCandidate>)> {
        let mut last = None;
        while let Ok(evt) = rx.try_recv() {
            if let PresentationEvent::Candidates { frozen, append, .. } = evt {
                last = Some((frozen, append));
            }
        }
        last
    }

    #[test]
    fn test_first_slot_locked_against_low_score_ai() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![Candidate::new("首选", 3.0, CandidateSource::Viterbi, 1)],
            1,
            "x".to_string(),
        );

        // AI 权重低于 Slot 0（ΔScore < 门限）→ Slot 0 保持稳定
        merger.refine_append(
            vec![Candidate::new("AI弱", 1.0, CandidateSource::AiRerank, 1)],
            1,
            10,
        );
        let frozen = merger.frozen_candidates.read().unwrap();
        assert_eq!(
            frozen[0].as_ref().unwrap().text,
            "首选",
            "Slot 0 应保持稳定"
        );

        // AI 进入动态调序区（append）
        let (_frozen, append) = last_candidates(&rx).unwrap();
        assert!(append.iter().any(|d| d.text.starts_with("AI弱")));
    }

    #[test]
    fn test_first_slot_override_high_delta_low_latency() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![Candidate::new("首选", 3.0, CandidateSource::Viterbi, 1)],
            1,
            "x".to_string(),
        );

        // INV-07: high ΔScore + low latency still must not replace StableSlot.
        merger.refine_append(
            vec![Candidate::new("AI强", 8.0, CandidateSource::AiRerank, 1)],
            1,
            30,
        );
        let frozen = merger.frozen_candidates.read().unwrap();
        assert_eq!(
            frozen[0].as_ref().unwrap().text,
            "首选",
            "async refinement must not replace Slot 0"
        );

        let (_frozen, append) = last_candidates(&rx).unwrap();
        assert!(
            append.iter().any(|d| d.text.contains("AI强")),
            "AI belongs in Slot 1..N / dynamic, not StableSlot"
        );
        assert!(
            !append.iter().any(|d| d.text == "首选"),
            "StableSlot must stay in frozen[0], not demote into dynamic"
        );
    }

    #[test]
    fn test_first_slot_override_high_latency_rejected() {
        let (tx, _rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![Candidate::new("首选", 3.0, CandidateSource::Viterbi, 1)],
            1,
            "x".to_string(),
        );

        // 延迟 200ms > 50 → 即使 ΔScore 高也不覆盖
        merger.refine_append(
            vec![Candidate::new("AI慢", 9.0, CandidateSource::AiRerank, 1)],
            1,
            200,
        );
        let frozen = merger.frozen_candidates.read().unwrap();
        assert_eq!(
            frozen[0].as_ref().unwrap().text,
            "首选",
            "高延迟不得覆盖 Slot 0"
        );
    }

    #[test]
    fn test_dynamic_reorder_promotes_ai() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![
                Candidate::new("A", 1.0, CandidateSource::Viterbi, 1),
                Candidate::new("B", 0.5, CandidateSource::Viterbi, 1),
                Candidate::new("C", 0.3, CandidateSource::Viterbi, 1),
            ],
            1,
            "abc".to_string(),
        );

        // 高权重 AI（延迟 100ms > 50 → 不覆盖 Slot 0，只进动态区并按权重重排）
        merger.refine_append(
            vec![Candidate::new(
                "AI高权重",
                5.0,
                CandidateSource::AiRerank,
                1,
            )],
            1,
            100,
        );
        let frozen = merger.frozen_candidates.read().unwrap();
        assert_eq!(frozen[0].as_ref().unwrap().text, "A", "Slot 0 稳定");

        // 动态区按权重降序：AI 应提到最前（Slot 1）
        let (_frozen, append) = last_candidates(&rx).unwrap();
        assert!(
            append[0].text.starts_with("AI高权重"),
            "AI 应被提至动态区首位，实际: {:?}",
            append.iter().map(|d| d.text.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_focus_lock_blocks_reorder() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let merger = Merger::new(tx);

        merger.fast_freeze(
            vec![
                Candidate::new("A", 1.0, CandidateSource::Viterbi, 1),
                Candidate::new("B", 0.5, CandidateSource::Viterbi, 1),
                Candidate::new("C", 0.3, CandidateSource::Viterbi, 1),
            ],
            1,
            "abc".to_string(),
        );

        // 用户聚焦：禁止重排，AI 仅追加到尾部
        merger.set_focus_locked(true);
        merger.refine_append(
            vec![Candidate::new(
                "AI高权重",
                5.0,
                CandidateSource::AiRerank,
                1,
            )],
            1,
            100,
        );

        let (_frozen, append) = last_candidates(&rx).unwrap();
        let texts: Vec<String> = append.iter().map(|d| d.text.clone()).collect();
        assert_eq!(texts.len(), 3, "聚焦时不应重排，仅追加，实际: {:?}", texts);
        assert!(
            texts.last().unwrap().starts_with("AI高权重"),
            "聚焦时 AI 应在尾部，实际: {:?}",
            texts
        );
        assert!(merger.is_focus_locked());
    }

    #[test]
    fn test_jaccard_similarity_unit() {
        let a = vec!["x".to_string(), "y".to_string()];
        let b = vec!["y".to_string(), "z".to_string()];
        // {x,y} ∩ {y,z} = 1,  ∪ = 3 → 1/3
        assert!((jaccard_similarity(&a, &b) - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(jaccard_similarity(&a, &a), 1.0);
        let empty: Vec<String> = Vec::new();
        assert_eq!(jaccard_similarity(&empty, &empty), 1.0);
    }
}
