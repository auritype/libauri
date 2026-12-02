//! Caps Lock lamp observation and Latin overlay (Amendment 0006 / INV-24).
//!
//! Overlay is a per-event predicate. Runtime MUST NOT store `caps_lock` in
//! CoreState. Classification uses the translated keysym / `key_char`.

/// X11 / GDK Caps_Lock.
pub const XK_CAPS_LOCK: u32 = 0xFFE5;
/// X11 / GDK Shift_L. Same tap carrier as [`XK_SHIFT_R`].
pub const XK_SHIFT_L: u32 = 0xFFE1;
/// X11 / GDK Shift_R. Same tap carrier as [`XK_SHIFT_L`].
/// Some platforms cannot tell the two keys apart; Runtime MUST NOT.
pub const XK_SHIFT_R: u32 = 0xFFE2;
/// X11 KP_0..=KP_9.
pub const XK_KP_0: u32 = 0xFFB0;
pub const XK_KP_9: u32 = 0xFFB9;
/// X11 keypad arrows / nav (NumLock off). Not digits.
pub const XK_KP_HOME: u32 = 0xFF95;
pub const XK_KP_LEFT: u32 = 0xFF96;
pub const XK_KP_UP: u32 = 0xFF97;
pub const XK_KP_RIGHT: u32 = 0xFF98;
pub const XK_KP_DOWN: u32 = 0xFF99;
pub const XK_KP_PAGE_UP: u32 = 0xFF9A;
pub const XK_KP_PAGE_DOWN: u32 = 0xFF9B;
pub const XK_KP_END: u32 = 0xFF9C;
/// X11 arrows / nav.
pub const XK_HOME: u32 = 0xFF50;
pub const XK_LEFT: u32 = 0xFF51;
pub const XK_UP: u32 = 0xFF52;
pub const XK_RIGHT: u32 = 0xFF53;
pub const XK_DOWN: u32 = 0xFF54;
pub const XK_PAGE_UP: u32 = 0xFF55;
pub const XK_PAGE_DOWN: u32 = 0xFF56;
pub const XK_END: u32 = 0xFF57;
pub const XK_BACKSPACE: u32 = 0xFF08;
pub const XK_TAB: u32 = 0xFF09;
pub const XK_RETURN: u32 = 0xFF0D;
pub const XK_ESCAPE: u32 = 0xFF1B;
pub const XK_DELETE: u32 = 0xFFFF;
pub const XK_F1: u32 = 0xFFBE;
pub const XK_F12: u32 = 0xFFC9;

/// LOCK bit on this `process_key` event. ABI always supplies Present(0|1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockBit {
    Present(bool),
    Absent,
}

/// `ContextMirror.lock_keys.caps_lock` observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsMirror {
    Known(bool),
    Unknown,
}

/// \(M^\star\) (Amendment 0006 §2). `None` = Caps key (undefined on this event).
pub fn lamp_star(caps_key: bool, event_lock: LockBit, mirror: CapsMirror) -> Option<bool> {
    if caps_key {
        return None;
    }
    match event_lock {
        LockBit::Present(bit) => Some(bit),
        LockBit::Absent => match mirror {
            CapsMirror::Known(bit) => Some(bit),
            CapsMirror::Unknown => Some(true),
        },
    }
}

/// `process_text` / OSK: overlay iff mirror is Known(true). Unknown does not invent a lamp.
pub fn process_text_overlay(mirror: CapsMirror) -> bool {
    matches!(mirror, CapsMirror::Known(true))
}

pub fn is_caps_key(keyval: u32) -> bool {
    keyval == XK_CAPS_LOCK
}

pub fn is_shift_l(keyval: u32) -> bool {
    keyval == XK_SHIFT_L
}

pub fn is_shift_r(keyval: u32) -> bool {
    keyval == XK_SHIFT_R
}

/// Either Shift. Cross-platform tap carrier: L and R MUST behave identically.
pub fn is_shift_key(keyval: u32) -> bool {
    is_shift_l(keyval) || is_shift_r(keyval)
}

pub fn is_keypad_digit(keyval: u32) -> bool {
    (XK_KP_0..=XK_KP_9).contains(&keyval)
}

pub fn is_latin_letter(ch: char) -> bool {
    if ch.is_ascii_alphabetic() {
        return true;
    }
    // Latin-1 supplement letters delivered by the keymap (`é`, `à`, `ç`, …).
    matches!(ch, '\u{00C0}'..='\u{00D6}' | '\u{00D8}'..='\u{00F6}' | '\u{00F8}'..='\u{00FF}')
}

pub fn is_ctrlk(keyval: u32, key_char: char) -> bool {
    if matches!(
        key_char,
        ' ' | '\n' | '\r' | '\t' | '\u{0008}' | '\u{007f}' | '\u{001b}'
    ) {
        return true;
    }
    matches!(
        keyval,
        XK_BACKSPACE
            | XK_TAB
            | XK_RETURN
            | XK_ESCAPE
            | XK_DELETE
            | XK_HOME
            | XK_LEFT
            | XK_UP
            | XK_RIGHT
            | XK_DOWN
            | XK_PAGE_UP
            | XK_PAGE_DOWN
            | XK_END
            | XK_KP_HOME
            | XK_KP_LEFT
            | XK_KP_UP
            | XK_KP_RIGHT
            | XK_KP_DOWN
            | XK_KP_PAGE_UP
            | XK_KP_PAGE_DOWN
            | XK_KP_END
    ) || (XK_F1..=XK_F12).contains(&keyval)
}

pub fn is_digit_event(keyval: u32, key_char: char) -> bool {
    if is_ctrlk(keyval, key_char) {
        return false;
    }
    is_keypad_digit(keyval) || key_char.is_ascii_digit()
}

pub fn is_punct(key_char: char) -> bool {
    if key_char == '\0' || key_char.is_control() || key_char.is_whitespace() {
        return false;
    }
    if is_latin_letter(key_char) || key_char.is_ascii_digit() {
        return false;
    }
    key_char.is_ascii_punctuation() || !key_char.is_ascii()
}

/// ASCII Latin case: \(\mathrm{xor}(L,S)\). Non-ASCII Latin uses the keymap glyph.
pub fn latin_case(lamp: bool, shift: bool, ch: char) -> char {
    if !ch.is_ascii_alphabetic() {
        return ch;
    }
    if lamp ^ shift {
        ch.to_ascii_uppercase()
    } else {
        ch.to_ascii_lowercase()
    }
}

/// Overlay printable classifier (Lat/Digit/Punct). `None` = not Overlay ASCII surface.
pub fn overlay_glyph(lamp: bool, shift: bool, keyval: u32, key_char: char) -> Option<char> {
    if is_caps_key(keyval) || is_ctrlk(keyval, key_char) {
        return None;
    }
    if is_latin_letter(key_char) {
        return Some(latin_case(lamp, shift, key_char));
    }
    if is_digit_event(keyval, key_char) {
        if is_keypad_digit(keyval) {
            return Some(char::from(b'0' + (keyval - XK_KP_0) as u8));
        }
        return Some(key_char);
    }
    if is_punct(key_char) {
        return Some(key_char);
    }
    None
}

pub fn text_is_overlay_surface(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|ch| is_latin_letter(ch) || ch.is_ascii_digit() || is_punct(ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lamp_star_present_bit_wins() {
        assert_eq!(
            lamp_star(false, LockBit::Present(true), CapsMirror::Known(false)),
            Some(true)
        );
        assert_eq!(
            lamp_star(false, LockBit::Present(false), CapsMirror::Known(true)),
            Some(false)
        );
    }

    #[test]
    fn lamp_star_caps_key_undefined() {
        assert_eq!(
            lamp_star(true, LockBit::Present(false), CapsMirror::Unknown),
            None
        );
    }

    #[test]
    fn lamp_star_absent_known_false_is_overlay_off() {
        // Contract test 17: missing LOCK + Known(0) ⇒ not fail-closed Caps-on.
        assert_eq!(
            lamp_star(false, LockBit::Absent, CapsMirror::Known(false)),
            Some(false)
        );
    }

    #[test]
    fn lamp_star_absent_unknown_fail_closed_on() {
        // Contract test 13: missing LOCK + Unknown ⇒ Overlay on.
        assert_eq!(
            lamp_star(false, LockBit::Absent, CapsMirror::Unknown),
            Some(true)
        );
    }

    #[test]
    fn process_text_overlay_only_known_true() {
        assert!(process_text_overlay(CapsMirror::Known(true)));
        assert!(!process_text_overlay(CapsMirror::Known(false)));
        assert!(!process_text_overlay(CapsMirror::Unknown));
    }

    #[test]
    fn either_shift_is_the_tap_carrier() {
        assert!(is_shift_key(XK_SHIFT_L));
        assert!(is_shift_key(XK_SHIFT_R));
        assert!(!is_shift_key(XK_CAPS_LOCK));
    }

    #[test]
    fn xor_case() {
        assert_eq!(latin_case(true, false, 'a'), 'A');
        assert_eq!(latin_case(true, true, 'a'), 'a');
        assert_eq!(latin_case(false, true, 'a'), 'A');
        assert_eq!(latin_case(false, false, 'a'), 'a');
        assert_eq!(latin_case(true, false, 'é'), 'é');
    }

    #[test]
    fn kp_left_is_ctrlk_not_digit() {
        assert!(is_ctrlk(XK_KP_LEFT, '\0'));
        assert!(!is_digit_event(XK_KP_LEFT, '\0'));
        assert!(overlay_glyph(true, false, XK_KP_LEFT, '\0').is_none());
        assert_eq!(overlay_glyph(true, false, 0xFFB4, '4'), Some('4'));
    }

    #[test]
    fn overlay_punct_stays_half_width() {
        assert_eq!(overlay_glyph(true, false, 0x002c, ','), Some(','));
        assert_eq!(overlay_glyph(true, true, 0x002c, '<'), Some('<'));
    }
}
