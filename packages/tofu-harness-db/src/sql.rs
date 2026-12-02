//! Strictly read-only, multi-tenant-isolated Analytical SQL Engine for `tofu-harness-db`.
//!
//! ## Responsibility
//! Exposes full declarative SQL analytics (`SELECT`, `WHERE`, `GROUP BY`, `HAVING`,
//! `INNER/LEFT/CROSS JOIN`, CTEs `WITH` / `WITH RECURSIVE`, window functions
//! `ROW_NUMBER()` / `RANK()` / `SUM() OVER (...)`, subqueries, `UNION`, `ORDER BY`,
//! `LIMIT`, `json_extract(...)`, `LIKE`, `GLOB`, and aggregates) directly over
//! `HarnessDb`'s lock-free MVCC `tofu-engine` snapshots via SQLite eponymous-only
//! virtual tables — without duplicating storage or compromising ACID invariants.
//!
//! ## Virtual Tables (Strictly Scoped to Caller's `Scope { tenant_id, owner_id }`)
//! 1. `sessions`: `(session_id, title, default_branch, created_at_ms, updated_at_ms, metadata_json)`
//! 2. `branches`: `(session_id, branch, parent_branch, generation, head_root, created_at_ms, updated_at_ms, metadata_json)`
//! 3. `steps`: `(session_id, branch, ordinal, step_id, parent_step_id, role, status, content, input_tokens, output_tokens, cached_tokens, cost_micro_usd, content_hash, chain_digest, created_at_ms, structured_payload_json)`
//! 4. `tool_effects`: `(session_id, branch, call_id, tool_name, args_hash, idempotency_key, state_kind, output_json, error_text, created_at_ms)`
//! 5. `memories`: `(session_id, branch, memory_id, namespace, text, has_embedding, metadata_json, created_at_ms)`
//! 6. `checkpoints`: `(session_id, branch, checkpoint_id, parent_checkpoint_id, step_ordinal, created_at_ms, metadata_json)`
//! 7. `kv_state`: `(session_id, branch, key, value_json)`
//!
//! ## Security, Isolation & Performance Invariants
//! - **Multi-Tenant Isolation**: Every virtual table receives an immutable [`Scope`]
//!   bound at query start; all `tofu-engine` reads pass `&self.scope`, making
//!   cross-tenant data visibility structurally impossible.
//! - **Strict Read-Only Enforcement**: An authorizer installed on every isolated
//!   in-memory SQLite connection allows ONLY `Select`, `Recursive`, safe `Function`
//!   calls, and `Read` over the 7 registered virtual tables (plus built-in read-only
//!   `json_each` / `json_tree`). All DML, DDL, `PRAGMA`, `ATTACH`, `DETACH`, `VACUUM`,
//!   `ALTER`, transaction controls, `sqlite_master` reads, and multi-statement SQL
//!   batches are rejected deterministically with [`HarnessError::SqlAuthorizerDenied`]
//!   or [`HarnessError::InvalidArgument`] prior to execution.
//! - **Predicate Pushdown & Lazy Branch Scanning**: `best_index` pushes equality
//!   predicates on `session_id`, `branch`, local primary keys (`step_id`, `call_id`,
//!   `memory_id`, `checkpoint_id`, `key`), and equality/range predicates on `ordinal`
//!   directly into `tofu-engine` point lookups / B+Tree range scans. Querying a single
//!   branch opens ONLY that branch and never scans sibling branches or sessions.
//! - **Structural Safety Bounds**: Enforces a 30-second progress-handler deadline plus
//!   bounded result rows and serialized bytes with zero env-var knobs.
//! - **Minimal `unsafe` Boundary**: Only the two mandatory `rusqlite::vtab` trait
//!   declarations (`unsafe impl VTab` and `unsafe impl VTabCursor`, required by
//!   SQLite's `#[repr(C)]` layout contract) carry `#[allow(unsafe_code)]`; there are
//!   zero `unsafe` blocks, zero raw pointers, and zero lifetime transmutes anywhere
//!   in this module.

use std::collections::{HashMap, VecDeque};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::vtab::{
    eponymous_only_module, sqlite3_vtab, sqlite3_vtab_cursor, Context, IndexConstraintOp,
    IndexFlags, IndexInfo, VTab, VTabConfig, VTabConnection, VTabCursor, Values,
};
use rusqlite::{params_from_iter, Batch, Connection, Error as RusqliteError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_engine::{EngineError, Scope, TofuEngine, MAIN_BRANCH};

use crate::db::{
    catalog_branch_meta_key, catalog_session_key, cp_rec_key, decode_u64_be, kv_key, mem_doc_key,
    parse_physical_branch_name, physical_branch_name, read_branch_head_snap, step_id_key,
    step_key, tool_call_key, validate_branch_name, validate_session_id, BranchCatalogMeta,
    HarnessDb, StoredToolEffect, CAT_SESSION_PREFIX, PREFIX_CP_REC, PREFIX_KV, PREFIX_MEM_DOC,
    PREFIX_STEP, PREFIX_STEP_END, PREFIX_TOOL_CALL,
};
use crate::error::{HarnessError, Result};
use crate::model::{CheckpointRecord, MemoryRecord, Session, StepNode, ToolEffectState};

/// Structural wall-clock deadline enforced per SQL statement via SQLite's progress handler.
pub const SQL_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum accepted SQL text length in bytes.
pub const SQL_MAX_QUERY_BYTES: usize = 256 * 1024;
/// Maximum number of rows returned by a single analytical SQL query.
pub const SQL_MAX_RESULT_ROWS: usize = 100_000;
/// Maximum estimated serialized JSON bytes returned by a single analytical SQL query.
pub const SQL_MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;

const PROGRESS_HANDLER_VM_STEPS: c_int = 1024;

/// Tabular JSON result returned by [`HarnessDb::query_sql`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SqlQueryResult {
    /// Ordered output column names from the prepared SQL statement.
    pub columns: Vec<String>,
    /// Result rows with exact JSON value typing (`null`, `i64`, `f64`, `string`, base64 blob).
    pub rows: Vec<Vec<Value>>,
    /// Exact count of rows returned (`rows.len()`).
    pub row_count: usize,
    /// Total end-to-end execution latency in microseconds.
    pub elapsed_us: u64,
}

/// Storage scan counters captured during a SQL query (proving predicate pushdown).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SqlScanStats {
    /// Number of per-branch COW B+Tree snapshots opened for data tables.
    pub branches_opened: u64,
    /// Number of catalog snapshots opened (`sessions` / `branches`).
    pub catalog_reads: u64,
    /// Number of direct O(log N) key point lookups performed via predicate pushdown.
    pub point_lookups: u64,
    /// Number of B+Tree prefix/range scans performed.
    pub range_scans: u64,
}

#[derive(Default)]
struct SqlScanTelemetry {
    branches_opened: AtomicU64,
    catalog_reads: AtomicU64,
    point_lookups: AtomicU64,
    range_scans: AtomicU64,
}

impl SqlScanTelemetry {
    fn snapshot(&self) -> SqlScanStats {
        SqlScanStats {
            branches_opened: self.branches_opened.load(Ordering::Relaxed),
            catalog_reads: self.catalog_reads.load(Ordering::Relaxed),
            point_lookups: self.point_lookups.load(Ordering::Relaxed),
            range_scans: self.range_scans.load(Ordering::Relaxed),
        }
    }
}

/// Executes a strictly read-only, multi-tenant-scoped analytical SQL query.
pub fn execute_sql(
    db: &HarnessDb,
    scope: Scope,
    sql: &str,
    params: &[Value],
) -> Result<SqlQueryResult> {
    let (result, _stats) = execute_sql_inner(db, scope, sql, params, SQL_STATEMENT_TIMEOUT)?;
    Ok(result)
}

/// Executes a SQL query and additionally returns storage-level [`SqlScanStats`]
/// telemetry (useful for verifying branch predicate pushdown and query plans).
pub fn execute_sql_with_stats(
    db: &HarnessDb,
    scope: Scope,
    sql: &str,
    params: &[Value],
) -> Result<(SqlQueryResult, SqlScanStats)> {
    execute_sql_inner(db, scope, sql, params, SQL_STATEMENT_TIMEOUT)
}

fn execute_sql_inner(
    db: &HarnessDb,
    scope: Scope,
    sql: &str,
    params: &[Value],
    timeout: Duration,
) -> Result<(SqlQueryResult, SqlScanStats)> {
    scope.validate()?;

    if sql.trim().is_empty() {
        return Err(HarnessError::InvalidArgument(
            "SQL query must not be empty".into(),
        ));
    }
    if sql.len() > SQL_MAX_QUERY_BYTES {
        return Err(HarnessError::InvalidArgument(format!(
            "SQL query exceeds maximum length of {SQL_MAX_QUERY_BYTES} bytes"
        )));
    }
    if sql.as_bytes().contains(&0) {
        return Err(HarnessError::InvalidArgument(
            "SQL query must not contain NUL bytes".into(),
        ));
    }

    let started = Instant::now();
    let deadline = started + timeout;
    let engine = db.engine();
    let telemetry = Arc::new(SqlScanTelemetry::default());

    let conn = Connection::open_in_memory()
        .map_err(|e| HarnessError::SqlError(format!("failed to open SQL engine: {e}")))?;

    // Harden the ephemeral SQLite connection before exposing it to caller SQL.
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false);

    // Register all 7 multi-tenant-scoped eponymous-only virtual tables.
    for table in VirtualTableKind::ALL {
        let aux = TableAux {
            engine: Arc::clone(&engine),
            scope: scope.clone(),
            table,
            deadline,
            telemetry: Arc::clone(&telemetry),
        };
        conn.create_module(table.name(), eponymous_only_module::<HarnessVTab>(), Some(aux))
            .map_err(|e| {
                HarnessError::SqlError(format!(
                    "failed to register virtual table '{}': {e}",
                    table.name()
                ))
            })?;
    }

    // Install strict read-only authorizer BEFORE preparing ANY caller SQL!
    let denied_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let auth_denied = Arc::clone(&denied_reason);
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        authorize_action(&ctx, &auth_denied)
    }));

    // Install structural progress-handler deadline to bound runaway queries/recursive CTEs.
    conn.progress_handler(
        PROGRESS_HANDLER_VM_STEPS,
        Some(move || Instant::now() >= deadline),
    );

    // Reject explicitly forbidden leading SQL verbs before/regardless of SQLite's
    // internal compile order (e.g., SQLite rejects UPDATE/DELETE on read-only vtabs
    // with "table X may not be modified" prior to invoking the authorizer callback).
    if let Some(verb) = leading_sql_keyword(sql) {
        if is_forbidden_leading_verb(&verb) {
            return Err(HarnessError::SqlAuthorizerDenied(format!(
                "{verb} statements are forbidden in read-only SQL mode"
            )));
        }
    }

    // Prepare strictly ONE statement using `Batch` so multi-statement injection is rejected.
    let mut batch = Batch::new(&conn, sql);
    let mut stmt = match batch.next() {
        Ok(Some(stmt)) => stmt,
        Ok(None) => {
            return Err(HarnessError::InvalidArgument(
                "SQL query contains no executable statement".into(),
            ));
        }
        Err(err) => return Err(map_sql_error(err, &denied_reason)),
    };

    // Reject any trailing second SQL statement (trailing whitespace/comments/semicolons yield Ok(None)).
    match batch.next() {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(HarnessError::InvalidArgument(
                "multiple SQL statements are not allowed in a single query".into(),
            ));
        }
        Err(err) => return Err(map_sql_error(err, &denied_reason)),
    }

    // Defense-in-depth: confirm SQLite itself classified the statement as strictly read-only.
    if !stmt.readonly() {
        return Err(HarnessError::SqlAuthorizerDenied(
            "non-read-only SQL statements are forbidden".into(),
        ));
    }

    let column_count = stmt.column_count();
    if column_count == 0 {
        return Err(HarnessError::InvalidArgument(
            "SQL query must return a result set (SELECT / WITH ... SELECT)".into(),
        ));
    }

    // Bind positional `?` parameters safely.
    let expected_params = stmt.parameter_count();
    if params.len() != expected_params {
        return Err(HarnessError::InvalidArgument(format!(
            "SQL parameter count mismatch: query expects {expected_params}, caller provided {}",
            params.len()
        )));
    }
    let bound_params: Vec<SqlValue> = params
        .iter()
        .map(json_param_to_sql_value)
        .collect::<Result<Vec<_>>>()?;

    let columns: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();

    let mut rows_cursor = stmt
        .query(params_from_iter(bound_params.iter()))
        .map_err(|e| map_sql_error(e, &denied_reason))?;

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut estimated_bytes: usize = columns.iter().map(|c| c.len() + 4).sum();

    while let Some(row) = rows_cursor
        .next()
        .map_err(|e| map_sql_error(e, &denied_reason))?
    {
        if out_rows.len() >= SQL_MAX_RESULT_ROWS {
            return Err(HarnessError::InvalidArgument(format!(
                "SQL result exceeded maximum row limit of {SQL_MAX_RESULT_ROWS}"
            )));
        }
        let mut cells = Vec::with_capacity(column_count);
        for col_idx in 0..column_count {
            let val_ref = row
                .get_ref(col_idx)
                .map_err(|e| map_sql_error(e, &denied_reason))?;
            let (json_val, cell_bytes) = sql_value_ref_to_json(val_ref);
            estimated_bytes = estimated_bytes.saturating_add(cell_bytes);
            if estimated_bytes > SQL_MAX_RESULT_BYTES {
                return Err(HarnessError::InvalidArgument(format!(
                    "SQL result exceeded maximum byte limit of {SQL_MAX_RESULT_BYTES} bytes"
                )));
            }
            cells.push(json_val);
        }
        out_rows.push(cells);
    }

    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let row_count = out_rows.len();
    let result = SqlQueryResult {
        columns,
        rows: out_rows,
        row_count,
        elapsed_us,
    };
    Ok((result, telemetry.snapshot()))
}

// ============================================================================
// Strict Read-Only Authorizer & Value Codecs
// ============================================================================

fn authorize_action(
    ctx: &AuthContext<'_>,
    denied_reason: &Arc<Mutex<Option<String>>>,
) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Read { table_name, .. } => {
            let lower = table_name.to_ascii_lowercase();
            if lower.starts_with("sqlite_") || lower.starts_with("pragma_") {
                record_denial(
                    denied_reason,
                    format!("reading internal table '{table_name}' is not permitted"),
                );
                return Authorization::Deny;
            }
            match ctx.database_name {
                // CTEs and ephemeral derived tables carry `database_name == None` in SQLite;
                // their inner queries are still authorized against real tables below.
                None => Authorization::Allow,
                Some("main") if is_allowed_read_table(table_name) => Authorization::Allow,
                Some(_) => {
                    record_denial(
                        denied_reason,
                        format!("reading table '{table_name}' is not permitted"),
                    );
                    Authorization::Deny
                }
            }
        }
        AuthAction::Function { function_name } => {
            if is_disallowed_function(function_name) {
                record_denial(
                    denied_reason,
                    format!("function '{function_name}' is not permitted"),
                );
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        other => {
            record_denial(denied_reason, describe_denied_action(other));
            Authorization::Deny
        }
    }
}

fn record_denial(slot: &Arc<Mutex<Option<String>>>, reason: String) {
    let mut guard = slot.lock();
    if guard.is_none() {
        *guard = Some(reason);
    }
}

fn is_allowed_read_table(table_name: &str) -> bool {
    matches!(
        table_name,
        "sessions"
            | "branches"
            | "steps"
            | "tool_effects"
            | "memories"
            | "checkpoints"
            | "kv_state"
            | "json_each"
            | "json_tree"
    )
}

fn is_disallowed_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "load_extension"
            | "sqlite_load_extension"
            | "fts3_tokenizer"
            | "edit"
            | "readfile"
            | "writefile"
            | "sqlar_compress"
            | "sqlar_uncompress"
    )
}

fn describe_denied_action(action: AuthAction<'_>) -> String {
    match action {
        AuthAction::Insert { table_name } => format!("INSERT on '{table_name}'"),
        AuthAction::Update {
            table_name,
            column_name,
        } => format!("UPDATE '{table_name}.{column_name}'"),
        AuthAction::Delete { table_name } => format!("DELETE from '{table_name}'"),
        AuthAction::CreateTable { table_name } | AuthAction::CreateTempTable { table_name } => {
            format!("CREATE TABLE '{table_name}'")
        }
        AuthAction::DropTable { table_name } | AuthAction::DropTempTable { table_name } => {
            format!("DROP TABLE '{table_name}'")
        }
        AuthAction::CreateIndex { table_name, .. }
        | AuthAction::CreateTempIndex { table_name, .. } => {
            format!("CREATE INDEX on '{table_name}'")
        }
        AuthAction::DropIndex { index_name, .. }
        | AuthAction::DropTempIndex { index_name, .. } => {
            format!("DROP INDEX '{index_name}'")
        }
        AuthAction::CreateView { view_name } | AuthAction::CreateTempView { view_name } => {
            format!("CREATE VIEW '{view_name}'")
        }
        AuthAction::DropView { view_name } | AuthAction::DropTempView { view_name } => {
            format!("DROP VIEW '{view_name}'")
        }
        AuthAction::CreateTrigger { trigger_name, .. }
        | AuthAction::CreateTempTrigger { trigger_name, .. } => {
            format!("CREATE TRIGGER '{trigger_name}'")
        }
        AuthAction::DropTrigger { trigger_name, .. }
        | AuthAction::DropTempTrigger { trigger_name, .. } => {
            format!("DROP TRIGGER '{trigger_name}'")
        }
        AuthAction::CreateVtable { table_name, .. } => {
            format!("CREATE VIRTUAL TABLE '{table_name}'")
        }
        AuthAction::DropVtable { table_name, .. } => format!("DROP VIRTUAL TABLE '{table_name}'"),
        AuthAction::Pragma { pragma_name, .. } => format!("PRAGMA '{pragma_name}'"),
        AuthAction::Attach { filename } => format!("ATTACH DATABASE '{filename}'"),
        AuthAction::Detach { database_name } => format!("DETACH DATABASE '{database_name}'"),
        AuthAction::AlterTable { table_name, .. } => format!("ALTER TABLE '{table_name}'"),
        AuthAction::Reindex { index_name } => format!("REINDEX '{index_name}'"),
        AuthAction::Analyze { table_name } => format!("ANALYZE '{table_name}'"),
        AuthAction::Transaction { operation } => format!("TRANSACTION {operation:?}"),
        AuthAction::Savepoint {
            operation,
            savepoint_name,
        } => format!("SAVEPOINT {operation:?} '{savepoint_name}'"),
        AuthAction::Unknown { code, .. } => format!("disallowed SQLite action code {code}"),
        _ => "disallowed SQLite action".to_string(),
    }
}

fn is_forbidden_leading_verb(verb_upper: &str) -> bool {
    matches!(
        verb_upper,
        "INSERT"
            | "UPDATE"
            | "DELETE"
            | "REPLACE"
            | "CREATE"
            | "DROP"
            | "ALTER"
            | "ATTACH"
            | "DETACH"
            | "PRAGMA"
            | "VACUUM"
            | "BEGIN"
            | "COMMIT"
            | "END"
            | "ROLLBACK"
            | "SAVEPOINT"
            | "RELEASE"
            | "REINDEX"
            | "ANALYZE"
    )
}

/// Extracts the first ASCII SQL keyword (uppercased) after skipping leading
/// whitespace, `-- ...` line comments, and `/* ... */` block comments.
fn leading_sql_keyword(sql: &str) -> Option<String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                return None;
            }
        } else {
            break;
        }
    }
    let start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        i += 1;
    }
    if i > start {
        Some(sql[start..i].to_ascii_uppercase())
    } else {
        None
    }
}

fn map_sql_error(err: RusqliteError, denied_reason: &Arc<Mutex<Option<String>>>) -> HarnessError {
    if let Some(reason) = denied_reason.lock().clone() {
        return HarnessError::SqlAuthorizerDenied(reason);
    }
    match err {
        RusqliteError::SqliteFailure(code, msg) => match code.code {
            ErrorCode::AuthorizationForStatementDenied => HarnessError::SqlAuthorizerDenied(
                msg.unwrap_or_else(|| "SQL statement denied by read-only authorizer".into()),
            ),
            ErrorCode::OperationInterrupted => HarnessError::SqlTimeout(
                msg.unwrap_or_else(|| "SQL query exceeded execution deadline".into()),
            ),
            _ => {
                let text = msg.unwrap_or_else(|| code.to_string());
                if is_readonly_vtab_refusal(&text) {
                    HarnessError::SqlAuthorizerDenied(text)
                } else {
                    HarnessError::SqlError(text)
                }
            }
        },
        RusqliteError::SqlInputError {
            error, msg, offset, ..
        } => {
            if error.code == ErrorCode::AuthorizationForStatementDenied
                || is_readonly_vtab_refusal(&msg)
            {
                HarnessError::SqlAuthorizerDenied(msg)
            } else {
                HarnessError::SqlError(format!("{msg} (at byte offset {offset})"))
            }
        }
        RusqliteError::InvalidParameterCount(expected, got) => HarnessError::InvalidArgument(
            format!("SQL parameter count mismatch: expected {expected}, got {got}"),
        ),
        RusqliteError::InvalidParameterName(name) => {
            HarnessError::InvalidArgument(format!("invalid SQL parameter '{name}'"))
        }
        other => HarnessError::SqlError(other.to_string()),
    }
}

fn is_readonly_vtab_refusal(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("may not be modified")
        || lower.contains("eponymous-only")
        || lower.contains("virtual tables may not be altered")
}

fn json_param_to_sql_value(val: &Value) -> Result<SqlValue> {
    match val {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(b) => Ok(SqlValue::Integer(if *b { 1 } else { 0 })),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(SqlValue::Integer(i))
                } else {
                    Ok(SqlValue::Real(u as f64))
                }
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(HarnessError::InvalidArgument(
                        "SQL parameter float must be finite".into(),
                    ));
                }
                Ok(SqlValue::Real(f))
            } else {
                Err(HarnessError::InvalidArgument(
                    "unsupported JSON numeric SQL parameter".into(),
                ))
            }
        }
        Value::String(s) => Ok(SqlValue::Text(s.clone())),
        Value::Array(_) | Value::Object(_) => Ok(SqlValue::Text(serde_json::to_string(val)?)),
    }
}

fn sql_value_ref_to_json(val: ValueRef<'_>) -> (Value, usize) {
    match val {
        ValueRef::Null => (Value::Null, 8),
        ValueRef::Integer(i) => (Value::Number(serde_json::Number::from(i)), 24),
        ValueRef::Real(f) => match serde_json::Number::from_f64(f) {
            Some(n) => (Value::Number(n), 24),
            None => (Value::Null, 8),
        },
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => (Value::String(s.to_owned()), s.len() + 4),
            Err(_) => {
                let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                let len = encoded.len() + 4;
                (Value::String(encoded), len)
            }
        },
        ValueRef::Blob(bytes) => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            let len = encoded.len() + 4;
            (Value::String(encoded), len)
        }
    }
}

fn u64_to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn opt_metadata_json(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        serde_json::to_string(value).ok()
    }
}

fn sqlite_interrupted_err() -> RusqliteError {
    RusqliteError::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
        Some("SQL query exceeded execution deadline".into()),
    )
}

fn sqlite_module_err(msg: impl Into<String>) -> RusqliteError {
    RusqliteError::ModuleError(msg.into())
}

// ============================================================================
// 7 Multi-Tenant-Scoped Virtual Table Definitions
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VirtualTableKind {
    Sessions,
    Branches,
    Steps,
    ToolEffects,
    Memories,
    Checkpoints,
    KvState,
}

impl VirtualTableKind {
    const ALL: [VirtualTableKind; 7] = [
        VirtualTableKind::Sessions,
        VirtualTableKind::Branches,
        VirtualTableKind::Steps,
        VirtualTableKind::ToolEffects,
        VirtualTableKind::Memories,
        VirtualTableKind::Checkpoints,
        VirtualTableKind::KvState,
    ];

    const fn name(self) -> &'static str {
        match self {
            VirtualTableKind::Sessions => "sessions",
            VirtualTableKind::Branches => "branches",
            VirtualTableKind::Steps => "steps",
            VirtualTableKind::ToolEffects => "tool_effects",
            VirtualTableKind::Memories => "memories",
            VirtualTableKind::Checkpoints => "checkpoints",
            VirtualTableKind::KvState => "kv_state",
        }
    }

    const fn schema_ddl(self) -> &'static str {
        match self {
            VirtualTableKind::Sessions => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    title TEXT, \
                    default_branch TEXT, \
                    created_at_ms INTEGER, \
                    updated_at_ms INTEGER, \
                    metadata_json TEXT\
                )"
            }
            VirtualTableKind::Branches => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    parent_branch TEXT, \
                    generation INTEGER, \
                    head_root TEXT, \
                    created_at_ms INTEGER, \
                    updated_at_ms INTEGER, \
                    metadata_json TEXT\
                )"
            }
            VirtualTableKind::Steps => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    ordinal INTEGER, \
                    step_id TEXT, \
                    parent_step_id TEXT, \
                    role TEXT, \
                    status TEXT, \
                    content TEXT, \
                    input_tokens INTEGER, \
                    output_tokens INTEGER, \
                    cached_tokens INTEGER, \
                    cost_micro_usd INTEGER, \
                    content_hash TEXT, \
                    chain_digest TEXT, \
                    created_at_ms INTEGER, \
                    structured_payload_json TEXT\
                )"
            }
            VirtualTableKind::ToolEffects => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    call_id TEXT, \
                    tool_name TEXT, \
                    args_hash TEXT, \
                    idempotency_key TEXT, \
                    state_kind TEXT, \
                    output_json TEXT, \
                    error_text TEXT, \
                    created_at_ms INTEGER\
                )"
            }
            VirtualTableKind::Memories => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    memory_id TEXT, \
                    namespace TEXT, \
                    text TEXT, \
                    has_embedding INTEGER, \
                    metadata_json TEXT, \
                    created_at_ms INTEGER\
                )"
            }
            VirtualTableKind::Checkpoints => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    checkpoint_id TEXT, \
                    parent_checkpoint_id TEXT, \
                    step_ordinal INTEGER, \
                    created_at_ms INTEGER, \
                    metadata_json TEXT\
                )"
            }
            VirtualTableKind::KvState => {
                "CREATE TABLE x(\
                    session_id TEXT, \
                    branch TEXT, \
                    key TEXT, \
                    value_json TEXT\
                )"
            }
        }
    }

    const fn has_branch_column(self) -> bool {
        !matches!(self, VirtualTableKind::Sessions)
    }

    /// Column index of the table's local string primary key (if any) for point-lookup pushdown.
    const fn local_key_column(self) -> Option<c_int> {
        match self {
            VirtualTableKind::Sessions | VirtualTableKind::Branches => None,
            VirtualTableKind::Steps => Some(3),       // step_id
            VirtualTableKind::ToolEffects => Some(2), // call_id
            VirtualTableKind::Memories => Some(2),    // memory_id
            VirtualTableKind::Checkpoints => Some(2), // checkpoint_id
            VirtualTableKind::KvState => Some(2),     // key
        }
    }
}

struct TableAux {
    engine: Arc<TofuEngine>,
    scope: Scope,
    table: VirtualTableKind,
    deadline: Instant,
    telemetry: Arc<SqlScanTelemetry>,
}

// ============================================================================
// Strongly Typed Row Representations
// ============================================================================

struct SessionRow {
    session_id: String,
    title: String,
    default_branch: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    metadata_json: Option<String>,
}

struct BranchRow {
    session_id: String,
    branch: String,
    parent_branch: Option<String>,
    generation: i64,
    head_root: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
    metadata_json: Option<String>,
}

struct StepRow {
    session_id: String,
    branch: String,
    ordinal: i64,
    step_id: String,
    parent_step_id: Option<String>,
    role: &'static str,
    status: &'static str,
    content: String,
    input_tokens: i64,
    output_tokens: i64,
    cached_tokens: i64,
    cost_micro_usd: i64,
    content_hash: String,
    chain_digest: String,
    created_at_ms: i64,
    structured_payload_json: Option<String>,
}

struct ToolEffectRow {
    session_id: String,
    branch: String,
    call_id: String,
    tool_name: String,
    args_hash: String,
    idempotency_key: Option<String>,
    state_kind: &'static str,
    output_json: Option<String>,
    error_text: Option<String>,
    created_at_ms: Option<i64>,
}

struct MemoryRow {
    session_id: String,
    branch: String,
    memory_id: String,
    namespace: String,
    text: String,
    has_embedding: i64,
    metadata_json: Option<String>,
    created_at_ms: i64,
}

struct CheckpointRow {
    session_id: String,
    branch: String,
    checkpoint_id: String,
    parent_checkpoint_id: Option<String>,
    step_ordinal: Option<i64>,
    created_at_ms: i64,
    metadata_json: Option<String>,
}

struct KvStateRow {
    session_id: String,
    branch: String,
    key: String,
    value_json: String,
}

enum TableRow {
    Session(SessionRow),
    Branch(BranchRow),
    Step(StepRow),
    ToolEffect(ToolEffectRow),
    Memory(MemoryRow),
    Checkpoint(CheckpointRow),
    KvState(KvStateRow),
}

// ============================================================================
// Predicate Pushdown Filter Plan & Branch Target Queue
// ============================================================================

#[derive(Default)]
struct ParsedFilter {
    /// Set when constraints contradict (e.g. `session_id = NULL`, `session_id = 'a' AND session_id = 'b'`,
    /// or `ordinal < 0`), guaranteeing 0 rows with 0 storage reads!
    impossible: bool,
    session_id: Option<String>,
    branch: Option<String>,
    local_key: Option<String>,
    ordinal_eq: Option<u64>,
    ordinal_min: u64,
    ordinal_max_excl: Option<u64>,
}

impl ParsedFilter {
    fn from_args(idx_str: Option<&str>, args: &Values<'_>) -> Self {
        let mut parsed = Self::default();
        let Some(plan) = idx_str else {
            return parsed;
        };
        for (tag, val) in plan.bytes().zip(args.iter()) {
            match tag {
                b'S' => apply_text_eq(&mut parsed.session_id, &mut parsed.impossible, val),
                b'B' => apply_text_eq(&mut parsed.branch, &mut parsed.impossible, val),
                b'K' => apply_text_eq(&mut parsed.local_key, &mut parsed.impossible, val),
                b'=' => match val {
                    ValueRef::Null => parsed.impossible = true,
                    ValueRef::Integer(n) => match u64::try_from(n) {
                        Ok(ord) => {
                            if let Some(prev) = parsed.ordinal_eq {
                                if prev != ord {
                                    parsed.impossible = true;
                                }
                            } else {
                                parsed.ordinal_eq = Some(ord);
                            }
                        }
                        Err(_) => parsed.impossible = true,
                    },
                    _ => {}
                },
                b'[' => match val {
                    ValueRef::Null => parsed.impossible = true,
                    ValueRef::Integer(n) => {
                        if let Ok(ord) = u64::try_from(n) {
                            parsed.ordinal_min = parsed.ordinal_min.max(ord);
                        }
                    }
                    _ => {}
                },
                b'(' => match val {
                    ValueRef::Null => parsed.impossible = true,
                    ValueRef::Integer(n) if n >= 0 => match (n as u64).checked_add(1) {
                        Some(next) => parsed.ordinal_min = parsed.ordinal_min.max(next),
                        None => parsed.impossible = true,
                    },
                    _ => {}
                },
                b']' => match val {
                    ValueRef::Null => parsed.impossible = true,
                    ValueRef::Integer(n) => match u64::try_from(n) {
                        Ok(ord) => {
                            if let Some(excl) = ord.checked_add(1) {
                                parsed.ordinal_max_excl = Some(
                                    parsed.ordinal_max_excl.map_or(excl, |cur| cur.min(excl)),
                                );
                            }
                        }
                        Err(_) => parsed.impossible = true,
                    },
                    _ => {}
                },
                b')' => match val {
                    ValueRef::Null => parsed.impossible = true,
                    ValueRef::Integer(n) => match u64::try_from(n) {
                        Ok(ord) => {
                            parsed.ordinal_max_excl =
                                Some(parsed.ordinal_max_excl.map_or(ord, |cur| cur.min(ord)));
                        }
                        Err(_) => parsed.impossible = true,
                    },
                    _ => {}
                },
                _ => {}
            }
            if parsed.impossible {
                break;
            }
        }
        if let Some(eq) = parsed.ordinal_eq {
            if eq < parsed.ordinal_min || parsed.ordinal_max_excl.is_some_and(|hi| eq >= hi) {
                parsed.impossible = true;
            }
        }
        if parsed
            .ordinal_max_excl
            .is_some_and(|hi| parsed.ordinal_min >= hi)
        {
            parsed.impossible = true;
        }
        parsed
    }
}

fn apply_text_eq(slot: &mut Option<String>, impossible: &mut bool, val: ValueRef<'_>) {
    match val {
        ValueRef::Null => {
            *impossible = true;
        }
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => {
                if let Some(prev) = slot.as_deref() {
                    if prev != s {
                        *impossible = true;
                    }
                } else {
                    *slot = Some(s.to_owned());
                }
            }
            Err(_) => {
                *impossible = true;
            }
        },
        // For non-text values (e.g. integer coerced against TEXT column), leave
        // the filter unnarrowed because `omit = false` guarantees SQLite evaluates
        // exact type-affinity equality on the returned rows.
        _ => {}
    }
}

struct BranchTarget {
    session_id: String,
    branch: String,
    physical_name: String,
}

// ============================================================================
// Eponymous-Only Virtual Table & Lazy Branch-Streaming Cursor
// ============================================================================

/// SQLite virtual table backing one of the 7 `HarnessDb` analytical tables.
///
/// Layout invariant required by `rusqlite::vtab::VTab`: `#[repr(C)]` with
/// `base: sqlite3_vtab` as the very first field.
#[repr(C)]
struct HarnessVTab {
    base: sqlite3_vtab,
    engine: Arc<TofuEngine>,
    scope: Scope,
    table: VirtualTableKind,
    deadline: Instant,
    telemetry: Arc<SqlScanTelemetry>,
}

/// Cursor over a [`HarnessVTab`] streaming rows branch-by-branch lazily.
///
/// Layout invariant required by `rusqlite::vtab::VTabCursor`: `#[repr(C)]` with
/// `base: sqlite3_vtab_cursor` as the very first field.
#[repr(C)]
struct HarnessVTabCursor {
    base: sqlite3_vtab_cursor,
    engine: Arc<TofuEngine>,
    scope: Scope,
    table: VirtualTableKind,
    deadline: Instant,
    telemetry: Arc<SqlScanTelemetry>,
    active_filter: ParsedFilter,
    pending_branches: VecDeque<BranchTarget>,
    current_rows: Vec<TableRow>,
    row_idx: usize,
    rowid: i64,
}

impl HarnessVTab {
    fn plan_best_index(&self, info: &mut IndexInfo) {
        let mut plan = String::new();
        let mut next_argv: c_int = 1;
        let mut has_session = false;
        let mut has_branch = false;
        let mut has_local_key = false;
        let mut has_ord_eq = false;
        let mut has_ord_range = false;

        let local_key_col = self.table.local_key_column();
        let has_branch_col = self.table.has_branch_column();

        for (constraint, mut usage) in info.constraints_and_usages() {
            if !constraint.is_usable() {
                continue;
            }
            let col = constraint.column();
            let op = constraint.operator();

            let tag = if col == 0 && op == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ {
                has_session = true;
                Some('S')
            } else if has_branch_col
                && col == 1
                && op == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                has_branch = true;
                Some('B')
            } else if local_key_col == Some(col)
                && op == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                has_local_key = true;
                Some('K')
            } else if self.table == VirtualTableKind::Steps && col == 2 {
                match op {
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ => {
                        has_ord_eq = true;
                        Some('=')
                    }
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GE => {
                        has_ord_range = true;
                        Some('[')
                    }
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GT => {
                        has_ord_range = true;
                        Some('(')
                    }
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LE => {
                        has_ord_range = true;
                        Some(']')
                    }
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LT => {
                        has_ord_range = true;
                        Some(')')
                    }
                    _ => None,
                }
            } else {
                None
            };

            if let Some(ch) = tag {
                usage.set_argv_index(next_argv);
                // Keep `omit = false` so SQLite always enforces exact SQLite type-affinity
                // and collation semantics even for exotic non-text / numeric coercions.
                usage.set_omit(false);
                next_argv += 1;
                plan.push(ch);
            }
        }

        // Encode whether `branches.updated_at_ms` (column 6) is referenced in idx_num
        // so queries not projecting `updated_at_ms` skip opening per-branch snapshots!
        let idx_num = if self.table == VirtualTableKind::Branches {
            if (info.col_used() & (1u64 << 6)) != 0 {
                1
            } else {
                0
            }
        } else {
            0
        };
        info.set_idx_num(idx_num);

        if !plan.is_empty() {
            info.set_idx_str(&plan);
        }

        let (cost, rows, unique) = match self.table {
            VirtualTableKind::Sessions => {
                if has_session {
                    (2.0, 1, true)
                } else {
                    (1_000.0, 100, false)
                }
            }
            VirtualTableKind::Branches => match (has_session, has_branch) {
                (true, true) => (2.0, 1, true),
                (true, false) => (50.0, 10, false),
                (false, true) => (500.0, 50, false),
                (false, false) => (5_000.0, 500, false),
            },
            _ => match (has_session, has_branch) {
                (true, true) if has_local_key || has_ord_eq => (2.0, 1, true),
                (true, true) if has_ord_range => (20.0, 20, false),
                (true, true) => (100.0, 100, false),
                (true, false) => (10_000.0, 1_000, false),
                (false, true) => (50_000.0, 5_000, false),
                (false, false) => (1_000_000.0, 100_000, false),
            },
        };
        info.set_estimated_cost(cost);
        info.set_estimated_rows(rows);
        if unique {
            info.set_idx_flags(IndexFlags::SQLITE_INDEX_SCAN_UNIQUE);
        }
    }
}

impl HarnessVTabCursor {
    fn check_deadline(&self) -> rusqlite::Result<()> {
        if Instant::now() >= self.deadline {
            Err(sqlite_interrupted_err())
        } else {
            Ok(())
        }
    }

    fn reset_and_filter(
        &mut self,
        idx_num: c_int,
        idx_str: Option<&str>,
        args: &Values<'_>,
    ) -> rusqlite::Result<()> {
        self.pending_branches.clear();
        self.current_rows.clear();
        self.row_idx = 0;
        self.rowid = 0;
        self.active_filter = ParsedFilter::from_args(idx_str, args);

        if self.active_filter.impossible {
            return Ok(());
        }
        self.check_deadline()?;

        match self.table {
            VirtualTableKind::Sessions => {
                self.current_rows = self.load_sessions()?;
                if !self.current_rows.is_empty() {
                    self.rowid = 1;
                }
            }
            VirtualTableKind::Branches => {
                let need_updated_at = idx_num != 0;
                self.current_rows = self.load_branches(need_updated_at)?;
                if !self.current_rows.is_empty() {
                    self.rowid = 1;
                }
            }
            _ => {
                self.pending_branches = self.resolve_branch_targets()?;
                self.load_next_nonempty_branch()?;
                if !self.current_rows.is_empty() {
                    self.rowid = 1;
                }
            }
        }
        Ok(())
    }

    fn step_next(&mut self) -> rusqlite::Result<()> {
        if self.row_idx + 1 < self.current_rows.len() {
            self.row_idx += 1;
            self.rowid += 1;
            return Ok(());
        }
        self.current_rows.clear();
        self.row_idx = 0;
        if !self.pending_branches.is_empty() {
            self.load_next_nonempty_branch()?;
            if !self.current_rows.is_empty() {
                self.rowid += 1;
            }
        }
        Ok(())
    }

    fn is_eof(&self) -> bool {
        self.row_idx >= self.current_rows.len()
    }

    fn read_column(&self, ctx: &mut Context, col: c_int) -> rusqlite::Result<()> {
        let Some(row) = self.current_rows.get(self.row_idx) else {
            return Err(sqlite_module_err("cursor read past EOF"));
        };
        match row {
            TableRow::Session(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.title),
                2 => ctx.set_result(&r.default_branch),
                3 => ctx.set_result(&r.created_at_ms),
                4 => ctx.set_result(&r.updated_at_ms),
                5 => ctx.set_result(&r.metadata_json),
                _ => Err(sqlite_module_err(format!("invalid sessions column {col}"))),
            },
            TableRow::Branch(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.parent_branch),
                3 => ctx.set_result(&r.generation),
                4 => ctx.set_result(&r.head_root),
                5 => ctx.set_result(&r.created_at_ms),
                6 => ctx.set_result(&r.updated_at_ms),
                7 => ctx.set_result(&r.metadata_json),
                _ => Err(sqlite_module_err(format!("invalid branches column {col}"))),
            },
            TableRow::Step(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.ordinal),
                3 => ctx.set_result(&r.step_id),
                4 => ctx.set_result(&r.parent_step_id),
                5 => ctx.set_result(&r.role),
                6 => ctx.set_result(&r.status),
                7 => ctx.set_result(&r.content),
                8 => ctx.set_result(&r.input_tokens),
                9 => ctx.set_result(&r.output_tokens),
                10 => ctx.set_result(&r.cached_tokens),
                11 => ctx.set_result(&r.cost_micro_usd),
                12 => ctx.set_result(&r.content_hash),
                13 => ctx.set_result(&r.chain_digest),
                14 => ctx.set_result(&r.created_at_ms),
                15 => ctx.set_result(&r.structured_payload_json),
                _ => Err(sqlite_module_err(format!("invalid steps column {col}"))),
            },
            TableRow::ToolEffect(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.call_id),
                3 => ctx.set_result(&r.tool_name),
                4 => ctx.set_result(&r.args_hash),
                5 => ctx.set_result(&r.idempotency_key),
                6 => ctx.set_result(&r.state_kind),
                7 => ctx.set_result(&r.output_json),
                8 => ctx.set_result(&r.error_text),
                9 => ctx.set_result(&r.created_at_ms),
                _ => Err(sqlite_module_err(format!(
                    "invalid tool_effects column {col}"
                ))),
            },
            TableRow::Memory(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.memory_id),
                3 => ctx.set_result(&r.namespace),
                4 => ctx.set_result(&r.text),
                5 => ctx.set_result(&r.has_embedding),
                6 => ctx.set_result(&r.metadata_json),
                7 => ctx.set_result(&r.created_at_ms),
                _ => Err(sqlite_module_err(format!("invalid memories column {col}"))),
            },
            TableRow::Checkpoint(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.checkpoint_id),
                3 => ctx.set_result(&r.parent_checkpoint_id),
                4 => ctx.set_result(&r.step_ordinal),
                5 => ctx.set_result(&r.created_at_ms),
                6 => ctx.set_result(&r.metadata_json),
                _ => Err(sqlite_module_err(format!(
                    "invalid checkpoints column {col}"
                ))),
            },
            TableRow::KvState(r) => match col {
                0 => ctx.set_result(&r.session_id),
                1 => ctx.set_result(&r.branch),
                2 => ctx.set_result(&r.key),
                3 => ctx.set_result(&r.value_json),
                _ => Err(sqlite_module_err(format!("invalid kv_state column {col}"))),
            },
        }
    }

    fn load_sessions(&self) -> rusqlite::Result<Vec<TableRow>> {
        self.telemetry.catalog_reads.fetch_add(1, Ordering::Relaxed);
        let snap = self
            .engine
            .begin_read(&self.scope, MAIN_BRANCH)
            .map_err(|e| sqlite_module_err(e.to_string()))?;

        if let Some(ref sid) = self.active_filter.session_id {
            if validate_session_id(sid).is_err() {
                return Ok(Vec::new());
            }
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&catalog_session_key(sid))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let s: Session = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt session record: {e}")))?;
            return Ok(vec![TableRow::Session(session_to_row(s))]);
        }

        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = snap
            .scan_prefix(CAT_SESSION_PREFIX)
            .map_err(|e| sqlite_module_err(e.to_string()))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (_, raw) in raw_rows {
            let s: Session = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt session record: {e}")))?;
            out.push(TableRow::Session(session_to_row(s)));
        }
        Ok(out)
    }

    fn load_branches(&self, need_updated_at: bool) -> rusqlite::Result<Vec<TableRow>> {
        self.telemetry.catalog_reads.fetch_add(1, Ordering::Relaxed);
        let cat_snap = self
            .engine
            .begin_read(&self.scope, MAIN_BRANCH)
            .map_err(|e| sqlite_module_err(e.to_string()))?;

        let matched_infos: Vec<(String, String, tofu_engine::BranchInfo)> = match (
            self.active_filter.session_id.as_deref(),
            self.active_filter.branch.as_deref(),
        ) {
            (Some(sid), Some(bname)) => {
                if validate_session_id(sid).is_err() || validate_branch_name(bname).is_err() {
                    return Ok(Vec::new());
                }
                self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
                let phys = physical_branch_name(sid, bname);
                match self.engine.get_branch(&self.scope, &phys) {
                    Ok(info) => vec![(sid.to_owned(), bname.to_owned(), info)],
                    Err(EngineError::BranchNotFound { .. } | EngineError::InvalidArgument(_)) => {
                        Vec::new()
                    }
                    Err(e) => return Err(sqlite_module_err(e.to_string())),
                }
            }
            (sid_filter, branch_filter) => {
                self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
                let mut list: Vec<(String, String, tofu_engine::BranchInfo)> = self
                    .engine
                    .list_branches(&self.scope)
                    .map_err(|e| sqlite_module_err(e.to_string()))?
                    .into_iter()
                    .filter_map(|info| {
                        let (sid, bname) = parse_physical_branch_name(&info.name)?;
                        if let Some(f_sid) = sid_filter {
                            if sid != f_sid {
                                return None;
                            }
                        }
                        if let Some(f_br) = branch_filter {
                            if bname != f_br {
                                return None;
                            }
                        }
                        Some((sid.to_owned(), bname.to_owned(), info))
                    })
                    .collect();
                list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                list
            }
        };

        let mut session_created_cache: HashMap<String, u64> = HashMap::new();
        let mut out = Vec::with_capacity(matched_infos.len());

        for (sid, bname, info) in matched_infos {
            self.check_deadline()?;
            let catalog_meta = match cat_snap
                .get(&catalog_branch_meta_key(&sid, &bname))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            {
                Some(raw) => Some(
                    serde_json::from_slice::<BranchCatalogMeta>(&raw)
                        .map_err(|e| sqlite_module_err(format!("corrupt branch meta: {e}")))?,
                ),
                None => None,
            };

            let (metadata_json, created_at_ms_u64) = match catalog_meta {
                Some(meta) => (opt_metadata_json(&meta.metadata), meta.created_at_ms),
                None => {
                    let fallback_ts = if let Some(&cached) = session_created_cache.get(&sid) {
                        cached
                    } else {
                        let ts = cat_snap
                            .get(&catalog_session_key(&sid))
                            .map_err(|e| sqlite_module_err(e.to_string()))?
                            .and_then(|raw| serde_json::from_slice::<Session>(&raw).ok())
                            .map_or(0, |s| s.created_at_ms);
                        session_created_cache.insert(sid.clone(), ts);
                        ts
                    };
                    (None, fallback_ts)
                }
            };

            let mut updated_at_ms_u64 = created_at_ms_u64;
            if need_updated_at {
                if let Ok(bsnap) = self.engine.begin_read(&self.scope, &info.name) {
                    if let Ok(head) = read_branch_head_snap(&bsnap) {
                        if let Some(last_ord) = head.last_ordinal {
                            if let Ok(Some(raw)) = bsnap.get(&step_key(last_ord)) {
                                if let Ok(step) = serde_json::from_slice::<StepNode>(&raw) {
                                    updated_at_ms_u64 = updated_at_ms_u64.max(step.created_at_ms);
                                }
                            }
                        }
                        if let Some(ref cp_id) = head.latest_checkpoint_id {
                            if let Ok(Some(raw)) = bsnap.get(&cp_rec_key(cp_id)) {
                                if let Ok(cp) = serde_json::from_slice::<CheckpointRecord>(&raw) {
                                    updated_at_ms_u64 = updated_at_ms_u64.max(cp.created_at_ms);
                                }
                            }
                        }
                    }
                }
            }

            let parent_branch = info
                .parent_branch
                .as_deref()
                .and_then(parse_physical_branch_name)
                .map(|(_, b)| b.to_owned());
            let head_root = info.root_block_id.map(|r| r.to_hex());

            out.push(TableRow::Branch(BranchRow {
                session_id: sid,
                branch: bname,
                parent_branch,
                generation: u64_to_i64(info.generation),
                head_root,
                created_at_ms: u64_to_i64(created_at_ms_u64),
                updated_at_ms: u64_to_i64(updated_at_ms_u64),
                metadata_json,
            }));
        }

        Ok(out)
    }

    fn resolve_branch_targets(&self) -> rusqlite::Result<VecDeque<BranchTarget>> {
        // Exact `(session_id, branch)` pushdown: bypass `list_branches` completely
        // and target ONLY the single requested COW B+Tree!
        if let (Some(ref sid), Some(ref bname)) =
            (&self.active_filter.session_id, &self.active_filter.branch)
        {
            if validate_session_id(sid).is_err() || validate_branch_name(bname).is_err() {
                return Ok(VecDeque::new());
            }
            let mut q = VecDeque::with_capacity(1);
            q.push_back(BranchTarget {
                session_id: sid.clone(),
                branch: bname.clone(),
                physical_name: physical_branch_name(sid, bname),
            });
            return Ok(q);
        }

        let sid_filter = self.active_filter.session_id.as_deref();
        let branch_filter = self.active_filter.branch.as_deref();
        let mut targets: Vec<BranchTarget> = self
            .engine
            .list_branches(&self.scope)
            .map_err(|e| sqlite_module_err(e.to_string()))?
            .into_iter()
            .filter_map(|info| {
                let (sid, bname) = parse_physical_branch_name(&info.name)?;
                if let Some(f_sid) = sid_filter {
                    if sid != f_sid {
                        return None;
                    }
                }
                if let Some(f_br) = branch_filter {
                    if bname != f_br {
                        return None;
                    }
                }
                Some(BranchTarget {
                    session_id: sid.to_owned(),
                    branch: bname.to_owned(),
                    physical_name: info.name,
                })
            })
            .collect();
        targets.sort_by(|a, b| {
            a.session_id
                .cmp(&b.session_id)
                .then_with(|| a.branch.cmp(&b.branch))
        });
        Ok(VecDeque::from(targets))
    }

    fn load_next_nonempty_branch(&mut self) -> rusqlite::Result<()> {
        while let Some(target) = self.pending_branches.pop_front() {
            self.check_deadline()?;
            let rows = self.load_branch_table_rows(&target)?;
            if !rows.is_empty() {
                self.current_rows = rows;
                self.row_idx = 0;
                return Ok(());
            }
        }
        Ok(())
    }

    fn load_branch_table_rows(&self, target: &BranchTarget) -> rusqlite::Result<Vec<TableRow>> {
        let snap = match self.engine.begin_read(&self.scope, &target.physical_name) {
            Ok(snap) => snap,
            Err(EngineError::BranchNotFound { .. } | EngineError::InvalidArgument(_)) => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(sqlite_module_err(e.to_string())),
        };
        self.telemetry
            .branches_opened
            .fetch_add(1, Ordering::Relaxed);

        match self.table {
            VirtualTableKind::Steps => self.load_steps_for_branch(&snap, target),
            VirtualTableKind::ToolEffects => self.load_tool_effects_for_branch(&snap, target),
            VirtualTableKind::Memories => self.load_memories_for_branch(&snap, target),
            VirtualTableKind::Checkpoints => self.load_checkpoints_for_branch(&snap, target),
            VirtualTableKind::KvState => self.load_kv_state_for_branch(&snap, target),
            VirtualTableKind::Sessions | VirtualTableKind::Branches => Ok(Vec::new()),
        }
    }

    fn load_steps_for_branch(
        &self,
        snap: &tofu_engine::ReadSnapshot,
        target: &BranchTarget,
    ) -> rusqlite::Result<Vec<TableRow>> {
        // Point lookup pushdown on `step_id = ?`.
        if let Some(ref step_id) = self.active_filter.local_key {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(ord_bytes) = snap
                .get(&step_id_key(step_id))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let ordinal = decode_u64_be(&ord_bytes, "step_id ordinal")
                .map_err(|e| sqlite_module_err(e.to_string()))?;
            if let Some(eq) = self.active_filter.ordinal_eq {
                if ordinal != eq {
                    return Ok(Vec::new());
                }
            }
            if ordinal < self.active_filter.ordinal_min
                || self
                    .active_filter
                    .ordinal_max_excl
                    .is_some_and(|hi| ordinal >= hi)
            {
                return Ok(Vec::new());
            }
            let Some(raw) = snap
                .get(&step_key(ordinal))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let step: StepNode = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt step payload: {e}")))?;
            return Ok(vec![TableRow::Step(step_to_row(
                &target.session_id,
                &target.branch,
                step,
            ))]);
        }

        // Point lookup pushdown on `ordinal = ?`.
        if let Some(ord) = self.active_filter.ordinal_eq {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&step_key(ord))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let step: StepNode = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt step payload: {e}")))?;
            return Ok(vec![TableRow::Step(step_to_row(
                &target.session_id,
                &target.branch,
                step,
            ))]);
        }

        // Range or prefix scan on `s/step/{ordinal_be}`.
        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = if self.active_filter.ordinal_min > 0
            || self.active_filter.ordinal_max_excl.is_some()
        {
            let start = step_key(self.active_filter.ordinal_min);
            let end = match self.active_filter.ordinal_max_excl {
                Some(hi) => step_key(hi),
                None => PREFIX_STEP_END.to_vec(),
            };
            snap.scan_range(Some(&start), Some(&end), None)
                .map_err(|e| sqlite_module_err(e.to_string()))?
        } else {
            snap.scan_prefix(PREFIX_STEP)
                .map_err(|e| sqlite_module_err(e.to_string()))?
        };

        let mut out = Vec::with_capacity(raw_rows.len());
        for (_, raw) in raw_rows {
            let step: StepNode = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt step payload: {e}")))?;
            out.push(TableRow::Step(step_to_row(
                &target.session_id,
                &target.branch,
                step,
            )));
        }
        Ok(out)
    }

    fn load_tool_effects_for_branch(
        &self,
        snap: &tofu_engine::ReadSnapshot,
        target: &BranchTarget,
    ) -> rusqlite::Result<Vec<TableRow>> {
        if let Some(ref call_id) = self.active_filter.local_key {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&tool_call_key(call_id))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let stored: StoredToolEffect = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt tool_effect payload: {e}")))?;
            return Ok(vec![TableRow::ToolEffect(tool_effect_to_row(
                &target.session_id,
                &target.branch,
                stored,
            ))]);
        }

        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = snap
            .scan_prefix(PREFIX_TOOL_CALL)
            .map_err(|e| sqlite_module_err(e.to_string()))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (_, raw) in raw_rows {
            let stored: StoredToolEffect = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt tool_effect payload: {e}")))?;
            out.push(TableRow::ToolEffect(tool_effect_to_row(
                &target.session_id,
                &target.branch,
                stored,
            )));
        }
        Ok(out)
    }

    fn load_memories_for_branch(
        &self,
        snap: &tofu_engine::ReadSnapshot,
        target: &BranchTarget,
    ) -> rusqlite::Result<Vec<TableRow>> {
        if let Some(ref memory_id) = self.active_filter.local_key {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&mem_doc_key(memory_id))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let rec: MemoryRecord = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt memory payload: {e}")))?;
            return Ok(vec![TableRow::Memory(memory_to_row(
                &target.session_id,
                &target.branch,
                rec,
            ))]);
        }

        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = snap
            .scan_prefix(PREFIX_MEM_DOC)
            .map_err(|e| sqlite_module_err(e.to_string()))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (_, raw) in raw_rows {
            let rec: MemoryRecord = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt memory payload: {e}")))?;
            out.push(TableRow::Memory(memory_to_row(
                &target.session_id,
                &target.branch,
                rec,
            )));
        }
        Ok(out)
    }

    fn load_checkpoints_for_branch(
        &self,
        snap: &tofu_engine::ReadSnapshot,
        target: &BranchTarget,
    ) -> rusqlite::Result<Vec<TableRow>> {
        if let Some(ref cp_id) = self.active_filter.local_key {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&cp_rec_key(cp_id))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let rec: CheckpointRecord = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt checkpoint payload: {e}")))?;
            return Ok(vec![TableRow::Checkpoint(checkpoint_to_row(
                &target.session_id,
                &target.branch,
                rec,
            ))]);
        }

        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = snap
            .scan_prefix(PREFIX_CP_REC)
            .map_err(|e| sqlite_module_err(e.to_string()))?;
        let mut records = Vec::with_capacity(raw_rows.len());
        for (_, raw) in raw_rows {
            let rec: CheckpointRecord = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt checkpoint payload: {e}")))?;
            records.push(rec);
        }
        records.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.checkpoint_id.cmp(&b.checkpoint_id))
        });
        let out = records
            .into_iter()
            .map(|rec| TableRow::Checkpoint(checkpoint_to_row(&target.session_id, &target.branch, rec)))
            .collect();
        Ok(out)
    }

    fn load_kv_state_for_branch(
        &self,
        snap: &tofu_engine::ReadSnapshot,
        target: &BranchTarget,
    ) -> rusqlite::Result<Vec<TableRow>> {
        if let Some(ref key) = self.active_filter.local_key {
            self.telemetry.point_lookups.fetch_add(1, Ordering::Relaxed);
            let Some(raw) = snap
                .get(&kv_key(key))
                .map_err(|e| sqlite_module_err(e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            let val: Value = serde_json::from_slice(&raw)
                .map_err(|e| sqlite_module_err(format!("corrupt kv payload: {e}")))?;
            let value_json = serde_json::to_string(&val)
                .map_err(|e| sqlite_module_err(format!("kv json encode: {e}")))?;
            return Ok(vec![TableRow::KvState(KvStateRow {
                session_id: target.session_id.clone(),
                branch: target.branch.clone(),
                key: key.clone(),
                value_json,
            })]);
        }

        self.telemetry.range_scans.fetch_add(1, Ordering::Relaxed);
        let raw_rows = snap
            .scan_prefix(PREFIX_KV)
            .map_err(|e| sqlite_module_err(e.to_string()))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (k, raw) in raw_rows {
            if let Some(suffix) = k.strip_prefix(PREFIX_KV) {
                let key = std::str::from_utf8(suffix)
                    .map_err(|e| sqlite_module_err(format!("non-utf8 kv key: {e}")))?
                    .to_owned();
                let val: Value = serde_json::from_slice(&raw)
                    .map_err(|e| sqlite_module_err(format!("corrupt kv payload: {e}")))?;
                let value_json = serde_json::to_string(&val)
                    .map_err(|e| sqlite_module_err(format!("kv json encode: {e}")))?;
                out.push(TableRow::KvState(KvStateRow {
                    session_id: target.session_id.clone(),
                    branch: target.branch.clone(),
                    key,
                    value_json,
                }));
            }
        }
        Ok(out)
    }
}

// ============================================================================
// Row Converters (Note: COW-inherited rows always report the queried branch!)
// ============================================================================

fn session_to_row(s: Session) -> SessionRow {
    SessionRow {
        session_id: s.session_id,
        title: s.title,
        default_branch: s.default_branch,
        created_at_ms: u64_to_i64(s.created_at_ms),
        updated_at_ms: u64_to_i64(s.updated_at_ms),
        metadata_json: opt_metadata_json(&s.metadata),
    }
}

fn step_to_row(session_id: &str, branch: &str, step: StepNode) -> StepRow {
    StepRow {
        session_id: session_id.to_owned(),
        branch: branch.to_owned(),
        ordinal: u64_to_i64(step.ordinal),
        step_id: step.step_id,
        parent_step_id: step.parent_step_id,
        role: step.role.as_str(),
        status: step.status.as_str(),
        content: step.content,
        input_tokens: u64_to_i64(step.token_usage.input_tokens),
        output_tokens: u64_to_i64(step.token_usage.output_tokens),
        cached_tokens: u64_to_i64(step.token_usage.cached_tokens),
        cost_micro_usd: u64_to_i64(step.token_usage.cost_micro_usd),
        content_hash: hex::encode(step.content_hash),
        chain_digest: hex::encode(step.chain_digest),
        created_at_ms: u64_to_i64(step.created_at_ms),
        structured_payload_json: step
            .structured_payload
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok()),
    }
}

fn tool_effect_to_row(session_id: &str, branch: &str, stored: StoredToolEffect) -> ToolEffectRow {
    let rec = stored.record;
    let state_kind = rec.state.kind_str();
    let (output_json, error_text) = match rec.state {
        ToolEffectState::Completed { output, .. } => (serde_json::to_string(&output).ok(), None),
        ToolEffectState::Failed { error } => (None, Some(error)),
        ToolEffectState::Intent | ToolEffectState::Running => (None, None),
    };
    ToolEffectRow {
        session_id: session_id.to_owned(),
        branch: branch.to_owned(),
        call_id: rec.call_id,
        tool_name: rec.tool_name,
        args_hash: hex::encode(rec.args_hash),
        idempotency_key: rec.idempotency_key,
        state_kind,
        output_json,
        error_text,
        created_at_ms: stored.created_at_ms.map(u64_to_i64),
    }
}

fn memory_to_row(session_id: &str, branch: &str, rec: MemoryRecord) -> MemoryRow {
    MemoryRow {
        session_id: session_id.to_owned(),
        branch: branch.to_owned(),
        memory_id: rec.id,
        namespace: rec.namespace,
        text: rec.text,
        has_embedding: if rec.embedding.is_some() { 1 } else { 0 },
        metadata_json: opt_metadata_json(&rec.metadata),
        created_at_ms: u64_to_i64(rec.created_at_ms),
    }
}

fn checkpoint_to_row(session_id: &str, branch: &str, rec: CheckpointRecord) -> CheckpointRow {
    CheckpointRow {
        session_id: session_id.to_owned(),
        branch: branch.to_owned(),
        checkpoint_id: rec.checkpoint_id,
        parent_checkpoint_id: rec.parent_checkpoint_id,
        step_ordinal: rec.step_ordinal.map(u64_to_i64),
        created_at_ms: u64_to_i64(rec.created_at_ms),
        metadata_json: opt_metadata_json(&rec.metadata),
    }
}

// ============================================================================
// rusqlite `VTab` & `VTabCursor` Trait Wiring (ONLY unsafe impl declarations!)
// ============================================================================

#[allow(unsafe_code)]
unsafe impl<'vtab> VTab<'vtab> for HarnessVTab {
    type Aux = TableAux;
    type Cursor = HarnessVTabCursor;

    fn connect(
        db: &mut VTabConnection,
        aux: Option<&Self::Aux>,
        _args: &[&[u8]],
    ) -> rusqlite::Result<(String, Self)> {
        let aux = aux.ok_or_else(|| sqlite_module_err("missing virtual table context"))?;
        db.config(VTabConfig::Innocuous)?;
        let tab = HarnessVTab {
            base: sqlite3_vtab::default(),
            engine: Arc::clone(&aux.engine),
            scope: aux.scope.clone(),
            table: aux.table,
            deadline: aux.deadline,
            telemetry: Arc::clone(&aux.telemetry),
        };
        Ok((aux.table.schema_ddl().to_owned(), tab))
    }

    fn best_index(&self, info: &mut IndexInfo) -> rusqlite::Result<()> {
        self.plan_best_index(info);
        Ok(())
    }

    fn open(&'vtab mut self) -> rusqlite::Result<Self::Cursor> {
        Ok(HarnessVTabCursor {
            base: sqlite3_vtab_cursor::default(),
            engine: Arc::clone(&self.engine),
            scope: self.scope.clone(),
            table: self.table,
            deadline: self.deadline,
            telemetry: Arc::clone(&self.telemetry),
            active_filter: ParsedFilter::default(),
            pending_branches: VecDeque::new(),
            current_rows: Vec::new(),
            row_idx: 0,
            rowid: 0,
        })
    }
}

#[allow(unsafe_code)]
unsafe impl VTabCursor for HarnessVTabCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        idx_str: Option<&str>,
        args: &Values<'_>,
    ) -> rusqlite::Result<()> {
        self.reset_and_filter(idx_num, idx_str, args)
    }

    fn next(&mut self) -> rusqlite::Result<()> {
        self.step_next()
    }

    fn eof(&self) -> bool {
        self.is_eof()
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> rusqlite::Result<()> {
        self.read_column(ctx, i)
    }

    fn rowid(&self) -> rusqlite::Result<i64> {
        Ok(self.rowid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::HarnessConfig;
    use tofu_engine::Durability;

    #[test]
    fn progress_handler_timeout_interrupts_runaway_recursive_cte() {
        let dir = tempfile::tempdir().unwrap();
        let db = HarnessDb::open(
            dir.path(),
            HarnessConfig {
                durability: Durability::Normal,
                ..HarnessConfig::default()
            },
        )
        .unwrap();
        let scope = Scope::new("t-timeout", "u1").unwrap();

        let err = execute_sql_inner(
            &db,
            scope,
            "WITH RECURSIVE spin(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM spin) SELECT COUNT(*) FROM spin",
            &[],
            Duration::from_millis(50),
        )
        .unwrap_err();

        assert!(
            matches!(err, HarnessError::SqlTimeout(_)),
            "expected SqlTimeout, got {err:?}"
        );
    }

    #[test]
    fn empty_and_multi_statement_queries_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = HarnessDb::open(
            dir.path(),
            HarnessConfig {
                durability: Durability::Normal,
                ..HarnessConfig::default()
            },
        )
        .unwrap();
        let scope = Scope::new("t-sec", "u1").unwrap();

        assert!(matches!(
            db.query_sql(scope.clone(), "   ", &[]),
            Err(HarnessError::InvalidArgument(_))
        ));
        assert!(matches!(
            db.query_sql(scope.clone(), "-- only a comment", &[]),
            Err(HarnessError::InvalidArgument(_))
        ));
        assert!(matches!(
            db.query_sql(scope.clone(), "SELECT 1; SELECT 2;", &[]),
            Err(HarnessError::InvalidArgument(_))
        ));
        assert!(matches!(
            db.query_sql(scope, "SELECT 1; DROP TABLE sessions;", &[]),
            Err(HarnessError::SqlAuthorizerDenied(_) | HarnessError::InvalidArgument(_))
        ));
    }
}
