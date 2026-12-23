//! Synthesis-pipeline orchestration that crosses both core types and db
//! repositories. Lives in `episcience-db` (rather than `episcience-core`) so
//! Stage 2+ can call `crate::SynthesisRepository::save_snapshot_tx` etc.
//! without inducing a `core → db` cycle.

pub mod llm_schema;
pub mod novelty;
pub mod novelty_backend_internal;
pub mod novelty_backend_paper;
pub mod pipeline;
pub mod publish;
pub mod reembed;
pub mod staleness;
