//! Fold a raw continuation model string into one `ContinuationTerminal`.
//!
//! Pure text rules (echo strip, punctuation width, spacing). No I/O, no cloud.

use crate::protocol::epoch::ContinuationRequestId;
use crate::protocol::stage::ContinuationTerminal;

/// RFC R1：把一个完整续写结果折叠成唯一终态。
///
/// provider 应返回纯增量 delta。若误带回 `context` 前缀或尾部回声，剥离后保留
/// 增量，而不是整条判 Failed（模型偶发回声全文）。`following` 用于去掉与光标后文
/// 重复的尾巴。英文/代码续写还要保留必要的前导空格和缩进，否则 `fox` + `jumps`
/// 会被粘成 `foxjumps`。
pub fn continuation_terminal_for(
    request_id: ContinuationRequestId,
    context: &str,
    following: &str,
    latest: String,
    cancelled: bool,
) -> ContinuationTerminal {
    if cancelled {
        return ContinuationTerminal::Cancelled { request_id };
    }
    let body = latest.trim_end();
    if body.trim().is_empty() {
        return ContinuationTerminal::Empty { request_id };
    }
    let (leading, mut rest) = split_leading_indent(body);
    // 只保留空格/制表符缩进；其它前导空白（换行等）不得进入 hold。
    if rest.starts_with(|c: char| c.is_whitespace()) {
        rest = rest.trim_start().to_string();
    }
    let ctx = context.trim_end();
    if !ctx.is_empty() && rest.starts_with(ctx) {
        rest = rest[ctx.len()..].trim_start().to_string();
        rest = rest
            .trim_start_matches(is_separator)
            .trim_start()
            .to_string();
    }
    rest = strip_repeated_suffix(rest, ctx);
    rest = strip_context_boundary_duplicate(ctx, &rest);
    rest = strip_following_overlap(&rest, following);
    if rest.trim().is_empty() {
        return ContinuationTerminal::Empty { request_id };
    }
    let delta = normalize_punctuation_style(ctx, apply_context_spacing(ctx, &leading, &rest));
    if delta.trim().is_empty() {
        return ContinuationTerminal::Empty { request_id };
    }
    ContinuationTerminal::Succeeded { request_id, delta }
}

fn is_separator(c: char) -> bool {
    matches!(
        c,
        '-' | '—' | '–' | '→' | '>' | ':' | '：' | '、' | ',' | '，' | ' ' | '\t'
    )
}

/// 模型偶尔会把前文最后 3～24 字当作续写开头（尾部回声）。只剥掉长匹配，
/// 或剥掉以句读/空格结尾的短匹配，避免误伤「天气真好」里的「天气」。
fn strip_repeated_suffix(delta: String, context: &str) -> String {
    let ctx_chars: Vec<char> = context.chars().collect();
    let delta_chars: Vec<char> = delta.chars().collect();
    let max = ctx_chars.len().min(delta_chars.len()).min(24);
    if max < 3 {
        return delta;
    }
    let ctx_last = *ctx_chars.last().expect("non-empty context");
    let boundary = matches!(
        ctx_last,
        '。' | '！'
            | '？'
            | '；'
            | '：'
            | '，'
            | '、'
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | ','
            | '\n'
            | ' '
    );
    for n in (3..=max).rev() {
        if delta_chars[..n] == ctx_chars[ctx_chars.len() - n..] {
            if !boundary && n < 8 {
                continue;
            }
            let rest: String = delta_chars[n..].iter().collect();
            return rest
                .trim_start_matches(is_separator)
                .trim_start()
                .to_string();
        }
    }
    delta
}

fn split_leading_indent(s: &str) -> (String, String) {
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == ' ' || ch == '\t' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    (s[..end].to_string(), s[end..].to_string())
}

/// 去掉与光标前最后一个标点/左引号/左括号重复的开头。
fn strip_context_boundary_duplicate(context: &str, delta: &str) -> String {
    let Some(last) = context.trim_end().chars().last() else {
        return delta.to_string();
    };
    if !matches!(
        last,
        '。' | '！'
            | '？'
            | '；'
            | '：'
            | '，'
            | '、'
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | ','
            | '“'
            | '”'
            | '"'
            | '‘'
            | '’'
            | '「'
            | '」'
            | '『'
            | '』'
            | '（'
            | '('
            | '【'
            | '['
    ) {
        return delta.to_string();
    }
    if delta.starts_with(last) && delta.chars().count() > 1 {
        return delta[last.len_utf8()..].trim_start().to_string();
    }
    delta.to_string()
}

/// 去掉与光标后文开头重复的尾巴，避免插入后出现「风险。风险很高」。
/// 英文/代码要求重叠前是词边界，避免把 `hotdog` 的 `dog` 误删。
fn strip_following_overlap(delta: &str, following: &str) -> String {
    let delta_chars: Vec<char> = delta.chars().collect();
    let following_chars: Vec<char> = following.trim_start().chars().collect();
    let max = delta_chars.len().min(following_chars.len()).min(8);
    if max < 2 {
        return delta.to_string();
    }
    for n in (2..=max).rev() {
        if delta_chars[delta_chars.len() - n..] == following_chars[..n] {
            let first = following_chars[0];
            let prev = delta_chars
                .len()
                .checked_sub(n + 1)
                .map(|idx| delta_chars[idx]);
            if first.is_ascii_alphanumeric() && prev.is_some_and(|c| c.is_ascii_alphanumeric()) {
                continue;
            }
            let rest: String = delta_chars[..delta_chars.len() - n].iter().collect();
            return rest.trim_end().to_string();
        }
    }
    delta.to_string()
}

/// 只统一续写首尾标点的全/半角，跟随前文标点风格；代码上下文不改。
/// 不改内部标点，避免破坏 URL、版本号、代码表达式。
fn normalize_punctuation_style(context: &str, delta: String) -> String {
    if delta.is_empty() || looks_like_code(context) || looks_like_code(&delta) {
        return delta;
    }
    let (full, ascii) = punctuation_style_counts(context);
    if full == ascii || full + ascii == 0 {
        return delta;
    }
    let has_cjk = delta.chars().any(is_cjk);
    let has_latin = delta.chars().any(|c| c.is_ascii_alphabetic());
    if full > ascii && has_cjk {
        map_boundary_punct(delta, ascii_to_full)
    } else if ascii > full && has_latin {
        map_boundary_punct(delta, full_to_ascii)
    } else {
        delta
    }
}

fn map_boundary_punct(delta: String, map: fn(char) -> Option<char>) -> String {
    let mut chars: Vec<char> = delta.chars().collect();
    if let Some(first) = chars.first_mut() {
        if let Some(mapped) = map(*first) {
            *first = mapped;
        }
    }
    if let Some(last) = chars.last_mut() {
        if let Some(mapped) = map(*last) {
            *last = mapped;
        }
    }
    chars.into_iter().collect()
}

fn punctuation_style_counts(context: &str) -> (usize, usize) {
    let mut full = 0;
    let mut ascii = 0;
    for c in context.chars().rev().take(40) {
        if matches!(
            c,
            '。' | '！'
                | '？'
                | '；'
                | '：'
                | '，'
                | '、'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '（'
                | '）'
                | '【'
                | '】'
        ) {
            full += 1;
        } else if matches!(
            c,
            '.' | '!' | '?' | ';' | ':' | ',' | '"' | '\'' | '(' | ')' | '[' | ']'
        ) {
            ascii += 1;
        }
    }
    (full, ascii)
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}')
}

fn ascii_to_full(c: char) -> Option<char> {
    Some(match c {
        ',' => '，',
        '.' => '。',
        '!' => '！',
        '?' => '？',
        ';' => '；',
        ':' => '：',
        _ => return None,
    })
}

fn full_to_ascii(c: char) -> Option<char> {
    Some(match c {
        '，' => ',',
        '。' => '.',
        '！' => '!',
        '？' => '?',
        '；' => ';',
        '：' => ':',
        _ => return None,
    })
}

fn looks_like_code(text: &str) -> bool {
    let t = text.trim();
    t.contains("```")
        || t.contains("=>")
        || t.contains("fn ")
        || t.contains("def ")
        || t.contains("function ")
        || t.contains("class ")
        || (t.contains('{') && t.contains('}'))
        || (t.contains(';') && (t.contains('(') || t.contains('=')))
}

/// 英文词间、句号后补一个空格；中文不补；代码保留缩进；中文前的多余空格丢弃。
fn apply_context_spacing(context: &str, leading: &str, rest: &str) -> String {
    if rest.is_empty() {
        return String::new();
    }
    let ctx_last = context.chars().last();
    let first = rest.chars().next().expect("non-empty rest");
    let latin_join = ctx_last.is_some_and(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '!' | '?' | ',' | ';' | ':')
    }) && first.is_ascii_alphanumeric();
    let keep_leading = if leading.is_empty() {
        false
    } else if leading.contains('\t') || leading.chars().count() > 1 {
        // 代码缩进 / 刻意留白：原样保留。
        true
    } else {
        // 英文单词间的一个空格保留；中文前的空格丢弃。
        latin_join
    };
    if keep_leading {
        format!("{leading}{rest}")
    } else if latin_join {
        format!(" {rest}")
    } else {
        rest.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::continuation_terminal_for;

    #[test]
    fn continuation_terminal_follows_context_punctuation_width() {
        use crate::protocol::epoch::ContinuationRequestId;
        let id = ContinuationRequestId(7);
        assert_eq!(
            continuation_terminal_for(id, "今天天气不错，我们", "", "出去走走吧.".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "出去走走吧。".into()
            },
            "Chinese context turns a trailing ASCII period into a Chinese full stop"
        );
        assert_eq!(
            continuation_terminal_for(id, "Hello, how are", "", " you？".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " you?".into()
            },
            "English context turns a full-width question mark into ASCII"
        );
        assert_eq!(
            continuation_terminal_for(id, "def add(a, b):", "", "    return a + b.".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "    return a + b.".into()
            },
            "code punctuation must not be rewritten"
        );
    }

    #[test]
    fn continuation_terminal_removes_context_boundary_echo_and_following_overlap() {
        use crate::protocol::epoch::ContinuationRequestId;
        let id = ContinuationRequestId(6);
        assert_eq!(
            continuation_terminal_for(id, "项目计划如下：", "", "：先做需求评审".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "先做需求评审".into()
            },
            "duplicate colon already present in context is removed"
        );
        assert_eq!(
            continuation_terminal_for(
                id,
                "该方案的主要缺点是",
                "成本较高，但可分阶段实施。",
                "实施成本较高".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "实施".into()
            },
            "tail overlapping with following_text is removed before insertion"
        );
        assert_eq!(
            continuation_terminal_for(
                id,
                "The quick brown fox",
                "dog runs",
                " jumps over the lazy dog".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " jumps over the lazy".into()
            },
            "English following overlap is removed at a word boundary"
        );
        assert_eq!(
            continuation_terminal_for(
                id,
                "The quick brown fox",
                "dog runs",
                "hotdog".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " hotdog".into()
            },
            "an English suffix inside a word must not be over-stripped"
        );
    }

    #[test]
    fn continuation_terminal_strips_echo_prefix_empty_and_cancel() {
        use crate::protocol::epoch::ContinuationRequestId;
        let id = ContinuationRequestId(3);
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", "今天天气很好".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "很好".into()
            },
            "full-context echo strips to incremental delta"
        );
        assert_eq!(
            continuation_terminal_for(
                id,
                "成语接龙：一切顺利",
                "",
                "成语接龙：一切顺利 -> 利欲熏心".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "利欲熏心".into()
            },
            "arrow/separator after echoed prefix is stripped"
        );
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", "  ".into(), false),
            crate::protocol::stage::ContinuationTerminal::Empty { request_id: id }
        );
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", "很好".into(), true),
            crate::protocol::stage::ContinuationTerminal::Cancelled { request_id: id }
        );
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", "很好".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "很好".into()
            }
        );
    }

    #[test]
    fn continuation_terminal_keeps_latin_space_and_code_indent() {
        use crate::protocol::epoch::ContinuationRequestId;
        let id = ContinuationRequestId(4);
        assert_eq!(
            continuation_terminal_for(id, "The quick brown fox", "", " jumps over".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " jumps over".into()
            },
            "model-provided leading space must survive for English"
        );
        assert_eq!(
            continuation_terminal_for(id, "The quick brown fox", "", "jumps over".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " jumps over".into()
            },
            "missing English word separator is repaired at the boundary"
        );
        assert_eq!(
            continuation_terminal_for(id, "Done.", "", "Next sentence.".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " Next sentence.".into()
            },
            "space after ASCII sentence punctuation"
        );
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", " 很好".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "很好".into()
            },
            "stray space before Chinese is dropped"
        );
        assert_eq!(
            continuation_terminal_for(id, "def add(a, b):", "", "    return a + b".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "    return a + b".into()
            },
            "code indentation is preserved"
        );
    }

    #[test]
    fn continuation_terminal_strips_tail_echo_without_over_stripping_cjk() {
        use crate::protocol::epoch::ContinuationRequestId;
        let id = ContinuationRequestId(5);
        assert_eq!(
            continuation_terminal_for(
                id,
                "会议纪要：第一，确认预算；第二，明确分工。",
                "",
                "明确分工。第三，确定时间节点。".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "第三，确定时间节点。".into()
            },
            "tail echo before a sentence boundary is removed"
        );
        assert_eq!(
            continuation_terminal_for(
                id,
                "The quick brown fox",
                "",
                "brown fox jumps".into(),
                false
            ),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: " jumps".into()
            },
            "long Latin tail echo is removed and spacing repaired"
        );
        assert_eq!(
            continuation_terminal_for(id, "今天天气", "", "天气真好".into(), false),
            crate::protocol::stage::ContinuationTerminal::Succeeded {
                request_id: id,
                delta: "天气真好".into()
            },
            "short CJK overlap must not be over-stripped"
        );
    }

}
