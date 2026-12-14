//! `contracts/tofudb_ir_v1.json` (+ `storage_operations_v1.json`,
//! `conversation_search_v2.json`, `worker_job_lifecycle_v1.json`,
//! `paper_build_v1.schema.json`, `automation_v1.schema.json`,
//! `automation_storage_v1.schema.json`, `automation_actions_v1.json`,
//! `automation_skill_sources_v1.json`)
//! -> Rust and C storage contract artefacts:
//!
//! - `packages/tofu-db/src/generated_paper_build.rs`
//! - `packages/tofu-db/src/generated_tofudb_ir.rs`
//! - `packages/tofu-db/src/generated_conversation_search.rs`
//! - `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`
//!
//! Output bytes, `@generated` headers included, are part of `tofu-db`'s source
//! digest, so header text is preserved for stability.

mod contracts;
mod ir_content;
mod ir_engine;
mod ir_execution_automation;
mod ir_execution_conversations;
mod ir_identity;
mod ir_migration;
mod ir_services;
mod targets;
#[cfg(test)]
mod tests;
mod validate;

pub use contracts::load_from_dir;
pub use targets::render_all;
