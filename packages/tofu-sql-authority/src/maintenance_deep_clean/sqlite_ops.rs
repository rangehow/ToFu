use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

use crate::error::{map_failure, Failure, OpResult, StorageError};

pub(super) const PARITY_TABLES: &[&str] = &[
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

pub(super) const ANALYZE_TABLES: &[(&str, &[&str])] = &[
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

pub(super) const STRUCTURAL_EVENT_TYPES: &[&str] =
    &["flow_iteration", "messages_snapshot", "round_end", "round_start", "round_usage", "tool_wire_projection"];
pub(super) const TASK_EVENT_STREAMING_RETENTION_MS: i64 = 6 * 60 * 60 * 1000;
pub(super) const TASK_EVENT_STRUCTURAL_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

pub(super) const TASK_EVENT_RETENTION_INDEX_NAMES: &[&str] =
    &["idx_storage_events_streaming_retention_v2", "idx_storage_events_structural_retention_v2"];
pub(super) const LEGACY_TASK_EVENT_RETENTION_INDEX_NAME: &str = "idx_storage_events_retention";
pub(super) const LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT: i64 = 64;
pub(super) const OBSOLETE_DEFERRED_INDEX_NAMES: &[&str] = &[
    "idx_storage_conversation_turns_order",
    "idx_storage_events_retention",
    "idx_storage_events_retention_v2",
    "idx_storage_knowledge_assets_document",
    "idx_storage_knowledge_chunks_document",
    "idx_tenant_users_email",
    "storage_events_task_idx",
];

pub(super) const COPY_RESERVE_MIN_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const COPY_RESERVE_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub(super) const OPERATOR_MANAGED_LARGE_FILE_MIN_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const OPERATOR_MANAGED_FILE_SCAN_LIMIT: usize = 256;
pub(super) const OPERATOR_MANAGED_DIRECTORY_SCAN_LIMIT: usize = 256;
pub(super) const OPERATOR_MANAGED_DIRECTORY_ENTRY_SCAN_LIMIT: usize = 256;

pub(super) const LEGACY_TRANSPORT_SELECT_ROWS: usize = 900;
pub(super) const LEGACY_TRANSPORT_BATCH_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
pub(super) const LEGACY_CONVERSATION_MIRROR_SELECT_ROWS: usize = 64;
pub(super) const LEGACY_CONVERSATION_MIRROR_BATCH_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;
pub(super) const LEGACY_CONVERSATION_MIRROR_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const LEGACY_MESSAGE_MIRROR_PAYLOAD_COLUMNS: &[&str] = &[
    "content",
    "content_json",
    "thinking",
    "translated_content",
    "meta",
    "meta_light",
    "billing_meta",
    "translation_state",
];
pub(super) const LEGACY_TRANSLATION_MESSAGE_KEYS: &[&str] =
    &["translatedContent", "_showingTranslation", "_translateDone", "_translateModel"];

pub(super) const ARCHIVED_CONVERSATION_SELECT_ROWS: usize = 64;
pub(super) const ARCHIVED_CONVERSATION_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const ARCHIVED_CONVERSATION_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TURN_PROJECTION_CODEC_MIN_BYTES: usize = 64 * 1024;
pub(super) const TURN_PROJECTION_SELECT_ROWS: usize = 64;
pub(super) const TURN_PROJECTION_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TURN_PROJECTION_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TASK_EVENT_MAINTENANCE_SELECT_ROWS: usize = 4096;
pub(super) const TASK_EVENT_MAINTENANCE_BATCH_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TASK_EVENT_USAGE_PROJECTION_TYPE: &str = "round_usage";

pub(super) const ARCHIVE_MAINTENANCE_SELECT_ROWS: usize = 64;
pub(super) const ARCHIVE_MAINTENANCE_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const ARCHIVE_MAINTENANCE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const ARCHIVE_CODEC_MIN_DOCUMENT_BYTES: usize = 64 * 1024;
pub(super) const TASK_RESULT_MAINTENANCE_SELECT_ROWS: usize = 64;
pub(super) const TASK_RESULT_MAINTENANCE_PAGE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const TASK_RESULT_MAINTENANCE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

pub(super) const ANALYZE_SQL_BUDGET_SECONDS: f64 = 60.0;
pub(super) const ANALYZE_SQL_PROGRESS_STEPS: i32 = 10_000;
pub(super) const ANALYZE_EVENT_GROUP_LIMIT: usize = 64;

pub(super) fn io_err(error: std::io::Error) -> StorageError {
    StorageError::new("database_unavailable", format!("Storage deep-clean I/O failed: {error}"))
}

pub(super) fn sq_err(error: rusqlite::Error) -> StorageError {
    map_failure(Failure::Sqlite(error), false)
}

pub(super) fn map_op<T>(result: OpResult<T>) -> Result<T, StorageError> {
    result.map_err(|failure| map_failure(failure, false))
}

pub(super) fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

pub(super) fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub(super) fn free_disk_bytes(path: &Path) -> Result<u64, StorageError> {
    let cstr = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| StorageError::new("database_internal", e.to_string()))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(cstr.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io_err(std::io::Error::last_os_error()));
    }
    let stats = unsafe { stats.assume_init() };
    Ok(stats.f_bavail * stats.f_frsize)
}

pub(super) fn copy_capacity_requirement(source_bytes: u64, minimum_free_bytes: u64) -> (u64, u64, u64) {
    let reserve = COPY_RESERVE_MIN_BYTES.max((source_bytes / 20).min(COPY_RESERVE_MAX_BYTES));
    let required = minimum_free_bytes.max(source_bytes.saturating_add(reserve));
    (source_bytes, reserve, required)
}

pub(super) fn parse_header(path: &Path) -> Result<Value, StorageError> {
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

pub(super) fn open_ro(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sq_err)?;
    conn.execute_batch("PRAGMA busy_timeout=30000; PRAGMA query_only=ON;").map_err(sq_err)?;
    Ok(conn)
}

pub(super) fn open_rw(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(sq_err)?;
    conn.execute_batch("PRAGMA busy_timeout=30000;").map_err(sq_err)?;
    Ok(conn)
}

pub(super) fn schema_names(conn: &Connection, object_type: &str) -> Result<BTreeSet<String>, StorageError> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_schema WHERE type=?").map_err(sq_err)?;
    let rows = stmt.query_map([object_type], |r| r.get::<_, String>(0)).map_err(sq_err)?;
    let mut names = BTreeSet::new();
    for item in rows {
        names.insert(item.map_err(sq_err)?);
    }
    Ok(names)
}

pub(super) fn table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>, StorageError> {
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

pub(super) fn table_has_columns(conn: &Connection, table: &str, required: &[&str]) -> Result<bool, StorageError> {
    let cols = table_columns(conn, table)?;
    Ok(required.iter().all(|c| cols.contains(*c)))
}

pub(super) fn index_exists(conn: &Connection, index_name: &str) -> Result<bool, StorageError> {
    let found: Option<i64> =
        conn.query_row("SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?", [index_name], |r| r.get(0)).ok();
    Ok(found.is_some())
}

pub(super) fn deferred_index_identity(statement: &str) -> Result<(String, String), StorageError> {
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

pub(super) fn run_write_tx<T, F>(conn: &Connection, mut op: F) -> Result<T, StorageError>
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

pub(super) fn checkpoint_wal(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").map_err(sq_err)
}

pub(super) fn sql_bytes(val: rusqlite::types::ValueRef<'_>) -> Result<Vec<u8>, StorageError> {
    match val {
        rusqlite::types::ValueRef::Blob(b) => Ok(b.to_vec()),
        rusqlite::types::ValueRef::Text(t) => Ok(t.to_vec()),
        _ => Err(StorageError::new("database_integrity", "payload has an invalid SQLite value type")),
    }
}

pub(super) fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    let blocks = meta.blocks() * 512;
    if blocks > 0 {
        blocks
    } else {
        meta.len()
    }
}

pub(super) fn bounded_payload_batch(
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
