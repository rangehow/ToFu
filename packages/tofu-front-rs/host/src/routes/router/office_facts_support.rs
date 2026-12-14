use crate::routes::{sha256_hex, NativeRoutes, RouteStorageError};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use super::bindings::*;
use super::PAGE_ROWS;

pub(super) struct OfficeFactGroup {
    pub(super) facts: BTreeMap<String, Value>,
    pub(super) coverage: &'static str,
}

impl OfficeFactGroup {
    pub(super) fn record(&mut self, operation: &str, payload: &Value) -> Option<String> {
        let fact = tofu_channels_router::router::dispatch(operation, payload)
            .ok()
            .and_then(|wire| wire.get("fact").cloned());
        if let Some((key, fact)) = fact.and_then(|fact| {
            fact["key"]
                .as_str()
                .map(str::to_owned)
                .map(|key| (key, fact))
        }) {
            self.facts.insert(key.clone(), fact);
            Some(key)
        } else {
            self.coverage = "unavailable";
            None
        }
    }
}

pub(super) struct OfficeProjection {
    pub(super) busy: OfficeFactGroup,
    pub(super) reports: OfficeFactGroup,
    pub(super) decisions: OfficeFactGroup,
    pub(super) documents: OfficeFactGroup,
    pub(super) boards: OfficeFactGroup,
    pub(super) alarms: OfficeFactGroup,
    pub(super) board_bindings: BTreeMap<String, i64>,
    pub(super) coordinator_convs: std::collections::BTreeSet<String>,
}

pub(super) async fn list_namespace_records(
    routes: &NativeRoutes,
    owner_id: i64,
    namespace: &'static str,
    prefix: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let mut out = Vec::new();
    let mut after_key = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
        payload.insert("prefix".to_owned(), Value::String(prefix.to_owned()));
        payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        payload.insert("limit".to_owned(), Value::from(PAGE_ROWS as i64));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        let raw = routes.query("record.list", payload).await?;
        let rows = match raw {
            Value::Array(rows) => rows,
            Value::Null => break,
            _ => {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    format!("Invalid {namespace} record list"),
                    false,
                    None,
                    None,
                ));
            }
        };
        let count = rows.len();
        let mut last_key = String::new();
        for row in rows {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                last_key = k.to_owned();
            }
            out.push(row);
        }
        if count < PAGE_ROWS || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    Ok(out)
}

pub(super) async fn read_project_dispatch_assignments_for_office(
    routes: &NativeRoutes,
    owner_id: i64,
    project: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let mut head_p = Map::new();
    head_p.insert("user_id".to_owned(), Value::from(owner_id));
    head_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_p.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_p.insert("id".to_owned(), Value::String("root".to_owned()));
    let head = routes.query("project.dispatch.get", head_p).await?;
    let segmented_ready = head
        .get("value")
        .and_then(|v| v.get("state"))
        .and_then(Value::as_object)
        .is_some_and(|st| {
            st.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT)
                && matches!(
                    st.get("phase").and_then(Value::as_str),
                    Some("ready" | "copied")
                )
        });
    if segmented_ready {
        let mut list_p = Map::new();
        list_p.insert("user_id".to_owned(), Value::from(owner_id));
        list_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
        list_p.insert("collection".to_owned(), Value::String("indexes".to_owned()));
        list_p.insert(
            "prefix".to_owned(),
            Value::String("assignments:order:".to_owned()),
        );
        list_p.insert("reverse".to_owned(), Value::Bool(true));
        list_p.insert(
            "limit".to_owned(),
            Value::from(DISPATCH_INDEX_PAGE_ROWS as i64),
        );
        let entries = match routes.query("project.dispatch.list", list_p).await? {
            Value::Array(arr) => arr,
            Value::Null => Vec::new(),
            _ => return Ok(Vec::new()),
        };
        let payloads: Vec<Map<String, Value>> = entries
            .into_iter()
            .filter_map(|entry| {
                let aid = entry
                    .get("value")
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let mut get_p = Map::new();
                get_p.insert("user_id".to_owned(), Value::from(owner_id));
                get_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
                get_p.insert(
                    "collection".to_owned(),
                    Value::String("assignments".to_owned()),
                );
                get_p.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
                Some(get_p)
            })
            .collect();
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        let docs = routes.query_many("project.dispatch.get", payloads).await?;
        let rows: Vec<Value> = docs
            .into_iter()
            .filter_map(|doc| {
                doc.get("value")
                    .and_then(|v| v.get("record"))
                    .filter(|v| v.is_object())
                    .cloned()
            })
            .collect();
        return Ok(rows);
    }

    let legacy_key = format!("{owner_id}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_p = Map::new();
    legacy_p.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_p.insert("key".to_owned(), Value::String(legacy_key));
    legacy_p.insert("user_id".to_owned(), Value::from(owner_id));
    let raw = routes.query("record.get", legacy_p).await?;
    let Some(val) = raw.get("value").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Ok(Vec::new());
    };
    Ok(doc
        .get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}
