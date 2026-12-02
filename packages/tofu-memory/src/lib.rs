//! Pure-Rust memory engine for Tofu (`rlib`, standalone `tofu-memory-cli`, and
//! optional PyO3 `cdylib` under `--features python`).
//!
//! Owns CJK/Latin tokenization, BM25 streaming & corpus-index scoring, memory
//! contracts & trust derivation, credential-shape scanning & redaction,
//! YAML/JSON frontmatter parsing & serialization, storage record assembly &
//! eligibility & snapshot merging, bounded LRU metadata caching, per-turn
//! prefetch selection & `<relevant_memories>` rendering, owner-memory lookup &
//! provenance formatting, My Context structured store & profile consolidation,
//! working-facts pure kernels, trigger backfill, verdict ledgers, and canonical
//! tool schemas.

pub mod cache;
pub mod consolidate;
pub mod contracts;
pub mod frontmatter;
pub mod fs_util;
pub mod owner_memory;
pub mod prefetch;
pub mod profile;
#[cfg(feature = "python")]
pub mod python;
pub mod redact;
pub mod resident;
pub mod rpc;
pub mod schemas;
pub mod score;
pub mod search;
pub mod storage;
pub mod tokenize;
pub mod triggers;
pub mod verification;
pub mod working_facts;
