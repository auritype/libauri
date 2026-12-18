use crate::foundation::decode_policy::{self, CompositionEditingCaps, CursorMoveDisposition};
use crate::protocol::composition_edit::{
    apply_commit_clause, move_caret, reanchor_caret_after_edit,
};
use crate::protocol::event::{
    CaretCoordinateSpace, CaretPosition, CommitRange, InputEvent as SemanticInputEvent,
    KeyEvent as ProtocolKey, MoveDirection,
};
use crate::protocol::segment::{SegmentModel, Span, SpanMode, SpanSource};
use crate::protocol::table::CompositionRules;
use crate::state::composition::{CandidateStateInit, PreeditLayout};
use crate::state::{Command, CompositionState, InputMode, ReduceOutput};
use tracing::warn;

/// ROW2 candidate keys: digits 1–5 (and keypad) → indices 0–4.
/// Digits 6–9/0 are ROW3 suggestion keys — see [`keyval_to_suggestion_index`].
pub fn keyval_to_candidate_index(keyval: u32) -> Option<usize> {
    match keyval {
        0x0031..=0x0035 => Some((keyval - 0x0031) as usize),
        0xFFB1..=0xFFB5 => Some((keyval - 0xFFB1) as usize),
        _ => None,
    }
}

/// ROW3 suggestion keys: 6,7,8,9,0 (and keypad) → slots 0–4.
pub fn keyval_to_suggestion_index(keyval: u32) -> Option<usize> {
    match keyval {
        0x0036 => Some(0), // 6
        0x0037 => Some(1), // 7
        0x0038 => Some(2), // 8
        0x0039 => Some(3), // 9
        0x0030 => Some(4), // 0
        0xFFB6 => Some(0), // KP_6
        0xFFB7 => Some(1), // KP_7
        0xFFB8 => Some(2), // KP_8
        0xFFB9 => Some(3), // KP_9
        0xFFB0 => Some(4), // KP_0
        _ => None,
    }
}

/// US QWERTY 数字/标点行上档。字母不映射；词级拉丁组合的大小写见 [`latin_composition_char`]。
pub fn us_qwerty_shift_char(ch: char) -> Option<char> {
    Some(match ch {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        '`' => '~',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        _ => return None,
    })
}

/// Shift 单击切模式会吞噬 Shift 按下，这些符号必须由 Runtime 提交，不能透传。
pub fn is_typed_symbol(ch: char) -> bool {
    matches!(
        ch,
        '!' | '@'
            | '#'
            | '$'
            | '%'
            | '^'
            | '&'
            | '*'
            | '('
            | ')'
            | '_'
            | '+'
            | '{'
            | '}'
            | '|'
            | ':'
            | '"'
            | '~'
            | '<'
            | '>'
            | '?'
    )
}

/// Pinyin-compatible key reduction (the default rules; tests/legacy callers).
#[cfg(test)]
pub(crate) fn reduce_key(state: &CompositionState, event: ProtocolKey) -> ReduceOutput {
    reduce_key_with_rules(state, event, CompositionRules::Phonetic)
}

/// Key reduction with explicit composition rules.
pub(crate) fn reduce_key_with_rules(
    state: &CompositionState,
    mut event: ProtocolKey,
    rules: CompositionRules,
) -> ReduceOutput {
    let new_epoch = state.epoch + 1;
    let state = state.clone();
    // Delete / KP_Delete：统一成 '\u{007f}'，避免 key_char 为 '\0' 时漏进透传。
    if matches!(event.keyval, 0xFFFF | 0xFF9F) && event.key_char == '\0' {
        event.key_char = '\u{007f}';
    }
    // 小键盘运算符：key_char 未译出时按 keyval 补齐，组合中走先提交再输出符号。
    if event.key_char == '\0' {
        if let Some(ch) = crate::runtime::keyval::keypad_symbol_char(event.keyval) {
            event.key_char = ch;
        }
    }
    if event.modifiers.shift && !event.is_key_release {
        if let Some(ch) = us_qwerty_shift_char(event.key_char) {
            event.key_char = ch;
        }
    }

    if !event.is_key_release
        && !event.modifiers.ctrl
        && !event.modifiers.alt
        && !event.modifiers.super_key
    {
        if let CompositionRules::Table(profile) = rules {
            if event.key_char.eq_ignore_ascii_case(&'z') {
                let insert = match profile.z_behavior {
                    crate::protocol::config::ZBehavior::Wildcard => true,
                    crate::protocol::config::ZBehavior::Commercial => !state.preedit.is_empty(),
                    _ => false,
                };
                if insert
                    && profile
                        .wildcard
                        .is_some_and(|w| w.eq_ignore_ascii_case(&'z'))
                    && state.preedit.len() < profile.max_len
                {
                    let mut out = reduce_insert_text(&state, "z");
                    out.state.preedit_layout = PreeditLayout::Raw;
                    return out;
                }
                return ReduceOutput::state_only(state);
            }
            if event.key_char.is_ascii_alphabetic() {
                let Some(ch) = profile.normalize_code_char(event.key_char) else {
                    // Disabled key: consume without changing the code buffer.
                    return ReduceOutput::state_only(state);
                };
                if state.preedit.len() >= profile.max_len {
                    // P6 replaces this with top-commit-on-overflow.
                    return ReduceOutput::state_only(state);
                }
                let mut out = reduce_insert_text(&state, &ch.to_string());
                out.state.preedit_layout = PreeditLayout::Raw;
                return out;
            }
            if matches!(event.key_char, ';' | '\'') {
                // P6: second/third selection. Until then, do not leak table
                // punctuation into the pinyin implicit-commit path.
                return ReduceOutput::state_only(state);
            }
        }
    }

    if event.modifiers.ctrl || event.modifiers.alt || event.modifiers.super_key {
        // A9：组合态 Ctrl+C → 取消当前组合（Clear 语义；空闲态透传 = 系统复制）。
        // Scheduler owns auto-repeat suppress after cancel; this is Fact fallback.
        if event.modifiers.ctrl
            && !event.is_key_release
            && event.key_char.eq_ignore_ascii_case(&'c')
            && !state.preedit.is_empty()
        {
            return reduce_cancel(&state);
        }
        return ReduceOutput::pass_through(&state);
    }

    const CAPS_LOCK: u32 = 0xFFE5;
    if event.keyval == CAPS_LOCK && !event.is_key_release {
        // Amendment 0006: Caps never writes InputMode and never commits preedit.
        // Scheduler owns Repeat / PassedThrough; this is the Fact fallback.
        if state.is_native() && !state.preedit.is_empty() {
            return reduce_cancel(&state);
        }
        return ReduceOutput::pass_through(&state);
    }

    // 非 Shift 释放不改组合态。IBus 会对已吞噬的按键再送 KeyRelease；
    // 若再走小写追加，预编辑会变成 "aa"。
    if event.is_key_release {
        return ReduceOutput::state_only(state);
    }

    if state.is_direct() {
        return reduce_key_direct(&state, event, new_epoch);
    }

    // 逐字选择：数字键选字（phase from remaining/accumulated facts）
    if state.is_per_char_selecting() {
        return reduce_per_char(&state, event, new_epoch);
    }

    match event.key_char {
        ' ' => reduce_commit(&state),
        // Enter：上屏原始 preedit（不做候选/逐字转换），对齐产品说明书与 FR-6。
        '\n' | '\r' => reduce_enter_verbatim(&state),
        // REQ-2 FR-3：Backspace 删 caret 前一字符；Delete 删 caret 后一字符。
        // 不得再 `pop_back`（那会无视行内光标，总从串尾删）。
        '\u{0008}' => reduce_physical_backspace(&state, event, new_epoch),
        '\u{007f}' => reduce_physical_delete_forward(&state, event),
        '\u{001b}' => reduce_cancel(&state),
        '\'' if !state.preedit.is_empty() => {
            let mut new_state = state;
            new_state.preedit.push_back('\'');
            new_state.caret = caret_at_end(&new_state);
            new_state.mode = InputMode::Native;
            new_state.epoch = new_epoch;
            ReduceOutput::state_only(new_state)
        }
        ch if is_typed_symbol(ch) => reduce_typed_symbol(&state, ch, new_epoch),
        ch if ch.is_ascii_digit() => {
            // 词级拉丁：只有原文一条（或还没有候选）时，数字是词的一部分（H264）。
            // 已经有汉字分叉时，数字仍选择候选。
            if state.is_latin_word() && state.candidates().len() <= 1 {
                reduce_insert_text(&state, &ch.to_string())
            } else {
                reduce_digit_select(&state, event, new_epoch)
            }
        }
        // REQ-2 FR-2：字母键在 **caret 处插入**。
        // 输入保真：Shift 按下就保留大写；拼音解码走小写视图，不在这里改写。
        ch if ch.is_ascii_alphabetic() => {
            let glyph = latin_composition_char(&state, ch, event.modifiers.shift);
            reduce_insert_text(&state, &glyph.to_string())
        }
        // A11：标点 = 隐式提交边界。组合区已经是汉字时上屏看到的整句，
        // 否则按当前段提交；标点作为独立 Commit 有序跟随。
        // 不能 ForwardKey：与 Commit 并存会被当成透传并按 INV-03 回滚组合态。
        // 空闲态标点仍透传。
        ch if is_implicit_commit_symbol(ch) => reduce_implicit_commit(&state, event),
        // `\` `/` `[` `]` 等：组合中与句号逗号同序。中文标点映射在提交物化时做。
        ch if is_composition_boundary_symbol(ch) => reduce_implicit_commit(&state, event),
        _ => ReduceOutput::pass_through(&state),
    }
}

/// 写入预编辑的那一个字母。
///
/// 大小写只看 Shift。键符可能已被 XKB 转成大写，而灯的上下文仍是灭的；
/// 那种大写不能当成用户按了 Shift。拼音解码用小写视图，组合区和回车原文保留 Shift。
pub(crate) fn latin_composition_char(_state: &CompositionState, ch: char, shift: bool) -> char {
    if shift {
        ch.to_ascii_uppercase()
    } else {
        ch.to_ascii_lowercase()
    }
}

/// push_back 尾插必须把 caret 移到尾：caret 落在尾后时，下一键经
/// `reduce_insert_text` 的 caret-splice 会把新字符插进串中间（mianb→miabn）。
#[inline]
fn caret_at_end(state: &CompositionState) -> CaretPosition {
    CaretPosition::new(state.caret.coordinate_space, state.preedit.len())
}

/// 物理 Delete / KP_Delete：REQ-2 FR-3 删 caret **后**一字符。
fn reduce_physical_delete_forward(state: &CompositionState, event: ProtocolKey) -> ReduceOutput {
    if state.preedit.is_empty() {
        return ReduceOutput::pass_through_key(state, event);
    }
    reduce_delete_forward(state)
}

/// 物理 Backspace：REQ-2 FR-3 按 caret 删除；冻结前缀边界处解冻。
fn reduce_physical_backspace(
    state: &CompositionState,
    event: ProtocolKey,
    new_epoch: u64,
) -> ReduceOutput {
    if state.preedit.is_empty() {
        return ReduceOutput::pass_through_key(state, event);
    }
    if !state.accumulated_chars.is_empty() {
        let frozen_end = state
            .segment_model
            .constraints
            .iter()
            .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        let caret = state.caret.offset.min(state.preedit.len());
        // caret 已顶到冻结区右缘（或残部已空）→ 解冻最近 FrozenSpan，而不是吞掉冻结字。
        if caret <= frozen_end {
            let last_frozen = state
                .segment_model
                .constraints
                .iter()
                .rev()
                .find(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
                .cloned();
            if let Some(frozen) = last_frozen {
                let mut new_state = state.clone();
                new_state.accumulated_chars.pop();
                new_state.segment_model = new_state.segment_model.unfreeze(frozen.span);
                new_state.candidate.set_candidates(std::sync::Arc::new([]));
                new_state.epoch = new_epoch;
                new_state.mode = InputMode::Native;
                new_state.caret = CaretPosition::new(
                    state.caret.coordinate_space,
                    frozen.span.end.min(new_state.preedit.len()),
                );
                return ReduceOutput::state_only(new_state);
            }
        }
    }
    reduce_delete_backward(state)
}

/// 标点隐式提交边界（§7.4 / Normative v1.0 §31A）：
/// 组合中按标点 → Resolve selection (Slot 0) → CommitAuthorization →
/// Host 有序输出（clause/final 然后 punct）；CommitClause 时保留 residual。
fn reduce_implicit_commit(state: &CompositionState, event: ProtocolKey) -> ReduceOutput {
    if state.preedit.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    reduce_composing_trailing_punct(state, event.key_char, state.epoch + 1, false)
}

/// Shift+数字/标点：IME 已吞噬 Shift 按下，必须自行提交上档字符。
fn reduce_typed_symbol(state: &CompositionState, ch: char, new_epoch: u64) -> ReduceOutput {
    if state.preedit.is_empty() {
        let mut context: Vec<String> = state.context.to_vec();
        context.push(ch.to_string());
        if context.len() > CompositionState::MAX_CONTEXT_LEN {
            context.remove(0);
        }
        return ReduceOutput::with_command(
            CompositionState {
                epoch: new_epoch,
                context: std::sync::Arc::from(context),
                shift_pressed_alone: false,
                ..state.clone()
            },
            Command::Commit(ch.to_string()),
        );
    }
    reduce_composing_trailing_punct(state, ch, new_epoch, false)
}

/// Shared composing+punct path: Host order text then punct; Clause keeps residual (I22).
fn reduce_composing_trailing_punct(
    state: &CompositionState,
    punct: char,
    new_epoch: u64,
    with_ai_continuation: bool,
) -> ReduceOutput {
    use crate::foundation::decode_policy::{space_action, SpaceAction};
    use crate::foundation::syllables::build_syllable_trie;

    let raw = state.preedit_str();
    let frozen_end = state.frozen_prefix_byte_end();
    let decode_raw: String = if frozen_end > 0 && frozen_end < raw.len() {
        raw[frozen_end..].to_string()
    } else {
        raw.clone()
    };
    let focus = state
        .focused_candidate_index()
        .unwrap_or(state.current_page() * state.page_size());
    let slot = state.active_candidates().get(focus);
    let slot_text = slot
        .map(|c| c.text.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or(raw.as_str());
    let slot_end = slot.map(|c| c.consumed_end).unwrap_or(0);
    let word_count = slot.map(|c| c.word_count).unwrap_or(0);
    let multi = slot.map(|c| c.has_multi_char_word).unwrap_or(false);
    let singles = slot.map(|c| c.singles_confident).unwrap_or(false);
    let has_abbrev = slot
        .map(|c| c.source_id == 2 || c.source_id == 3) // Jianpin/Correction ids if used
        .unwrap_or(false);

    let trie = build_syllable_trie();
    let act = space_action(
        &trie,
        &decode_raw,
        slot_text,
        slot_end,
        word_count,
        multi,
        singles,
        has_abbrev,
    );

    let mut context: Vec<String> = state.context.to_vec();
    let mut committed_clauses = state.committed_clauses.clone();
    let mut learning_raw_anchor = state.learning_raw_anchor.clone();
    if learning_raw_anchor.is_empty() {
        learning_raw_anchor = raw.clone();
    }

    // 组合区是拼音。有整句转换时，标点上屏这一句，不把拼音交出去。
    let shown_han = state.han_commit_text();
    let (cmds, new_preedit, push_clause) = if let Some(shown) = shown_han {
        context.push(format!("{shown}{punct}"));
        let cmds = vec![Command::Commit(shown), Command::Commit(punct.to_string())];
        (cmds, String::new(), None)
    } else {
        match act {
            SpaceAction::CommitClause { consumed_end } => {
                let clause = if state.accumulated_chars.is_empty() {
                    slot_text.to_string()
                } else {
                    format!("{}{}", state.accumulated_chars.join(""), slot_text)
                };
                let absolute = frozen_end.saturating_add(consumed_end);
                let residual = if absolute < raw.len() {
                    raw[absolute..].to_string()
                } else {
                    String::new()
                };
                context.push(clause.clone());
                context.push(punct.to_string());
                let cmds = vec![
                    Command::Commit(clause.clone()),
                    Command::Commit(punct.to_string()),
                ];
                (cmds, residual, Some(clause))
            }
            SpaceAction::EnterPerCharFreeze => {
                // Punctuation finalizes current slot text then punct (spec PerChar+punct → FC).
                let text = if state.accumulated_chars.is_empty() {
                    slot_text.to_string()
                } else {
                    format!("{}{}", state.accumulated_chars.join(""), slot_text)
                };
                context.push(format!("{text}{punct}"));
                let cmds = vec![Command::Commit(text), Command::Commit(punct.to_string())];
                (cmds, String::new(), None)
            }
            SpaceAction::CommitFull
            | SpaceAction::CommitRawAscii
            | SpaceAction::FreezeSpan { .. } => {
                let full_text = if state.accumulated_chars.is_empty() {
                    slot_text.to_string()
                } else {
                    format!("{}{}", state.accumulated_chars.join(""), slot_text)
                };
                context.push(format!("{full_text}{punct}"));
                let cmds = vec![
                    Command::Commit(full_text),
                    Command::Commit(punct.to_string()),
                ];
                (cmds, String::new(), None)
            }
        }
    };

    if let Some(clause) = push_clause {
        committed_clauses.push(clause);
    } else {
        // Final/Verbatim/PerChar-as-final clears the learning TX span after host leave.
        committed_clauses.clear();
        learning_raw_anchor.clear();
    }

    while context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }

    let cmds = cmds;
    let _ = with_ai_continuation;

    let clear_all = new_preedit.is_empty();
    ReduceOutput {
        state: CompositionState {
            preedit: new_preedit.chars().collect(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                char_candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                candidate_generation: state.candidate_generation(),
                candidate_set_revision: state.candidate_set_revision(),
                ..CandidateStateInit::default()
            }
            .into(),
            remaining_syllables: Vec::new(),
            // 本次提交已经带上已经确认的字，残部不再重复保留。
            accumulated_chars: Vec::new(),
            context: std::sync::Arc::from(context),
            epoch: new_epoch,
            mode: InputMode::Native,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            committed_clauses,
            learning_raw_anchor: if clear_all {
                String::new()
            } else {
                learning_raw_anchor
            },
            revision: state.revision.saturating_add(1),
            ..Default::default()
        },
        commands: cmds,
    }
}

/// 隐式提交边界符号集（半角 + 全角常用标点）
pub fn is_implicit_commit_symbol(ch: char) -> bool {
    matches!(
        ch,
        ',' | '.' | ';' | '!' | '?' | '，' | '。' | '；' | '！' | '？'
    )
}

/// 组合中的短语边界：先上屏焦点候选，再输出符号。
///
/// 撇号除外，它继续做音节分隔。`-` / `=` 若被配置成翻页，由 Scheduler 先拦截。
/// 空闲态不在这里提交：中文标点走宽度拦截，半角字面符号透传。
pub fn is_composition_boundary_symbol(ch: char) -> bool {
    ch.is_ascii_punctuation() && ch != '\''
}

/// Display order used by the presentation frame: anchor first, duplicate
/// surfaces grouped, remaining groups in first-appearance order. Keeping this
/// in the reducer makes number keys and click/action-map agree without adding
/// a second mutable page/focus authority to CompositionState.
fn presentation_order_for_state(state: &CompositionState) -> Vec<usize> {
    let anchor = (!state.sentence.is_empty() && !state.segment_adjusted).then_some(0);
    let mut groups: Vec<(String, usize, Vec<usize>)> = Vec::new();
    for (index, candidate) in state.candidates().iter().enumerate() {
        if let Some((_, _, members)) = groups
            .iter_mut()
            .find(|(surface, _, _)| surface == &candidate.text)
        {
            members.push(index);
        } else {
            groups.push((candidate.text.clone(), index, vec![index]));
        }
    }
    let mut order = Vec::with_capacity(groups.len());
    if let Some(anchor) = anchor {
        if anchor < state.candidates().len() {
            order.push(anchor);
            for (_, canonical, members) in &groups {
                if !members.contains(&anchor) {
                    order.push(*canonical);
                }
            }
            return order;
        }
    }
    groups
        .into_iter()
        .map(|(_, canonical, _)| canonical)
        .collect()
}

fn reduce_digit_select(
    state: &CompositionState,
    event: ProtocolKey,
    new_epoch: u64,
) -> ReduceOutput {
    // Composition Key Ownership：组合中数字选词是封闭决策。
    // 未命中 → Consume + No-op（`pass_through` = 无 ForwardKey、不改 CoreState）。
    // 禁止：越界透传宿主 / 隐式提交首选 / 改写组合文本。
    if state.preedit.is_empty() || state.candidates().is_empty() {
        return ReduceOutput::pass_through(state);
    }
    let digit_offset = match keyval_to_candidate_index(event.keyval) {
        Some(idx) => idx,
        None => return ReduceOutput::pass_through(state),
    };
    // I21: SelectionActivate is 1-based; digit_offset 0 → SA(1).
    let sa = decode_policy::selection_activate_1based(digit_offset + 1, state.page_size());
    if sa.is_none() {
        return ReduceOutput::pass_through(state);
    }
    let display_index = state.current_page() * state.page_size() + digit_offset;
    let order = presentation_order_for_state(state);
    let Some(&global_index) = order.get(display_index) else {
        return ReduceOutput::pass_through(state);
    };
    let selected = &state.candidates()[global_index];
    let raw = state.preedit_str();
    let frozen_end = state
        .segment_model
        .constraints
        .iter()
        .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
        .map(|c| c.span.end)
        .max()
        .unwrap_or(0);
    let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
        &raw[frozen_end..]
    } else {
        &raw
    };
    let act =
        decode_policy::selection_commit_action(decode_raw, &selected.text, selected.consumed_end);
    // §31A: Number = real SelectionActivate then same Auth path as Space.
    let _auth = decode_policy::commit_authorization_from_space(act);
    match act {
        decode_policy::SpaceAction::FreezeSpan { .. } => {
            freeze_focused_span(state, selected, new_epoch)
        }
        decode_policy::SpaceAction::CommitClause { consumed_end } => {
            // Residual reinstate / AI cancel / snapshot live in
            // Scheduler::commit_clause_span (same path as click / Space).
            let _ = (consumed_end, frozen_end, raw);
            let clause = if state.accumulated_chars.is_empty() {
                selected.text.clone()
            } else {
                format!("{}{}", state.accumulated_chars.join(""), selected.text)
            };
            ReduceOutput {
                state: CompositionState {
                    epoch: new_epoch,
                    mode: InputMode::Native,
                    candidate: CandidateStateInit {
                        page_size: state.page_size(),
                        ..CandidateStateInit::default()
                    }
                    .into(),
                    password_mode: state.password_mode,
                    ..Default::default()
                },
                commands: vec![Command::Commit(clause)],
            }
        }
        decode_policy::SpaceAction::EnterPerCharFreeze => {
            // Number while FullPhrase stream should not Freeze; fall through to commit.
            reduce_digit_commit_final(state, &selected.text, new_epoch)
        }
        decode_policy::SpaceAction::CommitFull | decode_policy::SpaceAction::CommitRawAscii => {
            reduce_digit_commit_final(state, &selected.text, new_epoch)
        }
    }
}

fn reduce_digit_commit_final(
    state: &CompositionState,
    selected_text: &str,
    new_epoch: u64,
) -> ReduceOutput {
    let mut context: Vec<String> = state.context.to_vec();
    context.push(selected_text.to_string());
    if context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }
    let commit_text = if state.accumulated_chars.is_empty() {
        selected_text.to_string()
    } else {
        format!("{}{}", state.accumulated_chars.join(""), selected_text)
    };
    ReduceOutput::with_command(
        CompositionState {
            preedit: im::Vector::new(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                ..CandidateStateInit::default()
            }
            .into(),
            context: std::sync::Arc::from(context),
            epoch: new_epoch,
            mode: InputMode::Native,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            ..Default::default()
        },
        Command::Commit(commit_text),
    )
}

pub(crate) fn reduce_select(
    state: &CompositionState,
    token: crate::foundation::token::OpaqueToken,
    source_epoch: u64,
) -> ReduceOutput {
    let new_epoch = state.epoch + 1;
    if source_epoch != state.epoch {
        warn!(
            "Stale select: token={}, src_epoch={}, cur_epoch={}",
            token.as_u64(),
            source_epoch,
            state.epoch
        );
        return ReduceOutput::pass_through(state);
    }
    let selected_entry = state.candidates().iter().find(|c| {
        crate::foundation::token::OpaqueToken::from_index(c.index, c.source_id, state.epoch)
            .as_u64()
            == token.as_u64()
    });
    let raw = state.preedit_str();
    if let Some(entry) = selected_entry {
        let frozen_end = state
            .segment_model
            .constraints
            .iter()
            .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
            &raw[frozen_end..]
        } else {
            &raw
        };
        let act =
            decode_policy::selection_commit_action(decode_raw, &entry.text, entry.consumed_end);
        match act {
            decode_policy::SpaceAction::FreezeSpan { .. } => {
                return freeze_focused_span(state, entry, new_epoch);
            }
            decode_policy::SpaceAction::CommitClause { consumed_end } => {
                if consumed_end > 0 && consumed_end < decode_raw.len() {
                    let clause = if state.accumulated_chars.is_empty() {
                        entry.text.clone()
                    } else {
                        format!("{}{}", state.accumulated_chars.join(""), entry.text)
                    };
                    let absolute = frozen_end.saturating_add(consumed_end);
                    let residual = if absolute < raw.len() {
                        raw[absolute..].to_string()
                    } else {
                        String::new()
                    };
                    let mut context: Vec<String> = state.context.to_vec();
                    context.push(clause.clone());
                    if context.len() > CompositionState::MAX_CONTEXT_LEN {
                        context.remove(0);
                    }
                    let mut committed = state.committed_clauses.clone();
                    committed.push(clause.clone());
                    let anchor = if state.learning_raw_anchor.is_empty() {
                        raw
                    } else {
                        state.learning_raw_anchor.clone()
                    };
                    let preedit: im::Vector<char> = residual.chars().collect();
                    let caret_end = preedit.len();
                    return ReduceOutput {
                        state: CompositionState {
                            preedit,
                            candidate: CandidateStateInit {
                                candidates: std::sync::Arc::new([]),
                                current_page: 0,
                                page_size: state.page_size(),
                                ..CandidateStateInit::default()
                            }
                            .into(),
                            context: std::sync::Arc::from(context),
                            epoch: new_epoch,
                            mode: InputMode::Native,
                            shift_pressed_alone: false,
                            password_mode: state.password_mode,
                            committed_clauses: committed,
                            learning_raw_anchor: anchor,
                            caret: CaretPosition::new(
                                CaretCoordinateSpace::PinyinSyllable,
                                caret_end,
                            ),
                            ..Default::default()
                        },
                        commands: vec![Command::Commit(clause)],
                    };
                }
            }
            _ => {}
        }
    }
    let selected_text = selected_entry
        .map(|c| c.text.clone())
        .unwrap_or_else(|| state.preedit_str());
    let commit_text = if state.accumulated_chars.is_empty() {
        selected_text.clone()
    } else {
        format!("{}{}", state.accumulated_chars.join(""), selected_text)
    };
    let mut context: Vec<String> = state.context.to_vec();
    context.push(commit_text.clone());
    if context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }
    ReduceOutput::with_command(
        CompositionState {
            preedit: im::Vector::new(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                ..CandidateStateInit::default()
            }
            .into(),
            context: std::sync::Arc::from(context),
            epoch: new_epoch,
            mode: InputMode::Native,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            ..Default::default()
        },
        Command::Commit(commit_text),
    )
}

/// Enter：关闭候选并上屏**原始 preedit**（不选候选、不做汉化转换）。
///
/// 产品说明书：「关闭候选窗口而不选择任何候选项。输入的文本将保留在输入区域中。」
/// 空 preedit → 透传宿主（换行）。已冻结分段/逐字进度一并丢弃（放弃转换）。
fn reduce_enter_verbatim(state: &CompositionState) -> ReduceOutput {
    let raw = state.preedit_str();
    if raw.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    let new_epoch = state.epoch + 1;
    let mut context: Vec<String> = state.context.to_vec();
    // 上下文仍记 raw，避免把未确认的中文候选写入记忆链。
    context.push(raw.clone());
    if context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }
    ReduceOutput {
        state: CompositionState {
            preedit: im::Vector::new(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                candidate_generation: state.candidate_generation(),
                candidate_set_revision: state.candidate_set_revision(),
                ..CandidateStateInit::default()
            }
            .into(),
            context: std::sync::Arc::from(context),
            epoch: new_epoch,
            mode: InputMode::Native,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            ..Default::default()
        },
        // 无 LearnWord / 无 AI 续写：Enter = 放弃转换，非用户确认汉化。
        commands: vec![Command::Commit(raw)],
    }
}

fn freeze_focused_span(
    state: &CompositionState,
    entry: &crate::state::CandidateEntry,
    new_epoch: u64,
) -> ReduceOutput {
    let raw = state.preedit_str();
    let frozen_end = state
        .segment_model
        .constraints
        .iter()
        .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
        .map(|c| c.span.end)
        .max()
        .unwrap_or(0);
    let span = Span::new(frozen_end, frozen_end + entry.consumed_end);
    let mut accumulated = state.accumulated_chars.clone();
    accumulated.push(entry.text.clone());
    let mut context: Vec<String> = state.context.to_vec();
    context.push(entry.text.clone());
    if context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }
    let anchor = if state.learning_raw_anchor.is_empty() {
        raw
    } else {
        state.learning_raw_anchor.clone()
    };
    // 选中的词是当前整句的前缀时，留下这句剩下的部分。残部不再从零猜成「生昆山市」。
    let sentence = sentence_tail_after(&state.sentence, &entry.text);
    ReduceOutput::state_only(CompositionState {
        preedit: state.preedit.clone(),
        candidate: CandidateStateInit {
            candidates: std::sync::Arc::new([]),
            char_candidates: std::sync::Arc::new([]),
            current_page: 0,
            page_size: state.page_size(),
            candidate_selection: None,
            ..CandidateStateInit::from((state.clone()).candidate.clone())
        }
        .into(),
        remaining_syllables: Vec::new(),
        context: std::sync::Arc::from(context),
        epoch: new_epoch,
        mode: InputMode::Native,
        shift_pressed_alone: false,
        password_mode: state.password_mode,
        accumulated_chars: accumulated,
        segment_model: state.segment_model.freeze(span, SpanSource::UserSelection),
        learning_raw_anchor: anchor,
        caret: CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, state.preedit.len()),
        segment_adjusted: false,
        segment_end: 0,
        segment_surface: String::new(),
        sentence,
        ..state.clone()
    })
}

/// 选中文本是整句开头时，返回还没确认的后半句。否则为空。
fn sentence_tail_after(sentence: &str, chosen: &str) -> String {
    if chosen.is_empty() || sentence.len() <= chosen.len() || !sentence.starts_with(chosen) {
        return String::new();
    }
    sentence[chosen.len()..].to_string()
}

fn reduce_commit(state: &CompositionState) -> ReduceOutput {
    // 没有拼音、也没有已确认前缀：空格是空格。残留整句不能再上屏。
    if state.preedit.is_empty() && state.accumulated_chars.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    let new_epoch = state.epoch + 1;
    let focus = state
        .focused_candidate_index()
        .unwrap_or(state.current_page() * state.page_size());
    let raw_len = state.preedit_str().len();
    let open_len = raw_len.saturating_sub(state.frozen_prefix_byte_end());
    let focused = state.active_candidates().get(focus);
    // 没改过段、焦点仍在第 1 条：上屏组合区整句（含已经确认的前缀）。
    let commit_sentence = state.commits_composition_sentence();
    // 改过段，或焦点不在第 1 条且这条盖不住剩余拼音：只替换当前段。
    // consumed_end 相对未冻结的后缀。盖住这段剩余拼音的候选直接上屏。
    // 改段之后空格仍把当前段冻进组合，最后一次再整句上屏。
    // 没改段时：残部仍有闭合音节（含尾部残键，如 zhenpiaol）→ 与数字键同幅
    // Path B 行内冻结，不得 Host Commit「西安」后拆掉长句组合。
    // 纯残键尾巴（ceshiy 之 y）仍走下方 CommitClause / 调度器 reinstate。
    if !commit_sentence {
        if let Some(entry) = focused {
            if entry.consumed_end > 0
                && entry.consumed_end < open_len
                && !entry.text.chars().any(|c| c.is_ascii_alphabetic())
            {
                let frozen_end = state.frozen_prefix_byte_end();
                let raw = state.preedit_str();
                let decode_raw = if frozen_end > 0 && frozen_end < raw.len() {
                    &raw[frozen_end..]
                } else {
                    raw.as_str()
                };
                let act = decode_policy::selection_commit_action(
                    decode_raw,
                    &entry.text,
                    entry.consumed_end,
                );
                if matches!(act, decode_policy::SpaceAction::FreezeSpan { .. })
                    || state.segment_adjusted
                {
                    return freeze_focused_span(state, entry, new_epoch);
                }
            }
        }
    }
    let slot = if commit_sentence {
        Some(state.sentence.clone())
    } else {
        focused.map(|c| c.text.clone())
    }
    .unwrap_or_else(|| {
        let frozen_end = state
            .segment_model
            .constraints
            .iter()
            .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0);
        if frozen_end > 0 && frozen_end < state.preedit.len() {
            state.preedit.iter().skip(frozen_end).collect()
        } else {
            state.preedit_str()
        }
    });
    if slot.is_empty() && state.accumulated_chars.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    // Frozen absorb: [快] + 乐趣 → one host Commit.
    let commit_text = if state.accumulated_chars.is_empty() {
        slot
    } else {
        format!("{}{}", state.accumulated_chars.join(""), slot)
    };
    let pinyin = if !state.learning_raw_anchor.is_empty() {
        state.learning_raw_anchor.clone()
    } else {
        state.preedit_str()
    };
    let mut context: Vec<String> = state.context.to_vec();
    context.push(commit_text.clone());
    if context.len() > CompositionState::MAX_CONTEXT_LEN {
        context.remove(0);
    }

    let mut cmds = vec![Command::Commit(commit_text.clone())];
    if !state.accumulated_chars.is_empty() {
        cmds.push(Command::LearnWord {
            pinyin: pinyin.clone(),
            text: commit_text.clone(),
        });
    }

    ReduceOutput {
        state: CompositionState {
            preedit: im::Vector::new(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                candidate_generation: state.candidate_generation(),
                candidate_set_revision: state.candidate_set_revision(),
                ..CandidateStateInit::default()
            }
            .into(),
            context: std::sync::Arc::from(context),
            epoch: new_epoch,
            mode: InputMode::Native,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            ..Default::default()
        },
        commands: cmds,
    }
}

/// 取消当前组合（Clear 语义）：清空 preedit/candidates、发 ClearUI。
/// 保留 `InputMode`。宿主把文本删空时会发 Reset；那一次不能把英文改回中文。
/// 不提交、不触发 AI 续写。A9（Ctrl+C 组合态取消）与 A10（协议 CommandEvent::Clear）
/// 共用此归约。
pub(crate) fn reduce_cancel(state: &CompositionState) -> ReduceOutput {
    ReduceOutput::with_command(
        CompositionState {
            preedit: im::Vector::new(),
            candidate: CandidateStateInit {
                candidates: std::sync::Arc::new([]),
                current_page: 0,
                page_size: state.page_size(),
                ..CandidateStateInit::default()
            }
            .into(),
            context: state.context.clone(),
            epoch: state.epoch + 1,
            mode: state.mode,
            shift_pressed_alone: false,
            password_mode: state.password_mode,
            ..Default::default()
        },
        Command::ClearUI,
    )
}

/// Caps first press while composing: commit the confirmed prefix
/// (`accumulated_chars`) and drop the unconfirmed pinyin tail.
///
/// Only chars the user already chose (per-char selection / frozen prefix) are
/// committed. No candidate is converted here — the pending pinyin tail is
/// provisional and is discarded. With no confirmed prefix this is just
/// [`reduce_cancel`] (Caps = revoke).
///
/// Lamp ordering belongs to the Scheduler: the commit is attributed to the
/// pre-toggle L=0 frame; the new lamp is published on Caps release.
pub(crate) fn reduce_caps_flush(state: &CompositionState) -> ReduceOutput {
    let confirmed = state.accumulated_chars.join("");
    let mut output = reduce_cancel(state);
    if !confirmed.is_empty() {
        output.commands.insert(0, Command::Commit(confirmed));
    }
    output
}

pub(crate) fn reduce_toggle_mode(state: &CompositionState) -> ReduceOutput {
    let new_epoch = state.epoch + 1;
    if state.is_direct() {
        ReduceOutput::with_command(
            CompositionState {
                preedit: im::Vector::new(),
                candidate: CandidateStateInit {
                    candidates: std::sync::Arc::new([]),
                    current_page: 0,
                    page_size: state.page_size(),
                    ..CandidateStateInit::default()
                }
                .into(),
                context: state.context.clone(),
                epoch: new_epoch,
                mode: InputMode::Native,
                shift_pressed_alone: false,
                password_mode: state.password_mode,
                ..Default::default()
            },
            Command::SetInputMode { is_direct: false },
        )
    } else {
        // §31A ModeSwitch away: Commit unfinished preedit, then clear UI, then switch.
        // Order matters: preedit 先上屏（Commit），再收候选窗（ClearUI），最后切 Direct。
        let composing = !state.preedit.is_empty()
            || state.is_per_char_selecting()
            || !state.candidates().is_empty()
            || !state.accumulated_chars.is_empty()
            || !state.committed_clauses.is_empty();
        // 切 Direct 时用户意在输入英文：只把已键入的组合拼音上屏（无展示分隔符），
        // 不提交候选/组装文本（放弃中文转换）。
        let mut cmds = Vec::new();
        if !state.preedit.is_empty() {
            // 展示串用 ' 分隔音节；上屏必须是粘在一起的 raw，不含隔音符。
            cmds.push(Command::Commit(state.preedit_str()));
        }
        if composing {
            cmds.push(Command::ClearUI);
        }
        cmds.push(Command::SetInputMode { is_direct: true });
        ReduceOutput {
            state: CompositionState {
                preedit: im::Vector::new(),
                candidate: CandidateStateInit {
                    candidates: std::sync::Arc::new([]),
                    current_page: 0,
                    page_size: state.page_size(),
                    ..CandidateStateInit::default()
                }
                .into(),
                context: state.context.clone(),
                epoch: new_epoch,
                mode: InputMode::Direct,
                shift_pressed_alone: false,
                password_mode: state.password_mode,
                // revision/candidate_set_revision reset via Default (revoke).
                ..Default::default()
            },
            commands: cmds,
        }
    }
}

/// D-21（2026-08-19）：FocusOut = Revoke（冻结意图表 FocusChange → revoke | reset | +1）。
///
/// 组合态 → 撤销组合：清空 preedit/candidates，保留 InputMode，epoch+1。
/// revision/candidate_set_revision 重置（revoke → 旧异步观察失效，ResultStamp 依赖维度不匹配）。
/// 空闲态 → 仅清跨焦点临时状态（shift_pressed_alone），仍按冻结表 epoch+1。
/// 平台惯例（IBus 失焦提交拼音）不得覆盖冻结协议语义——FocusOut 不得产生 Commit。
pub(crate) fn reduce_focus_out(state: &CompositionState) -> ReduceOutput {
    let composing = state.is_composing()
        || state.is_per_char_selecting()
        || !state.preedit.is_empty()
        || !state.candidates().is_empty();
    if composing {
        ReduceOutput::with_command(
            CompositionState {
                preedit: im::Vector::new(),
                candidate: CandidateStateInit {
                    candidates: std::sync::Arc::new([]),
                    current_page: 0,
                    page_size: state.page_size(),
                    ..CandidateStateInit::default()
                }
                .into(),
                context: state.context.clone(),
                epoch: state.epoch + 1,
                mode: state.mode,
                shift_pressed_alone: false,
                password_mode: state.password_mode,
                ..Default::default()
            },
            Command::ClearUI,
        )
    } else {
        let mut s = state.clone();
        s.shift_pressed_alone = false;
        s.epoch = state.epoch + 1;
        ReduceOutput::state_only(s)
    }
}

fn reduce_key_direct(state: &CompositionState, event: ProtocolKey, new_epoch: u64) -> ReduceOutput {
    // Direct：所有按键（除 Shift 单击由 Scheduler 拦截外）透传宿主。
    let _ = new_epoch;
    ReduceOutput::pass_through_key(state, event)
}

/// Remaining syllables are a left-to-right queue: index 0 is the current syllable.
///
/// Returns the current syllable's **preedit char span**, excluding its leading `'`
/// separator (Backspace reverse-lookup reads `preedit[span]` as the syllable text).
/// Counted in chars: `preedit` is scalar chars while queue entries are raw strings —
/// byte lengths and separators must not shift `start`. `None` when the queue does
/// not fit the preedit suffix (callers must not freeze a wrong span).
pub(crate) fn current_remaining_span(
    preedit: &im::Vector<char>,
    remaining: &[String],
) -> Option<Span> {
    let current = remaining.first()?;
    let mut pos = preedit.len();
    for (i, syl) in remaining.iter().enumerate().rev() {
        pos = pos.checked_sub(syl.chars().count())?;
        if i > 0 {
            // 音节 i 的前导分隔符不属于任何音节文本：回退跳过（容忍连续 `'`）。
            while pos > 0 && preedit.get(pos - 1) == Some(&'\'') {
                pos -= 1;
            }
        }
    }
    Some(Span::new(pos, pos + current.chars().count()))
}

/// 逐字选择：数字/空格锁定当前音节；Esc 取消；退格解开最近 FrozenSpan。
/// 标点仍为隐式提交边界（与 Composition 相位一致；含 PerCharFirstSlot 无单字候选时）。
fn reduce_per_char(state: &CompositionState, event: ProtocolKey, new_epoch: u64) -> ReduceOutput {
    if event.is_key_release {
        return ReduceOutput::state_only(state.clone());
    }
    match event.key_char {
        '\u{001b}' => reduce_cancel(state),
        '\u{0008}' => reduce_per_char_backspace(state, new_epoch),
        // REQ-2 FR-3：逐字相位 Delete 也按 caret 前删，并退出逐字投影以便重解码。
        '\u{007f}' => reduce_per_char_delete_forward(state),
        ' ' => {
            if state.char_candidates().is_empty() || state.remaining_syllables.is_empty() {
                // 逐字投影若无单字候选，回退常规组合确认（上屏已确认前缀 + 残余串），绝不透传空格。
                reduce_commit(state)
            } else {
                let absolute = state
                    .current_page()
                    .saturating_mul(state.page_size())
                    .min(state.char_candidates().len() - 1);
                reduce_per_char_choose(state, absolute, new_epoch)
            }
        }
        // Enter：放弃转换，上屏原始 preedit（与组合态同语义）；不隐式选字。
        '\n' | '\r' => reduce_enter_verbatim(state),
        ch if ch.is_ascii_digit() => {
            let Some(idx) = keyval_to_candidate_index(event.keyval) else {
                return ReduceOutput::pass_through(state);
            };
            let absolute = state.current_page().saturating_mul(state.page_size()) + idx;
            reduce_per_char_choose(state, absolute, new_epoch)
        }
        ch if ch.is_ascii_alphabetic() => {
            // 输入保真：逐字选择里也保留 Shift 的大小写；解码仍走小写视图。
            let glyph = latin_composition_char(state, ch, event.modifiers.shift);
            reduce_per_char_resume_pinyin(state, glyph, new_epoch)
        }
        '\'' if !state.preedit.is_empty() => {
            // Syllable separator: leave PerChar projection and continue composition.
            let mut s = state.clone();
            s.preedit.push_back('\'');
            s.caret = caret_at_end(&s);
            s.remaining_syllables.clear();
            s.candidate.set_char_candidates(std::sync::Arc::new([]));
            s.candidate.set_candidates(std::sync::Arc::new([]));
            s.candidate.set_current_page(0);
            s.epoch = new_epoch;
            s.mode = InputMode::Native;
            ReduceOutput::state_only(s)
        }
        ch if is_typed_symbol(ch) => reduce_typed_symbol(state, ch, new_epoch),
        ch if is_implicit_commit_symbol(ch) => reduce_implicit_commit(state, event),
        ch if is_composition_boundary_symbol(ch) => reduce_implicit_commit(state, event),
        _ => ReduceOutput::pass_through(state),
    }
}

fn reduce_per_char_resume_pinyin(
    state: &CompositionState,
    ch: char,
    new_epoch: u64,
) -> ReduceOutput {
    // FrozenSpan append: keep locked spans + assembled chars; only extend raw.
    // Clearing remaining/char_candidates returns to Composition for suffix re-decode.
    let mut s = state.clone();
    s.preedit.push_back(ch);
    s.caret = caret_at_end(&s);
    s.remaining_syllables.clear();
    s.candidate.set_char_candidates(std::sync::Arc::new([]));
    s.candidate.set_candidates(std::sync::Arc::new([]));
    s.candidate.set_current_page(0);
    s.epoch = new_epoch;
    s.mode = InputMode::Native;
    ReduceOutput::state_only(s)
}

fn reduce_per_char_choose(
    state: &CompositionState,
    digit_offset: usize,
    new_epoch: u64,
) -> ReduceOutput {
    // Composition Key Ownership：逐字相位未命中同样 Consume + No-op，不透传。
    if digit_offset >= state.char_candidates().len() {
        return ReduceOutput::pass_through(state);
    }
    let chosen = state.char_candidates()[digit_offset].text.clone();
    let mut accumulated = state.accumulated_chars.clone();
    accumulated.push(chosen);
    let span = current_remaining_span(&state.preedit, &state.remaining_syllables);
    let mut remaining = state.remaining_syllables.clone();
    if remaining.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    remaining.remove(0);
    let segment_model = match span {
        Some(span) => state.segment_model.freeze(span, SpanSource::UserSelection),
        None => state.segment_model.clone(),
    };

    if remaining.is_empty() {
        let fresh = accumulated.join("");
        let prior = state.committed_clauses.join("");
        // 子句已经进过文档。这里只上屏这一轮新选的字，不再把「丹羽」和「按」拼成一条。
        let text = if prior.is_empty() || fresh.is_empty() {
            format!("{prior}{fresh}")
        } else {
            fresh
        };
        let pinyin = if !state.learning_raw_anchor.is_empty() {
            state.learning_raw_anchor.clone()
        } else {
            state.preedit_str()
        };
        let mut context: Vec<String> = state.context.to_vec();
        context.push(text.clone());
        if context.len() > CompositionState::MAX_CONTEXT_LEN {
            context.remove(0);
        }
        ReduceOutput {
            state: CompositionState {
                preedit: im::Vector::new(),
                candidate: CandidateStateInit {
                    candidates: std::sync::Arc::new([]),
                    current_page: 0,
                    page_size: state.page_size(),
                    ..CandidateStateInit::default()
                }
                .into(),
                context: std::sync::Arc::from(context),
                epoch: new_epoch,
                mode: InputMode::Native,
                shift_pressed_alone: false,
                password_mode: state.password_mode,
                ..Default::default()
            },
            commands: vec![
                Command::Commit(text.clone()),
                Command::LearnWord { pinyin, text },
            ],
        }
    } else {
        let next_accumulated = accumulated.clone();
        let next_remaining = remaining.clone();
        ReduceOutput::with_command(
            CompositionState {
                preedit: state.preedit.clone(),
                accumulated_chars: accumulated,
                remaining_syllables: remaining,
                candidate: CandidateStateInit {
                    char_candidates: std::sync::Arc::new([]),
                    candidates: std::sync::Arc::new([]),
                    current_page: 0,
                    ..CandidateStateInit::from((state.clone()).candidate.clone())
                }
                .into(),
                epoch: new_epoch,
                mode: InputMode::Native,
                segment_model,
                ..state.clone()
            },
            Command::NextPerChar {
                accumulated: next_accumulated,
                remaining: next_remaining,
            },
        )
    }
}

/// 逐字相位 Delete：删 caret 后一字符，清空逐字投影（与 FirstSlot 退格退出同理）。
fn reduce_per_char_delete_forward(state: &CompositionState) -> ReduceOutput {
    if state.preedit.is_empty() {
        return ReduceOutput::state_only(state.clone());
    }
    let out = reduce_delete_forward(state);
    if out.state.preedit.is_empty() {
        return out;
    }
    // reduce_delete_forward 在串尾是 no-op（epoch 不变）→ 保持逐字相位。
    if out.state.epoch == state.epoch {
        return out;
    }
    let mut s = out.state;
    s.remaining_syllables.clear();
    s.candidate.set_char_candidates(std::sync::Arc::new([]));
    s.candidate.set_candidates(std::sync::Arc::new([]));
    s.candidate.set_current_page(0);
    s.mode = InputMode::Native;
    ReduceOutput::state_only(s)
}

fn reduce_per_char_backspace(state: &CompositionState, new_epoch: u64) -> ReduceOutput {
    // Spec §29: Nearest Editable Target before Frozen stack Unfreeze.
    // Editable residual = preedit chars after the last Frozen UserSelection span.
    if !state.accumulated_chars.is_empty() {
        let last_frozen = state
            .segment_model
            .constraints
            .iter()
            .rev()
            .find(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
            .cloned();
        if let Some(frozen) = &last_frozen {
            if state.preedit.len() > frozen.span.end {
                // Edit residual tail first (e.g. [快][了]ni → [快][了]n).
                if state.preedit.len() == frozen.span.end + 1 {
                    // Residual becomes empty: drop current remaining head if present,
                    // keep frozen; exit per-char choose for re-projection.
                    let mut s = state.clone();
                    s.preedit.pop_back();
                    s.caret = caret_at_end(&s);
                    s.remaining_syllables.clear();
                    s.candidate.set_char_candidates(std::sync::Arc::new([]));
                    s.candidate.set_candidates(std::sync::Arc::new([]));
                    s.candidate.set_current_page(0);
                    s.epoch = new_epoch;
                    s.mode = InputMode::Native;
                    return ReduceOutput::state_only(s);
                }
                let mut s = state.clone();
                s.preedit.pop_back();
                s.caret = caret_at_end(&s);
                s.remaining_syllables.clear();
                s.candidate.set_char_candidates(std::sync::Arc::new([]));
                s.candidate.set_candidates(std::sync::Arc::new([]));
                s.candidate.set_current_page(0);
                s.epoch = new_epoch;
                s.mode = InputMode::Native;
                return ReduceOutput::state_only(s);
            }
        }
    }

    if state.accumulated_chars.is_empty() {
        // PerCharFirstSlot / 尚未锁字：退格应删一个拼音字符并退出逐字相位。
        if state.preedit.is_empty() || state.preedit.len() == 1 {
            return reduce_cancel(state);
        }
        let mut s = state.clone();
        s.preedit.pop_back();
        s.caret = caret_at_end(&s);
        s.remaining_syllables.clear();
        s.candidate.set_char_candidates(std::sync::Arc::new([]));
        s.candidate.set_candidates(std::sync::Arc::new([]));
        s.segment_model = SegmentModel::new();
        s.candidate.set_current_page(0);
        s.epoch = new_epoch;
        s.mode = InputMode::Native;
        return ReduceOutput::state_only(s);
    }
    let last_frozen = state
        .segment_model
        .constraints
        .iter()
        .rev()
        .find(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
        .cloned();
    let Some(frozen) = last_frozen else {
        // 无冻结前缀时退格：退出逐字模式，并删除最后一个拼音字符
        let mut s = state.clone();
        s.remaining_syllables.clear();
        s.candidate.set_char_candidates(std::sync::Arc::new([]));
        s.candidate.set_candidates(std::sync::Arc::new([]));
        s.preedit.pop_back();
        s.caret = caret_at_end(&s);
        s.candidate.set_current_page(0);
        s.epoch = new_epoch;
        s.mode = InputMode::Native;
        return ReduceOutput::state_only(s);
    };
    let syl: String = state
        .preedit
        .iter()
        .skip(frozen.span.start)
        .take(frozen.span.len())
        .collect();
    if syl.is_empty() {
        return ReduceOutput::pass_through(state);
    }
    let mut remaining = state.remaining_syllables.clone();
    remaining.insert(0, syl);
    let mut accumulated = state.accumulated_chars.clone();
    accumulated.pop();
    ReduceOutput::with_command(
        CompositionState {
            accumulated_chars: accumulated.clone(),
            remaining_syllables: remaining.clone(),
            candidate: CandidateStateInit {
                char_candidates: std::sync::Arc::new([]),
                ..CandidateStateInit::from((state.clone()).candidate.clone())
            }
            .into(),
            epoch: new_epoch,
            segment_model: state.segment_model.unfreeze(frozen.span),
            ..state.clone()
        },
        Command::NextPerChar {
            accumulated,
            remaining,
        },
    )
}

// ===== 语义编辑（§4.5，P2）—— 与 `reduce_key`（物理键）并列的路径 =====

/// 语义光标漫游（§4.5）：在 preedit 边界内移动 caret，epoch++（revision 不变，G6 语义）
pub fn reduce_move_caret(state: &CompositionState, direction: MoveDirection) -> ReduceOutput {
    reduce_move_caret_with_disposition(state, direction, CursorMoveDisposition::Relocate)
}

/// §31B.2 CursorMove under Editing Policy. Unsupported/Unknown → NoOp or PassThrough;
/// never melts FrozenSpan (I20).
pub fn reduce_move_caret_with_disposition(
    state: &CompositionState,
    direction: MoveDirection,
    disposition: CursorMoveDisposition,
) -> ReduceOutput {
    match disposition {
        CursorMoveDisposition::PassThrough => {
            return ReduceOutput::pass_through(state);
        }
        CursorMoveDisposition::NoOpConsumed => {
            // Consume without melt / without relocating caret.
            if state.preedit.is_empty() {
                return ReduceOutput::state_only(state.clone());
            }
            let mut new_state = state.clone();
            new_state.epoch = state.epoch + 1;
            return ReduceOutput::state_only(new_state);
        }
        CursorMoveDisposition::Relocate => {}
    }
    // A2：空 preedit（空闲）不消费——保持「空闲方向键透传」行为
    if state.preedit.is_empty() {
        return ReduceOutput::state_only(state.clone());
    }
    let mut new_state = state.clone();
    new_state.caret = move_caret(state.caret, direction, state.preedit.len());
    new_state.epoch = state.epoch + 1;
    ReduceOutput::state_only(new_state)
}

/// §31B.4 RangeReplace on composition raw range (capability-gated).
/// Replaces `[start, end)` char indices in preedit with `replacement`.
pub fn reduce_range_replace(
    state: &CompositionState,
    start: usize,
    end: usize,
    replacement: &str,
    caps: CompositionEditingCaps,
) -> ReduceOutput {
    let intersects_frozen = state
        .segment_model
        .constraints
        .iter()
        .any(|c| c.mode == SpanMode::Frozen && c.span.start < end && start < c.span.end);
    // Committed clauses are Host-side; never reversible via composition RangeReplace.
    if admit_range_replace_or_reject(caps, intersects_frozen, false).is_err() {
        return ReduceOutput::state_only(state.clone());
    }
    if start > end || end > state.preedit.len() {
        return ReduceOutput::state_only(state.clone());
    }
    let mut chars: Vec<char> = state.preedit.iter().copied().collect();
    let inserted: Vec<char> = replacement.chars().collect();
    chars.splice(start..end, inserted.iter().copied());
    let new_len = chars.len();
    let mut new_state = state.clone();
    new_state.preedit = chars.into_iter().collect();
    new_state.caret = CaretPosition::new(
        state.caret.coordinate_space,
        reanchor_caret_after_edit(state.caret.offset, Span::new(start, end), new_len),
    );
    new_state.candidate.set_candidates(std::sync::Arc::new([]));
    new_state
        .candidate
        .set_char_candidates(std::sync::Arc::new([]));
    new_state.remaining_syllables.clear();
    new_state.epoch = state.epoch + 1;
    new_state.revision = state.revision.saturating_add(1);
    new_state.mode = InputMode::Native;
    ReduceOutput::state_only(new_state)
}

/// 手动切分改写（CommandEvent::SplitSyllable，§4.3 冻结表 InsertOrDelete 行）：
/// 将 `piao` → `pi'ao` 的单字符插入改写应用到组合缓冲（改写串由 foundation 层产出）。
///
/// - Caret 跨插入点重锚（§4.5 锚定语义不失效）：插入点 ≤ caret → 右移插入长度，
///   否则不动；结果钳制到新长度。`pia|o` → `pi'a|o`（切分点），尾锚 `piao|` → `pi'ao|`。
///   caret 恒 0（物理键流未维护）→ 按尾锚处理（与 `reduce_insert_text` D1 同语义）。
/// - epoch+1 ∧ revision+1（InsertOrDelete → RevisionEffect::Increment：
///   改写前的 Lattice / 异步结果对该组合失效，§2A.7 / §4.3-11）。
/// - 候选清空（重解码由调度管线全量重算）。
pub fn reduce_split_syllable(state: &CompositionState, rewritten: &str) -> ReduceOutput {
    let old_chars: Vec<char> = state.preedit.iter().copied().collect();
    let new_chars: Vec<char> = rewritten.chars().collect();
    let insert_at = old_chars
        .iter()
        .zip(new_chars.iter())
        .position(|(a, b)| a != b)
        .unwrap_or(old_chars.len());
    let inserted_len = new_chars.len().saturating_sub(old_chars.len());
    let caret = state.caret.offset.min(old_chars.len());
    let new_caret = if insert_at <= caret {
        caret.saturating_add(inserted_len)
    } else {
        caret
    }
    .min(new_chars.len());
    let mut new_state = state.clone();
    new_state.preedit = new_chars.into_iter().collect();
    new_state.caret = CaretPosition::new(state.caret.coordinate_space, new_caret);
    new_state.epoch = state.epoch + 1;
    new_state.revision = state.revision.saturating_add(1);
    new_state.candidate.set_candidates(std::sync::Arc::new([]));
    new_state
        .candidate
        .set_char_candidates(std::sync::Arc::new([]));
    new_state.sentence.clear();
    ReduceOutput::state_only(new_state)
}

fn admit_range_replace_or_reject(
    caps: CompositionEditingCaps,
    intersects_frozen: bool,
    pretends_committed_reversible: bool,
) -> Result<(), decode_policy::RangeReplaceDenied> {
    decode_policy::admit_range_replace(caps, intersects_frozen, pretends_committed_reversible)
}

/// 语义插入（§4.5）：在 caret 处插入文本，caret 后移；epoch++（重解码由调度管线全量消费）
///
/// ★ D1（2026-08-19）：可打印字符语义化入口——Scheduler 在入口层把中文态可打印
/// 字符译为 `InsertText` 后归约本函数。为承接物理键流（caret 常为 0），补三点：
/// 1. **尾锚兼容**：物理键流不维护 caret（恒 0）→ caret==0 且有 preedit 时按尾锚
///    处理（与 `reduce_delete_backward` 同语义），保证「继续打字追加」不误插头部；
/// 2. **模式迁移**：preedit 非空 → `Composing`（与 `reduce_key` 小写分支一致）；
/// 3. **透传守卫**：password_mode / Direct / 逐字选择不消费（与
///    `determine_handled_key` / `reduce_key` 分支语义对齐）。
pub fn reduce_insert_text(state: &CompositionState, text: &str) -> ReduceOutput {
    // 透传守卫（不消费；不递增 epoch——语义路径未消费 → 版本不变）
    if state.password_mode || state.is_direct() {
        return ReduceOutput::state_only(state.clone());
    }
    // Active per-char choosing blocks InsertText; frozen-only resumes via key path.
    if state.is_per_char_selecting() {
        return ReduceOutput::state_only(state.clone());
    }
    let mut new_state = state.clone();
    // REQ-2：caret 是 **组合内真实插入点**（不再有「恒 0 = 尾锚」的兼容补丁）。
    // 打字路径（reduce_key 字母支 / 语义 InsertText）都会把它维护到插入之后，
    // 因此首字符后的插入点不会被误判成尾锚。
    let caret = state.caret.offset.min(state.preedit.len());
    let inserted: Vec<char> = text.chars().collect();
    let mut chars: Vec<char> = state.preedit.iter().cloned().collect();
    chars.splice(caret..caret, inserted.iter().cloned());
    new_state.preedit = im::Vector::from(chars);
    new_state.caret = CaretPosition::new(
        state.caret.coordinate_space,
        caret
            .saturating_add(inserted.len())
            .min(new_state.preedit.len()),
    );
    // D1：preedit 非空 → 保持 Native（组合阶段由 preedit 派生）
    if !new_state.preedit.is_empty() {
        new_state.mode = InputMode::Native;
    }
    new_state.segment_adjusted = false;
    new_state.segment_end = 0;
    new_state.segment_surface.clear();
    new_state.sentence.clear();
    new_state.epoch = state.epoch + 1;
    ReduceOutput::state_only(new_state)
}

/// InsertText under explicit rules. Table sessions filter to code letters and
/// cap to `max_len`; they never take the pinyin raw-insert shortcut.
fn reduce_insert_text_with_rules(
    state: &CompositionState,
    text: &str,
    rules: CompositionRules,
) -> ReduceOutput {
    let CompositionRules::Table(profile) = rules else {
        return reduce_insert_text(state, text);
    };
    let room = profile.max_len.saturating_sub(state.preedit.len());
    let mut filtered = String::new();
    for ch in text.chars().take(room) {
        if let Some(ch) = profile.normalize_code_char(ch) {
            filtered.push(ch);
        }
    }
    if filtered.is_empty() {
        return ReduceOutput::state_only(state.clone());
    }
    let mut out = reduce_insert_text(state, &filtered);
    out.state.preedit_layout = PreeditLayout::Raw;
    out
}

/// 语义退格（§4.5 / REQ-2 FR-3）：删除 caret 前一字符并重锚；
/// 空 preedit 或 caret==0（已在串首）→ 透传（不吞，qa 指令）。
pub fn reduce_delete_backward(state: &CompositionState) -> ReduceOutput {
    let caret = state.caret.offset.min(state.preedit.len());
    if caret == 0 || state.preedit.is_empty() {
        // 不消费：不递增 epoch（语义路径未消费 → 无状态变更 → 版本不变）
        return ReduceOutput::state_only(state.clone());
    }
    reduce_delete_span(state, caret.saturating_sub(1), caret)
}

/// 语义前删（§4.5 / REQ-2 FR-3）：删除 caret 处字符并重锚；preedit 尾 → 透传。
pub fn reduce_delete_forward(state: &CompositionState) -> ReduceOutput {
    let caret = state.caret.offset.min(state.preedit.len());
    if caret >= state.preedit.len() {
        return ReduceOutput::state_only(state.clone());
    }
    reduce_delete_span(state, caret, caret.saturating_add(1))
}

/// 删除 [start, end) 并重锚 caret（共享实现）
fn reduce_delete_span(state: &CompositionState, start: usize, end: usize) -> ReduceOutput {
    let mut new_state = state.clone();
    let mut chars: Vec<char> = state.preedit.iter().cloned().collect();
    chars.drain(start..end);
    new_state.preedit = im::Vector::from(chars);
    if new_state.preedit.is_empty() {
        // Semantic delete-to-empty: close candidate UI (parity with physical BS).
        return reduce_cancel(state);
    }
    let new_len = new_state.preedit.len();
    let caret = state.caret.offset.min(state.preedit.len());
    new_state.caret = CaretPosition::new(
        state.caret.coordinate_space,
        reanchor_caret_after_edit(caret, Span::new(start, end), new_len),
    );
    new_state.segment_adjusted = false;
    new_state.segment_end = 0;
    new_state.segment_surface.clear();
    new_state.sentence.clear();
    new_state.epoch = state.epoch + 1;
    ReduceOutput::state_only(new_state)
}

/// 语义分段提交（§4.5 Clause Commit）：提交 [start,end) span → 保留后缀继续组合
///
/// 纯迁移：抽取已提交文本 → 追加 SessionContext → 移除 committed span → caret 重锚 →
/// CompositionRevision++；剩余 [end, total) 重解码由调度管线消费。非法区间 → 透传。
/// ⚠️ 已知精化（后续批次）：segment_model 其余 span 的绝对偏移重锚（当前仅移除 committed span）。
pub fn reduce_commit_clause(state: &CompositionState, range: CommitRange) -> ReduceOutput {
    let preedit_str = state.preedit_str();
    let total = preedit_str.chars().count();
    let result = match apply_commit_clause(
        &state.segment_model,
        range,
        state.caret.offset,
        state.revision,
        total,
    ) {
        Some(r) => r,
        None => return ReduceOutput::state_only(state.clone()),
    };
    let committed: String = preedit_str
        .chars()
        .skip(range.start)
        .take(range.end.saturating_sub(range.start))
        .collect();
    // 剩余 preedit = 后缀 [range.end, total)
    let remaining: Vec<char> = preedit_str.chars().skip(range.end).collect();

    let mut context: Vec<String> = state.context.to_vec();
    if !committed.is_empty() {
        context.push(committed.clone());
        if context.len() > CompositionState::MAX_CONTEXT_LEN {
            context.remove(0);
        }
    }

    let mut new_state = state.clone();
    new_state.preedit = im::Vector::from(remaining);
    new_state.context = std::sync::Arc::from(context);
    new_state.caret = CaretPosition::new(state.caret.coordinate_space, result.new_caret);
    new_state.revision = result.revision;
    new_state.segment_model = result.segment_model;
    new_state.epoch = state.epoch + 1;

    let mut cmds = Vec::new();
    if !committed.is_empty() {
        cmds.push(Command::Commit(committed));
    }
    cmds.push(Command::ClearUI); // 剩余重解码，刷新候选
    ReduceOutput {
        state: new_state,
        commands: cmds,
    }
}

/// 语义事件分发（§4.5）：MoveCaret / InsertText / DeleteBackward / DeleteForward /
/// CommitClause / SelectRange。与 `reduce_key`（物理键）并列的语义路径。
/// Platform Adapter 把物理键译为语义事件后调用本分发。
///
/// Default MoveCaret disposition is Relocate (Supported). Prefer
/// [`reduce_semantic_with_editing_caps`] when platform CapabilitySnapshot is known.
pub fn reduce_semantic(state: &CompositionState, event: SemanticInputEvent) -> ReduceOutput {
    reduce_semantic_with_editing_caps(
        state,
        event,
        CompositionEditingCaps::supported(),
        decode_policy::CursorMoveConfig::ConsumeNoOp,
    )
}

/// Semantic reduce gated by §31B CompositionEditingCaps (pinyin rules).
pub fn reduce_semantic_with_editing_caps(
    state: &CompositionState,
    event: SemanticInputEvent,
    caps: CompositionEditingCaps,
    cursor_cfg: decode_policy::CursorMoveConfig,
) -> ReduceOutput {
    reduce_semantic_with_editing_caps_and_rules(
        state,
        event,
        caps,
        cursor_cfg,
        CompositionRules::Phonetic,
    )
}

/// Semantic reduce with explicit composition rules.
pub fn reduce_semantic_with_editing_caps_and_rules(
    state: &CompositionState,
    event: SemanticInputEvent,
    caps: CompositionEditingCaps,
    cursor_cfg: decode_policy::CursorMoveConfig,
    rules: CompositionRules,
) -> ReduceOutput {
    match event {
        SemanticInputEvent::MoveCaret { direction, .. } => {
            let disposition = decode_policy::cursor_move_disposition(caps, cursor_cfg);
            reduce_move_caret_with_disposition(state, direction, disposition)
        }
        SemanticInputEvent::InsertText { text } => {
            reduce_insert_text_with_rules(state, &text, rules)
        }
        SemanticInputEvent::DeleteBackward { .. } => reduce_delete_backward(state),
        SemanticInputEvent::DeleteForward { .. } => reduce_delete_forward(state),
        SemanticInputEvent::CommitClause { range } => reduce_commit_clause(state, range),
        SemanticInputEvent::SelectRange { start, end } => reduce_select_range(state, start, end),
    }
}

/// 语义候选选择（§4.5 SelectRange；I20 CandidateNavigating——改变选中槽位，G15.5 类）。
///
/// 冻结意图表：MoveCaret/SelectRange → IntentToken same · Revision same · CoreEpoch +1。
/// 仅记录候选槽位选区（绝对索引半开区间 [start,end)），不产生命令（纯交互态，不触达
/// CommitAnchor / 候选重排）；start==end 视为清除选区；空候选/越界 → 透传（不消费）。
pub fn reduce_select_range(state: &CompositionState, start: usize, end: usize) -> ReduceOutput {
    let len = state.candidates().len();
    if len == 0 || start > end || end > len {
        return ReduceOutput::state_only(state.clone());
    }
    let mut s = state.clone();
    s.candidate.set_candidate_selection(if start == end {
        None
    } else {
        Some((start, end))
    });
    s.epoch = state.epoch + 1;
    ReduceOutput::state_only(s)
}

/// REQ-2 FR-4：按**分词边界**移动光标（Ctrl/Alt + ←/→）。
///
/// 边界点集合 = `{0, 各音节末位, len}`（如 `ni'hao` → `{0, 2, 5}`）。Left 跳到
/// 左侧最近边界，Right 跳到右侧最近边界；已在边界则跨到再下一个，行为与逐字一致
/// 的「一步一动」。`syllable_lens` 由调用方用解码服务的音节切分给出；为空（切分
/// 失败）→ 退化为逐字符移动（FR-4 降级条款）。
pub fn reduce_move_caret_by_boundary(
    state: &CompositionState,
    direction: MoveDirection,
    disposition: decode_policy::CursorMoveDisposition,
) -> ReduceOutput {
    use decode_policy::CursorMoveDisposition as Disp;
    match disposition {
        Disp::PassThrough => return ReduceOutput::pass_through(state),
        Disp::NoOpConsumed => {
            if state.preedit.is_empty() {
                return ReduceOutput::state_only(state.clone());
            }
            let mut s = state.clone();
            s.epoch = state.epoch + 1;
            return ReduceOutput::state_only(s);
        }
        Disp::Relocate => {}
    }
    if state.preedit.is_empty() {
        return ReduceOutput::state_only(state.clone());
    }
    let len = state.preedit.len();
    let caret = state.caret.offset.min(len);
    // 边界信息不足（切分不出音节）→ FR-4 降级：逐字符。
    let raw = state.preedit_str();
    // 没改焦点时仍用第 1 条的读音。焦点换到别的全长词后，隔音跟那一条，不再退回第 1 条。
    let reading = match state.focused_candidate_index() {
        Some(0) | None => state.preferred_reading(),
        Some(_) => state.focused_reading(),
    };
    let Some(boundaries) = (if let Some(bounds) = state.focused_cut_char_bounds() {
        Some(bounds)
    } else {
        match state.focused_uncovered_cut(&raw) {
            Some(cut) => syllable_bounds_at_cut(&raw, cut),
            None => syllable_boundaries(&raw, reading),
        }
    }) else {
        return reduce_move_caret_with_disposition(state, direction, Disp::Relocate);
    };
    if boundaries.len() < 2 || *boundaries.last().unwrap() != len {
        return reduce_move_caret_with_disposition(state, direction, Disp::Relocate);
    }
    let target = match direction {
        MoveDirection::Left => boundaries
            .iter()
            .rev()
            .find(|b| **b < caret)
            .copied()
            .unwrap_or(0),
        MoveDirection::Right => boundaries
            .iter()
            .find(|b| **b > caret)
            .copied()
            .unwrap_or(len),
        // Home/End 与逐字同义；Up/Down 组合行内无多行语义。
        other => return reduce_move_caret_with_disposition(state, other, Disp::Relocate),
    };
    let mut new_state = state.clone();
    new_state.caret = CaretPosition::new(state.caret.coordinate_space, target.min(len));
    new_state.epoch = state.epoch + 1;
    ReduceOutput::state_only(new_state)
}

/// 音节边界（字符下标，含 0 与 len）。
///
/// 切分不出音节（`zzz` / 残键 `ceshiy` 等）→ 返回 `None`，调用方按 FR-4
/// 降级条款退化为逐字符移动——不在无音节信息时猜边界。
/// 焦点词只盖住前缀时，两段各自切分，切点本身是边界。
fn syllable_bounds_at_cut(preedit: &str, cut: usize) -> Option<Vec<usize>> {
    if !preedit.is_char_boundary(cut) || cut == 0 || cut >= preedit.len() {
        return None;
    }
    let total = preedit.chars().count();
    let trie = crate::foundation::syllables::build_syllable_trie();
    let mut out = vec![0usize];
    let mut acc = 0usize;
    for part in [&preedit[..cut], &preedit[cut..]] {
        let syllables = crate::foundation::syllables::split_syllables(&trie, part);
        if syllables.is_empty() {
            return None;
        }
        for syl in syllables {
            let n = syl.chars().count();
            if n == 0 {
                continue;
            }
            acc += n;
            if acc < total {
                out.push(acc);
            }
        }
    }
    out.push(total);
    out.dedup();
    Some(out)
}

fn syllable_boundaries(preedit: &str, reading: Option<&str>) -> Option<Vec<usize>> {
    let total = preedit.chars().count();
    if let Some(reading) = reading {
        if let Some(pieces) = crate::foundation::syllables::aligned_pieces(preedit, reading) {
            let mut out = vec![0usize];
            for (_, end) in pieces {
                if end > 0 && end < total {
                    out.push(end);
                }
            }
            out.push(total);
            out.dedup();
            return Some(out);
        }
    }
    let trie = crate::foundation::syllables::build_syllable_trie();
    let syllables = crate::foundation::syllables::split_syllables(&trie, preedit);
    if syllables.is_empty() {
        return None;
    }
    let mut out = vec![0usize];
    let mut acc = 0usize;
    for s in syllables {
        let n = s.chars().count();
        if n == 0 {
            continue;
        }
        acc += n;
        if acc >= total {
            break;
        }
        out.push(acc);
    }
    out.push(total);
    out.dedup();
    Some(out)
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    use crate::protocol::event::{CaretCoordinateSpace, KeyEvent, KeyModifiers, MoveGranularity};

    fn mk_preedit(text: &str) -> CompositionState {
        let mut s = CompositionState::new();
        s.preedit = text.chars().collect();
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, text.chars().count());
        s
    }

    fn mk_at(text: &str, caret: usize) -> CompositionState {
        let mut s = mk_preedit(text);
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, caret);
        s
    }

    fn mk_key(c: char) -> KeyEvent {
        KeyEvent {
            key_char: c,
            keyval: c as u32,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }
    }

    #[test]
    fn table_rules_insert_lowercase_and_ignore_z_and_selection_keys() {
        let mut profile = crate::protocol::TableProfile::default();
        profile.z_behavior = crate::protocol::config::ZBehavior::Passthrough;
        let rules = CompositionRules::Table(profile);
        let s1 = reduce_key_with_rules(&CompositionState::new(), mk_key('A'), rules);
        assert_eq!(s1.state.preedit_str(), "a");
        assert_eq!(s1.state.preedit_layout, PreeditLayout::Raw);
        let s2 = reduce_key_with_rules(&s1.state, mk_key('z'), rules);
        assert_eq!(s2.state.preedit_str(), "a");
        let s3 = reduce_key_with_rules(&s1.state, mk_key('\''), rules);
        assert_eq!(s3.state.preedit_str(), "a");
        let out = reduce_semantic_with_editing_caps_and_rules(
            &CompositionState::new(),
            SemanticInputEvent::InsertText {
                text: "A1z".to_string(),
            },
            CompositionEditingCaps::supported(),
            decode_policy::CursorMoveConfig::ConsumeNoOp,
            rules,
        );
        assert_eq!(out.state.preedit_str(), "a");
        assert_eq!(out.state.preedit_layout, PreeditLayout::Raw);
    }

    fn relocating() -> decode_policy::CursorMoveDisposition {
        decode_policy::CursorMoveDisposition::Relocate
    }

    /// REQ-2 AC-1：`ni|hao` 按左键 → `n|ihao`（逐字符），且不改 preedit 文本。
    #[test]
    fn req2_ac1_left_moves_one_char_inside_composition() {
        let s = mk_at("nihao", 2);
        let r = reduce_move_caret(&s, MoveDirection::Left);
        assert_eq!(r.state.caret.offset, 1);
        assert_eq!(r.state.preedit_str(), "nihao", "光标移动不改写组合文本");
    }

    /// REQ-2 AC-2：`ni|hao` 插 `x` → `nix|hao`，并在插入位置重算 preedit。
    #[test]
    fn req2_ac2_insert_in_middle_splices_preedit() {
        let s = mk_at("nihao", 2);
        let r = reduce_insert_text(&s, "x");
        assert_eq!(r.state.preedit_str(), "nixhao");
        assert_eq!(r.state.caret.offset, 3);
        assert_eq!(r.state.epoch, s.epoch + 1, "内容变更 → epoch 推进");
    }

    /// REQ-2 AC-3：`ni|hao` 退格 → `n|hao`（删 caret 前一个字符）。
    #[test]
    fn req2_ac3_backspace_deletes_char_before_caret() {
        let s = mk_at("nihao", 2);
        let r = reduce_delete_backward(&s);
        assert_eq!(r.state.preedit_str(), "nhao");
        assert_eq!(r.state.caret.offset, 1);
    }

    /// REQ-2 AC-3：物理 Backspace 键同样按 caret 删（不得 `pop_back` 串尾）。
    #[test]
    fn req2_ac3_physical_backspace_deletes_before_caret() {
        let s = mk_at("nihao", 2);
        let r = reduce_key(&s, mk_key('\u{0008}'));
        assert_eq!(r.state.preedit_str(), "nhao");
        assert_eq!(r.state.caret.offset, 1);
    }

    /// REQ-2 AC-3 补：Delete 删 caret 之后一个字符，且光标不动。
    #[test]
    fn req2_ac3b_delete_forward_removes_char_after_caret() {
        let s = mk_at("nihao", 2);
        let r = reduce_delete_forward(&s);
        // ni|hao → 删 caret 处的 'h' → "niao"，caret 仍在 2。
        assert_eq!(r.state.preedit_str(), "niao");
        assert_eq!(r.state.caret.offset, 2, "前删不移动光标");
    }

    /// REQ-2 AC-3 补：物理 Delete 键走前删。
    #[test]
    fn req2_ac3b_physical_delete_removes_after_caret() {
        let s = mk_at("nihao", 2);
        let r = reduce_key(&s, mk_key('\u{007f}'));
        assert_eq!(r.state.preedit_str(), "niao");
        assert_eq!(r.state.caret.offset, 2);
    }

    /// KP_Delete（keyval 仅）也应前删，即使 key_char 尚未译出。
    #[test]
    fn req2_kp_delete_keyval_deletes_after_caret() {
        let s = mk_at("nihao", 2);
        let ev = KeyEvent {
            key_char: '\0',
            keyval: 0xFF9F,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        };
        let r = reduce_key(&s, ev);
        assert_eq!(r.state.preedit_str(), "niao");
        assert_eq!(r.state.caret.offset, 2);
    }

    /// 逐字相位 Delete 不得再 `pop_back` 串尾。
    #[test]
    fn req2_per_char_delete_forwards_at_caret() {
        use crate::state::CandidateEntry;
        let mut s = mk_at("nihao", 2);
        s.remaining_syllables = vec!["ni".into(), "hao".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("你", 0, 0)]));
        assert!(s.is_per_char_selecting());
        let r = reduce_key(&s, mk_key('\u{007f}'));
        assert_eq!(r.state.preedit_str(), "niao", "ni|hao → 删 h");
        assert_eq!(r.state.caret.offset, 2);
        assert!(!r.state.is_per_char_selecting());
    }

    /// REQ-2 AC-4：`Ctrl+右` 从 `ni|hao` 跳到下一个分词边界 `nihao|`。
    #[test]
    fn req2_ac4_ctrl_right_jumps_to_next_clause_boundary() {
        let s = mk_at("nihao", 2);
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 5, "ni|hao → nihao|");
        assert_eq!(r.state.preedit_str(), "nihao");
    }

    #[test]
    fn ctrl_right_follows_slot0_reading_not_the_greedy_split() {
        use crate::state::CandidateEntry;
        let mut s = mk_at("hunan", 0);
        s.candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "湖南", 0, 0,
            )
            .with_reading("húnán")]));
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Right, relocating());
        assert_eq!(
            r.state.caret.offset, 2,
            "湖南的读音是 hu|nan，不是贪心的 hun|an"
        );
    }

    #[test]
    fn ctrl_right_on_a_prefix_candidate_stops_at_the_uncovered_cut() {
        use crate::state::CandidateEntry;
        let mut s = mk_at("danyuan", 0);
        s.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("单元", 0, 0)
                .with_consumed_end(7)
                .with_reading("dānyuán"),
            CandidateEntry::new("丹羽", 0, 1).with_consumed_end(5),
        ]));
        s.candidate.set_candidate_selection(Some((1, 2)));
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 3, "焦点在丹羽时，第一次停在 dan|yu");
        let r = reduce_move_caret_by_boundary(&r.state, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 5, "再跳停在未覆盖的 an 之前");
    }

    #[test]
    fn ctrl_right_follows_a_user_word_syllable_ends() {
        use crate::state::CandidateEntry;
        let mut s = mk_at("danyutan", 0);
        s.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("但愿谈", 0, 0)
                .with_consumed_end(8)
                .with_syllable_ends(vec![3, 5, 8]),
            CandidateEntry::new("但与它嗯", 0, 1)
                .with_consumed_end(8)
                .with_syllable_ends(vec![3, 5, 7, 8]),
        ]));
        s.candidate.set_candidate_selection(Some((1, 0)));
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 3);
        let r = reduce_move_caret_by_boundary(&r.state, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 5);
        let r = reduce_move_caret_by_boundary(&r.state, MoveDirection::Right, relocating());
        assert_eq!(r.state.caret.offset, 7, "停在它|嗯，而不是谈的 tan");
    }

    /// REQ-2 AC-4 补：`Ctrl+左` 从 `nihao|` 跳回上一个边界 `ni|hao`。
    #[test]
    fn req2_ac4b_ctrl_left_jumps_to_previous_clause_boundary() {
        let s = mk_at("nihao", 5);
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Left, relocating());
        assert_eq!(r.state.caret.offset, 2, "nihao| → ni|hao");
        assert_eq!(
            r.state.display_preedit_str(),
            "ni'hao",
            "预编辑按音节加 ' 分隔"
        );
        assert_eq!(
            r.state.display_caret_utf8_offset(),
            "ni'".len(),
            "Ctrl 落到分隔符后面的音节起点"
        );
    }

    /// REQ-2 FR-1：Home / End 跳组合串首 / 串尾。
    #[test]
    fn req2_home_end_jump_to_composition_edges() {
        let s = mk_at("nihao", 3);
        assert_eq!(
            reduce_move_caret(&s, MoveDirection::Home)
                .state
                .caret
                .offset,
            0
        );
        assert_eq!(
            reduce_move_caret(&s, MoveDirection::End).state.caret.offset,
            5
        );
    }

    /// REQ-2 FR-1：越界不穿透坐标空间（边界处继续按同一方向不越界）。
    #[test]
    fn req2_caret_does_not_overflow_edges() {
        let start = mk_at("nihao", 0);
        assert_eq!(
            reduce_move_caret(&start, MoveDirection::Left)
                .state
                .caret
                .offset,
            0
        );
        let end = mk_at("nihao", 5);
        assert_eq!(
            reduce_move_caret(&end, MoveDirection::Right)
                .state
                .caret
                .offset,
            5
        );
    }

    /// REQ-2 FR-4 降级：切分失败（非拼音串）→ 按字符移动，不 panic。
    #[test]
    fn req2_boundary_move_degrades_to_character() {
        let s = mk_at("zzz", 2);
        let r = reduce_move_caret_by_boundary(&s, MoveDirection::Left, relocating());
        assert_eq!(r.state.caret.offset, 1, "降级为逐字符");
        let r2 = reduce_move_caret_by_boundary(&s, MoveDirection::Right, relocating());
        assert_eq!(r2.state.caret.offset, 3, "降级为逐字符");
        assert_eq!(r2.state.preedit_str(), "zzz");
    }

    /// REQ-2 FR-3：删空 preedit → 结束组合（候选窗随之隐藏）。
    #[test]
    fn req2_backspace_to_empty_ends_composition() {
        let s = mk_at("n", 1);
        let r = reduce_delete_backward(&s);
        assert!(r.state.preedit.is_empty());
        assert!(r.state.caret.offset == 0);
    }

    #[test]
    fn caret_moves_and_clamps() {
        let s = mk_preedit("nihao");
        let r = reduce_move_caret(&s, MoveDirection::Left);
        assert_eq!(r.state.caret.offset, 4);
        assert_eq!(r.state.epoch, s.epoch + 1);

        let mut s0 = mk_preedit("nihao");
        s0.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 0);
        assert_eq!(
            reduce_move_caret(&s0, MoveDirection::Left)
                .state
                .caret
                .offset,
            0
        );
        assert_eq!(
            reduce_move_caret(&s, MoveDirection::Right)
                .state
                .caret
                .offset,
            5
        );
        assert_eq!(
            reduce_move_caret(&s, MoveDirection::Home)
                .state
                .caret
                .offset,
            0
        );
        assert_eq!(
            reduce_move_caret(&s, MoveDirection::End).state.caret.offset,
            5
        );
    }

    #[test]
    fn case_cursor_frozen_001_move_caret_no_melt() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        // CASE-CURSOR-FROZEN-001 / I20: CursorMove relocates caret only.
        let mut s = mk_preedit("kuaileni");
        s.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 4);
        s.accumulated_chars = vec!["快".into()];
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let before = s.segment_model.clone();
        let r = reduce_move_caret(&s, MoveDirection::Right);
        assert_eq!(r.state.caret.offset, 5);
        assert_eq!(r.state.segment_model, before);
        assert_eq!(r.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(r.state.accumulated_chars, vec!["快".to_string()]);
        assert_eq!(r.state.preedit_str(), "kuaileni");
        assert_eq!(
            r.state.revision, s.revision,
            "caret move must not advance revision"
        );
    }

    #[test]
    fn case_cap_001_cursor_noop_no_melt() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        let mut s = mk_preedit("kuaileni");
        s.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 4);
        s.accumulated_chars = vec!["快".into()];
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let before_caret = s.caret.offset;
        let before_model = s.segment_model.clone();
        let disp = decode_policy::cursor_move_disposition(
            CompositionEditingCaps::unsupported(),
            decode_policy::CursorMoveConfig::ConsumeNoOp,
        );
        let r = reduce_move_caret_with_disposition(&s, MoveDirection::Right, disp);
        assert_eq!(
            r.state.caret.offset, before_caret,
            "Unsupported → no relocate"
        );
        assert_eq!(
            r.state.segment_model, before_model,
            "NoOp must not melt Frozen"
        );
        assert_eq!(r.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(r.state.epoch, s.epoch + 1, "Consumed without melt");
    }

    #[test]
    fn case_cap_range_replace_gated() {
        use crate::protocol::segment::{Span, SpanSource};
        let mut s = mk_preedit("kuaileni");
        // Supported residual replace.
        let ok = reduce_range_replace(&s, 4, 8, "xx", CompositionEditingCaps::supported());
        assert_eq!(ok.state.preedit_str(), "kuaixx");
        assert_eq!(ok.state.revision, s.revision + 1);

        // Unsupported → no edit.
        let denied = reduce_range_replace(&s, 4, 8, "xx", CompositionEditingCaps::unsupported());
        assert_eq!(denied.state.preedit_str(), "kuaileni");
        assert_eq!(denied.state.revision, s.revision);

        // Intersect Frozen → denied.
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let frozen = reduce_range_replace(&s, 2, 6, "zz", CompositionEditingCaps::supported());
        assert_eq!(frozen.state.preedit_str(), "kuaileni");
    }

    #[test]
    fn insert_text_at_caret() {
        let s = mk_preedit("nihao");
        let r = reduce_insert_text(&s, "x");
        assert_eq!(r.state.preedit_str(), "nihaox");
        assert_eq!(r.state.caret.offset, 6);

        let mut s2 = mk_preedit("nihao");
        s2.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 2);
        let r2 = reduce_insert_text(&s2, "xy");
        assert_eq!(r2.state.preedit_str(), "nixyhao");
        assert_eq!(r2.state.caret.offset, 4);
    }

    /// 手动切分（piao → pi'ao）：caret 跨插入点重锚（§4.5 锚定语义不失效）
    #[test]
    fn split_syllable_reanchors_caret_to_split_point() {
        let mut s = mk_preedit("piao");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 3); // pia|o
        let r = reduce_split_syllable(&s, "pi'ao");
        assert_eq!(r.state.preedit_str(), "pi'ao");
        assert_eq!(
            r.state.caret.offset, 4,
            "pia|o → pi'a|o（切分点附近，非末尾）"
        );
    }

    #[test]
    fn split_syllable_tail_caret_stays_at_end() {
        let s = mk_preedit("piao"); // piao|（尾锚）
        let r = reduce_split_syllable(&s, "pi'ao");
        assert_eq!(r.state.caret.offset, 5);
    }

    /// REQ-2：caret=0 是**串首插入点**（不再是 legacy 尾锚）。
    /// 打字路径会持续维护 caret，因此首字符处的真插入必须插到开头。
    #[test]
    fn split_syllable_caret_at_start_keeps_caret_at_start() {
        let mut s = mk_preedit("piao");
        s.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 0);
        let r = reduce_split_syllable(&s, "pi'ao");
        assert_eq!(
            r.state.caret.offset, 0,
            "caret 在串首 → 插入点在其后 → 光标不动"
        );
    }

    #[test]
    fn split_syllable_caret_before_insertion_is_untouched() {
        let mut s = mk_preedit("piao");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 1); // p|iao
        let r = reduce_split_syllable(&s, "pi'ao");
        assert_eq!(r.state.caret.offset, 1, "插入点在光标后 → 光标不动");
    }

    /// §4.3 冻结表：SplitSyllable → InsertOrDelete → RevisionEffect::Increment
    /// （旧 Lattice / 异步结果对该组合失效，§2A.7）
    #[test]
    fn split_syllable_advances_revision_and_epoch() {
        let s = mk_preedit("piao");
        let r = reduce_split_syllable(&s, "pi'ao");
        assert_eq!(
            r.state.revision,
            s.revision + 1,
            "组合文本已改写 → CompositionRevision++"
        );
        assert_eq!(r.state.epoch, s.epoch + 1);
        assert_eq!(r.state.candidates().len(), 0);
        assert_eq!(r.state.char_candidates().len(), 0);
    }

    /// REQ-2 FR-2：插入位置 = caret（组合内真实插入点）。
    #[test]
    fn insert_text_at_start_prepends_without_tail_anchor() {
        let mut s = mk_preedit("nihao");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 0);
        let r = reduce_insert_text(&s, "x");
        assert_eq!(r.state.preedit_str(), "xnihao", "caret=0 → 插到串首");
        assert_eq!(r.state.caret.offset, 1);
        assert_eq!(r.state.mode, InputMode::Native);

        // 空 preedit + caret 0 → 直接插入（等价追加）
        let empty = CompositionState::new();
        let r2 = reduce_insert_text(&empty, "n");
        assert_eq!(r2.state.preedit_str(), "n");
        assert_eq!(r2.state.mode, InputMode::Native);
    }

    /// REQ-2 FR-2：中间插入（AC-2）——`ni|hao` 插 `x` → `nix|hao`。
    #[test]
    fn insert_text_in_middle_splices_at_caret() {
        let mut s = mk_preedit("nihao");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 2);
        let r = reduce_insert_text(&s, "x");
        assert_eq!(r.state.preedit_str(), "nixhao");
        assert_eq!(r.state.caret.offset, 3, "光标右移一位");
    }

    /// ★ D1：透传守卫——password / English / PerCharSelecting 不消费 InsertText
    #[test]
    fn insert_text_passthrough_guards() {
        let mut pw = mk_preedit("nihao");
        pw.password_mode = true;
        let r = reduce_insert_text(&pw, "x");
        assert_eq!(r.state.preedit_str(), "nihao");
        assert_eq!(r.state.epoch, pw.epoch, "password 态不消费");

        let mut en = mk_preedit("");
        en.mode = InputMode::Direct;
        let r2 = reduce_insert_text(&en, "x");
        assert_eq!(r2.state.preedit_str(), "");
        assert_eq!(r2.state.epoch, en.epoch, "English 态不消费");

        let mut pc = mk_preedit("");
        pc.mode = InputMode::Native;
        pc.remaining_syllables = vec!["hao".into()];
        let r3 = reduce_insert_text(&pc, "x");
        assert_eq!(r3.state.preedit_str(), "");
        assert_eq!(r3.state.epoch, pc.epoch, "PerCharSelecting 态不消费");
    }

    #[test]
    fn delete_backward_and_forward() {
        let s = mk_preedit("nihao");
        let r = reduce_delete_backward(&s);
        assert_eq!(r.state.preedit_str(), "niha");
        assert_eq!(r.state.caret.offset, 4);

        // 空 preedit 退格 → 透传（不吞）
        let empty = CompositionState::new();
        let r2 = reduce_delete_backward(&empty);
        assert!(r2.commands.is_empty());
        assert_eq!(r2.state.preedit.len(), 0);

        let mut s2 = mk_preedit("nihao");
        s2.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 2);
        let r3 = reduce_delete_backward(&s2);
        assert_eq!(r3.state.preedit_str(), "nhao", "caret=2 退格删 index1('i')");
        assert_eq!(r3.state.caret.offset, 1, "删除 index1，caret 重锚到 1");

        let mut s3 = mk_preedit("nihao");
        s3.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 1);
        let r4 = reduce_delete_forward(&s3);
        assert_eq!(r4.state.preedit_str(), "nhao");
        assert_eq!(r4.state.caret.offset, 1);
    }

    #[test]
    fn commit_clause_partial_commit_keeps_suffix() {
        let s = mk_preedit("nihao"); // 5 字符，caret=5
        let r = reduce_commit_clause(&s, CommitRange { start: 0, end: 2 });
        assert_eq!(r.state.preedit_str(), "hao", "提交 [0,2) 保留后缀");
        assert!(r
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "ni")));
        assert_eq!(r.state.revision, 1, "CompositionRevision++");
        assert_eq!(r.state.caret.offset, 3, "caret 重锚到剩余尾（5-2=3）");
        assert!(r.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    #[test]
    fn commit_clause_invalid_range_passthrough() {
        let s = mk_preedit("nihao");
        let r = reduce_commit_clause(&s, CommitRange { start: 0, end: 99 });
        assert!(r.commands.is_empty(), "越界不消费");
        assert_eq!(r.state.preedit_str(), "nihao");
    }

    #[test]
    fn semantic_dispatch_routes() {
        let s = mk_preedit("nihao");
        let r = reduce_semantic(
            &s,
            SemanticInputEvent::MoveCaret {
                direction: MoveDirection::Left,
                granularity: MoveGranularity::Character,
            },
        );
        assert_eq!(r.state.caret.offset, 4);

        let r2 = reduce_semantic(
            &s,
            SemanticInputEvent::CommitClause {
                range: CommitRange { start: 0, end: 3 },
            },
        );
        assert_eq!(r2.state.preedit_str(), "ao");

        // SelectRange（阶段 6）：记录候选选区 + epoch+1；意图/修订不变；无命令
        use crate::state::CandidateEntry;
        let s_with_cands = s.with_candidates(vec![
            CandidateEntry::new("你好", 1, 0),
            CandidateEntry::new("你", 1, 1),
            CandidateEntry::new("尼", 1, 2),
            CandidateEntry::new("泥", 1, 3),
        ]);
        let r3 = reduce_semantic(
            &s_with_cands,
            SemanticInputEvent::SelectRange { start: 1, end: 3 },
        );
        assert!(r3.commands.is_empty());
        assert_eq!(r3.state.preedit_str(), "nihao");
        assert_eq!(
            r3.state.candidate_selection(),
            Some((1, 3)),
            "选区记录 [1,3)"
        );
        assert_eq!(
            r3.state.revision, s_with_cands.revision,
            "SelectRange 不改变修订"
        );
        assert_eq!(r3.state.epoch, s_with_cands.epoch + 1, "冻结表 +1");

        // 空候选 / 越界 → 透传（不消费）
        let r4 = reduce_semantic(&s, SemanticInputEvent::SelectRange { start: 0, end: 1 });
        assert_eq!(r4.state.epoch, s.epoch, "空候选透传不消费");
        let r5 = reduce_semantic(
            &s_with_cands,
            SemanticInputEvent::SelectRange { start: 0, end: 9 },
        );
        assert_eq!(r5.state.epoch, s_with_cands.epoch, "越界透传不消费");

        // start==end → 清除选区
        let r6 = reduce_semantic(
            &s_with_cands,
            SemanticInputEvent::SelectRange { start: 0, end: 0 },
        );
        assert_eq!(r6.state.candidate_selection(), None, "空区间清除选区");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::{KeyEvent, KeyModifiers};
    use crate::state::CandidateEntry;

    #[test]
    fn keyval_to_candidate_index_only_1_to_5() {
        assert_eq!(keyval_to_candidate_index(0x0031), Some(0));
        assert_eq!(keyval_to_candidate_index(0x0035), Some(4));
        assert_eq!(keyval_to_candidate_index(0x0036), None);
        assert_eq!(keyval_to_candidate_index(0x0039), None);
        assert_eq!(keyval_to_candidate_index(0x0030), None);
        assert_eq!(keyval_to_candidate_index(0xFFB1), Some(0));
        assert_eq!(keyval_to_candidate_index(0xFFB5), Some(4));
        assert_eq!(keyval_to_candidate_index(0xFFB6), None);
        assert_eq!(keyval_to_candidate_index(0xFFB0), None);
    }

    #[test]
    fn digit_select_uses_grouped_display_order() {
        let mut state = CompositionState::new();
        state.preedit = "aihuabing".chars().collect();
        state.mode = InputMode::Native;
        state.candidate.set_page_size(5);
        state.sentence = "爱滑冰".to_string();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("爱滑冰", 1, 0)
                .with_consumed_end(9)
                .with_word_count(2)
                .with_multi_char_word(true),
            CandidateEntry::new("爱滑冰", 1, 1)
                .with_consumed_end(9)
                .with_word_count(2)
                .with_multi_char_word(true),
            CandidateEntry::new("唉滑冰", 1, 2)
                .with_consumed_end(9)
                .with_word_count(2)
                .with_multi_char_word(true),
        ]));
        assert_eq!(presentation_order_for_state(&state), vec![0, 2]);
        let out = reduce_key(
            &state,
            mk_key_full('2', 0x0032, KeyModifiers::none(), false),
        );
        assert!(out
            .commands
            .iter()
            .any(|command| matches!(command, Command::Commit(text) if text == "唉滑冰")));
    }

    #[test]
    fn keyval_to_suggestion_index_6_7_8_9_0() {
        assert_eq!(keyval_to_suggestion_index(0x0036), Some(0));
        assert_eq!(keyval_to_suggestion_index(0x0037), Some(1));
        assert_eq!(keyval_to_suggestion_index(0x0038), Some(2));
        assert_eq!(keyval_to_suggestion_index(0x0039), Some(3));
        assert_eq!(keyval_to_suggestion_index(0x0030), Some(4));
        assert_eq!(keyval_to_suggestion_index(0xFFB6), Some(0));
        assert_eq!(keyval_to_suggestion_index(0xFFB0), Some(4));
        assert_eq!(keyval_to_suggestion_index(0x0031), None);
        assert_eq!(keyval_to_suggestion_index(0x0035), None);
    }

    fn mk_key(c: char) -> KeyEvent {
        KeyEvent {
            key_char: c,
            keyval: c as u32,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }
    }

    fn mk_shift_key(c: char) -> KeyEvent {
        // ABI 热路径经 assemble_key 再进 reduce；测试对齐该归一化。
        crate::runtime::ingress::assemble_key(
            c,
            c as u32,
            0,
            KeyModifiers {
                shift: true,
                ..KeyModifiers::none()
            },
            false,
        )
    }

    fn mk_key_full(
        key_char: char,
        keyval: u32,
        modifiers: KeyModifiers,
        is_key_release: bool,
    ) -> KeyEvent {
        KeyEvent {
            key_char,
            keyval,
            key_code: 0,
            modifiers,
            is_key_release,
        }
    }

    #[test]
    fn caps_lock_revokes_preedit_without_commit_or_direct() {
        let mut s = CompositionState::new();
        s.preedit = "ni".chars().collect();
        s.mode = InputMode::Native;
        let out = reduce_key(&s, mk_key_full('\0', 0xFFE5, KeyModifiers::none(), false));
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.mode, InputMode::Native);
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
        assert!(!out.commands.iter().any(|c| matches!(c, Command::Commit(_))));
        assert!(!out
            .commands
            .iter()
            .any(|c| matches!(c, Command::SetInputMode { .. })));
    }

    #[test]
    fn caps_flush_commits_confirmed_prefix_and_drops_tail() {
        let mut s = CompositionState::new();
        s.mode = InputMode::Native;
        s.preedit = "nihaoshijie".chars().collect();
        s.accumulated_chars = vec!["你好".into()];
        s.sentence = "世界".into();

        let out = reduce_caps_flush(&s);
        assert!(out.state.preedit.is_empty());
        assert!(out.state.accumulated_chars.is_empty());
        assert_eq!(out.state.mode, InputMode::Native);

        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            vec!["你好"],
            "only the confirmed prefix is committed"
        );
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
        assert!(!out
            .commands
            .iter()
            .any(|c| matches!(c, Command::SetInputMode { .. })));
    }

    #[test]
    fn caps_flush_without_confirmed_prefix_only_clears() {
        let mut s = CompositionState::new();
        s.mode = InputMode::Native;
        s.preedit = "nihao".chars().collect();

        let out = reduce_caps_flush(&s);
        assert!(out.state.preedit.is_empty());
        assert!(!out.commands.iter().any(|c| matches!(c, Command::Commit(_))));
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    #[test]
    fn test_commit_emits_command() {
        let state = CompositionState::new();
        let s1 = reduce_key(&state, mk_key('h'));
        let s2 = reduce_key(&s1.state, mk_key('i'));
        let out = reduce_key(&s2.state, mk_key(' '));
        assert!(out.commands.iter().any(|c| matches!(c, Command::Commit(_))));
    }

    #[test]
    fn test_backspace_empty_preedit_forwards_key() {
        let state = CompositionState::new();
        let out = reduce_key(&state, mk_key('\u{0008}'));
        assert!(out
            .commands
            .iter()
            .any(|c| matches!(c, Command::ForwardKey(_))));
        assert_eq!(
            out.state.epoch, state.epoch,
            "INV-03: 空退格透传不写 CoreState"
        );
    }

    #[test]
    fn test_preedit_building() {
        let s1 = reduce_key(&CompositionState::new(), mk_key('h'));
        assert_eq!(s1.state.preedit_str(), "h");
        let s2 = reduce_key(&s1.state, mk_key('i'));
        assert_eq!(s2.state.preedit_str(), "hi");
    }

    #[test]
    fn test_backspace() {
        let s1 = reduce_key(&CompositionState::new(), mk_key('h'));
        let s2 = reduce_key(&s1.state, mk_key('i'));
        let s3 = reduce_key(&s2.state, mk_key('\u{0008}'));
        assert_eq!(s3.state.preedit_str(), "h");
    }

    #[test]
    fn test_backspace_to_empty_clears_ui() {
        use crate::protocol::event::CaretCoordinateSpace;
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "n".chars().collect();
        state.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 1);
        state.mode = InputMode::Native;
        state = state.with_candidates(vec![CandidateEntry::new("你", 1, 0)]);
        let out = reduce_key(&state, mk_key('\u{0008}'));
        assert!(out.state.preedit.is_empty(), "删空预编辑");
        assert!(out.state.candidates().is_empty(), "须清空候选，避免残窗");
        assert!(
            out.commands.iter().any(|c| matches!(c, Command::ClearUI)),
            "删空须 ClearUI 关闭候选框"
        );
    }

    #[test]
    fn test_commit_clears_preedit() {
        let s1 = reduce_key(&CompositionState::new(), mk_key('h'));
        let s2 = reduce_key(&s1.state, mk_key('i'));
        let s3 = reduce_key(&s2.state, mk_key(' '));
        assert!(s3.state.preedit.is_empty());
        assert_eq!(s3.state.context.len(), 1);
    }

    #[test]
    fn test_cancel_emits_clear_ui() {
        let out = reduce_cancel(&CompositionState::new());
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    #[test]
    fn test_cancel_keeps_direct_mode() {
        let mut state = CompositionState::new();
        state.mode = InputMode::Direct;
        state.preedit = "abc".chars().collect();
        let out = reduce_cancel(&state);
        assert!(out.state.preedit.is_empty());
        assert!(out.state.is_direct());
    }

    #[test]
    fn test_ctrl_c_cancels_composing() {
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        let out = reduce_key(
            &state,
            mk_key_full(
                'c',
                0x0063,
                KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::none()
                },
                false,
            ),
        );
        assert!(
            out.state.preedit.is_empty(),
            "组合态 Ctrl+C 应清空拼音（A9）"
        );
        assert_eq!(out.state.mode, InputMode::Native);
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    #[test]
    fn test_ctrl_c_idle_passthrough() {
        let state = CompositionState::new();
        let out = reduce_key(
            &state,
            mk_key_full(
                'c',
                0x0063,
                KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::none()
                },
                false,
            ),
        );
        assert!(
            out.commands.is_empty(),
            "空闲 Ctrl+C 应透传（系统复制，A9）"
        );
        assert!(out.state.preedit.is_empty());
    }

    /// D-21：FocusOut = Revoke——组合态失焦撤销组合（冻结表 FocusChange → revoke|reset|+1），
    /// 不产生 Commit（平台惯例不得覆盖协议语义）。
    #[test]
    fn test_focus_out_revokes_composition() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        state.epoch = 7;
        state.revision = 3;
        state = state.with_candidates(vec![CandidateEntry::new("你好", 1, 0)]);
        let out = reduce_focus_out(&state);
        assert!(out.state.preedit.is_empty(), "D-21：失焦应清空拼音");
        assert!(out.state.candidates().is_empty(), "D-21：失焦应清空候选");
        assert_eq!(out.state.mode, InputMode::Native, "D-21：失焦应退出组合态");
        assert_eq!(out.state.epoch, 8, "D-21：FocusChange 冻结表 +1");
        assert_eq!(out.state.revision, 0, "D-21：revoke → revision reset");
        assert_eq!(
            out.state.candidate_set_revision(),
            0,
            "D-21：revoke → 候选集代次 reset"
        );
        assert!(
            out.commands.iter().any(|c| matches!(c, Command::ClearUI)),
            "D-21：撤销应发 ClearUI"
        );
        assert!(
            !out.commands.iter().any(|c| matches!(c, Command::Commit(_))),
            "D-21：失焦不得产生 Commit（平台惯例不得覆盖协议语义）"
        );
    }

    #[test]
    fn case_int_esc_001_discard_frozen_learning_revoke() {
        use crate::foundation::decode_policy::{
            learning_effect_on_interrupt, InterruptRevokeKind, LearningEffect,
        };
        use crate::protocol::segment::{Span, SpanSource};
        use crate::state::CandidateEntry;
        // CASE-INT-ESC-001: Esc → Discard; Learning=Revoke; Frozen stack cleared.
        let mut state = CompositionState::new();
        state.preedit = "kuaileni".chars().collect();
        state.mode = InputMode::Native;
        state.accumulated_chars = vec!["快".into()];
        state.remaining_syllables = vec!["le".into(), "ni".into()];
        state
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        state.learning_raw_anchor = "kuaileni".into();
        state.segment_model = state
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let out = reduce_key(&state, mk_key('\u{001b}'));
        assert!(out.state.preedit.is_empty());
        assert!(out.state.accumulated_chars.is_empty());
        assert!(out.state.segment_model.constraints.is_empty());
        assert!(out.state.learning_raw_anchor.is_empty());
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::LearnWord { .. } | Command::Commit(_))),
            "Esc must not Stage/Commit, got {:?}",
            out.commands
        );
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
        assert_eq!(
            learning_effect_on_interrupt(InterruptRevokeKind::Esc),
            LearningEffect::Revoke
        );
    }

    #[test]
    fn case_int_focus_001_revoke_frozen_and_learning() {
        use crate::foundation::decode_policy::learning_effect_on_focus_out;
        use crate::foundation::decode_policy::LearningEffect;
        use crate::protocol::segment::{Span, SpanSource};
        use crate::state::CandidateEntry;
        // CASE-INT-FOCUS-001 / I14: FocusOut → Revoke; Learning=Revoke; no Staging.
        let mut state = CompositionState::new();
        state.preedit = "kuaileni".chars().collect();
        state.mode = InputMode::Native;
        state.accumulated_chars = vec!["快".into()];
        state.remaining_syllables = vec!["le".into(), "ni".into()];
        state
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        state.committed_clauses = vec!["测".into()];
        state.learning_raw_anchor = "ceshikuaileni".into();
        state.segment_model = state
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let out = reduce_focus_out(&state);
        assert!(out.state.preedit.is_empty());
        assert!(out.state.accumulated_chars.is_empty());
        assert!(out.state.remaining_syllables.is_empty());
        assert!(out.state.committed_clauses.is_empty());
        assert!(out.state.learning_raw_anchor.is_empty());
        assert!(
            out.state.segment_model.constraints.is_empty(),
            "Discard Frozen stack"
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::LearnWord { .. } | Command::Commit(_))),
            "No Staging / no Commit on FocusOut, got {:?}",
            out.commands
        );
        assert_eq!(learning_effect_on_focus_out(), LearningEffect::Revoke);
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    /// D-21：空闲态失焦——仅清 shift_pressed_alone + epoch+1，不发 ClearUI。
    #[test]
    fn test_focus_out_idle_resets_transient_only() {
        let mut state = CompositionState::new();
        state.shift_pressed_alone = true;
        state.epoch = 4;
        let out = reduce_focus_out(&state);
        assert!(
            !out.state.shift_pressed_alone,
            "空闲失焦应清 Shift 单击状态"
        );
        assert_eq!(out.state.epoch, 5, "FocusChange 冻结表 +1");
        assert!(out.commands.is_empty(), "空闲失焦不发 ClearUI");
    }

    #[test]
    fn test_symbol_implicit_commit() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![
            CandidateEntry::new("你好", 1, 0)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
            CandidateEntry::new("尼好", 1, 1),
        ]);
        let out = reduce_key(&state, mk_key(','));
        assert!(out.state.preedit.is_empty(), "A11：隐式提交后清空拼音");
        assert_eq!(out.state.mode, InputMode::Native);
        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            commits.len() >= 2 && commits[0] == "你好" && commits[1] == ",",
            "Host order: phrase then punct (I22), got {:?}",
            commits
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::ForwardKey(_))),
            "标点必须随 Commit 上屏，不得透传"
        );
    }

    #[test]
    fn case_int_punct_002_clause_keeps_residual() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "ceshiy".chars().collect();
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![CandidateEntry::new("测试", 1, 0)
            .with_consumed_end(5)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        let out = reduce_key(&state, mk_key(','));
        assert_eq!(out.state.preedit_str(), "y", "residual must remain");
        assert_eq!(out.state.committed_clauses, vec!["测试".to_string()]);
        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            commits.len() >= 2 && commits[0] == "测试" && commits[1] == ",",
            "got {:?}",
            commits
        );
    }

    #[test]
    fn per_char_first_slot_comma_implicit_commits_preedit() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.mode = InputMode::Native;
        state.remaining_syllables = vec!["ni".into()];
        state
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("你", 0, 0)
                .with_consumed_end(2)
                .with_word_count(1)]));
        assert!(state.is_per_char_selecting());
        let out = reduce_key(&state, mk_key(','));
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.is_per_char_selecting());
        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            commits.len() >= 2 && commits[0] == "你" && commits[1] == ",",
            "PerChar 相位标点须 Host 顺序 字+标点，got {:?}",
            commits
        );
    }

    #[test]
    fn per_char_uppercase_resumes_and_keeps_case() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "pi".chars().collect();
        state.mode = InputMode::Native;
        state.remaining_syllables = vec!["pi".into()];
        state
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("皮", 0, 0)]));
        assert!(state.is_per_char_selecting());
        let out = reduce_key(&state, mk_shift_key('A'));
        assert!(!out.state.is_per_char_selecting());
        assert_eq!(out.state.preedit_str(), "piA");
        assert!(out.commands.is_empty());
    }

    #[test]
    fn per_char_apostrophe_resumes_composition() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "pi".chars().collect();
        state.mode = InputMode::Native;
        state.remaining_syllables = vec!["pi".into()];
        state
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("皮", 0, 0)]));
        assert!(state.is_per_char_selecting());
        let out = reduce_key(&state, mk_key('\''));
        assert!(!out.state.is_per_char_selecting());
        assert_eq!(out.state.preedit_str(), "pi'");
        assert!(out.commands.is_empty());
    }

    #[test]
    fn test_symbol_idle_passthrough() {
        let out = reduce_key(&CompositionState::new(), mk_key(','));
        assert!(out.commands.is_empty(), "A11：空闲标点透传（普通文本）");
        assert_eq!(out.state.epoch, 0, "INV-03: 空闲标点透传不写 CoreState");
    }

    fn commits_of(out: &ReduceOutput) -> Vec<&str> {
        out.commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn composing_backslash_commits_candidate_then_symbol() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let state =
            state.with_candidates(vec![CandidateEntry::new("你", 1, 0).with_consumed_end(2)]);
        let out = reduce_key(&state, mk_key('\\'));
        assert_eq!(commits_of(&out), vec!["你", "\\"]);
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.mode, InputMode::Native);
    }

    #[test]
    fn composing_slash_commits_phrase_then_halfwidth_slash() {
        // Native 不做 URL/路径内容猜测：`/` 是标点边界（先上屏焦点候选，再输出半角 `/`）。
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let state =
            state.with_candidates(vec![CandidateEntry::new("你", 1, 0).with_consumed_end(2)]);
        let out = reduce_key(&state, mk_key('/'));
        assert_eq!(commits_of(&out), vec!["你", "/"]);
        assert!(out.state.preedit.is_empty());
    }

    #[test]
    fn composing_keypad_operators_commit_phrase_then_symbol() {
        // 小键盘 + * / . − ：即使 key_char 未译出，也必须先提交组合再输出符号，
        // 禁止透传导致符号跑到组合文字前面；KP_Subtract ≠ 主键盘翻页 `-`。
        use crate::runtime::keyval::{
            XK_KP_ADD, XK_KP_DECIMAL, XK_KP_DIVIDE, XK_KP_MULTIPLY, XK_KP_SUBTRACT,
        };
        let cases = [
            (XK_KP_ADD, '+'),
            (XK_KP_MULTIPLY, '*'),
            (XK_KP_DIVIDE, '/'),
            (XK_KP_DECIMAL, '.'),
            (XK_KP_SUBTRACT, '-'),
        ];
        for (keyval, ch) in cases {
            let mut state = CompositionState::new();
            state.preedit = "ni".chars().collect();
            state.caret = caret_at_end(&state);
            state.mode = InputMode::Native;
            let state =
                state.with_candidates(vec![CandidateEntry::new("你", 1, 0).with_consumed_end(2)]);
            let event = ProtocolKey {
                key_char: '\0',
                keyval,
                key_code: keyval,
                modifiers: KeyModifiers::none(),
                is_key_release: false,
            };
            let out = reduce_key(&state, event);
            assert_eq!(
                commits_of(&out),
                vec!["你", &ch.to_string()[..]],
                "KP 0x{keyval:X} 应先上屏候选再输出 '{ch}'"
            );
            assert!(out.state.preedit.is_empty());
            assert!(
                !out.commands
                    .iter()
                    .any(|c| matches!(c, Command::ForwardKey(_))),
                "KP 运算符不得透传宿主"
            );
        }
    }

    #[test]
    fn hash_backtick_colon_are_punct_boundaries_not_url_entry() {
        for ch in ['#', '`', ':'] {
            let mut state = CompositionState::new();
            state.preedit = "ni".chars().collect();
            state.caret = caret_at_end(&state);
            state.mode = InputMode::Native;
            let state =
                state.with_candidates(vec![CandidateEntry::new("你", 1, 0).with_consumed_end(2)]);
            let out = reduce_key(&state, mk_key(ch));
            assert_eq!(commits_of(&out), vec!["你", &ch.to_string()[..]]);
            assert!(out.state.preedit.is_empty());
        }
    }

    #[test]
    fn drive_letter_backslash_is_punct_boundary() {
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![CandidateEntry::new("你好", 1, 0)]);
        let out = reduce_key(&state, mk_key('\\'));
        assert_eq!(commits_of(&out), vec!["你好", "\\"]);
    }

    #[test]
    fn idle_slash_passthrough() {
        let out = reduce_key(&CompositionState::new(), mk_key('/'));
        assert!(out.commands.is_empty());
        assert_eq!(out.state.epoch, 0);
    }

    #[test]
    fn composing_apostrophe_still_separates_syllables() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let out = reduce_key(&state, mk_key('\''));
        assert_eq!(out.state.preedit_str(), "ni'");
        assert!(out.commands.is_empty());
    }

    #[test]
    fn us_qwerty_shift_maps_digit_row_not_letters() {
        assert_eq!(us_qwerty_shift_char('2'), Some('@'));
        assert_eq!(us_qwerty_shift_char('1'), Some('!'));
        assert_eq!(us_qwerty_shift_char('a'), None);
        assert_eq!(us_qwerty_shift_char('@'), None);
    }

    #[test]
    fn test_shift_digit_idle_commits_at() {
        let out = reduce_key(&CompositionState::new(), mk_shift_key('2'));
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "@")),
            "Shift 吞噬后必须由 IME 提交 @"
        );
        assert!(!out
            .commands
            .iter()
            .any(|c| matches!(c, Command::ForwardKey(_))));
    }

    #[test]
    fn test_at_sign_idle_commits() {
        let out = reduce_key(&CompositionState::new(), mk_key('@'));
        assert!(out
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "@")));
    }

    fn preedit_state(raw: &str) -> CompositionState {
        let mut state = CompositionState::new();
        state.preedit = raw.chars().collect();
        state.caret = CaretPosition::new(state.caret.coordinate_space, state.preedit.len());
        state.mode = InputMode::Native;
        state
    }

    #[test]
    fn test_shift_digit_composing_at_is_punct_boundary() {
        use crate::state::CandidateEntry;
        // Native 不做邮箱内容猜测：组合中 `@` 先上屏候选，再输出 `@`。
        let state = preedit_state("nihao").with_candidates(vec![CandidateEntry::new("你好", 1, 0)]);
        let out = reduce_key(&state, mk_shift_key('2'));
        assert_eq!(commits_of(&out), vec!["你好", "@"]);
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.mode, InputMode::Native);
    }

    #[test]
    fn test_plain_dot_stays_chinese_period() {
        use crate::state::CandidateEntry;
        let state = preedit_state("nihao").with_candidates(vec![CandidateEntry::new("你好", 1, 0)]);
        let out = reduce_key(&state, mk_key('.'));
        assert_eq!(commits_of(&out), vec!["你好", "."]);
    }

    #[test]
    fn test_www_dot_is_punct_boundary_not_url_entry() {
        use crate::state::CandidateEntry;
        let state = preedit_state("www").with_candidates(vec![CandidateEntry::new("www", 1, 0)]);
        let out = reduce_key(&state, mk_key('.'));
        assert_eq!(commits_of(&out), vec!["www", "."]);
        assert!(out.state.preedit.is_empty());
    }

    #[test]
    fn test_shift_letter_opens_latin_word() {
        let out = reduce_key(&CompositionState::new(), mk_shift_key('s'));
        assert_eq!(out.state.preedit_str(), "S");
        assert!(out.state.is_latin_word());
        assert_eq!(out.state.mode, InputMode::Native);
        assert!(out.commands.is_empty());
        let mut state = out.state;
        for ch in ['h', 'i', 'f', 't'] {
            state = reduce_key(&state, mk_key(ch)).state;
        }
        assert_eq!(state.preedit_str(), "Shift");
        assert!(state.is_latin_word());
        assert_eq!(state.mode, InputMode::Native);
    }

    #[test]
    fn test_shift_held_appends_uppercase() {
        let mut state = reduce_key(&CompositionState::new(), mk_shift_key('c')).state;
        state = reduce_key(&state, mk_shift_key('p')).state;
        state = reduce_key(&state, mk_shift_key('u')).state;
        assert_eq!(state.preedit_str(), "CPU");
        assert!(state.is_latin_word());
    }

    #[test]
    fn test_latin_word_digit_appends_when_raw_only() {
        let state = reduce_key(&CompositionState::new(), mk_shift_key('h')).state;
        let out = reduce_key(&state, mk_key('2'));
        assert_eq!(out.state.preedit_str(), "H2");
        assert!(out.commands.is_empty());
    }

    #[test]
    fn test_latin_word_space_commits_focused_and_enter_commits_raw() {
        let mut state = CompositionState::new();
        state.preedit = "Agu".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("A股", 1, 0).with_consumed_end(3),
            CandidateEntry::new("Agu", 1, 1).with_consumed_end(3),
        ]));
        let space = reduce_key(&state, mk_key(' '));
        assert!(space
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "A股")));
        assert!(space.state.preedit.is_empty());
        assert_eq!(space.state.mode, InputMode::Native);
        let enter = reduce_key(&state, mk_key('\n'));
        assert!(enter
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "Agu")));
        let digit = reduce_key(&state, mk_key('2'));
        assert!(digit
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "Agu")));
    }

    #[test]
    fn test_latin_word_punct_commits_focused_then_punct() {
        let mut state = CompositionState::new();
        state.preedit = "Shift".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "Shift", 1, 0,
            )
            .with_consumed_end(5)]));
        let out = reduce_key(&state, mk_key(','));
        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(commits, vec!["Shift", ","]);
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.mode, InputMode::Native);
    }

    #[test]
    fn uppercase_keysym_without_shift_is_lowercase() {
        let mut state = CompositionState::new();
        state.mode = InputMode::Native;
        let out = reduce_key(&state, mk_key('A'));
        assert_eq!(out.state.preedit_str(), "a");
    }

    #[test]
    fn test_shift_letter_inside_pinyin_keeps_case() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let out = reduce_key(&state, mk_shift_key('a'));
        assert_eq!(out.state.preedit_str(), "niA");
        assert!(out.commands.is_empty(), "Shift+字母不得提交或切模式");
        assert_eq!(out.state.mode, InputMode::Native);
    }

    #[test]
    fn enter_commits_pinyin_raw_with_case() {
        let mut state = CompositionState::new();
        state.preedit = "fenxiAI".chars().collect();
        state.caret = caret_at_end(&state);
        state.mode = InputMode::Native;
        let out = reduce_key(&state, mk_key('\n'));
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "fenxiAI")),
            "Enter 必须上屏保留大小写的原文"
        );
        assert!(out.state.preedit.is_empty());
    }

    #[test]
    fn test_digit_overflow_consumes_noop() {
        // Composition Key Ownership：组合中越界数字 Consume + No-op，
        // 不 ForwardKey、不提交、不改写组合。
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit.push_back('q');
        state.mode = InputMode::Native;
        let state = state
            .with_candidates(vec![
                CandidateEntry::new("词1", 1, 0),
                CandidateEntry::new("词2", 1, 1),
            ])
            .with_epoch(5);
        let out = reduce_key(
            &state,
            mk_key_full('5', 0x0035, KeyModifiers::none(), false),
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::ForwardKey(_))),
            "越界数字不得透传宿主: {:?}",
            out.commands
        );
        assert!(
            !out.commands.iter().any(|c| matches!(c, Command::Commit(_))),
            "越界数字不得隐式提交首选"
        );
        assert_eq!(out.state.preedit_str(), "q");
        assert_eq!(out.state.candidates().len(), 2);
        assert_eq!(out.state.epoch, 5, "INV-03: Consume+No-op 不写 CoreState");
    }

    #[test]
    fn test_digit_zero_miss_consumes_noop() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "gaoxing".chars().collect();
        state.mode = InputMode::Native;
        state.candidate.set_page_size(5);
        let state = state.with_candidates(
            (0..5)
                .map(|i| CandidateEntry::new(format!("候{i}"), 1, i))
                .collect(),
        );
        let out = reduce_key(
            &state,
            mk_key_full('6', 0x0036, KeyModifiers::none(), false),
        );
        assert!(out.commands.is_empty());
        assert_eq!(out.state.preedit_str(), "gaoxing");
        let out0 = reduce_key(
            &state,
            mk_key_full('0', 0x0030, KeyModifiers::none(), false),
        );
        assert!(out0.commands.is_empty());
        assert_eq!(out0.state.preedit_str(), "gaoxing");
    }

    #[test]
    fn test_digit_selects_current_page_first_item() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit.push_back('q');
        state.mode = InputMode::Native;
        state.candidate.set_page_size(2);
        let state = state.with_candidates(
            (0..5)
                .map(|i| CandidateEntry::new(format!("词{i}"), 1, i))
                .collect(),
        );
        let paged = state.with_page(1);
        assert_eq!(paged.current_page(), 1);
        assert_eq!(paged.candidate_selection(), Some((2, 3)));
        let out = reduce_key(&paged, mk_key('1'));
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "词2")),
            "翻页后数字 1 应提交当前页第一项"
        );
        let two = reduce_key(&paged, mk_key('2'));
        assert!(
            two.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "词3")),
            "翻页后数字 2 应提交当前页第二项"
        );
    }

    #[test]
    fn case_long_sentence_digit_select_prefix_retains_residual() {
        use crate::state::CandidateEntry;
        let raw = "jiangsushengkunshanshiyushanzheng";
        let mut state = CompositionState::new();
        state.preedit = raw.chars().collect();
        state.mode = InputMode::Native;
        state.candidate.set_page_size(7);
        let state = state.with_candidates(vec![
            CandidateEntry::new("江苏省昆山市玉山镇", 1, 0)
                .with_consumed_end(raw.len())
                .with_word_count(3)
                .with_multi_char_word(true),
            CandidateEntry::new("江苏省", 1, 1)
                .with_consumed_end(12) // "jiangsusheng" 12 bytes
                .with_word_count(1)
                .with_multi_char_word(true),
            CandidateEntry::new("江苏", 1, 2)
                .with_consumed_end(7) // "jiangsu" 7 bytes
                .with_word_count(1)
                .with_multi_char_word(true),
        ]);

        // 用户按数字键 2 选前缀短语 "江苏省"
        let out = reduce_key(&state, mk_key('2'));

        // 1. Path B (FrozenSpan)：不上屏宿主
        assert!(out.commands.is_empty(), "FrozenSpan 不向宿主发送提前提交");

        // 2. 冻结词存入 accumulated_chars
        assert_eq!(out.state.accumulated_chars, vec!["江苏省".to_string()]);
        // 3. segment_model 记录 [0, 12) 为 Frozen
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(out.state.segment_model.mode_at(11), Some(SpanMode::Frozen));
        assert_eq!(out.state.segment_model.mode_at(12), None);

        // 4. 残部拼音 kunshanshiyushanzheng 完整保留
        assert_eq!(&out.state.preedit_str()[12..], "kunshanshiyushanzheng");
        assert_eq!(out.state.mode, InputMode::Native);

        // 5. learning 锚点保持完整原始输入
        assert_eq!(out.state.learning_raw_anchor, raw);
    }

    #[test]
    fn case_long_sentence_residual_backspace_consumes_pinyin_without_host_op() {
        use crate::state::CandidateEntry;
        let raw = "jiangsushengkunshanshiyushanzheng";
        let mut state = CompositionState::new();
        state.preedit = raw.chars().collect();
        state.mode = InputMode::Native;
        state.candidate.set_page_size(7);
        let state = state.with_candidates(vec![CandidateEntry::new("江苏省", 1, 1)
            .with_consumed_end(12)
            .with_word_count(1)
            .with_multi_char_word(true)]);

        // 选前缀词 "江苏省"
        let out = reduce_key(&state, mk_key('1'));
        assert_eq!(out.state.accumulated_chars, vec!["江苏省".to_string()]);
        assert_eq!(&out.state.preedit_str()[12..], "kunshanshiyushanzheng");

        // 在残部拼音上按 Backspace
        let bs_out = reduce_key(&out.state, mk_key('\u{0008}'));

        // 1. 残部拼音尾部被删除 1 个字符 (kunshanshiyushanzheng -> kunshanshiyushanzhen)
        assert_eq!(&bs_out.state.preedit_str()[12..], "kunshanshiyushanzhen");
        // 2. 严禁向宿主发送伪退格或任何清屏指令
        assert!(
            bs_out.commands.is_empty(),
            "残部退格仅消费内部拼音，不得向 Host 发送按键"
        );
        // 3. accumulated_chars 完好无损
        assert_eq!(bs_out.state.accumulated_chars, vec!["江苏省".to_string()]);
    }

    #[test]
    fn case_long_sentence_token_select_prefix_retains_residual() {
        use crate::foundation::token::OpaqueToken;
        use crate::state::CandidateEntry;
        let raw = "jiangsushengkunshanshiyushanzheng";
        let mut state = CompositionState::new();
        state.preedit = raw.chars().collect();
        state.mode = InputMode::Native;
        state.epoch = 10;
        let state = state.with_candidates(vec![CandidateEntry::new("江苏省", 1, 0)
            .with_consumed_end(12)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        let token = OpaqueToken::from_index(0, 1, 10);
        let out = reduce_select(&state, token, 10);

        // 1. Path B (FrozenSpan)：不上屏宿主
        assert!(out.commands.is_empty(), "FrozenSpan 不向宿主发送提前提交");

        // 2. 冻结词存入 accumulated_chars
        assert_eq!(out.state.accumulated_chars, vec!["江苏省".to_string()]);
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        // 3. 残部拼音完整保留
        assert_eq!(&out.state.preedit_str()[12..], "kunshanshiyushanzheng");
        // 4. learning 锚点保持完整原始输入
        assert_eq!(out.state.learning_raw_anchor, raw);
    }

    #[test]
    fn case_int_enter_001_fullphrase_verbatim_raw_preedit() {
        use crate::state::CandidateEntry;
        // Enter：上屏原始 preedit，不选槽 0「你好」。
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![
            CandidateEntry::new("你好", 1, 0)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
            CandidateEntry::new("拟好", 1, 1)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
        ]);
        let out = reduce_key(&state, mk_key('\n'));
        assert!(out.state.preedit.is_empty());
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "nihao")),
            "Enter must Commit raw preedit, got {:?}",
            out.commands
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "你好")),
            "Enter must not convert to slot-0"
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::LearnWord { .. })),
            "Enter verbatim must not LearnWord"
        );
        assert_eq!(
            out.commands
                .iter()
                .filter(|c| matches!(c, Command::Commit(_)))
                .count(),
            1
        );
    }

    #[test]
    fn case_int_punct_001_fullphrase_host_order() {
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![CandidateEntry::new("你好", 1, 0)
            .with_consumed_end(5)
            .with_word_count(1)
            .with_multi_char_word(true)]);
        let out = reduce_key(&state, mk_key(','));
        let commits: Vec<&str> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            vec!["你好", ","],
            "CASE-INT-PUNCT-001 Host order chinese then punct"
        );
        assert!(out.state.preedit.is_empty());
    }

    #[test]
    fn case_selection_number_sa_then_auth_final() {
        use crate::foundation::decode_policy::{
            decision_after_number_selection, space_action, CommitAuthorization, DecisionAction,
        };
        use crate::foundation::syllables::build_syllable_trie;
        use crate::state::CandidateEntry;
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = InputMode::Native;
        let state = state.with_candidates(vec![
            CandidateEntry::new("你好", 1, 0)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
            CandidateEntry::new("拟好", 1, 1)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
        ]);
        let out = reduce_key(&state, mk_key('2'));
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "拟好")),
            "Number(2) selects second candidate"
        );
        let t = build_syllable_trie();
        let act = space_action(&t, "nihao", "拟好", 5, 1, true, false, false);
        assert_eq!(
            decision_after_number_selection(act),
            (
                DecisionAction::SelectionActivate,
                CommitAuthorization::Final
            )
        );
    }

    #[test]
    fn english_keys_are_forwarded_including_enter() {
        let mut en = CompositionState::new();
        en.mode = InputMode::Direct;
        let letter = reduce_key(&en, mk_key('a'));
        assert!(
            letter
                .commands
                .iter()
                .any(|c| matches!(c, Command::ForwardKey(_))),
            "英文态字母必须 ForwardKey"
        );
        assert_eq!(letter.state.mode, InputMode::Direct);
        assert_eq!(
            letter.state.epoch, en.epoch,
            "INV-03: English pass-through 不写 CoreState"
        );

        let enter = reduce_key(&en, mk_key_full('\r', 0xFF0D, KeyModifiers::none(), false));
        assert!(
            enter
                .commands
                .iter()
                .any(|c| matches!(c, Command::ForwardKey(_))),
            "英文 Enter 透传宿主，不 Commit 换行"
        );
        assert!(!enter
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(_))));
        assert_eq!(enter.state.epoch, en.epoch);
    }

    #[test]
    fn case_mode_switch_away_commits_preedit() {
        use crate::foundation::decode_policy::{
            learning_effect_on_interrupt, InterruptRevokeKind, LearningEffect,
        };
        let mut s = CompositionState::new();
        s.preedit = "ni".chars().collect();
        s.mode = InputMode::Native;
        s.revision = 2;
        let out = reduce_toggle_mode(&s);
        assert_eq!(out.state.mode, InputMode::Direct);
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.revision, 0, "ModeSwitch revoke resets revision");
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "ni")),
            "ModeSwitch away must Commit preedit, got {:?}",
            out.commands
        );
        assert!(out
            .commands
            .iter()
            .any(|c| matches!(c, Command::SetInputMode { is_direct: true })));
        assert_eq!(
            learning_effect_on_interrupt(InterruptRevokeKind::ModeSwitchAway),
            LearningEffect::Revoke
        );

        let back = reduce_toggle_mode(&out.state);
        assert_eq!(back.state.mode, InputMode::Native);
        assert!(back
            .commands
            .iter()
            .any(|c| matches!(c, Command::SetInputMode { is_direct: false })));
    }

    /// Native→Direct 切模式时，即使有活跃候选，也只提交 raw preedit（用户意在输入英文），
    /// 不提交候选文本（放弃中文转换）。
    #[test]
    fn case_mode_switch_away_commits_raw_preedit_not_candidate() {
        let mut s = CompositionState::new();
        s.preedit = "nihao".chars().collect();
        s.mode = InputMode::Native;
        let s = s.with_candidates(vec![CandidateEntry::new("你好", 1, 0)]);
        let out = reduce_toggle_mode(&s);
        assert_eq!(out.state.mode, InputMode::Direct);
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "nihao")),
            "ModeSwitch away must Commit combined raw preedit (no syllable sep), got {:?}",
            out.commands
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "你好")),
            "ModeSwitch away must NOT commit the candidate, got {:?}",
            out.commands
        );
    }

    fn per_char_nihaoku() -> CompositionState {
        let mut s = CompositionState::new();
        s.preedit = "nihaoku".chars().collect();
        s.remaining_syllables = vec!["ni".into(), "hao".into(), "ku".into()];
        s.candidate.set_char_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你", 0, 0),
            CandidateEntry::new("泥", 0, 1),
        ]));
        s
    }

    /// CASE-PERCHAR-002: PerChar Space → Freeze; Host=None; Learning=None.
    #[test]
    fn case_perchar_002_space_freezes_no_host_no_learn() {
        use crate::foundation::decode_policy::{
            commit_authorization_from_space, decision_action_from_space,
            learning_effect_from_space, CommitAuthorization, DecisionAction, LearningEffect,
            SpaceAction,
        };
        use crate::protocol::segment::SpanMode;

        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.mode = InputMode::Native;
        s.remaining_syllables = vec!["kuai".into(), "le".into(), "ni".into()];
        s.candidate.set_char_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("快", 0, 0),
            CandidateEntry::new("块", 0, 1),
        ]));
        s.learning_raw_anchor = "kuaileni".into();

        let out = reduce_key(&s, mk_key(' '));
        assert_eq!(out.state.accumulated_chars, vec!["快".to_string()]);
        assert_eq!(
            out.state.remaining_syllables,
            vec!["le".to_string(), "ni".to_string()]
        );
        assert_eq!(out.state.preedit_str(), "kuaileni", "Freeze keeps Raw");
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert!(
            !out.commands.iter().any(|c| matches!(c, Command::Commit(_))),
            "CASE-PERCHAR-002 Host must be None, got {:?}",
            out.commands
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::LearnWord { .. })),
            "CASE-PERCHAR-002 Learning must be None (no Staging)"
        );
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { accumulated, remaining }
                if accumulated == &["快".to_string()]
                    && remaining == &["le".to_string(), "ni".to_string()]
        )));

        let act = SpaceAction::EnterPerCharFreeze;
        assert_eq!(
            commit_authorization_from_space(act),
            CommitAuthorization::FreezeOnly
        );
        assert_eq!(decision_action_from_space(act), DecisionAction::Freeze);
        assert_eq!(learning_effect_from_space(act), LearningEffect::None);
    }

    /// CASE-PERCHAR-003: Backspace Unfreeze restores Char bucket (§29 residual-first).
    #[test]
    fn case_perchar_003_backspace_unfreezes_restores_bucket() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};

        // Residual after Frozen → first BS edits residual (Editable Target).
        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.mode = InputMode::Native;
        s.accumulated_chars = vec!["快".into()];
        s.remaining_syllables = vec!["le".into(), "ni".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        let edit = reduce_key(&s, mk_key('\u{0008}'));
        assert_eq!(edit.state.preedit_str(), "kuailen");
        assert_eq!(edit.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(edit.state.accumulated_chars, vec!["快".to_string()]);

        // No residual beyond frozen end → Unfreeze restores prior slot syllables.
        let mut boundary = edit.state;
        boundary.preedit = "kuai".chars().collect(); // frozen span 0..4 covers all
        boundary.remaining_syllables = vec!["le".into(), "ni".into()];
        boundary
            .candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        let out = reduce_key(&boundary, mk_key('\u{0008}'));
        assert!(
            out.state.accumulated_chars.is_empty(),
            "Unfreeze clears accumulated"
        );
        assert_eq!(
            out.state.remaining_syllables,
            vec!["kuai".to_string(), "le".to_string(), "ni".to_string()],
            "Restore syllable stack via lattice_restore_key path"
        );
        assert_eq!(out.state.segment_model.mode_at(0), None);
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { remaining, .. }
                if remaining
                    == &[
                        "kuai".to_string(),
                        "le".to_string(),
                        "ni".to_string()
                    ]
        )));
        assert!(
            !out.commands.iter().any(|c| matches!(c, Command::Commit(_))),
            "Unfreeze Host=None"
        );
    }

    /// CASE-PERCHAR-004: three freezes → FinalCommit assembled; Learn once.
    #[test]
    fn case_perchar_004_three_freezes_finalize_learn_once() {
        use crate::protocol::segment::{Span, SpanSource};

        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.mode = InputMode::Native;
        s.remaining_syllables = vec!["kuai".into(), "le".into(), "ni".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("快", 0, 0)]));
        s.learning_raw_anchor = "kuaileni".into();

        let f1 = reduce_key(&s, mk_key('1'));
        assert_eq!(f1.state.accumulated_chars, vec!["快".to_string()]);
        assert!(!f1
            .commands
            .iter()
            .any(|c| matches!(c, Command::LearnWord { .. } | Command::Commit(_))));

        let mut s2 = f1.state;
        s2.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        let f2 = reduce_key(&s2, mk_key('1'));
        assert_eq!(
            f2.state.accumulated_chars,
            vec!["快".to_string(), "了".to_string()]
        );
        assert!(!f2
            .commands
            .iter()
            .any(|c| matches!(c, Command::LearnWord { .. } | Command::Commit(_))));

        let mut s3 = f2.state;
        s3.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("你", 0, 0)]));
        // Ensure last freeze still has a span to lock (optional if remaining empties on choose).
        if s3.segment_model.constraints.is_empty() {
            s3.segment_model = s3
                .segment_model
                .freeze(Span::new(0, 4), SpanSource::UserSelection);
        }
        let out = reduce_key(&s3, mk_key('1'));
        assert!(out.state.preedit.is_empty());
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "快了你")),
            "FinalCommit assembled, got {:?}",
            out.commands
        );
        let learns: Vec<_> = out
            .commands
            .iter()
            .filter(|c| matches!(c, Command::LearnWord { .. }))
            .collect();
        assert_eq!(learns.len(), 1, "Learning Finalize once, got {learns:?}");
        assert!(matches!(
            &learns[0],
            Command::LearnWord { pinyin, text }
                if pinyin == "kuaileni" && text == "快了你"
        ));
    }

    #[test]
    fn per_char_selects_leftmost_syllable_and_freezes_span() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        let s = per_char_nihaoku();
        let out = reduce_key(&s, mk_key('1'));
        assert_eq!(out.state.accumulated_chars, vec!["你"]);
        assert_eq!(out.state.remaining_syllables, vec!["hao", "ku"]);
        assert_eq!(out.state.preedit_str(), "nihaoku");
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(out.state.segment_model.mode_at(1), Some(SpanMode::Frozen));
        assert_eq!(out.state.segment_model.mode_at(2), None);
        assert_eq!(
            out.state.segment_model.constraints[0].source,
            SpanSource::UserSelection
        );
        assert_eq!(out.state.segment_model.constraints[0].span, Span::new(0, 2));
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { remaining, .. } if remaining == &["hao".to_string(), "ku".to_string()]
        )));
    }

    #[test]
    fn per_char_space_selects_first_candidate() {
        let s = per_char_nihaoku();
        let out = reduce_key(&s, mk_key(' '));
        assert_eq!(out.state.accumulated_chars, vec!["你"]);
        assert_eq!(out.state.remaining_syllables, vec!["hao", "ku"]);
    }

    #[test]
    fn per_char_space_and_digit_use_current_page_offset() {
        let mut s = CompositionState::new();
        s.preedit = "ao".chars().collect();
        s.remaining_syllables = vec!["ao".into()];
        s.candidate.set_page_size(2);
        s.candidate.set_current_page(1);
        s.candidate.set_char_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("袄", 0, 0),
            CandidateEntry::new("奥", 0, 1),
            CandidateEntry::new("澳", 0, 2),
            CandidateEntry::new("傲", 0, 3),
        ]));
        let by_space = reduce_key(&s, mk_key(' '));
        assert!(by_space
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "澳")));
        let by_digit = reduce_key(&s, mk_key('2'));
        assert!(by_digit
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "傲")));
    }

    #[test]
    fn per_char_last_syllable_commits_and_learns() {
        let mut s = CompositionState::new();
        s.preedit = "nihaoku".chars().collect();
        s.accumulated_chars = vec!["你".into(), "好".into()];
        s.remaining_syllables = vec!["ku".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("酷", 0, 0)]));
        let out = reduce_key(&s, mk_key('1'));
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.is_per_char_selecting());
        assert!(out
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "你好酷")));
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::LearnWord { pinyin, text } if pinyin == "nihaoku" && text == "你好酷"
        )));
    }

    #[test]
    fn per_char_backspace_unfreezes_last_span() {
        use crate::protocol::segment::{Span, SpanSource};
        let mut s = per_char_nihaoku();
        s.accumulated_chars = vec!["你".into()];
        s.remaining_syllables = vec!["hao".into(), "ku".into()];
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 2), SpanSource::UserSelection);
        // No residual beyond frozen end (preedit len == frozen.end) → Unfreeze.
        s.preedit = "ni".chars().collect();
        let out = reduce_key(&s, mk_key('\u{0008}'));
        assert_eq!(out.state.accumulated_chars.len(), 0);
        assert_eq!(out.state.remaining_syllables, vec!["ni", "hao", "ku"]);
        assert_eq!(out.state.segment_model.mode_at(0), None);
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { remaining, .. } if remaining == &["ni".to_string(), "hao".to_string(), "ku".to_string()]
        )));
    }

    /// 含分隔符 `'` 的 preedit（pi'ao / xi'an）：Span 以 preedit 字符区间为准，
    /// 剩余队列内部的分隔符不得使 start 偏移（回归：字节/字符长度混算）。
    #[test]
    fn per_char_choose_span_aligns_across_apostrophe_split() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "pi'ao".chars().collect();
        s.remaining_syllables = vec!["pi".into(), "ao".into()];
        s.candidate.set_char_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("皮", 0, 0),
            CandidateEntry::new("披", 0, 1),
        ]));
        let out = reduce_key(&s, mk_key('1'));
        assert_eq!(out.state.accumulated_chars, vec!["皮"]);
        assert_eq!(
            out.state.segment_model.constraints[0].span,
            Span::new(0, 2),
            "首音节 pi 的 span 必须对齐 [0,2)，不得被 `'` 顶偏"
        );
        assert_eq!(
            out.state.segment_model.constraints[0].source,
            SpanSource::UserSelection
        );
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert_eq!(
            out.state.segment_model.mode_at(2),
            None,
            "`'` / ao 区间不得被首 span 覆盖"
        );
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { remaining, .. } if remaining == &["ao".to_string()]
        )));
    }

    /// 选中段音节时 span 不含其前导 `'`：`pi'ao'ni` 的 ao 区间是 [3,5)，
    /// backspace 反推（preedit[span]）才能得到 "ao" 而非 "'ao"。
    #[test]
    fn per_char_choose_second_syllable_span_excludes_leading_separator() {
        use crate::protocol::segment::{Span, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "pi'ao'ni".chars().collect();
        s.accumulated_chars = vec!["皮".into()];
        s.remaining_syllables = vec!["ao".into(), "ni".into()];
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 2), SpanSource::UserSelection);
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("奥", 0, 0)]));
        let out = reduce_key(&s, mk_key('1'));
        assert_eq!(out.state.accumulated_chars, vec!["皮", "奥"]);
        let frozen: Vec<_> = out
            .state
            .segment_model
            .constraints
            .iter()
            .filter(|c| c.span == Span::new(3, 5))
            .collect();
        assert_eq!(
            frozen.len(),
            1,
            "第二音节 ao 的 span 必须是 [3,5)（不含前导 `'`），got {:?}",
            out.state
                .segment_model
                .constraints
                .iter()
                .map(|c| c.span)
                .collect::<Vec<_>>()
        );
        // backspace 反推依赖 preedit[span] == 音节文本
        let syl: String = s.preedit.iter().skip(3).take(2).collect();
        assert_eq!(syl, "ao");
        assert!(out.commands.iter().any(|c| matches!(
            c,
            Command::NextPerChar { remaining, .. } if remaining == &["ni".to_string()]
        )));
    }

    #[test]
    fn case_bs_editable_target_before_unfreeze() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        // [快]leni — residual after frozen span; Backspace edits residual first.
        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.mode = InputMode::Native;
        s.accumulated_chars = vec!["快".into()];
        s.remaining_syllables = vec!["le".into(), "ni".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        assert_eq!(s.segment_model.mode_at(0), Some(SpanMode::Frozen));
        let out = reduce_key(&s, mk_key('\u{0008}'));
        assert_eq!(out.state.preedit_str(), "kuailen");
        assert_eq!(out.state.accumulated_chars, vec!["快".to_string()]);
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        assert!(out.state.remaining_syllables.is_empty());
        assert!(!out
            .commands
            .iter()
            .any(|c| matches!(c, Command::NextPerChar { .. })));
    }

    #[test]
    fn case_enter_per_char_commits_raw_not_assembled() {
        // 逐字态 Enter：放弃转换，上屏 raw preedit，不隐式选「你」、不组「快了你」。
        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.mode = InputMode::Native;
        s.accumulated_chars = vec!["快".into(), "了".into()];
        s.remaining_syllables = vec!["ni".into()];
        s.candidate.set_char_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你", 0, 0),
            CandidateEntry::new("呢", 0, 1),
        ]));
        s.segment_model = s.segment_model.freeze(
            crate::protocol::segment::Span::new(0, 4),
            crate::protocol::segment::SpanSource::UserSelection,
        );
        let out = reduce_key(&s, mk_key('\n'));
        assert!(out.state.preedit.is_empty());
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "kuaileni")),
            "Enter must Commit raw preedit, got {:?}",
            out.commands
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t.contains('快') || t.contains('你'))),
            "Enter must not assemble converted chars"
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::LearnWord { .. } | Command::NextPerChar { .. })),
            "Enter verbatim: no LearnWord / NextPerChar"
        );
    }

    #[test]
    fn case_invalid_state_001_committed_not_frozen_reversible() {
        // I8 / CASE-INVALID-STATE-001: Host-committed clause text is not
        // FrozenSpan-reversible via Backspace Unfreeze.
        let mut s = CompositionState::new();
        s.preedit = "y".chars().collect();
        s.mode = InputMode::Native;
        s.committed_clauses = vec!["测试".into()];
        s.learning_raw_anchor = "ceshiy".into();
        let out = reduce_key(&s, mk_key('\u{0008}'));
        assert!(
            out.state.accumulated_chars.is_empty(),
            "committed clause must not reappear as Frozen/accumulated"
        );
        assert!(
            out.state.segment_model.constraints.is_empty(),
            "must not invent FrozenSpan from Host-committed text"
        );
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, Command::NextPerChar { .. } | Command::Commit(_))),
            "Backspace must not Unfreeze or re-Commit Host clauses, got {:?}",
            out.commands
        );

        // Editable residual longer than one char: clauses survive; only residual shrinks.
        let mut s2 = CompositionState::new();
        s2.preedit = "ye".chars().collect();
        s2.mode = InputMode::Native;
        s2.committed_clauses = vec!["测试".into()];
        s2.caret.offset = 2;
        let out2 = reduce_key(&s2, mk_key('\u{0008}'));
        assert_eq!(out2.state.committed_clauses, vec!["测试".to_string()]);
        assert_eq!(out2.state.preedit_str(), "y");
        assert!(out2.state.accumulated_chars.is_empty());
    }

    /// CASE-RAW-001 Host effect: Space on RawPassThrough "y" → Commit(["y"]).
    #[test]
    fn case_raw_001_y_verbatim_host_commit() {
        use crate::foundation::decode_policy::{
            commit_authorization_from_space, learning_effect_from_space, space_action,
            CommitAuthorization, LearningEffect, SpaceAction,
        };
        use crate::foundation::syllables::build_syllable_trie;

        let mut s = CompositionState::new();
        s.preedit = "y".chars().collect();
        s.mode = InputMode::Native;
        // Full invalidation: no Han candidates — Slot falls back to raw ASCII.
        s.candidate.set_candidates(std::sync::Arc::new([]));
        s.learning_raw_anchor = "y".into();

        let trie = build_syllable_trie();
        let act = space_action(&trie, "y", "y", 1, 0, false, false, false);
        assert_eq!(act, SpaceAction::CommitRawAscii);
        assert_eq!(
            commit_authorization_from_space(act),
            CommitAuthorization::Verbatim
        );
        assert_eq!(learning_effect_from_space(act), LearningEffect::Finalize);

        let out = reduce_key(&s, mk_key(' '));
        assert!(
            out.state.preedit.is_empty(),
            "VerbatimCommit clears Composition"
        );
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "y")),
            "CASE-RAW-001 Host=[\"y\"], got {:?}",
            out.commands
        );
    }

    #[test]
    fn per_char_esc_clears_composition() {
        let s = per_char_nihaoku();
        let out = reduce_key(&s, mk_key('\u{001b}'));
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.is_per_char_selecting());
        assert!(out.commands.iter().any(|c| matches!(c, Command::ClearUI)));
    }

    /// PerCharFirstSlot（如 `pia`）无已锁字时，退格须删除预编辑末字符，
    /// 不得只清 remaining 导致投影立刻再入逐字、退格卡死。
    #[test]
    fn per_char_first_slot_backspace_deletes_preedit_char() {
        let mut s = CompositionState::new();
        s.preedit = "pia".chars().collect();
        s.mode = InputMode::Native;
        s.remaining_syllables = vec!["pi".into(), "a".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("皮", 0, 0)]));
        assert!(s.accumulated_chars.is_empty());
        assert!(s.is_per_char_selecting());
        let out = reduce_key(&s, mk_key('\u{0008}'));
        assert_eq!(out.state.preedit_str(), "pi");
        assert!(out.state.remaining_syllables.is_empty());
        assert!(out.state.char_candidates().is_empty());
        assert!(!out.state.is_per_char_selecting());
        let out2 = reduce_key(&out.state, mk_key('\u{0008}'));
        assert_eq!(out2.state.preedit_str(), "p");
    }

    #[test]
    fn per_char_letter_resumes_pinyin() {
        let mut s = CompositionState::new();
        s.preedit = "niha".chars().collect();
        s.remaining_syllables = vec!["ni".into(), "ha".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("你", 0, 0)]));
        assert!(s.is_per_char_selecting());
        let out = reduce_key(&s, mk_key('o'));
        assert!(!out.state.is_per_char_selecting());
        assert_eq!(out.state.preedit_str(), "nihao");
        assert!(out.state.remaining_syllables.is_empty());
        assert!(out.commands.is_empty());
    }

    #[test]
    fn frozen_append_keeps_spans_and_commit_absorbs() {
        use crate::protocol::segment::{Span, SpanMode, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "kuaileni".chars().collect();
        s.accumulated_chars = vec!["快".into()];
        s.remaining_syllables = vec!["le".into(), "ni".into()];
        s.candidate
            .set_char_candidates(std::sync::Arc::from(vec![CandidateEntry::new("了", 0, 0)]));
        s.segment_model = s
            .segment_model
            .freeze(Span::new(0, 4), SpanSource::UserSelection);
        // Append letter → exit per-char choose, keep frozen + accumulated.
        let out = reduce_key(&s, mk_key('a'));
        assert!(!out.state.is_per_char_selecting());
        assert_eq!(out.state.accumulated_chars, vec!["快"]);
        assert_eq!(out.state.preedit_str(), "kuailenia");
        assert_eq!(out.state.segment_model.mode_at(0), Some(SpanMode::Frozen));
        // Suffix absorbed as FullPhrase candidate → one host Commit.
        let mut absorbed = out.state;
        absorbed
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "乐趣", 0, 0,
            )]));
        absorbed.remaining_syllables.clear();
        absorbed
            .candidate
            .set_char_candidates(std::sync::Arc::new([]));
        let committed = reduce_key(&absorbed, mk_key(' '));
        assert!(committed
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "快乐趣")));
        assert!(committed
            .commands
            .iter()
            .any(|c| matches!(c, Command::LearnWord { text, .. } if text == "快乐趣")));
    }

    #[test]
    fn space_commits_sentence_or_freezes_the_segment() {
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.sentence = "你好".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你好", 0, 0)
                .with_consumed_end(5)
                .with_word_count(1),
            CandidateEntry::new("你号", 0, 1)
                .with_consumed_end(5)
                .with_word_count(1),
        ]));
        let full = reduce_commit(&state);
        assert!(full
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "你好")));

        state.candidate.set_candidate_selection(Some((1, 2)));
        let alt = reduce_commit(&state);
        assert!(alt
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "你号")));

        state.candidate.set_candidate_selection(None);
        state.segment_adjusted = true;
        state.segment_end = 2;
        state.segment_surface = "你".into();
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new("你", 0, 0)
                .with_consumed_end(2)
                .with_word_count(1)]));
        let frozen = reduce_commit(&state);
        assert!(frozen.commands.is_empty());
        assert_eq!(frozen.state.accumulated_chars, vec!["你".to_string()]);
        assert_eq!(frozen.state.preedit_str(), "nihao");

        let mut next = frozen.state;
        next.sentence = "好".into();
        let rest = reduce_commit(&next);
        assert!(rest
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "你好")));
    }

    #[test]
    fn space_on_a_short_candidate_freezes_that_text() {
        let mut state = CompositionState::new();
        state.preedit = "danyuan".chars().collect();
        state.sentence = "单元".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("单元", 0, 0)
                .with_consumed_end(7)
                .with_word_count(1),
            CandidateEntry::new("丹羽", 0, 1)
                .with_consumed_end(5)
                .with_word_count(1),
        ]));
        state.candidate.set_candidate_selection(Some((1, 2)));
        let out = reduce_commit(&state);
        assert!(
            !out.commands.iter().any(|c| matches!(c, Command::Commit(_))),
            "短候选仍有闭合残部时只冻结，不上屏: {:?}",
            out.commands
        );
        assert_eq!(out.state.accumulated_chars, vec!["丹羽".to_string()]);
        assert_eq!(out.state.preedit_str(), "danyuan");
    }

    #[test]
    fn freeze_returns_focus_to_the_first_candidate() {
        let mut state = CompositionState::new();
        state.preedit = "nihaoshijie".chars().collect();
        state.revision = 4;
        state.committed_clauses = vec!["前文".into()];
        state.sentence = "你好世界".into();
        state.segment_end = "nihao".len();
        state.segment_surface = "你好".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你好", 1, 0).with_consumed_end("nihao".len()),
            CandidateEntry::new("你号", 1, 1).with_consumed_end("nihao".len()),
        ]));
        state.candidate.set_candidate_selection(Some((1, 2)));
        let frozen = reduce_commit(&state);
        assert!(frozen.commands.is_empty());
        assert_eq!(frozen.state.accumulated_chars, vec!["你号".to_string()]);
        assert_eq!(frozen.state.candidate_selection(), None);
        assert_eq!(frozen.state.revision, 4);
        assert_eq!(frozen.state.committed_clauses, vec!["前文".to_string()]);
        assert!(!frozen.state.commits_composition_sentence());

        let mut next = frozen.state;
        next.sentence = "世界".into();
        assert!(next.commits_composition_sentence());
        let rest = reduce_commit(&next);
        assert!(rest
            .commands
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "你号世界")));
    }

    #[test]
    fn space_on_a_suffix_homophone_commits_the_rest() {
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut state = CompositionState::new();
        state.preedit = "nihaoshijie".chars().collect();
        state.accumulated_chars = vec!["你好".into()];
        state.segment_model =
            SegmentModel::new().freeze(Span::new(0, 5), SpanSource::UserSelection);
        state.sentence = "世界".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("世界", 1, 0)
                .with_consumed_end("shijie".len())
                .with_word_count(1),
            CandidateEntry::new("视界", 1, 1)
                .with_consumed_end("shijie".len())
                .with_word_count(1),
        ]));
        state.candidate.set_candidate_selection(Some((1, 2)));
        let out = reduce_commit(&state);
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, Command::Commit(t) if t == "你好视界")),
            "got {:?}",
            out.commands
        );
        assert!(out.state.preedit.is_empty());
    }

    #[test]
    fn digit_after_frozen_prefix_emits_clause_commit_for_scheduler() {
        // Reducer 只发出 CommitClause 宿主文本并清空组合；残部 `y` 的 reinstate
        // 由 Scheduler::commit_clause_span 与 click/Space 同幅完成（见
        // digit_and_click_commit_clause_share_lifecycle）。
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut state = CompositionState::new();
        state.preedit = "nihaoshijiey".chars().collect();
        state.accumulated_chars = vec!["你好".into()];
        state.segment_model =
            SegmentModel::new().freeze(Span::new(0, 5), SpanSource::UserSelection);
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "世界", 1, 0,
            )
            .with_consumed_end("shijie".len())
            .with_word_count(1)]));
        let out = reduce_key(&state, mk_key('1'));
        assert_eq!(commit_texts(&out), vec!["你好世界"]);
        assert!(out.state.preedit.is_empty());
        assert!(out.state.accumulated_chars.is_empty());
    }

    fn commit_texts(out: &ReduceOutput) -> Vec<&str> {
        out.commands
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn punct_commits_the_shown_sentence() {
        let mut state = CompositionState::new();
        state.preedit = "nihaoshijie".chars().collect();
        state.sentence = "你好世界".into();
        state.segment_end = "nihao".len();
        state.segment_surface = "你好".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("你好", 1, 0).with_consumed_end("nihao".len()),
            CandidateEntry::new("你号", 1, 1).with_consumed_end("nihao".len()),
        ]));
        let out = reduce_key(&state, mk_key(','));
        assert_eq!(commit_texts(&out), vec!["你好世界", ","]);
        assert!(out.state.preedit.is_empty());

        state.candidate.set_candidate_selection(Some((1, 2)));
        let alt = reduce_key(&state, mk_key(','));
        assert_eq!(commit_texts(&alt), vec!["你号世界", ","]);
        assert!(alt.state.preedit.is_empty());
    }

    #[test]
    fn digit_one_freezes_the_first_word_of_a_sentence() {
        use crate::protocol::segment::{SpanMode, SpanSource};
        let mut state = CompositionState::new();
        state.preedit = "nihaoshijie".chars().collect();
        state.sentence = "你好世界".into();
        state.segment_end = "nihao".len();
        state.segment_surface = "你好".into();
        state
            .candidate
            .set_candidates(std::sync::Arc::from(vec![CandidateEntry::new(
                "你好", 1, 0,
            )
            .with_consumed_end("nihao".len())
            .with_word_count(1)]));
        let out = reduce_key(&state, mk_key('1'));
        assert!(commit_texts(&out).is_empty());
        assert_eq!(out.state.accumulated_chars, vec!["你好".to_string()]);
        assert_eq!(out.state.preedit_str(), "nihaoshijie");
        let frozen_end = out
            .state
            .segment_model
            .constraints
            .iter()
            .filter(|c| c.mode == SpanMode::Frozen && c.source == SpanSource::UserSelection)
            .map(|c| c.span.end)
            .max();
        assert_eq!(frozen_end, Some("nihao".len()));
        assert_eq!(out.state.sentence, "世界");
    }

    #[test]
    fn selecting_jiangsu_keeps_the_rest_of_the_sentence() {
        let mut state = CompositionState::new();
        state.preedit = "jiangsushengkunshanshi".chars().collect();
        state.sentence = "江苏省昆山市".into();
        state.candidate.set_candidates(std::sync::Arc::from(vec![
            CandidateEntry::new("江苏省昆山市", 1, 0)
                .with_consumed_end("jiangsushengkunshanshi".len())
                .with_word_count(2),
            CandidateEntry::new("江苏", 1, 1)
                .with_consumed_end("jiangsu".len())
                .with_word_count(1),
        ]));
        state.candidate.set_candidate_selection(Some((1, 2)));
        let out = reduce_key(&state, mk_key('2'));
        assert!(commit_texts(&out).is_empty());
        assert_eq!(out.state.accumulated_chars, vec!["江苏".to_string()]);
        assert_eq!(out.state.sentence, "省昆山市");
    }
}
