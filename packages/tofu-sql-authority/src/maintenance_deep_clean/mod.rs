//! Native Rust implementation of `tofu-sql-authority deep-clean`
//! (replaces `packages/tofu-xtask/src`, `offline_compaction_archive_maintenance`,
//! `offline_task_result_maintenance`, and `offline_maintenance`).

mod analyze;
mod compact;
mod compaction_archives;
mod conversations;
mod legacy_mirrors;
mod sqlite_ops;
mod transport_and_events;

pub use analyze::analyze;
pub use compact::{offline_compact, retire_rollback};
