//! Portable, repo-native single-authority project memory store (`.tofu/memory/`).
//!
//! Schema authority: `contracts/project_memory_v1.schema.json`.
//! Design authority: `docs/PROJECT_MEMORY.md`.
//!
//! Invariants:
//! - `.tofu/memory/` inside a project workspace is the sole write authority for
//!   project-scoped memory; database search indexes are rebuildable projections.
//! - Every write passes fail-closed secret scanning (`crate::redact::secret_findings`).
//! - Every card carries a monotonic `revision` for optimistic CAS.
//! - Soft-deletes move cards to `.tofu/memory/.trash/` and record a content-free
//!   tombstone (`tombstones.json`) carrying `id` and `source_fingerprints` so
//!   online compaction, legacy backfill, and older portable bundle imports never
//!   resurrect deleted memories.
//! - Owner-authored or owner-confirmed records (`owner_locked: true` or
//!   `deleted_by == ActorClass::Owner`) cannot be overwritten, deleted, or
//!   resurrected by automated agents or background compaction.

pub mod compaction;
pub mod portable;

mod card_lifecycle;
mod markdown;
mod store;
#[cfg(test)]
mod tests;
mod types;
mod validation;

pub use markdown::{
    contains_ledger_stub_artifact, parse_memory_card_markdown, parse_rules_markdown,
    parse_state_markdown, render_index_markdown, render_memory_card_markdown,
    render_rules_markdown, render_state_markdown, render_turn1_confirmed_index_markdown,
};
pub use store::ProjectMemoryStore;
pub(crate) use store::{apply_rule_mutation_in_memory, apply_state_update_in_memory};
pub use types::{
    ActorClass, ConversationSyncWatermark, CreateMemoryRequest, DeleteResult, EvidenceAnchor,
    GitMode, MemoryKind, MemoryStatus, ProjectMemoryError, ProjectMemoryItem,
    ProjectMemoryManifest, ProjectMemorySnapshot, ProjectStateDoc, ReviewState, RuleEntry,
    StaleAnchor, SupersedeResult, TombstoneEntry, TrustClass, UpdateMemoryRequest,
    UpdateStateRequest, Visibility, MAX_BODY_CHARS, MAX_RELATED_PATHS, MAX_RULE_KEY_CHARS,
    MAX_RULE_VALUE_CHARS, MAX_SUMMARY_CHARS, MAX_TAGS, MAX_TAG_CHARS, MAX_TITLE_CHARS,
    PROJECT_MEMORY_BUNDLE_SCHEMA, PROJECT_MEMORY_DIR, PROJECT_MEMORY_INDEX_FILE,
    PROJECT_MEMORY_MANIFEST_FILE, PROJECT_MEMORY_MANIFEST_SCHEMA, PROJECT_MEMORY_RULES_FILE,
    PROJECT_MEMORY_SCHEMA, PROJECT_MEMORY_STATE_FILE, PROJECT_MEMORY_TOMBSTONES_FILE,
    PROJECT_MEMORY_TRASH_DIR,
};
pub(crate) use validation::lock_shard_for;
pub use validation::{
    compute_source_fingerprint, is_non_source_artifact_path, normalize_fingerprint_text,
    normalize_relative_repo_path, sha256_hex, validate_memory_item_id, validate_rule_key,
};
