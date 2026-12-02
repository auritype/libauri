//! Scheduler sub-module: Learning Finalization & User Dictionary (Personalization, Habit, History).

use super::*;

impl Scheduler {
    /// 设置用户词典持久化路径（目录）—— **非阻塞**（P2 Gate：不阻塞按键线程）。
    /// 委托 DecodeService（后台加载/交换，原子替换 DeltaLayer + UserDictStore）。
    pub fn set_user_dict_path(&self, dir: &str) -> Result<(), Box<dyn std::error::Error>> {
        let space = self.user_dict_space();
        self.bind_user_dict(dir, space);
        Ok(())
    }

    /// Open the code-space partition under `root`. `space` comes from the config
    /// being applied, not from a scheme that `set_config` has not written yet.
    pub fn bind_user_dict(&self, root: &str, space: crate::protocol::mode::CodeSpace) {
        *self.userdict_root.write().unwrap() = Some(root.to_string());
        *self.userdict_space.write().unwrap() = Some(space);
        self.decode.bind_user_dict(root, space);
    }

    fn user_dict_space(&self) -> crate::protocol::mode::CodeSpace {
        if self.is_table() {
            self.config.read().unwrap().wubi.variant.code_space()
        } else {
            crate::protocol::mode::CodeSpace::Pinyin
        }
    }

    /// 空闲落盘（msync）：将用户词库快照写盘并重建 mmap（双缓冲）
    pub fn flush_user_dict(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.decode
            .flush_user_dict()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e).into())
    }

    /// 向用户词典添加词条（内存索引 + 可选持久化；委托 DecodeService）
    pub fn add_user_word(&self, pinyin: &str, text: &str, weight: u32) {
        if let Some(ops) = self.phonetic() {
            ops.add_user_word(pinyin, text, weight);
        }
    }

    /// **显式**手动添加用户词（API / 测试用）。调度器不再自动调用。
    ///
    /// 用户亲手拼出的词现在进输入历史（P3b），不再自动写用户词典；
    /// 用户词典只由用户显式导入/手动添加。本函数保留给显式入口，门禁仍是
    /// `learning_allowed` + 非空 + 非纯 ASCII + 至少 2 字。
    ///
    /// 权重从 `USER_WORD_LEARN_WEIGHT` 起、同一词重复写入时累加。
    pub fn learn_user_word(&self, pinyin: &str, text: &str) {
        // 显式手动入口：不依赖自动学习开关（P3a/P3b 的 learning_allowed）。
        if pinyin.is_empty() || text.is_empty() {
            return;
        }
        // 纯 ASCII（邮箱/URL/代码/拉丁词）不是词汇，别写进用户词典。
        if !text.chars().any(|c| !c.is_ascii()) {
            return;
        }
        // 单字不入库：单字选择占绝大多数且最强噪声源（「打这/是载/我是」一类）。
        if text.chars().count() < 2 {
            return;
        }
        self.add_user_word(pinyin, text, USER_WORD_LEARN_WEIGHT);
    }

    /// 从用户词典删除词条（按文本，跨拼音；委托 DecodeService）
    pub fn remove_user_word(&self, text: &str) -> bool {
        self.phonetic()
            .is_some_and(|ops| ops.remove_user_word(text))
    }

    /// 加载列式字典文件（委托 DecodeService；可重复调用替换）
    pub fn load_dict(&self, path: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.decode
            .load_dict(path)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e).into())
    }

    /// 注入段习惯服务（C-ABI 按 profile 路径构造后绑定）。
    pub fn bind_segment_habit(
        &mut self,
        habit: Arc<dyn crate::protocol::stage::SegmentHabitService>,
    ) {
        self.segment_habit = habit;
    }

    /// 打开 / 重载段习惯目录（设置页清空后 config reload 会再调）。
    pub fn open_segment_habit(&self, dir: &str) {
        self.segment_habit.open_path(dir);
    }

    /// 清空段习惯（内存 + 落盘）。
    pub fn clear_segment_habit(&self) {
        self.segment_habit.clear();
    }

    /// 注入输入历史服务。
    pub fn bind_input_history(
        &mut self,
        history: Arc<dyn crate::protocol::stage::InputHistoryService>,
    ) {
        self.input_history = history;
    }

    pub fn open_input_history(&self, dir: &str) {
        self.input_history.open_path(dir);
    }

    pub fn clear_input_history(&self) {
        self.input_history.clear();
    }

    /// P6 Dismiss：当前 scheme 下显式拒绝一条历史候选。
    pub fn dismiss_history_entry(&self, key: &str, surface: &str) -> bool {
        self.input_history
            .dismiss_scoped(self.current_input_scheme(), key, surface)
    }

    /// P6 Forget：当前 scheme 下删除一条历史记录。
    pub fn forget_history_entry(&self, key: &str, surface: &str) -> bool {
        self.input_history
            .forget_scoped(self.current_input_scheme(), key, surface)
    }

    /// P6 Dismiss：当前 scheme 下停止一条段习惯参与重排。
    pub fn dismiss_habit_entry(&self, key: &str, surface: &str) -> bool {
        self.segment_habit
            .dismiss_scoped(self.current_input_scheme(), key, surface)
    }

    /// P6 Forget：当前 scheme 下删除一条段习惯。
    pub fn forget_habit_entry(&self, key: &str, surface: &str) -> bool {
        self.segment_habit
            .forget_scoped(self.current_input_scheme(), key, surface)
    }

    /// 消费设置页投放的 Dismiss/Forget 请求；配置重载时调用。
    pub fn drain_personalization_inbox(&self) -> usize {
        self.segment_habit.drain_control_inbox() + self.input_history.drain_control_inbox()
    }

    /// FocusOut / Session 退出前尽力同步落盘 Habit/History（不进入按键路径）。
    pub fn flush_personalization(&self) {
        self.segment_habit.flush();
        self.input_history.flush();
    }

    /// P2：把事件投影到当前可用的 Habit/History（配置关闭时传 `None`）。
    ///
    /// 统一门禁 `learning_allowed` 在 [`LearningEvent`] 上，由 dispatcher 执行；
    /// 本函数只负责“该层此刻是否启用”。
    pub(super) fn dispatch_learning_event(&self, event: LearningEvent) {
        let targets = {
            let cfg = self.config.read().unwrap();
            LearningTargets {
                habit: cfg.segment_habit_enabled.then_some(&*self.segment_habit),
                history: cfg.input_history_enabled.then_some(&*self.input_history),
            }
        };
        self.learning.dispatch(&event, targets);
    }

    pub(super) fn new_learning_event(
        &self,
        action: LearningAction,
        key: &str,
        surface: &str,
        selected_rank: Option<u16>,
        displaced_top1: Option<String>,
    ) -> LearningEvent {
        LearningEvent {
            event_id: self.learning.next_event_id(),
            scheme: self.current_input_scheme(),
            action,
            input_key: (!key.is_empty()).then(|| key.to_string()),
            surface: surface.to_string(),
            selected_rank,
            displaced_top1,
            learning_allowed: self.effective_policy().learning_allowed,
            timestamp_ms: now_ms(),
        }
    }

    /// 整段组合提交：一个事件同时投影 History + Habit（仅显式改选时）。
    ///
    /// 与段习惯共用「完整提交 + 候选确实覆盖整段输入 + 提交文本在候选中」的门；
    /// 历史允许槽 0 原样上屏（行为日志），但不学无候选的 raw 提交、半截 clause
    /// 或非候选文本。普通 Top-1 不写 Habit（§6.4），由 dispatcher 的投影规则保证。
    pub(super) fn record_commit_learning(
        &self,
        committed: &str,
        pre_commit: &CompositionState,
        full_commit: bool,
    ) {
        self.record_commit_learning_with_explicit(committed, pre_commit, full_commit, None);
    }

    /// `explicit` is the operation-level intent from the selection path.
    /// It is independent from canonical candidate index: display grouping or
    /// contextual rerank can put the selected candidate at index 0 while the
    /// user explicitly pressed a non-zero display slot.
    pub(super) fn record_commit_learning_with_explicit(
        &self,
        committed: &str,
        pre_commit: &CompositionState,
        full_commit: bool,
        explicit: Option<bool>,
    ) {
        if !full_commit {
            return;
        }
        // P10: a wildcard pattern is not a real code; never write it into
        // learning/habit. Covers space, 1–5, candidate click and auto paths.
        if self.table_wildcard_active(pre_commit) {
            return;
        }
        // assembled 非空是造词路径，交给 record_composed_learning；
        // 这里只处理“选现成候选/整句”的学习。
        if !pre_commit.assembled_draft().is_empty() {
            return;
        }
        let Some((key, selected_rank)) = learning_candidate(pre_commit, committed) else {
            return;
        };
        self.replay.observe_commit(&key, committed);
        let explicit = explicit.unwrap_or(selected_rank > 0);
        let displaced_top1 = if explicit {
            Some(
                pre_commit
                    .candidates()
                    .first()
                    .map(|c| c.text.clone())
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let event = self.new_learning_event(
            LearningAction::Commit,
            &key,
            committed,
            Some(
                selected_rank
                    .max(usize::from(explicit))
                    .min(u16::MAX as usize) as u16,
            ),
            displaced_top1,
        );
        self.dispatch_learning_event(event);
    }

    /// 分段前缀习惯：把 clause 实际消耗的当前段拼音当作独立 key，
    /// surface 是该段选中的候选；残留拼音不进入 key。
    ///
    /// 只有中间 clause（还有残部）写；最终整词归输入历史。比较对象是
    /// **同一 consumed span 的候选组 Top-1**，不是整句 Top-1；同段 Top-1
    /// 原样选中不写，避免默认分段自我强化。
    pub(super) fn record_clause_prefix_learning(
        &self,
        pre_commit: &CompositionState,
        surface: &str,
        consumed_end: usize,
    ) {
        let raw = pre_commit.preedit_str();
        if consumed_end == 0 || consumed_end >= raw.len() {
            return;
        }
        let Some(key) = raw.get(..consumed_end) else {
            return;
        };
        if key.is_empty()
            || key.len() > MAX_LEARNING_KEY_BYTES
            || surface.is_empty()
            || surface.len() > MAX_LEARNING_SURFACE_BYTES
            || surface.chars().count() < 2
            || !surface_is_learning_surface(surface)
        {
            return;
        }
        let span = consumed_end.saturating_sub(pre_commit.frozen_prefix_byte_end());
        let same_span: Vec<&CandidateEntry> = pre_commit
            .candidates()
            .iter()
            .filter(|c| c.consumed_end == span)
            .collect();
        let Some(rank) = same_span.iter().position(|c| c.text == surface) else {
            return;
        };
        let Some(top) = same_span.first() else {
            return;
        };
        if top.text == surface {
            return;
        }
        let displaced_top1 = Some(top.text.clone());
        let event = self.new_learning_event(
            LearningAction::ClausePrefix,
            key,
            surface,
            Some(rank.min(u16::MAX as usize) as u16),
            displaced_top1,
        );
        self.dispatch_learning_event(event);
    }

    /// clause 的 `text` 可能包含 accumulated_chars（逐字链），
    /// 前缀习惯只记本次选中段 surface，不带前面的字。
    pub(super) fn clause_selected_surface<'a>(
        pre_commit: &CompositionState,
        text: &'a str,
    ) -> &'a str {
        let acc: String = pre_commit.accumulated_chars.concat();
        if acc.is_empty() {
            text
        } else {
            text.strip_prefix(&acc).unwrap_or(text)
        }
    }

    /// 用户**亲手拼出来**的整词（assembled_draft 非空）进输入历史，不写用户词典。
    /// 这条路径没有“整段候选”可要求：词本身就是用户逐段/逐字拼出来的；
    /// 投影只到 History（RecentUsage 派生更新），不写 Habit。
    pub(super) fn record_composed_learning(&self, key: &str, text: &str) {
        if self.table_wildcard_in_str(key) {
            return;
        }
        if key.is_empty()
            || text.is_empty()
            || key.len() > MAX_LEARNING_KEY_BYTES
            || text.len() > MAX_LEARNING_SURFACE_BYTES
            || text.chars().count() < 2
            || !surface_is_learning_surface(text)
        {
            return;
        }
        let event = self.new_learning_event(LearningAction::ComposeWord, key, text, None, None);
        self.dispatch_learning_event(event);
    }

    /// ROW3 前缀补全被显式接受：写输入历史（**不写**用户词典、不写段习惯）。
    ///
    /// `code` 必须是被接受词的完整拼音码（不是键入前缀）：历史里的键与 surface
    /// 才能保持「同音」契约，否则 lattice 的 history inject 会把它当整段候选。
    pub(super) fn record_prefix_completion_learning(&self, code: &str, surface: &str) {
        if code.is_empty()
            || surface.is_empty()
            || code.len() > MAX_LEARNING_KEY_BYTES
            || surface.len() > MAX_LEARNING_SURFACE_BYTES
            || surface.chars().count() < 2
            || !surface_is_learning_surface(surface)
        {
            return;
        }
        let event =
            self.new_learning_event(LearningAction::PrefixCompletion, code, surface, None, None);
        self.dispatch_learning_event(event);
    }
}
