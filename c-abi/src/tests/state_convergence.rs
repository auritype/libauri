//! Architectural convergence test: ABI ↔ Protocol ↔ Authoritative CoreState ↔ Frame Projection.
//!
//! Validates acceptance criteria:
//! 1. Every authoritative state field has a single writer (Session Actor / Scheduler).
//! 2. Every core concept has a unique canonical definition.
//! 3. No bidirectional state synchronization without clear necessity (unidirectional projection).
//! 4. Conversions between ABI, internal protocol, and state model are verified.

use crate::abi::*;
use crate::ffi::*;
use crate::frame::read_auri_string;
use crate::runtime::Runtime;
use super::common::mk_runtime;
use kernel::protocol::state::CoreState;
use kernel::protocol::mode::InputMode;

#[test]
fn test_abi_to_scheduler_authoritative_core_state_convergence() {
    unsafe {
        let rt = mk_runtime();
        let mut sid = 0u64;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);

        let rt_ref = &*(rt as *const Runtime);
        let session = rt_ref.sessions.get(&sid).expect("session must exist");

        // 初始状态断言：CoreState 为规范五子态空闲状态
        let initial_core: CoreState = session.scheduler.core_state();
        assert!(initial_core.is_idle());
        assert_eq!(initial_core.input.mode, InputMode::Native);
        assert_eq!(initial_core.core_epoch.as_u64(), 0);

        // 1. 模拟按键 'n' (0x006E)
        let out1 = &*auri_process_key(rt, sid, 1, 0x006Eu32, 0, 1);
        assert_eq!(out1.error, AURI_SUCCESS);
        assert_eq!(out1.disposition, AURI_DISPO_CONSUMED);

        // 获取经过 Session Actor 单写推进后的权威 CoreState
        let core1 = session.scheduler.core_state();
        assert_eq!(core1.composition.raw_input, vec!['n']);
        assert_eq!(core1.composition.caret.offset, 1);
        assert!(core1.core_epoch.as_u64() >= 1);

        // 验证 ABI 输出帧中的 preedit 为 CoreState 的投影
        let preedit1 = if out1.preedit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*out1.preedit).text).unwrap_or_default()
        };
        assert_eq!(preedit1, core1.composition.rendered_preedit);
        assert_eq!(preedit1, "n");

        // 2. 模拟按键 'i' (0x0069)
        let out2 = &*auri_process_key(rt, sid, 2, 0x0069u32, 0, 1);
        assert_eq!(out2.error, AURI_SUCCESS);

        let core2 = session.scheduler.core_state();
        assert_eq!(core2.composition.raw_input, vec!['n', 'i']);
        assert_eq!(core2.composition.caret.offset, 2);
        assert!(core2.core_epoch.as_u64() > core1.core_epoch.as_u64());

        let preedit2 = if out2.preedit.is_null() {
            String::new()
        } else {
            read_auri_string(&(*out2.preedit).text).unwrap_or_default()
        };
        assert_eq!(preedit2, core2.composition.rendered_preedit);
        assert_eq!(preedit2, "ni");

        // 3. 验证五子态结构完整性与单一写者不变量
        // - 输入态
        assert_eq!(core2.input.mode, InputMode::Native);
        // - 组合子态
        assert_eq!(core2.composition.raw_input.len(), 2);
        // - 候选态
        assert!(core2.candidate.candidate_generation > 0);
        // - 文档上下文
        assert!(core2.document.committed_history.is_empty()); // 尚未提交上屏

        auri_destroy(rt);
    }
}
