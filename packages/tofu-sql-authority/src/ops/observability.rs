//! `operation_domains/observability.py`: aggregate-log operations.

mod generated_unicode_simple_fold;

use rusqlite::functions::FunctionFlags;
use serde_json::{json, Value};

use super::{register as add, OperationSpec, Registry};
use crate::error::{OpResult, StorageError};
use crate::params;
use crate::payload::{char_len, integer, required_text, Payload};
use crate::session::{Row, Session, SqlValue};

pub fn register(registry: &mut Registry) {
    add(registry, "log_aggregate.flush", OperationSpec::command(false, log_aggregate_flush));
    add(registry, "log_aggregate.query", OperationSpec::query(log_aggregate_query));
}

// private port of lib/storage_authority_sql/operations_pkg/_runs.py::_optional_text; shared owner: workflows
fn optional_text(payload: &Payload, field: &str, default: &str, maximum: usize, scope: &str) -> OpResult<String> {
    match payload.get(field) {
        None => {
            if char_len(default) > maximum {
                return Err(StorageError::protocol(format!("Invalid {scope} {field}")).into());
            }
            Ok(default.to_owned())
        }
        Some(Value::String(value)) if char_len(value) <= maximum => Ok(value.clone()),
        Some(_) => Err(StorageError::protocol(format!("Invalid {scope} {field}")).into()),
    }
}

fn rows_json(rows: &[Row]) -> OpResult<Value> {
    Ok(Value::Array(rows.iter().map(Row::to_json).collect::<OpResult<Vec<_>>>()?))
}

fn log_aggregate_flush(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let rows = match payload.get("rows") {
        Some(Value::Array(rows)) if rows.len() <= 500 => rows,
        _ => return Err(StorageError::protocol("Invalid log aggregate batch").into()),
    };
    for item in rows {
        let Value::Object(item) = item else {
            return Err(StorageError::protocol("Invalid log aggregate row").into());
        };
        let values: Vec<SqlValue> = vec![
            required_text(item, "fingerprint", 64)?.into(),
            required_text(item, "level", 32)?.into(),
            optional_text(item, "logger", "", 256, "log aggregate")?.into(),
            optional_text(item, "template", "", 200, "log aggregate")?.into(),
            optional_text(item, "sample", "", 2000, "log aggregate")?.into(),
            integer(item, "count", None, Some(1), Some(1_000_000_000))?.into(),
            integer(item, "first_seen", None, Some(0), None)?.into(),
            integer(item, "last_seen", None, Some(0), None)?.into(),
        ];
        session.execute(
            "INSERT INTO log_aggregates(fingerprint, level, logger, template, sample, count, \
             first_seen, last_seen) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(fingerprint) DO UPDATE SET \
             count = log_aggregates.count + excluded.count, \
             last_seen = excluded.last_seen, sample = excluded.sample",
            &values,
        )?;
    }
    let mut swept = 0usize;
    match payload.get("cutoff_ms") {
        None | Some(Value::Null) => {}
        Some(cutoff) => {
            let Some(cutoff) = cutoff.as_i64().filter(|value| *value >= 0 && cutoff.is_number()) else {
                return Err(StorageError::protocol("Invalid log aggregate cutoff").into());
            };
            swept = session.execute(
                "DELETE FROM log_aggregates WHERE fingerprint IN (\
                 SELECT fingerprint FROM log_aggregates \
                 WHERE last_seen < ? ORDER BY last_seen LIMIT 500)",
                &params![cutoff],
            )?;
        }
    }
    Ok(json!({"flushed": rows.len(), "swept": swept}))
}

/// `simple_case_fold` (`generated_unicode_simple_fold.py`).
fn simple_case_fold(text: &str) -> String {
    text.chars()
        .map(|c| char::from_u32(generated_unicode_simple_fold::simple_case_fold(c as u32)).unwrap_or(c))
        .collect()
}

/// `adapters/search_support.py::simple_fold_column` for SQLite and PostgreSQL.
fn simple_fold_column(session: &Session<'_>, column: &str) -> OpResult<String> {
    let Some(connection) = session.sqlite_connection() else {
        return Ok(format!("LOWER({column})"));
    };
    connection.create_scalar_function(
        "tofu_simple_fold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let value = SqlValue::from(context.get_raw(0));
            Ok(match value {
                SqlValue::Null => None,
                SqlValue::Bool(flag) => Some(if flag { "true".to_owned() } else { "false".to_owned() }),
                SqlValue::Text(text) => Some(simple_case_fold(&text)),
                SqlValue::Integer(integer) => Some(integer.to_string()),
                SqlValue::Real(real) => Some(simple_case_fold(&crate::json::python_float_repr(real))),
                SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => {
                    Some(simple_case_fold(&format!("b{:?}", String::from_utf8_lossy(&bytes))))
                }
            })
        },
    )?;
    Ok(format!("tofu_simple_fold({column})"))
}

fn log_aggregate_query(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let level = optional_text(payload, "level", "", 32, "log aggregate")?;
    let sort = optional_text(payload, "sort", "count", 32, "log aggregate")?;
    let order = match sort.as_str() {
        "count" => "count DESC, last_seen DESC",
        "last_seen" => "last_seen DESC",
        "level" => "level ASC, count DESC",
        _ => return Err(StorageError::protocol("Invalid log aggregate sort").into()),
    };
    let limit = integer(payload, "limit", Some(100), Some(1), Some(500))?;
    let q = optional_text(payload, "q", "", 200, "log aggregate")?;
    let template = simple_fold_column(session, "template")?;
    let escaped = simple_case_fold(&q).replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    let pattern = format!("%{escaped}%");
    let where_clause = format!("WHERE (? = ? OR level = ?) AND (? = ? OR {template} LIKE ? ESCAPE '\\') ");
    let filter = params![&level, "", &level, &q, "", &pattern];
    let mut item_params = filter.to_vec();
    item_params.push(limit.into());
    let rows = session.fetch_all(
        &format!(
            "SELECT fingerprint, level, logger, template, sample, count, first_seen, last_seen FROM log_aggregates \
             {where_clause}ORDER BY {order} LIMIT ?"
        ),
        &item_params,
    )?;
    let totals = session.fetch_one(
        &format!("SELECT COUNT(*) AS n, COALESCE(SUM(count), 0) AS events FROM log_aggregates {where_clause}"),
        &filter,
    )?;
    let (total_rows, total_events) = match &totals {
        Some(row) => (row.int("n")?, row.int("events")?),
        None => (0, 0),
    };
    Ok(json!({"items": rows_json(&rows)?, "total_rows": total_rows, "total_events": total_events}))
}
