//! Backend-neutral unified context ledger shared by both native TofuDB
//! (`tofu-db`) and the SQL storage authority (`tofu-sql-authority`).
//!
//! Every storage authority implements [`LedgerStore`] inside its native ACID
//! transaction boundary; all 8 ledger operations (`turn.ledger.*`,
//! `turn.compaction.*`, `turn.rule_board.mutate`, `turn.frame.fold`), frame
//! resets (`reset_frame`), and cold-horizon blob reclamation share this single
//! pure-Rust engine so TofuDB, SQLite, and PostgreSQL maintain bit-for-bit
//! semantic parity.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::io;

use serde_json::Value;

pub mod context_compiler;
pub mod fallback_seal;
pub mod l1_skeleton;
pub mod memory_store;
pub mod ops;
pub mod reconcile_watermarks;
pub mod span_ledger;

pub use memory_store::MemoryLedgerStore;

/// Compatibility compaction-archive mirror written on `seal_episode` so the
/// frontend archive viewer and search index observe ledger episodes without a
/// second archive authority.
#[derive(Debug, Clone)]
pub struct LegacyArchiveMirror {
    pub archive_id: String,
    pub conversation_id: String,
    pub messages_json: Vec<u8>,
    pub summary: String,
    pub receipt_json: Vec<u8>,
    pub round_num: u64,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub msgs_before: u64,
    pub msgs_after: u64,
    pub at_ms: u64,
}

/// Transactional storage port for the unified context ledger.
///
/// All keys are implicitly scoped to the executing transaction's authenticated
/// `(tenant_id, owner_user_id)` boundary; implementations MUST isolate owners
/// structurally and preserve ascending lexicographical byte order on
/// `logical_key` for every scan.
pub trait LedgerStore {
    /// Canonical string representation of the transaction's tenant identity
    /// (used for one-time legacy `working_facts_v1` key derivation).
    fn tenant_id_str(&self) -> String;

    /// Read one versioned JSON document by `(namespace, logical_key)`.
    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>>;

    /// Read one versioned document's raw JSON bytes by `(namespace, logical_key)`
    /// without constructing an intermediate `serde_json::Value` tree.
    ///
    /// Backends override this to return materialized bytes directly so callers
    /// can deserialize straight into typed records (`serde_json::from_slice`).
    fn read_doc_bytes(
        &mut self,
        namespace: &str,
        logical_key: &str,
    ) -> io::Result<Option<(Vec<u8>, u64)>> {
        let Some((value, version)) = self.read_doc(namespace, logical_key)? else {
            return Ok(None);
        };
        let bytes = serde_json::to_vec(&value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ledger document cannot be encoded",
            )
        })?;
        Ok(Some((bytes, version)))
    }

    /// Upsert one versioned JSON document by `(namespace, logical_key)`.
    fn write_doc(
        &mut self,
        namespace: &str,
        logical_key: &str,
        value: &Value,
        updated_at_ms: u64,
    ) -> io::Result<()>;

    /// Delete one document by `(namespace, logical_key)` (idempotent if absent).
    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()>;

    /// Scan decoded `(logical_key, value)` documents in ascending lexicographic
    /// key order within `logical_prefix`, optionally clamped to
    /// `[logical_start, logical_end)` (half-open). Every returned row's encoded
    /// byte length is checked against `maximum_bytes`.
    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>>;

    /// Scan raw JSON bytes of `(logical_key, bytes)` documents in ascending
    /// lexicographic key order within `logical_prefix`, optionally clamped to
    /// `[logical_start, logical_end)` (half-open), checking every row's byte
    /// length against `maximum_bytes`. Backends override this to return
    /// materialized bytes directly without building an intermediate
    /// `serde_json::Value` tree.
    fn scan_doc_bytes_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        let rows = self.scan_doc_range(
            namespace,
            logical_prefix,
            logical_start,
            logical_end,
            maximum_bytes,
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for (key, value) in rows {
            let bytes = serde_json::to_vec(&value).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ledger document cannot be encoded",
                )
            })?;
            out.push((key, bytes));
        }
        Ok(out)
    }

    /// Return `true` if any document exists with `logical_prefix` in `namespace`.
    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool>;

    /// Retire every row with `logical_prefix` in `namespace`.
    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()>;

    /// Put one lightweight marker/index entry by `(namespace, logical_key)`.
    fn put_raw(&mut self, namespace: &str, logical_key: &str, value: &[u8]) -> io::Result<()>;

    /// Check whether a marker/index entry exists at `(namespace, logical_key)`.
    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool>;

    /// Scan marker/index keys starting with `logical_prefix` in **descending**
    /// lexicographical order, returning up to `limit` logical keys.
    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>>;

    /// Return the logical byte length of a stored document if present (for
    /// cold-horizon slimming diagnostics).
    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>>;

    /// Read one legacy `working_facts_v1` document by SHA-256 hex digest for
    /// one-time cold-resume migration into `RuleBoard`.
    fn read_working_facts_doc(&mut self, digest: &str) -> io::Result<Option<Value>>;

    /// Read the newest legacy `compaction_archive` summary for
    /// `conversation_id` (read-only Episode #0 bridge).
    fn latest_legacy_compaction_summary(
        &mut self,
        conversation_id: &str,
    ) -> io::Result<Option<String>>;

    /// Best-effort mirror of a sealed episode into the compatibility
    /// `compaction_archive` collection; absent headers or archive bounds must
    /// never block an otherwise durable seal.
    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()>;

    /// Delete compatibility archive mirrors belonging to a reset frame,
    /// returning the count removed.
    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64>;
}
