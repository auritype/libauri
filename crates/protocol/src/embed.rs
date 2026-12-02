//! Candidate identity + neural embedding keys (G13 / §6.3).
//!
//! Distinct from `render::CandidateSource` (slot priority) and
//! `kernel::protocol::candidate::CandidateSource` (Lexical / Synthetic).

use serde::{Deserialize, Serialize};

use crate::ModelEpoch;

/// CandidateHandle（G13 + G17：四态身份）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidateHandle {
    LexicalId(u64),
    EphemeralId(u32),
    Inline,
    SlabRef(u32),
}

/// EmbeddingKey（§6.3，NeuralTokenContract 四态）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmbeddingKey {
    LexicalId(u64),
    SurfaceHash(u64),
    TokenSequenceHash(u64),
    ModelEpoch(ModelEpoch),
}

impl EmbeddingKey {
    pub fn derive(text: &str, token_sequence_hash: Option<u64>, lexical_id: Option<u64>) -> Self {
        if let Some(lid) = lexical_id {
            return EmbeddingKey::LexicalId(lid);
        }
        if let Some(h) = token_sequence_hash {
            return EmbeddingKey::TokenSequenceHash(h);
        }
        EmbeddingKey::SurfaceHash(hash_surface(text))
    }
}

/// FNV-1a 64-bit surface hash for `EmbeddingKey::SurfaceHash`.
pub fn hash_surface(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_prefers_lexical_then_token_then_surface() {
        assert_eq!(
            EmbeddingKey::derive("中国", Some(0xAA), Some(42)),
            EmbeddingKey::LexicalId(42)
        );
        assert_eq!(
            EmbeddingKey::derive("中国", Some(0xBB), None),
            EmbeddingKey::TokenSequenceHash(0xBB)
        );
        let k = EmbeddingKey::derive("中国", None, None);
        assert_eq!(k, EmbeddingKey::SurfaceHash(hash_surface("中国")));
    }
}
