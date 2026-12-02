//! PresentSink 契约实现（G0-Rev1 §4.7 依赖倒置；Phase C 2026-08-18）
//!
//! `Merger`（auri-ranking）实现 `kernel::protocol::stage::PresentSink`——
//! Scheduler（kernel/runtime）与 AI Worker（c-abi 装配层）经此契约发布
//! PresentationEvent，无需依赖 auri-ranking 具体类型。
//!
//! 转发到 Merger 既有方法（inherent 方法优先于 trait 方法，无递归）。

use kernel::foundation::candidate::{Candidate, UpdateFlag};
use kernel::protocol::frame::VisualCommitFocus;
use kernel::protocol::stage::{MergerConfig, PresentSink};
use kernel::protocol::stamp::{ApplicabilitySnapshot, ResultStamp};

use crate::merger::Merger;

impl PresentSink for Merger {
    fn send_commit(&self, text: String, epoch: u64) {
        self.send_commit(text, epoch);
    }

    fn send_ghost_adoption_commit(&self, text: String, epoch: u64) {
        self.send_ghost_adoption_commit(text, epoch);
    }

    fn send_input_mode(&self, is_direct: bool, epoch: u64) {
        self.send_input_mode(is_direct, epoch);
    }

    fn send_ghost_text(&self, text: String, confidence: f32, is_streaming: bool, epoch: u64) {
        self.send_ghost_text(text, confidence, is_streaming, epoch);
    }

    fn send_suggestions(&self, texts: [Option<String>; 5], epoch: u64) {
        self.send_suggestions(texts, epoch);
    }

    fn clear(&self, epoch: u64) {
        self.clear(epoch);
    }

    fn clear_ghost(&self, epoch: u64) {
        self.clear_ghost(epoch);
    }

    fn fast_freeze(&self, candidates: Vec<Candidate>, epoch: u64, preedit: String) {
        self.fast_freeze(candidates, epoch, preedit);
    }

    fn fast_freeze_with_flag(
        &self,
        candidates: Vec<Candidate>,
        epoch: u64,
        preedit: String,
        flag: UpdateFlag,
    ) {
        self.fast_freeze_with_flag(candidates, epoch, preedit, flag);
    }

    fn refine_append(&self, ai_candidates: Vec<Candidate>, source_epoch: u64, ai_latency_ms: u64) {
        self.refine_append(ai_candidates, source_epoch, ai_latency_ms);
    }

    fn refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    ) {
        self.refine_append_stamped(ai_candidates, source_epoch, ai_latency_ms, stamp);
    }

    fn try_refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    ) -> bool {
        self.try_refine_append_stamped(ai_candidates, source_epoch, ai_latency_ms, stamp)
    }

    fn page_lock(&self, epoch: u64) {
        self.page_lock(epoch);
    }

    fn set_current_snapshot(&self, snapshot: Option<ApplicabilitySnapshot>) {
        self.set_current_snapshot(snapshot);
    }

    fn set_config(&self, config: MergerConfig) {
        self.set_config(config);
    }

    fn set_focus_locked(&self, locked: bool) {
        self.set_focus_locked(locked);
    }

    fn is_focus_locked(&self) -> bool {
        self.is_focus_locked()
    }

    fn last_commit_focus(&self) -> VisualCommitFocus {
        self.last_commit_focus()
    }

    fn present_frame_acked(&self, last_presented_frame_id: u64) {
        self.present_frame_acked(last_presented_frame_id);
    }

    fn set_speculative_visual_focus(&self, focused: bool) {
        self.set_speculative_visual_focus(focused);
    }
}
