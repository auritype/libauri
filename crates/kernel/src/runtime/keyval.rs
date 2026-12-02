//! X11 / GDK keyval constants shared across the runtime layer.
//!
//! Centralised here so that `ingress`, `scheduler`, `reducer`, and lifecycle
//! modules reference a single definition of every keysym.

// ── Modifier keys ──────────────────────────────────────────
/// Caps Lock.
pub const XK_CAPS_LOCK: u32 = 0xFFE5;
/// Left Shift.
pub const XK_SHIFT_L: u32 = 0xFFE1;
/// Right Shift.
pub const XK_SHIFT_R: u32 = 0xFFE2;

// ── Navigation keys ────────────────────────────────────────
/// Home（REQ-2：跳到组合串首）。
pub const XK_HOME: u32 = 0xFF50;
/// Left arrow（REQ-2：组合内光标左移）。
pub const XK_LEFT: u32 = 0xFF51;
/// Up arrow.
pub const XK_UP: u32 = 0xFF52;
/// Right arrow（REQ-2：组合内光标右移）。
pub const XK_RIGHT: u32 = 0xFF53;
/// Down arrow.
pub const XK_DOWN: u32 = 0xFF54;
/// Page Up / Prior.
pub const XK_PRIOR: u32 = 0xFF55;
/// Page Down / Next.
pub const XK_NEXT: u32 = 0xFF56;
/// End（REQ-2：跳到组合串尾）。
pub const XK_END: u32 = 0xFF57;
/// Keypad Page Up.
pub const XK_KP_PRIOR: u32 = 0xFF9A;
/// Keypad Page Down.
pub const XK_KP_NEXT: u32 = 0xFF9B;

// ── Keypad operators (NumLock on) ──────────────────────────
/// KP_Multiply.
pub const XK_KP_MULTIPLY: u32 = 0xFFAA;
/// KP_Add.
pub const XK_KP_ADD: u32 = 0xFFAB;
/// KP_Separator（常见为逗号）。
pub const XK_KP_SEPARATOR: u32 = 0xFFAC;
/// KP_Subtract.
pub const XK_KP_SUBTRACT: u32 = 0xFFAD;
/// KP_Decimal.
pub const XK_KP_DECIMAL: u32 = 0xFFAE;
/// KP_Divide.
pub const XK_KP_DIVIDE: u32 = 0xFFAF;
/// KP_Equal.
pub const XK_KP_EQUAL: u32 = 0xFFBD;

/// 小键盘运算符 → 半角符号。组合中走「先提交组合，再输出符号」。
pub fn keypad_symbol_char(keyval: u32) -> Option<char> {
    match keyval {
        XK_KP_MULTIPLY => Some('*'),
        XK_KP_ADD => Some('+'),
        XK_KP_SEPARATOR => Some(','),
        XK_KP_SUBTRACT => Some('-'),
        XK_KP_DECIMAL => Some('.'),
        XK_KP_DIVIDE => Some('/'),
        XK_KP_EQUAL => Some('='),
        _ => None,
    }
}

// ── Punctuation / letters used in hotkeys ──────────────────
/// GDK_KEY_space.
pub const XK_SPACE: u32 = 0x0020;
/// GDK_KEY_period.
pub const XK_PERIOD: u32 = 0x002E;
/// GDK_KEY_comma.
pub const XK_COMMA: u32 = 0x002C;
/// GDK_KEY_semicolon.
pub const XK_SEMICOLON: u32 = 0x003B;
/// GDK_KEY_minus.
pub const XK_MINUS: u32 = 0x002D;
/// GDK_KEY_equal.
pub const XK_EQUAL: u32 = 0x003D;
/// GDK_KEY_slash.
pub const XK_SLASH: u32 = 0x002F;
/// Lowercase 'f'.
pub const XK_F: u32 = 0x0066;
/// Uppercase 'F'.
pub const XK_F_UPPER: u32 = 0x0046;
/// Lowercase 'c'.
pub const XK_C: u32 = 0x0063;
/// Escape.
pub const XK_ESCAPE: u32 = 0xFF1B;
