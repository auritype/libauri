//! Context window helpers (truncate + redact).
//!
//! No regex crate: ASCII scans only. Replacement order matches the former
//! `regex-lite` path, with email before phone so `13800138000@qq.com` stays
//! one token: CARD (16–19 digits), then ID, then EMAIL, then PHONE.

/// Keep the last `max_chars` characters. `max_chars == 0` is a no-op.
pub fn truncate_context(context: &str, max_chars: usize) -> String {
    if max_chars == 0 || context.is_empty() {
        return context.to_string();
    }
    let chars: Vec<char> = context.chars().collect();
    if chars.len() <= max_chars {
        return context.to_string();
    }
    chars[chars.len() - max_chars..].iter().collect()
}

/// 续写左侧窗口：先取末尾 `max_chars` 字；若截断点落在句子中间，再从窗口内
/// 第一个句末标点之后起截，丢掉不完整的首句。
///
/// 只有断句后仍不少于 `max_chars / 4`（夹在 24～160 字）时才截；
/// 否则保留整个窗口。这样既不会把半句话喂给模型，也不会为了断句把窗口
/// 缩得比 `max_chars` 小太多。`max_chars == 0` 表示不限制。
pub fn continuation_left_window(before: &str, max_chars: usize) -> String {
    if max_chars == 0 || before.is_empty() {
        return before.to_string();
    }
    let chars: Vec<char> = before.chars().collect();
    if chars.len() <= max_chars {
        return before.to_string();
    }
    let start = chars.len() - max_chars;
    let window = &chars[start..];
    // 截断点前就是句末/换行（或句末后的空白）：窗口本身从句子边界开始，不再截。
    if is_sentence_end(chars[start - 1])
        || (chars[start - 1].is_whitespace() && start >= 2 && is_sentence_end(chars[start - 2]))
    {
        return window.iter().collect();
    }
    let min_after = (max_chars / 4).clamp(24, 160);
    if let Some(idx) = window.iter().position(|c| is_sentence_end(*c)) {
        let after = window.len() - idx - 1;
        if after >= min_after {
            return window[idx + 1..].iter().collect();
        }
    }
    window.iter().collect()
}

fn is_sentence_end(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '；' | '!' | '?' | ';' | '\n')
}

/// 云端重排左侧窗口上限（汉字/字符）。
pub const RERANK_LEFT_MAX_CHARS: usize = 50;
/// 云端重排右侧窗口上限。
pub const RERANK_RIGHT_MAX_CHARS: usize = 20;
/// 句号或换行之后至少还要有这么多字，才从断句处丢掉更早的话题。
pub const RERANK_LEFT_MIN_AFTER_BREAK: usize = 8;

/// 光标前文本：先取末尾 [`RERANK_LEFT_MAX_CHARS`] 字，再在这个窗口里找最后一个
/// `。` 或换行。断句之后仍不少于 [`RERANK_LEFT_MIN_AFTER_BREAK`] 字才从那里起截；
/// 否则保留整个窗口。逗号不截断。
pub fn rerank_left_window(before: &str) -> String {
    let chars: Vec<char> = before.chars().collect();
    let start = chars.len().saturating_sub(RERANK_LEFT_MAX_CHARS);
    let window = &chars[start..];
    if let Some(idx) = window.iter().rposition(|c| *c == '。' || *c == '\n') {
        let rest = window.len() - idx - 1;
        if rest >= RERANK_LEFT_MIN_AFTER_BREAK {
            return window[idx + 1..].iter().collect();
        }
    }
    window.iter().collect()
}

/// 光标后文本：取前 [`RERANK_RIGHT_MAX_CHARS`] 字。
pub fn rerank_right_window(after: &str) -> String {
    after.chars().take(RERANK_RIGHT_MAX_CHARS).collect()
}

/// Redact 身份证 / 银行卡 / 邮箱 / 手机号. Long digit runs first.
pub fn anonymize_context(context: &str) -> String {
    let after_card = replace_digit_run(context, 16, 19, "[CARD]");
    let after_id = replace_id(&after_card);
    let after_email = replace_email(&after_id);
    replace_phone(&after_email)
}

fn replace_digit_run(s: &str, min: usize, max: usize, repl: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let n = i - start;
            if n >= min && n <= max {
                out.push_str(repl);
            } else {
                out.push_str(&s[start..i]);
            }
        } else {
            let ch = s[i..].chars().next().expect("utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// `\d{15}(\d{2}[\dxX])?` — prefer the 18-char form when present.
fn replace_id(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = match_id_at(bytes, i) {
            out.push_str("[ID]");
            i += len;
        } else {
            let ch = s[i..].chars().next().expect("utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn match_id_at(bytes: &[u8], i: usize) -> Option<usize> {
    if !has_digits(bytes, i, 15) {
        return None;
    }
    if has_digits(bytes, i, 17) {
        if let Some(check) = bytes.get(i + 17) {
            if check.is_ascii_digit() || *check == b'x' || *check == b'X' {
                return Some(18);
            }
        }
    }
    Some(15)
}

fn replace_phone(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if match_phone_at(bytes, i) {
            out.push_str("[PHONE]");
            i += 11;
        } else {
            let ch = s[i..].chars().next().expect("utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

fn replace_email(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = match_email_at(bytes, i) {
            out.push_str("[EMAIL]");
            i += len;
        } else {
            let ch = s[i..].chars().next().expect("utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// `local@domain.tld` — local starts with an alphanumeric; last label is alphabetic and ≥2.
fn match_email_at(bytes: &[u8], i: usize) -> Option<usize> {
    if !bytes
        .get(i)
        .copied()
        .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut j = i + 1;
    while bytes.get(j).copied().is_some_and(is_email_local_byte) {
        j += 1;
    }
    if bytes.get(j - 1) == Some(&b'.') || bytes.get(j) != Some(&b'@') {
        return None;
    }
    j += 1;
    let mut labels = 0usize;
    loop {
        let label_start = j;
        let mut alpha_only = true;
        while bytes.get(j).copied().is_some_and(is_email_domain_byte) {
            if !bytes[j].is_ascii_alphabetic() {
                alpha_only = false;
            }
            j += 1;
        }
        let label_len = j - label_start;
        if label_len == 0
            || bytes.get(label_start) == Some(&b'-')
            || bytes.get(j - 1) == Some(&b'-')
        {
            return None;
        }
        labels += 1;
        if bytes.get(j) == Some(&b'.') {
            let next = j + 1;
            if bytes
                .get(next)
                .copied()
                .is_some_and(|b| is_email_domain_byte(b) && b != b'-')
            {
                j = next;
                continue;
            }
        }
        if labels >= 2 && label_len >= 2 && alpha_only {
            return Some(j - i);
        }
        return None;
    }
}

fn match_phone_at(bytes: &[u8], i: usize) -> bool {
    bytes.len() - i >= 11
        && bytes[i] == b'1'
        && (b'3'..=b'9').contains(&bytes[i + 1])
        && has_digits(bytes, i + 2, 9)
}

fn has_digits(bytes: &[u8], start: usize, n: usize) -> bool {
    bytes
        .get(start..start + n)
        .is_some_and(|slice| slice.iter().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_tail() {
        assert_eq!(
            truncate_context("这是一段很长的中文文本用于测试截断功能", 5),
            "试截断功能"
        );
        assert_eq!(truncate_context("短", 200), "短");
        assert_eq!(truncate_context("不截断", 0), "不截断");
    }

    #[test]
    fn continuation_window_drops_partial_first_sentence() {
        let src = format!(
            "{}。{}。{}。{}",
            "甲".repeat(100),
            "乙".repeat(300),
            "丙".repeat(300),
            "丁".repeat(300)
        );
        let window = continuation_left_window(&src, 400);
        assert!(window.starts_with('丁'), "window={window:?}");
        assert!(window.chars().count() >= 100);
        assert!(window.chars().count() <= 400);
    }

    #[test]
    fn continuation_window_keeps_aligned_or_short_text() {
        let aligned = format!("第一句。{}", "乙".repeat(100));
        assert_eq!(continuation_left_window(&aligned, 100), "乙".repeat(100));
        assert_eq!(continuation_left_window("短文本", 800), "短文本");
        assert_eq!(
            continuation_left_window("不截断", 0),
            "不截断",
            "0 = unlimited"
        );
    }

    #[test]
    fn continuation_window_keeps_window_without_boundary() {
        let src = "甲".repeat(500);
        let window = continuation_left_window(&src, 200);
        assert_eq!(window.chars().count(), 200);
        assert_eq!(window, "甲".repeat(200));
    }

    #[test]
    fn anonymize_id_phone_card() {
        assert!(
            !anonymize_context("我的身份证号是110101199001011234请查收").contains("11010119900101")
        );
        assert!(
            !anonymize_context("身份证号11010119900101123X已记录").contains("11010119900101123X")
        );
        let phone = anonymize_context("联系电话：13800138000，请记录");
        assert!(!phone.contains("13800138000"));
        assert!(phone.contains("[PHONE]"));
        let card = anonymize_context("卡号6222021234567890123已绑定");
        assert!(!card.contains("6222021234567890123"));
        assert!(card.contains("[CARD]"));
        let email = anonymize_context("我的邮箱是user.name+tag@example.com，请联系");
        assert!(!email.contains("user.name+tag@example.com"));
        assert!(email.contains("[EMAIL]"));
        assert!(email.contains("请联系"));
        let phone_mail = anonymize_context("发给13800138000@qq.com");
        assert!(!phone_mail.contains("13800138000"));
        assert!(phone_mail.contains("[EMAIL]"));
        assert!(!phone_mail.contains("[PHONE]"));
    }

    #[test]
    fn rerank_left_cuts_at_period_when_tail_is_long_enough() {
        let src = "今天股市大跌。妈妈去做妇产科检查，医生说";
        assert_eq!(rerank_left_window(src), "妈妈去做妇产科检查，医生说");
        let nl = "今天股市大跌\n妈妈去做妇产科检查，医生说";
        assert_eq!(rerank_left_window(nl), "妈妈去做妇产科检查，医生说");
    }

    #[test]
    fn rerank_left_keeps_window_when_tail_is_short() {
        let src = "妈妈去了医院。医生说";
        assert_eq!(rerank_left_window(src), src);
    }

    #[test]
    fn rerank_left_does_not_cut_on_comma() {
        let src = "妈妈今天去医院做妇产科检查，医生说";
        assert_eq!(rerank_left_window(src), src);
    }

    #[test]
    fn rerank_windows_cap_length() {
        let long: String = "字".repeat(80);
        assert_eq!(
            rerank_left_window(&long).chars().count(),
            RERANK_LEFT_MAX_CHARS
        );
        let after: String = "后".repeat(40);
        assert_eq!(
            rerank_right_window(&after).chars().count(),
            RERANK_RIGHT_MAX_CHARS
        );
        assert_eq!(rerank_right_window("身体恢复得很好。"), "身体恢复得很好。");
    }
}
