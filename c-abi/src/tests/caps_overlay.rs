//! Amendment 0006 contract tests 1–22 (Caps Lock / Latin Overlay).
//!
//! Tests 13 and 17 (`LOCK` absent vs mirror) are unit tests of `lamp_star`
//! in `kernel::runtime::caps_overlay` — ABI `process_key` always presents the bit.

use super::common::mk_runtime;
use crate::abi::*;
use crate::ffi::*;
use crate::frame::read_auri_string;
use crate::runtime::Runtime;
use kernel::state::{CompositionState, InputMode};

unsafe fn key(
    rt: *mut auri_runtime_t,
    sid: auri_session_id_t,
    eid: auri_event_id_t,
    keysym: u32,
    mods: auri_modifier_t,
    press: auri_bool_t,
) -> &'static auri_output_t {
    &*auri_process_key(rt, sid, eid, keysym, mods, press)
}

unsafe fn commit_of(out: &auri_output_t) -> Option<String> {
    if out.commit.is_null() {
        return None;
    }
    read_auri_string(&(*out.commit).text)
}

unsafe fn preedit_of(out: &auri_output_t) -> String {
    if out.preedit.is_null() {
        return String::new();
    }
    read_auri_string(&(*out.preedit).text).unwrap_or_default()
}

fn is_native(out: &auri_output_t) -> bool {
    out.mode & AURI_MODE_NATIVE != 0
}

fn is_direct(out: &auri_output_t) -> bool {
    out.mode & AURI_MODE_DIRECT != 0
}

fn caps_badge_on(out: &auri_output_t) -> bool {
    out.lock_obs & AURI_LOCK_OBS_CAPS != 0
}

#[test]
fn t01_l0_native_letter_composes_pinyin() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let out = key(rt, sid, 1, 0x0061, 0, 1);
        assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
        assert!(out.commit.is_null());
        assert!(is_native(out));
        assert!(
            !caps_badge_on(out),
            "L=0 must not claim Caps badge; got {:#x}",
            out.lock_obs
        );
        auri_destroy(rt);
    }
}

#[test]
fn t02_l0_shift_l_tap_toggles_direct() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let up = key(rt, sid, 2, 0xFFE1, 0, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        // Toggle deferred; resolved on next key.
        let letter = key(rt, sid, 3, 0x0061, 0, 1);
        assert!(is_direct(letter));
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        auri_destroy(rt);
    }
}

#[test]
fn t03_l0_shift_plus_letter_opens_latin_word_stays_native() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let letter = key(rt, sid, 2, 0x0061, AURI_MOD_SHIFT, 1);
        assert_eq!(letter.disposition, AURI_DISPO_CONSUMED);
        assert!(letter.commit.is_null(), "Shift+letter stays in preedit");
        assert_eq!(preedit_of(letter), "A");
        assert!(is_native(letter));
        let up = key(rt, sid, 3, 0xFFE1, 0, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up));
        auri_destroy(rt);
    }
}

#[test]
fn t03b_latin_word_title_case_commits_on_space_and_stays_native() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(preedit_of(key(rt, sid, 2, 0x0073, AURI_MOD_SHIFT, 1)), "S");
        assert!(is_native(key(rt, sid, 3, 0xFFE1, 0, 0)));
        let mut eid = 4u64;
        let mut shown = String::new();
        for keysym in [0x0068u32, 0x0069, 0x0066, 0x0074] {
            let out = key(rt, sid, eid, keysym, 0, 1);
            eid += 1;
            assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
            assert!(out.commit.is_null());
            assert!(is_native(out));
            shown = preedit_of(out);
            assert!(!shown.contains('\''));
        }
        assert_eq!(shown, "Shift");
        let space = key(rt, sid, eid, 0x0020, 0, 1);
        assert_eq!(commit_of(space).as_deref(), Some("Shift"));
        assert!(is_native(space));
        let next = key(rt, sid, eid + 1, 0x0061, 0, 1);
        assert_eq!(next.disposition, AURI_DISPO_CONSUMED);
        assert!(is_native(next));
        auri_destroy(rt);
    }
}

#[test]
fn t03c_shift_held_caps_and_digits_commit_as_one_word() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(preedit_of(key(rt, sid, 2, 0x0063, AURI_MOD_SHIFT, 1)), "C");
        assert_eq!(preedit_of(key(rt, sid, 3, 0x0070, AURI_MOD_SHIFT, 1)), "CP");
        assert_eq!(
            preedit_of(key(rt, sid, 4, 0x0075, AURI_MOD_SHIFT, 1)),
            "CPU"
        );
        let space = key(rt, sid, 5, 0x0020, 0, 1);
        assert_eq!(commit_of(space).as_deref(), Some("CPU"));
        assert!(is_native(space));

        assert_eq!(
            key(rt, sid, 6, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(preedit_of(key(rt, sid, 7, 0x0068, AURI_MOD_SHIFT, 1)), "H");
        assert!(is_native(key(rt, sid, 8, 0xFFE1, 0, 0)));
        assert_eq!(preedit_of(key(rt, sid, 9, 0x0032, 0, 1)), "H2");
        assert_eq!(preedit_of(key(rt, sid, 10, 0x0036, 0, 1)), "H26");
        assert_eq!(preedit_of(key(rt, sid, 11, 0x0034, 0, 1)), "H264");
        let done = key(rt, sid, 12, 0x0020, 0, 1);
        assert_eq!(commit_of(done).as_deref(), Some("H264"));
        assert!(is_native(done));
        auri_destroy(rt);
    }
}

#[test]
fn t03d_shift_letter_inside_pinyin_keeps_case() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0x006e, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 2, 0x0069, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let letter = key(rt, sid, 4, 0x0061, AURI_MOD_SHIFT, 1);
        assert!(letter.commit.is_null());
        assert!(is_native(letter));
        let shown = preedit_of(letter);
        assert!(
            shown.contains('A'),
            "mid-pinyin Shift+letter must keep the typed uppercase: {shown}"
        );
        assert!(shown.contains('i'), "{shown}");
        // 松手不能把这次 Shift+字母误判成单击切模式。
        assert!(is_native(key(rt, sid, 5, 0xFFE1, 0, 0)));
        auri_destroy(rt);
    }
}

#[test]
fn t04_shift_r_tap_toggles_like_shift_l() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE2, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let up = key(rt, sid, 2, 0xFFE2, 0, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        // Toggle deferred; resolved on next key.
        let letter = key(rt, sid, 3, 0x0061, 0, 1);
        assert!(is_direct(letter));
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        auri_destroy(rt);
    }
}

#[test]
fn t05_caps_down_revokes_preedit_stays_native_passthrough() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0x006e, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 2, 0x0069, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        let caps = key(rt, sid, 3, 0xFFE5, 0, 1);
        assert_eq!(caps.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(caps.commit.is_null());
        assert!(caps.preedit.is_null());
        assert!(is_native(caps));
        assert!(
            caps_badge_on(caps),
            "Caps Down must paint Axis C lock_obs; got {:#x}",
            caps.lock_obs
        );
        auri_destroy(rt);
    }
}

#[test]
fn t05b_caps_flush_commits_confirmed_prefix_and_release_paints_badge() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        // Seed Native composition: confirmed 你好 + unconfirmed shijie.
        {
            let r = &mut *(rt as *mut Runtime);
            let session = r.sessions.get_mut(&sid).unwrap();
            let store = session.scheduler.store();
            let mut st = CompositionState::new();
            st.mode = InputMode::Native;
            st.preedit = "nihaoshijie".chars().collect();
            st.accumulated_chars = vec!["你好".into()];
            st.sentence = "世界".into();
            st.epoch = store.epoch() + 1;
            store.set(std::sync::Arc::new(st));
        }

        // Caps DOWN (pre-toggle LOCK=0): commit the confirmed prefix only.
        // The flush frame keeps the old lamp so it never paints 「A」 + Chinese.
        let caps = key(rt, sid, 1, 0xFFE5, 0, 1);
        assert_eq!(caps.disposition, AURI_DISPO_PASSED_THROUGH);
        assert_eq!(commit_of(caps).as_deref(), Some("你好"));
        assert!(caps.preedit.is_null());
        assert!(
            !caps_badge_on(caps),
            "flush frame must keep the pre-toggle lamp"
        );

        // Caps UP: the new lamp (L=1) is published on release.
        let up = key(rt, sid, 2, 0xFFE5, AURI_MOD_CAPS_LOCK, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(caps_badge_on(up), "release must publish the new Caps badge");
        auri_destroy(rt);
    }
}

#[test]
fn t06_l1_native_unshifted_letter_passthrough_no_pinyin() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let a = key(rt, sid, 1, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(a.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(a.commit.is_null());
        assert!(a.preedit.is_null());
        assert!(a.candidates.is_null());
        assert!(is_native(a));
        assert!(
            caps_badge_on(a),
            "L=1 letter frame must export Axis C; got {:#x}",
            a.lock_obs
        );
        assert_eq!(
            a.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
            AURI_MODE_NATIVE,
            "Axis C must not flip Axis A"
        );
        let a_upper = key(rt, sid, 2, 0x0041, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(a_upper.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(a_upper.commit.is_null());
        auri_destroy(rt);
    }
}

#[test]
fn t07_l1_native_shift_letter_passthrough_no_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let down = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(down.disposition, AURI_DISPO_PASSED_THROUGH);
        let letter = key(rt, sid, 2, 0x0061, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(letter.commit.is_null());
        assert!(is_native(letter));
        let up = key(rt, sid, 3, 0xFFE1, AURI_MOD_CAPS_LOCK, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up));
        auri_destroy(rt);
    }
}

#[test]
fn t08_l1_direct_unshifted_letter_passthrough_no_commit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1);
        let _ = key(rt, sid, 2, 0xFFE1, 0, 0);
        let letter = key(rt, sid, 3, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(letter.commit.is_null());
        assert!(is_direct(letter));
        auri_destroy(rt);
    }
}

#[test]
fn t09_l1_direct_shift_letter_passthrough_no_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1);
        let _ = key(rt, sid, 2, 0xFFE1, 0, 0);
        // Let the single-tap deadline expire (250ms) so the second Shift
        // is NOT misclassified as a double-tap.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let down = key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(down.disposition, AURI_DISPO_PASSED_THROUGH);
        let letter = key(rt, sid, 4, 0x0061, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(letter.commit.is_null());
        let up = key(rt, sid, 5, 0xFFE1, AURI_MOD_CAPS_LOCK, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        // With deadline expired, the tap resolved before the second Shift DOWN.
        // Mode is now DIRECT (was NATIVE, toggled on resolve).
        assert!(is_direct(up));
        auri_destroy(rt);
    }
}

#[test]
fn t10_l1_shift_l_tap_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let down = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(down.disposition, AURI_DISPO_PASSED_THROUGH);
        let up = key(rt, sid, 2, 0xFFE1, AURI_MOD_CAPS_LOCK, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up));
        auri_destroy(rt);
    }
}

#[test]
fn t11_secret_letter_passthrough_no_mode_write() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_e_content_type_changed(rt, sid, 1, AURI_HINT_PASSWORD, 0, AURI_DIR_AUTO);
        let letter = key(rt, sid, 2, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(letter.commit.is_null());
        assert!(is_native(letter));
        auri_destroy(rt);
    }
}

#[test]
fn t12_caps_event_lock_bit_does_not_drive_overlay() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let caps = key(rt, sid, 1, 0xFFE5, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(caps.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(caps.commit.is_null());
        assert!(is_native(caps));
        auri_destroy(rt);
    }
}

#[test]
fn t14_two_caps_presses_flip_overlay_keep_native() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0xFFE5, 0, 1);
        let _ = key(rt, sid, 2, 0xFFE5, AURI_MOD_CAPS_LOCK, 0);
        let on = key(rt, sid, 3, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(on.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(on.commit.is_null());
        assert!(is_native(on));
        let _ = key(rt, sid, 4, 0xFFE5, AURI_MOD_CAPS_LOCK, 1);
        let _ = key(rt, sid, 5, 0xFFE5, 0, 0);
        let off = key(rt, sid, 6, 0x0062, 0, 1);
        assert_eq!(off.disposition, AURI_DISPO_CONSUMED);
        assert!(off.commit.is_null());
        assert!(is_native(off));
        auri_destroy(rt);
    }
}

#[test]
fn t16_l1_native_punct_and_digit_passthrough_no_ime_commit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let comma = key(rt, sid, 1, 0x002c, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(comma.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(comma.commit.is_null());
        assert!(is_native(comma));
        let period = key(rt, sid, 2, 0x002e, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(period.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(period.commit.is_null());
        let lt = key(rt, sid, 3, 0x002c, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(lt.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(lt.commit.is_null());
        let digit = key(rt, sid, 4, 0x0031, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(digit.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(digit.commit.is_null());
        assert!(digit.candidates.is_null());
        auri_destroy(rt);
    }
}

#[test]
fn t18_l1_shift_space_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let down = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(down.disposition, AURI_DISPO_PASSED_THROUGH);
        let space = key(rt, sid, 2, 0x0020, AURI_MOD_SHIFT | AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(space.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(space.commit.is_null());
        let up = key(rt, sid, 3, 0xFFE1, AURI_MOD_CAPS_LOCK, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up));
        auri_destroy(rt);
    }
}

#[test]
fn t19_caps_repeat_does_not_second_revoke() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0x006e, 0, 1);
        let _ = key(rt, sid, 2, 0x0069, 0, 1);
        let first = key(rt, sid, 3, 0xFFE5, 0, 1);
        assert_eq!(first.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(first.commit.is_null());
        assert!(first.preedit.is_null());
        assert!(is_native(first));
        let g1 = if first.epoch.is_null() {
            0
        } else {
            (*first.epoch).composition_generation
        };
        let repeat = key(rt, sid, 4, 0xFFE5, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(repeat.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(repeat.commit.is_null());
        let g2 = if repeat.epoch.is_null() {
            0
        } else {
            (*repeat.epoch).composition_generation
        };
        assert_eq!(g1, g2, "repeat Caps must not FactTransition composition");
        auri_destroy(rt);
    }
}

#[test]
fn t20_focus_in_isolated_shift_up_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_e_focus(rt, sid, 1, 1, AURI_FOCUS_ENTER);
        let up = key(rt, sid, 2, 0xFFE1, 0, 0);
        assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up));
        auri_destroy(rt);
    }
}

#[test]
fn t21_kp_left_is_ctrlk_kp_4_is_digit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let left = key(rt, sid, 1, 0xFF96, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(left.disposition, AURI_DISPO_PASSED_THROUGH);
        assert_ne!(commit_of(left).as_deref(), Some("4"));
        assert!(left.commit.is_null());
        let four = key(rt, sid, 2, 0xFFB4, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(four.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(four.commit.is_null());
        auri_destroy(rt);
    }
}

/// Clicking the IME panel typically FocusOut first. Synthetic Shift then
/// hits the stash window and never arms. The panel must use ToggleInputMode.
#[test]
fn panel_toggle_input_mode_while_unfocused_sticks() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_e_focus(rt, sid, 1, 0, AURI_FOCUS_LEAVE);
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(is_direct(out));
        let _ = auri_e_focus(rt, sid, 2, 1, AURI_FOCUS_ENTER);
        let letter = key(rt, sid, 3, 0x0061, 0, 1);
        assert!(
            is_direct(letter),
            "panel ToggleInputMode must stick after FocusIn; mode={:#x}",
            letter.mode
        );
        assert!(!is_native(letter));
        auri_destroy(rt);
    }
}

#[test]
fn simulated_shift_tap_while_unfocused_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_e_focus(rt, sid, 1, 0, AURI_FOCUS_LEAVE);
        let _ = key(rt, sid, 2, 0xFFE1, AURI_MOD_SHIFT, 1);
        let _ = key(rt, sid, 3, 0xFFE1, 0, 0);
        let _ = auri_e_focus(rt, sid, 4, 1, AURI_FOCUS_ENTER);
        let letter = key(rt, sid, 5, 0x0061, 0, 1);
        assert_eq!(letter.disposition, AURI_DISPO_CONSUMED);
        assert!(is_native(letter));
        auri_destroy(rt);
    }
}

#[test]
fn activate_reapplies_configured_native_mode() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(is_direct(out));
        // 切换输入法/激活：采用配置默认（CoreConfig::default init_chinese=true）。
        assert_eq!(auri_activate(rt, sid, core::ptr::null()), AURI_SUCCESS);
        let letter = key(rt, sid, 1, 0x0061, 0, 1);
        assert!(
            is_native(letter),
            "activate must reapply configured Native/Chinese; mode={:#x}",
            letter.mode
        );
        auri_destroy(rt);
    }
}

/// 0005/0006: ToggleInputMode into Native while \(L=1\) is forbidden (I24-zh).
#[test]
fn panel_toggle_does_not_enter_native_while_lamp_on() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1);
        let _ = key(rt, sid, 2, 0xFFE1, 0, 0);
        let _ = key(rt, sid, 3, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(is_direct(out), "L=1 must not ToggleInputMode into Native");
        assert!(!is_native(out));
        auri_destroy(rt);
    }
}

#[test]
fn panel_toggle_does_not_leave_native_while_lamp_on() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0x0061, AURI_MOD_CAPS_LOCK, 1);
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(
            is_native(out),
            "L=1 must not ToggleInputMode (0005 lamp off)"
        );
        assert!(!is_direct(out));
        auri_destroy(rt);
    }
}

/// Caps Down LOCK is pre-toggle. After turning the lamp on, panel 中/英
/// must not flip Native → Direct before the next letter.
#[test]
fn caps_down_then_panel_toggle_stays_native() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = key(rt, sid, 1, 0xFFE5, 0, 1);
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(is_native(out));
        assert!(!is_direct(out));
        auri_destroy(rt);
    }
}

/// Caps lamp on + digit 8: IME MUST NOT Consume+Commit. A consumed press
/// leaves Wayland/IBus auto-repeating `8888…` until the next key.
#[test]
fn t22_l1_native_digit8_repeat_downs_do_not_ime_commit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let first = key(rt, sid, 1, 0x0038, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(first.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(first.commit.is_null());
        assert!(is_native(first));
        let repeat = key(rt, sid, 2, 0x0038, AURI_MOD_CAPS_LOCK, 1);
        assert_eq!(repeat.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(repeat.commit.is_null());
        assert!(is_native(repeat));
        auri_destroy(rt);
    }
}

/// Gap A / Issue 0001: 孤立 Shift Tap 到期后，`auri_advance`（时钟驱动）必须在
/// 无后续按键的情况下完成 Native→Direct 迁移并上屏 preedit。
#[test]
fn t23_shift_tap_timeout_advances_to_direct_and_commits_preedit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        // 组合 preedit = "ni"
        assert_eq!(
            key(rt, sid, 1, 0x006e, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 2, 0x0069, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        // 孤立 Shift Tap：DOWN 透传 + UP 透传（UP 设 pending_tap_deadline）
        assert_eq!(
            key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 4, 0xFFE1, 0, 0).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        // 等待 Double-Tap 窗口（250ms）过期，期间无任何按键
        std::thread::sleep(std::time::Duration::from_millis(300));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let out = &*auri_advance(rt, sid, now);
        assert!(is_direct(out), "timeout advance must toggle to Direct");
        assert_eq!(
            commit_of(out).as_deref(),
            Some("ni"),
            "timeout advance must commit the pending preedit"
        );
        auri_destroy(rt);
    }
}

/// 组合态下孤立 Shift Tap 由后续字母决议时：同一帧必须上屏 raw preedit，
/// 再透传该字母（Direct），不得丢弃未转换拼音。
#[test]
fn t23b_shift_tap_resolved_by_letter_commits_preedit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0x006e, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 2, 0x0069, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 4, 0xFFE1, 0, 0).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        // 窗口内下一字母 → Single Tap 确认：Commit("ni") + Direct 透传 'a'
        let letter = key(rt, sid, 5, 0x0061, 0, 1);
        assert!(
            is_direct(letter),
            "letter after Shift tap must land in Direct"
        );
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert_eq!(
            commit_of(letter).as_deref(),
            Some("ni"),
            "Native→Direct while composing must commit raw pinyin, got {:?}",
            commit_of(letter)
        );
        auri_destroy(rt);
    }
}

/// 面板中/英切换（同步路径）同样必须在同一帧内 commit preedit，
/// 不能因 transition 发生在 dispatch 之外而丢失 Commit。
#[test]
fn t24_panel_toggle_commits_preedit() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0x006e, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        assert_eq!(
            key(rt, sid, 2, 0x0069, 0, 1).disposition,
            AURI_DISPO_CONSUMED
        );
        let out = &*auri_toggle_input_mode(rt, sid);
        assert!(is_direct(out), "panel toggle must switch to Direct");
        assert_eq!(
            commit_of(out).as_deref(),
            Some("ni"),
            "panel toggle must commit the pending preedit"
        );
        auri_destroy(rt);
    }
}

/// Double Shift（窗口内第二次 DOWN）必须取消 pending tap、透传宿主，且不切模式——
/// 即使随后 clock-driven `auri_advance` 到期也不 toggle。
#[test]
fn t25_double_shift_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 2, 0xFFE1, 0, 0).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let up2 = key(rt, sid, 4, 0xFFE1, 0, 0);
        assert_eq!(up2.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up2), "double Shift must NOT toggle to Direct");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let out = &*auri_advance(rt, sid, now);
        assert!(is_native(out), "double Shift advance must NOT toggle");
        auri_destroy(rt);
    }
}

/// Triple Shift（连击 3 次）也不得切换：突发期间所有 Shift 透传宿主，不武装、不 toggle。
#[test]
fn t26_triple_shift_does_not_toggle() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        for eid in 1..=5 {
            let press = eid % 2 == 1;
            let mods = if press { AURI_MOD_SHIFT } else { 0 };
            let up = key(rt, sid, eid, 0xFFE1, mods, if press { 1 } else { 0 });
            assert_eq!(up.disposition, AURI_DISPO_PASSED_THROUGH);
        }
        let up3 = key(rt, sid, 6, 0xFFE1, 0, 0);
        assert_eq!(up3.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up3), "triple Shift must NOT toggle to Direct");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let out = &*auri_advance(rt, sid, now);
        assert!(is_native(out), "triple Shift advance must NOT toggle");
        auri_destroy(rt);
    }
}

/// 突发惰性过期回归：宿主无定时器（不调用 `auri_advance`）时，Double-Tap 突发
/// 必须在下一个按键事件到达时惰性过期——新的孤立 Shift Tap 重新进入单击消歧
/// 窗口，并可在窗口到期后确认 Single Tap → Native 切 Direct。
/// 缺陷期行为：突发永不退出，后续 Shift 单击全被当连击透传，中英切换永久失效。
#[test]
fn t27_double_tap_burst_expires_lazily_on_lone_shift_tap() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        // Double Tap：两次 Shift 单击全部透传宿主，不 toggle，进入突发
        assert_eq!(
            key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 2, 0xFFE1, 0, 0).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        assert_eq!(
            key(rt, sid, 3, 0xFFE1, AURI_MOD_SHIFT, 1).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let up2 = key(rt, sid, 4, 0xFFE1, 0, 0);
        assert_eq!(up2.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up2), "double Shift must NOT toggle");
        // 宿主无定时器：不调用 auri_advance，静默超过消歧窗口（250ms）
        std::thread::sleep(std::time::Duration::from_millis(300));
        // 新的孤立 Shift Tap：突发必须惰性退出，本次按键按单击重新武装
        let down3 = key(rt, sid, 5, 0xFFE1, AURI_MOD_SHIFT, 1);
        assert_eq!(down3.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(down3), "lazy burst exit must not toggle");
        let up3 = key(rt, sid, 6, 0xFFE1, 0, 0);
        assert_eq!(up3.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(up3), "single-tap confirmation is still pending");
        // 单击窗口到期 → 时钟驱动确认 Single Tap
        std::thread::sleep(std::time::Duration::from_millis(300));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let out = &*auri_advance(rt, sid, now);
        assert!(
            is_direct(out),
            "lone Shift tap after burst expiry must toggle to Direct"
        );
        auri_destroy(rt);
    }
}
