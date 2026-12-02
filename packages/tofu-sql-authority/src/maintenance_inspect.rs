//! Native Rust implementation of `tofu-sql-authority inspect`
//! (replaces `debug/inspect_conversation.py`'s direct SQLite access).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::error::{map_failure, Failure, OpResult, StorageError};
use crate::maintenance::{resolve_readonly_sqlite_authority_info, ResolvedReadonlyAuthority};
use crate::ops::conversations::legacy::archived_conversation_messages;
use crate::ops::{self, conversations};
use crate::session::{Session, SqlValue};

const PROBES: &[(&str, &[&str])] = &[
    ("storage_conversations", &["id"]),
    ("storage_conversation_turns", &["conversation_id"]),
    ("storage_conversation_trash", &["conversation_id"]),
    ("storage_conversation_trash_turns", &["conversation_id"]),
    ("storage_compaction_archives", &["conversation_id"]),
    ("storage_turn_search", &["conversation_id"]),
    ("storage_turn_tombstones", &["conversation_id"]),
    ("storage_generation_attempts", &["conversation_id"]),
    ("storage_attempt_events", &["conversation_id"]),
    ("storage_conversation_sync_heads", &["conversation_id"]),
    ("storage_conversation_changes", &["conversation_id"]),
    ("storage_queue_items", &["conv_id"]),
    ("storage_timers", &["conv_id"]),
    ("chat_artifacts", &["conv_id"]),
    ("swarm_sessions", &["conv_id"]),
];

fn map_op<T>(result: OpResult<T>) -> Result<T, StorageError> {
    result.map_err(|failure| map_failure(failure, false))
}

fn table_columns(connection: &Connection, table: &str) -> Result<BTreeSet<String>, StorageError> {
    let exists: Option<String> = connection
        .query_row("SELECT name FROM sqlite_master WHERE type='table' AND name=?", [table], |r| r.get(0))
        .optional()
        .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
    if exists.is_none() {
        return Ok(BTreeSet::new());
    }
    let quoted = table.replace('"', "\"\"");
    let mut stmt = connection
        .prepare(&format!("PRAGMA table_info(\"{quoted}\")"))
        .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1)).map_err(|e| map_failure(Failure::Sqlite(e), false))?;
    let mut cols = BTreeSet::new();
    for item in rows {
        cols.insert(item.map_err(|e| map_failure(Failure::Sqlite(e), false))?);
    }
    Ok(cols)
}

fn probe_locations(connection: &Connection, conv_id: &str) -> Result<Vec<Value>, StorageError> {
    let mut report = Vec::with_capacity(PROBES.len());
    for (table, candidates) in PROBES {
        let cols = table_columns(connection, table)?;
        if cols.is_empty() {
            report.push(json!({
                "table": table,
                "present": Value::Null,
                "detail": "table absent",
            }));
            continue;
        }
        let mut hits = Vec::new();
        let quoted_table = table.replace('"', "\"\"");
        for column in *candidates {
            if !cols.contains(*column) {
                continue;
            }
            let quoted_col = column.replace('"', "\"\"");
            let count: i64 = connection
                .query_row(
                    &format!("SELECT count(*) FROM \"{quoted_table}\" WHERE \"{quoted_col}\" = ?"),
                    [conv_id],
                    |r| r.get(0),
                )
                .map_err(|e| map_failure(Failure::Sqlite(e), false))?;
            if count > 0 {
                hits.push(format!("{column}: {count} row(s)"));
            }
        }
        let present = !hits.is_empty();
        let detail = if hits.is_empty() { "no rows".to_owned() } else { hits.join("; ") };
        report.push(json!({
            "table": table,
            "present": present,
            "detail": detail,
        }));
    }
    Ok(report)
}

fn load_conversation_document(
    connection: &Connection,
    conv_id: &str,
    user_id: Option<i64>,
) -> Result<Option<(Value, i64)>, StorageError> {
    let conv_cols = table_columns(connection, "storage_conversations")?;
    if conv_cols.is_empty() {
        return Ok(None);
    }
    let session = Session::new(connection, "", None, false);
    let owner = match user_id {
        Some(uid) => uid,
        None => {
            let row = map_op(
                session.fetch_one("SELECT user_id FROM storage_conversations WHERE id = ?", &[SqlValue::from(conv_id)]),
            )?;
            let Some(row) = row else {
                return Ok(None);
            };
            let Some(uid) = row.get("user_id").as_int() else {
                return Err(StorageError::new("database_integrity", "Conversation user_id is not an integer"));
            };
            uid
        }
    };
    let has_turns_table = !table_columns(connection, "storage_conversation_turns")?.is_empty();
    if has_turns_table {
        let mut payload = Map::new();
        payload.insert("conv_id".into(), Value::String(conv_id.to_owned()));
        payload.insert("user_id".into(), Value::from(owner));
        payload.insert("derive_messages".into(), Value::Bool(true));
        let spec = ops::registry()
            .get("conversation.get")
            .ok_or_else(|| StorageError::new("database_internal", "conversation.get not registered"))?;
        let value = map_op((spec.handler)(&session, &payload))?;
        if value.is_null() {
            return Ok(None);
        }
        return Ok(Some((value, owner)));
    }
    // Minimal schema without storage_conversation_turns: read header and archive directly.
    let row = map_op(session.fetch_one(
        "SELECT id, user_id, title, created_at_ms, updated_at_ms, settings_json, msg_count, rev, messages_json \
         FROM storage_conversations WHERE id = ? AND user_id = ?",
        &[SqlValue::from(conv_id), SqlValue::from(owner)],
    ))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let messages = map_op(archived_conversation_messages(row.get("messages_json")))?;
    let settings = map_op(crate::codec::load(row.get("settings_json")))?;
    let doc = map_op(conversations::conversation_document(&row, settings, true, messages, None))?;
    Ok(Some((Value::Object(doc), owner)))
}

fn load_compaction_archives(connection: &Connection, conv_id: &str, user_id: i64) -> Result<Vec<Value>, StorageError> {
    if table_columns(connection, "storage_compaction_archives")?.is_empty() {
        return Ok(Vec::new());
    }
    let session = Session::new(connection, "", None, false);
    let registry = ops::registry();
    let list_spec = registry
        .get("compaction_archive.list")
        .ok_or_else(|| StorageError::new("database_internal", "compaction_archive.list not registered"))?;
    let get_spec = registry
        .get("compaction_archive.get")
        .ok_or_else(|| StorageError::new("database_internal", "compaction_archive.get not registered"))?;

    let mut list_payload = Map::new();
    list_payload.insert("conversation_id".into(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".into(), Value::from(user_id));
    list_payload.insert("limit".into(), Value::from(1000));
    let listed = map_op((list_spec.handler)(&session, &list_payload))?;
    let mut archives = Vec::new();
    if let Some(items) = listed.get("archives").and_then(Value::as_array) {
        for metadata in items {
            let Some(archive_id) = metadata.get("id").and_then(Value::as_str) else { continue };
            let mut get_payload = Map::new();
            get_payload.insert("conversation_id".into(), Value::String(conv_id.to_owned()));
            get_payload.insert("user_id".into(), Value::from(user_id));
            get_payload.insert("archive_id".into(), Value::String(archive_id.to_owned()));
            get_payload.insert("include_messages".into(), Value::Bool(false));
            let loaded = map_op((get_spec.handler)(&session, &get_payload))?;
            if let Some(archive) = loaded.get("archive").filter(|v| v.is_object()) {
                archives.push(archive.clone());
            }
        }
    }
    Ok(archives)
}

fn load_attempt_errors(connection: &Connection, conv_id: &str) -> Result<Vec<Value>, StorageError> {
    let cols = table_columns(connection, "storage_generation_attempts")?;
    for required in ["attempt_id", "operation", "status", "error_json", "conversation_id"] {
        if !cols.contains(required) {
            return Ok(Vec::new());
        }
    }
    let Ok(mut stmt) = connection.prepare(
        "SELECT attempt_id, operation, status, error_json \
         FROM storage_generation_attempts WHERE conversation_id = ? AND error_json IS NOT NULL",
    ) else {
        return Ok(Vec::new());
    };
    let mut rows = match stmt.query([conv_id]) {
        Ok(rows) => rows,
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let attempt_id = SqlValue::from(row.get_ref(0).unwrap_or(rusqlite::types::ValueRef::Null));
        let operation = SqlValue::from(row.get_ref(1).unwrap_or(rusqlite::types::ValueRef::Null));
        let status = SqlValue::from(row.get_ref(2).unwrap_or(rusqlite::types::ValueRef::Null));
        let error_val = SqlValue::from(row.get_ref(3).unwrap_or(rusqlite::types::ValueRef::Null));
        let error_text = match error_val {
            SqlValue::Null => String::new(),
            SqlValue::Bool(b) => {
                if b {
                    "True".to_owned()
                } else {
                    "False".to_owned()
                }
            }
            SqlValue::Text(s) => s,
            SqlValue::Blob(b) | SqlValue::JsonBytes(b) => String::from_utf8_lossy(&b).into_owned(),
            SqlValue::Integer(n) => n.to_string(),
            SqlValue::Real(f) => f.to_string(),
        };
        let trimmed = error_text.trim();
        if trimmed.is_empty() || matches!(trimmed, "{}" | "null" | "[]" | "\"\"") {
            continue;
        }
        out.push(json!({
            "attempt_id": attempt_id.to_json().unwrap_or(Value::Null),
            "operation": operation.to_json().unwrap_or(Value::Null),
            "status": status.to_json().unwrap_or(Value::Null),
            "error_json": trimmed,
        }));
    }
    Ok(out)
}

fn load_attempt_ids(connection: &Connection, conv_id: &str) -> Result<Vec<String>, StorageError> {
    let cols = table_columns(connection, "storage_generation_attempts")?;
    if !cols.contains("conversation_id") {
        return Ok(Vec::new());
    }
    let selected: Vec<&str> = ["attempt_id", "task_id"].into_iter().filter(|c| cols.contains(*c)).collect();
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {} FROM storage_generation_attempts WHERE conversation_id = ?", selected.join(", "));
    let Ok(mut stmt) = connection.prepare(&sql) else {
        return Ok(Vec::new());
    };
    let mut rows = match stmt.query([conv_id]) {
        Ok(rows) => rows,
        Err(_) => return Ok(Vec::new()),
    };
    let mut ids = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        for idx in 0..selected.len() {
            if let Ok(rusqlite::types::ValueRef::Text(bytes)) = row.get_ref(idx) {
                let s = String::from_utf8_lossy(bytes);
                if !s.is_empty() {
                    ids.push(s.into_owned());
                }
            }
        }
    }
    Ok(ids)
}

/// Read-only inspection of one conversation from SQLite authority.
pub fn inspect_conversation(
    data_dir: Option<&Path>,
    explicit_db: Option<&Path>,
    conv_id: &str,
    user_id: Option<i64>,
) -> Result<Value, StorageError> {
    if conv_id.is_empty() || conv_id.len() > 256 {
        return Err(StorageError::protocol("Invalid conversation ID"));
    }
    let authority = if let Some(explicit) = explicit_db {
        let resolved = fs::canonicalize(explicit).unwrap_or_else(|_| explicit.to_path_buf());
        if !resolved.is_file() {
            return Err(StorageError::new(
                "database_not_found",
                format!("SQLite authority does not exist: {}", resolved.display()),
            ));
        }
        ResolvedReadonlyAuthority { path: resolved, source: "explicit", fastpath_active: false }
    } else {
        let Some(dir) = data_dir else {
            return Err(StorageError::protocol("inspect requires --db, --data-dir, or --root"));
        };
        resolve_readonly_sqlite_authority_info(dir)?
    };

    let connection = Connection::open_with_flags(&authority.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;
    connection
        .execute_batch("PRAGMA busy_timeout=30000; PRAGMA query_only=ON;")
        .map_err(|error| map_failure(Failure::Sqlite(error), false))?;

    let probes = probe_locations(&connection, conv_id)?;
    let loaded = load_conversation_document(&connection, conv_id, user_id)?;
    let (document, archives, attempt_errors, attempt_ids) = match loaded {
        Some((doc, owner)) => {
            let archives = load_compaction_archives(&connection, conv_id, owner)?;
            let attempt_errors = load_attempt_errors(&connection, conv_id)?;
            let attempt_ids = load_attempt_ids(&connection, conv_id)?;
            (doc, archives, attempt_errors, attempt_ids)
        }
        None => (Value::Null, Vec::new(), Vec::new(), Vec::new()),
    };

    Ok(json!({
        "authority": {
            "path": authority.path.to_string_lossy(),
            "source": authority.source,
            "fastpath_active": authority.fastpath_active,
        },
        "probes": probes,
        "document": document,
        "archives": archives,
        "attempt_errors": attempt_errors,
        "attempt_ids": attempt_ids,
    }))
}
