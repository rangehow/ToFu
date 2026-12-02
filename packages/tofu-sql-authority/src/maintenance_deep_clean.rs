//! Native Rust implementation of `tofu-sql-authority deep-clean`
//! (replaces `scripts/storage_deep_clean.py`, `offline_compaction_archive_maintenance.py`,
//! `offline_task_result_maintenance.py`, and `offline_maintenance.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::backup::{self, policy};
use crate::codec::{self, STORAGE_PROJECTION_CODEC_KEY};
use crate::error::{map_failure, Failure, OpResult, StorageError};
use crate::lease::ProjectLease;
use crate::mount::requires_offline_compaction;
use crate::ops::conversations::legacy::{
    decode_archived_sequence, encode_archived_sequence_with_metrics, ARCHIVED_MESSAGE_CODEC_KEY,
};
use crate::ops::core::codecs::{
    decode_task_event_payload, decode_task_result_fields, encode_task_event_payload,
    encode_task_result_document_with_metrics, project_usage_container, COMPRESSED_TASK_EVENT_MAGIC,
    TASK_EVENT_COMPRESSION_MIN_BYTES, TASK_RESULT_COMPRESSIBLE_FIELDS, TASK_RESULT_FIELD_CODEC_KEY,
    TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
};
use crate::schema;
use crate::session::SqlValue;

const PARITY_TABLES: &[&str] = &[
    "storage_conversations",
    "storage_conversation_turns",
    "storage_turn_projection_checkpoints",
    "storage_generation_attempts",
    "storage_records",
    "storage_events",
    "billing_ledger",
    "billing_wallets",
    "message_queue",
    "storage_queue_items",
    "storage_command_receipts",
    "storage_command_receipts_v2",
];

const ANALYZE_TABLES: &[(&str, &[&str])] = &[
    ("storage_attempt_events", &["payload_json"]),
    ("storage_events", &["event_json"]),
    ("storage_conversation_turns", &["projection_json", "settlement_json"]),
    ("storage_turn_projection_checkpoints", &["projection_json"]),
    ("storage_conversations", &["messages_json", "search_text"]),
    ("storage_records", &["value_json"]),
    ("storage_command_receipts", &["response_json"]),
    ("storage_command_receipts_v2", &["response_json"]),
    ("task_events", &["payload"]),
    ("attempt_events", &["payload"]),
    ("task_results", &["content", "thinking", "tool_rounds", "search_results", "segments", "metadata"]),
    (
        "conversation_messages",
        &[
            "content",
            "content_json",
            "thinking",
            "translated_content",
            "meta",
            "meta_light",
            "billing_meta",
            "translation_state",
        ],
    ),
    ("conversations", &["messages", "search_text"]),
    ("conversation_turns", &["projection", "settlement"]),
    ("transcript_archive", &["messages_json", "summary"]),
];

const STRUCTURAL_EVENT_TYPES: &[&str] =
    &["flow_iteration", "messages_snapshot", "round_end", "round_start", "round_usage", "tool_wire_projection"];
const TASK_EVENT_STREAMING_RETENTION_MS: i64 = 6 * 60 * 60 * 1000;
const TASK_EVENT_STRUCTURAL_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

const TASK_EVENT_RETENTION_INDEX_NAMES: &[&str] =
    &["idx_storage_events_streaming_retention_v2", "idx_storage_events_structural_retention_v2"];
const LEGACY_TASK_EVENT_RETENTION_INDEX_NAME: &str = "idx_storage_events_retention";
const LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT: i64 = 64;
const OBSOLETE_DEFERRED_INDEX_NAMES: &[&str] = &[
    "idx_storage_conversation_turns_order",
    "idx_storage_events_retention",
    "idx_storage_events_retention_v2",
    "idx_storage_knowledge_assets_document",
    "idx_storage_knowledge_chunks_document",
    "idx_tenant_users_email",
    "storage_events_task_idx",
];

const COPY_RESERVE_MIN_BYTES: u64 = 1024 * 1024 * 1024;
const COPY_RESERVE_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;

const OPERATOR_MANAGED_LARGE_FILE_MIN_BYTES: u64 = 1024 * 1024 * 1024;
const OPERATOR_MANAGED_FILE_SCAN_LIMIT: usize = 256;
const OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT: usize = 256;
const OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT: usize = 256;

const LEGACY_TRANSPORT_SELECT_ROWS: usize = 900;
const LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
const LEGACY_CONVERSATION_MIRROR_SELECT_ROWS: usize = 64;
const LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
const LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
const LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS: &[&str] = &[
    "content",
    "content_json",
    "thinking",
    "translated_content",
    "meta",
    "meta_light",
    "billing_meta",
    "translation_state",
];
const LEGACY_TRANSLATION_MESSAGE_KEYS: &[&str] =
    &["translatedContent", "_showingTranslation", "_translateDone", "_translateModel"];

const ARCHIVED_CONVERSATION_SELECT_ROWS: usize = 64;
const ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const ARCHIVED_CONVERSATION_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
const TURN_PROJECTION_CODEC_MIN_BYTES: usize = 64 * 1024;
const TURN_PROJECTION_SELECT_ROWS: usize = 64;
const TURN_PROJECTION_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const TURN_PROJECTION_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
const TASK_EVENT_MAINTENANCE_SELECT_ROWS: usize = 4096;
const TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const TASK_EVENT_USAGE_PROJECTION_TYPE: &str = "round_usage";

const ARCHIVE_MAINTENANCE_SELECT_ROWS: usize = 64;
const ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const ARCHIVE_MAINTENANCE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
const ARCHIVE_CODEC_MIN_DOCUMENT_BYTES: usize = 64 * 1024;
const TASK_RESULT_MAINTENANCE_SELECT_ROWS: usize = 64;
const TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

const ANALYZE_SQL_BUDGET_SECONDS: f64 = 60.0;
const ANALYZE_SQL_PROGRESS_STEPS: i32 = 10_000;
const ANALYZE_EVENT_GROUP_LIMIT: usize = 64;

fn io_err(error: std::io::Error) -> StorageError {
    StorageError::new("database_unavailable", format!("Storage deep-clean I/O failed: {error}"))
}

fn sq_err(error: rusqlite::Error) -> StorageError {
    map_failure(Failure::Sqlite(error), false)
}

fn map_op<T>(result: OpResult<T>) -> Result<T, StorageError> {
    result.map_err(|failure| map_failure(failure, false))
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn free_disk_bytes(path: &Path) -> Result<u64, StorageError> {
    let cstr = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| StorageError::new("database_internal", e.to_string()))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(cstr.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io_err(std::io::Error::last_os_error()));
    }
    let stats = unsafe { stats.assume_init() };
    Ok(stats.f_bavail * stats.f_frsize)
}

fn copy_capacity_requirement(source_bytes: u64, minimum_free_bytes: u64) -> (u64, u64, u64) {
    let reserve = COPY_RESERVE_MIN_BYTES.max((source_bytes / 20).min(COPY_RESERVE_MAX_BYTES));
    let required = minimum_free_bytes.max(source_bytes.saturating_add(reserve));
    (source_bytes, reserve, required)
}

fn parse_header(path: &Path) -> Result<Value, StorageError> {
    let mut file = File::open(path).map_err(io_err)?;
    let mut header = [0u8; 100];
    let n = file.read(&mut header).map_err(io_err)?;
    if n < 100 || &header[..16] != b"SQLite format 3\0" {
        return Err(StorageError::new("database_integrity", format!("{} is not a SQLite 3 database", path.display())));
    }
    let raw_page = u16::from_be_bytes([header[16], header[17]]) as u64;
    let page_size = if raw_page == 1 { 65536 } else { raw_page };
    if page_size == 0 {
        return Err(StorageError::new("database_integrity", "SQLite header has zero page size"));
    }
    let freelist = u32::from_be_bytes([header[36], header[37], header[38], header[39]]) as u64;
    let incremental = u32::from_be_bytes([header[64], header[65], header[66], header[67]]);
    let size = fs::metadata(path).map_err(io_err)?.len();
    let page_count = size / page_size;
    let live_bytes = page_count.saturating_sub(freelist) * page_size;
    let freelist_ratio = ((freelist as f64 / page_count.max(1) as f64) * 1_000_000.0).round() / 1_000_000.0;
    Ok(json!({
        "bytes": size,
        "page_size": page_size,
        "page_count": page_count,
        "freelist_pages": freelist,
        "freelist_bytes": freelist * page_size,
        "freelist_ratio": freelist_ratio,
        "live_bytes": live_bytes,
        "auto_vacuum": if incremental != 0 { "incremental" } else { "none-or-full" },
    }))
}

fn open_ro(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sq_err)?;
    conn.execute_batch("PRAGMA busy_timeout=30000; PRAGMA query_only=ON;").map_err(sq_err)?;
    Ok(conn)
}

fn open_rw(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(sq_err)?;
    conn.execute_batch("PRAGMA busy_timeout=30000;").map_err(sq_err)?;
    Ok(conn)
}

fn schema_names(conn: &Connection, object_type: &str) -> Result<BTreeSet<String>, StorageError> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_schema WHERE type=?").map_err(sq_err)?;
    let rows = stmt.query_map([object_type], |r| r.get::<_, String>(0)).map_err(sq_err)?;
    let mut names = BTreeSet::new();
    for item in rows {
        names.insert(item.map_err(sq_err)?);
    }
    Ok(names)
}

fn table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>, StorageError> {
    if !schema_names(conn, "table")?.contains(table) {
        return Ok(BTreeSet::new());
    }
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote_ident(table))).map_err(sq_err)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1)).map_err(sq_err)?;
    let mut cols = BTreeSet::new();
    for item in rows {
        cols.insert(item.map_err(sq_err)?);
    }
    Ok(cols)
}

fn table_has_columns(conn: &Connection, table: &str, required: &[&str]) -> Result<bool, StorageError> {
    let cols = table_columns(conn, table)?;
    Ok(required.iter().all(|c| cols.contains(*c)))
}

fn index_exists(conn: &Connection, index_name: &str) -> Result<bool, StorageError> {
    let found: Option<i64> =
        conn.query_row("SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?", [index_name], |r| r.get(0)).ok();
    Ok(found.is_some())
}

fn deferred_index_identity(statement: &str) -> Result<(String, String), StorageError> {
    let tokens: Vec<&str> = statement.split_whitespace().collect();
    if tokens.len() < 8
        || !tokens[0].eq_ignore_ascii_case("CREATE")
        || !tokens[1].eq_ignore_ascii_case("INDEX")
        || !tokens[2].eq_ignore_ascii_case("IF")
        || !tokens[3].eq_ignore_ascii_case("NOT")
        || !tokens[4].eq_ignore_ascii_case("EXISTS")
        || !tokens[6].eq_ignore_ascii_case("ON")
    {
        return Err(StorageError::new("database_internal", "invalid deferred SQLite index statement"));
    }
    let table_name = tokens[7].split('(').next().unwrap_or("");
    Ok((tokens[5].to_owned(), table_name.to_owned()))
}

fn run_write_tx<T, F>(conn: &Connection, mut op: F) -> Result<T, StorageError>
where
    F: FnMut(&Connection) -> Result<T, StorageError>,
{
    for attempt in 0..5u32 {
        match conn.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {}
            Err(err) => {
                let msg = err.to_string().to_ascii_lowercase();
                if (msg.contains("locked") || msg.contains("busy")) && attempt < 4 {
                    std::thread::sleep(Duration::from_millis(50u64 << attempt));
                    continue;
                }
                return Err(sq_err(err));
            }
        }
        match op(conn) {
            Ok(val) => {
                conn.execute_batch("COMMIT").map_err(sq_err)?;
                return Ok(val);
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(err);
            }
        }
    }
    Err(StorageError::new("database_busy", "SQLite deep-clean write retries exhausted"))
}

fn checkpoint_wal(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").map_err(sq_err)
}

fn sql_bytes(val: rusqlite::types::ValueRef<'_>) -> Result<Vec<u8>, StorageError> {
    match val {
        rusqlite::types::ValueRef::Blob(b) => Ok(b.to_vec()),
        rusqlite::types::ValueRef::Text(t) => Ok(t.to_vec()),
        _ => Err(StorageError::new("database_integrity", "payload has an invalid SQLite value type")),
    }
}

fn exact_table_measurement(
    row_count: i64,
    payload_bytes: i64,
    min_rowid: Option<i64>,
    max_rowid: Option<i64>,
) -> Value {
    let rows = row_count.max(0);
    let encoded = payload_bytes.max(0);
    let minimum = min_rowid.unwrap_or(0);
    let maximum = max_rowid.unwrap_or(0);
    let span = if rows > 0 { maximum - minimum + 1 } else { 0 };
    let avg = if rows > 0 { ((encoded as f64) / (rows as f64)).round() as i64 } else { 0 };
    json!({
        "measurement": "exact_encoded_payload",
        "row_count": rows,
        "min_rowid": minimum,
        "max_rowid": maximum,
        "rowid_span": span,
        "rowid_holes": (span - rows).max(0),
        "payload_bytes": encoded,
        "avg_payload_bytes": avg,
        "estimated_bytes": encoded,
        "estimated_bytes_is_exact": true,
    })
}

fn payload_length_expr(columns: &[&str]) -> String {
    columns
        .iter()
        .map(|col| format!("length(CAST(COALESCE({},'') AS BLOB))", quote_ident(col)))
        .collect::<Vec<_>>()
        .join("+")
}

fn is_budget_error(err: &rusqlite::Error, deadline: Instant) -> bool {
    err.to_string().to_ascii_lowercase().contains("interrupted") && Instant::now() >= deadline
}

fn measure_table(
    conn: &Connection,
    table: &str,
    columns: &[&str],
    deadline: Instant,
) -> Result<Value, rusqlite::Error> {
    let sql = format!(
        "SELECT count(*), COALESCE(sum({}), 0), min(rowid), max(rowid) FROM {}",
        payload_length_expr(columns),
        quote_ident(table)
    );
    let (rows, bytes, min_id, max_id): (i64, i64, Option<i64>, Option<i64>) =
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let _ = deadline;
    Ok(exact_table_measurement(rows, bytes, min_id, max_id))
}

fn measure_storage_conversation_turns(conn: &Connection, min_bytes: i64) -> Result<Value, rusqlite::Error> {
    let sql = "SELECT count(*), COALESCE(sum(projection_bytes+settlement_bytes),0), \
               min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN projection_bytes>=? THEN 1 ELSE 0 END),0), \
               COALESCE(sum(CASE WHEN projection_bytes>=? THEN projection_bytes ELSE 0 END),0) \
               FROM (SELECT rowid, length(CAST(projection_json AS BLOB)) AS projection_bytes, \
               length(CAST(settlement_json AS BLOB)) AS settlement_bytes FROM storage_conversation_turns)";
    let (rows, bytes, min_id, max_id, cand_rows, cand_bytes): (i64, i64, Option<i64>, Option<i64>, i64, i64) = conn
        .query_row(sql, params![min_bytes, min_bytes], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
    let mut m = exact_table_measurement(rows, bytes, min_id, max_id);
    m["turn_projection_codec_candidates"] = json!({
        "measurement": "exact_threshold_source_payload",
        "minimum_projection_bytes": min_bytes,
        "row_count": cand_rows.max(0),
        "projection_bytes": cand_bytes.max(0),
        "semantic_savings_require_offline_validation": true,
    });
    Ok(m)
}

fn measure_storage_records(conn: &Connection) -> Result<Value, rusqlite::Error> {
    let min_bytes = TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES as i64;
    let sql = "SELECT count(*), COALESCE(sum(payload_bytes),0), min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN namespace='task_results' AND payload_bytes>=? THEN 1 ELSE 0 END),0), \
               COALESCE(sum(CASE WHEN namespace='task_results' AND payload_bytes>=? THEN payload_bytes ELSE 0 END),0) \
               FROM (SELECT rowid, namespace, length(CAST(value_json AS BLOB)) AS payload_bytes FROM storage_records)";
    let (rows, bytes, min_id, max_id, cand_rows, cand_bytes): (i64, i64, Option<i64>, Option<i64>, i64, i64) = conn
        .query_row(sql, params![min_bytes, min_bytes], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
    let mut m = exact_table_measurement(rows, bytes, min_id, max_id);
    m["task_result_field_codec_candidates"] = json!({
        "measurement": "exact_threshold_source_payload",
        "minimum_document_bytes": min_bytes,
        "row_count": cand_rows.max(0),
        "source_document_bytes": cand_bytes.max(0),
        "semantic_savings_require_offline_validation": true,
    });
    Ok(m)
}

fn measure_storage_events(conn: &Connection, deadline: Instant) -> Result<Value, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT stream_kind, event_type, count(*), COALESCE(sum(length(CAST(event_json AS BLOB))), 0), \
         min(rowid), max(rowid), min(created_at_ms), max(created_at_ms) \
         FROM storage_events GROUP BY stream_kind, event_type ORDER BY stream_kind, event_type LIMIT ?",
    )?;
    let rows_iter = stmt.query_map(params![(ANALYZE_EVENT_GROUP_LIMIT + 1) as i64], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        ))
    })?;
    let rows: Vec<_> = rows_iter.collect::<Result<Vec<_>, _>>()?;
    let truncated = rows.len() > ANALYZE_EVENT_GROUP_LIMIT;
    let visible = &rows[..rows.len().min(ANALYZE_EVENT_GROUP_LIMIT)];
    let mut m = if truncated {
        measure_table(conn, "storage_events", &["event_json"], deadline)?
    } else {
        let total_rows: i64 = rows.iter().map(|r| r.2).sum();
        let total_bytes: i64 = rows.iter().map(|r| r.3).sum();
        let min_id = rows.iter().filter_map(|r| r.4).min();
        let max_id = rows.iter().filter_map(|r| r.5).max();
        exact_table_measurement(total_rows, total_bytes, min_id, max_id)
    };
    let groups: Vec<Value> = visible
        .iter()
        .map(|r| {
            let avg = ((r.3 as f64) / (r.2.max(1) as f64)).round() as i64;
            json!({
                "stream_kind": r.0,
                "event_type": r.1,
                "row_count": r.2,
                "payload_bytes": r.3,
                "avg_payload_bytes": avg,
                "oldest_created_at_ms": r.6,
                "newest_created_at_ms": r.7,
            })
        })
        .collect();
    m["groups"] = Value::Array(groups);
    m["group_limit"] = json!(ANALYZE_EVENT_GROUP_LIMIT);
    m["groups_truncated"] = json!(truncated);
    Ok(m)
}

fn measure_storage_conversations(conn: &Connection) -> Result<(Value, Value), rusqlite::Error> {
    let sql = "SELECT count(*), COALESCE(sum(length(CAST(messages_json AS BLOB))),0), \
               COALESCE(sum(length(CAST(search_text AS BLOB))),0), min(rowid), max(rowid), \
               COALESCE(sum(CASE WHEN search_text<>'' THEN 1 ELSE 0 END),0) FROM storage_conversations";
    let (rows, msg_bytes, search_bytes, min_id, max_id, cand_rows): (i64, i64, i64, Option<i64>, Option<i64>, i64) =
        conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    let m = exact_table_measurement(rows, msg_bytes.max(0) + search_bytes.max(0), min_id, max_id);
    let retirement = json!({
        "mode": "rebuildable_header_projection_retirement",
        "measurement": "exact_encoded_payload",
        "measurement_complete": true,
        "candidate_rows": cand_rows.max(0),
        "payload_bytes": search_bytes.max(0),
    });
    Ok((m, retirement))
}

fn measure_transport_retention(
    conn: &Connection,
    existing_tables: &BTreeSet<String>,
    ttl_days: f64,
    now_ms: i64,
    deadline: Instant,
) -> Value {
    let attempt_cutoff_ms = (now_ms as f64 - ttl_days * 86_400_000.0) as i64;
    let placeholders = vec!["?"; STRUCTURAL_EVENT_TYPES.len()].join(",");
    let sidecar_sql = "SELECT count(*), COALESCE(sum(length(CAST(events.payload_json AS BLOB))), 0) \
         FROM storage_attempt_events AS events \
         JOIN storage_generation_attempts AS attempts ON attempts.attempt_id = events.attempt_id \
         WHERE attempts.status NOT IN ('pending','running') \
         AND attempts.settled_at IS NOT NULL AND attempts.settled_at < ? \
         AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
         WHERE changes.attempt_id=attempts.attempt_id AND changes.attempt_sequence IS NOT NULL)";
    let attempt_sql = "SELECT count(*), COALESCE(sum(length(CAST(old.payload AS BLOB))), 0) \
         FROM attempt_events AS old WHERE old.created_at < ? \
         AND EXISTS (SELECT 1 FROM attempt_events AS newer WHERE newer.attempt_id = old.attempt_id AND newer.seq > old.seq)";
    let task_stream_sql = format!(
        "SELECT count(*), COALESCE(sum(length(CAST(payload AS BLOB))), 0) \
         FROM task_events WHERE ts_ms < ? AND type NOT IN ({placeholders})"
    );
    let task_struct_sql = format!(
        "SELECT count(*), COALESCE(sum(length(CAST(payload AS BLOB))), 0) \
         FROM task_events WHERE ts_ms < ? AND type IN ({placeholders})"
    );

    let specs: Vec<(&str, &[&str], String, Vec<rusqlite::types::Value>)> = vec![
        (
            "storage_attempt_events",
            &["storage_attempt_events", "storage_generation_attempts", "storage_conversation_changes"],
            sidecar_sql.to_owned(),
            vec![rusqlite::types::Value::Integer(attempt_cutoff_ms)],
        ),
        (
            "attempt_events",
            &["attempt_events"],
            attempt_sql.to_owned(),
            vec![rusqlite::types::Value::Integer(attempt_cutoff_ms)],
        ),
        (
            "task_events_streaming",
            &["task_events"],
            task_stream_sql,
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STREAMING_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect(),
        ),
        (
            "task_events_structural",
            &["task_events"],
            task_struct_sql,
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect(),
        ),
    ];

    let mut sources = Map::new();
    let mut complete = true;
    let mut timed_out = false;
    let mut candidate_rows = 0i64;
    let mut candidate_payload_bytes = 0i64;
    let mut completed_sources = 0usize;

    for (name, required, sql, bind) in specs {
        if !required.iter().all(|t| existing_tables.contains(*t)) {
            sources.insert(name.into(), json!({"measurement": "not_applicable", "row_count": 0, "payload_bytes": 0}));
            continue;
        }
        if timed_out || Instant::now() >= deadline {
            complete = false;
            timed_out = true;
            sources.insert(name.into(), json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}));
            continue;
        }
        let res: Result<(i64, i64), rusqlite::Error> =
            conn.query_row(&sql, rusqlite::params_from_iter(bind.iter()), |r| Ok((r.get(0)?, r.get(1)?)));
        match res {
            Ok((rows, bytes)) => {
                let rows = rows.max(0);
                let bytes = bytes.max(0);
                candidate_rows += rows;
                candidate_payload_bytes += bytes;
                completed_sources += 1;
                sources.insert(
                    name.into(),
                    json!({
                        "measurement": "exact_expired_payload",
                        "row_count": rows,
                        "payload_bytes": bytes,
                    }),
                );
            }
            Err(err) => {
                complete = false;
                if is_budget_error(&err, deadline) {
                    timed_out = true;
                    sources.insert(
                        name.into(),
                        json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}),
                    );
                } else {
                    sources.insert(name.into(), json!({"error": err.to_string(), "measurement": "not_completed"}));
                }
            }
        }
    }

    json!({
        "measurement": "exact_expired_payload",
        "measurement_complete": complete,
        "timed_out": timed_out,
        "ttl_days": ttl_days,
        "candidate_rows": candidate_rows,
        "candidate_payload_bytes": candidate_payload_bytes,
        "completed_sources": completed_sources,
        "sources": Value::Object(sources),
    })
}

fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    let blocks = meta.blocks() * 512;
    if blocks > 0 {
        blocks
    } else {
        meta.len()
    }
}

fn operator_managed_large_file_inventory(data_dir: &Path, excluded: &HashSet<String>, min_bytes: u64) -> Value {
    let mut entries: Vec<PathBuf> =
        fs::read_dir(data_dir).map(|it| it.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut rows = Vec::new();
    let mut scanned = 0usize;
    let mut capped = false;
    let mut total_logical = 0u64;
    let mut total_allocated = 0u64;
    for path in entries {
        if scanned >= OPERATOR_MANAGED_FILE_SCAN_LIMIT {
            capped = true;
            break;
        }
        scanned += 1;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if excluded.contains(&name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() || meta.len() < min_bytes {
            continue;
        }
        let alloc = allocated_bytes(&meta);
        let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9;
        total_logical += meta.len();
        total_allocated += alloc;
        rows.push(json!({
            "name": name,
            "path": path.to_string_lossy(),
            "logical_bytes": meta.len(),
            "allocated_bytes": alloc,
            "modified_at_unix_s": (mtime * 1000.0).round() / 1000.0,
            "lifecycle": "owner_signoff_required",
        }));
    }
    json!({
        "minimum_logical_bytes": min_bytes,
        "entry_scan_limit": OPERATOR_MANAGED_FILE_SCAN_LIMIT,
        "scanned_entries": scanned,
        "capped": capped,
        "count": rows.len(),
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "artifacts": rows,
    })
}

fn operator_managed_directory_inventory(data_dir: &Path) -> Value {
    let mut selected: BTreeMap<String, (PathBuf, &'static str)> = BTreeMap::new();
    for (name, lifecycle) in
        [("db_snapshots", "retired_sqlite_backup_owner_review"), ("pg_backups", "postgres_backup_owner_review")]
    {
        let p = data_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_dir() {
                selected.insert(name.to_owned(), (p, lifecycle));
            }
        }
    }
    let mut root_scanned = 0usize;
    let mut root_capped = false;
    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            if root_scanned >= OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT {
                root_capped = true;
                break;
            }
            root_scanned += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("retired_migration_artifacts-") && !selected.contains_key(&name) {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    if meta.file_type().is_dir() {
                        selected.insert(name, (entry.path(), "retired_migration_owner_review"));
                    }
                }
            }
        }
    }

    let mut directories = Vec::new();
    let mut total_count = 0usize;
    let mut total_logical = 0u64;
    let mut total_allocated = 0u64;
    for (name, (dir, lifecycle)) in selected {
        let mut artifacts: Vec<(u64, String, Value, u64)> = Vec::new();
        let mut scanned = 0usize;
        let mut capped = false;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if scanned >= OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT {
                    capped = true;
                    break;
                }
                scanned += 1;
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if !meta.file_type().is_file() {
                    continue;
                }
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                let logical = meta.len();
                let alloc = allocated_bytes(&meta);
                let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9;
                let item = json!({
                    "name": entry_name,
                    "path": path.to_string_lossy(),
                    "logical_bytes": logical,
                    "allocated_bytes": alloc,
                    "modified_at_unix_s": (mtime * 1000.0).round() / 1000.0,
                    "hard_link_count": meta.nlink().max(1),
                });
                artifacts.push((alloc, entry_name, item, logical));
            }
        }
        artifacts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let dir_logical: u64 = artifacts.iter().map(|a| a.3).sum();
        let dir_allocated: u64 = artifacts.iter().map(|a| a.0).sum();
        let dir_count = artifacts.len();
        total_count += dir_count;
        total_logical += dir_logical;
        total_allocated += dir_allocated;
        let rows: Vec<Value> = artifacts.into_iter().map(|a| a.2).collect();
        directories.push(json!({
            "name": name,
            "path": dir.to_string_lossy(),
            "lifecycle": lifecycle,
            "entry_scan_limit": OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT,
            "scanned_entries": scanned,
            "capped": capped,
            "count": dir_count,
            "total_logical_bytes": dir_logical,
            "total_allocated_bytes": dir_allocated,
            "artifacts": rows,
        }));
    }
    json!({
        "root_entry_scan_limit": OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT,
        "root_scanned_entries": root_scanned,
        "root_capped": root_capped,
        "directory_count": directories.len(),
        "count": total_count,
        "total_logical_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "directories": directories,
    })
}

fn format_ttl_g(ttl_days: f64) -> String {
    if ttl_days.fract() == 0.0 && ttl_days.abs() < 1e12 {
        format!("{}", ttl_days as i64)
    } else {
        format!("{ttl_days}")
    }
}

fn offline_maintenance_plan(compaction_plan: &Value) -> Value {
    let physical_freelist = compaction_plan["offline_compaction_recommended"].as_bool().unwrap_or(false);
    let index_work = compaction_plan["offline_index_maintenance_required"].as_bool().unwrap_or(false);
    let expired_payload_bytes = compaction_plan["transport_retention"]["candidate_payload_bytes"].as_i64().unwrap_or(0);
    let mirror = &compaction_plan["legacy_conversation_mirror_retirement"];
    let mirror_payload_bytes = if mirror["measurement_complete"].as_bool().unwrap_or(false) {
        mirror["measured_payload_bytes"].as_i64().unwrap_or(0)
    } else {
        0
    };
    let header_search = &compaction_plan["conversation_search_text_retirement"];
    let header_search_payload_bytes = if header_search["measurement_complete"].as_bool().unwrap_or(false) {
        header_search["payload_bytes"].as_i64().unwrap_or(0)
    } else {
        0
    };

    let mut reasons = Vec::new();
    if physical_freelist {
        reasons.push("bulk_freelist");
    }
    if expired_payload_bytes > 0 {
        reasons.push("expired_transport");
    }
    if mirror_payload_bytes > 0 {
        reasons.push("conditional_legacy_conversation_mirrors");
    }
    if header_search_payload_bytes > 0 {
        reasons.push("rebuildable_conversation_search_text");
    }
    if index_work {
        reasons.push("deferred_index_maintenance");
    }

    let requires_physical_reclaim =
        physical_freelist || expired_payload_bytes > 0 || mirror_payload_bytes > 0 || header_search_payload_bytes > 0;
    let mut mode = "none";
    let mut command = String::new();
    let mut blocked_reason = "";
    if requires_physical_reclaim {
        if compaction_plan["verified_copy_capacity_ok"].as_bool().unwrap_or(false) {
            mode = "verified_copy";
            let mut parts = vec!["python3 scripts/storage_deep_clean.py".to_owned(), "--offline".to_owned()];
            if mirror_payload_bytes > 0 {
                parts.push("--retire-legacy-conversation-mirrors".to_owned());
            }
            let ttl_days = compaction_plan["transport_retention"]["ttl_days"].as_f64().unwrap_or(1.0);
            parts.push("--ttl-days".to_owned());
            parts.push(format_ttl_g(ttl_days));
            parts.push("--confirm".to_owned());
            command = parts.join(" ");
        } else {
            mode = "verified_copy_capacity_blocked";
            blocked_reason = "insufficient_free_bytes_for_verified_copy";
        }
    } else if index_work {
        mode = "index_only";
        command = "python3 scripts/storage_deep_clean.py --offline --no-vacuum --confirm".to_owned();
    }

    json!({
        "recommended": !reasons.is_empty(),
        "mode": mode,
        "reasons": reasons,
        "requires_stopped_server": !reasons.is_empty(),
        "requires_physical_reclaim": requires_physical_reclaim,
        "expired_transport_payload_bytes": expired_payload_bytes,
        "conditional_legacy_mirror_payload_bytes": mirror_payload_bytes,
        "rebuildable_conversation_search_text_bytes": header_search_payload_bytes,
        "recommended_command": command,
        "blocked_reason": blocked_reason,
    })
}

/// `storage_deep_clean --analyze`.
pub fn analyze(project_root: &Path, ttl_days: f64) -> Result<Value, StorageError> {
    if !ttl_days.is_finite() || ttl_days <= 0.0 {
        return Err(StorageError::new("database_invalid_payload", "ttl_days must be a positive finite number"));
    }
    let data_dir = project_root.join("data");
    let path = data_dir.join("tofu.db");
    let header = parse_header(&path)?;
    let live_bytes = header["live_bytes"].as_u64().unwrap_or(0);
    let (src_bytes, reserve_bytes, required_free) = copy_capacity_requirement(live_bytes, 0);
    let available = free_disk_bytes(&data_dir)?;
    let freelist_pages = header["freelist_pages"].as_u64().unwrap_or(0) as i64;
    let page_count = header["page_count"].as_u64().unwrap_or(0) as i64;

    let mut rollback_inventory = policy::rollback_artifact_inventory(&data_dir);
    let mut excluded: HashSet<String> = ["tofu.db", "tofu.db-wal", "tofu.db-shm"].into_iter().map(Into::into).collect();
    if let Some(items) = rollback_inventory["artifacts"].as_array_mut() {
        for artifact in items {
            if let Some(name) = artifact["name"].as_str().map(ToOwned::to_owned) {
                artifact["retire_command"] =
                    json!(format!("python3 scripts/storage_deep_clean.py --retire-rollback {name} --confirm"));
                excluded.insert(name);
            }
        }
    }
    let sqlite_backups = policy::verified_backup_inventory(&data_dir.join("backups"));
    let operator_managed =
        operator_managed_large_file_inventory(&data_dir, &excluded, OPERATOR_MANAGED_LARGE_FILE_MIN_BYTES);
    let operator_directories = operator_managed_directory_inventory(&data_dir);
    let total_recovery_alloc = rollback_inventory["total_allocated_bytes"].as_u64().unwrap_or(0)
        + sqlite_backups["total_allocated_bytes"].as_u64().unwrap_or(0)
        + operator_managed["total_allocated_bytes"].as_u64().unwrap_or(0)
        + operator_directories["total_allocated_bytes"].as_u64().unwrap_or(0);

    let mut compaction_plan = json!({
        "source_bytes": src_bytes,
        "reserve_bytes": reserve_bytes,
        "required_free_bytes": required_free,
        "available_free_bytes": available,
        "verified_copy_capacity_ok": available >= required_free,
        "offline_compaction_recommended": requires_offline_compaction(freelist_pages, page_count),
    });

    let conn = open_ro(&path)?;
    let existing = schema_names(&conn, "table")?;
    let existing_indexes = schema_names(&conn, "index")?;
    let mut applicable_indexes = Vec::new();
    for statement in &schema::contract().deferred_indexes {
        let (index_name, table_name) = deferred_index_identity(&schema::render_sqlite(statement))?;
        if existing.contains(&table_name) {
            applicable_indexes.push(index_name);
        }
    }
    let missing_indexes: Vec<String> =
        applicable_indexes.into_iter().filter(|n| !existing_indexes.contains(n)).collect();
    let obsolete_indexes: Vec<String> = OBSOLETE_DEFERRED_INDEX_NAMES
        .iter()
        .filter(|n| existing_indexes.contains(**n))
        .map(|s| (*s).to_owned())
        .collect();
    compaction_plan["missing_deferred_indexes"] = json!(missing_indexes);
    compaction_plan["obsolete_deferred_indexes"] = json!(obsolete_indexes);
    compaction_plan["offline_index_maintenance_required"] =
        json!(!missing_indexes.is_empty() || !obsolete_indexes.is_empty());

    let retention_mode = if TASK_EVENT_RETENTION_INDEX_NAMES.iter().all(|n| existing_indexes.contains(*n)) {
        "tier_partial_v2"
    } else if existing_indexes.contains(LEGACY_TASK_EVENT_RETENTION_INDEX_NAME) {
        "legacy_exact_type"
    } else {
        "disabled_missing_index"
    };
    compaction_plan["online_event_retention"] = json!({
        "mode": retention_mode,
        "legacy_event_type_limit": if retention_mode == "legacy_exact_type" { LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT } else { 0 },
    });

    let mirror_tables = ["conversation_messages", "conversation_turns", "conversations", "storage_conversations"];
    let mut mirror_presence = Map::new();
    let mut mirror_available = true;
    for t in mirror_tables {
        let present = existing.contains(t);
        if !present {
            mirror_available = false;
        }
        mirror_presence.insert(t.into(), Value::Bool(present));
    }
    compaction_plan["legacy_conversation_mirror_retirement"] = json!({
        "available": mirror_available,
        "table_presence": Value::Object(mirror_presence),
        "mode": if mirror_available { "explicit_offline_semantic_verification" } else { "not_applicable" },
        "command": if mirror_available {
            "python3 scripts/storage_deep_clean.py --offline --retire-legacy-conversation-mirrors --confirm"
        } else { "" },
        "measured_payload_bytes": 0,
        "measurement_complete": false,
    });

    let search_retirement_available = table_has_columns(&conn, "storage_conversations", &["search_text"])?;
    let mut search_retirement = json!({
        "available": search_retirement_available,
        "mode": if search_retirement_available { "rebuildable_header_projection_retirement" } else { "not_applicable" },
        "measurement": "not_completed",
        "measurement_complete": false,
        "candidate_rows": 0,
        "payload_bytes": 0,
    });

    let scan_started = Instant::now();
    let deadline = scan_started + Duration::from_secs_f64(ANALYZE_SQL_BUDGET_SECONDS);
    conn.progress_handler(ANALYZE_SQL_PROGRESS_STEPS, Some(move || Instant::now() >= deadline));

    let mut tables = Map::new();
    let mut completed_tables = 0usize;
    let mut timed_out = false;

    for (table, columns) in ANALYZE_TABLES {
        if !existing.contains(*table) {
            continue;
        }
        if timed_out || Instant::now() >= deadline {
            timed_out = true;
            tables
                .insert((*table).into(), json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}));
            continue;
        }
        let result = match *table {
            "storage_events" => measure_storage_events(&conn, deadline),
            "storage_conversation_turns" => {
                measure_storage_conversation_turns(&conn, TURN_PROJECTION_CODEC_MIN_BYTES as i64)
            }
            "storage_records" => measure_storage_records(&conn),
            "storage_conversations" => match measure_storage_conversations(&conn) {
                Ok((m, ret)) => {
                    if let (Some(dst), Some(src)) = (search_retirement.as_object_mut(), ret.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Ok(m)
                }
                Err(e) => Err(e),
            },
            _ => measure_table(&conn, table, columns, deadline),
        };
        match result {
            Ok(m) => {
                tables.insert((*table).into(), m);
                completed_tables += 1;
            }
            Err(err) => {
                if is_budget_error(&err, deadline) {
                    timed_out = true;
                    tables.insert(
                        (*table).into(),
                        json!({"error": "analysis_budget_exhausted", "measurement": "not_completed"}),
                    );
                } else {
                    tables.insert((*table).into(), json!({"error": err.to_string()}));
                }
            }
        }
    }

    if search_retirement_available && !search_retirement["measurement_complete"].as_bool().unwrap_or(false) {
        if let Some(err) = tables.get("storage_conversations").and_then(|v| v.get("error")).cloned() {
            search_retirement["error"] = err;
        }
    }
    compaction_plan["conversation_search_text_retirement"] = search_retirement;

    let retention = measure_transport_retention(&conn, &existing, ttl_days, now_unix_ms(), deadline);
    timed_out = timed_out || retention["timed_out"].as_bool().unwrap_or(false);
    let completed_retention = retention["completed_sources"].as_u64().unwrap_or(0);
    compaction_plan["transport_retention"] = retention;

    conn.progress_handler(0, None::<fn() -> bool>);
    drop(conn);

    let mirror_tables_only = ["conversations", "conversation_messages", "conversation_turns"];
    let mirror_complete = mirror_available
        && mirror_tables_only.iter().all(|t| {
            tables.get(*t).and_then(|m| m.get("measurement")).and_then(Value::as_str) == Some("exact_encoded_payload")
        });
    compaction_plan["legacy_conversation_mirror_retirement"]["measurement_complete"] = json!(mirror_complete);
    if mirror_complete {
        let sum: i64 = mirror_tables_only
            .iter()
            .map(|t| tables.get(*t).and_then(|m| m.get("payload_bytes")).and_then(Value::as_i64).unwrap_or(0))
            .sum();
        compaction_plan["legacy_conversation_mirror_retirement"]["measured_payload_bytes"] = json!(sum);
    }

    compaction_plan["offline_maintenance"] = offline_maintenance_plan(&compaction_plan);
    let elapsed_s = (scan_started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;

    Ok(json!({
        "authority": path.to_string_lossy(),
        "header": header,
        "compaction_plan": compaction_plan,
        "recovery_artifacts": {
            "deep_clean_rollbacks": rollback_inventory,
            "verified_sqlite_backups": sqlite_backups,
            "operator_managed_large_files": operator_managed,
            "operator_managed_directories": operator_directories,
            "total_allocated_bytes": total_recovery_alloc,
        },
        "tables": Value::Object(tables),
        "table_scan": {
            "method": "exact_encoded_payload",
            "budget_seconds": ANALYZE_SQL_BUDGET_SECONDS,
            "progress_steps": ANALYZE_SQL_PROGRESS_STEPS,
            "completed_tables": completed_tables,
            "completed_retention_sources": completed_retention,
            "timed_out": timed_out,
            "elapsed_seconds": elapsed_s,
        },
    }))
}

// ── Offline maintenance phases ───────────────────────────────────────────

fn delete_eligible_transport_rows(conn: &Connection, cutoff_ms: i64) -> Result<u64, StorageError> {
    let tables = schema_names(conn, "table")?;
    if !tables.contains("storage_attempt_events")
        || !tables.contains("storage_generation_attempts")
        || !tables.contains("storage_conversation_changes")
    {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut last_settled = -1i64;
    let mut last_attempt = String::new();
    let select_sql = "SELECT attempt_id, settled_at FROM storage_generation_attempts \
         WHERE status NOT IN ('pending','running') AND settled_at IS NOT NULL AND settled_at < ? \
         AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
         WHERE changes.attempt_id=storage_generation_attempts.attempt_id AND changes.attempt_sequence IS NOT NULL) \
         AND (settled_at > ? OR (settled_at = ? AND attempt_id > ?)) \
         ORDER BY settled_at, attempt_id LIMIT 64";
    loop {
        let batch: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(select_sql).map_err(sq_err)?;
            let rows = stmt
                .query_map(params![cutoff_ms, last_settled, last_settled, last_attempt.as_str()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if batch.is_empty() {
            return Ok(total);
        }
        let deleted = run_write_tx(conn, |c| {
            let mut n = 0u64;
            for (attempt_id, _) in &batch {
                n += c.execute("DELETE FROM storage_attempt_events WHERE attempt_id=?", [attempt_id]).map_err(sq_err)?
                    as u64;
            }
            Ok(n)
        })?;
        total += deleted;
        let last = batch.last().expect("non-empty");
        last_attempt = last.0.clone();
        last_settled = last.1;
        checkpoint_wal(conn)?;
    }
}

fn bounded_payload_batch(
    rows: &[(i64, usize)],
    budget: usize,
    purpose: &str,
) -> Result<(Vec<i64>, usize), StorageError> {
    let mut rowids = Vec::new();
    let mut bytes = 0usize;
    for &(rowid, size) in rows {
        if size > budget {
            return Err(StorageError::new(
                "database_unavailable",
                format!("{purpose} row exceeds the offline cleanup byte budget"),
            ));
        }
        if !rowids.is_empty() && bytes + size > budget {
            break;
        }
        rowids.push(rowid);
        bytes += size;
        if bytes >= budget {
            break;
        }
    }
    Ok((rowids, bytes))
}

fn drain_legacy_transport_rows(
    conn: &Connection,
    table: &str,
    candidate_sql: &str,
    bind: &[rusqlite::types::Value],
    purpose: &str,
) -> Result<Value, StorageError> {
    let mut total_rows = 0u64;
    let mut total_bytes = 0usize;
    let mut batches = 0u64;
    let mut max_batch_bytes = 0usize;
    loop {
        let mut full_bind = bind.to_vec();
        full_bind.push(rusqlite::types::Value::Integer(LEGACY_TRANSPORT_SELECT_ROWS as i64));
        let candidates: Vec<(i64, usize)> = {
            let mut stmt = conn.prepare(candidate_sql).map_err(sq_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(full_bind.iter()), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as usize))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        let (rowids, payload_bytes) =
            bounded_payload_batch(&candidates, LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES, "legacy transport")?;
        if rowids.is_empty() {
            return Ok(json!({
                "deleted_rows": total_rows,
                "deleted_payload_bytes": total_bytes,
                "batches": batches,
                "max_batch_payload_bytes": max_batch_bytes,
                "batch_payload_budget_bytes": LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES,
                "selection_row_limit": LEGACY_TRANSPORT_SELECT_ROWS,
            }));
        }
        let placeholders = vec!["?"; rowids.len()].join(",");
        let del_sql = format!("DELETE FROM {} WHERE rowid IN ({placeholders})", quote_ident(table));
        let deleted = run_write_tx(conn, |c| {
            let n = c.execute(&del_sql, rusqlite::params_from_iter(rowids.iter())).map_err(sq_err)?;
            if n != rowids.len() {
                return Err(StorageError::new(
                    "database_integrity",
                    format!("{purpose} selected {} rows but deleted {n}", rowids.len()),
                ));
            }
            Ok(n as u64)
        })?;
        total_rows += deleted;
        total_bytes += payload_bytes;
        batches += 1;
        max_batch_bytes = max_batch_bytes.max(payload_bytes);
        checkpoint_wal(conn)?;
    }
}

fn delete_expired_legacy_transport_rows(
    conn: &Connection,
    attempt_cutoff_ms: i64,
    now_ms: i64,
) -> Result<Value, StorageError> {
    let mut report = Map::new();
    report.insert("mode".into(), json!("bounded_expired_transport"));

    if table_has_columns(conn, "attempt_events", &["attempt_id", "seq", "payload", "created_at"])? {
        let sql = "SELECT old.rowid, length(CAST(old.payload AS BLOB)) FROM attempt_events AS old \
                   WHERE old.created_at < ? AND EXISTS (SELECT 1 FROM attempt_events AS newer \
                   WHERE newer.attempt_id = old.attempt_id AND newer.seq > old.seq) \
                   ORDER BY old.created_at, old.rowid LIMIT ?";
        let mut res = drain_legacy_transport_rows(
            conn,
            "attempt_events",
            sql,
            &[rusqlite::types::Value::Integer(attempt_cutoff_ms)],
            "legacy attempt transport retention",
        )?;
        let retained: i64 = conn.query_row("SELECT count(*) FROM attempt_events", [], |r| r.get(0)).map_err(sq_err)?;
        res["retained_rows"] = json!(retained);
        report.insert("attempt_events".into(), res);
    } else {
        report.insert("attempt_events".into(), json!({"available": false, "deleted_rows": 0}));
    }

    if table_has_columns(conn, "task_events", &["type", "payload", "ts_ms"])? {
        let placeholders = vec!["?"; STRUCTURAL_EVENT_TYPES.len()].join(",");
        let stream_sql = format!(
            "SELECT rowid, length(CAST(payload AS BLOB)) FROM task_events \
             WHERE ts_ms < ? AND type NOT IN ({placeholders}) ORDER BY ts_ms, rowid LIMIT ?"
        );
        let struct_sql = format!(
            "SELECT rowid, length(CAST(payload AS BLOB)) FROM task_events \
             WHERE ts_ms < ? AND type IN ({placeholders}) ORDER BY ts_ms, rowid LIMIT ?"
        );
        let stream_bind: Vec<rusqlite::types::Value> =
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STREAMING_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect();
        let struct_bind: Vec<rusqlite::types::Value> =
            std::iter::once(rusqlite::types::Value::Integer(now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS))
                .chain(STRUCTURAL_EVENT_TYPES.iter().map(|s| rusqlite::types::Value::Text((*s).to_owned())))
                .collect();
        let streaming = drain_legacy_transport_rows(
            conn,
            "task_events",
            &stream_sql,
            &stream_bind,
            "legacy streaming task-event retention",
        )?;
        let structural = drain_legacy_transport_rows(
            conn,
            "task_events",
            &struct_sql,
            &struct_bind,
            "legacy structural task-event retention",
        )?;
        let retained: i64 = conn.query_row("SELECT count(*) FROM task_events", [], |r| r.get(0)).map_err(sq_err)?;
        report.insert(
            "task_events".into(),
            json!({"streaming": streaming, "structural": structural, "retained_rows": retained}),
        );
    } else {
        report.insert("task_events".into(), json!({"available": false, "deleted_rows": 0}));
    }

    Ok(Value::Object(report))
}

fn maintain_task_event_rows(conn: &Connection, now_ms: i64) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_events",
        &["stream_kind", "event_type", "event_kind", "event_json", "created_at_ms"],
    )? {
        return Ok(json!({"available": false, "mode": "missing_storage_events"}));
    }
    let stream_cutoff = now_ms - TASK_EVENT_STREAMING_RETENTION_MS;
    let structural_cutoff = now_ms - TASK_EVENT_STRUCTURAL_RETENTION_MS;
    conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS _deep_clean_task_event_deletes(rowid INTEGER PRIMARY KEY)")
        .map_err(sq_err)?;

    let mut cursor_rowid = 0i64;
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut scan_batches = 0usize;
    let mut write_batches = 0usize;
    let mut deleted_rows = 0usize;
    let mut deleted_streaming_rows = 0usize;
    let mut deleted_structural_rows = 0usize;
    let mut deleted_payload_bytes = 0usize;
    let mut reclassified_blank_rows = 0usize;
    let mut opaque_blank_rows = 0usize;
    let mut invalid_blank_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut compressed_rows = 0usize;
    let mut compression_saved_bytes = 0usize;
    let mut already_compressed_rows = 0usize;
    let mut usage_projection_candidates = 0usize;
    let mut usage_projected_rows = 0usize;
    let mut usage_projection_input_bytes = 0usize;
    let mut usage_projection_output_bytes = 0usize;
    let mut usage_projection_removed_bytes = 0usize;
    let mut invalid_usage_rows = 0usize;
    let mut non_object_usage_rows = 0usize;
    let mut max_batch_payload_bytes = 0usize;

    loop {
        let candidates: Vec<(i64, String, String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT rowid, event_type, event_kind, created_at_ms, \
                     length(CAST(event_json AS BLOB)) AS payload_bytes \
                     FROM storage_events NOT INDEXED WHERE rowid > ? AND stream_kind = ? \
                     ORDER BY rowid LIMIT ?",
                )
                .map_err(sq_err)?;
            let rows = stmt
                .query_map(params![cursor_rowid, "task", TASK_EVENT_MAINTENANCE_SELECT_ROWS as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                    ))
                })
                .map_err(sq_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        let bounded_in: Vec<(i64, usize)> = candidates.iter().map(|c| (c.0, c.4)).collect();
        let (rowids, batch_bytes) =
            bounded_payload_batch(&bounded_in, TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES, "task event")?;
        if rowids.is_empty() {
            break;
        }
        let metadata = &candidates[..rowids.len()];
        cursor_rowid = *rowids.last().expect("non-empty");
        scanned_rows += metadata.len();
        scanned_payload_bytes += batch_bytes;
        scan_batches += 1;
        max_batch_payload_bytes = max_batch_payload_bytes.max(batch_bytes);

        let mut payloads: HashMap<i64, Vec<u8>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT rowid, event_json FROM storage_events NOT INDEXED \
                     WHERE rowid BETWEEN ? AND ? AND stream_kind = ? AND \
                     (event_type = '' OR event_type = ? OR length(CAST(event_json AS BLOB)) >= ?) \
                     ORDER BY rowid",
                )
                .map_err(sq_err)?;
            let mut rows = stmt
                .query(params![
                    rowids[0],
                    cursor_rowid,
                    "task",
                    TASK_EVENT_USAGE_PROJECTION_TYPE,
                    TASK_EVENT_COMPRESSION_MIN_BYTES as i64
                ])
                .map_err(sq_err)?;
            while let Some(row) = rows.next().map_err(sq_err)? {
                let rid: i64 = row.get(0).map_err(sq_err)?;
                let raw = sql_bytes(row.get_ref(1).map_err(sq_err)?)?;
                payloads.insert(rid, raw);
            }
        }

        let mut delete_rowids: Vec<i64> = Vec::new();
        let mut updates: Vec<(String, String, Vec<u8>, i64)> = Vec::new();

        for (rowid, current_type, current_kind, created_at_ms, payload_bytes) in metadata {
            let mut recovered_type = current_type.clone();
            let mut recovered_kind = current_kind.clone();
            let stored_payload = payloads.get(rowid);
            let mut decoded_payload: Option<Vec<u8>> = None;
            let mut decoded_event: Option<Value> = None;
            let mut decoded_event_loaded = false;

            if current_type.is_empty() {
                let raw = stored_payload.ok_or_else(|| {
                    StorageError::new("database_integrity", "blank task-event row was omitted from payload page")
                })?;
                let decoded = decode_task_event_payload(&SqlValue::Blob(raw.clone()))?;
                match crate::json::loads(&decoded) {
                    Ok(val) => {
                        if let Some(obj) = val.as_object() {
                            if let Some(t) = obj.get("type").filter(|v| crate::json::truthy(v)) {
                                recovered_type = crate::json::python_str(t).chars().take(128).collect();
                            }
                            if let Some(k) = obj.get("kind").filter(|v| crate::json::truthy(v)) {
                                recovered_kind = crate::json::python_str(k).chars().take(128).collect();
                            }
                        }
                        decoded_event = Some(val);
                    }
                    Err(_) => {
                        invalid_blank_rows += 1;
                    }
                }
                decoded_event_loaded = true;
                decoded_payload = Some(decoded);
                if recovered_type.is_empty() {
                    opaque_blank_rows += 1;
                }
            }

            let is_structural = recovered_type.is_empty() || STRUCTURAL_EVENT_TYPES.contains(&recovered_type.as_str());
            let cutoff = if is_structural { structural_cutoff } else { stream_cutoff };
            if *created_at_ms < cutoff {
                delete_rowids.push(*rowid);
                deleted_rows += 1;
                deleted_payload_bytes += *payload_bytes;
                if is_structural {
                    deleted_structural_rows += 1;
                } else {
                    deleted_streaming_rows += 1;
                }
                continue;
            }

            if decoded_payload.is_none()
                && (*payload_bytes >= TASK_EVENT_COMPRESSION_MIN_BYTES
                    || recovered_type == TASK_EVENT_USAGE_PROJECTION_TYPE)
            {
                let raw = stored_payload.ok_or_else(|| {
                    StorageError::new("database_integrity", "selected task-event row was omitted from payload page")
                })?;
                decoded_payload = Some(decode_task_event_payload(&SqlValue::Blob(raw.clone()))?);
            }
            if decoded_payload.is_none() {
                if recovered_type != *current_type || recovered_kind != *current_kind {
                    let raw = stored_payload.ok_or_else(|| {
                        StorageError::new("database_integrity", "reclassified task event has no payload bytes")
                    })?;
                    decoded_payload = Some(decode_task_event_payload(&SqlValue::Blob(raw.clone()))?);
                } else {
                    continue;
                }
            }
            let mut decoded = decoded_payload.expect("decoded payload");

            if recovered_type == TASK_EVENT_USAGE_PROJECTION_TYPE {
                usage_projection_candidates += 1;
                if !decoded_event_loaded {
                    match crate::json::loads(&decoded) {
                        Ok(val) => decoded_event = Some(val),
                        Err(_) => invalid_usage_rows += 1,
                    }
                }
                if let Some(ref ev) = decoded_event {
                    if !ev.is_object() {
                        non_object_usage_rows += 1;
                    } else if let Some(projected) = project_usage_container(ev) {
                        let projected_bytes = crate::json::dumps(&projected);
                        if projected_bytes != decoded {
                            let in_len = decoded.len();
                            let out_len = projected_bytes.len();
                            decoded = projected_bytes;
                            usage_projected_rows += 1;
                            usage_projection_input_bytes += in_len;
                            usage_projection_output_bytes += out_len;
                            usage_projection_removed_bytes += in_len.saturating_sub(out_len);
                        }
                    }
                }
            }

            let encoded = encode_task_event_payload(decoded)?;
            let raw = stored_payload.ok_or_else(|| {
                StorageError::new("database_integrity", "task-event codec update has no stored payload")
            })?;
            let was_compressed = raw.starts_with(COMPRESSED_TASK_EVENT_MAGIC);
            let is_compressed = encoded.starts_with(COMPRESSED_TASK_EVENT_MAGIC);
            if was_compressed {
                already_compressed_rows += 1;
            }
            if is_compressed && !was_compressed {
                compressed_rows += 1;
                compression_saved_bytes += raw.len().saturating_sub(encoded.len());
            }
            if recovered_type != *current_type || recovered_kind != *current_kind || encoded != *raw {
                if current_type.is_empty() && !recovered_type.is_empty() {
                    reclassified_blank_rows += 1;
                }
                updates.push((recovered_type, recovered_kind, encoded, *rowid));
                updated_rows += 1;
            }
        }

        if delete_rowids.is_empty() && updates.is_empty() {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute("DELETE FROM _deep_clean_task_event_deletes", []).map_err(sq_err)?;
            if !delete_rowids.is_empty() {
                let mut ins =
                    c.prepare("INSERT INTO _deep_clean_task_event_deletes(rowid) VALUES (?)").map_err(sq_err)?;
                for rid in &delete_rowids {
                    ins.execute([rid]).map_err(sq_err)?;
                }
                drop(ins);
                let deleted = c
                    .execute(
                        "DELETE FROM storage_events WHERE rowid IN (SELECT rowid FROM _deep_clean_task_event_deletes)",
                        [],
                    )
                    .map_err(sq_err)?;
                if deleted != delete_rowids.len() {
                    return Err(StorageError::new("database_integrity", "task-event delete count mismatched"));
                }
            }
            if !updates.is_empty() {
                let mut upd = c
                    .prepare("UPDATE storage_events SET event_type=?, event_kind=?, event_json=? WHERE rowid=?")
                    .map_err(sq_err)?;
                for (et, ek, ej, rid) in &updates {
                    let changed = upd.execute(params![et, ek, ej.as_slice(), rid]).map_err(sq_err)?;
                    if changed != 1 {
                        return Err(StorageError::new("database_integrity", "task-event update count mismatched"));
                    }
                }
            }
            Ok(())
        })?;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_events WHERE stream_kind='task'", [], |r| r.get(0))
        .map_err(sq_err)?;
    let retained_blank_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_events WHERE stream_kind='task' AND event_type=''", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "available": true,
        "mode": "bounded_ttl_type_recovery_usage_projection_codec_backfill",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "scan_batches": scan_batches,
        "write_batches": write_batches,
        "deleted_rows": deleted_rows,
        "deleted_streaming_rows": deleted_streaming_rows,
        "deleted_structural_rows": deleted_structural_rows,
        "deleted_payload_bytes": deleted_payload_bytes,
        "reclassified_blank_rows": reclassified_blank_rows,
        "opaque_blank_rows": opaque_blank_rows,
        "invalid_blank_rows": invalid_blank_rows,
        "updated_rows": updated_rows,
        "compressed_rows": compressed_rows,
        "compression_saved_bytes": compression_saved_bytes,
        "already_compressed_rows": already_compressed_rows,
        "usage_projection_candidates": usage_projection_candidates,
        "usage_projected_rows": usage_projected_rows,
        "usage_projection_input_bytes": usage_projection_input_bytes,
        "usage_projection_output_bytes": usage_projection_output_bytes,
        "usage_projection_removed_bytes": usage_projection_removed_bytes,
        "invalid_usage_rows": invalid_usage_rows,
        "non_object_usage_rows": non_object_usage_rows,
        "max_batch_payload_bytes": max_batch_payload_bytes,
        "batch_payload_budget_bytes": TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES,
        "selection_row_limit": TASK_EVENT_MAINTENANCE_SELECT_ROWS,
        "retained_rows": retained_rows,
        "retained_blank_rows": retained_blank_rows,
    }))
}

fn compact_turn_projection_document(raw: &[u8]) -> Result<(Vec<u8>, bool), ()> {
    let stored = crate::json::loads(raw).map_err(|_| ())?;
    let already_encoded = stored.as_object().is_some_and(|m| m.contains_key(STORAGE_PROJECTION_CODEC_KEY));
    let public = codec::decode_projection(stored).map_err(|_| ())?;
    if !public.is_object() {
        return Err(());
    }
    let public_doc = crate::json::dumps_sorted(&public);
    let encoded_val = match codec::encode_projection(&public) {
        Ok(Some(enc)) => enc,
        Ok(None) => public,
        Err(_) => return Err(()),
    };
    let encoded_doc = crate::json::dumps_sorted(&encoded_val);
    let hydrated = codec::decode_projection(crate::json::loads(&encoded_doc).map_err(|_| ())?).map_err(|_| ())?;
    if crate::json::dumps_sorted(&hydrated) != public_doc {
        return Err(());
    }
    Ok((encoded_doc, already_encoded))
}

fn maintain_turn_projection_rows(conn: &Connection) -> Result<Value, StorageError> {
    let cols = table_columns(conn, "storage_conversation_turns")?;
    for req in ["turn_id", "conversation_id", "user_id", "projection_revision", "projection_json"] {
        if !cols.contains(req) {
            return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
        }
    }
    let mut guards = Vec::new();
    let mut guard_cols = Vec::new();
    for col in ["projection_checkpoint_revision", "projection_materialized_revision"] {
        if cols.contains(col) {
            guards.push(format!("{col} IS NULL"));
            guard_cols.push(col);
        }
    }
    for col in ["projection_patch_count", "projection_patch_bytes"] {
        if cols.contains(col) {
            guards.push(format!("{col}=0"));
            guard_cols.push(col);
        }
    }
    let guard_sql: String = guards.iter().map(|g| format!(" AND {g}")).collect();

    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_turn_id = String::new();
    let select_sql = format!(
        "SELECT turn_id,conversation_id,user_id,projection_revision,length(CAST(projection_json AS BLOB)) \
         FROM storage_conversation_turns WHERE turn_id>? AND length(CAST(projection_json AS BLOB))>=?{guard_sql} \
         ORDER BY turn_id LIMIT ?"
    );
    let fetch_sql = format!(
        "SELECT CAST(projection_json AS BLOB) FROM storage_conversation_turns \
         WHERE turn_id=? AND conversation_id=? AND user_id=? AND projection_revision=?{guard_sql}"
    );
    let update_sql = format!(
        "UPDATE storage_conversation_turns SET projection_json=? \
         WHERE turn_id=? AND conversation_id=? AND user_id=? AND projection_revision=? \
         AND length(CAST(projection_json AS BLOB))=?{guard_sql}"
    );

    loop {
        let rows: Vec<(String, String, i64, i64, usize)> = {
            let mut stmt = conn.prepare(&select_sql).map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_turn_id.as_str(),
                        TURN_PROJECTION_CODEC_MIN_BYTES as i64,
                        TURN_PROJECTION_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.4 > TURN_PROJECTION_DOCUMENT_BYTES {
                last_turn_id = cand.0;
                oversize_rows += 1;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.4 > TURN_PROJECTION_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.4;
            last_turn_id = cand.0.clone();
            selected.push(cand);
            if page_bytes >= TURN_PROJECTION_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut updates: Vec<(Vec<u8>, String, String, i64, i64, usize)> = Vec::new();
        for (turn_id, conv_id, user_id, rev, proj_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(&fetch_sql, params![&turn_id, &conv_id, user_id, rev], |r| Ok(sql_bytes(r.get_ref(0)?)))
                .map_err(sq_err)??;
            if raw.len() != proj_bytes {
                return Err(StorageError::new(
                    "database_conflict",
                    "Turn projection length changed during maintenance",
                ));
            }
            let Ok((stored, already)) = compact_turn_projection_document(&raw) else {
                invalid_rows += 1;
                continue;
            };
            if already {
                already_encoded_rows += 1;
            }
            if stored.len() >= raw.len() {
                unchanged_rows += 1;
                continue;
            }
            updates.push((stored, turn_id, conv_id, user_id, rev, raw.len()));
        }
        if updates.is_empty() {
            continue;
        }
        let count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for (stored, turn_id, conv_id, user_id, rev, in_bytes) in &updates {
                let changed = c
                    .execute(&update_sql, params![stored.as_slice(), turn_id, conv_id, user_id, rev, *in_bytes as i64])
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new(
                        "database_conflict",
                        "Turn projection codec update count mismatched",
                    ));
                }
                n += 1;
            }
            Ok(n)
        })?;
        let in_b: usize = updates.iter().map(|u| u.5).sum();
        let st_b: usize = updates.iter().map(|u| u.0.len()).sum();
        updated_rows += count;
        updated_input_bytes += in_b;
        updated_stored_bytes += st_b;
        saved_bytes += in_b.saturating_sub(st_b);
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_existing_turn_projection_codec",
        "minimum_projection_bytes": TURN_PROJECTION_CODEC_MIN_BYTES,
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "already_encoded_rows": already_encoded_rows,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "updated_input_bytes": updated_input_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "saved_bytes": saved_bytes,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": TURN_PROJECTION_SELECT_ROWS,
        "page_payload_budget_bytes": TURN_PROJECTION_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": TURN_PROJECTION_DOCUMENT_BYTES,
        "chain_guard_columns": guard_cols,
    }))
}

type CompactedArchivedMessageDoc = (Vec<u8>, bool, usize, usize, usize, usize);

fn compact_archived_message_document(raw: &[u8]) -> Result<CompactedArchivedMessageDoc, ()> {
    let stored = crate::json::loads(raw).map_err(|_| ())?;
    let already_encoded = stored.as_array().is_some_and(|arr| {
        arr.iter().any(|m| {
            m.as_object().is_some_and(|o| {
                o.contains_key(STORAGE_PROJECTION_CODEC_KEY) || o.contains_key(ARCHIVED_MESSAGE_CODEC_KEY)
            })
        })
    });
    let public = decode_archived_sequence(&stored)?;
    let public_val = Value::Array(public);
    let public_bytes = crate::json::dumps_sorted(&public_val);
    let enc = encode_archived_sequence_with_metrics(&public_val)?;
    let hydrated = decode_archived_sequence(&crate::json::loads(&enc.stored_document).map_err(|_| ())?)?;
    if crate::json::dumps_sorted(&Value::Array(hydrated)) != public_bytes {
        return Err(());
    }
    Ok((
        enc.stored_document,
        already_encoded,
        enc.projection_encoded_messages,
        enc.compressed_messages,
        public_bytes.len(),
        enc.projected_document_bytes,
    ))
}

fn maintain_archived_conversation_rows(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_conversations",
        &["id", "user_id", "messages_json", "msg_count", "search_text"],
    )? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut scanned_search_text_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut projection_encoded_messages = 0usize;
    let mut compressed_messages = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_public_bytes = 0usize;
    let mut updated_projected_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut compression_saved_bytes = 0usize;
    let mut compacted_message_rows = 0usize;
    let mut cleared_search_text_rows = 0usize;
    let mut cleared_search_text_bytes = 0usize;
    let mut message_saved_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_id: Option<String> = None;
    let mut last_user_id: i64 = -1;

    loop {
        let rows: Vec<(String, i64, usize, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id,user_id,length(CAST(messages_json AS BLOB)),length(CAST(search_text AS BLOB)) \
                     FROM storage_conversations WHERE (msg_count>0 OR search_text<>'') \
                     AND (? IS NULL OR id>? OR (id=? AND user_id>?)) ORDER BY id,user_id LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_user_id,
                        ARCHIVED_CONVERSATION_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.2 > ARCHIVED_CONVERSATION_DOCUMENT_BYTES {
                last_id = Some(cand.0);
                last_user_id = cand.1;
                oversize_rows += 1;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_id = Some(cand.0.clone());
            last_user_id = cand.1;
            selected.push(cand);
            if page_bytes >= ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        scanned_search_text_bytes += selected.iter().map(|c| c.3).sum::<usize>();
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        struct ArchUpd {
            stored: Vec<u8>,
            conv_id: String,
            user_id: i64,
            in_bytes: usize,
            search_bytes: usize,
            proj_msgs: usize,
            comp_msgs: usize,
            pub_bytes: usize,
            proj_bytes: usize,
            msg_compacted: bool,
        }
        let mut updates: Vec<ArchUpd> = Vec::new();
        for (conv_id, user_id, msg_bytes, search_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_conversations WHERE id=? AND user_id=?",
                    params![&conv_id, user_id],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != msg_bytes {
                return Err(StorageError::new(
                    "database_conflict",
                    "conversation archive length changed during maintenance",
                ));
            }
            let Ok((stored, already, p_msgs, c_msgs, pub_b, proj_b)) = compact_archived_message_document(&raw) else {
                invalid_rows += 1;
                continue;
            };
            if already {
                already_encoded_rows += 1;
            }
            let compacted = stored.len() < raw.len();
            if !compacted && search_bytes == 0 {
                unchanged_rows += 1;
                continue;
            }
            updates.push(ArchUpd {
                stored: if compacted { stored } else { raw.clone() },
                conv_id,
                user_id,
                in_bytes: raw.len(),
                search_bytes,
                proj_msgs: if compacted { p_msgs } else { 0 },
                comp_msgs: if compacted { c_msgs } else { 0 },
                pub_bytes: if compacted { pub_b } else { raw.len() },
                proj_bytes: if compacted { proj_b } else { raw.len() },
                msg_compacted: compacted,
            });
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for u in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_conversations SET messages_json=?,search_text='' \
                         WHERE id=? AND user_id=? AND length(CAST(messages_json AS BLOB))=? \
                         AND length(CAST(search_text AS BLOB))=?",
                        params![u.stored.as_slice(), &u.conv_id, u.user_id, u.in_bytes as i64, u.search_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "conversation archive update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        updated_rows += changed_count;
        let in_b: usize = updates.iter().map(|u| u.in_bytes).sum();
        let st_b: usize = updates.iter().map(|u| u.stored.len()).sum();
        let pub_b: usize = updates.iter().map(|u| u.pub_bytes).sum();
        let proj_b: usize = updates.iter().map(|u| u.proj_bytes).sum();
        let srch_b: usize = updates.iter().map(|u| u.search_bytes).sum();
        projection_encoded_messages += updates.iter().map(|u| u.proj_msgs).sum::<usize>();
        compressed_messages += updates.iter().map(|u| u.comp_msgs).sum::<usize>();
        updated_input_bytes += in_b;
        updated_public_bytes += pub_b;
        updated_projected_bytes += proj_b;
        updated_stored_bytes += st_b;
        compression_saved_bytes += proj_b.saturating_sub(st_b);
        compacted_message_rows += updates.iter().filter(|u| u.msg_compacted).count();
        cleared_search_text_rows += updates.iter().filter(|u| u.search_bytes > 0).count();
        cleared_search_text_bytes += srch_b;
        let msg_saved = in_b.saturating_sub(st_b);
        message_saved_bytes += msg_saved;
        saved_bytes += msg_saved + srch_b;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_archive_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_conversations WHERE msg_count>0", [], |r| r.get(0))
        .map_err(sq_err)?;
    let retained_search_text_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_conversations WHERE search_text<>''", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "mode": "lossless_archive_codec_and_search_retirement",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "scanned_search_text_bytes": scanned_search_text_bytes,
        "already_encoded_rows": already_encoded_rows,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "projection_encoded_messages": projection_encoded_messages,
        "compressed_messages": compressed_messages,
        "updated_input_bytes": updated_input_bytes,
        "updated_public_bytes": updated_public_bytes,
        "updated_projected_bytes": updated_projected_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "compression_saved_bytes": compression_saved_bytes,
        "compacted_message_rows": compacted_message_rows,
        "cleared_search_text_rows": cleared_search_text_rows,
        "cleared_search_text_bytes": cleared_search_text_bytes,
        "message_saved_bytes": message_saved_bytes,
        "saved_bytes": saved_bytes,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVED_CONVERSATION_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVED_CONVERSATION_DOCUMENT_BYTES,
        "retained_archive_rows": retained_archive_rows,
        "retained_search_text_rows": retained_search_text_rows,
    }))
}

fn maintain_task_result_storage(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(conn, "storage_records", &["namespace", "record_key", "value_json", "version"])? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut already_encoded_fields = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut selection_pages = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;
    let mut compressed_field_rows: BTreeMap<&'static str, usize> =
        TASK_RESULT_COMPRESSIBLE_FIELDS.iter().map(|f| (*f, 0usize)).collect();

    let mut last_key = String::new();
    loop {
        let rows: Vec<(String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT record_key,version,length(CAST(value_json AS BLOB)) \
                     FROM storage_records WHERE namespace='task_results' AND record_key>? \
                     AND length(CAST(value_json AS BLOB))>=? ORDER BY record_key LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_key.as_str(),
                        TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES as i64,
                        TASK_RESULT_MAINTENANCE_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        selection_pages += 1;
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.2 > TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_key = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_key = cand.0.clone();
            selected.push(cand);
            if page_bytes >= TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        struct TaskResultUpdate {
            key: String,
            version: i64,
            src_bytes: usize,
            stored: Vec<u8>,
            comp_fields: Vec<&'static str>,
        }
        let mut updates: Vec<TaskResultUpdate> = Vec::new();
        for (key, version, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(value_json AS BLOB) FROM storage_records WHERE namespace='task_results' AND record_key=? AND version=?",
                    params![&key, version],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "task-result length changed during maintenance"));
            }
            let compact = (|| -> Result<(Vec<u8>, Vec<&'static str>, usize), ()> {
                let stored_val = crate::json::loads(&raw).map_err(|_| ())?;
                let prev_fields = stored_val.as_object().map_or(0, |m| {
                    TASK_RESULT_COMPRESSIBLE_FIELDS
                        .iter()
                        .filter(|f| {
                            m.get(**f)
                                .and_then(Value::as_object)
                                .is_some_and(|o| o.contains_key(TASK_RESULT_FIELD_CODEC_KEY))
                        })
                        .count()
                });
                let public_val = decode_task_result_fields(stored_val, None).map_err(|_| ())?;
                let public_doc = crate::json::dumps_sorted(&public_val);
                let (stored_doc, stored_enc_val, comp_fields) =
                    encode_task_result_document_with_metrics(&public_val).map_err(|_| ())?;
                let hydrated = decode_task_result_fields(stored_enc_val, None).map_err(|_| ())?;
                if crate::json::dumps_sorted(&hydrated) != public_doc {
                    return Err(());
                }
                Ok((stored_doc, comp_fields, prev_fields))
            })();
            let Ok((stored_doc, comp_fields, prev_fields)) = compact else {
                invalid_rows += 1;
                continue;
            };
            if prev_fields > 0 {
                already_encoded_rows += 1;
                already_encoded_fields += prev_fields;
            }
            if stored_doc.len() >= raw.len() {
                unchanged_rows += 1;
                continue;
            }
            updates.push(TaskResultUpdate { key, version, src_bytes: raw.len(), stored: stored_doc, comp_fields });
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for upd in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_records SET value_json=? WHERE namespace='task_results' \
                         AND record_key=? AND version=? AND length(CAST(value_json AS BLOB))=?",
                        params![upd.stored.as_slice(), &upd.key, upd.version, upd.src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "task-result update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        for upd in &updates {
            updated_input_bytes += upd.src_bytes;
            updated_stored_bytes += upd.stored.len();
            saved_bytes += upd.src_bytes.saturating_sub(upd.stored.len());
            for f in &upd.comp_fields {
                if let Some(slot) = compressed_field_rows.get_mut(f) {
                    *slot += 1;
                }
            }
        }
        updated_rows += changed_count;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_task_result_field_codec",
        "minimum_document_bytes": TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES,
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "already_encoded_rows": already_encoded_rows,
        "already_encoded_fields": already_encoded_fields,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "updated_input_bytes": updated_input_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "saved_bytes": saved_bytes,
        "selection_pages": selection_pages,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": TASK_RESULT_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES,
        "compressed_field_rows": compressed_field_rows,
    }))
}

fn maintain_compaction_archive_storage(conn: &Connection) -> Result<Value, StorageError> {
    let current = maintain_current_compaction_archives(conn)?;
    let legacy = migrate_legacy_compaction_archives(conn)?;
    Ok(json!({
        "mode": "bounded_codec_and_legacy_migration",
        "current_archive_codec": current,
        "legacy_archive_migration": legacy,
    }))
}

fn maintain_current_compaction_archives(conn: &Connection) -> Result<Value, StorageError> {
    if !table_has_columns(
        conn,
        "storage_compaction_archives",
        &["archive_id", "conversation_id", "user_id", "messages_json", "payload_size"],
    )? {
        return Ok(json!({"mode": "unsupported_schema", "updated_rows": 0}));
    }
    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut already_encoded_rows = 0usize;
    let mut unchanged_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut updated_rows = 0usize;
    let mut updated_input_bytes = 0usize;
    let mut updated_stored_bytes = 0usize;
    let mut saved_bytes = 0usize;
    let mut selection_pages = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_id = String::new();
    loop {
        let rows: Vec<(String, String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT archive_id,conversation_id,user_id,length(CAST(messages_json AS BLOB)) \
                     FROM storage_compaction_archives WHERE archive_id>? \
                     AND length(CAST(messages_json AS BLOB))>=? ORDER BY archive_id LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_str(),
                        ARCHIVE_CODEC_MIN_DOCUMENT_BYTES as i64,
                        ARCHIVE_MAINTENANCE_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        selection_pages += 1;
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.3 > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_id = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.3 > ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.3;
            last_id = cand.0.clone();
            selected.push(cand);
            if page_bytes >= ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut updates: Vec<(String, String, i64, usize, Vec<u8>)> = Vec::new();
        for (archive_id, conv_id, user_id, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_compaction_archives \
                     WHERE archive_id=? AND conversation_id=? AND user_id=?",
                    params![&archive_id, &conv_id, user_id],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "compaction archive length changed"));
            }
            let Ok((stored, already, _, _, _, _)) = compact_archived_message_document(&raw) else {
                invalid_rows += 1;
                continue;
            };
            if already {
                already_encoded_rows += 1;
            }
            if stored.len() >= raw.len() {
                unchanged_rows += 1;
                continue;
            }
            updates.push((archive_id, conv_id, user_id, raw.len(), stored));
        }
        if updates.is_empty() {
            continue;
        }
        let changed_count = run_write_tx(conn, |c| {
            let mut n = 0usize;
            for (aid, cid, uid, src_bytes, stored) in &updates {
                let changed = c
                    .execute(
                        "UPDATE storage_compaction_archives SET messages_json=?,payload_size=? \
                         WHERE archive_id=? AND conversation_id=? AND user_id=? \
                         AND length(CAST(messages_json AS BLOB))=?",
                        params![stored.as_slice(), stored.len() as i64, aid, cid, uid, *src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if changed != 1 {
                    return Err(StorageError::new("database_conflict", "compaction archive update count mismatched"));
                }
                n += 1;
            }
            Ok(n)
        })?;
        let in_b: usize = updates.iter().map(|u| u.3).sum();
        let st_b: usize = updates.iter().map(|u| u.4.len()).sum();
        updated_rows += changed_count;
        updated_input_bytes += in_b;
        updated_stored_bytes += st_b;
        saved_bytes += in_b.saturating_sub(st_b);
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    Ok(json!({
        "mode": "lossless_per_message_archive_codec",
        "minimum_document_bytes": ARCHIVE_CODEC_MIN_DOCUMENT_BYTES,
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "already_encoded_rows": already_encoded_rows,
        "unchanged_rows": unchanged_rows,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "updated_rows": updated_rows,
        "updated_input_bytes": updated_input_bytes,
        "updated_stored_bytes": updated_stored_bytes,
        "saved_bytes": saved_bytes,
        "selection_pages": selection_pages,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVE_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVE_MAINTENANCE_DOCUMENT_BYTES,
    }))
}

struct LegacyArchive {
    record_key: String,
    archive_id: String,
    conversation_id: String,
    stored_messages: Vec<u8>,
    public_digest: [u8; 32],
    summary: String,
    trigger: String,
    task_id: String,
    round_num: i64,
    model: String,
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: i64,
    msgs_after: i64,
    reason: String,
    created_at_ms: i64,
}

fn decode_legacy_compaction_archive(record_key: &str, raw: &[u8]) -> Result<LegacyArchive, ()> {
    let val = crate::json::loads(raw).map_err(|_| ())?;
    let Some(obj) = val.as_object() else { return Err(()) };
    let expected: [&str; 14] = [
        "archive_id",
        "conv_id",
        "created_at_ms",
        "messages",
        "model",
        "msgs_after",
        "msgs_before",
        "reason",
        "round_num",
        "summary",
        "task_id",
        "tokens_after",
        "tokens_before",
        "trigger",
    ];
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err(());
    }
    let btext = |k: &str, max: usize, req: bool| -> Result<String, ()> {
        let Some(Value::String(s)) = obj.get(k) else { return Err(()) };
        if s.chars().count() > max || (req && s.is_empty()) {
            return Err(());
        }
        Ok(s.clone())
    };
    let nonneg = |k: &str| -> Result<i64, ()> {
        match obj.get(k).and_then(crate::json::as_strict_int) {
            Some(v) if v >= 0 => Ok(v),
            _ => Err(()),
        }
    };
    let archive_id = btext("archive_id", 128, true)?;
    let conv_id = btext("conv_id", 512, true)?;
    if record_key != format!("{conv_id}:{archive_id}") {
        return Err(());
    }
    let messages = obj.get("messages").filter(|v| v.is_array()).ok_or(())?;
    let public = decode_archived_sequence(messages)?;
    let public_val = Value::Array(public);
    let public_doc = crate::json::dumps_sorted(&public_val);
    let enc = encode_archived_sequence_with_metrics(&public_val)?;
    let hydrated = decode_archived_sequence(&crate::json::loads(&enc.stored_document).map_err(|_| ())?)?;
    if crate::json::dumps_sorted(&Value::Array(hydrated)) != public_doc {
        return Err(());
    }
    let public_digest: [u8; 32] = Sha256::digest(&public_doc).into();
    let trigger_raw = btext("trigger", 32, false)?;
    Ok(LegacyArchive {
        record_key: record_key.to_owned(),
        archive_id,
        conversation_id: conv_id,
        stored_messages: enc.stored_document,
        public_digest,
        summary: btext("summary", 200_000, false)?,
        trigger: if trigger_raw.is_empty() { "force".into() } else { trigger_raw },
        task_id: btext("task_id", 512, false)?,
        round_num: nonneg("round_num")?,
        model: btext("model", 256, false)?,
        tokens_before: nonneg("tokens_before")?,
        tokens_after: nonneg("tokens_after")?,
        msgs_before: nonneg("msgs_before")?,
        msgs_after: nonneg("msgs_after")?,
        reason: btext("reason", 500, false)?,
        created_at_ms: nonneg("created_at_ms")?,
    })
}

fn current_archive_target_status(
    conn: &Connection,
    archive: &LegacyArchive,
    user_id: i64,
) -> Result<&'static str, StorageError> {
    let length_opt: Option<i64> = conn
        .query_row(
            "SELECT length(CAST(messages_json AS BLOB)) FROM storage_compaction_archives WHERE archive_id=?",
            [archive.archive_id.as_str()],
            |r| r.get(0),
        )
        .ok();
    let Some(len) = length_opt else { return Ok("missing") };
    if len.max(0) as usize > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
        return Ok("oversize");
    }
    let row = conn
        .query_row(
            "SELECT archive_id,conversation_id,user_id,CAST(messages_json AS BLOB),summary,CAST(receipt_json AS BLOB),\
             trigger,task_id,round_num,model,tokens_before,tokens_after,msgs_before,msgs_after,reason,created_at_ms \
             FROM storage_compaction_archives WHERE archive_id=?",
            [archive.archive_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    sql_bytes(r.get_ref(3)?),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    sql_bytes(r.get_ref(5)?),
                    r.get::<_, Option<String>>(6)?.unwrap_or_else(|| "force".into()),
                    r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                    r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(13)?.unwrap_or(0),
                    r.get::<_, Option<String>>(14)?.unwrap_or_default(),
                    r.get::<_, i64>(15)?,
                ))
            },
        )
        .map_err(sq_err)?;
    let matches = (|| -> Result<bool, ()> {
        let msgs_raw = row.3.map_err(|_| ())?;
        let receipt_raw = row.5.map_err(|_| ())?;
        let stored_msgs = crate::json::loads(&msgs_raw).map_err(|_| ())?;
        let public_msgs = decode_archived_sequence(&stored_msgs)?;
        let digest: [u8; 32] = Sha256::digest(crate::json::dumps_sorted(&Value::Array(public_msgs))).into();
        let receipt = crate::json::loads(&receipt_raw).map_err(|_| ())?;
        Ok(row.0 == archive.archive_id
            && row.1 == archive.conversation_id
            && row.2 == user_id
            && digest == archive.public_digest
            && row.4 == archive.summary
            && receipt == json!({})
            && (if row.6.is_empty() { "force" } else { row.6.as_str() }) == archive.trigger
            && row.7 == archive.task_id
            && row.8 == archive.round_num
            && row.9 == archive.model
            && row.10 == archive.tokens_before
            && row.11 == archive.tokens_after
            && row.12 == archive.msgs_before
            && row.13 == archive.msgs_after
            && row.14 == archive.reason
            && row.15 == archive.created_at_ms)
    })()
    .unwrap_or(false);
    Ok(if matches { "matched" } else { "conflict" })
}

fn migrate_legacy_compaction_archives(conn: &Connection) -> Result<Value, StorageError> {
    let current_req = [
        "archive_id",
        "conversation_id",
        "user_id",
        "messages_json",
        "summary",
        "receipt_json",
        "trigger",
        "task_id",
        "round_num",
        "model",
        "tokens_before",
        "tokens_after",
        "msgs_before",
        "msgs_after",
        "reason",
        "payload_size",
        "created_at_ms",
    ];
    if !table_has_columns(conn, "storage_records", &["namespace", "record_key", "value_json", "version"])?
        || !table_has_columns(conn, "storage_compaction_archives", &current_req)?
        || !table_has_columns(conn, "storage_conversations", &["id", "user_id"])?
    {
        return Ok(json!({"mode": "unsupported_schema", "migrated_rows": 0}));
    }
    let trash_available = table_has_columns(conn, "storage_conversation_trash", &["conversation_id", "user_id"])?;

    let mut scanned_rows = 0usize;
    let mut scanned_payload_bytes = 0usize;
    let mut invalid_rows = 0usize;
    let mut oversize_rows = 0usize;
    let mut missing_owner_rows = 0usize;
    let mut ambiguous_owner_rows = 0usize;
    let mut conflicting_target_rows = 0usize;
    let mut oversize_target_rows = 0usize;
    let mut prepared_rows = 0usize;
    let mut migrated_rows = 0usize;
    let mut inserted_target_rows = 0usize;
    let mut matched_target_rows = 0usize;
    let mut retired_source_bytes = 0usize;
    let mut target_message_bytes = 0usize;
    let mut selection_pages = 0usize;
    let mut write_batches = 0usize;
    let mut max_page_payload_bytes = 0usize;

    let mut last_key = String::new();
    loop {
        let rows: Vec<(String, i64, usize)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT record_key,version,length(CAST(value_json AS BLOB)) \
                     FROM storage_records WHERE namespace='transcript_archive' AND record_key>? \
                     ORDER BY record_key LIMIT ?",
                )
                .map_err(sq_err)?;
            let it = stmt
                .query_map(params![last_key.as_str(), ARCHIVE_MAINTENANCE_SELECT_ROWS as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                    ))
                })
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        selection_pages += 1;
        let mut selected = Vec::new();
        let mut page_bytes = 0usize;
        for cand in rows {
            if cand.2 > ARCHIVE_MAINTENANCE_DOCUMENT_BYTES {
                oversize_rows += 1;
                last_key = cand.0;
                continue;
            }
            if !selected.is_empty() && page_bytes + cand.2 > ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
            page_bytes += cand.2;
            last_key = cand.0.clone();
            selected.push(cand);
            if page_bytes >= ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        scanned_rows += selected.len();
        scanned_payload_bytes += page_bytes;
        max_page_payload_bytes = max_page_payload_bytes.max(page_bytes);

        let mut migrations: Vec<(LegacyArchive, i64, i64, usize)> = Vec::new();
        for (key, version, src_bytes) in selected {
            let raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(value_json AS BLOB) FROM storage_records \
                     WHERE namespace='transcript_archive' AND record_key=? AND version=?",
                    params![&key, version],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            if raw.len() != src_bytes {
                return Err(StorageError::new("database_conflict", "legacy compaction archive length changed"));
            }
            let Ok(archive) = decode_legacy_compaction_archive(&key, &raw) else {
                invalid_rows += 1;
                continue;
            };
            let mut owners: BTreeSet<i64> = BTreeSet::new();
            {
                let mut stmt = conn.prepare("SELECT user_id FROM storage_conversations WHERE id=?").map_err(sq_err)?;
                for uid in stmt.query_map([archive.conversation_id.as_str()], |r| r.get::<_, i64>(0)).map_err(sq_err)? {
                    owners.insert(uid.map_err(sq_err)?);
                }
            }
            if trash_available {
                let mut stmt = conn
                    .prepare("SELECT user_id FROM storage_conversation_trash WHERE conversation_id=?")
                    .map_err(sq_err)?;
                for uid in stmt.query_map([archive.conversation_id.as_str()], |r| r.get::<_, i64>(0)).map_err(sq_err)? {
                    owners.insert(uid.map_err(sq_err)?);
                }
            }
            if owners.is_empty() {
                missing_owner_rows += 1;
                continue;
            }
            if owners.len() != 1 {
                ambiguous_owner_rows += 1;
                continue;
            }
            let uid = *owners.iter().next().expect("one owner");
            match current_archive_target_status(conn, &archive, uid)? {
                "oversize" => {
                    oversize_target_rows += 1;
                    continue;
                }
                "conflict" => {
                    conflicting_target_rows += 1;
                    continue;
                }
                _ => {}
            }
            migrations.push((archive, uid, version, src_bytes));
        }
        prepared_rows += migrations.len();
        if migrations.is_empty() {
            continue;
        }
        let batch_stats = run_write_tx(conn, |c| {
            let (mut mig, mut ins, mut mat, mut conf, mut over, mut ret_b, mut tgt_b) =
                (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
            for (archive, uid, version, src_bytes) in &migrations {
                match current_archive_target_status(c, archive, *uid)? {
                    "oversize" => {
                        over += 1;
                        continue;
                    }
                    "conflict" => {
                        conf += 1;
                        continue;
                    }
                    "matched" => {
                        mat += 1;
                    }
                    _ => {
                        let changed = c
                            .execute(
                                "INSERT INTO storage_compaction_archives(\
                                 archive_id,conversation_id,user_id,messages_json,\
                                 summary,receipt_json,trigger,task_id,round_num,model,\
                                 tokens_before,tokens_after,msgs_before,msgs_after,\
                                 reason,payload_size,created_at_ms) \
                                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(archive_id) DO NOTHING",
                                params![
                                    &archive.archive_id,
                                    &archive.conversation_id,
                                    uid,
                                    archive.stored_messages.as_slice(),
                                    &archive.summary,
                                    b"{}".as_slice(),
                                    &archive.trigger,
                                    &archive.task_id,
                                    archive.round_num,
                                    &archive.model,
                                    archive.tokens_before,
                                    archive.tokens_after,
                                    archive.msgs_before,
                                    archive.msgs_after,
                                    &archive.reason,
                                    archive.stored_messages.len() as i64,
                                    archive.created_at_ms,
                                ],
                            )
                            .map_err(sq_err)?;
                        if changed != 1 {
                            return Err(StorageError::new(
                                "database_conflict",
                                "legacy archive target insert mismatched",
                            ));
                        }
                        ins += 1;
                        tgt_b += archive.stored_messages.len();
                    }
                }
                let del = c
                    .execute(
                        "DELETE FROM storage_records WHERE namespace='transcript_archive' \
                         AND record_key=? AND version=? AND length(CAST(value_json AS BLOB))=?",
                        params![&archive.record_key, version, *src_bytes as i64],
                    )
                    .map_err(sq_err)?;
                if del != 1 {
                    return Err(StorageError::new("database_conflict", "legacy archive delete mismatched"));
                }
                mig += 1;
                ret_b += *src_bytes;
            }
            Ok((mig, ins, mat, conf, over, ret_b, tgt_b))
        })?;
        migrated_rows += batch_stats.0;
        inserted_target_rows += batch_stats.1;
        matched_target_rows += batch_stats.2;
        conflicting_target_rows += batch_stats.3;
        oversize_target_rows += batch_stats.4;
        retired_source_bytes += batch_stats.5;
        target_message_bytes += batch_stats.6;
        write_batches += 1;
        checkpoint_wal(conn)?;
    }

    let retained_source_rows: i64 = conn
        .query_row("SELECT count(*) FROM storage_records WHERE namespace='transcript_archive'", [], |r| r.get(0))
        .map_err(sq_err)?;

    Ok(json!({
        "mode": "owner_resolved_semantic_migration",
        "scanned_rows": scanned_rows,
        "scanned_payload_bytes": scanned_payload_bytes,
        "invalid_rows": invalid_rows,
        "oversize_rows": oversize_rows,
        "missing_owner_rows": missing_owner_rows,
        "ambiguous_owner_rows": ambiguous_owner_rows,
        "conflicting_target_rows": conflicting_target_rows,
        "oversize_target_rows": oversize_target_rows,
        "prepared_rows": prepared_rows,
        "migrated_rows": migrated_rows,
        "inserted_target_rows": inserted_target_rows,
        "matched_target_rows": matched_target_rows,
        "retired_source_bytes": retired_source_bytes,
        "target_message_bytes": target_message_bytes,
        "selection_pages": selection_pages,
        "write_batches": write_batches,
        "max_page_payload_bytes": max_page_payload_bytes,
        "selection_row_limit": ARCHIVE_MAINTENANCE_SELECT_ROWS,
        "page_payload_budget_bytes": ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES,
        "document_budget_bytes": ARCHIVE_MAINTENANCE_DOCUMENT_BYTES,
        "trash_owner_lookup_available": trash_available,
        "retained_source_rows": retained_source_rows,
    }))
}

fn canonical_message_document_digest(raw: &[u8]) -> Result<[u8; 32], ()> {
    let doc = crate::json::loads(raw).map_err(|_| ())?;
    let public = decode_archived_sequence(&doc)?;
    let canonical = crate::json::dumps_sorted(&Value::Array(public));
    Ok(Sha256::digest(&canonical).into())
}

fn apply_legacy_translation_overlay(mut message: Value, raw_state: Option<&[u8]>) -> Result<Value, ()> {
    let Some(bytes) = raw_state else { return Ok(message) };
    let state = crate::json::loads(bytes).map_err(|_| ())?;
    let (Some(msg_obj), Some(state_obj)) = (message.as_object_mut(), state.as_object()) else {
        return Ok(message);
    };
    if state_obj.get("v").and_then(crate::json::as_strict_int) != Some(1) {
        return Ok(message);
    }
    for key in LEGACY_TRANSLATION_MESSAGE_KEYS {
        msg_obj.shift_remove(*key);
        if let Some(v) = state_obj.get(*key) {
            msg_obj.insert((*key).into(), v.clone());
        }
    }
    if let Some(Value::Array(segments)) = msg_obj.get_mut("segments") {
        for seg in segments.iter_mut() {
            if let Some(obj) = seg.as_object_mut() {
                obj.shift_remove("translatedText");
            }
        }
        if let Some(Value::Object(trans_map)) = state_obj.get("segmentTranslatedText") {
            for (raw_idx, val) in trans_map {
                if let Ok(idx) = raw_idx.parse::<usize>() {
                    if let Some(Some(obj)) = segments.get_mut(idx).map(Value::as_object_mut) {
                        obj.insert("translatedText".into(), val.clone());
                    }
                }
            }
        }
    }
    Ok(message)
}

fn legacy_message_rows_digest(conn: &Connection, conv_id: &str, expected_rows: usize) -> Result<[u8; 32], ()> {
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    let mut seen = 0usize;
    let mut stmt = conn
        .prepare("SELECT seq,CAST(meta AS BLOB),CAST(translation_state AS BLOB) FROM conversation_messages WHERE conv_id=? ORDER BY seq")
        .map_err(|_| ())?;
    let mut rows = stmt.query([conv_id]).map_err(|_| ())?;
    while let Some(row) = rows.next().map_err(|_| ())? {
        let seq: i64 = row.get(0).map_err(|_| ())?;
        if seq != seen as i64 {
            return Err(());
        }
        let meta_raw = sql_bytes(row.get_ref(1).map_err(|_| ())?).map_err(|_| ())?;
        let state_raw = match row.get_ref(2).map_err(|_| ())? {
            rusqlite::types::ValueRef::Null => None,
            other => Some(sql_bytes(other).map_err(|_| ())?),
        };
        let msg = crate::json::loads(&meta_raw).map_err(|_| ())?;
        let msg = apply_legacy_translation_overlay(msg, state_raw.as_deref())?;
        if seen > 0 {
            hasher.update(b",");
        }
        hasher.update(crate::json::dumps_sorted(&msg));
        seen += 1;
    }
    if seen != expected_rows {
        return Err(());
    }
    hasher.update(b"]");
    Ok(hasher.finalize().into())
}

fn retire_legacy_conversation_mirrors(conn: &Connection) -> Result<Value, StorageError> {
    let existing = schema_names(conn, "table")?;
    let legacy_tables = ["conversations", "conversation_messages", "conversation_turns"];
    if !legacy_tables.iter().any(|t| existing.contains(*t)) {
        return Ok(json!({
            "mode": "not_present",
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
            "missing_columns": {},
        }));
    }
    let mut msg_cols_req: Vec<&str> = vec!["conv_id"];
    msg_cols_req.extend_from_slice(LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS);
    let required_spec: Vec<(&str, Vec<&str>)> = vec![
        ("conversations", vec!["id", "user_id", "messages"]),
        ("conversation_messages", msg_cols_req),
        ("conversation_turns", vec!["conversation_id", "user_id"]),
        ("storage_conversations", vec!["id", "user_id", "messages_json"]),
    ];
    let mut missing = Map::new();
    for (t, cols) in required_spec {
        if !existing.contains(t) {
            let mut sorted: Vec<String> = cols.into_iter().map(Into::into).collect();
            sorted.sort();
            missing.insert(t.into(), json!(sorted));
        } else {
            let actual = table_columns(conn, t)?;
            let mut absent: Vec<String> = cols.into_iter().filter(|c| !actual.contains(*c)).map(Into::into).collect();
            absent.sort();
            if !absent.is_empty() {
                missing.insert(t.into(), json!(absent));
            }
        }
    }
    if !missing.is_empty() {
        return Ok(json!({
            "mode": "unsupported_schema",
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
            "missing_columns": Value::Object(missing),
        }));
    }

    let legacy_rows: i64 = conn.query_row("SELECT count(*) FROM conversations", [], |r| r.get(0)).map_err(sq_err)?;
    let message_rows: i64 =
        conn.query_row("SELECT count(*) FROM conversation_messages", [], |r| r.get(0)).map_err(sq_err)?;
    let ambiguous_global_ids: i64 = conn
        .query_row("SELECT count(*) FROM (SELECT id FROM conversations GROUP BY id HAVING count(*)<>1)", [], |r| {
            r.get(0)
        })
        .map_err(sq_err)?;
    if ambiguous_global_ids > 0 {
        return Ok(json!({
            "mode": "ambiguous_legacy_conversation_ids",
            "initial_conversations": legacy_rows,
            "initial_message_rows": message_rows,
            "ambiguous_global_ids": ambiguous_global_ids,
            "deleted_conversations": 0,
            "deleted_message_rows": 0,
        }));
    }

    let legacy_turn_conversations: i64 = conn
        .query_row("SELECT count(DISTINCT conversation_id) FROM conversation_turns", [], |r| r.get(0))
        .map_err(sq_err)?;
    let missing_current_authority: i64 = conn
        .query_row(
            "SELECT count(*) FROM conversations AS l WHERE NOT EXISTS \
             (SELECT 1 FROM storage_conversations AS s WHERE s.id=l.id AND s.user_id=l.user_id)",
            [],
            |r| r.get(0),
        )
        .map_err(sq_err)?;
    let orphan_message_conversations: i64 = conn
        .query_row(
            "SELECT count(*) FROM (SELECT DISTINCT m.conv_id FROM conversation_messages AS m \
             WHERE NOT EXISTS (SELECT 1 FROM conversations AS l WHERE l.id=m.conv_id))",
            [],
            |r| r.get(0),
        )
        .map_err(sq_err)?;

    let mirror_expr = LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS
        .iter()
        .map(|c| format!("length(CAST(COALESCE(m.{},'') AS BLOB))", quote_ident(c)))
        .collect::<Vec<_>>()
        .join("+");
    let select_sql = format!(
        "SELECT l.id,l.user_id,length(CAST(l.messages AS BLOB)),length(CAST(s.messages_json AS BLOB)),\
         (SELECT count(*) FROM conversation_messages AS m WHERE m.conv_id=l.id),\
         (SELECT COALESCE(SUM({mirror_expr}),0) FROM conversation_messages AS m WHERE m.conv_id=l.id) \
         FROM conversations AS l JOIN storage_conversations AS s ON s.id=l.id AND s.user_id=l.user_id \
         WHERE (? IS NULL OR l.id>? OR (l.id=? AND l.user_id>?)) \
         AND NOT EXISTS (SELECT 1 FROM conversation_turns AS t WHERE t.conversation_id=l.id AND t.user_id=l.user_id) \
         ORDER BY l.id,l.user_id LIMIT ?"
    );

    let mut checked = 0usize;
    let mut verified = 0usize;
    let mut semantic_mismatches = 0usize;
    let mut mirror_mismatches = 0usize;
    let mut invalid_legacy = 0usize;
    let mut invalid_current = 0usize;
    let mut invalid_mirror = 0usize;
    let mut oversize_docs = 0usize;
    let mut oversize_retire = 0usize;
    let mut deleted_convs = 0usize;
    let mut deleted_msgs = 0usize;
    let mut deleted_payload = 0usize;
    let mut batches = 0usize;
    let mut max_batch_payload = 0usize;

    let mut last_id: Option<String> = None;
    let mut last_user_id = -1i64;
    loop {
        let rows: Vec<(String, i64, usize, usize, usize, usize)> = {
            let mut stmt = conn.prepare(&select_sql).map_err(sq_err)?;
            let it = stmt
                .query_map(
                    params![
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_id.as_deref(),
                        last_user_id,
                        LEGACY_CONVERSATION_MIRROR_SELECT_ROWS as i64
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as usize,
                            r.get::<_, Option<i64>>(5)?.unwrap_or(0).max(0) as usize,
                        ))
                    },
                )
                .map_err(sq_err)?;
            it.collect::<Result<Vec<_>, _>>().map_err(sq_err)?
        };
        if rows.is_empty() {
            break;
        }
        let mut selected: Vec<(String, i64, usize, usize)> = Vec::new();
        let mut batch_bytes = 0usize;
        for (cid, uid, leg_b, cur_b, m_rows, m_bytes) in rows {
            let retire_b = leg_b + m_bytes;
            if !selected.is_empty() && batch_bytes + retire_b > LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                break;
            }
            last_id = Some(cid.clone());
            last_user_id = uid;
            if retire_b > LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                oversize_retire += 1;
                continue;
            }
            if leg_b.max(cur_b) > LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES {
                oversize_docs += 1;
                continue;
            }
            checked += 1;
            let leg_raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages AS BLOB) FROM conversations WHERE id=? AND user_id=?",
                    params![&cid, uid],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            let Ok(leg_digest) = canonical_message_document_digest(&leg_raw) else {
                invalid_legacy += 1;
                continue;
            };
            let cur_raw: Vec<u8> = conn
                .query_row(
                    "SELECT CAST(messages_json AS BLOB) FROM storage_conversations WHERE id=? AND user_id=?",
                    params![&cid, uid],
                    |r| Ok(sql_bytes(r.get_ref(0)?)),
                )
                .map_err(sq_err)??;
            let Ok(cur_digest) = canonical_message_document_digest(&cur_raw) else {
                invalid_current += 1;
                continue;
            };
            if leg_digest != cur_digest {
                semantic_mismatches += 1;
                continue;
            }
            let Ok(mir_digest) = legacy_message_rows_digest(conn, &cid, m_rows) else {
                invalid_mirror += 1;
                continue;
            };
            if mir_digest != cur_digest {
                mirror_mismatches += 1;
                continue;
            }
            selected.push((cid, uid, m_rows, retire_b));
            batch_bytes += retire_b;
            if batch_bytes >= LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES {
                break;
            }
        }
        if selected.is_empty() {
            continue;
        }
        let (dc, dm) = run_write_tx(conn, |c| {
            let (mut dc, mut dm) = (0usize, 0usize);
            for (cid, uid, exp_rows, _) in &selected {
                let rm = c.execute("DELETE FROM conversation_messages WHERE conv_id=?", [cid]).map_err(sq_err)?;
                if rm != *exp_rows {
                    return Err(StorageError::new(
                        "database_conflict",
                        "legacy conversation-message delete count mismatched",
                    ));
                }
                let rc = c
                    .execute(
                        "DELETE FROM conversations WHERE id=? AND user_id=? \
                         AND NOT EXISTS (SELECT 1 FROM conversation_turns AS t WHERE t.conversation_id=? AND t.user_id=?)",
                        params![cid, uid, cid, uid],
                    )
                    .map_err(sq_err)?;
                if rc != 1 {
                    return Err(StorageError::new(
                        "database_conflict",
                        "legacy conversation mirror delete count mismatched",
                    ));
                }
                dc += rc;
                dm += rm;
            }
            Ok((dc, dm))
        })?;
        verified += dc;
        deleted_convs += dc;
        deleted_msgs += dm;
        deleted_payload += batch_bytes;
        batches += 1;
        max_batch_payload = max_batch_payload.max(batch_bytes);
        checkpoint_wal(conn)?;
    }

    let retained_convs: i64 = conn.query_row("SELECT count(*) FROM conversations", [], |r| r.get(0)).map_err(sq_err)?;
    let retained_msgs: i64 =
        conn.query_row("SELECT count(*) FROM conversation_messages", [], |r| r.get(0)).map_err(sq_err)?;

    Ok(json!({
        "mode": "verified_semantic_mirror_retirement",
        "initial_conversations": legacy_rows,
        "initial_message_rows": message_rows,
        "ambiguous_global_ids": 0,
        "legacy_turn_conversations": legacy_turn_conversations,
        "missing_current_authority": missing_current_authority,
        "orphan_message_conversations": orphan_message_conversations,
        "checked_conversations": checked,
        "verified_conversations": verified,
        "semantic_mismatches": semantic_mismatches,
        "mirror_mismatches": mirror_mismatches,
        "invalid_legacy_documents": invalid_legacy,
        "invalid_current_documents": invalid_current,
        "invalid_mirror_documents": invalid_mirror,
        "oversize_documents": oversize_docs,
        "oversize_retire_candidates": oversize_retire,
        "deleted_conversations": deleted_convs,
        "deleted_message_rows": deleted_msgs,
        "deleted_payload_bytes": deleted_payload,
        "batches": batches,
        "max_batch_payload_bytes": max_batch_payload,
        "selection_row_limit": LEGACY_CONVERSATION_MIRROR_SELECT_ROWS,
        "batch_payload_budget_bytes": LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES,
        "document_budget_bytes": LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES,
        "semantic_witness": "sha256_canonical_json",
        "retained_conversations": retained_convs,
        "retained_message_rows": retained_msgs,
    }))
}

fn retire_obsolete_deferred_indexes(conn: &Connection, checkpoint: bool) -> Result<Vec<String>, StorageError> {
    let mut retired = Vec::new();
    for name in OBSOLETE_DEFERRED_INDEX_NAMES {
        if !index_exists(conn, name)? {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute(&format!("DROP INDEX {}", quote_ident(name)), []).map_err(sq_err)?;
            Ok(())
        })?;
        if checkpoint {
            checkpoint_wal(conn)?;
        }
        retired.push((*name).to_owned());
    }
    Ok(retired)
}

fn install_deferred_indexes(conn: &Connection, checkpoint: bool) -> Result<Vec<String>, StorageError> {
    let existing = schema_names(conn, "table")?;
    let mut installed = Vec::new();
    for raw_stmt in &schema::contract().deferred_indexes {
        let statement = schema::render_sqlite(raw_stmt);
        let (index_name, table_name) = deferred_index_identity(&statement)?;
        if !existing.contains(&table_name) || index_exists(conn, &index_name)? {
            continue;
        }
        run_write_tx(conn, |c| {
            c.execute(&statement, []).map_err(sq_err)?;
            Ok(())
        })?;
        if checkpoint {
            checkpoint_wal(conn)?;
        }
        installed.push(index_name);
    }
    Ok(installed)
}

fn incremental_reclaim_all(conn: &Connection, batch_pages: i64) -> Result<Value, StorageError> {
    let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).map_err(sq_err)?;
    if mode != 2 {
        return Err(StorageError::new(
            "database_integrity",
            format!("low-space reclaim requires auto_vacuum=INCREMENTAL; authority mode is {mode}"),
        ));
    }
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).map_err(sq_err)?;
    let initial: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
    let mut remaining = initial;
    let mut reclaimed = 0i64;
    while remaining > 0 {
        let requested = batch_pages.max(1).min(remaining);
        {
            let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({requested})")).map_err(sq_err)?;
            let mut rows = stmt.query([]).map_err(sq_err)?;
            while rows.next().map_err(sq_err)?.is_some() {}
        }
        checkpoint_wal(conn)?;
        let current: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
        if current >= remaining {
            return Err(StorageError::new(
                "database_unavailable",
                format!("incremental_vacuum made no progress; refusing an unbounded cleanup loop with {remaining} free pages remaining"),
            ));
        }
        reclaimed += remaining - current;
        remaining = current;
    }
    Ok(json!({
        "initial_free_pages": initial,
        "reclaimed_pages": reclaimed,
        "reclaimed_bytes": reclaimed * page_size,
        "batch_pages": batch_pages,
    }))
}

fn table_count(conn: &Connection, table: &str) -> Result<Option<i64>, StorageError> {
    let exists: Option<i64> =
        conn.query_row("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?", [table], |r| r.get(0)).ok();
    if exists.is_none() {
        return Ok(None);
    }
    let count: i64 =
        conn.query_row(&format!("SELECT count(*) FROM {}", quote_ident(table)), [], |r| r.get(0)).map_err(sq_err)?;
    Ok(Some(count))
}

fn verify_authority(candidate: &Path, parity_before: &BTreeMap<String, Option<i64>>) -> Result<Value, StorageError> {
    let conn = open_ro(candidate)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(sq_err)?;
    if integrity != "ok" {
        return Err(StorageError::new(
            "database_integrity",
            format!("compacted authority failed integrity_check: {integrity}"),
        ));
    }
    let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).map_err(sq_err)?;
    if mode != 2 {
        return Err(StorageError::new(
            "database_integrity",
            format!("compacted authority lost auto_vacuum=INCREMENTAL (mode={mode}); refusing publication"),
        ));
    }
    let mut parity_after = Map::new();
    let mut mismatches = Vec::new();
    for (table, before) in parity_before {
        let after = table_count(&conn, table)?;
        if after != *before {
            mismatches.push(table.clone());
        }
        parity_after.insert(
            table.clone(),
            match after {
                Some(n) => json!(n),
                None => Value::Null,
            },
        );
    }
    if !mismatches.is_empty() {
        return Err(StorageError::new(
            "database_integrity",
            format!("row-count parity mismatch on {mismatches:?}; refusing publication"),
        ));
    }
    Ok(Value::Object(parity_after))
}

/// `storage_deep_clean --offline --confirm`.
pub fn offline_compact(
    project_root: &Path,
    ttl_days: f64,
    vacuum: bool,
    low_space: bool,
    retire_legacy_conversation_mirrors_flag: bool,
) -> Result<Value, StorageError> {
    if !ttl_days.is_finite() || ttl_days <= 0.0 {
        return Err(StorageError::new("database_invalid_payload", "ttl_days must be a positive finite number"));
    }
    let data_dir = project_root.join("data");
    let live = data_dir.join("tofu.db");
    if !live.is_file() {
        return Err(StorageError::new("database_unavailable", format!("no SQLite authority at {}", live.display())));
    }
    if low_space && !vacuum {
        return Err(StorageError::new(
            "database_protocol_error",
            "low-space reclaim cannot be combined with no-vacuum",
        ));
    }
    if retire_legacy_conversation_mirrors_flag && !vacuum {
        return Err(StorageError::new(
            "database_protocol_error",
            "legacy conversation mirror retirement requires physical reclaim",
        ));
    }
    crate::maintenance::refuse_if_fastpath_shadowed_pub(&data_dir, "deep-clean")?;

    let mut lease = ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "SQLite deep clean")?;
    let (stamp, _) = backup::timestamps();
    let compact = data_dir.join(format!(".tofu.db.compact-{stamp}"));
    let retained = data_dir.join(format!("tofu.db.pre-compact-{stamp}"));
    if vacuum && !low_space {
        let artifacts = [
            compact.clone(),
            appended(&compact, "-wal"),
            appended(&compact, "-shm"),
            retained.clone(),
            appended(&retained, "-wal"),
            appended(&retained, "-shm"),
        ];
        let collisions: Vec<String> = artifacts
            .iter()
            .filter(|p| fs::symlink_metadata(p).is_ok())
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        if !collisions.is_empty() {
            lease.release();
            return Err(StorageError::new(
                "database_conflict",
                format!("refusing offline-maintenance artifact collision: {}", collisions.join(", ")),
            ));
        }
    }

    let cleanup_compact = |c: &Path| {
        if vacuum && !low_space {
            for p in [c.to_path_buf(), appended(c, "-wal"), appended(c, "-shm")] {
                let _ = fs::remove_file(p);
            }
        }
    };

    let outcome = (|| -> Result<Value, StorageError> {
        let now_ms = now_unix_ms();
        let cutoff_ms = (now_ms as f64 - ttl_days * 86_400_000.0) as i64;
        let before = parse_header(&live)?;
        let started = Instant::now();

        let (
            deleted,
            task_event_maint,
            legacy_transport,
            legacy_mirrors,
            compaction_arch_maint,
            task_result_maint,
            turn_proj_maint,
            archived_conv_maint,
            parity_before,
            incremental,
            mut retired_indexes,
            mut installed_indexes,
        ) = {
            let conn = open_rw(&live)?;
            let deleted = delete_eligible_transport_rows(&conn, cutoff_ms)?;
            let skipped = json!({"mode": "skipped_without_physical_reclaim"});
            let task_event_maint = if vacuum { maintain_task_event_rows(&conn, now_ms)? } else { skipped.clone() };
            let legacy_transport =
                if vacuum { delete_expired_legacy_transport_rows(&conn, cutoff_ms, now_ms)? } else { skipped.clone() };
            let legacy_mirrors = if retire_legacy_conversation_mirrors_flag {
                retire_legacy_conversation_mirrors(&conn)?
            } else {
                json!({"mode": "not_requested"})
            };
            let compaction_arch_maint =
                if vacuum { maintain_compaction_archive_storage(&conn)? } else { skipped.clone() };
            let task_result_maint = if vacuum { maintain_task_result_storage(&conn)? } else { skipped.clone() };
            let turn_proj_maint = if vacuum { maintain_turn_projection_rows(&conn)? } else { skipped.clone() };
            let archived_conv_maint = if vacuum { maintain_archived_conversation_rows(&conn)? } else { skipped };

            let mut parity_before = BTreeMap::new();
            for t in PARITY_TABLES {
                parity_before.insert((*t).to_owned(), table_count(&conn, t)?);
            }

            let mut incremental = Value::Null;
            let mut retired_indexes = Vec::new();
            let mut installed_indexes = Vec::new();
            if !vacuum {
                retired_indexes = retire_obsolete_deferred_indexes(&conn, true)?;
                installed_indexes = install_deferred_indexes(&conn, true)?;
            } else if low_space {
                incremental = incremental_reclaim_all(&conn, 32_768)?;
                retired_indexes = retire_obsolete_deferred_indexes(&conn, true)?;
                installed_indexes = install_deferred_indexes(&conn, true)?;
            } else {
                let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).map_err(sq_err)?;
                let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).map_err(sq_err)?;
                let free_pages: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sq_err)?;
                let estimated = (pages - free_pages).max(0) as u64 * page_size.max(0) as u64;
                let (_, _, required_free) = copy_capacity_requirement(estimated, 0);
                let available = free_disk_bytes(&data_dir)?;
                if available < required_free {
                    return Err(StorageError::new(
                        "database_unavailable",
                        format!(
                            "insufficient free space for verified copy compaction: need {required_free} bytes, \
                             have {available}; make an independent backup and rerun with --low-space"
                        ),
                    ));
                }
                let escaped = compact.to_string_lossy().replace('\'', "''");
                conn.execute_batch(&format!("VACUUM INTO '{escaped}'")).map_err(sq_err)?;
            }
            (
                deleted,
                task_event_maint,
                legacy_transport,
                legacy_mirrors,
                compaction_arch_maint,
                task_result_maint,
                turn_proj_maint,
                archived_conv_maint,
                parity_before,
                incremental,
                retired_indexes,
                installed_indexes,
            )
        };

        if vacuum && !low_space {
            let candidate = open_rw(&compact)?;
            let mode: String = candidate.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)).map_err(sq_err)?;
            if !mode.eq_ignore_ascii_case("delete") {
                return Err(StorageError::new(
                    "database_integrity",
                    "SQLite compaction candidate rejected DELETE mode",
                ));
            }
            candidate.execute_batch("PRAGMA synchronous=FULL").map_err(sq_err)?;
            retired_indexes = retire_obsolete_deferred_indexes(&candidate, false)?;
            installed_indexes = install_deferred_indexes(&candidate, false)?;
            drop(candidate);
        }

        let elapsed = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;

        if !vacuum {
            return Ok(json!({
                "ok": true,
                "vacuum": false,
                "deleted_rows": deleted,
                "elapsed_s": elapsed,
                "before": before,
                "task_event_maintenance": task_event_maint,
                "legacy_transport": legacy_transport,
                "legacy_conversation_mirrors": legacy_mirrors,
                "compaction_archive_maintenance": compaction_arch_maint,
                "task_result_maintenance": task_result_maint,
                "turn_projection_maintenance": turn_proj_maint,
                "archived_conversation_maintenance": archived_conv_maint,
                "installed_indexes": installed_indexes,
                "retired_indexes": retired_indexes,
            }));
        }

        if low_space {
            map_op(backup::sync_file(&live))?;
            map_op(backup::sync_directory(&data_dir))?;
            let parity = verify_authority(&live, &parity_before)?;
            let after = parse_header(&live)?;
            return Ok(json!({
                "ok": true,
                "vacuum": true,
                "reclaim_mode": "incremental-low-space",
                "deleted_rows": deleted,
                "elapsed_s": elapsed,
                "before": before,
                "after": after,
                "incremental": incremental,
                "task_event_maintenance": task_event_maint,
                "legacy_transport": legacy_transport,
                "legacy_conversation_mirrors": legacy_mirrors,
                "compaction_archive_maintenance": compaction_arch_maint,
                "task_result_maintenance": task_result_maint,
                "turn_projection_maintenance": turn_proj_maint,
                "archived_conversation_maintenance": archived_conv_maint,
                "installed_indexes": installed_indexes,
                "retired_indexes": retired_indexes,
                "parity": parity,
                "note": "no on-volume rollback copy was retained; start the server and verify the independent backup remains usable",
            }));
        }

        let parity = verify_authority(&compact, &parity_before)?;
        map_op(backup::sync_file(&compact))?;
        fs::rename(&live, &retained).map_err(io_err)?;
        if let Err(err) = fs::rename(&compact, &live) {
            let _ = fs::rename(&retained, &live);
            return Err(io_err(err));
        }
        map_op(backup::sync_directory(&data_dir))?;
        let after = parse_header(&live)?;
        let rollback_retention = policy::prune_retained_rollbacks(&data_dir, &retained);
        Ok(json!({
            "ok": true,
            "vacuum": true,
            "deleted_rows": deleted,
            "elapsed_s": elapsed,
            "before": before,
            "after": after,
            "retained": retained.to_string_lossy(),
            "task_event_maintenance": task_event_maint,
            "legacy_transport": legacy_transport,
            "legacy_conversation_mirrors": legacy_mirrors,
            "compaction_archive_maintenance": compaction_arch_maint,
            "task_result_maintenance": task_result_maint,
            "turn_projection_maintenance": turn_proj_maint,
            "archived_conversation_maintenance": archived_conv_maint,
            "rollback_retention": rollback_retention,
            "reclaim_mode": "verified-copy",
            "installed_indexes": installed_indexes,
            "retired_indexes": retired_indexes,
            "parity": parity,
            "note": "start the server; after the deployment is verified healthy, retire the exact retained basename with the --retire-rollback confirmation command",
        }))
    })();

    cleanup_compact(&compact);
    lease.release();
    outcome
}

/// `storage_deep_clean --retire-rollback BASENAME --confirm`.
pub fn retire_rollback(project_root: &Path, basename: &str) -> Result<Value, StorageError> {
    let data_dir = project_root.join("data");
    let live = data_dir.join("tofu.db");
    let live_meta = match fs::symlink_metadata(&live) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            return Err(StorageError::new(
                "database_unavailable",
                format!("no safe SQLite authority at {}", live.display()),
            ));
        }
    };
    let mut lease =
        ProjectLease::acquire_with_owner(&data_dir, None, "offline_maintenance", "SQLite rollback retirement")?;
    let outcome = (|| -> Result<Value, StorageError> {
        let target = policy::resolve_rollback_artifact(&data_dir, basename)?;
        let target_meta = fs::metadata(&target).map_err(io_err)?;
        if (live_meta.dev(), live_meta.ino()) == (target_meta.dev(), target_meta.ino()) {
            return Err(StorageError::new("database_integrity", "rollback target aliases the live authority"));
        }
        if appended(&target, "-wal").exists() || appended(&target, "-shm").exists() {
            return Err(StorageError::new("database_integrity", "rollback target has an unexpected WAL/SHM companion"));
        }
        let _ = parse_header(&live)?;
        let _ = parse_header(&target)?;
        {
            let conn = open_ro(&live)?;
            let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).map_err(sq_err)?;
            if check != "ok" {
                return Err(StorageError::new(
                    "database_integrity",
                    format!("live authority quick_check failed: {check}"),
                ));
            }
        }
        let logical = target_meta.len();
        let alloc = allocated_bytes(&target_meta);
        fs::remove_file(&target).map_err(io_err)?;
        map_op(backup::sync_directory(&data_dir))?;
        if target.exists() {
            return Err(StorageError::new("database_internal", "rollback retirement postcondition failed"));
        }
        Ok(json!({
            "ok": true,
            "retired": target.file_name().unwrap_or_default().to_string_lossy(),
            "reclaimed_logical_bytes": logical,
            "reclaimed_allocated_bytes": alloc,
            "remaining": policy::rollback_artifact_inventory(&data_dir),
        }))
    })();
    lease.release();
    outcome
}
