//! Declarative plugin storage manifests with append-only version migration.
//!
//! One owner-scoped document per namespace carries the normalized manifest as
//! canonical JSON (sorted keys), so the legacy byte-equality redefinition
//! check is reproduced exactly. Validation, version ordering, and the
//! append-only walk mirror `packages/tofu-storage-client/src` and
//! `packages/tofu-sql-authority/src`; every semantic rejection
//! surfaces as the typed `plugin_storage_incompatible` error.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;

use serde_json::{json, Map, Value};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{MAX_PLUGIN_MANIFEST_BYTES, PLUGIN_MANIFEST_DOCUMENT_NAMESPACE};
use crate::versioned_document::{self, PutRequest};

const LOGICAL_NAMESPACE: &str = "plugin_manifests";

const COLUMN_TYPES: [&str; 7] = [
    "string",
    "integer",
    "number",
    "boolean",
    "json",
    "bytes",
    "timestamp",
];
const ACTIONS: [&str; 6] = ["get", "list", "put", "delete", "batch", "legacy_scan"];

#[derive(Clone, Copy, Debug)]
pub(crate) struct PluginIncompatible;

impl fmt::Display for PluginIncompatible {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("plugin storage manifest is incompatible")
    }
}

impl std::error::Error for PluginIncompatible {}

pub(crate) fn incompatible() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, PluginIncompatible)
}

pub(crate) fn is_incompatible(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<PluginIncompatible>())
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn python_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(value) => value.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !python_falsy(value))
}

fn absent() -> &'static Value {
    &Value::Null
}

// Legacy `_NAME`: ^[a-z][a-z0-9_]{0,62}$ — every accepted name is ASCII, so
// byte length equals the regex's code-point length.
fn valid_name(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 || !bytes[0].is_ascii_lowercase() {
        return None;
    }
    if !bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
    {
        return None;
    }
    Some(text.to_owned())
}

// Legacy `_NAMESPACE`: ^[a-z][a-z0-9_.-]{2,127}$ — 3..=128 code points total.
fn valid_namespace(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let bytes = text.as_bytes();
    if !(3..=128).contains(&bytes.len()) || !bytes[0].is_ascii_lowercase() {
        return None;
    }
    if !bytes[1..].iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(*byte, b'_' | b'.' | b'-')
    }) {
        return None;
    }
    Some(text.to_owned())
}

fn required_array<'a>(object: &'a Map<String, Value>, field: &str) -> io::Result<&'a Vec<Value>> {
    object
        .get(field)
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(incompatible)
}

fn validate_table(raw: &Value) -> io::Result<Value> {
    let raw = raw.as_object().ok_or_else(incompatible)?;
    let table_name = valid_name(raw.get("name").unwrap_or(absent())).ok_or_else(incompatible)?;
    let columns_in = required_array(raw, "columns")?;
    let mut columns = Vec::with_capacity(columns_in.len());
    let mut column_names: HashSet<String> = HashSet::new();
    for raw_column in columns_in {
        let raw_column = raw_column.as_object().ok_or_else(incompatible)?;
        let column_name =
            valid_name(raw_column.get("name").unwrap_or(absent())).ok_or_else(incompatible)?;
        let column_type = raw_column.get("type").and_then(Value::as_str).unwrap_or("");
        if column_names.contains(&column_name) || !COLUMN_TYPES.contains(&column_type) {
            return Err(incompatible());
        }
        column_names.insert(column_name.clone());
        columns.push(json!({
            "name": column_name,
            "type": column_type,
            "required": truthy(raw_column.get("required")),
        }));
    }
    let primary_key_in = raw
        .get("primary_key")
        .and_then(Value::as_array)
        .filter(|key| key.len() == 1)
        .ok_or_else(incompatible)?;
    let primary_key = valid_name(&primary_key_in[0]).ok_or_else(incompatible)?;
    if !column_names.contains(&primary_key) {
        return Err(incompatible());
    }
    let mut indexes = Vec::new();
    match raw.get("indexes") {
        None => {}
        Some(value) if python_falsy(value) => {}
        Some(Value::Array(raw_indexes)) => {
            for raw_index in raw_indexes {
                let raw_index = raw_index.as_object().ok_or_else(incompatible)?;
                let index_name = valid_name(raw_index.get("name").unwrap_or(absent()))
                    .ok_or_else(incompatible)?;
                let index_columns_in = raw_index
                    .get("columns")
                    .and_then(Value::as_array)
                    .filter(|items| !items.is_empty())
                    .ok_or_else(incompatible)?;
                let mut index_columns = Vec::with_capacity(index_columns_in.len());
                for column in index_columns_in {
                    let column = column
                        .as_str()
                        .filter(|column| column_names.contains(*column))
                        .ok_or_else(incompatible)?;
                    index_columns.push(Value::from(column));
                }
                indexes.push(json!({
                    "name": index_name,
                    "columns": index_columns,
                    "unique": truthy(raw_index.get("unique")),
                }));
            }
        }
        Some(_) => return Err(incompatible()),
    }
    Ok(json!({
        "name": table_name,
        "columns": columns,
        "primary_key": [primary_key],
        "indexes": indexes,
    }))
}

fn validate_operation(raw: &Value, table_names: &HashSet<String>) -> io::Result<Value> {
    let raw = raw.as_object().ok_or_else(incompatible)?;
    let name = valid_name(raw.get("name").unwrap_or(absent())).ok_or_else(incompatible)?;
    let action = raw.get("action").and_then(Value::as_str).unwrap_or("");
    let table_name = valid_name(raw.get("table").unwrap_or(absent())).ok_or_else(incompatible)?;
    if !ACTIONS.contains(&action) || !table_names.contains(&table_name) {
        return Err(incompatible());
    }
    let expected_kind = if matches!(action, "get" | "list" | "legacy_scan") {
        "query"
    } else {
        "command"
    };
    match raw.get("kind") {
        None => {}
        Some(value) if python_falsy(value) => {}
        Some(Value::String(value)) if value == expected_kind => {}
        Some(_) => return Err(incompatible()),
    }
    // Python accepts bool as int: True passes 1 <= limit_max <= 1000 and is
    // retained verbatim in the normalized manifest; False fails the range.
    let limit_max = match raw.get("limit_max") {
        None => Value::from(100_u64),
        Some(Value::Bool(true)) => Value::Bool(true),
        Some(value @ Value::Number(_)) => {
            value
                .as_u64()
                .filter(|limit| (1..=1000).contains(limit))
                .ok_or_else(incompatible)?;
            value.clone()
        }
        Some(_) => return Err(incompatible()),
    };
    let mut operation = Map::new();
    operation.insert("name".to_owned(), Value::from(name));
    operation.insert("kind".to_owned(), Value::from(expected_kind));
    operation.insert("action".to_owned(), Value::from(action));
    operation.insert("table".to_owned(), Value::from(table_name));
    operation.insert("limit_max".to_owned(), limit_max);
    if action == "legacy_scan" {
        let legacy_table =
            valid_name(raw.get("legacy_table").unwrap_or(absent())).ok_or_else(incompatible)?;
        let legacy_columns_in = required_array(raw, "legacy_columns")?;
        let mut legacy_columns = Vec::with_capacity(legacy_columns_in.len());
        for column in legacy_columns_in {
            legacy_columns.push(valid_name(column).ok_or_else(incompatible)?);
        }
        if legacy_columns.iter().collect::<HashSet<_>>().len() != legacy_columns.len() {
            return Err(incompatible());
        }
        let legacy_order_by = match raw.get("legacy_order_by") {
            None => Vec::new(),
            Some(value) if python_falsy(value) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut order = Vec::with_capacity(items.len());
                for column in items {
                    let column = column
                        .as_str()
                        .filter(|column| {
                            legacy_columns.iter().any(|known| known.as_str() == *column)
                        })
                        .ok_or_else(incompatible)?;
                    order.push(Value::from(column));
                }
                order
            }
            Some(_) => return Err(incompatible()),
        };
        operation.insert("legacy_table".to_owned(), Value::from(legacy_table));
        operation.insert(
            "legacy_columns".to_owned(),
            Value::Array(legacy_columns.into_iter().map(Value::from).collect()),
        );
        operation.insert("legacy_order_by".to_owned(), Value::Array(legacy_order_by));
    }
    Ok(Value::Object(operation))
}

pub(crate) fn validate_manifest(value: &Value) -> io::Result<Value> {
    let object = value.as_object().ok_or_else(incompatible)?;
    let namespace =
        valid_namespace(object.get("namespace").unwrap_or(absent())).ok_or_else(incompatible)?;
    // Python requires an arbitrary-precision non-bool int >= 1; serde_json
    // integers beyond u64 parse as f64 and fall into the rejection window.
    let version = object
        .get("version")
        .and_then(Value::as_u64)
        .filter(|version| *version >= 1)
        .ok_or_else(incompatible)?;
    let tables_in = required_array(object, "tables")?;
    let operations_in = required_array(object, "operations")?;
    let mut tables = Vec::with_capacity(tables_in.len());
    let mut table_names: HashSet<String> = HashSet::new();
    for raw_table in tables_in {
        let table = validate_table(raw_table)?;
        let name = table["name"]
            .as_str()
            .expect("validated table name")
            .to_owned();
        if !table_names.insert(name) {
            return Err(incompatible());
        }
        tables.push(table);
    }
    let mut operations = Vec::with_capacity(operations_in.len());
    let mut operation_names: HashSet<String> = HashSet::new();
    for raw_operation in operations_in {
        let operation = validate_operation(raw_operation, &table_names)?;
        let name = operation["name"]
            .as_str()
            .expect("validated operation name")
            .to_owned();
        if !operation_names.insert(name) {
            return Err(incompatible());
        }
        operations.push(operation);
    }
    Ok(json!({
        "namespace": namespace,
        "version": version,
        "tables": tables,
        "operations": operations,
    }))
}

// Python equality for JSON values: bool coerces to int (True == 1), and int
// equals float numerically (1 == 1.0). Only manifests with the legacy
// `limit_max: true` quirk ever exercise the coercion arms.
pub(crate) fn python_value_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        (Value::Bool(left), Value::Number(right)) | (Value::Number(right), Value::Bool(left)) => {
            right.as_f64() == Some(if *left { 1.0 } else { 0.0 })
        }
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left, right)| python_value_eq(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| python_value_eq(value, other))
                })
        }
        _ => false,
    }
}

fn named_items<'a>(value: &'a Value, field: &str) -> HashMap<&'a str, &'a Value> {
    let mut items = HashMap::new();
    if let Some(array) = value.get(field).and_then(Value::as_array) {
        for item in array {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                // Dict construction keeps the last duplicate, matching Python.
                items.insert(name, item);
            }
        }
    }
    items
}

fn append_only_compatible(previous: &Value, upgraded: &Value) -> bool {
    let upgraded_tables = named_items(upgraded, "tables");
    let previous_tables = previous
        .get("tables")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for table in &previous_tables {
        let Some(name) = table.get("name").and_then(Value::as_str) else {
            return false;
        };
        let Some(upgraded_table) = upgraded_tables.get(name) else {
            return false;
        };
        let empty_columns = Vec::new();
        let old_columns = table
            .get("columns")
            .and_then(Value::as_array)
            .unwrap_or(&empty_columns);
        let new_columns = upgraded_table
            .get("columns")
            .and_then(Value::as_array)
            .unwrap_or(&empty_columns);
        if new_columns.len() < old_columns.len()
            || !old_columns
                .iter()
                .zip(new_columns.iter())
                .all(|(old, new)| python_value_eq(old, new))
        {
            return false;
        }
        if !python_value_eq(
            upgraded_table.get("primary_key").unwrap_or(absent()),
            table.get("primary_key").unwrap_or(absent()),
        ) {
            return false;
        }
        let old_indexes = named_items(table, "indexes");
        let new_indexes = named_items(upgraded_table, "indexes");
        for (index_name, definition) in &old_indexes {
            match new_indexes.get(index_name) {
                Some(upgraded_index) if python_value_eq(upgraded_index, definition) => {}
                _ => return false,
            }
        }
        if new_columns[old_columns.len()..]
            .iter()
            .any(|column| truthy(column.get("required")))
        {
            return false;
        }
        let empty_indexes = Vec::new();
        if upgraded_table
            .get("indexes")
            .and_then(Value::as_array)
            .unwrap_or(&empty_indexes)
            .iter()
            .any(|index| {
                truthy(index.get("unique"))
                    && index
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !old_indexes.contains_key(name))
            })
        {
            return false;
        }
    }
    let upgraded_operations = named_items(upgraded, "operations");
    let previous_operations = previous
        .get("operations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for operation in &previous_operations {
        let Some(name) = operation.get("name").and_then(Value::as_str) else {
            return false;
        };
        match upgraded_operations.get(name) {
            Some(upgraded_operation) if python_value_eq(upgraded_operation, operation) => {}
            _ => return false,
        }
    }
    true
}

fn document_key(transaction: &AuthorityTransaction, namespace: &str) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        PLUGIN_MANIFEST_DOCUMENT_NAMESPACE,
        namespace.as_bytes(),
    )
}

pub(crate) fn read_manifest(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
) -> io::Result<Option<Vec<u8>>> {
    versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &document_key(transaction, namespace)?,
        LOGICAL_NAMESPACE,
        namespace,
        transaction.owner_user_id(),
        MAX_PLUGIN_MANIFEST_BYTES,
    )
}

pub(crate) fn register(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    manifest_json: &[u8],
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let value: Value = serde_json::from_slice(manifest_json)
        .map_err(|_| invalid_data("plugin manifest step is malformed"))?;
    let manifest = validate_manifest(&value)?;
    let canonical = serde_json::to_vec(&manifest)
        .map_err(|_| invalid_data("plugin manifest cannot be encoded"))?;
    if canonical.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "plugin manifest exceeds its bound",
        ));
    }
    let namespace = manifest["namespace"]
        .as_str()
        .expect("validated namespace")
        .to_owned();
    let version = manifest["version"].as_u64().expect("validated version");
    if let Some(current_bytes) = read_manifest(database, transaction, &namespace)? {
        let current: Value = serde_json::from_slice(&current_bytes)
            .map_err(|_| invalid_data("stored plugin manifest is malformed"))?;
        let current_version = current
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_data("stored plugin manifest version is malformed"))?;
        if version < current_version {
            return Err(incompatible());
        }
        if version == current_version && current_bytes != canonical {
            return Err(incompatible());
        }
        if version > current_version && !append_only_compatible(&current, &manifest) {
            return Err(incompatible());
        }
    }
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: document_key(transaction, &namespace)?,
            namespace: LOGICAL_NAMESPACE.to_owned(),
            logical_key: namespace.clone(),
            value_json: canonical,
            expected_version: None,
            updated_at_ms: now_ms,
        },
        transaction.owner_user_id(),
        MAX_PLUGIN_MANIFEST_BYTES,
    )?;
    serde_json::to_vec(&json!({"namespace": namespace, "version": version}))
        .map_err(|_| invalid_data("plugin register response cannot be encoded"))
}

pub(crate) fn manifest_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
) -> io::Result<Vec<u8>> {
    // The legacy str() coercion maps a missing/empty namespace to a lookup
    // that can never hit; short-circuit it to the same miss.
    if namespace.is_empty() {
        return Ok(b"null".to_vec());
    }
    Ok(read_manifest(database, transaction, namespace)?.unwrap_or_else(|| b"null".to_vec()))
}

#[cfg(test)]
#[path = "plugin_tests.rs"]
mod tests;
