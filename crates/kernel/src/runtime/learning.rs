//! P2：统一 LearningEvent 与投影分发（ADR-0012 §6）。
//!
//! 一次真实用户行为先表达为 [`LearningEvent`]，再由 [`LearningDispatcher`]
//! 投影到段习惯 / 输入历史。RecentUsage 是 Input History 的派生状态，随
//! History 写入自动更新，因此没有独立投影目标。
//!
//! 分工：
//! - 事件构造方（Scheduler）只负责确认“这次行为是否具备学习证据”：
//!   整段候选覆盖、surface 合法、显式改选上下文等；
//! - dispatcher 负责统一门禁（`learning_allowed`）、目标可用性和
//!   `event_id` 幂等去重。
//!
//! Ghost 采纳不产生词汇学习事件；如需表达，使用
//! [`LearningAction::GhostAdoption`]，投影结果为空。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::protocol::mode::InputScheme;
use crate::protocol::stage::{InputHistoryService, SegmentHabitService};

/// 一次用户行为的学习语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearningAction {
    /// 整段候选提交（Top-1 或显式改选由 `displaced_top1` 区分）。
    Commit,
    /// 用户亲手逐段/逐字拼出的整词。
    ComposeWord,
    /// 中间 clause 前缀提交（残部仍在组合中）。
    ClausePrefix,
    /// ROW3 前缀补全被显式接受（键 = 补全词的完整拼音码）。
    ///
    /// 只投影 History：下一次同前缀键入时，个人层据用户自己的使用记录把它提前。
    /// 不写 Habit——段习惯的重排只对**整段精确键**生效，前缀键进不了那条路径。
    PrefixCompletion,
    /// Ghost / 建议采纳：不属于词汇学习。
    GhostAdoption,
}

/// 一次真实用户行为及其学习上下文（ADR-0012 §6.1）。
///
/// 事件只描述“发生了什么”，不要求每个数据层都持久化全部字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningEvent {
    /// 进程内事件序号；用于同一事件重复派发时的投影幂等去重。
    pub event_id: u64,
    pub scheme: InputScheme,
    pub action: LearningAction,
    /// canonical input key；造词路径可为整段 anchor。
    pub input_key: Option<String>,
    pub surface: String,
    /// 提交前候选组中的位置；`None` = 造词 / 无候选上下文。
    pub selected_rank: Option<u16>,
    /// 被用户显式改选挤掉的 Top-1；`None` = 没有改选。
    pub displaced_top1: Option<String>,
    /// 统一学习门（§6.5）。`false` 时所有投影都不写。
    pub learning_allowed: bool,
    pub timestamp_ms: u64,
}

/// 一次事件允许写入的投影。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LearningProjections {
    pub habit: bool,
    pub history: bool,
}

impl LearningEvent {
    /// 纯函数投影策略（ADR-0012 §6.3）：
    ///
    /// - 普通 Top-1 提交：History（RecentUsage 派生更新），不写 Habit；
    /// - 显式改选整段候选：Habit + History；
    /// - 造词：History，不写 Habit；
    /// - clause 前缀：仅显式改选写 prefix Habit，不写 History；
    /// - 码表方案（五笔 86/98）：只写 History。重码「上次所选」由精确同码历史注入完成，
    ///   不把显式改选写进段习惯，也不做同码硬重排；
    /// - Ghost：不写词汇层。
    pub fn projections(&self) -> LearningProjections {
        if !self.learning_allowed || self.input_key.is_none() {
            return LearningProjections::default();
        }
        let explicit_reselection = self.displaced_top1.is_some();
        // 五笔没有音节 clause，重码次序由 history 精确注入承担。
        let table = matches!(self.scheme, InputScheme::Table(_));
        // Commit 显式改选：单字也写段习惯，供单音节建议区「同音 TOP-1」快捷访问
        // （ROW2 单字序仍固定，不靠重排）。prefix-key 仍要求 ≥2 字（中间 clause 噪声门）。
        let habit_eligible = !table
            && match self.action {
                LearningAction::Commit => explicit_reselection,
                LearningAction::ClausePrefix => {
                    explicit_reselection && self.surface.chars().count() >= 2
                }
                _ => false,
            };
        match self.action {
            LearningAction::GhostAdoption => LearningProjections::default(),
            LearningAction::Commit => LearningProjections {
                habit: habit_eligible,
                history: true,
            },
            LearningAction::ComposeWord => LearningProjections {
                habit: false,
                history: true,
            },
            LearningAction::ClausePrefix => LearningProjections {
                habit: habit_eligible,
                history: false,
            },
            LearningAction::PrefixCompletion => LearningProjections {
                habit: false,
                history: true,
            },
        }
    }
}

/// 本次派发实际写入的投影；`duplicate` = 同一 `event_id` 已处理过。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LearningOutcome {
    pub habit: bool,
    pub history: bool,
    pub duplicate: bool,
}

/// 本次派发可用的目标服务；`None` = 该层未绑定或被配置关闭。
pub struct LearningTargets<'a> {
    pub habit: Option<&'a dyn SegmentHabitService>,
    pub history: Option<&'a dyn InputHistoryService>,
}

impl<'a> Default for LearningTargets<'a> {
    fn default() -> Self {
        Self {
            habit: None,
            history: None,
        }
    }
}

/// 投影幂等记忆容量：只需覆盖“同一事件被重复回调/重复派发”的窗口。
const DISPATCH_MEMO_CAPACITY: usize = 256;

/// 统一事件分发器：门禁 + 目标可用性 + 幂等去重。
#[derive(Debug)]
pub struct LearningDispatcher {
    next_event_id: AtomicU64,
    dispatched: Mutex<VecDeque<u64>>,
}

impl Default for LearningDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl LearningDispatcher {
    pub fn new() -> Self {
        Self {
            next_event_id: AtomicU64::new(1),
            dispatched: Mutex::new(VecDeque::with_capacity(DISPATCH_MEMO_CAPACITY)),
        }
    }

    /// 分配新的进程内事件序号（从 1 开始）。
    pub fn next_event_id(&self) -> u64 {
        self.next_event_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 把事件投影到可用的数据层。同一 `event_id` 第二次派发为 no-op。
    pub fn dispatch(&self, event: &LearningEvent, targets: LearningTargets<'_>) -> LearningOutcome {
        if self.mark_dispatched(event.event_id) {
            return LearningOutcome {
                duplicate: true,
                ..LearningOutcome::default()
            };
        }
        let projections = event.projections();
        let mut outcome = LearningOutcome::default();
        let Some(key) = event.input_key.as_deref() else {
            return outcome;
        };
        if projections.history {
            if let Some(history) = targets.history {
                history.record_scoped(event.scheme, key, &event.surface, event.timestamp_ms);
                outcome.history = true;
            }
        }
        if projections.habit {
            if let Some(habit) = targets.habit {
                habit.record_scoped(event.scheme, key, &event.surface, event.timestamp_ms);
                outcome.habit = true;
            }
        }
        outcome
    }

    /// 返回 `true` 表示该事件已经派发过。
    fn mark_dispatched(&self, event_id: u64) -> bool {
        let mut memo = self.dispatched.lock().unwrap();
        if memo.contains(&event_id) {
            return true;
        }
        if memo.len() == DISPATCH_MEMO_CAPACITY {
            memo.pop_front();
        }
        memo.push_back(event_id);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockHabit {
        writes: Mutex<Vec<(InputScheme, String, String)>>,
    }

    impl SegmentHabitService for MockHabit {
        fn record(&self, key: &str, surface: &str, _now_ms: u64) {
            self.record_scoped(InputScheme::FullPinyin, key, surface, _now_ms);
        }

        fn record_scoped(&self, scheme: InputScheme, key: &str, surface: &str, _now_ms: u64) {
            self.writes
                .lock()
                .unwrap()
                .push((scheme, key.to_string(), surface.to_string()));
        }

        fn reorder(
            &self,
            _key: &str,
            _candidates: &mut Vec<crate::foundation::candidate::Candidate>,
        ) {
        }
    }

    #[derive(Default)]
    struct MockHistory {
        writes: Mutex<Vec<(InputScheme, String, String)>>,
    }

    impl InputHistoryService for MockHistory {
        fn record(&self, key: &str, surface: &str, _now_ms: u64) {
            self.record_scoped(InputScheme::FullPinyin, key, surface, _now_ms);
        }

        fn record_scoped(&self, scheme: InputScheme, key: &str, surface: &str, _now_ms: u64) {
            self.writes
                .lock()
                .unwrap()
                .push((scheme, key.to_string(), surface.to_string()));
        }

        fn inject(
            &self,
            _query: &str,
            _candidates: &mut Vec<crate::foundation::candidate::Candidate>,
        ) {
        }
    }

    fn event(id: u64, action: LearningAction, surface: &str) -> LearningEvent {
        LearningEvent {
            event_id: id,
            scheme: InputScheme::FullPinyin,
            action,
            input_key: Some("nihao".into()),
            surface: surface.into(),
            selected_rank: Some(0),
            displaced_top1: None,
            learning_allowed: true,
            timestamp_ms: 1_000,
        }
    }

    #[test]
    fn top1_commit_projects_history_only() {
        let ev = event(1, LearningAction::Commit, "你好");
        assert_eq!(
            ev.projections(),
            LearningProjections {
                habit: false,
                history: true
            }
        );
    }

    #[test]
    fn table_reselection_projects_history_only() {
        for scheme in [
            InputScheme::Table(crate::protocol::mode::TableId::Wubi86),
            InputScheme::Table(crate::protocol::mode::TableId::Wubi98),
        ] {
            let mut commit = event(1, LearningAction::Commit, "戒");
            commit.scheme = scheme;
            commit.input_key = Some("aa".into());
            commit.selected_rank = Some(1);
            commit.displaced_top1 = Some("式".into());
            assert_eq!(
                commit.projections(),
                LearningProjections {
                    habit: false,
                    history: true
                }
            );

            let mut clause = event(2, LearningAction::ClausePrefix, "江苏省");
            clause.scheme = scheme;
            clause.displaced_top1 = Some("江苏生".into());
            assert_eq!(clause.projections(), LearningProjections::default());
        }
    }

    #[test]
    fn table_reselection_dispatch_writes_history_under_table_scheme() {
        let habit = MockHabit::default();
        let history = MockHistory::default();
        let dispatcher = LearningDispatcher::new();
        let mut ev = event(dispatcher.next_event_id(), LearningAction::Commit, "戒");
        ev.scheme = InputScheme::Table(crate::protocol::mode::TableId::Wubi86);
        ev.input_key = Some("aa".into());
        ev.displaced_top1 = Some("式".into());
        let outcome = dispatcher.dispatch(
            &ev,
            LearningTargets {
                habit: Some(&habit),
                history: Some(&history),
            },
        );
        assert_eq!(
            outcome,
            LearningOutcome {
                habit: false,
                history: true,
                duplicate: false
            }
        );
        assert!(habit.writes.lock().unwrap().is_empty());
        assert_eq!(
            history.writes.lock().unwrap().as_slice(),
            &[(
                InputScheme::Table(crate::protocol::mode::TableId::Wubi86),
                "aa".into(),
                "戒".into()
            )]
        );
    }

    #[test]
    fn explicit_reselection_projects_habit_and_history() {
        let mut ev = event(1, LearningAction::Commit, "泥壕");
        ev.selected_rank = Some(1);
        ev.displaced_top1 = Some("你好".into());
        assert_eq!(
            ev.projections(),
            LearningProjections {
                habit: true,
                history: true
            }
        );
    }

    #[test]
    fn single_char_reselection_writes_habit_for_suggestion() {
        let mut ev = event(1, LearningAction::Commit, "你");
        ev.selected_rank = Some(1);
        ev.displaced_top1 = Some("泥".into());
        assert!(
            ev.projections().habit,
            "单字显式改选写入段习惯，供建议区同音 TOP-1"
        );
        assert!(ev.projections().history);
    }

    #[test]
    fn clause_prefix_single_char_still_skips_habit() {
        let mut ev = event(1, LearningAction::ClausePrefix, "你");
        ev.selected_rank = Some(1);
        ev.displaced_top1 = Some("泥".into());
        assert!(!ev.projections().habit);
    }

    #[test]
    fn compose_word_projects_history_only() {
        let ev = event(1, LearningAction::ComposeWord, "醒来");
        assert_eq!(
            ev.projections(),
            LearningProjections {
                habit: false,
                history: true
            }
        );
    }

    #[test]
    fn clause_prefix_projects_habit_only() {
        let mut ev = event(1, LearningAction::ClausePrefix, "江苏省");
        ev.displaced_top1 = Some("江苏生".into());
        assert_eq!(
            ev.projections(),
            LearningProjections {
                habit: true,
                history: false
            }
        );
    }

    #[test]
    fn prefix_completion_projects_history_only() {
        let ev = event(1, LearningAction::PrefixCompletion, "中国人民");
        assert_eq!(
            ev.projections(),
            LearningProjections {
                habit: false,
                history: true
            }
        );
        // 前缀补全的 key 是补全词的完整拼音码，不是键入前缀。
        assert_eq!(ev.input_key.as_deref(), Some("nihao"));
    }

    #[test]
    fn ghost_adoption_and_disallowed_events_project_nothing() {
        let ghost = event(1, LearningAction::GhostAdoption, "你好");
        assert_eq!(ghost.projections(), LearningProjections::default());
        let mut denied = event(2, LearningAction::Commit, "泥壕");
        denied.displaced_top1 = Some("你好".into());
        denied.learning_allowed = false;
        assert_eq!(denied.projections(), LearningProjections::default());
    }

    #[test]
    fn dispatch_writes_expected_targets_and_preserves_scheme() {
        let habit = MockHabit::default();
        let history = MockHistory::default();
        let dispatcher = LearningDispatcher::new();
        let mut ev = event(dispatcher.next_event_id(), LearningAction::Commit, "泥壕");
        ev.scheme = InputScheme::Abbreviation;
        ev.displaced_top1 = Some("你好".into());
        let outcome = dispatcher.dispatch(
            &ev,
            LearningTargets {
                habit: Some(&habit),
                history: Some(&history),
            },
        );
        assert_eq!(
            outcome,
            LearningOutcome {
                habit: true,
                history: true,
                duplicate: false
            }
        );
        assert_eq!(
            habit.writes.lock().unwrap().as_slice(),
            &[(InputScheme::Abbreviation, "nihao".into(), "泥壕".into())]
        );
        assert_eq!(
            history.writes.lock().unwrap().as_slice(),
            &[(InputScheme::Abbreviation, "nihao".into(), "泥壕".into())]
        );
    }

    #[test]
    fn dispatch_is_idempotent_per_event_id() {
        let habit = MockHabit::default();
        let history = MockHistory::default();
        let dispatcher = LearningDispatcher::new();
        let ev = event(dispatcher.next_event_id(), LearningAction::Commit, "你好");
        let targets = || LearningTargets {
            habit: Some(&habit),
            history: Some(&history),
        };
        assert!(!dispatcher.dispatch(&ev, targets()).duplicate);
        let second = dispatcher.dispatch(&ev, targets());
        assert!(second.duplicate);
        assert_eq!(history.writes.lock().unwrap().len(), 1);
        assert!(habit.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn dispatch_skips_unbound_targets_but_still_dedupes() {
        let history = MockHistory::default();
        let dispatcher = LearningDispatcher::new();
        let mut ev = event(dispatcher.next_event_id(), LearningAction::Commit, "泥壕");
        ev.displaced_top1 = Some("你好".into());
        let outcome = dispatcher.dispatch(&ev, LearningTargets::default());
        assert!(!outcome.habit && !outcome.history);
        let mut ev2 = ev.clone();
        ev2.event_id = dispatcher.next_event_id();
        let outcome = dispatcher.dispatch(
            &ev2,
            LearningTargets {
                habit: None,
                history: Some(&history),
            },
        );
        assert!(!outcome.habit);
        assert!(outcome.history);
        assert_eq!(history.writes.lock().unwrap().len(), 1);
    }
}
