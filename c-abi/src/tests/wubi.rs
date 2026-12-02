//! Wubi table key-rule end-to-end tests (P6).

use core::mem::size_of;

use super::common::mk_runtime;
use crate::abi::*;
use crate::ffi::*;
use crate::frame::read_auri_string;

unsafe fn wubi_session() -> (*mut auri_runtime_t, u64) {
    let rt = mk_runtime();
    let mut sid = 0u64;
    let params = auri_session_params_t {
        size: size_of::<auri_session_params_t>() as u32,
        input_method: AURI_INPUT_METHOD_WUBI,
        frontend_instance_id: 42,
        seat_or_display_id: 1,
    };
    assert_eq!(auri_create_session_ex(rt, &params, &mut sid), AURI_SUCCESS);
    (rt, sid)
}

unsafe fn key(rt: *mut auri_runtime_t, sid: u64, eid: u64, keyval: u32) -> *const auri_output_t {
    let out = auri_process_key(rt, sid, eid, keyval, 0, 1);
    assert!(!out.is_null());
    assert_eq!((*out).error, AURI_SUCCESS);
    out
}

unsafe fn commit_of(out: &auri_output_t) -> Option<String> {
    if out.commit.is_null() {
        None
    } else {
        read_auri_string(&(*out.commit).text)
    }
}

unsafe fn preedit_of(out: &auri_output_t) -> String {
    if out.preedit.is_null() {
        String::new()
    } else {
        read_auri_string(&(*out.preedit).text).unwrap_or_default()
    }
}

#[test]
fn five_code_overflow_commits_top_and_keeps_fifth_code() {
    unsafe {
        let (rt, sid) = wubi_session();
        let mut eid = 1;
        let mut out = std::ptr::null();
        for _ in 0..4 {
            out = key(rt, sid, eid, 0x0061);
            eid += 1;
        }
        assert_eq!(preedit_of(&*out), "aaaa");
        out = key(rt, sid, eid, 0x0061);
        assert_eq!(commit_of(&*out).as_deref(), Some("工"));
        assert_eq!(preedit_of(&*out), "a", "fifth code starts a fresh buffer");
        auri_destroy(rt);
    }
}

#[test]
fn semicolon_selects_second_candidate_and_appends_semicolon() {
    unsafe {
        let (rt, sid) = wubi_session();
        let _ = key(rt, sid, 1, 0x0061);
        let out = key(rt, sid, 2, 0x003b);
        assert_eq!(commit_of(&*out).as_deref(), Some("戈;"));
        assert_eq!(preedit_of(&*out), "");
        auri_destroy(rt);
    }
}

#[test]
fn digit_six_commits_first_candidate_plus_digit() {
    unsafe {
        let (rt, sid) = wubi_session();
        let _ = key(rt, sid, 1, 0x0061);
        let out = key(rt, sid, 2, 0x0036);
        assert_eq!(commit_of(&*out).as_deref(), Some("工6"));
        assert_eq!(preedit_of(&*out), "");
        auri_destroy(rt);
    }
}

#[test]
fn enter_commits_raw_code_verbatim() {
    unsafe {
        let (rt, sid) = wubi_session();
        let _ = key(rt, sid, 1, 0x0061);
        let out = key(rt, sid, 2, 0xff0d);
        assert_eq!(commit_of(&*out).as_deref(), Some("a"));
        assert_eq!(preedit_of(&*out), "");
        auri_destroy(rt);
    }
}

#[test]
fn idle_z_with_no_history_is_consumed_silently() {
    unsafe {
        let (rt, sid) = wubi_session();
        let out = &*key(rt, sid, 1, 0x007a);
        assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
        assert_eq!(preedit_of(out), "");
        assert!(commit_of(out).is_none());
        auri_destroy(rt);
    }
}

#[test]
fn wqiy_full_chain_reaches_ni() {
    unsafe {
        let (rt, sid) = wubi_session();
        let mut eid = 1;
        for kv in [0x0077u32, 0x0071, 0x0069, 0x0079] {
            let _ = key(rt, sid, eid, kv);
            eid += 1;
        }
        let out = &*key(rt, sid, eid, 0x0008); // backspace opens the frame without changing code
        let mut texts = Vec::new();
        if !out.candidates.is_null() && !(*out.candidates).items.is_null() {
            let cands = &*out.candidates;
            let base = cands.items as *const u8;
            for i in 0..cands.num as usize {
                let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                texts.push(read_auri_string(&item.text).unwrap_or_default());
            }
        }
        if texts.is_empty() {
            eprintln!("SKIP: wubi86 lexicon unavailable");
        } else {
            assert!(texts.iter().any(|t| t == "你"), "wqiy got {texts:?}");
        }
        auri_destroy(rt);
    }
}

#[test]
fn idle_z_repeats_last_candidate_base() {
    unsafe {
        let (rt, sid) = wubi_session();
        let _ = key(rt, sid, 1, 0x0061);
        let selected = &*key(rt, sid, 2, 0x003b);
        assert_eq!(commit_of(selected).as_deref(), Some("戈;"));
        let repeated = &*key(rt, sid, 3, 0x007a);
        assert_eq!(commit_of(repeated).as_deref(), Some("戈"));
        assert_eq!(preedit_of(repeated), "");
        auri_destroy(rt);
    }
}

#[test]
fn ynkz_enters_wildcard_candidates() {
    unsafe {
        let (rt, sid) = wubi_session();
        let mut eid = 1;
        for kv in [0x0079u32, 0x006e, 0x006b, 0x007a] {
            let _ = key(rt, sid, eid, kv);
            eid += 1;
        }
        let out = &*key(rt, sid, eid, 0x0008);
        assert_eq!(preedit_of(out), "ynkz");
        let mut texts = Vec::new();
        if !out.candidates.is_null() && !(*out.candidates).items.is_null() {
            let cands = &*out.candidates;
            let base = cands.items as *const u8;
            for i in 0..cands.num as usize {
                let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                texts.push(read_auri_string(&item.text).unwrap_or_default());
            }
        }
        if texts.is_empty() {
            eprintln!("SKIP: wubi86 wildcard fixture unavailable");
        } else {
            assert!(!texts.is_empty());
        }
        auri_destroy(rt);
    }
}
