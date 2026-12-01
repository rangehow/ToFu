//! Native Rust handlers for API v4 Daily Optimizer read routes
//! (mirrors `routes/api_v1/optimizer.py` + `lib/optimizer/storage.py`):
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals`
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals/{proposal_id}`
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/optimizer/proposals/{id}/{approve,reject,revert}` and
//!   `POST /api/v4/optimizer/run-now` (in-process optimizer action executors).

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, query_param, require_owner_id, v4_conditional_read_response,
    v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

enum OptimizerRoute {
    ListProposals,
    GetProposal(String),
}

fn match_route(path: &str) -> Option<OptimizerRoute> {
    if path == "/api/v4/optimizer/proposals" {
        return Some(OptimizerRoute::ListProposals);
    }
    let rest = path.strip_prefix("/api/v4/optimizer/proposals/")?;
    if !rest.is_empty() && !rest.contains('/') {
        return Some(OptimizerRoute::GetProposal(percent_decode_segment(rest)?));
    }
    None
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        OptimizerRoute::ListProposals => Some(
            handle_list_proposals(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
        OptimizerRoute::GetProposal(proposal_id) => Some(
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
        ),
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
