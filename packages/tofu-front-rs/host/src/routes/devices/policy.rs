use crate::auth::{AuthContext, PROCESS_AGENT_KEY_ID};
use crate::routes::{
    now_seconds, parse_json_body, random_hex, require_owner_id, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use tofu_contracts::desktop_pairing::CEILING_TIERS;

use super::dispatch::CommandBinding;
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

pub(super) fn capability_enabled(caps: Option<&Map<String, Value>>, tier: &str) -> bool {
    match caps.and_then(|map| map.get(tier)) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(num)) => {
            num.as_i64().is_some_and(|v| v != 0) || num.as_u64().is_some_and(|v| v != 0)
        }
        _ => false,
    }
}

pub(super) fn tiers_from_capabilities(caps: Option<&Map<String, Value>>) -> Value {
    let mut tiers = Map::new();
    tiers.insert("read".to_owned(), Value::Bool(true));
    for tier in CEILING_TIERS {
        tiers.insert(tier.to_owned(), Value::Bool(capability_enabled(caps, tier)));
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

pub(super) fn resolve_device_permissions(
    record: &Map<String, Value>,
    node_id: &str,
    live_agent: Option<&Value>,
    rev: i64,
) -> Value {
    let home = ceiling_tiers(record, node_id);
    if let Some(agent) =
        live_agent.filter(|agent| agent.get("online").and_then(Value::as_bool) == Some(true))
    {
        let device = tiers_from_capabilities(agent.get("capabilities").and_then(Value::as_object));
        let mut effective = Map::new();
        effective.insert("read".to_owned(), Value::Bool(true));
        for tier in CEILING_TIERS {
            let allowed = home.get(tier).and_then(Value::as_bool).unwrap_or(false)
                && device.get(tier).and_then(Value::as_bool).unwrap_or(false);
            effective.insert(tier.to_owned(), Value::Bool(allowed));
        }
        return json!({
            "node_id": node_id,
            "home": home,
            "device": device,
            "effective": Value::Object(effective),
            "rev": rev,
        });
    }
    json!({
        "node_id": node_id,
        "home": home,
        "device": Value::Null,
        "effective": read_only_tiers(),
        "rev": rev,
    })
}

pub(super) fn live_bound_agent(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    node_id: &str,
    credential_id: &str,
    now: f64,
) -> Option<Value> {
    let binding = CommandBinding::new(owner, tenant, node_id, credential_id);
    routes
        .desktop_commands
        .engine
        .list_agents(now, Some(&binding.owner_scope))
        .into_iter()
        .find(|agent| {
            agent["agent_id"].as_str() == Some(binding.agent_key.as_str())
                && agent["key_id"].as_str() == Some(credential_id)
                && agent["online"] == true
        })
}

pub(super) fn live_process_agent(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    node_id: &str,
    now: f64,
) -> Option<Value> {
    live_bound_agent(routes, owner, tenant, node_id, PROCESS_AGENT_KEY_ID, now)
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
    let tenant = tenant_id_str(principal);
    let credentials = match list_bridge_credentials(routes, owner, &tenant).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let allowed_credentials: HashSet<&str> = credentials
        .iter()
        .filter_map(|cred| cred.get("id").and_then(Value::as_str))
        .collect();
    let all_nodes = match list_node_records(routes, owner).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let (record, rev) = match read_device_policy(routes, owner).await {
        Ok(res) => res,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let observed_at = now_seconds();
    let owner_scope = CommandBinding::owner_scope(owner, &tenant);
    let mut by_binding: HashMap<String, (Option<String>, Value)> = routes
        .desktop_commands
        .engine
        .list_agents_with_wire_id(observed_at, Some(&owner_scope))
        .into_iter()
        .filter_map(|(wire_id, agent)| {
            let key = agent["agent_id"].as_str()?.to_owned();
            Some((key, (wire_id, agent)))
        })
        .collect();

    let mut foreign_node_ids: HashSet<String> = HashSet::new();
    let mut seen = HashSet::new();
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut live_by_node: HashMap<String, Value> = HashMap::new();

    for node in &all_nodes {
        let Some(id) = node.get("nodeId").and_then(Value::as_str) else {
            continue;
        };
        let cred_id = node.get("credentialId").and_then(Value::as_str);
        if !cred_id.is_some_and(|cid| allowed_credentials.contains(cid)) {
            foreign_node_ids.insert(id.to_owned());
            continue;
        }
        if node.get("state").and_then(Value::as_str) == Some("active") {
            if seen.insert(id.to_owned()) {
                ordered_ids.push(id.to_owned());
            }
            if node.get("conflict").is_none_or(Value::is_null) {
                if let Some(cid) = cred_id {
                    let binding = CommandBinding::new(owner, &tenant, id, cid);
                    if let Some((_, agent)) = by_binding.remove(&binding.agent_key) {
                        if agent["key_id"].as_str() == Some(cid) && agent["online"] == true {
                            live_by_node.insert(id.to_owned(), agent);
                        }
                    }
                }
            }
        }
    }

    let mut process_agents: Vec<(String, Value)> = by_binding
        .into_iter()
        .filter_map(|(agent_key, (wire_id, agent))| {
            if agent["key_id"].as_str() != Some(PROCESS_AGENT_KEY_ID) || agent["online"] != true {
                return None;
            }
            let node_id = wire_id.filter(|id| !id.is_empty())?;
            let expected = CommandBinding::new(owner, &tenant, &node_id, PROCESS_AGENT_KEY_ID);
            (expected.agent_key == agent_key).then_some((node_id, agent))
        })
        .collect();
    process_agents.sort_by(|a, b| a.0.cmp(&b.0));
    for (node_id, agent) in process_agents {
        if seen.insert(node_id.clone()) {
            ordered_ids.push(node_id.clone());
        }
        live_by_node.entry(node_id).or_insert(agent);
    }

    if let Some(ceilings) = record.get("ceilings").and_then(Value::as_object) {
        for id in ceilings.keys() {
            if !foreign_node_ids.contains(id) && seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }
    }

    let mut permissions = Map::new();
    for node_id in ordered_ids {
        let view = resolve_device_permissions(&record, &node_id, live_by_node.get(&node_id), rev);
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
                if let Some((rec, ver)) =
                    row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
                {
                    witnesses.entry(node_id.clone()).or_insert_with(|| {
                        node_policy_witness(node_id, Some((&rec, ver)), true, None)
                    });
                } else {
                    let tenant = tenant_id_str(principal);
                    if live_process_agent(routes, owner, &tenant, node_id, now_seconds()).is_none()
                    {
                        return Some(v4_not_found(
                            method,
                            &format!("Device not found for {kind}"),
                            path,
                            request_id,
                        ));
                    }
                }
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
    let tenant = tenant_id_str(principal);
    let now = now_seconds();
    let row = match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let (witness, live_agent) = if let Some((rec, node_ver)) =
        row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
    {
        let agent = if rec.get("conflict").is_none_or(Value::is_null) {
            rec.get("credentialId")
                .and_then(Value::as_str)
                .and_then(|cred| live_bound_agent(routes, owner, &tenant, node_id, cred, now))
        } else {
            None
        };
        (
            Some(node_policy_witness(
                node_id,
                Some((&rec, node_ver)),
                true,
                None,
            )),
            agent,
        )
    } else if let Some(agent) = live_process_agent(routes, owner, &tenant, node_id, now) {
        (None, Some(agent))
    } else {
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
    let witnesses: Vec<Value> = witness.into_iter().collect();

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
                let rev = if witnesses.is_empty() {
                    version
                } else {
                    match commit_device_policy(
                        routes,
                        owner,
                        &record,
                        version,
                        witnesses.clone(),
                        true,
                    )
                    .await
                    {
                        Ok(rev) => rev,
                        Err(err) => {
                            return Some(v4_storage_problem(method, &err, path, request_id, false))
                        }
                    }
                };
                let mut view =
                    resolve_device_permissions(&record, node_id, live_agent.as_ref(), rev);
                if let Some(obj) = view.as_object_mut() {
                    obj.insert(
                        "execution".to_owned(),
                        Value::String("not_split".to_owned()),
                    );
                }
                return Some(v4_json_response(method, StatusCode::OK, &view, request_id));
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
        if unchanged && witnesses.is_empty() {
            let mut view = resolve_device_permissions(&orig, node_id, live_agent.as_ref(), version);
            if let Some(obj) = view.as_object_mut() {
                obj.insert(
                    "execution".to_owned(),
                    Value::String("not_split".to_owned()),
                );
            }
            return Some(v4_json_response(method, StatusCode::OK, &view, request_id));
        }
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
            witnesses.clone(),
            check_only,
        )
        .await
        {
            Ok(rev) => {
                let mut view =
                    resolve_device_permissions(commit_doc, node_id, live_agent.as_ref(), rev);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_domain::state::AgentRegistration;
    use crate::routes::devices::desktop_release::read_desktop_presence;
    use crate::routes::devices::node_lifecycle::handle_desktop_node_remove;
    use crate::routes::ApiStoragePort;
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct MemDeviceStore {
        credentials: Mutex<HashMap<(i64, String), Vec<Value>>>,
        records: Mutex<HashMap<(String, String), (i64, Value)>>,
    }

    impl MemDeviceStore {
        fn new() -> Self {
            Self {
                credentials: Mutex::new(HashMap::new()),
                records: Mutex::new(HashMap::new()),
            }
        }
    }

    impl ApiStoragePort for MemDeviceStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "credential.list" => {
                    let owner = payload["owner_user_id"].as_i64().unwrap();
                    let tenant = payload["tenant_id"].as_str().unwrap_or("").to_owned();
                    Ok(json!(self
                        .credentials
                        .lock()
                        .unwrap()
                        .get(&(owner, tenant))
                        .cloned()
                        .unwrap_or_default()))
                }
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap().to_owned();
                    let key = payload["key"].as_str().unwrap().to_owned();
                    Ok(match self.records.lock().unwrap().get(&(ns, key)) {
                        Some((ver, val)) => json!({"version": ver, "value": val}),
                        None => Value::Null,
                    })
                }
                "record.list" => {
                    let ns = payload["namespace"].as_str().unwrap();
                    let prefix = payload["prefix"].as_str().unwrap_or("");
                    let rows: Vec<Value> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((rns, k), _)| rns == ns && k.starts_with(prefix))
                        .map(|((_, k), (ver, val))| json!({"key": k, "version": ver, "value": val}))
                        .collect();
                    Ok(Value::Array(rows))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected query {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _idem: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" | "record.device_policy_commit" => {
                    let ns = payload["namespace"].as_str().unwrap().to_owned();
                    let key = payload["key"].as_str().unwrap().to_owned();
                    let expected = payload["expected_version"].as_i64().unwrap_or(0);
                    let mut map = self.records.lock().unwrap();
                    let cur_ver = map.get(&(ns.clone(), key.clone())).map_or(0, |(v, _)| *v);
                    if cur_ver != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next_ver = cur_ver + 1;
                    map.insert((ns, key), (next_ver, payload["value"].clone()));
                    Ok(json!({"version": next_ver}))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected command {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }
    }

    fn admin_ctx(owner: i64, tenant: &str) -> AuthContext {
        AuthContext {
            key_id: "k-admin".into(),
            name: "owner".into(),
            scopes: ["admin".to_owned(), "capabilities".to_owned()]
                .into_iter()
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: (!tenant.is_empty()).then(|| tenant.to_owned()),
        }
    }

    async fn resp_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn resolve_device_permissions_intersects_home_and_live_device_caps() {
        let mut record = empty_policy_record(1);
        record["ceilings"]["n1"] = json!({
            "write": true,
            "exec": true,
            "gui": false,
            "egress": true,
            "codex_login": true,
        });
        let live_agent = json!({
            "online": true,
            "capabilities": {
                "write": true,
                "exec": false,
                "gui": true,
                "egress": 1,
                "codex_login": 1,
            }
        });
        let online_view = resolve_device_permissions(&record, "n1", Some(&live_agent), 4);
        assert_eq!(online_view["rev"], json!(4));
        assert_eq!(online_view["device"]["read"], json!(true));
        assert_eq!(online_view["device"]["write"], json!(true));
        assert_eq!(online_view["device"]["exec"], json!(false));
        assert_eq!(online_view["device"]["gui"], json!(true));
        assert_eq!(online_view["device"]["egress"], json!(true));
        assert_eq!(online_view["device"]["codex_login"], json!(true));
        assert_eq!(
            online_view["effective"],
            json!({
                "read": true,
                "write": true,
                "exec": false,
                "gui": false,
                "egress": true,
                "codex_login": true,
            })
        );

        let offline_agent = json!({"online": false, "capabilities": {"write": true}});
        let offline_view = resolve_device_permissions(&record, "n1", Some(&offline_agent), 4);
        assert_eq!(offline_view["device"], Value::Null);
        assert_eq!(offline_view["effective"], read_only_tiers());
    }

    #[tokio::test]
    async fn process_agent_and_tenant_isolation_work_across_permissions_ceiling_defaults_presence_and_remove(
    ) {
        let store = Arc::new(MemDeviceStore::new());
        store.credentials.lock().unwrap().insert(
            (1, "alpha".into()),
            vec![json!({"id": "cred-a", "name": "Alpha", "scopes": ["agents:bridge"], "created_at": 1})],
        );
        store.records.lock().unwrap().insert(
            (NODE_REGISTRY_NAMESPACE.into(), "1:paired-a".into()),
            (
                1,
                json!({
                    "version": 1,
                    "owner": 1,
                    "nodeId": "paired-a",
                    "state": "active",
                    "credentialId": "cred-a",
                    "name": "Paired Alpha",
                    "platform": "linux",
                }),
            ),
        );

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("VERSION"), "0.20.0\n").unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_project_root(tmp.path());

        let now = now_seconds();
        // Register live paired node in tenant "alpha" (older version -> outdated=true).
        let paired_binding = CommandBinding::new(1, "alpha", "paired-a", "cred-a");
        let paired_meta = json!({
            "agent_id": "paired-a",
            "name": "Paired Alpha",
            "version": "0.19.4",
            "platform": "linux",
            "protocol_version": 3,
            "execution_slots": 4,
            "active_command_ids": ["cmd-running"],
            "rtt_ms": 27,
            "capabilities": {"write": true, "exec": true, "codex_login": 1},
        });
        routes
            .desktop_commands
            .engine
            .register_agent(AgentRegistration {
                agent_id: &paired_binding.agent_key,
                meta: paired_meta.as_object().unwrap(),
                user_id: &paired_binding.owner_scope,
                key_id: "cred-a",
                now,
                merged_manifest: Value::Null,
                resync_required: false,
            })
            .unwrap();

        // Register live in-process desktop node in tenant "alpha" (current version -> outdated=false).
        let proc_binding = CommandBinding::new(1, "alpha", "local-app", PROCESS_AGENT_KEY_ID);
        let proc_meta = json!({
            "agent_id": "local-app",
            "name": "Local Mac",
            "version": "0.20.0",
            "platform": "darwin",
            "protocol_version": 3,
            "execution_slots": 4,
            "active_command_ids": [],
            "rtt_ms": 1,
            "capabilities": {"write": true, "exec": false, "gui": true, "codex_login": 0},
        });
        routes
            .desktop_commands
            .engine
            .register_agent(AgentRegistration {
                agent_id: &proc_binding.agent_key,
                meta: proc_meta.as_object().unwrap(),
                user_id: &proc_binding.owner_scope,
                key_id: PROCESS_AGENT_KEY_ID,
                now,
                merged_manifest: Value::Null,
                resync_required: false,
            })
            .unwrap();

        let alpha = admin_ctx(1, "alpha");
        let beta = admin_ctx(1, "beta");
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert(CONTENT_TYPE, "application/json".parse().unwrap());

        // 1. read_desktop_presence surfaces live tiers, rtt_ms, running, outdated, and process node.
        let presence = read_desktop_presence(&routes, 1, "alpha").await.unwrap();
        let paired_row = presence
            .nodes
            .iter()
            .find(|n| n["node_id"] == "paired-a")
            .expect("paired node");
        assert_eq!(paired_row["online"], json!(true));
        assert_eq!(paired_row["rtt_ms"], json!(27));
        assert_eq!(paired_row["running"], json!(1));
        assert_eq!(paired_row["outdated"], json!(true));
        assert_eq!(paired_row["tiers"]["write"], json!(true));
        assert_eq!(paired_row["tiers"]["codex_login"], json!(true));

        let proc_row = presence
            .nodes
            .iter()
            .find(|n| n["node_id"] == "local-app")
            .expect("in-process node present in presence.nodes");
        assert_eq!(proc_row["attachment"], json!("process"));
        assert_eq!(proc_row["state"], json!("active"));
        assert_eq!(proc_row["kind"], json!("computer"));
        assert_eq!(proc_row["online"], json!(true));
        assert_eq!(proc_row["outdated"], json!(false));
        assert_eq!(proc_row["rtt_ms"], json!(1));
        assert_eq!(proc_row["tiers"]["gui"], json!(true));
        assert!(presence.agents.iter().any(|a| a["agent_id"] == "local-app"));

        // 2. GET /api/v4/devices/permissions includes both paired-a and local-app for alpha,
        //    and isolates paired-a away from tenant beta.
        let (st_a, perms_a) = resp_json(
            handle_permissions(
                &routes,
                &Method::GET,
                "/api/v4/devices/permissions",
                &HeaderMap::new(),
                Some(&alpha),
                "req-perm-a",
            )
            .await,
        )
        .await;
        assert_eq!(st_a, StatusCode::OK);
        assert_eq!(
            perms_a["data"]["permissions"]["paired-a"]["device"]["codex_login"],
            json!(true)
        );
        assert_eq!(
            perms_a["data"]["permissions"]["local-app"]["device"]["write"],
            json!(true)
        );

        let (st_b, perms_b) = resp_json(
            handle_permissions(
                &routes,
                &Method::GET,
                "/api/v4/devices/permissions",
                &HeaderMap::new(),
                Some(&beta),
                "req-perm-b",
            )
            .await,
        )
        .await;
        assert_eq!(st_b, StatusCode::OK);
        assert!(perms_b["data"]["permissions"].get("paired-a").is_none());
        assert!(perms_b["data"]["permissions"].get("local-app").is_none());

        // 3. PUT /api/v4/devices/local-app/ceiling succeeds for live in-process node and returns LIVE effective tiers!
        let (st_ceil, ceil_body) = resp_json(
            handle_ceiling_put(
                &routes,
                &Method::PUT,
                "/api/v4/devices/local-app/ceiling",
                "local-app",
                &json_hdrs,
                br#"{"expected_revision":0,"tiers":{"read":true,"write":true,"exec":true,"gui":true,"egress":false,"codex_login":false}}"#,
                Some(&alpha),
                "req-ceil-proc",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st_ceil, StatusCode::OK, "{ceil_body}");
        assert_eq!(ceil_body["data"]["device"]["write"], json!(true));
        assert_eq!(ceil_body["data"]["effective"]["write"], json!(true));
        assert_eq!(ceil_body["data"]["effective"]["exec"], json!(false));
        assert_eq!(ceil_body["data"]["effective"]["gui"], json!(true));

        // 4. PUT /api/v4/devices/defaults admits live in-process node as computer default.
        let (st_def, def_body) = resp_json(
            handle_defaults_put(
                &routes,
                &Method::PUT,
                "/api/v4/devices/defaults",
                &json_hdrs,
                br#"{"computer":"local-app"}"#,
                Some(&alpha),
                "req-def-proc",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st_def, StatusCode::OK, "{def_body}");
        assert_eq!(def_body["data"]["defaults"]["computer"], json!("local-app"));

        // 5. DELETE /api/v4/desktop/nodes/local-app returns 409 in_process_node_cannot_be_removed!
        let (st_del, del_body) = resp_json(
            handle_desktop_node_remove(
                &routes,
                &Method::DELETE,
                "/api/v4/desktop/nodes/local-app",
                "local-app",
                Some(&alpha),
                "req-del-proc",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st_del, StatusCode::CONFLICT, "{del_body}");
        assert_eq!(del_body["code"], json!("in_process_node_cannot_be_removed"));
    }
}
