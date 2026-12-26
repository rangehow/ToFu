//! SQL storage authority (SQLite + PostgreSQL) implementation of all eight
//! unified context-ledger operations via the shared pure-Rust
//! `tofu-compaction::context_ledger` engine.
//!
//! All ledger documents and inverted-index rows live inside `storage_records`
//! under owner-prefixed keys (`u{:020x}:{logical_key}`), giving strict
//! structural owner isolation, ascending/descending byte-lexicographic range
//! scans (`COLLATE BINARY` on SQLite, `COLLATE "C"` on PostgreSQL), atomic
//! ACID transactions with canonical Turns, and zero schema-version bumps.

use std::collections::BTreeSet;
use std::io;

use serde_json::{json, Value};
use tofu_compaction::context_ledger::ops::{
    self, conversation_prefix, LedgerOwner, StaleCasRejected, CONVERSATION_SCOPED_NAMESPACES,
};
use tofu_compaction::context_ledger::span_ledger::FrameId;
use tofu_compaction::context_ledger::{LedgerStore, LegacyArchiveMirror};

use crate::codec::{dump, dump_param, load};
use crate::error::{fail, Failure, OpResult};
use crate::params;
use crate::payload::Payload;
use crate::session::{Session, SqlValue};

const UPSERT_SQL: &str = "INSERT INTO storage_records(namespace, record_key, value_json, version, updated_at_ms) \
     VALUES (?, ?, ?, 1, ?) \
     ON CONFLICT(namespace, record_key) DO UPDATE SET \
     value_json = excluded.value_json, \
     version = storage_records.version + 1, \
     updated_at_ms = excluded.updated_at_ms";

fn owner_prefix(owner_user_id: u64) -> String {
    format!("u{owner_user_id:020x}:")
}

fn scoped_key(owner_user_id: u64, logical_key: &str) -> String {
    format!("{}{logical_key}", owner_prefix(owner_user_id))
}

fn escape_like_prefix(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len() + 4);
    for ch in prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped.push('%');
    escaped
}

fn sql_err_to_io(err: Failure) -> io::Error {
    match err {
        Failure::Storage(se) => match se.code.as_str() {
            "database_protocol_error" | "database_invalid_payload" => {
                io::Error::new(io::ErrorKind::InvalidInput, se.message)
            }
            "database_not_found" => io::Error::new(io::ErrorKind::NotFound, se.message),
            "database_forbidden" | "authority_scope_mismatch" => {
                io::Error::new(io::ErrorKind::PermissionDenied, se.message)
            }
            "database_conflict" => io::Error::new(io::ErrorKind::WouldBlock, se.message),
            "database_integrity" => io::Error::new(io::ErrorKind::InvalidData, se.message),
            _ => io::Error::other(format!("{}: {}", se.code, se.message)),
        },
        Failure::Internal(msg) => io::Error::other(msg),
        Failure::Sqlite(err) => io::Error::other(err.to_string()),
        Failure::Postgres(err) => io::Error::other(err.to_string()),
    }
}

fn io_err_to_op(err: io::Error) -> Failure {
    if err.get_ref().and_then(|inner| inner.downcast_ref::<StaleCasRejected>()).is_some() {
        return Failure::Storage(crate::error::StorageError::new("database_conflict", "StaleCasRejected"));
    }
    match err.kind() {
        io::ErrorKind::InvalidInput => {
            Failure::Storage(crate::error::StorageError::new("database_protocol_error", err.to_string()))
        }
        io::ErrorKind::PermissionDenied => {
            Failure::Storage(crate::error::StorageError::new("database_forbidden", err.to_string()))
        }
        io::ErrorKind::NotFound => {
            Failure::Storage(crate::error::StorageError::new("database_not_found", err.to_string()))
        }
        io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists => {
            Failure::Storage(crate::error::StorageError::new("database_conflict", err.to_string()))
        }
        io::ErrorKind::InvalidData => {
            Failure::Storage(crate::error::StorageError::new("database_integrity", err.to_string()))
        }
        _ => Failure::Internal(err.to_string()),
    }
}

struct SqlLedgerStore<'s, 'c> {
    session: &'s Session<'c>,
    owner_user_id: u64,
}

impl<'s, 'c> SqlLedgerStore<'s, 'c> {
    fn new(session: &'s Session<'c>, owner_user_id: u64) -> Self {
        Self { session, owner_user_id }
    }

    fn ordered_key_expr(&self) -> &'static str {
        if self.session.backend == "postgres" {
            r#"record_key COLLATE "C""#
        } else {
            "record_key COLLATE BINARY"
        }
    }
}

impl LedgerStore for SqlLedgerStore<'_, '_> {
    fn tenant_id_str(&self) -> String {
        String::new()
    }

    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>> {
        let key = scoped_key(self.owner_user_id, logical_key);
        let row = self
            .session
            .fetch_one(
                "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
                &params![namespace, key.as_str()],
            )
            .map_err(sql_err_to_io)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let value = load(row.get("value_json")).map_err(sql_err_to_io)?;
        let version = row.opt_int("version").unwrap_or(1).max(0) as u64;
        Ok(Some((value, version)))
    }

    fn write_doc(&mut self, namespace: &str, logical_key: &str, value: &Value, updated_at_ms: u64) -> io::Result<()> {
        let key = scoped_key(self.owner_user_id, logical_key);
        let param = dump_param(value).map_err(sql_err_to_io)?;
        let ts = i64::try_from(updated_at_ms.max(1)).unwrap_or(i64::MAX);
        self.session
            .execute(UPSERT_SQL, &[SqlValue::Text(namespace.into()), SqlValue::Text(key), param, SqlValue::Integer(ts)])
            .map_err(sql_err_to_io)?;
        Ok(())
    }

    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()> {
        let key = scoped_key(self.owner_user_id, logical_key);
        self.session
            .execute(
                "DELETE FROM storage_records WHERE namespace=? AND record_key=?",
                &params![namespace, key.as_str()],
            )
            .map_err(sql_err_to_io)?;
        Ok(())
    }

    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        let o_prefix = owner_prefix(self.owner_user_id);
        let ordered = self.ordered_key_expr();
        let rows = match (logical_start, logical_end) {
            (Some(s), Some(e)) => {
                let start_key = scoped_key(self.owner_user_id, s);
                let end_key = scoped_key(self.owner_user_id, e);
                self.session
                    .fetch_all(
                        &format!(
                            "SELECT record_key, value_json FROM storage_records \
                             WHERE namespace=? AND {ordered} >= ? AND {ordered} < ? \
                             ORDER BY {ordered} ASC"
                        ),
                        &params![namespace, start_key.as_str(), end_key.as_str()],
                    )
                    .map_err(sql_err_to_io)?
            }
            (Some(s), None) => {
                let start_key = scoped_key(self.owner_user_id, s);
                let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
                self.session
                    .fetch_all(
                        &format!(
                            "SELECT record_key, value_json FROM storage_records \
                             WHERE namespace=? AND record_key LIKE ? ESCAPE '\\' AND {ordered} >= ? \
                             ORDER BY {ordered} ASC"
                        ),
                        &params![namespace, like.as_str(), start_key.as_str()],
                    )
                    .map_err(sql_err_to_io)?
            }
            (None, Some(e)) => {
                let end_key = scoped_key(self.owner_user_id, e);
                let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
                self.session
                    .fetch_all(
                        &format!(
                            "SELECT record_key, value_json FROM storage_records \
                             WHERE namespace=? AND record_key LIKE ? ESCAPE '\\' AND {ordered} < ? \
                             ORDER BY {ordered} ASC"
                        ),
                        &params![namespace, like.as_str(), end_key.as_str()],
                    )
                    .map_err(sql_err_to_io)?
            }
            (None, None) => {
                let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
                self.session
                    .fetch_all(
                        &format!(
                            "SELECT record_key, value_json FROM storage_records \
                             WHERE namespace=? AND record_key LIKE ? ESCAPE '\\' \
                             ORDER BY {ordered} ASC"
                        ),
                        &params![namespace, like.as_str()],
                    )
                    .map_err(sql_err_to_io)?
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let full_key = row.text("record_key");
            let Some(logical) = full_key.strip_prefix(&o_prefix) else {
                continue;
            };
            let raw_bytes = match row.get("value_json") {
                SqlValue::Text(t) => t.len(),
                SqlValue::Blob(b) | SqlValue::JsonBytes(b) => b.len(),
                _ => 0,
            };
            if raw_bytes > maximum_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "ledger scan row exceeds its byte bound"));
            }
            let value = load(row.get("value_json")).map_err(sql_err_to_io)?;
            out.push((logical.to_owned(), value));
        }
        Ok(out)
    }

    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool> {
        let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
        let row = self
            .session
            .fetch_one(
                "SELECT 1 AS present FROM storage_records WHERE namespace=? AND record_key LIKE ? ESCAPE '\\' LIMIT 1",
                &params![namespace, like.as_str()],
            )
            .map_err(sql_err_to_io)?;
        Ok(row.is_some())
    }

    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()> {
        let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
        self.session
            .execute(
                "DELETE FROM storage_records WHERE namespace=? AND record_key LIKE ? ESCAPE '\\'",
                &params![namespace, like.as_str()],
            )
            .map_err(sql_err_to_io)?;
        Ok(())
    }

    fn put_raw(&mut self, namespace: &str, logical_key: &str, _value: &[u8]) -> io::Result<()> {
        // Store compact valid JSON marker (`1`) so PostgreSQL JSONB columns
        // accept it identically to SQLite TEXT columns.
        let key = scoped_key(self.owner_user_id, logical_key);
        let param = dump_param(&json!(1)).map_err(sql_err_to_io)?;
        self.session
            .execute(UPSERT_SQL, &[SqlValue::Text(namespace.into()), SqlValue::Text(key), param, SqlValue::Integer(1)])
            .map_err(sql_err_to_io)?;
        Ok(())
    }

    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool> {
        let key = scoped_key(self.owner_user_id, logical_key);
        let row = self
            .session
            .fetch_one(
                "SELECT 1 AS present FROM storage_records WHERE namespace=? AND record_key=?",
                &params![namespace, key.as_str()],
            )
            .map_err(sql_err_to_io)?;
        Ok(row.is_some())
    }

    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        let o_prefix = owner_prefix(self.owner_user_id);
        let like = escape_like_prefix(&scoped_key(self.owner_user_id, logical_prefix));
        let ordered = self.ordered_key_expr();
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = self
            .session
            .fetch_all(
                &format!(
                    "SELECT record_key FROM storage_records \
                     WHERE namespace=? AND record_key LIKE ? ESCAPE '\\' \
                     ORDER BY {ordered} DESC LIMIT ?"
                ),
                &params![namespace, like.as_str(), limit_i64],
            )
            .map_err(sql_err_to_io)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in rows {
            let full = row.text("record_key");
            if let Some(logical) = full.strip_prefix(&o_prefix) {
                keys.push(logical.to_owned());
            }
        }
        Ok(keys)
    }

    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>> {
        let key = scoped_key(self.owner_user_id, logical_key);
        let row = self
            .session
            .fetch_one(
                "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
                &params![namespace, key.as_str()],
            )
            .map_err(sql_err_to_io)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let bytes = match row.get("value_json") {
            SqlValue::Text(t) => t.len() as u64,
            SqlValue::Blob(b) | SqlValue::JsonBytes(b) => b.len() as u64,
            _ => 0,
        };
        Ok(Some(bytes))
    }

    fn read_working_facts_doc(&mut self, digest: &str) -> io::Result<Option<Value>> {
        let row = self
            .session
            .fetch_one(
                "SELECT value_json FROM storage_records WHERE namespace='working_facts_v1' AND record_key=?",
                &params![digest],
            )
            .map_err(sql_err_to_io)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let value = load(row.get("value_json")).map_err(sql_err_to_io)?;
        Ok(Some(value))
    }

    fn latest_legacy_compaction_summary(&mut self, conversation_id: &str) -> io::Result<Option<String>> {
        let user_id = i64::try_from(self.owner_user_id).unwrap_or(0);
        let row = self
            .session
            .fetch_one(
                "SELECT summary FROM storage_compaction_archives \
                 WHERE conversation_id=? AND user_id=? AND archive_scope='' \
                 ORDER BY created_at_ms DESC, archive_id DESC LIMIT 1",
                &params![conversation_id, user_id],
            )
            .map_err(sql_err_to_io)?;
        Ok(row.map(|r| r.text("summary")).filter(|s| !s.trim().is_empty()))
    }

    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()> {
        let user_id = i64::try_from(self.owner_user_id).unwrap_or(0);
        let conv_present = self
            .session
            .fetch_one(
                "SELECT 1 AS present FROM storage_conversations WHERE id=? AND user_id=?",
                &params![mirror.conversation_id.as_str(), user_id],
            )
            .map_err(sql_err_to_io)?;
        if conv_present.is_none() {
            return Ok(());
        }
        let messages_val: Value = serde_json::from_slice(&mirror.messages_json).unwrap_or_else(|_| json!([]));
        let receipt_val: Value = serde_json::from_slice(&mirror.receipt_json).unwrap_or_else(|_| json!({}));
        let stored_messages = dump_param(&messages_val).map_err(sql_err_to_io)?;
        let stored_receipt = dump_param(&receipt_val).map_err(sql_err_to_io)?;
        let payload_size = dump(&messages_val).map_err(sql_err_to_io)?.len() as i64;
        let ts = i64::try_from(mirror.at_ms.max(1)).unwrap_or(i64::MAX);
        let round_num = i64::try_from(mirror.round_num).unwrap_or(0);
        let tokens_before = i64::try_from(mirror.tokens_before).unwrap_or(0);
        let tokens_after = i64::try_from(mirror.tokens_after).unwrap_or(0);
        let msgs_before = i64::try_from(mirror.msgs_before).unwrap_or(0);
        let msgs_after = i64::try_from(mirror.msgs_after).unwrap_or(0);
        let _ = self.session.execute(
            "INSERT INTO storage_compaction_archives(\
             archive_id,archive_scope,conversation_id,user_id,messages_json,summary,receipt_json,trigger,\
             task_id,round_num,model,tokens_before,tokens_after,msgs_before,\
             msgs_after,reason,payload_size,created_at_ms) \
             VALUES (?,'',?,?,?,?,?,'episode_seal','',?,'',?,?,?,?,'unified_ledger',?,?) \
             ON CONFLICT(archive_id) DO NOTHING",
            &[
                SqlValue::Text(mirror.archive_id),
                SqlValue::Text(mirror.conversation_id),
                SqlValue::Integer(user_id),
                stored_messages,
                SqlValue::Text(mirror.summary),
                stored_receipt,
                SqlValue::Integer(round_num),
                SqlValue::Integer(tokens_before),
                SqlValue::Integer(tokens_after),
                SqlValue::Integer(msgs_before),
                SqlValue::Integer(msgs_after),
                SqlValue::Integer(payload_size),
                SqlValue::Integer(ts),
            ],
        );
        Ok(())
    }

    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64> {
        if archive_ids.is_empty() {
            return Ok(0);
        }
        let user_id = i64::try_from(self.owner_user_id).unwrap_or(0);
        let mut removed = 0u64;
        for archive_id in archive_ids {
            let deleted = self
                .session
                .execute(
                    "DELETE FROM storage_compaction_archives \
                     WHERE archive_id=? AND conversation_id=? AND user_id=?",
                    &params![archive_id.as_str(), conversation_id, user_id],
                )
                .map_err(sql_err_to_io)?;
            removed += deleted as u64;
        }
        Ok(removed)
    }
}

fn extract_owner_u64(payload: &Payload) -> OpResult<u64> {
    let uid = payload.get("user_id").and_then(Value::as_u64);
    let oid = payload.get("owner_user_id").and_then(Value::as_u64);
    match (uid, oid) {
        (Some(u), Some(o)) if u != o => fail("database_forbidden", "ledger owner mismatch"),
        (Some(u), _) | (_, Some(u)) if u > 0 => Ok(u),
        _ => fail("database_protocol_error", "owner"),
    }
}

fn dispatch_ledger(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<Value> {
    let owner = extract_owner_u64(payload)?;
    let parsed = ops::parse(operation, payload, owner).map_err(io_err_to_op)?.ok_or_else(|| {
        Failure::Storage(crate::error::StorageError::new(
            "database_unsupported",
            format!("unknown ledger operation {operation}"),
        ))
    })?;
    let mut store = SqlLedgerStore::new(session, owner);
    parsed.execute_on(&mut store).map_err(io_err_to_op)
}

pub fn turn_ledger_append_group(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.ledger.append_group", payload)
}

pub fn turn_ledger_compile_view(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.ledger.compile_view", payload)
}

pub fn turn_ledger_recall_span(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.ledger.recall_span", payload)
}

pub fn turn_compaction_load_slice(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.compaction.load_slice", payload)
}

pub fn turn_compaction_seal_episode(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.compaction.seal_episode", payload)
}

pub fn turn_compaction_seal_era(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.compaction.seal_era", payload)
}

pub fn turn_rule_board_mutate(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.rule_board.mutate", payload)
}

pub fn turn_frame_fold(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    dispatch_ledger(session, "turn.frame.fold", payload)
}

/// Reset frame 0 atomically inside a Turn `regenerate` or `checkpoint_resume`
/// rewrite transaction, mirroring TofuDB's `turn/attempts.rs` hook.
pub(crate) fn reset_main_frame_if_present(
    session: &Session<'_>,
    conversation_id: &str,
    user_id: i64,
    committed_at_ms: i64,
) -> OpResult<()> {
    let Ok(owner_u64) = u64::try_from(user_id) else {
        return Ok(());
    };
    if owner_u64 == 0 {
        return Ok(());
    }
    let owner =
        LedgerOwner { owner_user_id: owner_u64, conversation_id: conversation_id.to_owned(), frame_id: FrameId(0) };
    let mut store = SqlLedgerStore::new(session, owner_u64);
    let _ = ops::reset_frame(&mut store, &owner, committed_at_ms.max(1) as u64).map_err(io_err_to_op)?;
    Ok(())
}

pub(crate) fn maybe_reset_main_frame_for_settled(
    session: &Session<'_>,
    conversation_id: &str,
    user_id: i64,
    lane_id: &str,
    kind: &str,
    committed_at_ms: i64,
) -> OpResult<()> {
    if kind == "session_boundary" && lane_id == "main" {
        reset_main_frame_if_present(session, conversation_id, user_id, committed_at_ms)?;
    }
    Ok(())
}

/// Purge all unified context-ledger rows belonging to `(user_id, conversation_id)`
/// when a conversation is deleted, mirroring TofuDB's `CONVERSATION_SCOPED_NAMESPACES`.
pub(crate) fn delete_conversation_ledger(session: &Session<'_>, conversation_id: &str, user_id: i64) -> OpResult<()> {
    let Ok(owner_u64) = u64::try_from(user_id) else {
        return Ok(());
    };
    if owner_u64 == 0 {
        return Ok(());
    }
    let Ok(prefix) = conversation_prefix(conversation_id) else {
        return Ok(());
    };
    let mut store = SqlLedgerStore::new(session, owner_u64);
    for namespace in CONVERSATION_SCOPED_NAMESPACES {
        store.retire_prefix(namespace, &prefix).map_err(io_err_to_op)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::initialize_schema;
    use crate::session::Session;
    use rusqlite::Connection;
    use serde_json::Map;

    fn payload(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn sqlite_context_ledger_full_eight_operation_parity_and_owner_isolation() {
        let conn = Connection::open_in_memory().unwrap();
        let session = Session::new(&conn, "test-epoch", None, true);
        initialize_schema(&session).unwrap();

        // 1. Append group -> compile_view
        let appended = turn_ledger_append_group(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "created_at_ms": 1_000,
                "b_hist_tokens": 20_000,
                "spans": [
                    {"role": "user", "content_text": "Investigate TofuDB storage parity across SQLite and Postgres."},
                    {"role": "assistant", "content_text": "Checked ledger_ops and extracted pure Rust core."}
                ]
            })),
        )
        .unwrap();
        assert_eq!(appended["seq_start"], 1);
        assert_eq!(appended["seq_end"], 2);

        let view = turn_ledger_compile_view(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "system_prompt": "You are concise."
            })),
        )
        .unwrap();
        let messages = view["messages"].as_array().unwrap();
        assert!(messages.len() >= 3, "{view}");

        // 2. Cross-owner isolation: owner 12 sees empty frame for same conversation_id.
        let foreign_view = turn_ledger_compile_view(
            &session,
            &payload(json!({
                "owner_user_id": 12,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "system_prompt": "Foreign."
            })),
        )
        .unwrap();
        assert_eq!(foreign_view["messages"].as_array().unwrap().len(), 1);

        // 3. Rule board mutate + recall_span
        let rule = turn_rule_board_mutate(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "op": "set",
                "key": "lang",
                "value": "Rust only",
                "updated_by_seq": 2
            })),
        )
        .unwrap();
        assert_eq!(rule["changed"], true);
        assert_eq!(rule["active_value"], "Rust only");

        let recalled = turn_ledger_recall_span(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "seq_start": 1,
                "seq_end": 2
            })),
        )
        .unwrap();
        assert!(recalled["page_text"].as_str().unwrap().contains("TofuDB storage parity"));

        // 4. load_slice + seal_episode + StaleCasRejected on duplicate/stale CAS
        let slice = turn_compaction_load_slice(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "kind": "episode_spans",
                "seq_start": 1,
                "seq_end": 2
            })),
        )
        .unwrap();
        assert_eq!(slice["items"].as_array().unwrap().len(), 2);
        assert_eq!(slice["actual_seq_end"], 2);

        let sealed = turn_compaction_seal_episode(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "expected_prev_sealed_seq": 0,
                "covered_seq_range": [1, 2],
                "fallback_deterministic": true,
                "created_at_ms": 2_000,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap();
        assert_eq!(sealed["episode_id"], 1);
        assert_eq!(sealed["sealed_seq"], 2);

        // Stale CAS must return exact `database_conflict` + `"StaleCasRejected"`
        let stale_err = turn_compaction_seal_episode(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "expected_prev_sealed_seq": 0,
                "covered_seq_range": [1, 2],
                "fallback_deterministic": true,
                "created_at_ms": 2_001,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap_err();
        match stale_err {
            Failure::Storage(err) => {
                assert_eq!(err.code, "database_conflict");
                assert_eq!(err.message, "StaleCasRejected");
            }
            other => panic!("expected StaleCasRejected storage error, got {other:?}"),
        }

        // 5. seal_era (episode 1 -> era 1)
        let era = turn_compaction_seal_era(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "expected_prev_era_covered_ep": 0,
                "covered_episode_range": [1, 1],
                "fallback_deterministic": true,
                "created_at_ms": 3_000,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap();
        assert_eq!(era["era_id"], 1);

        // 6. frame.fold enter -> fold -> settle_cold_resume
        let entered = turn_frame_fold(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "op": "enter",
                "parent_frame_id": 0,
                "created_at_ms": 4_000,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap();
        let child_frame_id = entered["frame_id"].as_u64().unwrap();
        assert!(child_frame_id >= 1);

        let folded = turn_frame_fold(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "op": "fold",
                "child_frame_id": child_frame_id,
                "receipt_text": "Sub-frame finished cleanly.",
                "created_at_ms": 4_100,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap();
        assert_eq!(folded["op"], "fold");
        assert_eq!(folded["child_frame_id"], child_frame_id);

        let settled = turn_frame_fold(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "op": "settle_cold_resume",
                "created_at_ms": 4_200,
                "b_hist_tokens": 20_000
            })),
        )
        .unwrap();
        assert_eq!(settled["op"], "settle_cold_resume");
        assert_eq!(settled["projected_sealed_seq"], 2);
        assert_eq!(settled["projected_era_id_upto"], 1);

        // 7. Reset frame and delete conversation cleanup
        reset_main_frame_if_present(&session, "conv-sql-parity", 11, 5_000).unwrap();
        let after_reset = turn_ledger_compile_view(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sql-parity",
                "frame_id": 0,
                "system_prompt": "Fresh."
            })),
        )
        .unwrap();
        assert_eq!(after_reset["messages"].as_array().unwrap().len(), 1);

        delete_conversation_ledger(&session, "conv-sql-parity", 11).unwrap();
        let remaining = session
            .fetch_one("SELECT COUNT(*) AS cnt FROM storage_records WHERE namespace LIKE 'turn.ledger.%'", &[])
            .unwrap()
            .unwrap()
            .opt_int("cnt")
            .unwrap_or(0);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn session_boundary_append_settled_resets_ledger_frame_and_emits_requires_snapshot() {
        let conn = Connection::open_in_memory().unwrap();
        let session = Session::new(&conn, "test-epoch", None, true);
        initialize_schema(&session).unwrap();

        // Seed an initial turn and populate Context Ledger frame 0.
        super::super::append_settled_with_change(
            &session,
            &payload(json!({
                "conversation_id": "conv-sb-sql",
                "user_id": 11,
                "command_id": "cmd-u0",
                "turn_id": "t-u0",
                "actor": "human",
                "kind": "input",
                "lane_id": "main",
                "status": "completed",
                "projection": {"content": "old question"},
                "conversation_defaults": {"allowCreate": true, "title": "Lead"},
                "created_at": 1_000,
            })),
        )
        .unwrap();
        turn_ledger_append_group(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sb-sql",
                "frame_id": 0,
                "created_at_ms": 1_100,
                "b_hist_tokens": 20_000,
                "spans": [
                    {"role": "user", "content_text": "old question"},
                    {"role": "assistant", "content_text": "old answer"}
                ]
            })),
        )
        .unwrap();
        let before = turn_ledger_compile_view(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sb-sql",
                "frame_id": 0,
                "system_prompt": "Sys"
            })),
        )
        .unwrap();
        assert_eq!(before["messages"].as_array().unwrap().len(), 3);

        // Append canonical session_boundary Turn on main.
        let res = super::super::append_settled_with_change(
            &session,
            &payload(json!({
                "conversation_id": "conv-sb-sql",
                "user_id": 11,
                "command_id": "cmd-sb-1",
                "turn_id": "sb-1",
                "actor": "assistant",
                "kind": "session_boundary",
                "lane_id": "main",
                "status": "completed",
                "projection": {
                    "content": "",
                    "segments": [],
                    "sessionBoundary": {
                        "blockId": "session-boundary",
                        "epoch": 1,
                        "mode": "handoff",
                        "clearedAt": 2_000,
                        "floorOrdinal": 1,
                        "archivedTurnCount": 1
                    }
                },
                "created_at": 2_000,
            })),
        )
        .unwrap();
        assert_eq!(res["value"]["turn"]["kind"], json!("session_boundary"));
        assert_eq!(res["value"]["turn"]["projection"]["sessionBoundary"]["epoch"], json!(1));
        assert_eq!(res["events"][0]["event"]["type"], json!("conversation.activity"));
        assert_eq!(res["events"][0]["event"]["payload"]["requiresSnapshot"], json!(true));

        // 1. Frame 0 ledger spans are atomically reset.
        let after = turn_ledger_compile_view(
            &session,
            &payload(json!({
                "owner_user_id": 11,
                "conversation_id": "conv-sb-sql",
                "frame_id": 0,
                "system_prompt": "Sys"
            })),
        )
        .unwrap();
        assert_eq!(after["messages"].as_array().unwrap().len(), 1);

        // 2. Pre-boundary turn remains intact for on-demand history and deliverables.
        let turn_count = session
            .fetch_one(
                "SELECT COUNT(*) AS cnt FROM storage_conversation_turns WHERE conversation_id=?",
                &crate::params!["conv-sb-sql"],
            )
            .unwrap()
            .unwrap()
            .opt_int("cnt")
            .unwrap_or(0);
        assert_eq!(turn_count, 2);
    }
}
