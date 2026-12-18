//! ABI v5 alignment tests (Amendment 0002).

use core::ffi::c_void;
use core::mem::size_of;

use super::common::{empty_callbacks, mk_runtime};
use crate::abi::*;
use crate::ffi::*;
use crate::frame::{oom_frame, read_auri_string};

/// 词库不可用（无 v7 产物 / 冒烟模式 / 加载失败）时返回 true，调用方应 SKIP。
///
/// 本文件走完整 C ABI，拿不到 `abi::shim::session` 的测试内部件，故用一次真实
/// 会话探测：喂 "nihao"，任一中间态出现**词库候选**即视为可用（ni / 你好 是任何
/// 拼音词库的最低命中面）。判据是「候选含汉字且去 `'` 分隔后不等于 preedit」：
/// 无词库时解码器仍会给出「原始拼音兜底候选」（纯 ASCII，如 `nih`），而 preedit
/// 带音节分隔符（`ni'h`）——仅比 `text != preedit` 会把兜底候选误判为词库候选
/// （历史 bug：干净 CI 上探测恒为真、用例本体在无词库下硬失败）。
/// 探测会话用完即销毁，不影响用例本体；判定不可用时打印一行 SKIP 说明。
fn lexicon_unavailable() -> bool {
    // 冒烟模式（make test-fast）：解析链显式 Disabled，确定性跳过，不建探测会话。
    if std::env::var("AURI_LEXICON_ROOT").is_ok_and(|v| v.is_empty()) {
        eprintln!("SKIP: AURI_LEXICON_ROOT='' 显式禁用词库（冒烟模式）");
        return true;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        let mut usable = false;
        if auri_create_session(rt, &mut sid) == AURI_SUCCESS {
            let mut eid = 1u64;
            for kv in [0x006Eu32, 0x0069, 0x0068, 0x0061, 0x006F] {
                // 'n', 'i', 'h', 'a', 'o'
                let out = &*auri_process_key(rt, sid, eid, kv, 0, 1);
                eid += 1;
                let preedit = if out.preedit.is_null() {
                    String::new()
                } else {
                    read_auri_string(&(*out.preedit).text).unwrap_or_default()
                };
                if out.candidates.is_null() || (*out.candidates).items.is_null() {
                    continue;
                }
                let cands = &*out.candidates;
                let base = cands.items as *const u8;
                for i in 0..cands.num as usize {
                    let item =
                        &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                    let text = read_auri_string(&item.text).unwrap_or_default();
                    let has_cjk = text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
                    if has_cjk && text.replace('\'', "") != preedit.replace('\'', "") {
                        usable = true;
                    }
                }
            }
        }
        auri_destroy(rt);
        if !usable {
            eprintln!(
                "SKIP: 词库不可用（nihao 探测无候选；AURI_LEXICON_ROOT={:?}）",
                std::env::var("AURI_LEXICON_ROOT").ok()
            );
        }
        !usable
    }
}

/// 端到端回归：真实 KeyDown 序列 n→nh→nha→nhao 必须在最终帧把「你好」
/// 放在槽 0。覆盖 Stage A、增量 DecodeEngine、Scheduler 投影和 C ABI 物化。
#[test]
fn mixed_nhao_key_sequence_has_你好_in_slot0() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let mut final_out = std::ptr::null();
        for (i, kv) in [0x006Eu32, 0x0068, 0x0061, 0x006F].into_iter().enumerate() {
            final_out = auri_process_key(rt, sid, i as u64 + 1, kv, 0, 1);
            assert!(!final_out.is_null());
            assert_eq!((*final_out).error, AURI_SUCCESS);
        }

        let out = &*final_out;
        assert!(!out.candidates.is_null(), "nhao 最终帧必须有候选");
        let cands = &*out.candidates;
        assert!(cands.num > 0 && !cands.items.is_null());
        let first = &*(cands.items as *const auri_candidate_t);
        let text = read_auri_string(&first.text).expect("slot 0 utf8");
        assert_eq!(text, "你好", "nhao 槽 0 必须是「你好」");

        auri_destroy(rt);
    }
}

/// 长句逐键端到端回归：即使 DecodeEngine 在生产预算内触发 deadline，
/// 最终帧也必须保住由多个词组成的全覆盖句子，而非退化成前缀词阶梯。
/// 首字同音通道回归：`aihuabing` 的 N-best 必须保留「爱滑冰」。
/// 真实词库不可用时 SKIP（与其他 fidelity 用例一致）。
#[test]
fn aihuabing_keeps_first_char_homophone_candidate() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let mut final_out = std::ptr::null();
        for (i, byte) in "aihuabing".bytes().enumerate() {
            final_out = auri_process_key(rt, sid, i as u64 + 1, u32::from(byte), 0, 1);
            assert!(!final_out.is_null());
            assert_eq!((*final_out).error, AURI_SUCCESS);
        }

        let out = &*final_out;
        assert!(!out.candidates.is_null(), "aihuabing 最终帧必须有候选");
        let cands = &*out.candidates;
        let mut texts = Vec::new();
        let base = cands.items as *const u8;
        for i in 0..cands.num as usize {
            let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
            texts.push(read_auri_string(&item.text).unwrap_or_default());
        }
        assert!(
            texts.iter().any(|t| t == "爱滑冰"),
            "aihuabing 必须包含「爱滑冰」，实际：{texts:?}"
        );
        auri_destroy(rt);
    }
}

#[test]
fn long_sentence_key_sequence_keeps_full_composition_in_slot0() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let input = "wozaibeijingdaxuefujindaqiu";
        let mut final_out = std::ptr::null();
        for (i, byte) in input.bytes().enumerate() {
            final_out = auri_process_key(rt, sid, i as u64 + 1, u32::from(byte), 0, 1);
            assert!(!final_out.is_null());
            assert_eq!((*final_out).error, AURI_SUCCESS);
        }

        let out = &*final_out;
        assert!(!out.candidates.is_null(), "长句最终帧必须有候选");
        let cands = &*out.candidates;
        assert!(cands.num > 0 && !cands.items.is_null());
        let first = &*(cands.items as *const auri_candidate_t);
        let text = read_auri_string(&first.text).expect("slot 0 utf8");
        assert_eq!(text, "我在北京大学附近打球", "长句槽 0 必须是完整组合句");

        auri_destroy(rt);
    }
}

#[test]
fn disposition_reserved_values_are_never_emitted() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let out = &*auri_process_key(rt, sid, 1, 0x0061, 0, 1);
        assert!(
            out.disposition == AURI_DISPO_PASSED_THROUGH || out.disposition == AURI_DISPO_CONSUMED
        );
        assert_ne!(out.disposition, AURI_DISPO_DEFERRED);
        assert_ne!(out.disposition, AURI_DISPO_STASHED);
        assert!(out.frame_id != 0);
        assert_eq!(out.execution_state, AURI_EXEC_COMPLETE);
        auri_destroy(rt);
    }
}

#[test]
fn oom_frame_is_static_conservative() {
    let out = unsafe { &*oom_frame() };
    assert_eq!(out.disposition, AURI_DISPO_PASSED_THROUGH);
    assert_eq!(out.error, AURI_ERR_NO_MEMORY);
    assert!(out.preedit.is_null());
    assert!(out.candidates.is_null());
    assert!(out.commit.is_null());
    assert!(out.prediction.is_null());
}

#[test]
fn event_id_rejects_regression() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let first = &*auri_process_key(rt, sid, 10, 0x0061, 0, 1);
        assert!(
            first.error == AURI_SUCCESS
                || first.disposition == AURI_DISPO_CONSUMED
                || first.disposition == AURI_DISPO_PASSED_THROUGH
        );
        let regress = &*auri_process_key(rt, sid, 9, 0x0061, 0, 1);
        assert_eq!(regress.error, AURI_ERR_INVALID_ARG);
        assert_eq!(regress.disposition, AURI_DISPO_PASSED_THROUGH);
        auri_destroy(rt);
    }
}

#[test]
fn event_id_rejects_duplicate() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let first = &*auri_process_key(rt, sid, 4, 0x0061, 0, 1);
        assert_eq!(first.error, AURI_SUCCESS);
        let dup = &*auri_process_key(rt, sid, 4, 0x0061, 0, 1);
        assert_eq!(dup.error, AURI_ERR_INVALID_ARG);
        assert_eq!(dup.disposition, AURI_DISPO_PASSED_THROUGH);
        auri_destroy(rt);
    }
}

#[test]
fn event_id_rejects_jump_beyond_window() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let first = &*auri_process_key(rt, sid, 1, 0x0061, 0, 1);
        assert_eq!(first.error, AURI_SUCCESS);
        let jump = &*auri_process_key(
            rt,
            sid,
            1 + kernel::protocol::epoch::EVENT_ID_DEDUP_WINDOW + 1,
            0x0061,
            0,
            1,
        );
        assert_eq!(jump.error, AURI_ERR_INVALID_ARG);
        let ok = &*auri_process_key(
            rt,
            sid,
            1 + kernel::protocol::epoch::EVENT_ID_DEDUP_WINDOW,
            0x0061,
            0,
            1,
        );
        assert_eq!(ok.error, AURI_SUCCESS);
        auri_destroy(rt);
    }
}

#[test]
fn session_params_require_frontend_instance() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        let mut params = auri_session_params_t {
            size: size_of::<auri_session_params_t>() as u32,
            input_method: 0,
            frontend_instance_id: 0,
            seat_or_display_id: 1,
        };
        assert_eq!(
            auri_create_session_ex(rt, &params, &mut sid),
            AURI_ERR_INVALID_ARG
        );
        params.frontend_instance_id = 42;
        assert_eq!(auri_create_session_ex(rt, &params, &mut sid), AURI_SUCCESS);
        auri_destroy(rt);
    }
}

#[test]
fn host_outcome_unknown_keeps_inflight() {
    {
        let mut cb = empty_callbacks();
        unsafe extern "C" fn fake_delete(
            _ctx: *mut c_void,
            _sid: auri_session_id_t,
            _serial: auri_serial_t,
            _before: auri_len_t,
            _after: auri_len_t,
        ) -> auri_status_t {
            AURI_SUCCESS
        }
        cb.delete_surrounding = Some(fake_delete);
        let mut hc = crate::abi::shim::host::HostCommand::new(&cb, core::ptr::null_mut());
        assert_eq!(
            hc.delete_surrounding_at(1, 11, 1, 0, 0),
            crate::abi::shim::host::HostDispatchResult::Submitted
        );
        let serial = 11;
        assert_eq!(
            hc.complete(serial, 0, AURI_HOST_OP_UNKNOWN, AURI_ERR_TIMEOUT),
            AURI_SUCCESS
        );
        assert_eq!(
            hc.complete(serial, 0, AURI_HOST_OP_SUBMITTED, AURI_SUCCESS),
            AURI_SUCCESS
        );
        assert_eq!(hc.ack(serial, AURI_SUCCESS), AURI_SUCCESS);
        assert_eq!(hc.ack(serial, AURI_SUCCESS), AURI_ERR_INVALID_ARG);
    }
}

#[test]
fn v4_callback_table_is_accepted() {
    unsafe {
        let mut cb = empty_callbacks();
        cb.size = AURI_HOST_CALLBACKS_V4_SIZE;
        let mut rt: *mut auri_runtime_t = core::ptr::null_mut();
        assert_eq!(
            auri_create(&cb, core::ptr::null_mut(), &mut rt),
            AURI_SUCCESS
        );
        auri_destroy(rt);
    }
}

#[test]
fn presented_frame_is_observational() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let obs = auri_presented_frame_t {
            size: size_of::<auri_presented_frame_t>() as u32,
            _reserved0: 0,
            event_id: 3,
            frame_id: 1,
            context_generation: 1,
            platform_object_generation: 1,
            evidence: AURI_SUCCESS,
            _pad: 0,
        };
        let out = &*auri_e_presented_frame(rt, sid, &obs);
        assert_eq!(out.disposition, AURI_DISPO_PASSED_THROUGH);
        assert_eq!(out.error, AURI_SUCCESS);
        auri_destroy(rt);
    }
}

#[test]
fn platform_disposition_never_leaks_reserved() {
    assert_eq!(platform_disposition(0), AURI_DISPO_PASSED_THROUGH);
    assert_eq!(platform_disposition(1), AURI_DISPO_CONSUMED);
    assert_eq!(platform_disposition(2), AURI_DISPO_PASSED_THROUGH);
    assert_eq!(platform_disposition(3), AURI_DISPO_PASSED_THROUGH);
}

#[test]
fn header_and_rust_sizes_match() {
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<auri_output_t>(), 88);
        assert_eq!(size_of::<auri_host_callbacks_t>(), 104);
        assert_eq!(size_of::<auri_session_params_t>(), 24);
        assert_eq!(AURI_ABI_VERSION, 5);
    }
}

unsafe fn epoch_of(out: &auri_output_t) -> &auri_epoch_t {
    assert!(!out.epoch.is_null());
    &*out.epoch
}

#[test]
fn composition_generation_is_not_state_epoch_and_skips_passthrough() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let first = &*auri_process_key(rt, sid, 1, 0x0061, 0, 1); // 'a'
        assert_eq!(first.disposition, AURI_DISPO_CONSUMED);
        let e1 = epoch_of(first);
        assert_eq!(e1.composition_generation, 1);
        assert_eq!(e1.context_generation, 0);

        let second = &*auri_process_key(rt, sid, 2, 0x0062, 0, 1); // 'b'
        assert_eq!(second.disposition, AURI_DISPO_CONSUMED);
        let e2 = epoch_of(second);
        assert_eq!(e2.composition_generation, 2);

        // F1: not composition-semantic; must not advance CompositionGeneration.
        let passthrough = &*auri_process_key(rt, sid, 3, 0xFFBE, 0, 1);
        assert_eq!(passthrough.disposition, AURI_DISPO_PASSED_THROUGH);
        assert_eq!(epoch_of(passthrough).composition_generation, 2);

        auri_destroy(rt);
    }
}

#[test]
fn frame_id_is_session_actor_issued_and_never_reused() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let first = &*auri_process_key(rt, sid, 1, 0x0061, 0, 1); // 'a'
        assert_eq!(first.disposition, AURI_DISPO_CONSUMED);
        assert_eq!(first.frame_id, 1);
        let first_id = first.frame_id;

        let second = &*auri_process_key(rt, sid, 2, 0x0062, 0, 1); // 'b'
        assert_eq!(second.disposition, AURI_DISPO_CONSUMED);
        let second_id = second.frame_id;
        assert_eq!(second_id, 2);
        assert!(second_id > first_id);

        let passthrough = &*auri_process_key(rt, sid, 3, 0xFFBE, 0, 1);
        assert_eq!(passthrough.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(passthrough.frame_id > second_id);

        auri_destroy(rt);
    }
}

#[test]
fn context_generation_is_wrapper_issued_not_focus_generation() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let _ = &*auri_process_key(rt, sid, 1, 0x0061, 0, 1);
        let composed =
            epoch_of(&*auri_process_key(rt, sid, 2, 0x0062, 0, 1)).composition_generation;

        let meta = auri_event_meta_t {
            size: size_of::<auri_event_meta_t>() as u32,
            _reserved0: 0,
            event_id: 3,
            context_generation: 7,
            platform_object_generation: 1,
        };
        let out = &*auri_e_focus_ex(rt, sid, &meta, 1, AURI_FOCUS_ENTER);
        let epoch = epoch_of(out);
        assert_eq!(epoch.context_generation, 7);
        assert_eq!(
            epoch.composition_generation, composed,
            "FocusIn must not paint FocusGeneration as composition_generation"
        );
        assert_ne!(epoch.context_generation, epoch.composition_generation);

        let regress = auri_event_meta_t {
            event_id: 4,
            context_generation: 6,
            ..meta
        };
        let rejected = &*auri_e_focus_ex(rt, sid, &regress, 1, AURI_FOCUS_ENTER);
        assert_eq!(rejected.error, AURI_ERR_STALE);
        assert_eq!(rejected.disposition, AURI_DISPO_PASSED_THROUGH);

        auri_destroy(rt);
    }
}

#[test]
fn platform_object_generation_regression_is_stale() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let meta = auri_event_meta_t {
            size: size_of::<auri_event_meta_t>() as u32,
            _reserved0: 0,
            event_id: 1,
            context_generation: 1,
            platform_object_generation: 4,
        };
        let out = &*auri_e_focus_ex(rt, sid, &meta, 1, AURI_FOCUS_ENTER);
        assert_eq!(out.error, AURI_SUCCESS);

        let regress = auri_event_meta_t {
            event_id: 2,
            context_generation: 1,
            platform_object_generation: 3,
            ..meta
        };
        let rejected = &*auri_e_focus_ex(rt, sid, &regress, 1, AURI_FOCUS_ENTER);
        assert_eq!(rejected.error, AURI_ERR_STALE);
        assert_eq!(rejected.disposition, AURI_DISPO_PASSED_THROUGH);

        auri_destroy(rt);
    }
}

#[test]
fn lone_shift_click_toggles_to_english_passthrough() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let press = (*auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1)).disposition;
        assert_eq!(
            press, AURI_DISPO_PASSED_THROUGH,
            "Shift press arms and is passed through (Shift Tap)"
        );

        let release = (*auri_process_key(rt, sid, 2, 0xFFE1, 0, 0)).disposition;
        assert_eq!(
            release, AURI_DISPO_PASSED_THROUGH,
            "lone Shift UP passes through (toggle deferred)"
        );

        let letter = &*auri_process_key(rt, sid, 3, 0x0061, 0, 1);
        assert_eq!(
            letter.disposition, AURI_DISPO_PASSED_THROUGH,
            "after Shift-click, letter is English host pass-through"
        );
        assert_eq!(
            letter.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
            AURI_MODE_DIRECT,
            "English CoreState must paint DIRECT after deferred toggle resolves"
        );

        auri_destroy(rt);
    }
}

#[test]
fn shift_plus_letter_is_not_a_mode_click() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let press = (*auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1)).disposition;
        assert_eq!(press, AURI_DISPO_PASSED_THROUGH);

        let letter = (*auri_process_key(rt, sid, 2, 0x0061, AURI_MOD_SHIFT, 1)).disposition;
        assert_eq!(
            letter, AURI_DISPO_CONSUMED,
            "Shift+letter opens a latin word, does not toggle mode"
        );

        let release = (*auri_process_key(rt, sid, 3, 0xFFE1, 0, 0)).disposition;
        assert_eq!(
            release, AURI_DISPO_PASSED_THROUGH,
            "Shift release after another key must not toggle"
        );

        let next = &*auri_process_key(rt, sid, 4, 0x0062, 0, 1);
        assert_eq!(
            next.disposition, AURI_DISPO_CONSUMED,
            "still Native compose after Shift+letter chord"
        );
        assert_eq!(
            next.mode & (AURI_MODE_DIRECT | AURI_MODE_NATIVE),
            AURI_MODE_NATIVE
        );

        auri_destroy(rt);
    }
}

#[test]
fn shift_plus_digit_at_stays_half_width_and_is_not_a_mode_click() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let press = (*auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1)).disposition;
        assert_eq!(
            press, AURI_DISPO_PASSED_THROUGH,
            "Shift press arms and is passed through (Shift Tap)"
        );

        // 中文标点模式：@ 保持半角（邮箱），不产出 ＠。
        // Shift 按下已被模式武装吞噬，符号须由 Runtime Consume+Commit 半角 @。
        let digit = &*auri_process_key(rt, sid, 2, 0x0032, AURI_MOD_SHIFT, 1);
        assert_eq!(
            digit.disposition, AURI_DISPO_CONSUMED,
            "Shift+2 must be consumed; host never sees unshifted 2"
        );
        assert!(!digit.commit.is_null());
        let text = read_auri_string(&(*digit.commit).text);
        assert_eq!(text.as_deref(), Some("@"), "email @ must stay half-width");

        let release = (*auri_process_key(rt, sid, 3, 0xFFE1, 0, 0)).disposition;
        assert_eq!(
            release, AURI_DISPO_PASSED_THROUGH,
            "Shift release after another key must not toggle"
        );

        auri_destroy(rt);
    }
}

#[test]
fn comma_commits_default_and_next_letter_is_fresh_preedit() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let mut eid = 1u64;
        for kv in [0x006Eu32, 0x0069] {
            let out = &*auri_process_key(rt, sid, eid, kv, 0, 1);
            assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
            eid += 1;
        }

        let comma = &*auri_process_key(rt, sid, eid, 0x002c, 0, 1);
        eid += 1;
        assert_eq!(
            comma.disposition, AURI_DISPO_CONSUMED,
            "composing comma must consume so CoreState is not rolled back"
        );
        assert!(!comma.commit.is_null());
        let committed = read_auri_string(&(*comma.commit).text).unwrap_or_default();
        assert_eq!(
            committed, "你，",
            "§31A Host Output Ordering: composing comma must commit the selected \
             phrase (你) THEN the full-width punct in host order (got {committed:?})"
        );
        assert!(
            comma.preedit.is_null()
                || read_auri_string(&(*comma.preedit).text)
                    .unwrap_or_default()
                    .is_empty(),
            "preedit must be cleared after comma commit"
        );

        let letter = &*auri_process_key(rt, sid, eid, 0x0061, 0, 1);
        assert_eq!(letter.disposition, AURI_DISPO_CONSUMED);
        assert!(!letter.preedit.is_null());
        let pre = read_auri_string(&(*letter.preedit).text).unwrap_or_default();
        assert_eq!(pre, "a", "must not revive ni as nia, got {pre:?}");

        auri_destroy(rt);
    }
}

/// 回归：输入 "nihao" 后紧跟逗号，必须把当前选中词条（你好）与逗号一起上屏，
/// 且只上屏一次、顺序为「词条 then 标点」。旧实现把每条 Commit 覆盖式写入单槽，
/// 只剩最后的标点（且宿主重复插入按键时表现为「两个逗号」）。
#[test]
fn nihao_followed_by_comma_commits_phrase_then_punct_once() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let mut eid = 1u64;
        for kv in [0x006Eu32, 0x0069, 0x0068, 0x0061, 0x006F] {
            let out = &*auri_process_key(rt, sid, eid, kv, 0, 1);
            assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
            eid += 1;
        }

        let comma = &*auri_process_key(rt, sid, eid, 0x002C, 0, 1);
        assert_eq!(comma.disposition, AURI_DISPO_CONSUMED);
        assert!(!comma.commit.is_null());
        let committed = read_auri_string(&(*comma.commit).text).unwrap_or_default();
        assert_eq!(
            committed, "你好，",
            "selected phrase AND comma must ride together in host order (got {committed:?})"
        );
        // 恰好一个逗号——不得出现「两个逗号」。
        assert_eq!(
            committed.matches('，').count(),
            1,
            "exactly one full-width comma expected (got {committed:?})"
        );

        // IBus 会对已吞噬键再送 KeyRelease：抬起不得产生第二次提交。
        let rel = &*auri_process_key(rt, sid, eid + 1, 0x002C, 0, 0);
        let rel_commit = if rel.commit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*rel.commit).text).unwrap_or_default()
        };
        assert!(
            rel_commit.is_empty(),
            "comma release must not re-commit (got {rel_commit:?})"
        );

        auri_destroy(rt);
    }
}

/// 回归（用户报告）：简拼 `wm` 后紧跟逗号必须只上屏一次「我们，」。
///
/// 报告现象是屏幕变成「我们，我们，」：组合中的词条被重复上屏，而不是先提交
/// 已选词条、再提交标点。REQ-PINYIN-HOST-ORDER / §31A I22 要求同一按键触发的
/// 多条 Commit 按文档序输出且互不覆盖：
///   - 覆盖式单槽 → 只剩「，」（旧缺陷）；
///   - 重复投递/重复上屏 → 「我们，我们，」（本回归防的缺陷）。
#[test]
fn wm_abbreviation_followed_by_comma_commits_once_in_host_order() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let mut eid = 1u64;
        for kv in [0x0077u32, 0x006D] {
            let out = &*auri_process_key(rt, sid, eid, kv, 0, 1);
            assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
            assert!(out.commit.is_null(), "composing key must not commit");
            eid += 1;
        }

        let comma = &*auri_process_key(rt, sid, eid, 0x002C, 0, 1);
        assert_eq!(comma.disposition, AURI_DISPO_CONSUMED);
        assert!(!comma.commit.is_null());
        let committed = read_auri_string(&(*comma.commit).text).unwrap_or_default();
        assert_eq!(
            committed, "我们，",
            "简拼 wm + 逗号必须按文档序一次上屏 (got {committed:?})"
        );
        assert_eq!(
            committed.matches('，').count(),
            1,
            "恰好一个全角逗号，不得重复 (got {committed:?})"
        );
        assert_eq!(
            committed.matches("我们").count(),
            1,
            "词条「我们」不得重复上屏 (got {committed:?})"
        );

        // 同一按键再送 KeyRelease（IBus 行为）：不得产生第二次提交。
        let rel = &*auri_process_key(rt, sid, eid + 1, 0x002C, 0, 0);
        let rel_commit = if rel.commit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*rel.commit).text).unwrap_or_default()
        };
        assert!(
            rel_commit.is_empty(),
            "comma release must not re-commit (got {rel_commit:?})"
        );

        auri_destroy(rt);
    }
}

#[test]
fn english_escape_toggles_back_to_chinese() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let _ = auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1);
        let _ = auri_process_key(rt, sid, 2, 0xFFE1, 0, 0);

        // Esc in Direct is passed through (no longer toggles to Native).
        let esc = (*auri_process_key(rt, sid, 3, 0xFF1B, 0, 1)).disposition;
        assert_eq!(
            esc, AURI_DISPO_PASSED_THROUGH,
            "Esc in Direct passes through to host"
        );

        // Still in Direct after Esc; letter is host pass-through.
        let letter = (*auri_process_key(rt, sid, 4, 0x0061, 0, 1)).disposition;
        assert_eq!(
            letter, AURI_DISPO_PASSED_THROUGH,
            "after Direct Esc, letter is still host pass-through"
        );

        auri_destroy(rt);
    }
}

#[test]
fn native_idle_comma_commits_fullwidth_regardless_of_punct_width() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let comma = &*auri_process_key(rt, sid, 1, 0x002c, 0, 1);
        assert_eq!(comma.disposition, AURI_DISPO_CONSUMED);
        assert!(!comma.commit.is_null());
        let committed = read_auri_string(&(*comma.commit).text).unwrap_or_default();
        assert_eq!(committed, "，", "Native idle punct is always Chinese comma");

        let digit = &*auri_process_key(rt, sid, 2, 0x0031, 0, 1);
        assert_eq!(
            digit.disposition, AURI_DISPO_PASSED_THROUGH,
            "Native digits stay half-width pass-through"
        );

        auri_destroy(rt);
    }
}

/// 现场回归：高置信 Emoji 走 ROW3 建议区，不进入 ROW2 候选页。
///
/// `weixiao` 的正常候选「微笑」必须留在 ROW2 槽 0；Emoji 只占建议区一个槽，
/// 数字键 6 采纳，提交文本只有图形本身。
#[test]
fn emoji_suggestion_stays_out_of_candidates_and_commits_glyph_only() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut eid = 1u64;
        let mut frame = std::ptr::null();
        for ch in "weixiao".chars() {
            frame = auri_process_key(rt, sid, eid, ch as u32, 0, 1);
            eid += 1;
        }
        let out = &*frame;
        assert!(!out.candidates.is_null(), "weixiao 必须有候选");
        let cands = &*out.candidates;
        assert!(cands.num >= 1, "weixiao 至少要有整词");
        let base = cands.items as *const u8;
        let item = |i: usize| -> String {
            let c = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
            read_auri_string(&c.text).unwrap_or_default()
        };
        assert_eq!(item(0), "微笑", "槽 0 仍是整词");

        let expected_emoji = auri_capabilities::emoji::embedded_catalog()
            .search("微笑")
            .into_iter()
            .find(|m| m.description == "微笑")
            .map(|m| m.emoji.to_string())
            .expect("微笑 应有 description 完全匹配的 Emoji");
        for i in 0..cands.num as usize {
            assert_ne!(item(i), expected_emoji, "Emoji 不得进入 ROW2 候选");
        }

        assert!(!out.suggestions.is_null(), "Emoji 应进入 ROW3 建议区");
        let suggestions: Vec<String> = (0..out.suggestion_count as usize)
            .map(|i| {
                let s = &*out.suggestions.add(i);
                read_auri_string(s).unwrap_or_default()
            })
            .collect();
        assert_eq!(
            suggestions.first(),
            Some(&expected_emoji),
            "空建议银行时 Emoji 先到先得占首槽: {suggestions:?}"
        );

        // ROW3 首槽 = 数字键 6；提交文本必须只有图形本身。
        let selected = &*auri_process_key(rt, sid, eid, 0x0036, 0, 1);
        assert!(!selected.commit.is_null(), "选中 Emoji 建议必须产生提交");
        let committed = read_auri_string(&(*selected.commit).text).unwrap_or_default();
        assert_eq!(
            committed, expected_emoji,
            "只上屏图标，不得带出「微笑」或描述"
        );

        auri_destroy(rt);
    }
}

/// Trie 变慢后 Emoji 不得占住同步队首。否则 `ta` 的槽 0 仍是「他」，
/// 空格却上屏「⭐ 星星」（数字键 1 才是「他」）。
#[test]
fn warm_trie_then_ta_space_commits_slot0_not_emoji() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut eid = 1u64;
        for kv in [
            0x006Eu32, 0x0069, 0x0068, 0x0061, 0x006F, 0x006D, 0x0061, 0x0061,
        ] {
            let _ = auri_process_key(rt, sid, eid, kv, 0, 1);
            eid += 1;
        }
        let _ = auri_process_key(rt, sid, eid, 0xFF1B, 0, 1);
        eid += 1;
        let mut frame = std::ptr::null();
        for kv in [0x0074u32, 0x0061] {
            frame = auri_process_key(rt, sid, eid, kv, 0, 1);
            eid += 1;
        }
        let out = &*frame;
        assert!(!out.candidates.is_null());
        let cands = &*out.candidates;
        assert!(cands.num > 0);
        let slot0 = &*(cands.items as *const auri_candidate_t);
        let shown = read_auri_string(&slot0.text).unwrap_or_default();
        assert_eq!(shown, "他");
        let space = &*auri_process_key(rt, sid, eid, 0x0020, 0, 1);
        assert!(!space.commit.is_null());
        let committed = read_auri_string(&(*space.commit).text).unwrap_or_default();
        assert_eq!(committed, shown);
        assert_ne!(committed, "⭐ 星星");
        auri_destroy(rt);
    }
}

#[test]
fn native_idle_backslash_commits_enumeration_comma() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        // 顿号由 \ 产出，不是 ,
        let out = &*auri_process_key(rt, sid, 1, 0x005c, 0, 1);
        assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
        assert!(!out.commit.is_null());
        let committed = read_auri_string(&(*out.commit).text).unwrap_or_default();
        assert_eq!(committed, "、");

        auri_destroy(rt);
    }
}

#[test]
fn composing_backslash_commits_phrase_then_enumeration_comma() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_process_key(rt, sid, 1, 0x006e, 0, 1);
        let _ = auri_process_key(rt, sid, 2, 0x0069, 0, 1);
        let out = &*auri_process_key(rt, sid, 3, 0x005c, 0, 1);
        assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
        assert!(!out.commit.is_null());
        let committed = read_auri_string(&(*out.commit).text).unwrap_or_default();
        assert!(
            committed.ends_with('、') && committed != "、" && !committed.contains('\\'),
            "phrase then enumeration comma, got {committed:?}"
        );
        assert!(
            out.preedit.is_null()
                || read_auri_string(&(*out.preedit).text)
                    .unwrap_or_default()
                    .is_empty()
        );
        auri_destroy(rt);
    }
}

/// Native 不做路径内容猜测：组合中 `/` 先上屏焦点候选，再输出半角 `/`。
#[test]
fn composing_slash_commits_phrase_then_halfwidth_slash() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_process_key(rt, sid, 1, 0x006e, 0, 1);
        let _ = auri_process_key(rt, sid, 2, 0x0069, 0, 1);
        let out = &*auri_process_key(rt, sid, 3, 0x002f, 0, 1);
        assert_eq!(out.disposition, AURI_DISPO_CONSUMED);
        assert!(!out.commit.is_null());
        let committed = read_auri_string(&(*out.commit).text).unwrap_or_default();
        assert!(
            committed.ends_with('/') && committed != "/",
            "phrase then half-width slash, got {committed:?}"
        );
        assert!(
            out.preedit.is_null()
                || read_auri_string(&(*out.preedit).text)
                    .unwrap_or_default()
                    .is_empty()
        );
        auri_destroy(rt);
    }
}

#[test]
fn idle_slash_passes_through() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let out = &*auri_process_key(rt, sid, 1, 0x002f, 0, 1);
        assert_eq!(out.disposition, AURI_DISPO_PASSED_THROUGH);
        assert!(out.commit.is_null());
        auri_destroy(rt);
    }
}

#[test]
fn composing_minus_still_pages_when_candidates_exist() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let _ = auri_process_key(rt, sid, 1, 0x006e, 0, 1);
        let ready = &*auri_process_key(rt, sid, 2, 0x0069, 0, 1);
        assert!(
            !ready.candidates.is_null() && (*ready.candidates).num > 0,
            "ni must have candidates so minus is a page key"
        );
        let minus = &*auri_process_key(rt, sid, 3, 0x002d, 0, 1);
        assert!(minus.commit.is_null(), "minus must not commit the phrase");
        let preedit = if minus.preedit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*minus.preedit).text).unwrap_or_default()
        };
        assert!(
            preedit.contains('n'),
            "composition stays open, got {preedit:?}"
        );
        auri_destroy(rt);
    }
}

#[test]
fn native_idle_shift6_commits_ellipsis_shift_minus_em_dash() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let press = (*auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1)).disposition;
        assert_eq!(press, AURI_DISPO_PASSED_THROUGH);

        // Shift+6 → ……
        let caret = &*auri_process_key(rt, sid, 2, 0x0036, AURI_MOD_SHIFT, 1);
        assert_eq!(caret.disposition, AURI_DISPO_CONSUMED);
        let text = read_auri_string(&(*caret.commit).text).unwrap_or_default();
        assert_eq!(text, "……");

        // Shift+- → ——
        let dash = &*auri_process_key(rt, sid, 3, 0x002d, AURI_MOD_SHIFT, 1);
        assert_eq!(dash.disposition, AURI_DISPO_CONSUMED);
        let text = read_auri_string(&(*dash.commit).text).unwrap_or_default();
        assert_eq!(text, "——");

        let hash = &*auri_process_key(rt, sid, 4, 0x0033, AURI_MOD_SHIFT, 1);
        assert_eq!(hash.disposition, AURI_DISPO_CONSUMED);
        let text = read_auri_string(&(*hash.commit).text).unwrap_or_default();
        assert_eq!(text, "#", "# stays half-width");

        auri_destroy(rt);
    }
}

/// `A` + `gu`：汉字候选在前，原文 `Agu` 在第二。空格上屏第一条，模式仍是中文。
#[test]
fn latin_word_single_capital_pinyin_puts_han_before_raw() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        assert_eq!(
            (*auri_process_key(rt, sid, 1, 0xFFE1, AURI_MOD_SHIFT, 1)).disposition,
            AURI_DISPO_PASSED_THROUGH
        );
        let _ = &*auri_process_key(rt, sid, 2, 0x0061, AURI_MOD_SHIFT, 1);
        let _ = &*auri_process_key(rt, sid, 3, 0xFFE1, 0, 0);
        let _ = &*auri_process_key(rt, sid, 4, 0x0067, 0, 1);
        let out = &*auri_process_key(rt, sid, 5, 0x0075, 0, 1);
        assert_eq!(out.mode & AURI_MODE_NATIVE, AURI_MODE_NATIVE);
        assert!(out.commit.is_null());
        assert!(!out.candidates.is_null());
        let cands = &*out.candidates;
        assert!(cands.num >= 2, "Agu needs han and raw, num={}", cands.num);
        let base = cands.items as *const u8;
        let text_at = |i: usize| {
            let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
            read_auri_string(&item.text).unwrap_or_default()
        };
        let first = text_at(0);
        let second = text_at(1);
        assert!(
            first.starts_with('A') && first.chars().any(|c| !c.is_ascii()),
            "han candidate first, got {first}"
        );
        assert_eq!(second, "Agu");
        let space = &*auri_process_key(rt, sid, 6, 0x0020, 0, 1);
        let committed = read_auri_string(&(*space.commit).text).unwrap_or_default();
        assert_eq!(committed, first);
        assert_eq!(space.mode & AURI_MODE_NATIVE, AURI_MODE_NATIVE);
        auri_destroy(rt);
    }
}

/// `fenxiAI`：拼音前缀 + 全大写缩写；混排第一、原文第二，空格上屏混排，模式仍是中文。
#[test]
fn mixed_case_pinyin_prefix_acronym_suffix_projects_mixed_candidate() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut eid = 1u64;
        for kv in [0x0066u32, 0x0065, 0x006E, 0x0078, 0x0069] {
            let _ = &*auri_process_key(rt, sid, eid, kv, 0, 1);
            eid += 1;
        }
        let _ = &*auri_process_key(rt, sid, eid, 0x0061, AURI_MOD_SHIFT, 1);
        eid += 1;
        let out = &*auri_process_key(rt, sid, eid, 0x0069, AURI_MOD_SHIFT, 1);
        let preedit = read_auri_string(&(*out.preedit).text).unwrap_or_default();
        assert_eq!(preedit, "fenxiAI");
        assert!(out.commit.is_null());
        assert!(!out.candidates.is_null());
        let cands = &*out.candidates;
        let base = cands.items as *const u8;
        let text_at = |i: usize| {
            let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
            read_auri_string(&item.text).unwrap_or_default()
        };
        assert_eq!(text_at(0), "分析AI");
        assert_eq!(text_at(1), "fenxiAI");
        let space = &*auri_process_key(rt, sid, eid + 1, 0x0020, 0, 1);
        let committed = read_auri_string(&(*space.commit).text).unwrap_or_default();
        assert_eq!(committed, "分析AI");
        assert_eq!(space.mode & AURI_MODE_NATIVE, AURI_MODE_NATIVE);
        auri_destroy(rt);
    }
}

/// `macOS`：整串 camelCase 没有拼音解释，只给原文；不得被改写成 `macos`。
#[test]
fn mixed_case_camel_word_is_raw_only_and_commits_verbatim() {
    if lexicon_unavailable() {
        return;
    }
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut eid = 1u64;
        for kv in [0x006Du32, 0x0061, 0x0063] {
            let _ = &*auri_process_key(rt, sid, eid, kv, 0, 1);
            eid += 1;
        }
        let _ = &*auri_process_key(rt, sid, eid, 0x006F, AURI_MOD_SHIFT, 1);
        eid += 1;
        let out = &*auri_process_key(rt, sid, eid, 0x0073, AURI_MOD_SHIFT, 1);
        let preedit = read_auri_string(&(*out.preedit).text).unwrap_or_default();
        assert_eq!(preedit, "macOS");
        assert!(out.commit.is_null());
        let space = &*auri_process_key(rt, sid, eid + 1, 0x0020, 0, 1);
        let committed = read_auri_string(&(*space.commit).text).unwrap_or_default();
        assert_eq!(committed, "macOS");
        assert_eq!(space.mode & AURI_MODE_NATIVE, AURI_MODE_NATIVE);
        auri_destroy(rt);
    }
}

/// P5-0：任意长度输入，左端 Atomic 单字块必须完整进入帧，最后一页可达末字。
#[test]
fn p5_0_long_input_exposes_full_leading_syllable_block() {
    if lexicon_unavailable() {
        return;
    }
    unsafe fn type_input(input: &str) -> (usize, Vec<String>) {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut final_out = std::ptr::null();
        for (i, byte) in input.bytes().enumerate() {
            final_out = auri_process_key(rt, sid, i as u64 + 1, u32::from(byte), 0, 1);
        }
        let out = &*final_out;
        let mut texts = Vec::new();
        if !out.candidates.is_null() && !(*out.candidates).items.is_null() {
            let cands = &*out.candidates;
            let base = cands.items as *const u8;
            for i in 0..cands.num as usize {
                let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                texts.push(read_auri_string(&item.text).unwrap_or_default());
            }
        }
        auri_destroy(rt);
        (texts.len(), texts)
    }

    unsafe {
        let (_, short) = type_input("yixiu");
        let (long_num, long) = type_input("yixinyiyi");
        let short_singles: std::collections::HashSet<String> = short
            .into_iter()
            .filter(|t| t.chars().count() == 1)
            .collect();
        let long_singles: std::collections::HashSet<String> = long
            .into_iter()
            .filter(|t| t.chars().count() == 1)
            .collect();

        assert!(
            short_singles.len() >= 800,
            "yixiu 首字块应接近完整：{}",
            short_singles.len()
        );
        assert!(
            long_singles.len() >= 800,
            "yixinyiyi 首字块被截断：{} 个（总候选 {}）",
            long_singles.len(),
            long_num
        );
        assert!(
            long_singles.is_superset(&short_singles),
            "yixinyiyi 缺少 yixiu 已有的首字：{:?}",
            short_singles
                .difference(&long_singles)
                .cloned()
                .collect::<Vec<_>>()
        );
        assert!(
            long_num >= long_singles.len(),
            "总候选数应覆盖首字块：总 {}，首字 {}",
            long_num,
            long_singles.len()
        );
    }
}

/// P5-0 性能对比：打印 yixiu / yixinyiyi 的端到端 P50/P95。
/// 只做观测，不作门禁；用 `cargo test -p auri --lib p5_0_profile -- --ignored --nocapture`。
#[test]
#[ignore = "perf: P5-0 leading chars latency"]
fn p5_0_profile_leading_chars_latency() {
    if lexicon_unavailable() {
        return;
    }
    unsafe fn one_run(input: &str) -> (u128, Vec<u128>, usize) {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let start = std::time::Instant::now();
        let mut final_out = std::ptr::null();
        let mut key_us = Vec::new();
        for (i, byte) in input.bytes().enumerate() {
            let key_start = std::time::Instant::now();
            final_out = auri_process_key(rt, sid, i as u64 + 1, u32::from(byte), 0, 1);
            key_us.push(key_start.elapsed().as_micros());
        }
        let elapsed = start.elapsed().as_micros();
        let out = &*final_out;
        let num = if out.candidates.is_null() {
            0
        } else {
            (*out.candidates).num as usize
        };
        auri_destroy(rt);
        (elapsed, key_us, num)
    }

    let mut all = Vec::new();
    for input in ["yixiu", "yixinyiyi", "fangan"] {
        let mut samples = Vec::new();
        let mut key_samples: Vec<Vec<u128>> = Vec::new();
        let mut last_num = 0;
        for _ in 0..30 {
            let (us, keys, num) = unsafe { one_run(input) };
            samples.push(us);
            key_samples.push(keys);
            last_num = num;
        }
        samples.sort_unstable();
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
        let keys_p50: Vec<u128> = (0..key_samples[0].len())
            .map(|k| {
                let mut v: Vec<u128> = key_samples.iter().map(|s| s[k]).collect();
                v.sort_unstable();
                v[v.len() / 2]
            })
            .collect();
        eprintln!(
            "P5_0_PERF {input}: p50={}us p95={}us candidates={} key_p50={:?}",
            p50, p95, last_num, keys_p50
        );
        all.push((input, p50, p95, last_num));
    }
    assert!(all.iter().all(|(_, _, _, n)| *n > 0));
}

/// P5-0：歧义左端切分也必须各自完整（fangan = fa|... / fan|gan / fang|an）。
#[test]
fn p5_0_ambiguous_left_split_exposes_all_leading_blocks() {
    if lexicon_unavailable() {
        return;
    }
    unsafe fn singles(input: &str) -> (usize, std::collections::HashSet<String>) {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        let mut final_out = std::ptr::null();
        for (i, byte) in input.bytes().enumerate() {
            final_out = auri_process_key(rt, sid, i as u64 + 1, u32::from(byte), 0, 1);
        }
        let out = &*final_out;
        let mut texts = Vec::new();
        if !out.candidates.is_null() && !(*out.candidates).items.is_null() {
            let cands = &*out.candidates;
            let base = cands.items as *const u8;
            for i in 0..cands.num as usize {
                let item = &*(base.add(i * cands.item_stride as usize) as *const auri_candidate_t);
                texts.push(read_auri_string(&item.text).unwrap_or_default());
            }
        }
        let num = texts.len();
        let set = texts
            .into_iter()
            .filter(|t| t.chars().count() == 1)
            .collect();
        auri_destroy(rt);
        (num, set)
    }

    unsafe {
        let _ = singles("fa");
        let _ = singles("fan");
        let _ = singles("fang");
        let (num, all) = singles("fangan");
        for (name, text) in [("fa", "发"), ("fan", "反"), ("fang", "方")] {
            assert!(all.contains(text), "fangan 缺少 {name} 首字「{text}」");
        }
        assert!(
            num >= all.len(),
            "候选总数应覆盖所有首字：{num} < {}",
            all.len()
        );
        assert!(all.len() >= 280, "fangan 首字集合过小：{}", all.len());
    }
}

#[test]
fn session_ex_wubi_uses_table_candidates() {
    unsafe {
        if super::wubi::wubi_table_unavailable() {
            return;
        }
        let rt = mk_runtime();
        let mut sid = 0u64;
        let mut params = auri_session_params_t {
            size: size_of::<auri_session_params_t>() as u32,
            input_method: AURI_INPUT_METHOD_WUBI,
            frontend_instance_id: 42,
            seat_or_display_id: 1,
        };
        assert_eq!(auri_create_session_ex(rt, &params, &mut sid), AURI_SUCCESS);

        let mut third_out = std::ptr::null();
        for (i, kv) in [0x0061u32, 0x0061, 0x0064].into_iter().enumerate() {
            third_out = auri_process_key(rt, sid, i as u64 + 1, kv, 0, 1);
            assert!(!third_out.is_null());
            assert_eq!((*third_out).error, AURI_SUCCESS);
        }
        let out = &*third_out;
        let preedit = if out.preedit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*out.preedit).text).unwrap_or_default()
        };
        assert_eq!(preedit, "aad", "table preedit must stay raw");
        assert!(!out.candidates.is_null(), "aad frame should exist");

        // `aadj` is a unique exact four-code row with no longer prefix:
        // auto-commit and clear the code buffer. (`aaaa`/`aaab` have prefix
        // candidates, so they must not auto-commit.)
        let fourth = &*auri_process_key(rt, sid, 4, 0x006a, 0, 1);
        assert_eq!(fourth.error, AURI_SUCCESS);
        let preedit4 = if fourth.preedit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*fourth.preedit).text).unwrap_or_default()
        };
        assert!(
            preedit4.is_empty(),
            "auto-committed table buffer must be empty"
        );
        let n4 = if fourth.candidates.is_null() {
            0
        } else {
            (*fourth.candidates).num
        };
        assert_eq!(n4, 0, "auto-committed table frame has no candidates");

        params.input_method = 99;
        let mut bad_sid = 0u64;
        assert_eq!(
            auri_create_session_ex(rt, &params, &mut bad_sid),
            AURI_ERR_INVALID_ARG
        );
        auri_destroy(rt);
    }
}
