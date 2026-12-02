//! Memory Layer 协议 — canonical definitions live in `auri-protocol`.

pub use auri_protocol::{
    cosine_i8, DenseVector, DenseVectorEntry, EffectiveScore, MemoryEntry, MemoryIndexBudget,
    MemorySource, SpeculativeEvidence, DENSE_MEMORY_BUDGET, DENSE_VECTOR_DIM_MAX,
    DENSE_VECTOR_DIM_MIN, DENSE_VECTOR_INLINE_CAP,
};

#[cfg(test)]
mod tests {
    #[test]
    fn kernel_memory_types_are_auri_protocol() {
        fn accept(_: auri_protocol::MemoryEntry) {}
        accept(crate::protocol::memory::MemoryEntry::new(
            1,
            1.0,
            1,
            0,
            0,
            crate::protocol::memory::MemorySource::LocalFrequency,
            1.0,
            1,
        ));
    }
}
