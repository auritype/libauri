//! 单音节段习惯同音 TOP-1 → ROW3 建议区（到达序占槽）。
//!
//! 产品：单字候选 1–5 保持词库序；用户显式改选写入段习惯后，若偏好字不在
//! **当前可见页（ROW2 的 1–5）**，经建议区快捷访问。槽位先到先得，不钉死数字键。
//!
//! 去重口径必须是「可见页」而不是「全部候选」：单音节词库块常有上百个同音字，
//! 若按全量候选过滤，偏好字只要在整块里出现就永远进不了建议区（历史 bug）。
//!
//! 时序：习惯建议必须在**本键的同步 I 帧**里下发，因此由按键路径在帧渲染前
//! 同步查询并写入建议银行。若改走 FrameReady 增强帧，承载建议的帧 `frame_id`
//! 恒小于随后渲染的 presented 回执帧；宿主 `frame_is_applicable` 的单调门会把它
//! 当过期帧稳定丢弃，ROW3 永远收不到（用户报障：`guo` 选「涡」后不再出现）。

use crate::runtime::admission::SuggestionChannel;
use crate::runtime::latin_word::is_complete_pinyin;
use crate::state::CompositionState;

use super::Scheduler;

impl Scheduler {
    /// 完整单音节 → 规范化键；不满足门禁返回 `None`。
    fn habit_personalization_key(&self, current: &CompositionState) -> Option<String> {
        if !self.config.read().unwrap().segment_habit_enabled {
            return None;
        }
        if self.reconciliation_barrier()
            || current.password_mode
            || !current.is_native()
            || self.effective_policy().latin_overlay_active()
            || !current.accumulated_chars.is_empty()
        {
            return None;
        }
        let raw = current.preedit_str();
        let frozen = current.frozen_prefix_byte_end().min(raw.len());
        let tail = &raw[frozen..];
        let mut normalized = String::with_capacity(tail.len());
        for c in tail.chars() {
            if c == '\'' {
                continue;
            }
            if !c.is_ascii_lowercase() {
                return None;
            }
            normalized.push(c);
        }
        if !is_complete_pinyin(&normalized) {
            return None;
        }
        // 逐字相位（`is_per_char_selecting`）**不排除**：单音节输入本来就可能投影进
        // PerCharFirstSlot，那正是本功能的目标场景；`page_candidates()` 已按
        // `active_candidates()` 自动取 char 列表或短语列表。
        if self.split_syllables(&normalized).len() != 1 {
            return None;
        }
        Some(normalized)
    }

    /// 键处理末尾同步执行：查段习惯同音 TOP-1，按到达序写入建议银行。
    ///
    /// 必须在 C-ABI 渲染本键同步帧**之前**调用（按键路径已保证），这样
    /// `publish_suggestion_bank` 写入的 suggestions 会随同一个 I 帧下发，
    /// 宿主同步路径即可直出 ROW3，不再依赖异步 FrameReady。
    pub fn sync_post_frame_habit_personalization(&self, current: &CompositionState) {
        let epoch = current.epoch;
        let Some(key) = self.habit_personalization_key(current) else {
            self.clear_habit_personalization_channel(epoch);
            return;
        };
        // 只与 ROW2 **当前可见页** 去重；全量候选块（可含上百同音字）不参与。
        let exclude: Vec<String> = current
            .page_candidates()
            .iter()
            .map(|c| c.text.clone())
            .collect();
        let scheme = self.current_input_scheme();
        let top = self.segment_habit.top_surface_scoped(scheme, &key);
        let texts: Vec<String> = top
            .into_iter()
            .filter(|t| !exclude.iter().any(|e| e == t))
            .collect();
        let changed = {
            let mut bank = self.ghost_state.lock().unwrap();
            bank.replace_channel_inplace(SuggestionChannel::HabitPersonalization, &texts, epoch)
        };
        if changed {
            self.publish_suggestion_bank(epoch);
        }
    }

    fn clear_habit_personalization_channel(&self, epoch: u64) {
        let changed = {
            let mut bank = self.ghost_state.lock().unwrap();
            bank.replace_channel_inplace(SuggestionChannel::HabitPersonalization, &[], epoch)
        };
        if changed {
            self.publish_suggestion_bank(epoch);
        }
    }
}
