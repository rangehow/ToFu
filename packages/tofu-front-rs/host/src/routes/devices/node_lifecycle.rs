use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, optional_str, parse_json_body, random_hex, require_owner_id, tenant_id_str,
    v4_bad_request, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::node_registry::*;
use super::pairing_tokens::*;
use super::policy::*;
use super::{dispatch, integrity_err};

pub(super) fn desktop_node_detachment(
    node_id: &str,
    credential: &str,
    version: i64,
    tenant: String,
    slot: tofu_contracts::desktop_pairing::NodeCredentialSlot,
) -> tofu_contracts::desktop_pairing::TokenDetach {
    use tofu_contracts::desktop_pairing::{NodeRemovalWitness, TokenDetach};
    TokenDetach {
        credential_id: credential.to_owned(),
        tenant,
        removal: Some(NodeRemovalWitness {
            node_id: node_id.to_owned(),
            version: version as u64,
            slot,
        }),
    }
}

pub(super) async fn handle_desktop_node_rename(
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if name.is_empty() {
        return Some(v4_bad_request(method, "name is required", path, request_id));
    }

    for _ in 0..4 {
        let Some((mut rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
            Ok(opt) => opt,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "not_found",
                "node not found",
                path,
                request_id,
            ));
        };
        let state = rec
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_owned();
        let trimmed_80: String = name.chars().take(80).collect();
        if rec.get("name").and_then(Value::as_str) == Some(trimmed_80.as_str()) {
            routes.notify_devices_changed(owner);
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"node_id": node_id, "state": state}),
                request_id,
            ));
        }
        let orig_rec = rec.clone();
        rec.insert("name".to_owned(), Value::String(trimmed_80));
        let witness = node_policy_witness(
            node_id,
            Some((&orig_rec, row_ver)),
            state == "active",
            Some(Value::Object(rec)),
        );
        let (policy, pol_ver) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        match commit_device_policy(routes, owner, &policy, pol_ver, vec![witness], true).await {
            Ok(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"node_id": node_id, "state": state}),
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "conflict",
        "Device changed during rename. Refresh before retrying.",
        path,
        request_id,
    ))
}

pub(super) async fn handle_desktop_node_remove(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let (node, version) = match read_node_row(routes, owner, node_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            if live_process_agent(routes, owner, &tenant, node_id, now_seconds()).is_some() {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "in_process_node_cannot_be_removed",
                    "The in-process node of the packaged desktop app cannot be removed.",
                    path,
                    request_id,
                ));
            }
            return Some(v4_not_found(method, "node not found", path, request_id));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    use tofu_contracts::desktop_pairing::NodeCredentialSlot;
    let slot = NodeCredentialSlot::Primary;
    let credential = slot.credential(&node).expect("validated node credential");
    let detach = desktop_node_detachment(node_id, credential, version, tenant, slot);
    let credential = detach.credential_id.clone();
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "removed": node_id, "credential": credential, "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "node credential unavailable", path, request_id),
            Err(response) => response,
        },
    )
}

pub(super) async fn handle_desktop_node_confirm(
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name_opt = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => {
            let t = s.trim().to_owned();
            (!t.is_empty()).then_some(t)
        }
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some((orig_rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "node not found",
            path,
            request_id,
        ));
    };

    let predecessor = orig_rec
        .get("predecessor")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(predecessor) = predecessor {
        let unavailable = || {
            Some(v4_not_found(
                method,
                "This confirmation requires a current online predecessor.",
                path,
                request_id,
            ))
        };
        let Some(credential) = orig_rec
            .get("predecessorCredentialId")
            .and_then(Value::as_str)
        else {
            return unavailable();
        };
        if orig_rec.get("state").and_then(Value::as_str) != Some("pending") {
            return unavailable();
        }
        let previous = match read_node_row(routes, owner, predecessor).await {
            Ok(previous) => previous,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        if !previous.is_some_and(|(record, _)| {
            record.get("state").and_then(Value::as_str) == Some("active")
                && record.get("credentialId").and_then(Value::as_str) == Some(credential)
        }) {
            return unavailable();
        }
        let binding = dispatch::CommandBinding::new(
            owner,
            &tenant_id_str(principal),
            predecessor,
            credential,
        );
        // A live predecessor stays registered alongside the confirmed node.
        if routes
            .desktop_commands
            .engine
            .online_connection(&binding.agent_key, &binding.owner_scope, now_seconds())
            .is_null()
        {
            return unavailable();
        }
    }

    let mut updated = orig_rec.clone();
    let orig_state = orig_rec
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_owned();
    let orig_cred = orig_rec
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let now = now_seconds();

    if orig_state == "pending" {
        updated.insert("state".to_owned(), Value::String("active".to_owned()));
        updated.insert("confirmedAt".to_owned(), Value::from(now));
        if predecessor.is_some() {
            updated.insert("predecessor".to_owned(), Value::Null);
            updated.remove("predecessorCredentialId");
        }
    } else if let ("active", Some(replacement)) = (
        orig_state.as_str(),
        orig_rec.get("replacement").and_then(Value::as_object),
    ) {
        use tofu_contracts::desktop_pairing::{Replacement, RECORDS, REPLACE};
        let Some(credential) = replacement.get("credentialId").and_then(Value::as_str) else {
            let error = integrity_err("Pending desktop replacement has no credential");
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        };
        let suffix = match random_hex(16) {
            Ok(suffix) => suffix,
            Err(message) => {
                let error =
                    RouteStorageError::new("database_unavailable", message, true, Some(100), None);
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        };
        let request = Replacement {
            node_id: node_id.to_owned(),
            node_version: row_ver as u64,
            old_credential: orig_cred,
            pending_credential: credential.to_owned(),
            tenant: tenant_id_str(principal),
            name: name_opt,
        };
        let request_value = match serde_json::to_value(&request) {
            Ok(value) => value,
            Err(_) => {
                let error = integrity_err("Could not serialize desktop replacement request");
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        };
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), Value::String(RECORDS.to_owned()));
        payload.insert(REPLACE.to_owned(), request_value);
        let result = routes
            .command(
                "record.put",
                payload,
                Some(format!("desktop-replacement:{suffix}")),
            )
            .await;
        return Some(match result {
            Ok(receipt) => {
                #[cfg(unix)]
                routes
                    .workspace_bridge
                    .close_tcp_credential(owner, &request.old_credential);
                routes.notify_devices_changed(owner);
                v4_json_response(method, StatusCode::OK, &receipt, request_id)
            }
            Err(error) if error.code == "database_conflict" => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "conflict",
                "Device changed during confirmation. Refresh before retrying.",
                path,
                request_id,
            ),
            Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        });
    } else if orig_rec.get("conflict").is_none_or(Value::is_null) && name_opt.is_none() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "This node is already confirmed.",
            path,
            request_id,
        ));
    }
    updated.insert("conflict".to_owned(), Value::Null);
    if let Some(n) = name_opt {
        let trimmed: String = n.chars().take(80).collect();
        updated.insert("name".to_owned(), Value::String(trimmed));
    }

    let new_state = updated
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_owned();
    let new_cred = updated
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state_or_cred_changed = orig_state != new_state || orig_cred != new_cred;

    let witness = node_policy_witness(
        node_id,
        Some((&orig_rec, row_ver)),
        orig_state == "active",
        Some(Value::Object(updated)),
    );
    let (mut policy, pol_ver) = match read_device_policy(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let check_only = if state_or_cred_changed {
        policy_forget_node_in_place(&mut policy, node_id);
        false
    } else {
        true
    };
    match commit_device_policy(routes, owner, &policy, pol_ver, vec![witness], check_only).await {
        Ok(_) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "node_id": node_id,
                "state": new_state,
                "revoked_credentials": [],
                "disconnected": [],
            }),
            request_id,
        )),
        Err(err) if err.code == "database_conflict" => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "Device changed during confirmation. Refresh before retrying.",
            path,
            request_id,
        )),
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

pub(super) async fn handle_desktop_node_reject(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    let Some((orig_rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "node not found",
            path,
            request_id,
        ));
    };
    use tofu_contracts::desktop_pairing::NodeCredentialSlot;
    let (slot, state) = if orig_rec.get("state").and_then(Value::as_str) == Some("pending") {
        (NodeCredentialSlot::Primary, "removed")
    } else {
        (NodeCredentialSlot::Replacement, "active")
    };
    let Some(credential) = slot.credential(&orig_rec) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "This node has no pairing waiting for confirmation.",
            path,
            request_id,
        ));
    };
    let detach = desktop_node_detachment(node_id, credential, row_ver, tenant_id, slot);
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "node_id": node_id, "state": state, "revoked_credentials": result.credentials,
                    "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "node credential unavailable", path, request_id),
            Err(response) => response,
        },
    )
}
