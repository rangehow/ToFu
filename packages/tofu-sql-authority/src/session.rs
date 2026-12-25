//! The backend-neutral operation `Session` (`adapters/base::Session`)
//! over one rusqlite connection, with Python `sqlite3` value semantics.
//!
//! Rows are ordered column maps like `dict(sqlite3.Row)`; parameters bind
//! like Python's `sqlite3` adapters (`str`→TEXT, `bytes`→BLOB, `bool`→INTEGER).

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::Arc;

use rusqlite::types::{ToSqlOutput, Value as SqliteValue, ValueRef};
use rusqlite::{Connection, ToSql};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::control::WorkerLeaseClock;
use crate::error::{fail, internal, OpResult, StorageError};
use crate::turn_projection_cache::TurnProjectionCache;

#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    Null,
    Bool(bool),
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    /// UTF-8 JSON document bytes: bound as BLOB on SQLite and JSONB (OID 3802) on PostgreSQL.
    JsonBytes(Vec<u8>),
}

impl SqlValue {
    pub fn is_null(&self) -> bool {
        matches!(self, SqlValue::Null)
    }

    /// Python `int(value)` for an INTEGER/REAL/TEXT/BOOL column.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            SqlValue::Bool(flag) => Some(*flag as i64),
            SqlValue::Integer(value) => Some(*value),
            SqlValue::Real(value) => Some(value.trunc() as i64),
            SqlValue::Text(text) => text.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            SqlValue::Bool(flag) => Some(*flag as i64 as f64),
            SqlValue::Integer(value) => Some(*value as f64),
            SqlValue::Real(value) => Some(*value),
            SqlValue::Text(text) => text.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            SqlValue::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Python `str(value or '')` for TEXT-ish columns.
    pub fn text_or_empty(&self) -> String {
        match self {
            SqlValue::Null => String::new(),
            SqlValue::Bool(flag) => {
                if *flag {
                    "True".to_owned()
                } else {
                    String::new()
                }
            }
            SqlValue::Integer(value) => {
                if *value == 0 {
                    String::new()
                } else {
                    value.to_string()
                }
            }
            SqlValue::Real(value) => {
                if *value == 0.0 {
                    String::new()
                } else {
                    crate::json::python_float_repr(*value)
                }
            }
            SqlValue::Text(text) => text.clone(),
            SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => {
                if bytes.is_empty() {
                    String::new()
                } else {
                    format!("b{:?}", String::from_utf8_lossy(bytes))
                }
            }
        }
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => Some(bytes),
            SqlValue::Text(text) => Some(text.as_bytes()),
            _ => None,
        }
    }

    /// The JSON value Python would return for this column inside a result
    /// dict (`bytes` is not JSON: callers decode or encode it explicitly).
    pub fn to_json(&self) -> OpResult<Value> {
        Ok(match self {
            SqlValue::Null => Value::Null,
            SqlValue::Bool(flag) => Value::Bool(*flag),
            SqlValue::Integer(value) => Value::from(*value),
            SqlValue::Real(value) => crate::json::float_value(*value),
            SqlValue::Text(text) => Value::String(text.clone()),
            SqlValue::Blob(_) | SqlValue::JsonBytes(_) => return internal("bytes are not JSON serializable"),
        })
    }

    /// Python truthiness of the column value.
    pub fn truthy(&self) -> bool {
        match self {
            SqlValue::Null => false,
            SqlValue::Bool(flag) => *flag,
            SqlValue::Integer(value) => *value != 0,
            SqlValue::Real(value) => *value != 0.0,
            SqlValue::Text(text) => !text.is_empty(),
            SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => !bytes.is_empty(),
        }
    }
}

impl ToSql for SqlValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            SqlValue::Null => ToSqlOutput::Owned(SqliteValue::Null),
            SqlValue::Bool(flag) => ToSqlOutput::Owned(SqliteValue::Integer(*flag as i64)),
            SqlValue::Integer(value) => ToSqlOutput::Owned(SqliteValue::Integer(*value)),
            SqlValue::Real(value) => ToSqlOutput::Owned(SqliteValue::Real(*value)),
            SqlValue::Text(text) => ToSqlOutput::Borrowed(ValueRef::Text(text.as_bytes())),
            SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => ToSqlOutput::Borrowed(ValueRef::Blob(bytes)),
        })
    }
}

impl From<ValueRef<'_>> for SqlValue {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => SqlValue::Null,
            ValueRef::Integer(value) => SqlValue::Integer(value),
            ValueRef::Real(value) => SqlValue::Real(value),
            ValueRef::Text(text) => SqlValue::Text(String::from_utf8_lossy(text).into_owned()),
            ValueRef::Blob(bytes) => SqlValue::Blob(bytes.to_vec()),
        }
    }
}

macro_rules! sql_from {
    ($($ty:ty => $body:expr),* $(,)?) => {
        $(impl From<$ty> for SqlValue {
            fn from(value: $ty) -> Self {
                let convert: fn($ty) -> SqlValue = $body;
                convert(value)
            }
        })*
    };
}

sql_from! {
    i64 => SqlValue::Integer,
    i32 => |v| SqlValue::Integer(v as i64),
    u32 => |v| SqlValue::Integer(v as i64),
    usize => |v| SqlValue::Integer(v as i64),
    bool => SqlValue::Bool,
    f64 => SqlValue::Real,
    String => SqlValue::Text,
    &str => |v| SqlValue::Text(v.to_owned()),
    &String => |v| SqlValue::Text(v.clone()),
    Vec<u8> => SqlValue::Blob,
    &[u8] => |v| SqlValue::Blob(v.to_vec()),
}

impl<T: Into<SqlValue>> From<Option<T>> for SqlValue {
    fn from(value: Option<T>) -> Self {
        value.map(Into::into).unwrap_or(SqlValue::Null)
    }
}

impl From<&SqlValue> for SqlValue {
    fn from(value: &SqlValue) -> Self {
        value.clone()
    }
}

/// Bind a decoded JSON scalar the way Python's sqlite3 adapters would.
pub fn json_param(value: &Value) -> OpResult<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(*flag as i64),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                SqlValue::Integer(integer)
            } else if number.as_u64().is_some() {
                return internal("Python int too large to convert to SQLite INTEGER");
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(text) => SqlValue::Text(text.clone()),
        _ => return internal("Error binding parameter: type is not supported"),
    })
}

/// `params![a, b, ...]` builds a `[SqlValue; N]` (borrow it as `&params![..]`;
/// `.to_vec()` for `execute_many` rows).
#[macro_export]
macro_rules! params {
    () => { [$crate::session::SqlValue::Null; 0] };
    ($($value:expr),+ $(,)?) => { [$($crate::session::SqlValue::from($value)),+] };
}

#[derive(Clone, Debug)]
enum RowRepr {
    Shared { names: Arc<[Box<str>]>, values: Vec<SqlValue> },
    Owned(Vec<(String, SqlValue)>),
}

impl Default for RowRepr {
    fn default() -> Self {
        RowRepr::Owned(Vec::new())
    }
}

/// One result row: ordered `(column, value)` pairs like `dict(sqlite3.Row)`.
#[derive(Clone, Debug, Default)]
pub struct Row {
    repr: RowRepr,
}

impl PartialEq for Row {
    fn eq(&self, other: &Self) -> bool {
        let mut a = self.columns();
        let mut b = other.columns();
        loop {
            match (a.next(), b.next()) {
                (Some((na, va)), Some((nb, vb))) => {
                    if na != nb || va != vb {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    }
}

static NULL: SqlValue = SqlValue::Null;

pub enum RowColumnsIter<'a> {
    Shared { names: &'a [Box<str>], values: &'a [SqlValue], idx: usize },
    Owned(std::slice::Iter<'a, (String, SqlValue)>),
}

impl<'a> Iterator for RowColumnsIter<'a> {
    type Item = (&'a str, &'a SqlValue);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            RowColumnsIter::Shared { names, values, idx } => {
                if *idx < names.len() {
                    let i = *idx;
                    *idx = i + 1;
                    Some((names[i].as_ref(), &values[i]))
                } else {
                    None
                }
            }
            RowColumnsIter::Owned(iter) => iter.next().map(|(name, value)| (name.as_str(), value)),
        }
    }
}

impl Row {
    fn find_value(&self, column: &str) -> Option<&SqlValue> {
        match &self.repr {
            RowRepr::Shared { names, values } => {
                names.iter().position(|name| name.as_ref() == column).map(|idx| &values[idx])
            }
            RowRepr::Owned(columns) => columns.iter().find(|(name, _)| name == column).map(|(_, value)| value),
        }
    }

    pub fn get(&self, column: &str) -> &SqlValue {
        self.find_value(column).unwrap_or(&NULL)
    }

    pub fn contains(&self, column: &str) -> bool {
        self.find_value(column).is_some()
    }

    /// Python `row[column]`: a missing column is a KeyError.
    pub fn require(&self, column: &str) -> OpResult<&SqlValue> {
        match self.find_value(column) {
            Some(value) => Ok(value),
            None => internal(format!("KeyError: {column}")),
        }
    }

    pub fn int(&self, column: &str) -> OpResult<i64> {
        match self.require(column)?.as_int() {
            Some(value) => Ok(value),
            None => internal(format!("int() of {column}")),
        }
    }

    pub fn opt_int(&self, column: &str) -> Option<i64> {
        self.get(column).as_int()
    }

    pub fn text(&self, column: &str) -> String {
        self.get(column).text_or_empty()
    }

    pub fn first(&self) -> &SqlValue {
        match &self.repr {
            RowRepr::Shared { values, .. } => values.first().unwrap_or(&NULL),
            RowRepr::Owned(columns) => columns.first().map(|(_, value)| value).unwrap_or(&NULL),
        }
    }

    pub fn columns(&self) -> RowColumnsIter<'_> {
        match &self.repr {
            RowRepr::Shared { names, values } => RowColumnsIter::Shared { names, values, idx: 0 },
            RowRepr::Owned(columns) => RowColumnsIter::Owned(columns.iter()),
        }
    }

    pub fn set(&mut self, column: &str, value: SqlValue) {
        match &mut self.repr {
            RowRepr::Shared { names, values } => {
                if let Some(idx) = names.iter().position(|name| name.as_ref() == column) {
                    values[idx] = value;
                } else {
                    let mut owned = Vec::with_capacity(names.len() + 1);
                    for (name, val) in names.iter().zip(std::mem::take(values)) {
                        owned.push((name.as_ref().to_owned(), val));
                    }
                    owned.push((column.to_owned(), value));
                    self.repr = RowRepr::Owned(owned);
                }
            }
            RowRepr::Owned(columns) => {
                if let Some(slot) = columns.iter_mut().find(|(name, _)| name == column) {
                    slot.1 = value;
                } else {
                    columns.push((column.to_owned(), value));
                }
            }
        }
    }

    /// `dict(row)` as a JSON object; BLOB columns are an error like orjson's.
    pub fn to_json(&self) -> OpResult<Value> {
        let mut map = serde_json::Map::new();
        for (name, value) in self.columns() {
            map.insert(name.to_owned(), value.to_json()?);
        }
        Ok(Value::Object(map))
    }
}

/// Worker-watch publication hints collected inside one transaction
/// (`worker_control::WorkerCommitHints`), published after COMMIT.
#[derive(Default, Debug)]
pub struct WorkerHints {
    pub queue_changed: bool,
    pub cancelled_tasks: BTreeSet<(i64, String)>,
    pub conversation_changes: BTreeSet<(i64, String)>,
    pub swarm_result_changes: BTreeSet<tofu_contracts::swarm_result_watch::Scope>,
}

/// `WorkerLeaseAuthoritySnapshot(epoch, lease_now_ms, utc_now_ms)`.
#[derive(Clone, Debug)]
pub struct LeaseSnapshot {
    pub epoch: String,
    pub lease_now_ms: i64,
    pub utc_now_ms: i64,
}

pub enum SessionConn<'c> {
    Sqlite(&'c Connection),
    Postgres(RefCell<&'c mut crate::pg_wire::PgConnection>),
}

pub struct Session<'c> {
    connection: SessionConn<'c>,
    pub backend: &'static str,
    pub event_read_epoch: String,
    pub worker_hints: RefCell<WorkerHints>,
    lease_clock: Option<&'c WorkerLeaseClock>,
    /// True inside a writer transaction (`BEGIN IMMEDIATE` / PG read-write tx).
    pub writable: bool,
    /// `session.turn_projection_cache`: the backend's reconstructible cache
    /// (absent during bootstrap, like Python's cache-less startup session).
    pub turn_projection_cache: Option<&'c TurnProjectionCache>,
    logical_mutations: RefCell<Option<Vec<Value>>>,
    checkpoint_steps: RefCell<Option<Vec<Value>>>,
    utf8_udf_registered: Cell<bool>,
}

fn wire_sql_value(value: &SqlValue) -> OpResult<Value> {
    match value {
        SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => Ok(crate::codec::wire_bytes(bytes)),
        other => other.to_json(),
    }
}

fn wire_params(params: &[SqlValue]) -> OpResult<Vec<Value>> {
    params.iter().map(wire_sql_value).collect()
}

fn normalize_observation_row(row: &Row, params: &[SqlValue]) -> OpResult<Value> {
    const HEADERS_NS: &str = "native_sql_checkpoint_headers_v1";
    const CALLBACK_FORMAT: &str = "tofu.native-checkpoint-storage/v1";
    const PASSIVE_ENVELOPE_FORMAT: &str = "tofu.native-checkpoint-storage-passive/v1";
    const PASSIVE_COLUMN: &str = "native_replay_passive";
    const JSON_COLUMNS: [&str; 4] = ["value_json", "header_json", "snapshot_json", "config_json"];

    let headers_in_params = params.iter().any(|param| param.as_str() == Some(HEADERS_NS));
    let mut map = Map::new();
    for (key, item) in row.columns() {
        if key == PASSIVE_COLUMN {
            continue;
        }
        let value = if JSON_COLUMNS.contains(&key) && !item.is_null() {
            let mut decoded = crate::codec::load(item)?;
            if matches!(key, "value_json" | "header_json") && headers_in_params {
                if let Value::Object(obj) = &decoded {
                    if obj.get("format").and_then(Value::as_str) == Some(PASSIVE_ENVELOPE_FORMAT) {
                        if obj.len() != 5
                            || !["format", "tenant_id", "owner_user_id", "task_id", "value"]
                                .iter()
                                .all(|k| obj.contains_key(*k))
                        {
                            return fail("database_conflict", "Native checkpoint replay passive envelope is invalid");
                        }
                        let key_json = crate::json::dumps(&serde_json::json!([
                            obj["tenant_id"],
                            obj["owner_user_id"],
                            obj["task_id"]
                        ]));
                        let digest = hex::encode(Sha256::digest(&key_json));
                        if params.iter().any(|param| param.as_str() == Some(digest.as_str())) {
                            let mut patched = obj.clone();
                            patched.insert("format".into(), Value::String(CALLBACK_FORMAT.into()));
                            decoded = Value::Object(patched);
                        }
                    }
                }
            }
            decoded
        } else {
            wire_sql_value(item)?
        };
        map.insert(key.to_owned(), value);
    }
    Ok(Value::Object(map))
}

fn observation_digest_value(normalized: &Value) -> String {
    hex::encode(Sha256::digest(crate::json::dumps_sorted(normalized)))
}

impl<'c> Session<'c> {
    pub fn new(
        connection: &'c Connection,
        event_read_epoch: &str,
        lease_clock: Option<&'c WorkerLeaseClock>,
        writable: bool,
    ) -> Self {
        Self {
            connection: SessionConn::Sqlite(connection),
            backend: "sqlite",
            event_read_epoch: event_read_epoch.to_owned(),
            worker_hints: RefCell::new(WorkerHints::default()),
            lease_clock,
            writable,
            turn_projection_cache: None,
            logical_mutations: RefCell::new(None),
            checkpoint_steps: RefCell::new(None),
            utf8_udf_registered: Cell::new(false),
        }
    }

    pub fn new_postgres(
        connection: &'c mut crate::pg_wire::PgConnection,
        event_read_epoch: &str,
        lease_clock: Option<&'c WorkerLeaseClock>,
        writable: bool,
    ) -> Self {
        Self {
            connection: SessionConn::Postgres(RefCell::new(connection)),
            backend: "postgres",
            event_read_epoch: event_read_epoch.to_owned(),
            worker_hints: RefCell::new(WorkerHints::default()),
            lease_clock,
            writable,
            turn_projection_cache: None,
            logical_mutations: RefCell::new(None),
            checkpoint_steps: RefCell::new(None),
            utf8_udf_registered: Cell::new(false),
        }
    }

    pub fn with_turn_projection_cache(mut self, cache: &'c TurnProjectionCache) -> Self {
        self.turn_projection_cache = Some(cache);
        self
    }

    pub fn begin_logical_capture(&self) {
        *self.logical_mutations.borrow_mut() = Some(Vec::new());
    }

    pub fn is_logical_capturing(&self) -> bool {
        self.logical_mutations.borrow().is_some()
    }

    pub fn finish_logical_capture(&self) -> Vec<Value> {
        self.logical_mutations.borrow_mut().take().unwrap_or_default()
    }

    pub fn begin_checkpoint_capture(&self) {
        *self.logical_mutations.borrow_mut() = Some(Vec::new());
        *self.checkpoint_steps.borrow_mut() = Some(Vec::new());
    }

    pub fn is_checkpoint_capturing(&self) -> bool {
        self.checkpoint_steps.borrow().is_some()
    }

    pub fn finish_checkpoint_capture(&self) -> (Vec<Value>, Vec<Value>) {
        let mutations = self.logical_mutations.borrow_mut().take().unwrap_or_default();
        let steps = self.checkpoint_steps.borrow_mut().take().unwrap_or_default();
        (mutations, steps)
    }

    fn record_checkpoint_read(&self, method: &str, sql: &str, params: &[SqlValue], normalized: &Value) -> OpResult<()> {
        if let Some(steps) = self.checkpoint_steps.borrow_mut().as_mut() {
            let encoded_params = wire_params(params)?;
            let digest = observation_digest_value(normalized);
            steps.push(serde_json::json!({
                "kind": "read",
                "method": method,
                "sql": sql,
                "params": encoded_params,
                "digest": digest,
            }));
        }
        Ok(())
    }

    fn validate_logical_statement(&self, sql: &str) -> OpResult<()> {
        if self.logical_mutations.borrow().is_none() {
            return Ok(());
        }
        if sql.trim().is_empty() {
            return fail("database_protocol_error", "Logical mutation statement must be non-empty text");
        }
        let normalized = sql.trim_start().to_lowercase();
        if !["delete ", "insert ", "replace ", "update ", "with "].iter().any(|p| normalized.starts_with(p)) {
            return fail("database_protocol_error", "Logical command attempted a non-replayable mutation statement");
        }
        Ok(())
    }

    fn record_logical_mutation(&self, sql: &str, params: &[SqlValue], rowcount: usize) -> OpResult<()> {
        let mut recorded_index = None;
        if let Some(mutations) = self.logical_mutations.borrow_mut().as_mut() {
            let params = wire_params(params)?;
            mutations.push(serde_json::json!({"params": params, "rowcount": rowcount, "sql": sql}));
            recorded_index = Some(mutations.len() - 1);
        }
        if let Some(index) = recorded_index {
            if let Some(steps) = self.checkpoint_steps.borrow_mut().as_mut() {
                steps.push(serde_json::json!({"kind": "mutation", "index": index}));
            }
        }
        Ok(())
    }

    /// `session.utf8_bytes_sql(column)`: backend expression yielding UTF-8 bytes
    /// regardless of SQLite database encoding (UTF-8 / UTF-16LE / UTF-16BE).
    pub fn utf8_bytes_sql(&self, column: &str) -> OpResult<String> {
        match &self.connection {
            SessionConn::Sqlite(conn) => {
                if !self.utf8_udf_registered.get() {
                    conn.create_scalar_function(
                        "tofu_utf8_bytes",
                        1,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8
                            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                        |ctx| {
                            let text: String = ctx.get(0)?;
                            Ok(text.into_bytes())
                        },
                    )?;
                    self.utf8_udf_registered.set(true);
                }
                Ok(format!("tofu_utf8_bytes({column})"))
            }
            SessionConn::Postgres(_) => Ok(format!("convert_to({column}, 'UTF8')")),
        }
    }

    /// `utf8_byte_order(session, column, descending)`: order a trusted column by
    /// UTF-8 byte length, then unsigned UTF-8 byte order.
    pub fn utf8_byte_order(&self, column: &str, descending: bool) -> OpResult<String> {
        let binary = self.utf8_bytes_sql(column)?;
        let direction = if descending { " DESC" } else { "" };
        Ok(format!("length({binary}){direction},{binary}{direction}"))
    }

    /// `session.worker_lease_authority()`.
    pub fn worker_lease_authority(&self) -> Result<LeaseSnapshot, StorageError> {
        match &self.connection {
            SessionConn::Sqlite(_) => {
                let Some(clock) = self.lease_clock else {
                    return Err(StorageError::new("database_internal", "Worker lease authority is unavailable"));
                };
                let (lease_now_ms, utc_now_ms) = clock.snapshot();
                Ok(LeaseSnapshot { epoch: self.event_read_epoch.clone(), lease_now_ms, utc_now_ms })
            }
            SessionConn::Postgres(_) => self.postgres_worker_lease_authority(),
        }
    }

    fn postgres_worker_lease_authority(&self) -> Result<LeaseSnapshot, StorageError> {
        const CLOCK_FORMAT: &str = "tofu.worker-lease-clock/v1";
        const EPOCH_LEN: usize = 32;
        const MAX_STATE_BYTES: i64 = 128;

        if let Some(clock) = self.lease_clock {
            let epoch = self.postgres_injected_worker_lease_epoch()?;
            let (lease_now_ms, utc_now_ms) = clock.snapshot();
            return Ok(LeaseSnapshot { epoch, lease_now_ms, utc_now_ms });
        }

        let row = match self.fetch_one_raw(
            "SELECT public.tofu_worker_lease_clock_v1() AS clock, \
             oid AS database_oid FROM pg_database WHERE datname=current_database()",
            &[],
        ) {
            Ok(row) => row,
            Err(crate::error::Failure::Postgres(err)) if err.sqlstate() == "42883" => {
                return Err(StorageError::new(
                    "database_unavailable",
                    "PostgreSQL worker leases require the shared server clock module",
                ));
            }
            Err(other) => return Err(crate::error::map_failure(other, false)),
        };

        let invalid = || StorageError::new("database_internal", "Invalid shared server worker lease clock");
        let Some(row) = row else {
            return Err(invalid());
        };
        let database_oid = match row.get("database_oid") {
            SqlValue::Integer(oid) if *oid > 0 => *oid,
            _ => return Err(invalid()),
        };
        let clock_val = crate::codec::load(row.get("clock")).map_err(|_| invalid())?;
        let Some(obj) = clock_val.as_object() else {
            return Err(invalid());
        };
        if obj.len() != 5 {
            return Err(invalid());
        }
        for required in ["format", "epoch", "nowMs", "utcMs", "stateBytes"] {
            if !obj.contains_key(required) {
                return Err(invalid());
            }
        }
        if obj.get("format").and_then(Value::as_str) != Some(CLOCK_FORMAT) {
            return Err(invalid());
        }
        let Some(raw_epoch) = obj.get("epoch").and_then(Value::as_str) else {
            return Err(invalid());
        };
        if raw_epoch.len() != EPOCH_LEN || !raw_epoch.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(invalid());
        }
        let strict_int = |key: &str| -> Option<i64> {
            match obj.get(key) {
                Some(Value::Number(n)) if !n.is_f64() || n.as_i64().is_some() => n.as_i64(),
                _ => None,
            }
        };
        let (Some(now_ms), Some(utc_ms), Some(state_bytes)) =
            (strict_int("nowMs"), strict_int("utcMs"), strict_int("stateBytes"))
        else {
            return Err(invalid());
        };
        if !(1..=MAX_STATE_BYTES).contains(&state_bytes) {
            return Err(invalid());
        }
        let material = format!("{CLOCK_FORMAT}\0{database_oid}\0{raw_epoch}");
        let epoch = hex::encode(Sha256::digest(material.as_bytes()))[..EPOCH_LEN].to_owned();
        Ok(LeaseSnapshot { epoch, lease_now_ms: now_ms, utc_now_ms: utc_ms })
    }

    fn postgres_injected_worker_lease_epoch(&self) -> Result<String, StorageError> {
        let unavailable = || StorageError::new("database_internal", "Worker database lease epoch is unavailable");
        let row = self
            .fetch_one_raw(
                "SELECT to_char(pg_postmaster_start_time() AT TIME ZONE 'UTC', \
                 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"') AS started, \
                 oid AS database_oid FROM pg_database WHERE datname=current_database()",
                &[],
            )
            .map_err(|failure| crate::error::map_failure(failure, false))?;
        let Some(row) = row else {
            return Err(unavailable());
        };
        let started = row.get("started").as_str().map(str::trim).unwrap_or("");
        let database_oid = match row.get("database_oid") {
            SqlValue::Integer(oid) if *oid > 0 => *oid,
            _ => return Err(unavailable()),
        };
        if started.is_empty() {
            return Err(unavailable());
        }
        let normalized_started = normalize_pg_utc_iso_micros(started).ok_or_else(unavailable)?;
        let material = format!("tofu.worker-lease.postgres/v1\0{database_oid}\0{normalized_started}");
        Ok(hex::encode(Sha256::digest(material.as_bytes()))[..32].to_owned())
    }

    pub fn sqlite_connection(&self) -> Option<&'c Connection> {
        match &self.connection {
            SessionConn::Sqlite(conn) => Some(conn),
            SessionConn::Postgres(_) => None,
        }
    }

    /// SQLite single physical writer already serializes every key; PostgreSQL
    /// acquires a transaction-scoped two-key advisory lock and propagates lock
    /// timeout / deadlock / cancellation errors so the transaction rolls back
    /// and retries cleanly instead of poisoning subsequent statements with 25P02.
    pub fn lock_key(&self, namespace: &str, key: &str) -> OpResult<()> {
        if let SessionConn::Postgres(_) = &self.connection {
            self.fetch_one_raw(
                "SELECT pg_advisory_xact_lock(hashtext(?), hashtext(?)) AS locked",
                &params![namespace, key],
            )?;
        }
        if let Some(steps) = self.checkpoint_steps.borrow_mut().as_mut() {
            steps.push(serde_json::json!({"kind": "lock", "namespace": namespace, "key": key}));
        }
        Ok(())
    }

    pub fn index_exists(&self, index_name: &str) -> OpResult<bool> {
        match &self.connection {
            SessionConn::Sqlite(_) => Ok(self
                .fetch_one(
                    "SELECT 1 AS present FROM sqlite_schema WHERE type='index' AND name=?",
                    &params![index_name],
                )?
                .is_some()),
            SessionConn::Postgres(_) => {
                let row = self.fetch_one("SELECT to_regclass(?) AS registered_name", &params![index_name])?;
                Ok(row.is_some_and(|r| r.get("registered_name").truthy()))
            }
        }
    }

    /// `cursor.rowcount` clamped at zero.
    ///
    /// rusqlite's statement cache trims the SQL text, but SQLite records a
    /// CREATE statement's trailing whitespace in `sqlite_master` exactly as
    /// Python's sqlite3 passes it; untrimmed text is prepared uncached.
    pub fn execute(&self, sql: &str, params: &[SqlValue]) -> OpResult<usize> {
        self.validate_logical_statement(sql)?;
        let affected = match &self.connection {
            SessionConn::Sqlite(connection) => {
                if sql.len() != sql.trim_end().len() {
                    let mut statement = connection.prepare(sql)?;
                    let readonly = statement.readonly();
                    let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
                    while rows.next()?.is_some() {}
                    drop(rows);
                    if readonly {
                        0
                    } else {
                        connection.changes() as usize
                    }
                } else {
                    let mut statement = connection.prepare_cached(sql)?;
                    let readonly = statement.readonly();
                    let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
                    while rows.next()?.is_some() {}
                    drop(rows);
                    if readonly {
                        0
                    } else {
                        connection.changes() as usize
                    }
                }
            }
            SessionConn::Postgres(conn) => {
                let translated = crate::pg_backend::translate_sql_for_postgres(sql);
                conn.borrow_mut().execute(&translated, params)?
            }
        };
        self.record_logical_mutation(sql, params, affected)?;
        Ok(affected)
    }

    /// `executemany` that must affect every input row.
    pub fn execute_many_exact(&self, sql: &str, rows: &[Vec<SqlValue>]) -> OpResult<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let affected = self.execute_many(sql, rows)?;
        if affected != rows.len() {
            return fail("database_conflict", "Bulk mutation did not affect every expected row");
        }
        Ok(affected)
    }

    /// `executemany` with the summed rowcount.
    pub fn execute_many(&self, sql: &str, rows: &[Vec<SqlValue>]) -> OpResult<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        match &self.connection {
            SessionConn::Sqlite(connection) => {
                self.validate_logical_statement(sql)?;
                let mut affected = 0usize;
                if sql.len() != sql.trim_end().len() {
                    let mut statement = connection.prepare(sql)?;
                    let readonly = statement.readonly();
                    for params in rows {
                        let mut cursor = statement.query(rusqlite::params_from_iter(params.iter()))?;
                        while cursor.next()?.is_some() {}
                        drop(cursor);
                        let step = if readonly { 0 } else { connection.changes() as usize };
                        self.record_logical_mutation(sql, params, step)?;
                        affected += step;
                    }
                } else {
                    let mut statement = connection.prepare_cached(sql)?;
                    let readonly = statement.readonly();
                    for params in rows {
                        let mut cursor = statement.query(rusqlite::params_from_iter(params.iter()))?;
                        while cursor.next()?.is_some() {}
                        drop(cursor);
                        let step = if readonly { 0 } else { connection.changes() as usize };
                        self.record_logical_mutation(sql, params, step)?;
                        affected += step;
                    }
                }
                Ok(affected)
            }
            SessionConn::Postgres(_) => {
                let mut affected = 0usize;
                for params in rows {
                    affected += self.execute(sql, params)?;
                }
                Ok(affected)
            }
        }
    }

    fn fetch_all_raw(&self, sql: &str, params: &[SqlValue]) -> OpResult<Vec<Row>> {
        match &self.connection {
            SessionConn::Sqlite(connection) => {
                let mut statement = connection.prepare_cached(sql)?;
                let col_count = statement.column_count();
                let names: Arc<[Box<str>]> =
                    statement.column_names().iter().map(|name| Box::<str>::from(*name)).collect();
                let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
                let mut result = Vec::new();
                while let Some(row) = rows.next()? {
                    let mut values = Vec::with_capacity(col_count);
                    for index in 0..col_count {
                        values.push(SqlValue::from(row.get_ref_unwrap(index)));
                    }
                    result.push(Row { repr: RowRepr::Shared { names: Arc::clone(&names), values } });
                }
                Ok(result)
            }
            SessionConn::Postgres(conn) => {
                let translated = crate::pg_backend::translate_sql_for_postgres(sql);
                Ok(conn.borrow_mut().query_rows(&translated, params)?)
            }
        }
    }

    fn fetch_one_raw(&self, sql: &str, params: &[SqlValue]) -> OpResult<Option<Row>> {
        match &self.connection {
            SessionConn::Sqlite(connection) => {
                let mut statement = connection.prepare_cached(sql)?;
                let col_count = statement.column_count();
                let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let mut values = Vec::with_capacity(col_count);
                for index in 0..col_count {
                    values.push(SqlValue::from(row.get_ref(index)?));
                }
                drop(rows);
                let names: Arc<[Box<str>]> =
                    statement.column_names().iter().map(|name| Box::<str>::from(*name)).collect();
                Ok(Some(Row { repr: RowRepr::Shared { names, values } }))
            }
            SessionConn::Postgres(conn) => {
                let translated = crate::pg_backend::translate_sql_for_postgres(sql);
                Ok(conn.borrow_mut().query_one(&translated, params)?)
            }
        }
    }

    fn fetch_one_recorded(&self, method: &str, sql: &str, params: &[SqlValue]) -> OpResult<Option<Row>> {
        let result = self.fetch_one_raw(sql, params)?;
        if self.is_checkpoint_capturing() {
            let normalized = match &result {
                Some(row) => normalize_observation_row(row, params)?,
                None => Value::Null,
            };
            self.record_checkpoint_read(method, sql, params, &normalized)?;
        }
        Ok(result)
    }

    pub fn fetch_all(&self, sql: &str, params: &[SqlValue]) -> OpResult<Vec<Row>> {
        let result = self.fetch_all_raw(sql, params)?;
        if self.is_checkpoint_capturing() {
            let normalized = Value::Array(
                result.iter().map(|row| normalize_observation_row(row, params)).collect::<OpResult<Vec<_>>>()?,
            );
            self.record_checkpoint_read("fetch_all", sql, params, &normalized)?;
        }
        Ok(result)
    }

    pub fn fetch_one(&self, sql: &str, params: &[SqlValue]) -> OpResult<Option<Row>> {
        self.fetch_one_recorded("fetch_one", sql, params)
    }

    /// SQLite `BEGIN IMMEDIATE` already serializes; PostgreSQL locks the row `FOR UPDATE`.
    pub fn fetch_one_for_update(&self, sql: &str, params: &[SqlValue]) -> OpResult<Option<Row>> {
        if self.backend == "postgres" {
            let locked = format!("{} FOR UPDATE", sql.trim_end());
            self.fetch_one_recorded("fetch_one_for_update", &locked, params)
        } else {
            self.fetch_one_recorded("fetch_one_for_update", sql, params)
        }
    }

    /// PostgreSQL locks one available queue row `FOR UPDATE SKIP LOCKED`.
    pub fn fetch_one_for_update_skip_locked(&self, sql: &str, params: &[SqlValue]) -> OpResult<Option<Row>> {
        if self.backend == "postgres" {
            let locked = format!("{} FOR UPDATE SKIP LOCKED", sql.trim_end());
            self.fetch_one_recorded("fetch_one_for_update_skip_locked", &locked, params)
        } else {
            self.fetch_one_recorded("fetch_one_for_update_skip_locked", sql, params)
        }
    }

    /// `session.worker_hints.queue_changed = True`.
    pub fn hint_queue_changed(&self) {
        self.worker_hints.borrow_mut().queue_changed = true;
    }

    /// `session.worker_hints.cancelled_tasks.add(task_id)`.
    pub fn hint_cancelled_task(&self, owner: i64, task_id: &str) {
        self.worker_hints.borrow_mut().cancelled_tasks.insert((owner, task_id.to_owned()));
    }

    /// `session.worker_hints.conversation_changes.add((owner, conversation))`.
    pub fn hint_conversation_change(&self, owner: i64, conversation_id: &str) {
        self.worker_hints.borrow_mut().conversation_changes.insert((owner, conversation_id.to_owned()));
    }

    pub fn hint_swarm_result(&self, scope: tofu_contracts::swarm_result_watch::Scope) {
        self.worker_hints.borrow_mut().swarm_result_changes.insert(scope);
    }
}

/// Guard used by handlers that must only run in a writer transaction.
pub fn require_writable(session: &Session<'_>) -> Result<(), StorageError> {
    if session.writable {
        Ok(())
    } else {
        Err(StorageError::new("database_internal", "attempt to write a readonly database"))
    }
}

/// Normalize a PostgreSQL UTC timestamp string to Python's
/// `datetime.astimezone(timezone.utc).isoformat(timespec='microseconds')`.
pub fn normalize_pg_utc_iso_micros(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 {
        return None;
    }
    let normalized = trimmed.replacen(' ', "T", 1);
    let (body, tz) = if let Some(b) = normalized.strip_suffix("+00:00") {
        (b, "+00:00")
    } else if let Some(b) = normalized.strip_suffix("+00") {
        (b, "+00:00")
    } else {
        (normalized.strip_suffix('Z')?, "+00:00")
    };
    let (base, frac) = match body.split_once('.') {
        Some((b, f)) => (b, f),
        None => (body, "000000"),
    };
    if base.len() != 19 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let padded_frac =
        if frac.len() >= 6 { frac[..6].to_owned() } else { format!("{frac}{}", "0".repeat(6 - frac.len())) };
    Some(format!("{base}.{padded_frac}{tz}"))
}

#[cfg(test)]
mod logical_capture_tests {
    use super::*;

    #[test]
    fn semantic_mutations_capture_bound_bytes_and_stop_before_receipts() {
        let connection = Connection::open_in_memory().unwrap();
        let session = Session::new(&connection, "test", None, true);
        session.execute("CREATE TABLE items(k TEXT PRIMARY KEY, v BLOB)", &[]).unwrap();
        session.begin_logical_capture();
        let sql = "INSERT INTO items(k,v) VALUES (?,?)";
        session.execute(sql, &params!["k", vec![0u8, 255]]).unwrap();
        assert!(session.fetch_one("SELECT v FROM items WHERE k=?", &params!["k"]).unwrap().is_some());
        let recorded = session.finish_logical_capture();
        assert_eq!(recorded, vec![serde_json::json!({"sql":sql,"params":["k",{"$bytes":"AP8="}],"rowcount":1})]);
        session.execute("UPDATE items SET v=? WHERE k=?", &params![vec![1u8], "k"]).unwrap();
        assert!(session.finish_logical_capture().is_empty());
    }

    #[test]
    fn non_replayable_statement_refuses_before_execution() {
        let connection = Connection::open_in_memory().unwrap();
        let session = Session::new(&connection, "test", None, true);
        session.begin_logical_capture();
        let error = session.execute("CREATE TABLE refused(k TEXT)", &[]).unwrap_err();
        assert!(matches!(error, crate::error::Failure::Storage(e) if e.code == "database_protocol_error"));
        assert!(session.finish_logical_capture().is_empty());
        assert!(session.fetch_one("SELECT name FROM sqlite_master WHERE name='refused'", &[]).unwrap().is_none());
    }

    #[test]
    fn shared_row_equality_mutation_and_execute_many_capture_match_contract() {
        let connection = Connection::open_in_memory().unwrap();
        let session = Session::new(&connection, "test", None, true);
        session.execute("CREATE TABLE kv(k TEXT PRIMARY KEY, v INTEGER)", &[]).unwrap();
        session.begin_logical_capture();
        let rows_in = vec![params!["a", 1i64].to_vec(), params!["b", 2i64].to_vec(), params!["c", 3i64].to_vec()];
        assert_eq!(session.execute_many_exact("INSERT INTO kv(k,v) VALUES (?,?)", &rows_in).unwrap(), 3);
        let mutations = session.finish_logical_capture();
        assert_eq!(mutations.len(), 3);

        let mut fetched = session.fetch_all("SELECT k, v FROM kv ORDER BY k", &[]).unwrap();
        assert_eq!(fetched.len(), 3);
        let mut owned = Row::default();
        owned.set("k", SqlValue::Text("a".into()));
        owned.set("v", SqlValue::Integer(1));
        assert_eq!(fetched[0], owned);

        // Mutating an existing column stays equal, adding a new column transitions cleanly.
        fetched[0].set("v", SqlValue::Integer(10));
        assert_eq!(fetched[0].int("v").unwrap(), 10);
        fetched[0].set("extra", SqlValue::Text("ok".into()));
        assert_eq!(fetched[0].text("extra"), "ok");
        assert_eq!(fetched[0].text("k"), "a");
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_fetch_all_5000x16() {
        use std::time::Instant;

        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE bench_rows (
                    c00 INTEGER, c01 TEXT, c02 TEXT, c03 INTEGER,
                    c04 REAL, c05 TEXT, c06 TEXT, c07 INTEGER,
                    c08 TEXT, c09 TEXT, c10 INTEGER, c11 REAL,
                    c12 TEXT, c13 TEXT, c14 INTEGER, c15 TEXT
                );",
            )
            .unwrap();
        connection.execute_batch("BEGIN").unwrap();
        {
            let mut stmt =
                connection.prepare("INSERT INTO bench_rows VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)").unwrap();
            for i in 0..5000i64 {
                stmt.execute(rusqlite::params![
                    i,
                    format!("id-{i:05}"),
                    "library",
                    i * 10,
                    (i as f64) * 1.5,
                    "active",
                    format!("title-{i}"),
                    i % 7,
                    "main",
                    format!("conv-{}", i % 100),
                    i * 1000,
                    0.25,
                    "text/plain",
                    "utf-8",
                    1i64,
                    "ok"
                ])
                .unwrap();
            }
        }
        connection.execute_batch("COMMIT").unwrap();

        let session = Session::new(&connection, "bench", None, false);
        let iters = 10usize;
        let start = Instant::now();
        let mut checksum = 0i64;
        for _ in 0..iters {
            let rows = session.fetch_all("SELECT * FROM bench_rows", &[]).unwrap();
            assert_eq!(rows.len(), 5000);
            checksum += rows[0].int("c00").unwrap() + rows[4999].int("c03").unwrap();
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        eprintln!(
            "[BENCH] tofu-sql-authority::Session::fetch_all (5000 rows x 16 cols): {:.3} ms/call (checksum={})",
            elapsed_ms, checksum
        );
    }
}
