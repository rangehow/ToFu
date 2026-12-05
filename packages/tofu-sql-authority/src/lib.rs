//! `tofu-sql-authority`: the SQL storage authority (storage.v1) ported from
//! `lib/storage_authority_sql`. See `docs/RUST_REWRITE_EVIDENCE.md` (P3b) for
//! the port status and `src/ops/mod.rs` for the per-domain registry.

pub mod attempt_event_metrics;
pub mod backend;
pub mod backup;
pub mod codec;
pub mod control;
pub mod error;
pub mod fastpath;
pub mod faults;
pub mod json;
pub mod lease;
pub mod logical_outbox;
pub mod maintenance;
mod maintenance_cutover;
mod maintenance_deep_clean;
mod maintenance_import_source;
mod maintenance_inspect;
pub mod maintenance_sqlite_cutover;
pub mod mount;
pub mod native_checkpoint;
mod native_manual_compaction;
mod native_research_protocol;
pub mod ops;
pub mod payload;
pub mod pg_backend;
pub mod pg_wire;
pub mod receipt;
pub mod schema;
pub mod search;
pub mod server;
pub mod session;
pub mod turn_projection_cache;
pub mod zlib;
