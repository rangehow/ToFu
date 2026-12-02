//! Declarative cross-backend plugin storage manifest validation.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::rpc::{RpcError, RpcResult};

fn manifest_err(msg: impl Into<String>) -> RpcError {
    RpcError::new("ManifestError", msg)
}

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_]{0,62}$").expect("valid regex"))
}

fn namespace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_.-]{2,127}$").expect("valid regex"))
}

fn val_to_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn check_name(val: Option<&Value>, label: &str) -> RpcResult<String> {
    let s = val_to_str(val);
    if !name_re().is_match(&s) {
        return Err(manifest_err(format!("invalid {label}")));
    }
    Ok(s)
}

fn is_valid_type(t: &str) -> bool {
    matches!(
        t,
        "string" | "integer" | "number" | "boolean" | "json" | "bytes" | "timestamp"
    )
}

fn is_valid_action(a: &str) -> bool {
    matches!(
        a,
        "get" | "list" | "put" | "delete" | "batch" | "legacy_scan"
    )
}

fn truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|v| v != 0)
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn validate_manifest(payload: &Value) -> RpcResult<Value> {
    let Some(value) = payload.get("value").and_then(Value::as_object) else {
        return Err(manifest_err("manifest must be an object"));
    };
    let namespace = val_to_str(value.get("namespace"));
    if !namespace_re().is_match(&namespace) {
        return Err(manifest_err("invalid namespace"));
    }
    let version = match value.get("version") {
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|&v| v >= 1)
            .ok_or_else(|| manifest_err("version must be a positive integer"))?,
        _ => return Err(manifest_err("version must be a positive integer")),
    };
    let Some(tables_in) = value.get("tables").and_then(Value::as_array) else {
        return Err(manifest_err("at least one table is required"));
    };
    if tables_in.is_empty() {
        return Err(manifest_err("at least one table is required"));
    }
    let Some(ops_in) = value.get("operations").and_then(Value::as_array) else {
        return Err(manifest_err("at least one operation is required"));
    };
    if ops_in.is_empty() {
        return Err(manifest_err("at least one operation is required"));
    }

    let mut tables = Vec::with_capacity(tables_in.len());
    let mut table_names: HashSet<String> = HashSet::new();
    for raw_table in tables_in {
        let Some(tobj) = raw_table.as_object() else {
            return Err(manifest_err("table must be an object"));
        };
        let table_name = check_name(tobj.get("name"), "table name")?;
        if !table_names.insert(table_name.clone()) {
            return Err(manifest_err("duplicate table"));
        }
        let Some(cols_in) = tobj.get("columns").and_then(Value::as_array) else {
            return Err(manifest_err(format!("{table_name}: columns are required")));
        };
        if cols_in.is_empty() {
            return Err(manifest_err(format!("{table_name}: columns are required")));
        }
        let mut columns = Vec::with_capacity(cols_in.len());
        let mut col_names: HashSet<String> = HashSet::new();
        for raw_col in cols_in {
            let Some(cobj) = raw_col.as_object() else {
                return Err(manifest_err(format!(
                    "{table_name}: column must be an object"
                )));
            };
            let col_name = check_name(cobj.get("name"), "column name")?;
            let col_type = val_to_str(cobj.get("type"));
            if !col_names.insert(col_name.clone()) || !is_valid_type(&col_type) {
                return Err(manifest_err(format!(
                    "{table_name}: invalid or duplicate column"
                )));
            }
            columns.push(json!({
                "name": col_name,
                "type": col_type,
                "required": truthy(cobj.get("required")),
            }));
        }
        let Some(pk_in) = tobj.get("primary_key").and_then(Value::as_array) else {
            return Err(manifest_err(format!(
                "{table_name}: exactly one primary key is required"
            )));
        };
        if pk_in.len() != 1 {
            return Err(manifest_err(format!(
                "{table_name}: exactly one primary key is required"
            )));
        }
        let pk_col = check_name(pk_in.first(), "primary key")?;
        if !col_names.contains(&pk_col) {
            return Err(manifest_err(format!("{table_name}: unknown primary key")));
        }
        let mut indexes = Vec::new();
        let raw_indexes = match tobj.get("indexes") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(a)) => a.as_slice(),
            _ => {
                return Err(manifest_err(format!(
                    "{table_name}: index must be an object"
                )))
            }
        };
        for raw_idx in raw_indexes {
            let Some(iobj) = raw_idx.as_object() else {
                return Err(manifest_err(format!(
                    "{table_name}: index must be an object"
                )));
            };
            let idx_name = check_name(iobj.get("name"), "index name")?;
            let Some(idx_cols_in) = iobj.get("columns").and_then(Value::as_array) else {
                return Err(manifest_err(format!("{table_name}: invalid index columns")));
            };
            if idx_cols_in.is_empty() {
                return Err(manifest_err(format!("{table_name}: invalid index columns")));
            }
            let mut idx_cols = Vec::with_capacity(idx_cols_in.len());
            for c in idx_cols_in {
                let cs = match c {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !col_names.contains(&cs) {
                    return Err(manifest_err(format!("{table_name}: invalid index columns")));
                }
                idx_cols.push(Value::String(cs));
            }
            indexes.push(json!({
                "name": idx_name,
                "columns": idx_cols,
                "unique": truthy(iobj.get("unique")),
            }));
        }
        tables.push(json!({
            "name": table_name,
            "columns": columns,
            "primary_key": [pk_col],
            "indexes": indexes,
        }));
    }

    let mut operations = Vec::with_capacity(ops_in.len());
    let mut op_names: HashSet<String> = HashSet::new();
    for raw_op in ops_in {
        let Some(oobj) = raw_op.as_object() else {
            return Err(manifest_err("operation must be an object"));
        };
        let name = check_name(oobj.get("name"), "operation name")?;
        let action = val_to_str(oobj.get("action"));
        let table_name = check_name(oobj.get("table"), "operation table")?;
        if !op_names.insert(name.clone())
            || !is_valid_action(&action)
            || !table_names.contains(&table_name)
        {
            return Err(manifest_err("invalid or duplicate operation"));
        }
        let expected_kind = if matches!(action.as_str(), "get" | "list" | "legacy_scan") {
            "query"
        } else {
            "command"
        };
        let kind_raw = val_to_str(oobj.get("kind"));
        let kind = if kind_raw.is_empty() {
            expected_kind.to_owned()
        } else {
            kind_raw
        };
        if kind != expected_kind {
            return Err(manifest_err(format!("{name}: action/kind mismatch")));
        }
        let limit_max = match oobj.get("limit_max") {
            None => 100_i64,
            Some(Value::Number(n)) => n
                .as_i64()
                .filter(|&v| (1..=1000).contains(&v))
                .ok_or_else(|| manifest_err(format!("{name}: limit_max must be 1..1000")))?,
            _ => return Err(manifest_err(format!("{name}: limit_max must be 1..1000"))),
        };
        let mut op_map = Map::new();
        op_map.insert("name".into(), Value::String(name.clone()));
        op_map.insert("kind".into(), Value::String(kind));
        op_map.insert("action".into(), Value::String(action.clone()));
        op_map.insert("table".into(), Value::String(table_name));
        op_map.insert("limit_max".into(), json!(limit_max));
        if action == "legacy_scan" {
            let legacy_table = check_name(oobj.get("legacy_table"), "legacy table")?;
            let Some(lcols_in) = oobj.get("legacy_columns").and_then(Value::as_array) else {
                return Err(manifest_err(format!("{name}: legacy columns are required")));
            };
            if lcols_in.is_empty() {
                return Err(manifest_err(format!("{name}: legacy columns are required")));
            }
            let mut lcols = Vec::with_capacity(lcols_in.len());
            let mut lcol_set = HashSet::new();
            for c in lcols_in {
                let cn = check_name(Some(c), "legacy column")?;
                if !lcol_set.insert(cn.clone()) {
                    return Err(manifest_err(format!("{name}: duplicate legacy column")));
                }
                lcols.push(cn);
            }
            let lorder = match oobj.get("legacy_order_by") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Err(manifest_err(format!("{name}: invalid legacy order")));
                        };
                        if !lcol_set.contains(s) {
                            return Err(manifest_err(format!("{name}: invalid legacy order")));
                        }
                        out.push(Value::String(s.to_owned()));
                    }
                    out
                }
                _ => return Err(manifest_err(format!("{name}: invalid legacy order"))),
            };
            op_map.insert("legacy_table".into(), Value::String(legacy_table));
            op_map.insert(
                "legacy_columns".into(),
                Value::Array(lcols.into_iter().map(Value::String).collect()),
            );
            op_map.insert("legacy_order_by".into(), Value::Array(lorder));
        }
        operations.push(Value::Object(op_map));
    }

    Ok(json!({
        "namespace": namespace,
        "version": version,
        "tables": tables,
        "operations": operations,
    }))
}

pub fn validate_document(payload: &Value) -> RpcResult<Value> {
    let Some(table) = payload.get("table").and_then(Value::as_object) else {
        return Err(manifest_err("table must be an object"));
    };
    let Some(value) = payload.get("value").and_then(Value::as_object) else {
        return Err(manifest_err("document must be an object"));
    };
    let Some(cols_arr) = table.get("columns").and_then(Value::as_array) else {
        return Err(manifest_err("table columns are required"));
    };
    let mut columns: HashMap<&str, (&str, bool)> = HashMap::new();
    for c in cols_arr {
        if let Some(co) = c.as_object() {
            let cname = co.get("name").and_then(Value::as_str).unwrap_or("");
            let ctype = co.get("type").and_then(Value::as_str).unwrap_or("");
            let req = co.get("required").and_then(Value::as_bool).unwrap_or(false);
            columns.insert(cname, (ctype, req));
        }
    }
    for k in value.keys() {
        if !columns.contains_key(k.as_str()) {
            return Err(manifest_err("document contains undeclared fields"));
        }
    }
    for (&name, &(expected, required)) in &columns {
        let Some(item) = value.get(name) else {
            if required {
                return Err(manifest_err(format!("missing required field: {name}")));
            }
            continue;
        };
        if item.is_null() {
            continue;
        }
        let is_b64_bytes = item
            .as_object()
            .is_some_and(|m| m.len() == 1 && m.get("__bytes_marker__") == Some(&Value::Bool(true)));
        let valid = match expected {
            "string" => item.is_string(),
            "integer" => item.as_i64().is_some() || item.as_u64().is_some(),
            "number" => item.is_number(),
            "boolean" => item.is_boolean(),
            "json" => !is_b64_bytes && !item.is_null(),
            "bytes" => item.is_string() || is_b64_bytes,
            "timestamp" => item.is_number() || item.is_string(),
            _ => false,
        };
        if !valid {
            return Err(manifest_err(format!("invalid type for field: {name}")));
        }
    }
    Ok(json!({"ok": true}))
}
