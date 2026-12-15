use crate::routes::{sha256_hex, NativeRoutes, RouteStorageError};
use futures_util::future::join_all;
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
    /// Every non-coordinator conversation whose state changes affect the Office
    /// projection: assigned/known Workers, currently busy conversations, and
    /// conversations with open decisions or alarms.
    pub(super) tracked_convs: std::collections::BTreeSet<String>,
}

impl OfficeProjection {
    pub(super) fn is_tracked(&self, conv_id: &str) -> bool {
        self.coordinator_convs.contains(conv_id) || self.tracked_convs.contains(conv_id)
    }

    pub(super) fn all_tracked_convs(&self) -> impl Iterator<Item = &String> {
        self.coordinator_convs
            .iter()
            .chain(self.tracked_convs.iter())
    }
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

fn dispatch_head_segmented_ready(head: &Value) -> bool {
    head.get("value")
        .and_then(|v| v.get("state"))
        .and_then(Value::as_object)
        .is_some_and(|st| {
            st.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT)
                && matches!(
                    st.get("phase").and_then(Value::as_str),
                    Some("ready" | "copied")
                )
        })
}

fn dispatch_assignment_index_list_payload(owner_id: i64, project: &str) -> Map<String, Value> {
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
    list_p
}

fn dispatch_assignment_get_payload(owner_id: i64, project: &str, aid: &str) -> Map<String, Value> {
    let mut get_p = Map::new();
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    get_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
    get_p.insert(
        "collection".to_owned(),
        Value::String("assignments".to_owned()),
    );
    get_p.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
    get_p
}

fn dispatch_legacy_record_payload(owner_id: i64, project: &str) -> Map<String, Value> {
    let legacy_key = format!("{owner_id}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_p = Map::new();
    legacy_p.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_p.insert("key".to_owned(), Value::String(legacy_key));
    legacy_p.insert("user_id".to_owned(), Value::from(owner_id));
    legacy_p
}

fn decode_legacy_dispatch_assignments(raw: &Value) -> Vec<Value> {
    let Some(val) = raw.get("value").and_then(Value::as_object) else {
        return Vec::new();
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Vec::new();
    };
    doc.get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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
    if dispatch_head_segmented_ready(&head) {
        let list_p = dispatch_assignment_index_list_payload(owner_id, project);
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
                Some(dispatch_assignment_get_payload(owner_id, project, aid))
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

    let raw = routes
        .query(
            "record.get",
            dispatch_legacy_record_payload(owner_id, project),
        )
        .await?;
    Ok(decode_legacy_dispatch_assignments(&raw))
}

/// Batched cross-project read for office facts: collapses 3*P per-project
/// dispatch RPCs into at most 3 `query_many` exchanges while preserving exact
/// per-project error isolation on any batch failure.
pub(super) async fn read_project_dispatch_assignments_for_office_batch(
    routes: &NativeRoutes,
    owner_id: i64,
    projects: &[String],
) -> Vec<Result<Vec<Value>, RouteStorageError>> {
    if projects.is_empty() {
        return Vec::new();
    }
    if projects.len() == 1 {
        return vec![
            read_project_dispatch_assignments_for_office(routes, owner_id, &projects[0]).await,
        ];
    }

    let head_payloads: Vec<Map<String, Value>> = projects
        .iter()
        .map(|project| {
            let mut head_p = Map::new();
            head_p.insert("user_id".to_owned(), Value::from(owner_id));
            head_p.insert("project_path".to_owned(), Value::String(project.clone()));
            head_p.insert("collection".to_owned(), Value::String("head".to_owned()));
            head_p.insert("id".to_owned(), Value::String("root".to_owned()));
            head_p
        })
        .collect();
    let Ok(heads) = routes
        .query_many("project.dispatch.get", head_payloads)
        .await
    else {
        return join_all(
            projects
                .iter()
                .map(|p| read_project_dispatch_assignments_for_office(routes, owner_id, p)),
        )
        .await;
    };

    let mut segmented_indices = Vec::new();
    let mut legacy_indices = Vec::new();
    for (idx, head) in heads.iter().enumerate() {
        if dispatch_head_segmented_ready(head) {
            segmented_indices.push(idx);
        } else {
            legacy_indices.push(idx);
        }
    }

    let list_fut = async {
        if segmented_indices.is_empty() {
            return Ok(Vec::new());
        }
        let payloads: Vec<Map<String, Value>> = segmented_indices
            .iter()
            .map(|&idx| dispatch_assignment_index_list_payload(owner_id, &projects[idx]))
            .collect();
        routes.query_many("project.dispatch.list", payloads).await
    };
    let legacy_fut = async {
        if legacy_indices.is_empty() {
            return Ok(Vec::new());
        }
        let payloads: Vec<Map<String, Value>> = legacy_indices
            .iter()
            .map(|&idx| dispatch_legacy_record_payload(owner_id, &projects[idx]))
            .collect();
        routes.query_many("record.get", payloads).await
    };
    let (list_res, legacy_res) = tokio::join!(list_fut, legacy_fut);

    let mut out: Vec<Option<Result<Vec<Value>, RouteStorageError>>> =
        (0..projects.len()).map(|_| None).collect();
    let mut fallback_indices = Vec::new();

    match legacy_res {
        Ok(legacy_docs) => {
            for (&idx, raw) in legacy_indices.iter().zip(legacy_docs.iter()) {
                out[idx] = Some(Ok(decode_legacy_dispatch_assignments(raw)));
            }
        }
        Err(_) => fallback_indices.extend(legacy_indices.iter().copied()),
    }

    match list_res {
        Ok(list_pages) => {
            let mut get_payloads = Vec::new();
            let mut get_owners = Vec::new();
            for (&idx, page) in segmented_indices.iter().zip(list_pages) {
                let entries = match page {
                    Value::Array(arr) => arr,
                    Value::Null => Vec::new(),
                    _ => {
                        out[idx] = Some(Ok(Vec::new()));
                        continue;
                    }
                };
                out[idx] = Some(Ok(Vec::new()));
                for entry in entries {
                    let Some(aid) = entry
                        .get("value")
                        .and_then(|v| v.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    get_payloads.push(dispatch_assignment_get_payload(
                        owner_id,
                        &projects[idx],
                        aid,
                    ));
                    get_owners.push(idx);
                }
            }
            if !get_payloads.is_empty() {
                match routes
                    .query_many("project.dispatch.get", get_payloads)
                    .await
                {
                    Ok(docs) => {
                        for (idx, doc) in get_owners.into_iter().zip(docs) {
                            if let Some(rec) = doc
                                .get("value")
                                .and_then(|v| v.get("record"))
                                .filter(|v| v.is_object())
                                .cloned()
                            {
                                if let Some(Ok(rows)) = out[idx].as_mut() {
                                    rows.push(rec);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        for &idx in &segmented_indices {
                            out[idx] = None;
                        }
                        fallback_indices.extend(segmented_indices.iter().copied());
                    }
                }
            }
        }
        Err(_) => fallback_indices.extend(segmented_indices.iter().copied()),
    }

    if !fallback_indices.is_empty() {
        let recovered = join_all(fallback_indices.iter().map(|&idx| {
            read_project_dispatch_assignments_for_office(routes, owner_id, &projects[idx])
        }))
        .await;
        for (idx, res) in fallback_indices.into_iter().zip(recovered) {
            out[idx] = Some(res);
        }
    }

    out.into_iter()
        .map(|slot| slot.unwrap_or_else(|| Ok(Vec::new())))
        .collect()
}
