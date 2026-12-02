//! INV-17 diagnostic non-egression.
//!
//! Default logs MUST be constructed without source text, candidate surface,
//! surrounding text, commit text, or reversible encodings of those strings.

use crate::EffectivePolicySnapshot;

/// 一帧预算：60 FPS → 16.667ms。按键热路径用它标 `over=1`，不改解码器自己的 16ms 控制预算。
pub const FRAME_BUDGET_US: u128 = 16_667;

/// Construction gate: Secret never emits text diagnostics even if a snapshot
/// flag is wrongly left true.
pub fn text_diagnostics_allowed(policy: &EffectivePolicySnapshot) -> bool {
    policy.diagnostics_text_allowed && !policy.is_secret()
}

/// 挂在计时行末尾。`over=1` 表示该节点已经超过 60 FPS 帧预算。
pub fn budget_suffix(total_us: u128) -> String {
    let over = u8::from(total_us >= FRAME_BUDGET_US);
    format!(" budget={FRAME_BUDGET_US}us over={over}")
}

/// Hot-path timing line. Durations only; never preedit / candidates / commit.
pub fn format_protocol_key_timing(reduce_us: u128, run_sync_ms: f64, total_ms: f64) -> String {
    format!(
        "process_protocol_key: reduce={reduce_us}us run_sync={run_sync_ms:.1}ms total={total_ms:.1}ms{}",
        budget_suffix((total_ms * 1000.0) as u128)
    )
}

/// ABI `dispatch_and_frame` breakdown (host ops → key dispatch → render).
pub fn format_process_key_timing(
    host_ops_us: u128,
    key_us: u128,
    render_us: u128,
    total_us: u128,
) -> String {
    format!(
        "process_key: host_ops={host_ops_us}μs key={:.1}ms render={render_us}μs total={:.1}ms{}",
        key_us as f64 / 1000.0,
        total_us as f64 / 1000.0,
        budget_suffix(total_us),
    )
}

/// Finer `process_protocol_key` spans when candidates are materialized.
pub fn format_protocol_key_detail_timing(
    reduce_us: u128,
    pipeline_us: u128,
    cmds_us: u128,
    freeze_us: u128,
    arm_us: u128,
    total_us: u128,
) -> String {
    format!(
        "process_protocol_key: reduce={reduce_us}μs pipeline={:.1}ms cmds={cmds_us}μs freeze={freeze_us}μs arm={arm_us}μs total={:.1}ms{}",
        pipeline_us as f64 / 1000.0,
        total_us as f64 / 1000.0,
        budget_suffix(total_us),
    )
}

/// Sync capability stage (Trie / Emoji / …).
pub fn format_sync_stage_timing(stage: &str, elapsed_us: u128) -> String {
    format!(
        "sync_stage: id={stage} elapsed={elapsed_us}μs{}",
        budget_suffix(elapsed_us)
    )
}

/// Memory ScoreFusion 降级证据（λ 置零 / 跳过；无 surface 文本）。
///
/// `reason` ∈ {`plan_memory_none`, `lambda_zero`, `empty_snapshot`, `applied`}。
pub fn format_memory_fusion_skip(reason: &str) -> String {
    format!("memory_fusion: skip reason={reason}")
}

/// Memory ScoreFusion 已应用（仅计数；无 surface）。
pub fn format_memory_fusion_applied(
    candidate_count: usize,
    observed: usize,
    speculative: usize,
) -> String {
    format!(
        "memory_fusion: applied candidates={candidate_count} observed={observed} speculative={speculative}"
    )
}

/// Neural 派发降级证据（无 surface）。
///
/// `reason` ∈ {`disabled`, `g20_gate`, `budget`, `few_candidates`, `utility`,
/// `on_device_unavailable`}。
pub fn format_neural_dispatch_skip(reason: &str) -> String {
    format!("neural_dispatch: skip reason={reason}")
}

/// ★ AURI_DEBUG per-key text diagnostics（含 preedit 文本）。
/// 调用点必须先用 [`text_diagnostics_allowed`] 门控：secret / 隐私上下文整行静默。
/// `tag` 标记提前返回分支（forward / idle / direct / tail），未走到的阶段传 `None` 省略。
pub fn format_key_node_text_timing(
    tag: &str,
    epoch: u64,
    preedit: &str,
    reduce_us: u128,
    pipeline_us: Option<u128>,
    cmds_us: Option<u128>,
    freeze_us: Option<u128>,
    arm_us: Option<u128>,
    total_us: u128,
) -> String {
    let mut line = format!("key[{tag}]: epoch={epoch} preedit={preedit:?} reduce={reduce_us}μs");
    if let Some(us) = pipeline_us {
        line.push_str(&format!(" pipeline={:.1}ms", us as f64 / 1000.0));
    }
    if let Some(us) = cmds_us {
        line.push_str(&format!(" cmds={us}μs"));
    }
    if let Some(us) = freeze_us {
        line.push_str(&format!(" freeze={us}μs"));
    }
    if let Some(us) = arm_us {
        line.push_str(&format!(" arm={us}μs"));
    }
    line.push_str(&format!(
        " total={:.1}ms{}",
        total_us as f64 / 1000.0,
        budget_suffix(total_us)
    ));
    line
}

/// Commit 上屏节点（含提交文本与提交前 preedit）。同样受
/// [`text_diagnostics_allowed`] 门控。
pub fn format_commit_text_timing(
    epoch: u64,
    preedit: &str,
    commit: &str,
    elapsed_us: u128,
) -> String {
    format!(
        "commit: epoch={epoch} preedit={preedit:?} commit={commit:?} bookkeeping={elapsed_us}μs"
    )
}

/// ★ AURI_DEBUG c-abi 帧装配节点（host ops → key dispatch → render）+ preedit。
/// 调用点必须先用 [`text_diagnostics_allowed`] 门控。
pub fn format_process_key_text_timing(
    host_ops_us: u128,
    key_us: u128,
    render_us: u128,
    total_us: u128,
    preedit: &str,
) -> String {
    format!(
        "frame: preedit={preedit:?} host_ops={host_ops_us}μs key={:.1}ms render={render_us}μs total={:.1}ms{}",
        key_us as f64 / 1000.0,
        total_us as f64 / 1000.0,
        budget_suffix(total_us),
    )
}

/// DecodeService wall time + result cardinality (counts only).
pub fn format_decode_timing(elapsed_us: u128, candidate_count: usize) -> String {
    format!(
        "decode: elapsed={elapsed_us}μs candidates={candidate_count}{}",
        budget_suffix(elapsed_us)
    )
}

/// Frame arena materialization.
pub fn format_render_timing(elapsed_us: u128) -> String {
    format!("render_current: elapsed={elapsed_us}μs")
}

/// Async AI start. Provider is a config identity, not source text.
pub fn format_ai_task_started(epoch: u64, provider: &str) -> String {
    format!("AI task started epoch={epoch} provider={provider}")
}

pub fn format_on_device_rerank(candidate_count: usize, epoch: u64) -> String {
    format!("on-device neural rerank candidates={candidate_count} epoch={epoch}")
}

pub fn format_ai_task_cancelled(epoch: u64) -> String {
    format!("AI task cancelled epoch={epoch}")
}

pub fn format_ai_empty_result(epoch: u64) -> String {
    format!("AI returned no results epoch={epoch}")
}

pub fn format_llm_op_failed(op: &str) -> String {
    format!("LLM {op} failed")
}

pub fn format_llm_api_status(status: impl core::fmt::Display) -> String {
    format!("LLM API error status={status}")
}

pub fn format_llm_result_count(op: &str, n: usize, elapsed_ms: u64) -> String {
    format!("LLM {op} returned {n} candidates in {elapsed_ms}ms")
}

/// True if `text` appears in `artifact` as raw, case-folded, or hex bytes.
pub fn artifact_leaks_text(artifact: &[u8], text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let raw = text.as_bytes();
    contains_subslice(artifact, raw)
        || contains_subslice(artifact, text.to_lowercase().as_bytes())
        || contains_subslice(artifact, text.to_uppercase().as_bytes())
        || contains_subslice(artifact, hex_encode(raw, false).as_bytes())
        || contains_subslice(artifact, hex_encode(raw, true).as_bytes())
}

fn contains_subslice(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

fn hex_encode(bytes: &[u8], upper: bool) -> String {
    const LOWER: &[u8; 16] = b"0123456789abcdef";
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let digits = if upper { UPPER } else { LOWER };
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(digits[(b >> 4) as usize] as char);
        out.push(digits[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PrivacyEnvelope;

    const CANARY: &str = "CANARY_SECRET_preedit_nihao_xyz";

    #[test]
    fn hot_path_timing_omits_canary_and_preedit_label() {
        let line = format_protocol_key_timing(12, 1.5, 2.0);
        assert!(!artifact_leaks_text(line.as_bytes(), CANARY));
        assert!(
            !line.contains("preedit"),
            "default timing log must not name a text field: {line}"
        );
        assert!(line.contains("reduce=12us"));
        assert!(format_decode_timing(800, 8).contains("over=0"));
        assert!(format_decode_timing(20_000, 4).contains("over=1"));
        assert!(format_process_key_timing(10, 20_000, 50, 20_100).contains("over=1"));
        for line in [
            format_process_key_timing(10, 2000, 50, 2100),
            format_protocol_key_detail_timing(12, 1500, 40, 30, 20, 2000),
            format_sync_stage_timing("Trie", 900),
            format_decode_timing(800, 8),
            format_render_timing(40),
        ] {
            assert!(!artifact_leaks_text(line.as_bytes(), CANARY));
            assert!(
                !line.contains("preedit"),
                "timing must not name text: {line}"
            );
        }
    }

    #[test]
    fn artifact_detector_catches_raw_and_hex() {
        assert!(artifact_leaks_text(
            format!("x{CANARY}y").as_bytes(),
            CANARY
        ));
        assert!(artifact_leaks_text(
            hex_encode(CANARY.as_bytes(), false).as_bytes(),
            CANARY
        ));
        assert!(artifact_leaks_text(
            hex_encode(CANARY.as_bytes(), true).as_bytes(),
            CANARY
        ));
        assert!(!artifact_leaks_text(
            b"process_protocol_key: reduce=12us",
            CANARY
        ));
    }

    #[test]
    fn ai_and_llm_logs_omit_canary_text() {
        let lines = [
            format_ai_task_started(7, "deepseek"),
            format_on_device_rerank(8, 7),
            format_ai_task_cancelled(7),
            format_ai_empty_result(7),
            format_llm_op_failed("request"),
            format_llm_api_status(500),
            format_llm_result_count("rerank", 8, 12),
        ];
        for line in &lines {
            assert!(
                !artifact_leaks_text(line.as_bytes(), CANARY),
                "diagnostic leaked canary: {line}"
            );
            assert!(
                !line.contains("preedit"),
                "default AI log must not name a text field: {line}"
            );
        }
        assert!(format_ai_task_started(7, "deepseek").contains("epoch=7"));
    }

    #[test]
    fn text_gated_formatters_render_preedit_field() {
        let line =
            format_key_node_text_timing("full", 3, "ni", 10, Some(2000), Some(1), None, None, 2100);
        assert!(line.contains("key[full]"));
        assert!(line.contains("preedit=\"ni\""));
        assert!(line.contains("pipeline=2.0ms"));
        assert!(line.contains("total=2.1ms"));
        assert!(!line.contains("freeze"), "None 阶段须省略: {line}");
        let c = format_commit_text_timing(3, "ni", "你", 5);
        assert!(c.contains("commit=\"你\"") && c.contains("preedit=\"ni\""));
        let f = format_process_key_text_timing(1, 2000, 3, 4, "mi");
        assert!(f.contains("preedit=\"mi\"") && f.contains("key=2.0ms"));
    }

    #[test]
    fn secret_policy_forbids_text_diagnostics() {
        let mut policy = EffectivePolicySnapshot::default();
        assert!(text_diagnostics_allowed(&policy));
        policy.privacy_envelope = PrivacyEnvelope::Secret;
        policy.diagnostics_text_allowed = true;
        assert!(!text_diagnostics_allowed(&policy));
        policy.diagnostics_text_allowed = false;
        assert!(!text_diagnostics_allowed(&policy));
    }

    #[test]
    fn memory_fusion_diagnostics_omit_surface_text() {
        let skip = format_memory_fusion_skip("plan_memory_none");
        let applied = format_memory_fusion_applied(8, 3, 1);
        assert!(skip.contains("memory_fusion: skip"));
        assert!(skip.contains("plan_memory_none"));
        assert!(applied.contains("candidates=8"));
        assert!(applied.contains("observed=3"));
        for line in [&skip, &applied] {
            assert!(!artifact_leaks_text(line.as_bytes(), CANARY));
            assert!(!line.contains("preedit"));
            assert!(!line.contains("candidate="));
        }
    }

    #[test]
    fn neural_dispatch_diagnostics_omit_surface_text() {
        let skip = format_neural_dispatch_skip("g20_gate");
        assert!(skip.contains("neural_dispatch: skip"));
        assert!(skip.contains("g20_gate"));
        assert!(!artifact_leaks_text(skip.as_bytes(), CANARY));
        assert!(!skip.contains("preedit"));
    }
}
