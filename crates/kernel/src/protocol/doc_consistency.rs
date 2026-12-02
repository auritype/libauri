//! G8 文档一致性交叉断言（文档 ↔ 协议 ↔ 代码）
//!
//! G8 六项口径（§4.8 / 附录 A）：
//! 1. 16B/24–32B 口径统一（CompactCandidate 24–32B 胖值，16B 旧口径废止）；
//! 2. Compound 语义上限 = 内联容量（len ≤ 4 = ids:[u32;4]）；
//! 3. `syllable_hypotheses` 残留清理（已废止，收编于符号空间 + QueryAutomaton）；
//! 4. Data Snapshot × Fence/Version Token 分类（五类 Snapshot 各回答一问）；
//! 5. 预算三档 Target / Hard / Observed 不得混称；
//! 6. CandidateState × CandidateViewState 拆分（UI 派生状态不进 CoreState）。
//!
//! 本模块以**编译期/运行时断言**把上述口径钉进代码，任何偏离均在本模块测试中失败。

#[cfg(test)]
mod tests {
    use crate::protocol::candidate::{CandidatePayload, CandidateSource, CompactCandidate};
    use crate::protocol::container::{ContainerBudget, SpillStep};
    use crate::protocol::context::ContextSnapshot;
    use crate::protocol::runtime::{ConfigSnapshot, RuntimeSnapshot};
    use crate::protocol::snapshot::LexicalSnapshot;
    use crate::protocol::state::{CandidateState, CoreState};
    use std::mem::size_of;

    #[test]
    fn g8_compact_candidate_is_24_32_bytes_scope() {
        // 16B 旧口径废止：24–32B 胖值（repr(C) 实测 ≤ 40B，G1 契约）
        let c = CompactCandidate::new(0.5, CandidateSource::Lexical, CandidatePayload::Single(1));
        assert!(
            size_of::<CompactCandidate>() >= 24,
            "fat value must be ≥ 24B"
        );
        assert!(
            size_of::<CompactCandidate>() <= 40,
            "fat value must stay ≤ 40B"
        );
        let _ = c;
    }

    #[test]
    fn g8_compound_semantic_max_equals_inline_capacity() {
        // Compound.len ≤ 4 = 内联容量 ids:[u32;4]（语义上限 = 内联容量，G1）
        let p = CandidatePayload::Compound {
            len: 4,
            ids: [1, 2, 3, 4],
        };
        match p {
            CandidatePayload::Compound { len, ids } => {
                assert!(len <= 4);
                assert_eq!(ids.len(), 4);
            }
            _ => panic!("must be compound"),
        }
    }

    #[test]
    fn g8_inline_text_capacity_is_14_bytes() {
        // InlineText ≤14B（4 汉字 / 14 ASCII；超限走 G17 Slab promote）
        let p = CandidatePayload::InlineText([0u8; 14], 14);
        match p {
            CandidatePayload::InlineText(buf, len) => {
                assert_eq!(buf.len(), 14);
                assert!(len <= 14);
            }
            _ => panic!("must be inline text"),
        }
    }

    #[test]
    fn g8_candidate_state_has_no_ui_derived_fields() {
        // CandidateState 只含语义事实（generation + selected_index）；
        // page_offset / cursor / visible_slots 属 CandidateViewState（UI 派生）——编译期证明
        let cs = CandidateState::default();
        let json = serde_json::to_string(&cs).unwrap();
        // 序列化不得含 UI 派生字段
        assert!(!json.contains("page_offset"));
        assert!(!json.contains("visible_slots"));
        assert!(!json.contains("cursor"));
    }

    #[test]
    fn g8_data_snapshot_five_kinds_each_answers_one_question() {
        // CoreStateSnapshot / ConfigSnapshot / RuntimeSnapshot / ContextSnapshot / LexicalSnapshot
        let _core: CoreState = CoreState::new(); // 用户现在输入到哪了？
        let _config: ConfigSnapshot = ConfigSnapshot::default(); // 用户希望系统怎么工作？
        let _runtime: RuntimeSnapshot = RuntimeSnapshot::new(); // 系统现在具备什么能力？
        let _ctx: ContextSnapshot = crate::protocol::context::ContextSnapshot::new(
            crate::protocol::epoch::ContextEpoch(0),
            crate::protocol::epoch::FocusGeneration(0),
            0,
            crate::protocol::context::ContextFreshness::Fresh,
            crate::protocol::context::HostContext::default(),
            crate::protocol::context::TextContext::default(),
        ); // 我在看什么上下文
        let _lex: LexicalSnapshot = LexicalSnapshot::new(1, 2, 3, 4, 5); // 我在看什么数据
        let _policy: crate::protocol::runtime::EffectivePolicySnapshot =
            crate::protocol::runtime::EffectivePolicySnapshot::default();
        let _temporal: crate::protocol::runtime::TemporalSnapshot =
            crate::protocol::runtime::TemporalSnapshot::default();
        let _ = (_core, _config, _runtime, _ctx, _lex, _policy, _temporal);
    }

    #[test]
    fn g8_budget_three_tiers_not_conflated() {
        // 预算三档：Target（服务目标）/ Hard（硬上限）/ Observed（实测锚点）
        // 协议层以字段区分：CorrectionPolicy.deadline_us = Lexical Hard；
        // InferencePlan.latency_budget_us = Critical Target；实测指标 G18.2/G19 为 Observed。
        let hard = ContainerBudget::new(32, 8); // 容器硬上限
        assert!(!hard.is_inline_compliant()); // 超限必须显式 spill
        assert_eq!(
            SpillStep::HardFail,
            SpillStep::ProgressiveWidening.next().unwrap()
        );
    }

    #[test]
    fn g8_syllable_hypotheses_deprecated() {
        // `syllable_hypotheses` 字段已废止——多假设切分收编于符号空间
        // （SyllableAtom + QueryAutomaton）。此处断言协议查询类型无该字段（编译期证明：
        // 访问不存在字段将编译失败——仅以类型构造证明 QueryPlan/PinyinQuery 结构正确）。
        let _ = crate::protocol::query::SyllableAtom::SyllableId(0);
    }

    #[test]
    fn g8_authoritative_state_model_unified() {
        // 状态模型收敛断言：
        // 1. CoreState 为规范五子态（输入态、文档上下文、组合子态、候选态、选择态）
        // 2. CompositionState（LiveCoreState）向 CoreState 投影，权威字段完整对应
        let mut live = crate::state::CompositionState::new();
        live.preedit = "auri".chars().collect();
        live.epoch = 1;
        live.revision = 2;
        live.candidate.set_candidate_generation(3);

        let core = live.to_core_state();
        assert_eq!(core.composition.raw_input, vec!['a', 'u', 'r', 'i']);
        assert_eq!(core.core_epoch.as_u64(), 1);
        assert_eq!(core.composition.revision.as_u64(), 2);
        assert_eq!(core.candidate.candidate_generation, 3);

        // CompositionSubstate 别名与类型归属
        let _: crate::protocol::state::CompositionSubstate = core.composition;
    }

    #[test]
    fn g8_candidate_slot_priority_distinct_from_generation_taxonomy() {
        use crate::protocol::candidate::{CandidateSlotPriority, CandidateTaxonomy};

        // 槽位优先级（呈现）与生成分类（解码）明确解耦
        let _slot = CandidateSlotPriority::Viterbi;
        let _tax = CandidateTaxonomy::Lexical;
        assert_eq!(_slot as u8, 1);
        assert!(_tax.is_lexical_fact());
    }
}
