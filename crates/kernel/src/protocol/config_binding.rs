//! Config binding / impact — canonical definitions live in `auri-protocol`.

pub use auri_protocol::{
    classify_engine_config_delta, has_composition_semantic_change, has_inference_only_change,
    has_output_only_change, CompositionConfigBinding, CompositionMigrationResult, ConfigImpact,
    RawKeyBuffer,
};
