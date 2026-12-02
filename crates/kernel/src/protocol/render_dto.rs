//! Presentation DTOs — canonical definitions live in `auri-protocol`.
//!
//! `display_candidate_from` stays here: it needs kernel `Candidate`.

use crate::foundation::candidate::Candidate;
use auri_protocol::OpaqueToken;

pub use auri_protocol::{DisplayCandidate, PresentationEvent, UpdateFlag};

/// Build a display row from merger-input `Candidate` (not a protocol constructor).
pub fn display_candidate_from(
    c: &Candidate,
    token: OpaqueToken,
    source_epoch: u64,
) -> DisplayCandidate {
    // NG-8：角标优先 provenance；digit display_label 仍可覆盖（分页数字键）。
    let source_label = Some(
        c.display_label
            .clone()
            .unwrap_or_else(|| c.provenance.label().into()),
    );
    DisplayCandidate {
        text: c.text.clone(),
        token,
        source_epoch,
        source_label,
        is_slot_locked: false,
        source_priority: c.source.as_u8(),
        weight: c.weight,
        consumed_syllable_count: c.consumed_syllable_count,
        // §6.4/§6.5：读音**原样透传**（有值就传下去、无值就是 None）。
        // 本处不渲染、不判定是否整词命中、不做二次加工。
        reading: c.reading.clone(),
        provenance: c.provenance,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::CandidateSource;

    #[test]
    fn display_candidate_from_passes_reading_through() {
        let whole_word = Candidate::new("中国", 1.0, CandidateSource::Viterbi, 2)
            .with_reading("zhōngguó")
            .with_display_label("1");
        let dc = display_candidate_from(&whole_word, OpaqueToken::from_index(0, 1, 0), 7);
        assert_eq!(dc.reading.as_deref(), Some("zhōngguó"));
        assert_eq!(dc.source_label.as_deref(), Some("1"));

        // 组合路径候选（无 reading）→ DTO 侧保持 None（不得凭空造空串）。
        let composed = Candidate::new("中", 1.0, CandidateSource::Viterbi, 1);
        let dc0 = display_candidate_from(&composed, OpaqueToken::from_index(0, 1, 0), 7);
        assert_eq!(dc0.reading, None);
    }
}
