//! keymap —— X11 Keysym → `KeyEvent.key_char` 翻译（K6 平台侧翻译职责）。
//!
//! 冻结 spec §4/§5：`keycode` 统一采用 XKB/X11 Keysym 编码；`key_char` 为
//! 「按键字符」（字母/数字/空格/标点等），修饰键/功能键为 `'\0'`。
//! 本模块把 `auri_process_key` 传入的 Keysym 译为 reducer / scheduler 依赖的
//! `key_char`（见 `kernel::runtime::reducer::reduce_key` 与
//! `kernel::runtime::ingress::determine_handled_key` 的 match 分支）。
//!
//! 其余语义（Shift 单击、Caps Lock、大写归一、标点隐式提交）均由 scheduler
//! 基于 `keyval` + `key_char` + `modifiers` 完成，**本层只做机械编码翻译**，
//! 不重定义语义（ABI-IMPLEMENTATION-CONTEXT §3 MUST NOT #3/#5）。

/// Keysym → 按键字符。
///
/// 规则（对齐 X11 keysym 命名空间）：
/// - ASCII 可打印 `0x20..=0x7E` → 对应字符（空格/字母/数字/标点）；
/// - Latin-1 可打印补充 `0xA0..=0xFF` → 对应字符；
/// - 特殊功能键 → reducer 约定的控制字符（BackSpace=`\u{0008}`、Return=`\r`、
///   Escape=`\u{001b}`、Delete=`\u{007f}`、Tab=`\t`）；
/// - 小键盘数字 `0xFFB0..=0xFFB9` → `'0'..='9'`（候选数字选择）；
/// - 修饰键 / 方向键 / F1-F12 / 未知 → `'\0'`（透传，由 scheduler 按 keyval 处理）。
pub fn keysym_to_key_char(keysym: u32) -> char {
    // ASCII 可打印（space..=~）
    if (0x20..=0x7E).contains(&keysym) {
        return keysym as u8 as char;
    }
    // Latin-1 可打印补充（X11 Latin-1 keysyms 0x00A0..=0x00FF）
    if (0xA0..=0xFF).contains(&keysym) {
        return char::from_u32(keysym).unwrap_or('\0');
    }
    match keysym {
        0xFF08 => '\u{0008}', // BackSpace
        0xFF09 => '\t',       // Tab
        0xFF0D => '\r',       // Return（reducer 以 '\n' | '\r' 触发提交）
        0xFF1B => '\u{001b}', // Escape
        0xFFFF => '\u{007f}', // Delete（REQ-2：删 caret 处字符；Backspace 删 caret 前）
        0xFF9F => '\u{007f}', // KP_Delete（与 Delete 同语义）
        0xFFB0 => '0',        // KP_0..KP_9 → 候选数字选择
        0xFFB1 => '1',
        0xFFB2 => '2',
        0xFFB3 => '3',
        0xFFB4 => '4',
        0xFFB5 => '5',
        0xFFB6 => '6',
        0xFFB7 => '7',
        0xFFB8 => '8',
        0xFFB9 => '9',
        // 小键盘运算符：组合中必须译成 key_char，走「先提交再输出符号」，
        // 否则 '\0' 透传宿主会把符号插到组合文字前面。
        0xFFAA => '*', // KP_Multiply
        0xFFAB => '+', // KP_Add
        0xFFAC => ',', // KP_Separator
        0xFFAD => '-', // KP_Subtract（≠ 主键盘翻页 `-`）
        0xFFAE => '.', // KP_Decimal
        0xFFAF => '/', // KP_Divide
        0xFFBD => '=', // KP_Equal（≠ 主键盘翻页 `=`）
        // 修饰键（Shift_L/R、Caps_Lock、Ctrl_L/R、Alt_L/R、Super_L/R）、
        // 方向键、F1-F12、其他功能键 → '\0'
        _ => '\0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_ascii() {
        assert_eq!(keysym_to_key_char(0x61), 'a');
        assert_eq!(keysym_to_key_char(0x41), 'A');
        assert_eq!(keysym_to_key_char(0x20), ' ');
        assert_eq!(keysym_to_key_char(0x31), '1');
        assert_eq!(keysym_to_key_char(0x21), '!');
        assert_eq!(keysym_to_key_char(0x5b), '[');
        assert_eq!(keysym_to_key_char(0x5d), ']');
    }

    #[test]
    fn special_function_keys() {
        assert_eq!(keysym_to_key_char(0xFF08), '\u{0008}'); // BackSpace
        assert_eq!(keysym_to_key_char(0xFF09), '\t'); // Tab
        assert_eq!(keysym_to_key_char(0xFF0D), '\r'); // Return
        assert_eq!(keysym_to_key_char(0xFF1B), '\u{001b}'); // Escape
        assert_eq!(keysym_to_key_char(0xFFFF), '\u{007f}'); // Delete
        assert_eq!(keysym_to_key_char(0xFF9F), '\u{007f}'); // KP_Delete
    }

    #[test]
    fn keypad_digits() {
        assert_eq!(keysym_to_key_char(0xFFB0), '0');
        assert_eq!(keysym_to_key_char(0xFFB9), '9');
        assert_eq!(keysym_to_key_char(0xFFAD), '-');
        assert_eq!(keysym_to_key_char(0xFFBD), '=');
    }

    #[test]
    fn keypad_operators() {
        assert_eq!(keysym_to_key_char(0xFFAA), '*');
        assert_eq!(keysym_to_key_char(0xFFAB), '+');
        assert_eq!(keysym_to_key_char(0xFFAC), ',');
        assert_eq!(keysym_to_key_char(0xFFAE), '.');
        assert_eq!(keysym_to_key_char(0xFFAF), '/');
    }

    #[test]
    fn modifiers_and_unknown_are_nul() {
        assert_eq!(keysym_to_key_char(0xFFE1), '\0'); // Shift_L
        assert_eq!(keysym_to_key_char(0xFFE2), '\0'); // Shift_R
        assert_eq!(keysym_to_key_char(0xFFE5), '\0'); // Caps_Lock
        assert_eq!(keysym_to_key_char(0xFF52), '\0'); // Up arrow
        assert_eq!(keysym_to_key_char(0x0000), '\0');
    }
}
