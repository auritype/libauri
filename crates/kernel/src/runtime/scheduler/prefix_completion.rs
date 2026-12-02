//! ROW3 pinyin-prefix completion side-car (synchronous on the key path).
//!
//! 与 [`super::habit_personalization`] 同构：必须在本键同步 I 帧**渲染之前**
//! 完成查库并写入建议银行。若改走 FrameReady 增强帧，承载建议的帧 `frame_id`
//! 恒小于随后渲染的 presented 回执帧，宿主 `frame_is_applicable` 的单调门会
//! 把它当过期帧稳定丢弃（实测 `zhongguo` 的补全永远到不了面板）。

use crate::foundation::candidate::CandidateProvenance;
use crate::protocol::stage::{PersonalSuggestion, PrefixCompletion};
use crate::runtime::admission::SuggestionChannel;
use crate::runtime::latin_word::is_complete_pinyin;
use crate::state::CompositionState;

use super::Scheduler;

/// 上一次真正查库的前缀与结果（同前缀 + 同上文才复用；但仍重新落银行）。
pub(crate) struct IssuedPrefix {
    pub prefix: String,
    /// 参与排序的上文（远 → 近）。上文变了必须重查：静态层有搭配加权，
    /// 同一个键入前缀在上文不同时排序结果本就不同。
    pub context: Vec<String>,
    /// 已按权威排序的补全项（`text` + 完整码 + 来源）。
    pub items: Vec<PrefixCompletion>,
}

/// 个人层取回条数（输入历史 + 用户词库各自的前缀候选）。
const PREFIX_PERSONAL_LIMIT: usize = 8;

impl Scheduler {
    /// 键处理末尾同步执行：门禁 → 查库 → 写 `PrefixCompletion` 槽。
    ///
    /// 必须在 C-ABI 渲染本键同步帧之前调用（全部调用点都在 `render_current`
    /// 之前），这样 `publish_suggestion_bank` 写入的 suggestions 会随同一个 I
    /// 帧下发，不再依赖异步 FrameReady。
    pub fn sync_post_frame_prefix_completion(
        &self,
        current: &CompositionState,
        page_texts: &[String],
    ) {
        let epoch = current.epoch;
        let Some(prefix) = self.prefix_completion_typed(current) else {
            self.clear_prefix_channel(epoch);
            return;
        };
        let exclude = self.collect_prefix_exclude(page_texts.iter().map(String::as_str));
        self.apply_prefix_completion(current, epoch, &prefix, &exclude);
    }

    /// 热路径入口：直接借用候选切片，仅在通过前缀补全门禁后才物化排除集，
    /// 避免每次按键都先全量克隆 `Candidate` / `String`。
    pub(super) fn sync_post_frame_prefix_completion_candidates(
        &self,
        current: &CompositionState,
        candidates: &[crate::foundation::candidate::Candidate],
    ) {
        let epoch = current.epoch;
        let Some(prefix) = self.prefix_completion_typed(current) else {
            self.clear_prefix_channel(epoch);
            return;
        };
        let exclude = self.collect_prefix_exclude(candidates.iter().map(|c| c.text.as_str()));
        self.apply_prefix_completion(current, epoch, &prefix, &exclude);
    }

    fn apply_prefix_completion(
        &self,
        current: &CompositionState,
        epoch: u64,
        prefix: &str,
        exclude: &[String],
    ) {
        let context = self.prefix_context_words(current);
        let items = self.prefix_items_for(prefix, exclude, &context);
        // 同前缀复用缓存时，可见页可能已翻页/变化：按**当前**排除集再过滤一次。
        let items: Vec<PrefixCompletion> = items
            .into_iter()
            .filter(|c| !exclude.iter().any(|e| e == &c.text))
            .collect();
        self.apply_prefix_items(&items, epoch);
    }

    fn collect_prefix_exclude<'a>(&self, texts: impl Iterator<Item = &'a str>) -> Vec<String> {
        let mut exclude: Vec<String> = texts.map(str::to_owned).collect();
        {
            let bank = self.ghost_state.lock().unwrap();
            for (_, g) in bank.iter_filled() {
                if !exclude.iter().any(|t| t == &g.text) {
                    exclude.push(g.text.clone());
                }
            }
        }
        exclude
    }

    /// 门禁；不满足返回 `None`（调用方清空通道）。
    ///
    /// 返回的键入串**保留撇号**（用户显式音节边界），由 `DecodeEngine` 在查词库码时
    /// 归一；两侧用同一份撇号边界切音节，才不会出现「先删再贪心重切」的错位。
    fn prefix_completion_typed(&self, current: &CompositionState) -> Option<String> {
        if !self.config.read().unwrap().prefix_completion_enabled {
            return None;
        }
        if self.reconciliation_barrier()
            || current.password_mode
            || !current.is_native()
            || self.effective_policy().latin_overlay_active()
            || !current.accumulated_chars.is_empty()
            || current.is_per_char_selecting()
            || !current
                .active_candidates()
                .iter()
                .any(|c| !c.text.is_empty() && !c.text.chars().any(|ch| ch.is_ascii_alphabetic()))
        {
            return None;
        }
        let raw = current.preedit_str();
        let frozen = current.frozen_prefix_byte_end().min(raw.len());
        let tail = &raw[frozen..];
        // 只做字符校验；**撇号必须保留**——它是用户显式给出的音节边界。
        // 先删撇号再贪心重切会把 `xi'an` 退化成单音节 `xian`（漏触发），
        // 也会把 `zhonggu` 误配成 `zhong|guo`（错候选）。
        let mut typed = String::with_capacity(tail.len());
        let mut has_letter = false;
        for c in tail.chars() {
            if c == '\'' {
                typed.push(c);
                continue;
            }
            if !c.is_ascii_lowercase() {
                return None;
            }
            has_letter = true;
            typed.push(c);
        }
        if !has_letter || !is_complete_pinyin(&typed) {
            return None;
        }
        if self.split_syllables(&typed).len() < 2 {
            return None;
        }
        Some(typed)
    }

    /// 查询（或复用上次同前缀 + 同上文的结果）Top-2 补全。
    ///
    /// 排序权威在 [`PhoneticOps::query_pinyin_prefix_completions`]：个人层
    /// （输入历史 → 用户词库）在前，静态词库按词频（+ 上文搭配加权）且受下限约束。
    /// 这里只负责把两层线索与上文拼好，**不重排**。
    fn prefix_items_for(
        &self,
        prefix: &str,
        exclude: &[String],
        context: &[String],
    ) -> Vec<PrefixCompletion> {
        {
            let last = self.last_issued_prefix.lock().unwrap();
            if let Some(cached) = last.as_ref() {
                if cached.prefix == prefix && cached.context == context {
                    return cached.items.clone();
                }
            }
        }
        let personal = self.prefix_personal_hints(prefix);
        let items = self.query_pinyin_prefix_completions(prefix, 2, exclude, &personal, context);
        *self.last_issued_prefix.lock().unwrap() = Some(IssuedPrefix {
            prefix: prefix.to_string(),
            context: context.to_vec(),
            items: items.clone(),
        });
        items
    }

    /// 排序用上文（远 → 近）：宿主 `surrounding_before` 的尾词在前，刚局部上屏的
    /// 字在后（与解码 `context` 同序）。
    ///
    /// 只用于静态层搭配加权；没有宿主上文 / 没有 bigram 模型时为空，排序退回纯词频。
    fn prefix_context_words(&self, current: &CompositionState) -> Vec<String> {
        let before = self
            .context_snapshot()
            .map(|s| s.text.surrounding_before)
            .unwrap_or_default();
        let mut context: Vec<String> = Vec::new();
        if !before.is_empty() {
            for w in super::surrounding_prefix_words(&before) {
                if !context.iter().any(|c| c == &w) {
                    context.push(w);
                }
            }
        }
        for acc in &current.accumulated_chars {
            context.retain(|c| c != acc);
            context.push(acc.clone());
        }
        context
    }

    /// 个人层线索：输入历史（近期使用/次数序）+ 用户词库前缀。
    ///
    /// 历史键可能是用户当次键入的原始串：`xi'an` 与 `xian` 是**不同**输入，
    /// 所以两种写法都要查，再交给解码器按各自音节切分复核（解码器拥有 trie）。
    fn prefix_personal_hints(&self, prefix: &str) -> Vec<PersonalSuggestion> {
        let scheme = self.current_input_scheme();
        // 空历史是绝大多数新用户的常态：`len()` 是 O(1)，先挡掉整表扫描。
        if self.input_history.len() == 0 {
            return Vec::new();
        }
        let stripped: String = prefix.chars().filter(|c| *c != '\'').collect();
        let mut queries: Vec<&str> = vec![prefix];
        if stripped != prefix {
            queries.push(&stripped);
        }
        let mut out: Vec<PersonalSuggestion> = Vec::new();
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        for query in queries {
            if query.is_empty() {
                continue;
            }
            for hint in
                self.input_history
                    .suggest_prefix_scoped(scheme, query, PREFIX_PERSONAL_LIMIT)
            {
                if seen.insert((hint.key.clone(), hint.surface.clone())) {
                    out.push(hint);
                }
            }
        }
        out
    }

    fn apply_prefix_items(&self, items: &[PrefixCompletion], epoch: u64) {
        let texts: Vec<String> = items.iter().map(|c| c.text.clone()).collect();
        let changed = {
            let mut bank = self.ghost_state.lock().unwrap();
            bank.replace_channel_inplace(SuggestionChannel::PrefixCompletion, &texts, epoch)
        };
        if !changed {
            return;
        }
        // 角标：ROW3 建议区只有**一个** provenance（C-ABI 冻结尺寸），个人层与
        // 静态层混排时无法逐条标注；此处保持 `Lexical`（历史/用户词同属本地词典范畴）。
        self.present
            .set_enhancement_provenance(CandidateProvenance::Lexical);
        // Publish without holding ghost_state (Mutex is not re-entrant).
        self.publish_suggestion_bank(epoch);
    }

    /// 接受补全后的学习 key：必须是该 surface 的**完整拼音码**。
    ///
    /// 用键入前缀当 key 会让历史里的「键 = 完整读音」不成立，随后 lattice 的
    /// history inject 会把多音节词当成整段候选注入（错词）。缓存未命中则放弃学习。
    pub(super) fn prefix_completion_code_for(&self, text: &str) -> Option<String> {
        let last = self.last_issued_prefix.lock().unwrap();
        last.as_ref()
            .and_then(|cached| cached.items.iter().find(|c| c.text == text))
            .map(|c| c.code.clone())
    }

    fn clear_prefix_channel(&self, epoch: u64) {
        *self.last_issued_prefix.lock().unwrap() = None;
        let changed = {
            let mut bank = self.ghost_state.lock().unwrap();
            bank.replace_channel_inplace(SuggestionChannel::PrefixCompletion, &[], epoch)
        };
        if changed {
            self.publish_suggestion_bank(epoch);
        }
    }
}
