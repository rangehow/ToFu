use crate::auth::AuthContext;
use crate::routes::{
    parse_json_body, random_hex, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use tofu_contracts::desktop_pairing::CEILING_TIERS;

use super::node_registry::*;
use super::{integrity_err, LIVENESS_WINDOW_S};

pub(super) const DEVICE_POLICY_NAMESPACE: &str = "desktop.device_policy.v1";

pub(super) const BRIDGE_SCOPE: &str = "agents:bridge";

pub(super) const DEFAULT_KINDS: [&str; 3] = tofu_contracts::desktop_pairing::DEVICE_KINDS;

pub(super) fn empty_policy_record(owner: i64) -> Map<String, Value> {
    let mut defaults = Map::new();
    for kind in DEFAULT_KINDS {
        defaults.insert(kind.to_owned(), Value::Null);
    }
    let mut record = Map::new();
    record.insert("version".to_owned(), Value::from(1));
    record.insert("owner".to_owned(), Value::from(owner));
    record.insert("ceilings".to_owned(), Value::Object(Map::new()));
    record.insert("defaults".to_owned(), Value::Object(defaults));
    record
}

pub(super) fn validate_ceiling(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.len() != CEILING_TIERS.len() {
        return false;
    }
    CEILING_TIERS
        .iter()
        .all(|tier| obj.get(*tier).is_some_and(Value::is_boolean))
}

pub(super) fn validate_defaults(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.len() != DEFAULT_KINDS.len() {
        return false;
    }
    DEFAULT_KINDS.iter().all(|kind| match obj.get(*kind) {
        Some(Value::Null) => true,
        Some(Value::String(s)) => !s.is_empty() && s.chars().count() <= 256,
        _ => false,
    })
}

pub(super) fn validate_policy_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device policy record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device policy record"));
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "version" | "owner" | "ceilings" | "defaults" | "last_ceiling_write"
        ) {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    let Some(ceilings) = obj.get("ceilings").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid device policy record"));
    };
    if ceilings.len() > 4096 {
        return Err(integrity_err("Invalid device policy record"));
    }
    for (node_id, ceiling) in ceilings {
        if node_id.is_empty() || node_id.chars().count() > 256 || !validate_ceiling(ceiling) {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    if !obj.get("defaults").is_some_and(validate_defaults) {
        return Err(integrity_err("Invalid device policy record"));
    }
    if let Some(last) = obj.get("last_ceiling_write") {
        if !last
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256)
        {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    Ok(obj.clone())
}

pub(super) async fn read_device_policy(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    read_device_policy_from_store(routes.route_store(), owner).await
}

pub(super) async fn read_device_policy_from_store(
    store: &crate::routes::RouteStore,
    owner: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DEVICE_POLICY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner.to_string()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = store.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok((empty_policy_record(owner), 0));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let Some(version) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let Some(val) = row.get("value") else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let record = validate_policy_record(val, owner)?;
    Ok((record, version))
}

pub(super) fn ceiling_tiers(record: &Map<String, Value>, node_id: &str) -> Value {
    let stored = record
        .get("ceilings")
        .and_then(Value::as_object)
        .and_then(|map| map.get(node_id))
        .and_then(Value::as_object);
    let mut tiers = Map::new();
    tiers.insert("read".to_owned(), Value::Bool(true));
    for tier in CEILING_TIERS {
        let enabled = stored
            .and_then(|m| m.get(tier))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        tiers.insert(tier.to_owned(), Value::Bool(enabled));
    }
    Value::Object(tiers)
}

pub(super) fn read_only_tiers() -> Value {
    json!({
        "read": true,
        "write": false,
        "exec": false,
        "gui": false,
        "egress": false,
        "codex_login": false,
    })
}

pub(super) fn offline_permissions_view(
    record: &Map<String, Value>,
    node_id: &str,
    rev: i64,
) -> Value {
    json!({
        "node_id": node_id,
        "home": ceiling_tiers(record, node_id),
        "device": Value::Null,
        "effective": read_only_tiers(),
        "rev": rev,
    })
}

pub(super) async fn handle_defaults(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (record, rev) = match read_device_policy(routes, owner).await {
        Ok(res) => res,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let defaults = record
        .get("defaults")
        .cloned()
        .unwrap_or_else(|| json!({"computer": null, "server": null, "browser": null}));
    v4_conditional_read_response(
        method,
        headers,
        &json!({"defaults": defaults, "rev": rev}),
        request_id,
    )
}

pub(super) async fn handle_permissions(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let nodes = match list_node_records(routes, owner).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let (record, rev) = match read_device_policy(routes, owner).await {
        Ok(res) => res,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let mut seen = HashSet::new();
    let mut ordered_ids: Vec<String> = Vec::new();
    for node in &nodes {
        if node.get("state").and_then(Value::as_str) == Some("active") {
            if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
                if seen.insert(id.to_owned()) {
                    ordered_ids.push(id.to_owned());
                }
            }
        }
    }
    if let Some(ceilings) = record.get("ceilings").and_then(Value::as_object) {
        for id in ceilings.keys() {
            if seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }
    }

    let mut permissions = Map::new();
    for node_id in ordered_ids {
        let view = offline_permissions_view(&record, &node_id, rev);
        permissions.insert(node_id, view);
    }

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "permissions": permissions,
            "rev": rev,
            "liveness_window_s": LIVENESS_WINDOW_S,
        }),
        request_id,
    )
}

pub(super) fn node_policy_witness(
    node_id: &str,
    row: Option<(&Map<String, Value>, i64)>,
    active: bool,
    next: Option<Value>,
) -> Value {
    let mut w = Map::new();
    w.insert("id".to_owned(), Value::String(node_id.to_owned()));
    w.insert(
        "version".to_owned(),
        Value::from(row.map(|(_, v)| v).unwrap_or(0)),
    );
    w.insert(
        "credential".to_owned(),
        row.and_then(|(rec, _)| rec.get("credentialId").cloned())
            .unwrap_or(Value::Null),
    );
    w.insert("active".to_owned(), Value::Bool(active));
    if let Some(next_val) = next {
        w.insert("next".to_owned(), next_val);
    }
    Value::Object(w)
}

pub(super) async fn commit_device_policy(
    routes: &NativeRoutes,
    owner: i64,
    updated: &Map<String, Value>,
    expected_version: i64,
    nodes: Vec<Value>,
    check_only: bool,
) -> Result<i64, RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DEVICE_POLICY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner.to_string()));
    payload.insert("value".to_owned(), Value::Object(updated.clone()));
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    let op = if nodes.is_empty() {
        "record.put"
    } else {
        payload.insert("owner".to_owned(), Value::from(owner));
        payload.insert("nodes".to_owned(), Value::Array(nodes));
        payload.insert("check_only".to_owned(), Value::Bool(check_only));
        "record.device_policy_commit"
    };
    let receipt = routes
        .command(op, payload, Some(format!("device-policy:{suffix}")))
        .await?;
    let rev = receipt
        .get("version")
        .and_then(Value::as_i64)
        .unwrap_or(expected_version + 1);
    #[cfg(unix)]
    if !check_only {
        routes
            .workspace_bridge
            .recheck_tcp_ceilings(owner, |node| ceiling_tiers(updated, node)["egress"] == true);
    }
    routes.notify_devices_changed(owner);
    Ok(rev)
}

pub(super) fn policy_forget_node_in_place(record: &mut Map<String, Value>, node_id: &str) {
    tofu_contracts::desktop_pairing::reset_node_policy(record, node_id);
}

pub(super) async fn handle_defaults_put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&DEFAULT_KINDS)) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut witnesses: HashMap<String, Value> = HashMap::new();
    for (kind, val) in &parsed {
        match val {
            Value::Null => {}
            Value::String(node_id) if !node_id.is_empty() && node_id.chars().count() <= 256 => {
                if kind == "browser" {
                    match crate::routes::browser::bridge_status(routes, owner).await {
                        Ok(status)
                            if status["clients"].as_array().is_some_and(|clients| {
                                clients.iter().any(|client| client["client_id"] == *node_id)
                            }) =>
                        {
                            continue
                        }
                        Err(_) => {
                            return Some(v4_problem_with_code(
                                method,
                                StatusCode::SERVICE_UNAVAILABLE,
                                "browser_bridge_unavailable",
                                "Browser device status is unavailable.",
                                path,
                                request_id,
                            ))
                        }
                        _ => {}
                    }
                    return Some(v4_not_found(
                        method,
                        "Device not found for browser",
                        path,
                        request_id,
                    ));
                }
                let row = match read_node_row(routes, owner, node_id).await {
                    Ok(opt) => opt,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let Some((rec, ver)) =
                    row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
                else {
                    return Some(v4_not_found(
                        method,
                        &format!("Device not found for {kind}"),
                        path,
                        request_id,
                    ));
                };
                witnesses
                    .entry(node_id.clone())
                    .or_insert_with(|| node_policy_witness(node_id, Some((&rec, ver)), true, None));
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    &format!("Invalid device policy DefaultsRequest ({kind})"),
                    path,
                    request_id,
                ));
            }
        }
    }

    let witness_list: Vec<Value> = witnesses.into_values().collect();
    for _ in 0..4 {
        let (mut record, version) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let orig = record.clone();
        if let Some(defaults) = record.get_mut("defaults").and_then(Value::as_object_mut) {
            for (kind, val) in &parsed {
                defaults.insert(kind.clone(), val.clone());
            }
        }
        let unchanged = record == orig;
        if unchanged && witness_list.is_empty() {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "defaults": record.get("defaults").cloned().unwrap_or_else(|| json!({})),
                    "rev": version,
                    "execution": "not_split",
                }),
                request_id,
            ));
        }
        let check_only = unchanged && !witness_list.is_empty();
        if !check_only {
            record.remove("last_ceiling_write");
        }
        let commit_doc = if check_only { &orig } else { &record };
        match commit_device_policy(
            routes,
            owner,
            commit_doc,
            version,
            witness_list.clone(),
            check_only,
        )
        .await
        {
            Ok(rev) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "defaults": commit_doc.get("defaults").cloned().unwrap_or_else(|| json!({})),
                        "rev": rev,
                        "execution": "not_split",
                    }),
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" => {
                if witness_list.is_empty() {
                    continue;
                }
                if let Ok((_, next_ver)) = read_device_policy(routes, owner).await {
                    if next_ver != version {
                        continue;
                    }
                }
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(crate::routes::v4_conflict(
        method,
        "Device policy changed concurrently; retry.",
        path,
        request_id,
    ))
}
pub(super) async fn handle_ceiling_put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["tiers", "expected_revision"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let row = match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some((rec, node_ver)) =
        row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
    else {
        return Some(v4_not_found(method, "Device not found", path, request_id));
    };

    let Some(expected_rev) = parsed
        .get("expected_revision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid device policy CeilingRequest (expected_revision)",
            path,
            request_id,
        ));
    };
    let Some(tiers_obj) = parsed.get("tiers").and_then(Value::as_object) else {
        return Some(v4_bad_request(
            method,
            "Invalid device policy CeilingRequest (tiers)",
            path,
            request_id,
        ));
    };
    for (k, v) in tiers_obj {
        if k == "read" {
            if v.as_bool() != Some(true) {
                return Some(v4_bad_request(
                    method,
                    "Invalid device policy CeilingRequest (tiers.read)",
                    path,
                    request_id,
                ));
            }
        } else if CEILING_TIERS.contains(&k.as_str()) {
            if !v.is_boolean() {
                return Some(v4_bad_request(
                    method,
                    &format!("Invalid device policy CeilingRequest (tiers.{k})"),
                    path,
                    request_id,
                ));
            }
        } else {
            return Some(v4_bad_request(
                method,
                &format!("Invalid device policy CeilingRequest (tiers.{k})"),
                path,
                request_id,
            ));
        }
    }

    let mut ceiling = Map::new();
    for tier in CEILING_TIERS {
        let enabled = tiers_obj
            .get(tier)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        ceiling.insert(tier.to_owned(), Value::Bool(enabled));
    }
    let ceiling_val = Value::Object(ceiling);
    let witness = node_policy_witness(node_id, Some((&rec, node_ver)), true, None);

    for _ in 0..4 {
        let (mut record, version) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        if version != expected_rev {
            let is_replay = version == expected_rev + 1
                && record.get("last_ceiling_write").and_then(Value::as_str) == Some(node_id)
                && record
                    .get("ceilings")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get(node_id))
                    == Some(&ceiling_val);
            if is_replay {
                return match commit_device_policy(
                    routes,
                    owner,
                    &record,
                    version,
                    vec![witness],
                    true,
                )
                .await
                {
                    Ok(rev) => {
                        let mut view = offline_permissions_view(&record, node_id, rev);
                        if let Some(obj) = view.as_object_mut() {
                            obj.insert(
                                "execution".to_owned(),
                                Value::String("not_split".to_owned()),
                            );
                        }
                        Some(v4_json_response(method, StatusCode::OK, &view, request_id))
                    }
                    Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
                };
            }
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "stale_device_policy",
                "Device permissions changed; reread before saving.",
                path,
                request_id,
            ));
        }
        let orig = record.clone();
        if let Some(ceilings) = record.get_mut("ceilings").and_then(Value::as_object_mut) {
            ceilings.insert(node_id.to_owned(), ceiling_val.clone());
        }
        let unchanged = record == orig;
        let check_only = unchanged;
        if !check_only {
            record.insert(
                "last_ceiling_write".to_owned(),
                Value::String(node_id.to_owned()),
            );
        }
        let commit_doc = if check_only { &orig } else { &record };
        match commit_device_policy(
            routes,
            owner,
            commit_doc,
            version,
            vec![witness.clone()],
            check_only,
        )
        .await
        {
            Ok(rev) => {
                let mut view = offline_permissions_view(commit_doc, node_id, rev);
                if let Some(obj) = view.as_object_mut() {
                    obj.insert(
                        "execution".to_owned(),
                        Value::String("not_split".to_owned()),
                    );
                }
                return Some(v4_json_response(method, StatusCode::OK, &view, request_id));
            }
            Err(err) if err.code == "database_conflict" => {
                if let Ok((_, next_ver)) = read_device_policy(routes, owner).await {
                    if next_ver != version {
                        continue;
                    }
                }
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(crate::routes::v4_conflict(
        method,
        "Device policy changed concurrently; retry.",
        path,
        request_id,
    ))
}
