//! Host URL/Email temporary Direct overlay (CONTENT_TYPE Capability gated).

use core::mem::size_of;

use auri_capabilities::platform::IBUS_DEFAULT_LEVELS;

use super::common::mk_runtime;
use crate::abi::*;
use crate::ffi::*;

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

fn is_native(out: &auri_output_t) -> bool {
    out.mode & AURI_MODE_NATIVE != 0
}

fn is_direct(out: &auri_output_t) -> bool {
    out.mode & AURI_MODE_DIRECT != 0
}

unsafe fn activate_ibus_caps(rt: *mut auri_runtime_t, sid: auri_session_id_t) {
    let caps = auri_caps_t {
        size: size_of::<auri_caps_t>() as u32,
        levels: IBUS_DEFAULT_LEVELS,
    };
    assert_eq!(auri_activate(rt, sid, &caps), AURI_SUCCESS);
}

#[test]
fn email_field_enters_temporary_direct_when_content_type_supported() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        activate_ibus_caps(rt, sid);

        let frame = &*auri_e_content_type_changed(rt, sid, 1, AURI_HINT_EMAIL, 0, AURI_DIR_AUTO);
        assert!(
            is_direct(frame),
            "EMAIL + CONTENT_TYPE FULL must paint temporary Direct"
        );

        // Digit under Direct: PassedThrough (not candidate select).
        let digit = key(rt, sid, 2, 0x0031, 0, 1);
        assert_eq!(digit.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_direct(digit));

        // Leave to ordinary text → restore Native.
        let leave = &*auri_e_content_type_changed(rt, sid, 3, 0, 0, AURI_DIR_AUTO);
        assert!(is_native(leave), "ordinary text restores stashed Native");
        auri_destroy(rt);
    }
}

#[test]
fn url_field_enters_temporary_direct() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        activate_ibus_caps(rt, sid);

        let frame = &*auri_e_content_type_changed(rt, sid, 1, AURI_HINT_URL, 0, AURI_DIR_AUTO);
        assert!(is_direct(frame));
        auri_destroy(rt);
    }
}

#[test]
fn without_content_type_capability_email_hint_does_not_force_direct() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        // No auri_activate → CONTENT_TYPE stays Unknown → no host Direct overlay.
        let frame = &*auri_e_content_type_changed(rt, sid, 1, AURI_HINT_EMAIL, 0, AURI_DIR_AUTO);
        assert!(
            is_native(frame),
            "Unknown CONTENT_TYPE must not invent temporary Direct"
        );
        auri_destroy(rt);
    }
}

#[test]
fn password_hint_stays_native_mode_field() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        activate_ibus_caps(rt, sid);
        let frame =
            &*auri_e_content_type_changed(rt, sid, 1, AURI_HINT_PASSWORD, 0, AURI_DIR_AUTO);
        assert!(
            is_native(frame),
            "Password/Secret must not write InputMode::Direct"
        );
        let letter = key(rt, sid, 2, 0x0061, 0, 1);
        assert_eq!(letter.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(is_native(letter));
        auri_destroy(rt);
    }
}
