//! auri-render —— L1P Presentation（Render DTO 物化执行器）
//!
//! DTO 类型在 `auri-protocol`。本 crate 只做
//! `render_pipeline(snapshot, config) -> PresentationEvent`（纯函数，不接收
//! CoreState）。不依赖 kernel。

use serde::{Deserialize, Serialize};

pub use auri_protocol::{
    convert_punct_width, punct_full_width, punct_to_cn, DisplayCandidate, OutputScript,
    PresentationEvent, PunctWidth, UpdateFlag,
};

/// 简繁转换（OutputPolicy §4.3-9；真实 ScriptMapper）
pub mod script;
pub use script::{apply_output_script, convert_script, map_span_bytes, ScriptMapper};

/// Render 请求（物化执行器输入，纯值）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderRequest {
    pub preedit: String,
    pub cursor_pos: usize,
    pub epoch: u64,
    pub frozen: Vec<DisplayCandidate>,
    pub append: Vec<DisplayCandidate>,
    pub flag: UpdateFlag,
    pub rendered_candidate_generation: u64,
}

impl Default for RenderRequest {
    fn default() -> Self {
        Self {
            preedit: String::new(),
            cursor_pos: 0,
            epoch: 0,
            frozen: Vec::new(),
            append: Vec::new(),
            flag: UpdateFlag::FullRefresh,
            rendered_candidate_generation: 0,
        }
    }
}

impl RenderRequest {
    pub fn to_candidates_event(&self) -> PresentationEvent {
        PresentationEvent::Candidates {
            frozen: self.frozen.clone(),
            append: self.append.clone(),
            epoch: self.epoch,
            flag: self.flag,
            rendered_candidate_generation: self.rendered_candidate_generation,
        }
    }
}

/// 物化执行器入口（纯函数）
pub fn render_pipeline(request: &RenderRequest, config: &OutputPolicy) -> PresentationEvent {
    let mut req = request.clone();
    if config.output_script == OutputScript::Traditional {
        req.preedit = convert_script(&req.preedit, config.output_script);
        for c in req.frozen.iter_mut().chain(req.append.iter_mut()) {
            c.text = convert_script(&c.text, config.output_script);
        }
    }
    req.to_candidates_event()
}

/// 输出策略。变更 = 纯 re-render（不修改 CompositionState）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OutputPolicy {
    pub output_script: OutputScript,
    pub commit_style: CommitStyle,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitStyle {
    #[default]
    Raw,
    Converted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_pipeline_materializes_candidates() {
        let req = RenderRequest {
            preedit: "nihao".into(),
            cursor_pos: 5,
            epoch: 1,
            flag: UpdateFlag::FullRefresh,
            ..Default::default()
        };
        let ev = render_pipeline(&req, &OutputPolicy::default());
        match ev {
            PresentationEvent::Candidates { epoch, .. } => assert_eq!(epoch, 1),
            _ => panic!("expected Candidates"),
        }
    }
}
