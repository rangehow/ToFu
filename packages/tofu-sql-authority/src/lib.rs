//! Native SQL storage authority (storage.v1): semantic operations, schema,
//! SQLite/PostgreSQL adaptation, migration and recovery.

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
mod maintenance_deep_clean;
mod maintenance_inspect;
pub mod mount;
pub mod native_checkpoint;
mod native_manual_compaction;
mod native_research_protocol;
pub mod ops;
pub mod payload;
pub mod pg_backend;
pub mod pg_wire;
pub mod platform;
pub mod receipt;
pub mod schema;
pub mod search;
pub mod server;
pub mod session;
pub(crate) mod sync_util;
pub mod turn_projection_cache;
pub mod zlib;
