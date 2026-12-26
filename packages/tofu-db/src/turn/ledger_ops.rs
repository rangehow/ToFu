//! TofuDB storage adapter for the shared `tofu-compaction::context_ledger`
//! engine.
//!
//! All ledger semantics, L1 dehydration, watermark reconciliation, view
//! compilation, deterministic emergency sealing, and CAS conflict fencing live
//! once in `tofu-compaction::context_ledger::ops` so TofuDB, SQLite, and
//! PostgreSQL share identical behavior. This module binds that pure engine to
//! `AuthorityDatabase` + `AuthorityTransaction`.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::io;

use serde_json::Value;
use tofu_compaction::context_ledger::{LedgerStore, LegacyArchiveMirror};

pub(crate) use tofu_compaction::context_ledger::ops::{
    conversation_prefix, parse, LedgerOp, LedgerOwner, LedgerSlimReport, StaleCasRejected,
    CONVERSATION_SCOPED_NAMESPACES,
};

#[cfg(test)]
use super::span_ledger::{
    FrameId, FrameMeta, ReasoningBlock, RuleBoard, SpanRecord, SpanRole, ToolCallSpec,
};
#[cfg(test)]
use serde_json::{json, Map};
#[cfg(test)]
use sha2::{Digest as _, Sha256};
#[cfg(test)]
use tofu_compaction::context_ledger::context_compiler::CompileMode;
#[cfg(test)]
use tofu_compaction::context_ledger::ops::{
    term_prefix, tokenize, AppendGroupRequest, CompileViewRequest, FoldFrameRequest, FoldOp,
    IncomingSpan, LoadSliceKind, LoadSliceRequest, MutateRuleBoardRequest, RecallSpanRequest,
    SealEpisodeRequest, SealEraRequest, SPAN_TERM_NAMESPACE,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES, MAX_ENTITY_INLINE_VALUE_BYTES, MAX_ENTITY_RANGE_ROWS,
    RECORD_DOCUMENT_NAMESPACE,
};
use crate::versioned_document::{self, PutRequest};

const _: () = assert!(
    tofu_compaction::context_ledger::ops::MAX_ENTITY_INLINE_VALUE_BYTES
        == MAX_ENTITY_INLINE_VALUE_BYTES
);
const _: () = assert!(
    tofu_compaction::context_ledger::ops::MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES
        == MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES
);

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn record_entity(
    transaction: &AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
) -> io::Result<EntityKey> {
    let composite = versioned_document::record_composite_key(namespace, logical_key)?;
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        RECORD_DOCUMENT_NAMESPACE,
        &composite,
    )
}

pub(crate) fn record_prefix_range(
    transaction: &AuthorityTransaction,
    namespace: &str,
    logical_prefix: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    let composite = versioned_document::record_composite_key(namespace, logical_prefix)?;
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        RECORD_DOCUMENT_NAMESPACE,
        &composite,
    )
}

pub(crate) struct TofuDbLedgerStore<'db, 'tx> {
    database: &'db AuthorityDatabase,
    transaction: &'tx mut AuthorityTransaction,
}

impl<'db, 'tx> TofuDbLedgerStore<'db, 'tx> {
    pub(crate) fn new(
        database: &'db AuthorityDatabase,
        transaction: &'tx mut AuthorityTransaction,
    ) -> Self {
        Self {
            database,
            transaction,
        }
    }

    fn scan_docs(
        &mut self,
        namespace: &str,
        start: &EntityKey,
        end: &EntityKey,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        let mut rows = Vec::new();
        let mut start = start.clone();
        loop {
            let page =
                self.database
                    .entity_scan(self.transaction, &start, end, MAX_ENTITY_RANGE_ROWS)?;
            let Some((last, _)) = page.last() else {
                return Ok(rows);
            };
            let count = page.len();
            for (_, stored) in &page {
                let (logical, value, bytes) =
                    versioned_document::materialize_stored_document_value_and_bytes_bounded(
                        self.database,
                        self.transaction.tenant_id(),
                        self.transaction.owner_user_id(),
                        stored,
                        namespace,
                        maximum_bytes,
                    )?;
                if bytes.len() > maximum_bytes {
                    return Err(invalid_input("ledger scan row exceeds its byte bound"));
                }
                rows.push((logical, value));
            }
            if count < MAX_ENTITY_RANGE_ROWS {
                return Ok(rows);
            }
            let mut next = last.encoded().to_vec();
            next.push(0);
            start = EntityKey::from_encoded(next)?;
        }
    }

    fn scan_doc_bytes(
        &mut self,
        namespace: &str,
        start: &EntityKey,
        end: &EntityKey,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut rows = Vec::new();
        let mut start = start.clone();
        loop {
            let page =
                self.database
                    .entity_scan(self.transaction, &start, end, MAX_ENTITY_RANGE_ROWS)?;
            let Some((last, _)) = page.last() else {
                return Ok(rows);
            };
            let count = page.len();
            for (_, stored) in &page {
                let (logical, bytes) = versioned_document::materialize_stored_document_bounded(
                    self.database,
                    self.transaction.tenant_id(),
                    self.transaction.owner_user_id(),
                    stored,
                    namespace,
                    maximum_bytes,
                )?;
                if bytes.len() > maximum_bytes {
                    return Err(invalid_input("ledger scan row exceeds its byte bound"));
                }
                rows.push((logical, bytes));
            }
            if count < MAX_ENTITY_RANGE_ROWS {
                return Ok(rows);
            }
            let mut next = last.encoded().to_vec();
            next.push(0);
            start = EntityKey::from_encoded(next)?;
        }
    }
}

impl LedgerStore for TofuDbLedgerStore<'_, '_> {
    fn tenant_id_str(&self) -> String {
        self.transaction.tenant_id().to_string()
    }

    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        let Some((bytes, version)) = versioned_document::get_value_with_version(
            self.database,
            self.transaction,
            &key,
            namespace,
            logical_key,
        )?
        else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid_data("ledger document is not valid JSON"))?;
        Ok(Some((value, version)))
    }

    fn read_doc_bytes(
        &mut self,
        namespace: &str,
        logical_key: &str,
    ) -> io::Result<Option<(Vec<u8>, u64)>> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        versioned_document::get_value_with_version(
            self.database,
            self.transaction,
            &key,
            namespace,
            logical_key,
        )
    }

    fn write_doc(
        &mut self,
        namespace: &str,
        logical_key: &str,
        value: &Value,
        updated_at_ms: u64,
    ) -> io::Result<()> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        let bytes = serde_json::to_vec(value)
            .map_err(|_| invalid_data("ledger document cannot be encoded"))?;
        versioned_document::put(
            self.database,
            self.transaction,
            PutRequest {
                key,
                namespace: namespace.to_owned(),
                logical_key: logical_key.to_owned(),
                value_json: bytes,
                expected_version: None,
                updated_at_ms: updated_at_ms.max(1),
            },
        )?;
        Ok(())
    }

    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        self.database.entity_delete(self.transaction, key)
    }

    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        let (prefix_start, prefix_end) =
            record_prefix_range(self.transaction, namespace, logical_prefix)?;
        let start = match logical_start {
            Some(s) => record_entity(self.transaction, namespace, s)?,
            None => prefix_start,
        };
        let end = match logical_end {
            Some(e) => record_entity(self.transaction, namespace, e)?,
            None => prefix_end,
        };
        self.scan_docs(namespace, &start, &end, maximum_bytes)
    }

    fn scan_doc_bytes_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        let (prefix_start, prefix_end) =
            record_prefix_range(self.transaction, namespace, logical_prefix)?;
        let start = match logical_start {
            Some(s) => record_entity(self.transaction, namespace, s)?,
            None => prefix_start,
        };
        let end = match logical_end {
            Some(e) => record_entity(self.transaction, namespace, e)?,
            None => prefix_end,
        };
        self.scan_doc_bytes(namespace, &start, &end, maximum_bytes)
    }

    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool> {
        let (start, end) = record_prefix_range(self.transaction, namespace, logical_prefix)?;
        Ok(!self
            .database
            .entity_scan(self.transaction, &start, &end, 1)?
            .is_empty())
    }

    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()> {
        let (start, end) = record_prefix_range(self.transaction, namespace, logical_prefix)?;
        self.database
            .entity_retire_range(self.transaction, &start, &end)
    }

    fn put_raw(&mut self, namespace: &str, logical_key: &str, value: &[u8]) -> io::Result<()> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        self.database
            .entity_put(self.transaction, key, value.to_vec())
    }

    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        Ok(self.database.entity_get(self.transaction, &key)?.is_some())
    }

    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        let (start, end) = record_prefix_range(self.transaction, namespace, logical_prefix)?;
        let rows = self
            .database
            .entity_scan_reverse(self.transaction, &start, &end, limit)?;
        let mut keys = Vec::with_capacity(rows.len());
        for (key, _) in rows {
            if let Ok(s) = std::str::from_utf8(key.key_bytes()) {
                keys.push(s.to_owned());
            }
        }
        Ok(keys)
    }

    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>> {
        let key = record_entity(self.transaction, namespace, logical_key)?;
        let Some(existing) = self.database.entity_get(self.transaction, &key)? else {
            return Ok(None);
        };
        Ok(Some(
            versioned_document::stored_document_logical_bytes(&existing, namespace).unwrap_or(0),
        ))
    }

    fn read_working_facts_doc(&mut self, digest: &str) -> io::Result<Option<Value>> {
        let record_key = versioned_document::record_key(
            self.transaction.tenant_id(),
            self.transaction.owner_user_id(),
            "working_facts_v1",
            digest,
        )?;
        let Some((bytes, _)) = versioned_document::get_value_with_version(
            self.database,
            self.transaction,
            &record_key,
            "working_facts_v1",
            digest,
        )?
        else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid_data("working facts document is malformed"))?;
        Ok(Some(value))
    }

    fn latest_legacy_compaction_summary(
        &mut self,
        conversation_id: &str,
    ) -> io::Result<Option<String>> {
        let request = crate::compaction_archive::ListRequest {
            conversation_id: conversation_id.to_owned(),
            archive_scope: String::new(),
            limit: 1,
        };
        let response =
            match crate::compaction_archive::list(self.database, self.transaction, &request) {
                Ok(response) => response,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
        let parsed: Value = serde_json::from_slice(&response)
            .map_err(|_| invalid_data("legacy archive list is malformed"))?;
        Ok(parsed
            .get("archives")
            .and_then(Value::as_array)
            .and_then(|archives| archives.first())
            .and_then(|archive| archive.get("summary"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()> {
        let request = crate::compaction_archive::CreateRequest {
            archive_id: mirror.archive_id,
            conversation_id: mirror.conversation_id,
            archive_scope: String::new(),
            messages_json: mirror.messages_json,
            summary: mirror.summary,
            receipt_json: mirror.receipt_json,
            trigger: "episode_seal".to_owned(),
            task_id: String::new(),
            round_num: mirror.round_num,
            model: String::new(),
            tokens_before: mirror.tokens_before,
            tokens_after: mirror.tokens_after,
            msgs_before: mirror.msgs_before,
            msgs_after: mirror.msgs_after,
            reason: "unified_ledger".to_owned(),
            created_at_ms: mirror.at_ms,
            committed_at_ms: mirror.at_ms,
        };
        match crate::compaction_archive::create(self.database, self.transaction, &request) {
            Ok(_) => Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || crate::resource_exhaustion::is_refusal(&error) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64> {
        crate::compaction_archive::delete_ledger_mirrors(
            self.database,
            self.transaction,
            conversation_id,
            archive_ids,
        )
    }
}

pub(crate) trait TofuDbLedgerOpExt {
    fn execute(
        &self,
        database: &AuthorityDatabase,
        transaction: &mut AuthorityTransaction,
    ) -> io::Result<Value>;
}

impl TofuDbLedgerOpExt for LedgerOp {
    fn execute(
        &self,
        database: &AuthorityDatabase,
        transaction: &mut AuthorityTransaction,
    ) -> io::Result<Value> {
        let mut store = TofuDbLedgerStore::new(database, transaction);
        self.execute_on(&mut store)
    }
}

pub(crate) fn reset_frame(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    committed_at_ms: u64,
) -> io::Result<u64> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::reset_frame(&mut store, owner, committed_at_ms)
}

pub(crate) fn slim_conversation_ledger(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
    committed_at_ms: u64,
    dry_run: bool,
) -> io::Result<LedgerSlimReport> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::slim_conversation_ledger(
        &mut store,
        tenant_id,
        owner_user_id,
        conversation_id,
        committed_at_ms,
        dry_run,
    )
}

#[cfg(test)]
fn load_meta(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
) -> io::Result<FrameMeta> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::load_meta(&mut store, owner)
}

#[cfg(test)]
fn store_meta(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &FrameMeta,
    at_ms: u64,
) -> io::Result<()> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::store_meta(&mut store, owner, meta, at_ms)
}

#[cfg(test)]
fn load_rules(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    frame_id: FrameId,
) -> io::Result<RuleBoard> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::load_rules(&mut store, conversation_id, frame_id)
}

#[cfg(test)]
fn read_span(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    seq_no: u64,
) -> io::Result<Option<SpanRecord>> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::read_span(&mut store, owner, seq_no)
}

#[cfg(test)]
fn has_subframe_receipt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    child_frame: FrameId,
) -> io::Result<bool> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::has_subframe_receipt(&mut store, owner, child_frame)
}

#[cfg(test)]
fn reclaim_cold_horizon_span_blobs(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    owner: &LedgerOwner,
    meta: &mut FrameMeta,
) -> io::Result<u64> {
    let mut store = TofuDbLedgerStore::new(database, transaction);
    tofu_compaction::context_ledger::ops::reclaim_cold_horizon_span_blobs(&mut store, owner, meta)
}

#[cfg(test)]
#[path = "ledger_ops_tests.rs"]
mod tests;
