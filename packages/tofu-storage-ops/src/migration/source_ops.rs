//! Pure-Rust SQLite migration source admission/SQL builders and catalog/record helpers.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::migration::documents::{doc_record, record_chain_step};
use crate::rpc::{RpcError, RpcResult};

fn quote_ident(value: &str) -> RpcResult<String> {
    if value.is_empty() || value.contains('\0') || value.len() > 256 {
        return Err(RpcError::new(
            "MigrationSourceError",
            "invalid migration SQL identifier",
        ));
    }
    Ok(format!("\"{}\"", value.replace('"', "\"\"")))
}

fn str_vec<'a>(payload: &'a Value, key: &str) -> Vec<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn str_set<'a>(payload: &'a Value, key: &str) -> HashSet<&'a str> {
    str_vec(payload, key).into_iter().collect()
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn op_quote_ident(payload: &Value) -> RpcResult<Value> {
    let Some(s) = payload.get("value").and_then(Value::as_str) else {
        return Err(RpcError::new(
            "MigrationSourceError",
            "invalid migration SQL identifier",
        ));
    };
    Ok(Value::String(quote_ident(s)?))
}

pub fn op_check_query_plan(payload: &Value) -> RpcResult<Value> {
    let details = payload
        .get("details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let require_search = payload["require_search"].as_bool().unwrap_or(false);
    let upper: Vec<String> = details
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_uppercase)
        .collect();
    if require_search && !upper.iter().any(|d| d.contains("SEARCH ")) {
        return Err(RpcError::new(
            "MigrationSourceError",
            "migration query requires a source index",
        ));
    }
    if upper.iter().any(|d| d.contains("TEMP B-TREE")) {
        return Err(RpcError::new(
            "MigrationSourceError",
            "migration key order requires an unbounded sort",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn op_build_point_sql(payload: &Value) -> RpcResult<Value> {
    let table = payload["table"].as_str().unwrap_or("");
    let declared = str_set(payload, "declared");
    let primary = str_vec(payload, "primary");
    let key_columns = str_vec(payload, "key_columns");
    let columns = str_vec(payload, "columns");
    let max_key_cols = payload["max_key_columns"].as_u64().unwrap_or(8) as usize;
    let key_len = payload["key_len"].as_u64().unwrap_or(0) as usize;
    let key_types_ok = payload["key_types_ok"].as_bool().unwrap_or(false);
    let key_bytes = payload["key_bytes"].as_u64().unwrap_or(0);
    let max_row_bytes = payload["max_row_bytes"].as_u64().unwrap_or(0);

    let unique_cols: HashSet<&str> = columns.iter().copied().collect();
    if key_columns != primary
        || primary.is_empty()
        || primary.len() > max_key_cols
        || key_len != primary.len()
        || columns.is_empty()
        || unique_cols.len() != columns.len()
        || columns.iter().any(|c| !declared.contains(c))
        || !key_types_ok
        || key_bytes > max_row_bytes
    {
        return Err(RpcError::new(
            "MigrationSourceError",
            "migration lookup requires the exact declared primary key",
        ));
    }
    let selected = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<RpcResult<Vec<_>>>()?
        .join(",");
    let where_clause = primary
        .iter()
        .map(|c| Ok(format!("{}=?", quote_ident(c)?)))
        .collect::<RpcResult<Vec<_>>>()?
        .join(" AND ");
    let sql = format!(
        "SELECT {selected} FROM {} WHERE {where_clause} LIMIT 1",
        quote_ident(table)?
    );
    Ok(Value::String(sql))
}

pub fn op_build_rows_sql(payload: &Value) -> RpcResult<Value> {
    let table = payload["table"].as_str().unwrap_or("");
    let declared = str_set(payload, "declared");
    let primary = str_vec(payload, "primary");
    let key_columns = str_vec(payload, "key_columns");
    let columns = str_vec(payload, "columns");
    let max_key_cols = payload["max_key_columns"].as_u64().unwrap_or(8) as usize;
    let max_batch_rows = payload["max_batch_rows"].as_u64().unwrap_or(1024);
    let batch_rows = payload.get("batch_rows");
    let batch_ok = batch_rows
        .and_then(Value::as_i64)
        .is_some_and(|n| n >= 1 && (n as u64) <= max_batch_rows);
    let unique_cols: HashSet<&str> = columns.iter().copied().collect();
    if key_columns != primary
        || primary.is_empty()
        || primary.len() > max_key_cols
        || columns.is_empty()
        || unique_cols.len() != columns.len()
        || columns.iter().any(|c| !declared.contains(c))
        || primary.iter().any(|k| !unique_cols.contains(k))
        || !batch_ok
    {
        return Err(RpcError::new(
            "MigrationSourceError",
            "migration scan requires the exact declared primary key",
        ));
    }
    let max_row_bytes = payload["max_row_bytes"].as_u64().unwrap_or(u64::MAX);
    if payload["has_after"].as_bool().unwrap_or(false) {
        let after_len = payload["after_len"].as_u64().unwrap_or(0) as usize;
        let after_ok = payload["after_types_ok"].as_bool().unwrap_or(false);
        let after_bytes = payload["after_bytes"].as_u64().unwrap_or(0);
        if after_len != primary.len() || !after_ok || after_bytes > max_row_bytes {
            return Err(RpcError::new(
                "MigrationSourceError",
                "invalid migration resume key",
            ));
        }
    }
    let prefix_len = payload["prefix_len"].as_u64().unwrap_or(0) as usize;
    if payload["has_prefix"].as_bool().unwrap_or(false) {
        let prefix_ok = payload["prefix_types_ok"].as_bool().unwrap_or(false);
        let prefix_bytes = payload["prefix_bytes"].as_u64().unwrap_or(0);
        let prefix_matches = payload["prefix_matches_after"].as_bool().unwrap_or(true);
        if prefix_len == 0
            || prefix_len > primary.len()
            || !prefix_ok
            || prefix_bytes > max_row_bytes
            || !prefix_matches
        {
            return Err(RpcError::new(
                "MigrationSourceError",
                "invalid migration primary key prefix",
            ));
        }
    }
    let selected = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<RpcResult<Vec<_>>>()?
        .join(",");
    let quoted_keys = primary
        .iter()
        .map(|c| quote_ident(c))
        .collect::<RpcResult<Vec<_>>>()?;
    let ordered = quoted_keys.join(",");
    let placeholders = vec!["?"; quoted_keys.len()].join(",");
    let qtable = quote_ident(table)?;
    let prefix_clauses: Vec<String> = quoted_keys
        .iter()
        .take(prefix_len)
        .map(|k| format!("{k}=?"))
        .collect();
    let mk_sql = |with_after: bool| -> String {
        let mut clauses = prefix_clauses.clone();
        if with_after {
            clauses.push(format!("({ordered}) > ({placeholders})"));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        format!("SELECT {selected} FROM {qtable}{where_sql} ORDER BY {ordered} LIMIT ?")
    };
    Ok(json!({
        "initial_sql": mk_sql(false),
        "after_sql": mk_sql(true),
    }))
}

pub fn op_build_digest_sql(payload: &Value) -> RpcResult<Value> {
    let table = payload["table"].as_str().unwrap_or("");
    let declared = str_set(payload, "declared");
    let primary = str_vec(payload, "primary");
    let columns = str_vec(payload, "columns");
    let key_col = payload["key_column"].as_str().unwrap_or("");
    let unique_cols: HashSet<&str> = columns.iter().copied().collect();
    if primary != [key_col]
        || columns.is_empty()
        || !unique_cols.contains(key_col)
        || unique_cols.len() != columns.len()
        || columns.iter().any(|c| !declared.contains(c))
    {
        return Err(RpcError::new(
            "MigrationSourceError",
            "digest scan requires the exact declared primary key",
        ));
    }
    let selected = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<RpcResult<Vec<_>>>()?
        .join(",");
    let qtable = quote_ident(table)?;
    let qkey = quote_ident(key_col)?;
    let mode = payload["mode"].as_str().unwrap_or("scan");
    if mode == "point" {
        let Some(key_hex) = payload.get("key").and_then(Value::as_str) else {
            return Err(RpcError::new(
                "MigrationSourceError",
                "invalid SHA-256 migration key",
            ));
        };
        if !is_valid_sha256_hex(key_hex) {
            return Err(RpcError::new(
                "MigrationSourceError",
                "invalid SHA-256 migration key",
            ));
        }
        return Ok(json!({
            "sql": format!("SELECT {selected} FROM {qtable} WHERE {qkey}=? LIMIT 1"),
        }));
    }
    let max_batch = payload["max_batch_rows"].as_u64().unwrap_or(1024);
    let batch_ok = payload
        .get("batch_rows")
        .and_then(Value::as_i64)
        .is_some_and(|n| n >= 1 && (n as u64) <= max_batch);
    if !batch_ok {
        return Err(RpcError::new(
            "MigrationSourceError",
            "invalid digest scan batch size",
        ));
    }
    if let Some(after) = payload.get("after") {
        if !after.is_null() && !after.as_str().is_some_and(is_valid_sha256_hex) {
            return Err(RpcError::new(
                "MigrationSourceError",
                "invalid SHA-256 migration key",
            ));
        }
    }
    Ok(json!({
        "initial_sql": format!("SELECT {selected} FROM {qtable} ORDER BY {qkey} LIMIT ?"),
        "after_sql": format!("SELECT {selected} FROM {qtable} WHERE {qkey}> ? ORDER BY {qkey} LIMIT ?"),
    }))
}

pub fn op_build_blob_sql(payload: &Value) -> RpcResult<Value> {
    let table = payload["table"].as_str().unwrap_or("");
    let column = payload["column"].as_str().unwrap_or("");
    let declared = str_set(payload, "declared");
    let primary = str_vec(payload, "primary");
    let key_columns = str_vec(payload, "key_columns");
    let max_key_cols = payload["max_key_columns"].as_u64().unwrap_or(8) as usize;
    let key_len = payload["key_len"].as_u64().unwrap_or(0) as usize;
    let key_types_ok = payload["key_types_ok"].as_bool().unwrap_or(false);
    let key_bytes = payload["key_bytes"].as_u64().unwrap_or(0);
    let max_row_bytes = payload["max_row_bytes"].as_u64().unwrap_or(0);
    if !declared.contains(column)
        || key_columns != primary
        || primary.is_empty()
        || primary.len() > max_key_cols
        || key_len != primary.len()
        || !key_types_ok
        || key_bytes > max_row_bytes
    {
        return Err(RpcError::new(
            "MigrationSourceError",
            "blob lookup requires the exact declared primary key",
        ));
    }
    let Some(rowid) = ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|n| !declared.contains(n))
    else {
        return Err(RpcError::new(
            "MigrationSourceError",
            "migration blob requires an unshadowed SQLite rowid",
        ));
    };
    let where_clause = primary
        .iter()
        .map(|c| Ok(format!("{}=?", quote_ident(c)?)))
        .collect::<RpcResult<Vec<_>>>()?
        .join(" AND ");
    let qtable = quote_ident(table)?;
    let qcol = quote_ident(column)?;
    Ok(json!({
        "probe_sql": format!(
            "SELECT {rowid} AS blob_rowid, typeof({qcol}) AS value_type FROM {qtable} WHERE {where_clause} LIMIT 1"
        ),
        "default_sql": format!(
            "SELECT {qcol} FROM {qtable} WHERE {where_clause} LIMIT 1"
        ),
    }))
}

pub fn op_build_cell_metadata_sql(payload: &Value) -> RpcResult<Value> {
    let table = payload["table"].as_str().unwrap_or("");
    let declared = str_set(payload, "declared");
    let primary = str_vec(payload, "primary");
    let key_columns = str_vec(payload, "key_columns");
    let columns = str_vec(payload, "columns");
    let key_len = payload["key_len"].as_u64().unwrap_or(0) as usize;
    let key_types_ok = payload["key_types_ok"].as_bool().unwrap_or(false);
    let key_bytes = payload["key_bytes"].as_u64().unwrap_or(0);
    let max_row_bytes = payload["max_row_bytes"].as_u64().unwrap_or(0);
    let unique_cols: HashSet<&str> = columns.iter().copied().collect();
    if key_columns != primary
        || primary.is_empty()
        || key_len != primary.len()
        || columns.is_empty()
        || unique_cols.len() != columns.len()
        || columns.iter().any(|c| !declared.contains(c))
        || !key_types_ok
        || key_bytes > max_row_bytes
    {
        return Err(RpcError::new(
            "MigrationSourceError",
            "cell metadata requires the exact declared primary key",
        ));
    }
    let mut selected = Vec::with_capacity(columns.len() * 2);
    for (idx, col) in columns.iter().enumerate() {
        let q = quote_ident(col)?;
        selected.push(format!("typeof({q}) AS t{idx}"));
        selected.push(format!(
            "CASE WHEN typeof({q}) IN ('text','blob')  THEN NULL ELSE {q} END AS v{idx}"
        ));
    }
    let where_clause = primary
        .iter()
        .map(|c| Ok(format!("{}=?", quote_ident(c)?)))
        .collect::<RpcResult<Vec<_>>>()?
        .join(" AND ");
    let qtable = quote_ident(table)?;
    Ok(Value::String(format!(
        "SELECT {} FROM {qtable} WHERE {where_clause} LIMIT 1",
        selected.join(",")
    )))
}

/// Fused record document build + managed-namespace guard + record chain advance.
pub fn op_prepare_record(payload: &Value) -> RpcResult<Value> {
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::new("MigrationImportError", "row object is required"))?;
    let max_key = payload
        .get("max_entity_key_bytes")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(1024);
    let doc = doc_record(row, max_key)?;
    if let Some(ns) = doc.get("namespace").and_then(Value::as_str) {
        if payload["reject_dedicated"].as_bool().unwrap_or(false) {
            if ns == "task_results" {
                return Err(RpcError::new(
                    "MigrationImportError",
                    "task result row is outside the generic record domain",
                ));
            }
            if ns == "model.continuation.v1" {
                return Err(RpcError::new(
                    "MigrationImportError",
                    "continuation row is outside the generic record domain",
                ));
            }
        }
        let excluded_ns = str_set(payload, "excluded_namespaces");
        let excluded_pfx = str_vec(payload, "excluded_prefixes");
        if excluded_ns.contains(ns) || excluded_pfx.iter().any(|p| ns.starts_with(p)) {
            return Err(RpcError::new(
                "MigrationImportError",
                "record namespace requires a dedicated domain importer",
            ));
        }
    }
    let next_digest = if let Some(prev) = payload.get("previous_digest").and_then(Value::as_str) {
        Value::String(record_chain_step(prev, &doc)?)
    } else {
        Value::Null
    };
    Ok(json!({
        "document": doc,
        "next_digest": next_digest,
    }))
}

/// Validate one generic catalog scan page (row bounds, identity fields, strict ordering, cursor).
pub fn op_validate_catalog_page(payload: &Value) -> RpcResult<Value> {
    let page = payload.get("page").unwrap_or(&Value::Null);
    let max_rows = payload["max_rows"].as_u64().unwrap_or(128) as usize;
    let label = payload["label"].as_str().unwrap_or("catalog");
    let prefix = payload.get("prefix").and_then(Value::as_str);
    let cursor_mode = payload["cursor_mode"].as_str().unwrap_or("str_eq");
    let key_field = payload.get("key_field").and_then(Value::as_str);
    let allow_list_rows = payload["allow_list_rows"].as_bool().unwrap_or(false);
    let unique_check = payload["unique_check"].as_bool().unwrap_or(false);
    let inclusive_repeat = payload["inclusive_repeat"].as_bool().unwrap_or(false);
    let max_key_bytes = payload["max_entity_key_bytes"].as_u64().unwrap_or(1024) as usize;
    let allowed: Option<HashSet<&str>> = payload
        .get("allowed_fields")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect());

    let mut prev_str = payload["prev_str"].as_str().unwrap_or("").to_owned();
    let mut prev_bytes =
        hex::decode(payload["prev_bytes_hex"].as_str().unwrap_or("")).unwrap_or_default();
    let mut prev_int = payload["prev_int"].as_i64().unwrap_or(-1);

    let Some(pobj) = page.as_object() else {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    };
    let Some(rows) = pobj.get("rows").and_then(Value::as_array) else {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    };
    if rows.len() > max_rows {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    }

    let mut items: Vec<Value> = Vec::with_capacity(rows.len());
    let mut page_seen: HashSet<String> = HashSet::new();
    for row in rows {
        if allow_list_rows {
            if !row.is_object() && !row.is_array() {
                return Err(RpcError::new(
                    "MigrationImportError",
                    format!("invalid {label} catalog page"),
                ));
            }
            items.push(row.clone());
            continue;
        }
        let Some(robj) = row.as_object() else {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} catalog page"),
            ));
        };
        if let Some(ref af) = allowed {
            if robj.len() != af.len() || !af.iter().all(|k| robj.contains_key(*k)) {
                return Err(RpcError::new(
                    "MigrationImportError",
                    format!("invalid {label} catalog page"),
                ));
            }
        }
        if let Some(kf) = key_field {
            let val = robj.get(kf).unwrap_or(&Value::Null);
            if cursor_mode == "int" {
                let Some(n) = val.as_i64() else {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog page"),
                    ));
                };
                if val.is_boolean() || n <= 0 {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog page"),
                    ));
                }
                if n <= prev_int {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("{label} catalog order did not advance"),
                    ));
                }
                prev_int = n;
            } else {
                let Some(s) = val.as_str() else {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog page"),
                    ));
                };
                if unique_check {
                    if !page_seen.insert(s.to_owned()) {
                        return Err(RpcError::new(
                            "MigrationImportError",
                            format!("{label} catalog repeated an identity"),
                        ));
                    }
                } else if cursor_mode == "hex" {
                    let enc = s.as_bytes();
                    if enc <= prev_bytes.as_slice() {
                        if inclusive_repeat && enc == prev_bytes.as_slice() {
                            continue;
                        }
                        return Err(RpcError::new(
                            "MigrationImportError",
                            format!("{label} catalog order did not advance"),
                        ));
                    }
                    prev_bytes = enc.to_vec();
                } else {
                    if s <= prev_str.as_str() {
                        return Err(RpcError::new(
                            "MigrationImportError",
                            format!("{label} catalog order did not advance"),
                        ));
                    }
                    prev_str = s.to_owned();
                }
            }
            if allowed.as_ref().is_none_or(|af| af.len() == 1) {
                items.push(val.clone());
            } else {
                items.push(row.clone());
            }
        } else {
            items.push(row.clone());
        }
    }

    let following = pobj.get("cursor").cloned().unwrap_or(Value::Null);
    if !following.is_null() {
        if rows.is_empty() {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} catalog cursor"),
            ));
        }
        match cursor_mode {
            "int" => {
                if following.is_boolean() || following.as_i64() != Some(prev_int) {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("{label} catalog cursor did not advance"),
                    ));
                }
            }
            "hex" => {
                let pfx = prefix.unwrap_or("");
                let Some(s) = following.as_str() else {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog cursor"),
                    ));
                };
                let Some(rest) = s.strip_prefix(pfx) else {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog cursor"),
                    ));
                };
                let Ok(raw) = hex::decode(rest) else {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog cursor"),
                    ));
                };
                let cmp_ok = if inclusive_repeat {
                    raw.as_slice() >= prev_bytes.as_slice()
                } else {
                    raw.as_slice() > prev_bytes.as_slice()
                };
                if raw.is_empty() || raw.len() > max_key_bytes || !cmp_ok {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("{label} catalog did not advance"),
                    ));
                }
                if !inclusive_repeat {
                    prev_bytes = raw;
                }
            }
            "str_eq" => {
                let pfx = prefix.unwrap_or("");
                let ok = following
                    .as_str()
                    .and_then(|s| s.strip_prefix(pfx))
                    .is_some_and(|rest| rest == prev_str);
                if !ok {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("{label} catalog cursor did not advance"),
                    ));
                }
            }
            _ => {
                if !following.is_string() {
                    return Err(RpcError::new(
                        "MigrationImportError",
                        format!("invalid {label} catalog cursor"),
                    ));
                }
            }
        }
    }

    Ok(json!({
        "items": items,
        "next_cursor": following,
        "prev_int": prev_int,
        "prev_str": prev_str,
        "prev_bytes_hex": hex::encode(&prev_bytes),
    }))
}

/// Validate one `migration.record.scan` page with 2-byte big-endian `(namespace, key)` framing.
pub fn op_validate_record_catalog_page(payload: &Value) -> RpcResult<Value> {
    let page = payload.get("page").unwrap_or(&Value::Null);
    let max_rows = payload["max_rows"].as_u64().unwrap_or(128) as usize;
    let label = payload["label"].as_str().unwrap_or("migration record");
    let cursor = payload.get("cursor").and_then(Value::as_str);
    let mut previous =
        hex::decode(payload["previous_hex"].as_str().unwrap_or("")).unwrap_or_default();

    let Some(pobj) = page.as_object() else {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    };
    let Some(records) = pobj.get("records").and_then(Value::as_array) else {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    };
    if records.len() > max_rows {
        return Err(RpcError::new(
            "MigrationImportError",
            format!("invalid {label} catalog page"),
        ));
    }
    let mut items: Vec<Value> = Vec::with_capacity(records.len());
    for rec in records {
        let Some(robj) = rec.as_object() else {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} catalog identity"),
            ));
        };
        if robj.len() != 2 {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} catalog identity"),
            ));
        }
        let (Some(ns), Some(key)) = (
            robj.get("namespace").and_then(Value::as_str),
            robj.get("key").and_then(Value::as_str),
        ) else {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} catalog identity"),
            ));
        };
        let enc_ns = ns.as_bytes();
        if enc_ns.len() > 65535 {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("invalid {label} namespace"),
            ));
        }
        let mut encoded = Vec::with_capacity(2 + enc_ns.len() + key.len());
        encoded.extend_from_slice(&(enc_ns.len() as u16).to_be_bytes());
        encoded.extend_from_slice(enc_ns);
        encoded.extend_from_slice(key.as_bytes());
        if encoded <= previous {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("{label} catalog order did not advance"),
            ));
        }
        previous = encoded;
        items.push(rec.clone());
    }
    let following = pobj.get("cursor").cloned().unwrap_or(Value::Null);
    if !following.is_null() {
        let prev_hex = hex::encode(&previous);
        let ok = !records.is_empty()
            && following
                .as_str()
                .is_some_and(|s| s == prev_hex && Some(s) != cursor);
        if !ok {
            return Err(RpcError::new(
                "MigrationImportError",
                format!("{label} catalog cursor did not advance"),
            ));
        }
    }
    Ok(json!({
        "records": items,
        "next_cursor": following,
        "previous_hex": hex::encode(&previous),
    }))
}

/// Validate one `conversation.list` catalog page and compute next `(before_updated_at, before_id)`.
pub fn op_validate_conversation_page(payload: &Value) -> RpcResult<Value> {
    let page = payload.get("page").unwrap_or(&Value::Null);
    let max_rows = payload["max_rows"].as_u64().unwrap_or(128) as usize;
    let prev_updated = payload.get("before_updated_at").and_then(Value::as_i64);
    let prev_id = payload["before_id"].as_str().unwrap_or("");
    let Some(pobj) = page.as_object() else {
        return Err(RpcError::new(
            "MigrationImportError",
            "conversation.list did not return a catalog page",
        ));
    };
    let Some(items) = pobj.get("items").and_then(Value::as_array) else {
        return Err(RpcError::new(
            "MigrationImportError",
            "conversation.list did not return a catalog page",
        ));
    };
    let Some(has_more) = pobj.get("has_more").and_then(Value::as_bool) else {
        return Err(RpcError::new(
            "MigrationImportError",
            "conversation.list did not return a catalog page",
        ));
    };
    if items.len() > max_rows {
        return Err(RpcError::new(
            "MigrationImportError",
            "conversation.list did not return a catalog page",
        ));
    }
    if has_more && items.is_empty() {
        return Err(RpcError::new(
            "MigrationImportError",
            "conversation catalog page did not advance",
        ));
    }
    if let Some(tc) = pobj.get("total_count") {
        if tc.is_boolean() || tc.as_i64().is_none() {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        }
    }
    let mut ids: Vec<String> = Vec::with_capacity(items.len());
    let mut page_seen: HashSet<String> = HashSet::new();
    for item in items {
        let Some(iobj) = item.as_object() else {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        };
        let msgs_ok = match iobj.get("messages") {
            None | Some(Value::Null) => true,
            Some(Value::Array(a)) if a.is_empty() => true,
            _ => false,
        };
        if !msgs_ok {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        }
        let id = iobj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                iobj.get("metadata")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        let Some(id) = id else {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        };
        if !page_seen.insert(id.to_owned()) {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        }
        ids.push(id.to_owned());
    }
    let mut next_updated = Value::Null;
    let mut next_id = Value::Null;
    if has_more {
        let last = items.last().and_then(Value::as_object).unwrap();
        let Some(md) = last.get("metadata").and_then(Value::as_object) else {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation.list catalog is invalid",
            ));
        };
        let nu = md
            .get("updated_at")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64);
        let nid = last
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                md.get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        let (Some(nu), Some(nid)) = (nu, nid) else {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation catalog page did not advance",
            ));
        };
        if prev_updated == Some(nu) && prev_id == nid {
            return Err(RpcError::new(
                "MigrationImportError",
                "conversation catalog page did not advance",
            ));
        }
        next_updated = json!(nu);
        next_id = json!(nid);
    }
    Ok(json!({
        "ids": ids,
        "has_more": has_more,
        "total_count": pobj.get("total_count").cloned().unwrap_or(Value::Null),
        "next_updated_at": next_updated,
        "next_id": next_id,
    }))
}

/// Validate one `migration.trash.scan` or `migration.trash.turn.scan` page.
pub fn op_validate_trash_page(payload: &Value) -> RpcResult<Value> {
    let kind = payload["kind"].as_str().unwrap_or("trash");
    let page = payload.get("page").unwrap_or(&Value::Null);
    let cursor = payload.get("cursor").and_then(Value::as_str);
    let expect_complete = payload["expect_complete"].as_bool().unwrap_or(false);
    let mut previous =
        hex::decode(payload["previous_hex"].as_str().unwrap_or("")).unwrap_or_default();

    let Some(pobj) = page.as_object() else {
        let msg = if kind == "turn" {
            "invalid trash Turn catalog"
        } else {
            "invalid trash catalog"
        };
        return Err(RpcError::new("MigrationImportError", msg));
    };
    let Some(rows) = pobj.get("rows").and_then(Value::as_array) else {
        let msg = if kind == "turn" {
            "invalid trash Turn catalog"
        } else {
            "invalid trash catalog"
        };
        return Err(RpcError::new("MigrationImportError", msg));
    };
    if rows.len() > 128 {
        let msg = if kind == "turn" {
            "invalid trash Turn catalog"
        } else {
            "invalid trash catalog"
        };
        return Err(RpcError::new("MigrationImportError", msg));
    }
    let mut pending = Value::Null;
    if kind != "turn" {
        let Some(p) = pobj.get("pending_conversation_id") else {
            return Err(RpcError::new(
                "MigrationImportError",
                "trash catalog omits pending state",
            ));
        };
        if !p.is_null() {
            if !p.is_string() || expect_complete {
                return Err(RpcError::new(
                    "MigrationImportError",
                    "pending trash has no source or remains at completion",
                ));
            }
            pending = p.clone();
        }
    }
    let key_name = if kind == "turn" {
        "id"
    } else {
        "conversation_id"
    };
    let id_err = if kind == "turn" {
        "invalid trash Turn catalog identity"
    } else {
        "invalid trash catalog identity"
    };
    let mut ids: Vec<String> = Vec::with_capacity(rows.len());
    for item in rows {
        let Some(iobj) = item.as_object() else {
            return Err(RpcError::new("MigrationImportError", id_err));
        };
        if iobj.len() != 1 {
            return Err(RpcError::new("MigrationImportError", id_err));
        }
        let Some(id) = iobj.get(key_name).and_then(Value::as_str) else {
            return Err(RpcError::new("MigrationImportError", id_err));
        };
        if kind != "turn" {
            let enc = id.as_bytes();
            if enc <= previous.as_slice() {
                return Err(RpcError::new("MigrationImportError", id_err));
            }
            previous = enc.to_vec();
        }
        ids.push(id.to_owned());
    }
    let following = pobj.get("cursor").cloned().unwrap_or(Value::Null);
    if !following.is_null() {
        let adv_err = if kind == "turn" {
            "trash Turn catalog failed to advance"
        } else {
            "trash catalog failed to advance"
        };
        if !following.is_string() || following.as_str() == cursor || rows.is_empty() {
            return Err(RpcError::new("MigrationImportError", adv_err));
        }
    }
    Ok(json!({
        "ids": ids,
        "pending_conversation_id": pending,
        "next_cursor": following,
        "previous_hex": hex::encode(&previous),
    }))
}

/// Build the ordered rollback-safety certification verdict from plan domains & checkpoint entries.
pub fn op_certify_rollback_verdict(payload: &Value) -> RpcResult<Value> {
    let domains = str_vec(payload, "domains");
    let entries = payload
        .get("entries")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut complete: Vec<&str> = Vec::new();
    let mut incomplete: Vec<&str> = Vec::new();
    let mut unchanged: Vec<&str> = Vec::new();
    for name in domains {
        match entries.get(name) {
            Some(Value::Object(obj)) => {
                if obj
                    .get("complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    complete.push(name);
                } else {
                    incomplete.push(name);
                }
            }
            _ => unchanged.push(name),
        }
    }
    Ok(json!({
        "rollbackSafe": true,
        "sourceUntouched": true,
        "completeDomains": complete,
        "incompleteDomains": incomplete,
        "unchangedDomains": unchanged,
    }))
}
