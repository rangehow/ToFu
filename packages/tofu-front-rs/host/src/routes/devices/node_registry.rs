use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, require_owner_id, tenant_id_str, v4_conditional_read_response, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use super::desktop_release::*;
use super::policy::*;
use super::{dispatch, integrity_err, RECORD_LIST_LIMIT};

pub(super) const NODE_REGISTRY_NAMESPACE: &str = "desktop.node.v1";

pub(super) const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;

pub(super) fn valid_node_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(super) fn validate_node_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid node registry record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !obj
        .get("nodeId")
        .and_then(Value::as_str)
        .is_some_and(valid_node_id)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !matches!(
        obj.get("state").and_then(Value::as_str),
        Some("pending" | "active")
    ) {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !obj
        .get("credentialId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    Ok(obj.clone())
}

pub(super) async fn list_node_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut out = Vec::new();
    let mut after = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(NODE_REGISTRY_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("after_key".to_owned(), Value::String(after.clone()));
        payload.insert("limit".to_owned(), Value::from(RECORD_LIST_LIMIT));
        payload.insert("user_id".to_owned(), Value::from(owner));
        let raw = routes.query("record.list", payload).await?;
        let Some(rows) = raw.as_array() else {
            return Err(integrity_err("Invalid node registry page"));
        };
        let mut last_key = String::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                return Err(integrity_err("Node registry page escaped its owner"));
            };
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                return Err(integrity_err("Node registry page escaped its owner"));
            };
            if !key.starts_with(&prefix) {
                return Err(integrity_err("Node registry page escaped its owner"));
            }
            let Some(version) = obj
                .get("version")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 1)
            else {
                return Err(integrity_err("Invalid node registry record"));
            };
            let _ = version;
            let Some(val) = obj.get("value") else {
                return Err(integrity_err("Invalid node registry record"));
            };
            out.push(validate_node_record(val, owner)?);
            last_key = key.to_owned();
        }
        if (rows.len() as i64) < RECORD_LIST_LIMIT {
            return Ok(out);
        }
        after = last_key;
    }
}

pub(super) async fn list_bridge_credentials(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let raw = routes.query("credential.list", payload).await?;
    let rows = raw.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for item in rows {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let has_bridge = obj
            .get("scopes")
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|s| s.as_str() == Some(BRIDGE_SCOPE)));
        if has_bridge {
            out.push(obj.clone());
        }
    }
    Ok(out)
}

pub(super) fn node_row_from_record(
    record: &Map<String, Value>,
    credential: Option<&Value>,
    predecessor: Option<Value>,
) -> Value {
    let raw_state = record.get("state").and_then(Value::as_str).unwrap_or("");
    let conflict = record.get("conflict").cloned().unwrap_or(Value::Null);
    let state = if raw_state == "active" && !conflict.is_null() {
        "conflict"
    } else {
        raw_state
    };
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credential
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            credential
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let platform = record.get("platform").and_then(Value::as_str).unwrap_or("");
    let replacement_fingerprint = record
        .get("replacement")
        .and_then(Value::as_object)
        .and_then(|r| r.get("fingerprint"))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "node_id": record.get("nodeId").cloned().unwrap_or(Value::Null),
        "name": name,
        "state": state,
        "online": false,
        "last_seen": Value::Null,
        "platform": platform,
        "version": "",
        "outdated": false,
        "system": Value::Null,
        "share_roots": [],
        "tiers": read_only_tiers(),
        "credential": credential.cloned().unwrap_or(Value::Null),
        "attachment": "paired",
        "fingerprint": record.get("fingerprint").cloned().unwrap_or(Value::Null),
        "kind": record.get("kind").cloned().unwrap_or(Value::Null),
        "paired_at": record.get("pairedAt").cloned().unwrap_or(Value::Null),
        "confirmed_at": record.get("confirmedAt").cloned().unwrap_or(Value::Null),
        "route": Value::Null,
        "rtt_ms": Value::Null,
        "running": 0,
        "replacement_fingerprint": replacement_fingerprint,
        "conflict": conflict,
        "predecessor": predecessor.unwrap_or(Value::Null),
    })
}

pub(super) fn node_row_from_unbound_credential(credential: &Value) -> Value {
    let name = credential
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credential
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    json!({
        "node_id": Value::Null,
        "name": name,
        "state": "unregistered",
        "online": false,
        "last_seen": Value::Null,
        "platform": "",
        "version": "",
        "outdated": false,
        "system": Value::Null,
        "share_roots": [],
        "tiers": read_only_tiers(),
        "credential": credential,
        "attachment": "paired",
        "fingerprint": Value::Null,
        "kind": Value::Null,
        "paired_at": Value::Null,
        "confirmed_at": Value::Null,
        "route": Value::Null,
        "rtt_ms": Value::Null,
        "running": 0,
        "replacement_fingerprint": Value::Null,
        "conflict": Value::Null,
        "predecessor": Value::Null,
    })
}

pub(super) async fn handle_desktop_nodes(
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
    if let Err(error) = read_device_policy(routes, owner).await {
        return v4_storage_problem(method, &error, path, request_id, false);
    }
    let presence = match read_desktop_presence(routes, owner, &tenant_id_str(principal)).await {
        Ok(presence) => presence,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"nodes": presence.nodes}),
        request_id,
    )
}

pub(super) async fn handle_desktop_devices(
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
    let presence = match read_desktop_presence(routes, owner, &tenant_id_str(principal)).await {
        Ok(presence) => presence,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let tokens: Vec<Value> = presence
        .credentials
        .into_iter()
        .map(|k| {
            let mut scopes: BTreeSet<String> = BTreeSet::new();
            if let Some(arr) = k.get("scopes").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        scopes.insert(s.to_owned());
                    }
                }
            }
            let sorted_scopes: Vec<String> = scopes.into_iter().collect();
            json!({
                "id": k.get("id").cloned().unwrap_or(Value::Null),
                "name": k.get("name").cloned().unwrap_or(Value::Null),
                "created_at": k.get("created_at").cloned().unwrap_or(Value::Null),
                "scopes": sorted_scopes,
            })
        })
        .collect();

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "agents": presence.agents,
            "tokens": tokens,
        }),
        request_id,
    )
}

pub(in crate::routes) async fn online_adapter_agents(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let owner_scope = dispatch::CommandBinding::owner_scope(owner, tenant);
    if !routes
        .desktop_commands
        .engine
        .list_agents(now_seconds(), Some(&owner_scope))
        .iter()
        .any(|agent| agent["online"] == true)
    {
        return Ok(Vec::new());
    }
    let (policy, _) = read_device_policy(routes, owner).await?;
    let mut presence = read_desktop_presence(routes, owner, tenant).await?;
    presence.agents.retain(|agent| {
        let Some(id) = agent["agent_id"].as_str() else {
            return false;
        };
        let egress = &agent["capabilities"]["egress"];
        agent["online"] == true
            && (egress == true || egress.as_u64().is_some_and(|value| value > 0))
            && ceiling_tiers(&policy, id)["egress"] == true
    });
    Ok(presence.agents)
}

#[cfg(unix)]
pub(crate) async fn resource_node_link(
    routes: &NativeRoutes,
    principal: &AuthContext,
    node: &str,
) -> Result<Option<(crate::routes::desktop_workspace::Link, Value)>, RouteStorageError> {
    let Some(owner) = require_owner_id(Some(principal)) else {
        return Ok(None);
    };
    if !principal.scopes.contains(BRIDGE_SCOPE) {
        return Ok(None);
    }
    let Some(link) =
        registered_resource_node_link(routes, owner, &tenant_id_str(Some(principal)), node).await?
    else {
        return Ok(None);
    };
    if link.credential != principal.key_id {
        return Ok(None);
    }
    let (policy, _) = read_device_policy(routes, owner).await?;
    Ok(Some((link, ceiling_tiers(&policy, node))))
}

#[cfg(unix)]
pub(crate) async fn registered_resource_node_link(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    node: &str,
) -> Result<Option<crate::routes::desktop_workspace::Link>, RouteStorageError> {
    let Some((record, _)) = read_node_row(routes, owner, node).await? else {
        return Ok(None);
    };
    let Some(credential) = record["credentialId"]
        .as_str()
        .filter(|_| record["state"] == "active")
    else {
        return Ok(None);
    };
    Ok(Some(crate::routes::desktop_workspace::Link {
        owner,
        tenant: tenant.into(),
        node: node.into(),
        credential: credential.into(),
    }))
}

pub(super) async fn read_node_row(
    routes: &NativeRoutes,
    owner: i64,
    node_id: &str,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    read_node_row_from_store(routes.route_store(), owner, node_id).await
}

pub(super) async fn read_node_row_from_store(
    store: &crate::routes::RouteStore,
    owner: i64,
    node_id: &str,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    if !valid_node_id(node_id) {
        return Ok(None);
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(NODE_REGISTRY_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{owner}:{node_id}")),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = store.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok(None);
    }
    let Some(obj) = raw.as_object() else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let Some(version) = obj
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let Some(val) = obj.get("value") else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let rec = validate_node_record(val, owner)?;
    Ok(Some((rec, version)))
}
