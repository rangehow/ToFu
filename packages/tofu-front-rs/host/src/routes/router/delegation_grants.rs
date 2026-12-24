use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_seconds, parse_json_body, read_json_file_bounded, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_json_response, v4_problem_with_code, v4_storage_problem, v4_unauthorized, JsonFileError,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::net::IpAddr;
use std::path::Path;
use std::sync::OnceLock;

use super::bindings::*;
use super::delegation_history::*;

pub(super) const DELEGATION_SCOPES: [&str; 7] = [
    "restart",
    "conversation_control",
    "owner_settings",
    "project_lifecycle",
    "project_repair",
    "scheduler",
    "lead_authority",
];
pub(super) const DELEGATION_STATUSES: [&str; 5] =
    ["accepted", "restarting", "completed", "refused", "failed"];

pub(super) fn standing_delegation_grant(owner_id: i64) -> Map<String, Value> {
    let scopes: Vec<Value> = DELEGATION_SCOPES
        .iter()
        .map(|s| Value::String((*s).to_owned()))
        .collect();
    let mut m = Map::new();
    m.insert("version".to_owned(), Value::from(1));
    m.insert("owner".to_owned(), Value::from(owner_id));
    m.insert("state".to_owned(), Value::String("granted".to_owned()));
    m.insert("revision".to_owned(), Value::from(1));
    m.insert("coverage".to_owned(), Value::String("full".to_owned()));
    m.insert("scopes".to_owned(), Value::Array(scopes));
    m.insert("grantee".to_owned(), Value::Null);
    m.insert("grantedAt".to_owned(), Value::Null);
    m.insert("grantedBy".to_owned(), Value::Null);
    m.insert("assurance".to_owned(), Value::Null);
    m.insert("revokedAt".to_owned(), Value::Null);
    m.insert("revokedBy".to_owned(), Value::Null);
    m.insert("updatedAt".to_owned(), Value::Null);
    m
}

pub(crate) async fn allows_project_follow_up(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    tenant: Option<&str>,
) -> bool {
    let location = router_home_location(routes, owner);
    let Ok(binding) = read_coordination_binding(routes, owner, &location).await else {
        return false;
    };
    if binding.availability != "available" || binding.conversation_id != conversation {
        return false;
    }
    let Ok(grant) = read_approvals_doc_async(routes)
        .await
        .and_then(|doc| project_delegation_grant(&doc, owner))
    else {
        return false;
    };
    grant.get("state").and_then(Value::as_str) == Some("granted")
        && grant.get("grantee").is_some_and(|grantee| {
            grantee["conversationId"] == conversation
                && grantee["bindingRevision"] == binding.revision
                && grantee["tenant"] == json!(tenant)
        })
        && grant
            .get("scopes")
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "project_lifecycle"))
}

pub(super) fn read_approvals_doc_in(data_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = data_dir.join("lifecycle_approvals.json");
    let text = match read_json_file_bounded(&path) {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut empty = Map::new();
            empty.insert("records".to_owned(), Value::Array(Vec::new()));
            return Ok(empty);
        }
        Err(_) => {
            return Err("The approval store could not be read; nothing ran".to_owned());
        }
    };
    let Value::Object(doc) = serde_json::from_str::<Value>(&text)
        .map_err(|_| "The approval store could not be read; nothing ran".to_owned())?
    else {
        return Err("The approval store could not be read; nothing ran".to_owned());
    };
    if let Some(records) = doc.get("records") {
        if !records.is_array() {
            return Err("The approval store could not be read; nothing ran".to_owned());
        }
    }
    if let Some(delegations) = doc.get("delegations") {
        if !delegations.is_object() {
            return Err("The approval store could not be read; nothing ran".to_owned());
        }
    }
    if let Some(actions) = doc.get("delegatedActions") {
        if !actions.is_array() {
            return Err("The approval store could not be read; nothing ran".to_owned());
        }
    }
    Ok(doc)
}

pub(super) async fn read_approvals_doc_async(
    routes: &NativeRoutes,
) -> Result<Map<String, Value>, String> {
    let data_dir = routes.data_dir();
    crate::spawn_blocking(move || read_approvals_doc_in(&data_dir))
        .await
        .unwrap_or_else(|_| Err("The approval store could not be read; nothing ran".to_owned()))
}

pub(super) fn project_delegation_grant(
    doc: &Map<String, Value>,
    owner_id: i64,
) -> Result<Map<String, Value>, String> {
    let owner_key = owner_id.to_string();
    let Some(delegations) = doc.get("delegations").and_then(Value::as_object) else {
        return Ok(standing_delegation_grant(owner_id));
    };
    let Some(raw_rec) = delegations.get(&owner_key) else {
        return Ok(standing_delegation_grant(owner_id));
    };
    let Some(rec) = raw_rec.as_object() else {
        return Err("The approval store could not be read; nothing ran".to_owned());
    };
    if rec.get("state").and_then(Value::as_str) == Some("revoked") {
        let mut grant = standing_delegation_grant(owner_id);
        grant.insert("state".to_owned(), Value::String("revoked".to_owned()));
        grant.insert(
            "revision".to_owned(),
            Value::from(rec.get("revision").and_then(Value::as_i64).unwrap_or(0)),
        );
        grant.insert(
            "revokedAt".to_owned(),
            rec.get("revokedAt").cloned().unwrap_or(Value::Null),
        );
        grant.insert(
            "revokedBy".to_owned(),
            rec.get("revokedBy").cloned().unwrap_or(Value::Null),
        );
        grant.insert(
            "updatedAt".to_owned(),
            rec.get("updatedAt").cloned().unwrap_or(Value::Null),
        );
        return Ok(grant);
    }
    let scopes: Vec<Value> = DELEGATION_SCOPES
        .iter()
        .map(|s| Value::String((*s).to_owned()))
        .collect();
    let mut grant = rec.clone();
    grant.insert("coverage".to_owned(), Value::String("full".to_owned()));
    grant.insert("scopes".to_owned(), Value::Array(scopes));
    Ok(grant)
}

pub(super) fn action_needs_boot_identity(record: &Map<String, Value>) -> bool {
    if record.get("status").and_then(Value::as_str) != Some("restarting") {
        return false;
    }
    record
        .get("acceptedAt")
        .and_then(Value::as_f64)
        .is_some_and(f64::is_finite)
}

pub(super) fn process_boot_ts() -> f64 {
    static BOOT_TS: OnceLock<f64> = OnceLock::new();
    *BOOT_TS.get_or_init(now_seconds)
}

pub(super) fn process_boot_id() -> &'static str {
    crate::process_boot_id()
}

pub(super) fn read_manager_state_in(data_dir: &Path) -> Value {
    read_json_file_bounded(&data_dir.join("server-manager-state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null)
}

/// Project the persisted manager restart outcome for a `restarting` action.
/// The manager's state file is the sole authority for restart settlement; the
/// current process generation proves a completed handover.
pub(super) fn observed_delegated_action_from_state(
    state: &Value,
    record: &Map<String, Value>,
) -> Value {
    let accepted = record.get("acceptedAt").cloned().unwrap_or(Value::Null);
    let mut outcome = state.get("lastRestart").cloned().unwrap_or(Value::Null);
    if let (Some(obj), Some(ready)) = (outcome.as_object_mut(), state.get("workerReadyLoggedAt")) {
        obj.insert("workerReadyLoggedAt".to_owned(), ready.clone());
    }
    let served = outcome
        .get("outcome")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "spawned")
        && outcome
            .get("workerReadyLoggedAt")
            .and_then(Value::as_f64)
            .zip(outcome.get("settledAt").and_then(Value::as_f64))
            .is_some_and(|(ready, settled)| ready >= settled);
    observed_restart_outcome(
        &accepted,
        &outcome,
        process_boot_ts(),
        process_boot_id(),
        served,
    )
}

pub(super) fn valid_restart_timestamp(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if val.is_boolean() {
        return None;
    }
    let f = val.as_f64()?;
    f.is_finite().then_some(f)
}

pub(super) fn observed_restart_outcome(
    accepted: &Value,
    outcome: &Value,
    boot_ts: f64,
    boot_id: &str,
    worker_served_since: bool,
) -> Value {
    use tofu_core_utils::pycompat::{py_str, py_truthy};

    let Some(acc) = valid_restart_timestamp(Some(accepted)) else {
        return Value::Null;
    };
    let kind = outcome.get("outcome").and_then(Value::as_str).unwrap_or("");
    if kind == "refused" {
        let msg = outcome
            .get("message")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let stage_part = match outcome.get("stage") {
            Some(v) if py_truthy(v) => format!(" (stage: {})", py_str(v)),
            _ => String::new(),
        };
        return json!({
            "status": "failed",
            "code": "restart_refused_by_manager",
            "detail": format!(
                "The server manager refused the restart before stopping the server, \
                 which keeps serving: {msg}{stage_part}"
            ),
        });
    }
    if kind == "paused" {
        let msg = outcome
            .get("message")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        return json!({
            "status": "failed",
            "code": "restart_recovery_paused",
            "detail": format!(
                "The old server stopped, but its replacement failed to start repeatedly and the \
                 server manager paused recovery; an explicit restart is needed: {msg}"
            ),
        });
    }
    if matches!(kind, "started" | "retrying" | "deferred") {
        return Value::Null;
    }
    let mut unclean = String::new();
    if let Some(closes) = outcome.get("uncleanCloses").and_then(Value::as_array) {
        for close in closes {
            let svc = close
                .get("service")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            let det = close
                .get("detail")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            unclean.push_str(&format!(
                " It replaced the {svc} host after an unclean close ({det}); \
                 the successor recovered it as after a crash."
            ));
        }
    }
    if boot_ts > acc {
        return json!({
            "status": "completed",
            "code": Value::Null,
            "detail": format!(
                "The server restarted: generation {boot_id} booted after the handover.{unclean}"
            ),
        });
    }
    if kind == "spawned" && worker_served_since {
        let pid = outcome
            .get("workerPid")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        return json!({
            "status": "completed",
            "code": Value::Null,
            "detail": format!(
                "The server restarted: the manager\u{2019}s replacement worker \
                 (pid {pid}) serves; this host was kept running.{unclean}"
            ),
        });
    }
    Value::Null
}

/// Apply an observed restart settlement to a stored action record using a
/// preloaded `server-manager-state.json` snapshot.
pub(super) fn settle_observed_action_with_state(
    manager_state: Option<&Value>,
    record: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = record.clone();
    if !action_needs_boot_identity(record) {
        return out;
    }
    let null_state = Value::Null;
    let state = manager_state.unwrap_or(&null_state);
    if let Value::Object(observed) = observed_delegated_action_from_state(state, record) {
        if let Some(status) = observed.get("status").cloned() {
            out.insert("status".to_owned(), status);
        }
        out.insert(
            "code".to_owned(),
            observed.get("code").cloned().unwrap_or(Value::Null),
        );
        if let Some(detail) = observed.get("detail").cloned() {
            out.insert("detail".to_owned(), detail);
        }
    }
    out
}

pub(super) async fn settle_owner_delegated_actions(
    routes: &NativeRoutes,
    records: Vec<Map<String, Value>>,
) -> Vec<Map<String, Value>> {
    let needs_state = records.iter().any(action_needs_boot_identity);
    let state = if needs_state {
        let data_dir = routes.data_dir();
        crate::spawn_blocking(move || read_manager_state_in(&data_dir))
            .await
            .ok()
    } else {
        None
    };
    records
        .iter()
        .map(|rec| settle_observed_action_with_state(state.as_ref(), rec))
        .collect()
}

pub(super) fn requested_at_f64(record: &Map<String, Value>) -> f64 {
    record
        .get("requestedAt")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

pub(super) fn is_valid_since_str(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let mut parts = raw.split('.');
    let Some(int_part) = parts.next() else {
        return false;
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(frac) => {
            !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none()
        }
    }
}

pub(super) async fn handle_owner_delegation(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let data_dir = routes.data_dir();
    let loaded = crate::spawn_blocking(move || {
        let doc = read_approvals_doc_in(&data_dir)?;
        let raw_actions: Vec<Map<String, Value>> = doc
            .get("delegatedActions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|obj| obj.get("owner").and_then(is_strict_int) == Some(owner_id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let manager_state = raw_actions
            .iter()
            .any(action_needs_boot_identity)
            .then(|| read_manager_state_in(&data_dir));
        let actions: Vec<Map<String, Value>> = raw_actions
            .iter()
            .map(|obj| settle_observed_action_with_state(manager_state.as_ref(), obj))
            .collect();
        Ok::<(Map<String, Value>, Vec<Map<String, Value>>), String>((doc, actions))
    })
    .await
    .unwrap_or_else(|_| Err("The approval store could not be read; nothing ran".to_owned()));
    let (doc, mut actions) = match loaded {
        Ok(pair) => pair,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                &detail,
                path,
                request_id,
            ));
        }
    };
    let grant = match project_delegation_grant(&doc, owner_id) {
        Ok(g) => g,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                &detail,
                path,
                request_id,
            ));
        }
    };
    actions.sort_by(|a, b| {
        requested_at_f64(b)
            .partial_cmp(&requested_at_f64(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let location = router_home_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    let active = grant.get("state").and_then(Value::as_str) == Some("granted");
    let data = json!({
        "grant": Value::Object(grant),
        "active": active,
        "router": {
            "conversationId": binding.conversation_id,
            "revision": binding.revision,
            "availability": binding.availability,
        },
        "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>(),
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) fn revoked_delegation_default(owner_id: i64) -> Map<String, Value> {
    let mut m = standing_delegation_grant(owner_id);
    m.insert("state".to_owned(), Value::String("revoked".to_owned()));
    m.insert("revision".to_owned(), Value::from(0));
    m
}

pub(super) fn delegation_coverage_is_full(rec: &Map<String, Value>) -> bool {
    match rec.get("coverage") {
        None => rec
            .get("scopes")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                let has_restart = arr.iter().any(|v| v.as_str() == Some("restart"));
                let has_conv = arr
                    .iter()
                    .any(|v| v.as_str() == Some("conversation_control"));
                has_restart && has_conv
            }),
        Some(Value::String(s)) => s == "full",
        Some(_) => false,
    }
}
pub(super) async fn handle_owner_delegation_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: admin",
            path,
            request_id,
        ));
    }
    if let Err(msg) = require_idempotency_key_256(headers) {
        return Some(v4_bad_request(method, msg, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["granted"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let Some(granted) = parsed.get("granted").and_then(Value::as_bool) else {
        return Some(v4_bad_request(
            method,
            "Invalid router ownerDelegationRequest (granted): boolean required",
            path,
            request_id,
        ));
    };

    let location = router_home_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };

    let (actor, grantee_val): (Value, Option<Value>) = if granted {
        let provenance = match crate::routes::config_surface::build_human_ui_provenance(
            headers, query, peer_ip, ctx, owner_id,
        ) {
            Ok(p) => p,
            Err(msg) => return Some(v4_forbidden(method, msg, path, request_id)),
        };
        if binding.availability != "available" || binding.conversation_id.is_empty() {
            return Some(v4_forbidden(
                method,
                "Open the main coordinator before granting it your delegation",
                path,
                request_id,
            ));
        }
        let grantee = json!({
            "kind": "global_router",
            "conversationId": binding.conversation_id,
            "bindingRevision": binding.revision,
            "tenant": ctx.tenant_id,
        });
        (provenance, Some(grantee))
    } else {
        let provenance = crate::routes::config_surface::build_request_provenance(
            headers, query, peer_ip, ctx, owner_id,
        );
        (provenance, None)
    };

    let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
    let now = now_seconds();
    let owner_key = owner_id.to_string();
    let scopes_arr: Vec<Value> = DELEGATION_SCOPES
        .iter()
        .map(|s| Value::String((*s).to_owned()))
        .collect();
    let assurance = if actor.get("credential").and_then(Value::as_str) == Some("session") {
        "authenticated"
    } else {
        "advisory"
    };

    let update_res = crate::spawn_blocking(move || {
        update_json_file_atomic(
            &approvals_path,
            json!({"records": []}),
            true,
            move |current| -> Result<(Option<Value>, Map<String, Value>), String> {
                let mut doc = match current {
                    Value::Null => {
                        let mut m = Map::new();
                        m.insert("records".to_owned(), Value::Array(Vec::new()));
                        m
                    }
                    Value::Object(m) => {
                        if !m.get("records").is_some_and(Value::is_array) {
                            return Err(
                                "The approval store could not be read; nothing ran".to_owned()
                            );
                        }
                        m
                    }
                    _ => return Err("The approval store could not be read; nothing ran".to_owned()),
                };
                let delegations = match doc.get("delegations") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(m)) => m.clone(),
                    Some(_) => {
                        return Err("The approval store could not be read; nothing ran".to_owned());
                    }
                };
                let stored = match delegations.get(&owner_key) {
                    None => None,
                    Some(Value::Object(o)) => Some(o.clone()),
                    Some(_) => {
                        return Err("The approval store could not be read; nothing ran".to_owned());
                    }
                };
                let target_state = if granted { "granted" } else { "revoked" };
                let current_rec = stored
                    .clone()
                    .unwrap_or_else(|| revoked_delegation_default(owner_id));
                let already_same = stored.is_some()
                    && current_rec.get("state").and_then(Value::as_str) == Some(target_state)
                    && (!granted
                        || (current_rec.get("grantee") == grantee_val.as_ref()
                            && delegation_coverage_is_full(&current_rec)));
                if already_same {
                    return Ok((None, doc));
                }
                let prev_rev = current_rec
                    .get("revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut next_rec = current_rec;
                next_rec.insert("state".to_owned(), Value::String(target_state.to_owned()));
                next_rec.insert("revision".to_owned(), Value::from(prev_rev + 1));
                next_rec.insert("coverage".to_owned(), Value::String("full".to_owned()));
                next_rec.insert("scopes".to_owned(), Value::Array(scopes_arr));
                next_rec.insert("updatedAt".to_owned(), Value::from(now));
                if granted {
                    next_rec.insert("grantee".to_owned(), grantee_val.unwrap_or(Value::Null));
                    next_rec.insert("grantedAt".to_owned(), Value::from(now));
                    next_rec.insert("grantedBy".to_owned(), actor);
                    next_rec.insert("assurance".to_owned(), Value::String(assurance.to_owned()));
                    next_rec.insert("revokedAt".to_owned(), Value::Null);
                    next_rec.insert("revokedBy".to_owned(), Value::Null);
                } else {
                    next_rec.insert("revokedAt".to_owned(), Value::from(now));
                    next_rec.insert("revokedBy".to_owned(), actor);
                }
                let mut next_delegations = delegations;
                next_delegations.insert(owner_key, Value::Object(next_rec));
                doc.insert("delegations".to_owned(), Value::Object(next_delegations));
                let out_doc = doc.clone();
                Ok((Some(Value::Object(doc)), out_doc))
            },
        )
    })
    .await;

    let final_doc = match update_res {
        Ok(Ok(doc)) => doc,
        Ok(Err(JsonFileError::Mutator(detail))) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                &detail,
                path,
                request_id,
            ));
        }
        Ok(Err(_)) | Err(_) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "The approval store could not be read; nothing ran",
                path,
                request_id,
            ));
        }
    };

    let grant = match project_delegation_grant(&final_doc, owner_id) {
        Ok(g) => g,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                &detail,
                path,
                request_id,
            ));
        }
    };
    let raw_owner_actions: Vec<Map<String, Value>> = final_doc
        .get("delegatedActions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .filter(|obj| obj.get("owner").and_then(is_strict_int) == Some(owner_id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut actions = settle_owner_delegated_actions(routes, raw_owner_actions).await;
    actions.sort_by(|a, b| {
        requested_at_f64(b)
            .partial_cmp(&requested_at_f64(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let active = grant.get("state").and_then(Value::as_str) == Some("granted");
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "grant": Value::Object(grant),
            "active": active,
            "router": {
                "conversationId": binding.conversation_id,
                "revision": binding.revision,
                "availability": binding.availability,
            },
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>(),
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_and_manager_state_reads_reject_symlink_and_oversized() {
        // Missing files preserve empty records and Value::Null.
        let tmp_missing = tempfile::tempdir().unwrap();
        let empty = read_approvals_doc_in(tmp_missing.path()).unwrap();
        assert_eq!(empty.get("records"), Some(&json!([])));
        assert_eq!(read_manager_state_in(tmp_missing.path()), Value::Null);

        // Normal regular files load faithfully.
        let tmp_ok = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp_ok.path().join("lifecycle_approvals.json"),
            r#"{"records":[{"id":"r1"}]}"#,
        )
        .unwrap();
        std::fs::write(
            tmp_ok.path().join("server-manager-state.json"),
            r#"{"workerReadyLoggedAt":42}"#,
        )
        .unwrap();
        let doc = read_approvals_doc_in(tmp_ok.path()).unwrap();
        assert_eq!(doc.get("records"), Some(&json!([{"id": "r1"}])));
        assert_eq!(
            read_manager_state_in(tmp_ok.path()),
            json!({"workerReadyLoggedAt": 42})
        );

        // Corrupt JSON fails closed.
        let tmp_bad = tempfile::tempdir().unwrap();
        std::fs::write(tmp_bad.path().join("lifecycle_approvals.json"), "{bad").unwrap();
        std::fs::write(tmp_bad.path().join("server-manager-state.json"), "{bad").unwrap();
        assert!(read_approvals_doc_in(tmp_bad.path()).is_err());
        assert_eq!(read_manager_state_in(tmp_bad.path()), Value::Null);

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) valid JSON fails closed.
        let tmp_big = tempfile::tempdir().unwrap();
        let suffix = r#""}"#;
        let app_prefix = r#"{"records":[{"id":"r1"}],"pad":""#;
        let app_pad =
            "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - app_prefix.len() - suffix.len());
        std::fs::write(
            tmp_big.path().join("lifecycle_approvals.json"),
            format!("{app_prefix}{app_pad}{suffix}"),
        )
        .unwrap();
        let mgr_prefix = r#"{"workerReadyLoggedAt":42,"pad":""#;
        let mgr_pad =
            "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - mgr_prefix.len() - suffix.len());
        std::fs::write(
            tmp_big.path().join("server-manager-state.json"),
            format!("{mgr_prefix}{mgr_pad}{suffix}"),
        )
        .unwrap();
        assert!(
            read_approvals_doc_in(tmp_big.path()).is_err(),
            "oversized lifecycle_approvals.json must fail closed"
        );
        assert_eq!(
            read_manager_state_in(tmp_big.path()),
            Value::Null,
            "oversized server-manager-state.json must fail closed"
        );

        #[cfg(unix)]
        {
            let tmp_link = tempfile::tempdir().unwrap();
            let app_target = tmp_link.path().join("outside-approvals.json");
            let mgr_target = tmp_link.path().join("outside-manager.json");
            std::fs::write(&app_target, r#"{"records":[{"id":"r1"}]}"#).unwrap();
            std::fs::write(&mgr_target, r#"{"workerReadyLoggedAt":42}"#).unwrap();
            let app_link = tmp_link.path().join("lifecycle_approvals.json");
            let mgr_link = tmp_link.path().join("server-manager-state.json");
            std::os::unix::fs::symlink(&app_target, &app_link).unwrap();
            std::os::unix::fs::symlink(&mgr_target, &mgr_link).unwrap();
            assert!(
                read_approvals_doc_in(tmp_link.path()).is_err(),
                "symlinked lifecycle_approvals.json must fail closed"
            );
            assert_eq!(
                read_manager_state_in(tmp_link.path()),
                Value::Null,
                "symlinked server-manager-state.json must fail closed"
            );

            // Dangling symlink must fail closed rather than look like NotFound.
            std::fs::remove_file(&app_link).unwrap();
            std::os::unix::fs::symlink(tmp_link.path().join("missing.json"), &app_link).unwrap();
            assert!(
                read_approvals_doc_in(tmp_link.path()).is_err(),
                "dangling symlink lifecycle_approvals.json must fail closed"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn approvals_and_manager_state_reads_reject_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let app_fifo = tmp.path().join("lifecycle_approvals.json");
        let mgr_fifo = tmp.path().join("server-manager-state.json");
        for fifo in [&app_fifo, &mgr_fifo] {
            let status = std::process::Command::new("mkfifo")
                .arg(fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
        }

        let dir_a = tmp.path().to_path_buf();
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        let h_a = std::thread::spawn(move || {
            let _ = tx_a.send(read_approvals_doc_in(&dir_a));
        });
        match rx_a.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                let _ = h_a.join();
                assert!(
                    res.is_err(),
                    "FIFO lifecycle_approvals.json must fail closed"
                );
            }
            Err(_) => {
                let _ = open(
                    &app_fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = h_a.join();
                panic!("read_approvals_doc_in blocked on FIFO");
            }
        }

        let dir_m = tmp.path().to_path_buf();
        let (tx_m, rx_m) = std::sync::mpsc::channel();
        let h_m = std::thread::spawn(move || {
            let _ = tx_m.send(read_manager_state_in(&dir_m));
        });
        match rx_m.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = h_m.join();
                assert_eq!(
                    val,
                    Value::Null,
                    "FIFO server-manager-state.json must fail closed"
                );
            }
            Err(_) => {
                let _ = open(
                    &mgr_fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = h_m.join();
                panic!("read_manager_state_in blocked on FIFO");
            }
        }
    }
}
