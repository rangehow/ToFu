use crate::auth::AuthContext;
use crate::routes::{
    parse_json_body, random_hex, require_owner_id, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_json_response, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::bindings::*;
use super::delegation_history::*;

pub(super) async fn handle_router_state(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let location = router_home_location(routes, owner_id);
    match read_coordination_binding(routes, owner_id, &location).await {
        Ok(binding) => {
            v4_conditional_read_response(method, headers, &binding.to_router_state(), request_id)
        }
        Err(BindingError::BadRequest(msg)) => v4_bad_request(method, &msg, path, request_id),
        Err(BindingError::Storage(err)) => {
            v4_storage_problem(method, &err, path, request_id, false)
        }
    }
}

pub(super) async fn handle_worker_model(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = match parse_unique_query(query, &["path"], "workerModelQuery") {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(target_path) = params.get("path") else {
        return v4_bad_request(
            method,
            "Invalid router workerModelQuery (workerModelQuery): 'path' is a required property",
            path,
            request_id,
        );
    };
    if target_path.chars().count() > 4096 || target_path.trim().is_empty() {
        return v4_bad_request(
            method,
            "Invalid router workerModelQuery (path): path must be non-empty and at most 4096 characters",
            path,
            request_id,
        );
    }
    match read_coordination_binding(routes, owner_id, target_path).await {
        Ok(binding) => {
            v4_conditional_read_response(method, headers, &binding.to_router_state(), request_id)
        }
        Err(BindingError::BadRequest(msg)) => v4_bad_request(method, &msg, path, request_id),
        Err(BindingError::Storage(err)) => {
            v4_storage_problem(method, &err, path, request_id, false)
        }
    }
}

pub(super) const WORKER_THINKING_DEPTHS: [&str; 6] =
    ["off", "low", "medium", "high", "xhigh", "max"];

pub(super) async fn owner_catalog_has_model(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
    model_id: &str,
) -> Result<bool, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let row = routes.query("model_routing.get", payload).await?;
    Ok(row
        .get("document")
        .and_then(|document| document.get("models"))
        .and_then(Value::as_array)
        .is_some_and(|models| {
            models
                .iter()
                .any(|model| model.get("model_id").and_then(Value::as_str) == Some(model_id))
        }))
}

pub(super) async fn handle_set_worker_model(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if idem_key.is_empty() || idem_key.chars().count() > 128 {
        return Some(v4_bad_request(
            method,
            "Idempotency-Key header is required",
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "path",
            "workerModel",
            "fastWorkerModel",
            "reviewerModel",
            "workerThinkingDepth",
        ]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let Some(target_path) = parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "path must be a non-empty string",
            path,
            request_id,
        ));
    };
    let has_any_field = [
        "workerModel",
        "fastWorkerModel",
        "reviewerModel",
        "workerThinkingDepth",
    ]
    .iter()
    .any(|k| parsed.contains_key(*k));
    if !has_any_field {
        return Some(v4_bad_request(
            method,
            "At least one worker policy field is required",
            path,
            request_id,
        ));
    }
    let tenant_id = tenant_id_str(principal);
    let mut updates: Vec<(&'static str, Option<String>)> = Vec::new();
    for (req_key, setting_key) in [
        ("workerModel", "workerModel"),
        ("fastWorkerModel", "fastWorkerModel"),
        ("reviewerModel", "reviewerModel"),
    ] {
        let Some(val) = parsed.get(req_key) else {
            continue;
        };
        if val.is_null() {
            updates.push((setting_key, None));
            continue;
        }
        let Some(raw_model) = val.as_str() else {
            return Some(v4_bad_request(
                method,
                &format!("{req_key} must be a model id or null"),
                path,
                request_id,
            ));
        };
        let model_id = raw_model.trim();
        if model_id.is_empty() {
            updates.push((setting_key, None));
            continue;
        }
        match owner_catalog_has_model(routes, owner_id, &tenant_id, model_id).await {
            Ok(true) => updates.push((setting_key, Some(model_id.to_owned()))),
            Ok(false) => {
                return Some(v4_bad_request(
                    method,
                    &format!("Unknown model for {req_key}: {model_id}"),
                    path,
                    request_id,
                ))
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }

    let binding = match read_coordination_binding(routes, owner_id, target_path).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id))
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false))
        }
    };
    if binding.availability != "available" || binding.conversation_id.is_empty() {
        return Some(crate::routes::v4_forbidden(
            method,
            "Coordinator is unavailable",
            path,
            request_id,
        ));
    }
    let conv_id = binding.conversation_id.as_str();
    if let Some(raw_depth) = parsed.get("workerThinkingDepth") {
        if raw_depth.is_null() || raw_depth.as_str() == Some("") {
            updates.push(("workerThinkingDepth", None));
        } else if let Some(s) = raw_depth.as_str() {
            let trimmed = s.trim();
            if !WORKER_THINKING_DEPTHS.contains(&trimmed) {
                return Some(v4_bad_request(
                    method,
                    "workerThinkingDepth must be one of off, low, medium, high, xhigh, max, or null to inherit the Coordinator thinkingDepth",
                    path,
                    request_id,
                ));
            }
            updates.push(("workerThinkingDepth", Some(trimmed.to_owned())));
        } else {
            return Some(v4_bad_request(
                method,
                "workerThinkingDepth must be a string or null",
                path,
                request_id,
            ));
        }
    }

    if !updates.is_empty() {
        let mut applied_ok = false;
        for _ in 0..8 {
            let mut get_conv = Map::new();
            get_conv.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
            get_conv.insert("user_id".to_owned(), Value::from(owner_id));
            get_conv.insert("derive_messages".to_owned(), Value::Bool(false));
            let conv_raw = match routes.query("conversation.get", get_conv).await {
                Ok(v) => v,
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
            let Some(conv_obj) = conv_raw.as_object() else {
                return Some(crate::routes::v4_forbidden(
                    method,
                    "Coordinator conversation is unavailable",
                    path,
                    request_id,
                ));
            };
            let before = conv_obj
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("settings"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut after = before.clone();
            for (k, v) in &updates {
                match v {
                    None => {
                        after.remove(*k);
                    }
                    Some(val) => {
                        after.insert((*k).to_owned(), Value::String(val.clone()));
                    }
                }
            }
            if after == before {
                applied_ok = true;
                break;
            }
            let mut upd_payload = Map::new();
            upd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
            upd_payload.insert("user_id".to_owned(), Value::from(owner_id));
            upd_payload.insert("updates".to_owned(), Value::Object(after));
            upd_payload.insert("replace".to_owned(), Value::Bool(true));
            upd_payload.insert("expected_settings".to_owned(), Value::Object(before));
            let cmd_id = random_hex(12)
                .ok()
                .map(|s| format!("router-worker-policy:{owner_id}:{s}"));
            match routes
                .command("conversation.settings.update", upd_payload, cmd_id)
                .await
            {
                Ok(Value::Object(res)) => {
                    if res.get("missing").and_then(Value::as_bool) == Some(true) {
                        return Some(crate::routes::v4_forbidden(
                            method,
                            "Coordinator conversation is unavailable",
                            path,
                            request_id,
                        ));
                    }
                    if res.get("applied").and_then(Value::as_bool) == Some(true) {
                        routes.notify_conv_changed(owner_id, conv_id, None, false);
                        applied_ok = true;
                        break;
                    }
                }
                Ok(_) => {
                    return Some(crate::routes::v4_forbidden(
                        method,
                        "Coordinator conversation is unavailable",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        if !applied_ok {
            return Some(crate::routes::v4_forbidden(
                method,
                "Coordinator conversation is unavailable",
                path,
                request_id,
            ));
        }
    }

    match read_coordination_binding(routes, owner_id, target_path).await {
        Ok(updated) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &updated.to_router_state(),
            request_id,
        )),
        Err(BindingError::BadRequest(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
        Err(BindingError::Storage(err)) => {
            Some(v4_storage_problem(method, &err, path, request_id, false))
        }
    }
}

// ── Standing instructions read & cancel/pause/resume mutations ────────

pub(super) async fn handle_set_session_model(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Err(msg) = require_idempotency_key_256(headers) {
        return Some(v4_bad_request(method, msg, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["conversationId", "model", "reason"]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let Some(conv_id) = parsed
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid router sessionModelRequest (conversationId)",
            path,
            request_id,
        ));
    };
    let requested_model = match parsed.get("model") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 256 => {
            Some(s.trim().to_owned())
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "Invalid router sessionModelRequest (model)",
                path,
                request_id,
            ));
        }
    };
    let reason_ok = parsed
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 2048);
    if !reason_ok {
        return Some(v4_bad_request(
            method,
            "Invalid router sessionModelRequest (reason)",
            path,
            request_id,
        ));
    }

    let mut get_conv = Map::new();
    get_conv.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    get_conv.insert("user_id".to_owned(), Value::from(owner_id));
    get_conv.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_raw = match routes.query("conversation.get", get_conv).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(conv_obj) = conv_raw.as_object() else {
        return Some(v4_forbidden(
            method,
            "Conversation not found in this owner scope",
            path,
            request_id,
        ));
    };
    let previous = conv_obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("modelOverride"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if let Some(ref target_model) = requested_model {
        if target_model != &previous {
            match owner_catalog_has_model(routes, owner_id, &tenant_id_str(principal), target_model)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return Some(v4_bad_request(
                        method,
                        &format!("Unknown session model: {target_model}"),
                        path,
                        request_id,
                    ))
                }
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
    }

    if requested_model.as_deref().unwrap_or("") != previous {
        // Persist or clear `modelOverride` via settings CAS.
        let mut applied_ok = false;
        for _ in 0..8 {
            let mut g = Map::new();
            g.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
            g.insert("user_id".to_owned(), Value::from(owner_id));
            g.insert("derive_messages".to_owned(), Value::Bool(false));
            let current = match routes.query("conversation.get", g).await {
                Ok(v) => v,
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
            let Some(c_obj) = current.as_object() else {
                return Some(v4_forbidden(
                    method,
                    "Conversation is unavailable",
                    path,
                    request_id,
                ));
            };
            let before = c_obj
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("settings"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut after = before.clone();
            if let Some(ref target_model) = requested_model {
                after.insert(
                    "modelOverride".to_owned(),
                    Value::String(target_model.clone()),
                );
            } else {
                after.remove("modelOverride");
            }
            if after == before {
                applied_ok = true;
                break;
            }
            let mut upd = Map::new();
            upd.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
            upd.insert("user_id".to_owned(), Value::from(owner_id));
            upd.insert("updates".to_owned(), Value::Object(after));
            upd.insert("replace".to_owned(), Value::Bool(true));
            upd.insert("expected_settings".to_owned(), Value::Object(before));
            let cmd_id = random_hex(12)
                .ok()
                .map(|s| format!("router-session-model:{owner_id}:{s}"));
            match routes
                .command("conversation.settings.update", upd, cmd_id)
                .await
            {
                Ok(Value::Object(res)) => {
                    if res.get("missing").and_then(Value::as_bool) == Some(true) {
                        return Some(v4_forbidden(
                            method,
                            "Conversation is unavailable",
                            path,
                            request_id,
                        ));
                    }
                    if res.get("applied").and_then(Value::as_bool) == Some(true) {
                        routes.notify_conv_changed(owner_id, conv_id, None, false);
                        applied_ok = true;
                        break;
                    }
                }
                Ok(_) => {
                    return Some(v4_forbidden(
                        method,
                        "Conversation is unavailable",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        if !applied_ok {
            return Some(v4_forbidden(
                method,
                "Conversation is unavailable",
                path,
                request_id,
            ));
        }
    }

    let new_val = requested_model.unwrap_or_default();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conversationId": conv_id,
            "modelOverride": new_val,
            "previousModel": previous,
            "model": new_val,
            "previous_model": previous,
            "execution_started": false,
            "next_step": "The session keeps its conversation, grant, checkout and tool checkpoint. An attempt already running keeps its model; Continue, follow_up or the next continuation uses this model.",
        }),
        request_id,
    ))
}
