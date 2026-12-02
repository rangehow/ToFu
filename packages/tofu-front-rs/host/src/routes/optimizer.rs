//! Native Rust handlers for API v4 Daily Optimizer read and reject routes
//! (mirrors `routes/api_v1/optimizer.py` + `lib/optimizer/storage.py`):
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals`
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals/{proposal_id}`
//! - `POST` `/api/v4/optimizer/proposals/{proposal_id}/reject` (admin)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/optimizer/proposals/{id}/{approve,revert}` and
//!   `POST /api/v4/optimizer/run-now` (in-process optimizer action executors
//!   and `lib.reload_config()`).

use crate::auth::AuthContext;
use crate::routes::{
    optional_str, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_json_response,
    v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::path::Path;

enum OptimizerRoute {
    ListProposals,
    GetProposal(String),
    RejectProposal(String),
}

fn match_route(path: &str) -> Option<OptimizerRoute> {
    if path == "/api/v4/optimizer/proposals" {
        return Some(OptimizerRoute::ListProposals);
    }
    let rest = path.strip_prefix("/api/v4/optimizer/proposals/")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(raw_id) = rest.strip_suffix("/reject") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some(OptimizerRoute::RejectProposal(percent_decode_segment(
                raw_id,
            )?));
        }
        return None;
    }
    if !rest.contains('/') {
        return Some(OptimizerRoute::GetProposal(percent_decode_segment(rest)?));
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && matches!(match_route(path), Some(OptimizerRoute::RejectProposal(_)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        OptimizerRoute::ListProposals => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_list_proposals(routes, method, path, query, headers, principal, request_id)
                    .await,
            )
        }
        OptimizerRoute::GetProposal(proposal_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_get_proposal(
                    routes,
                    &proposal_id,
                    method,
                    path,
                    headers,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        OptimizerRoute::RejectProposal(proposal_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_reject_proposal(
                    routes,
                    &proposal_id,
                    method,
                    path,
                    headers,
                    body,
                    principal,
                    request_id,
                )
                .await,
            )
        }
    }
}

fn decode_json_columns(row: &mut Map<String, Value>, cols: &[&str]) {
    for col in cols {
        if let Some(Value::String(raw)) = row.get(*col) {
            if !raw.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                    row.insert((*col).to_owned(), parsed);
                }
            }
        }
    }
}

async fn handle_list_proposals(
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
    let status = query_param(query, "status")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let limit = query_param(query, "limit")
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 500);

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("status".to_owned(), Value::String(status));
    payload.insert("limit".to_owned(), Value::from(limit));
    let mut rows = match routes.query("optimizer.proposal.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    for row in &mut rows {
        if let Some(obj) = row.as_object_mut() {
            decode_json_columns(obj, &["action_args", "evidence"]);
        }
    }
    v4_conditional_read_response(method, headers, &json!({"proposals": rows}), request_id)
}

async fn handle_get_proposal(
    routes: &NativeRoutes,
    proposal_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    let mut prop = match routes
        .query("optimizer.proposal.get", payload.clone())
        .await
    {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => return v4_not_found(method, "Proposal not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    decode_json_columns(&mut prop, &["action_args", "evidence"]);

    // Soft-fail action_log lookup matching `routes/api_v1/optimizer.py`.
    let action_log = match routes.query("optimizer.action.for_proposal", payload).await {
        Ok(Value::Object(mut obj)) if !obj.is_empty() => {
            decode_json_columns(&mut obj, &["pre_metric", "outcome_metric"]);
            Value::Object(obj)
        }
        _ => Value::Null,
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "proposal": Value::Object(prop),
            "action_log": action_log,
        }),
        request_id,
    )
}

fn optimizer_enabled(data_dir: &Path) -> bool {
    if let Ok(raw) = std::env::var("TOFU_OPTIMIZER_ENABLED") {
        let trimmed = raw.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            return !matches!(trimmed.as_str(), "0" | "false" | "no" | "off");
        }
    }
    let cfg_path = data_dir.join("config").join("config.json");
    if let Ok(raw) = std::fs::read_to_string(cfg_path) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
            if let Some(Value::Bool(enabled)) = obj.get("optimizer_enabled") {
                return *enabled;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_reject_proposal(
    routes: &NativeRoutes,
    proposal_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
        return v4_forbidden(method, "admin scope required", path, request_id);
    }
    if !optimizer_enabled(&routes.data_dir()) {
        return v4_forbidden(
            method,
            "Daily Optimizer is disabled. Enable it in Settings → 功能模块 → 每日优化器.",
            path,
            request_id,
        );
    }
    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    get_payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    match routes.query("optimizer.proposal.get", get_payload).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => {}
        Ok(_) => return v4_not_found(method, "Proposal not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }

    let parsed = match parse_json_body(body, headers, false, false, Some(&["reason"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_reason = match optional_str(&parsed, "reason", "", Some(400)) {
        Ok(r) => r,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let final_reason: String = if raw_reason.is_empty() {
        "manual reject".to_owned()
    } else {
        raw_reason.chars().take(500).collect()
    };

    let mut update_payload = Map::new();
    update_payload.insert("user_id".to_owned(), Value::from(owner_id));
    update_payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    update_payload.insert("status".to_owned(), Value::String("rejected".to_owned()));
    update_payload.insert("reason".to_owned(), Value::String(final_reason));

    let cmd_id = random_hex(12)
        .ok()
        .map(|s| format!("optimizer.proposal.update:{s}"));
    if let Err(err) = routes
        .command("optimizer.proposal.update", update_payload, cmd_id)
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"status": "rejected"}),
        request_id,
    )
}
