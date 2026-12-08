//! Native Rust handlers for API v4 Daily Optimizer proposals and run requests.
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals`
//! - `GET` / `HEAD` `/api/v4/optimizer/proposals/{proposal_id}`
//! - `POST` `/api/v4/optimizer/proposals/{proposal_id}/reject` (admin)
//!
//! - `POST /api/v4/optimizer/run-now` runs the metered proposer and saves reviews.

mod evidence;
mod run;
mod scheduled;

pub use scheduled::run_scheduled_optimizer;
pub use tofu_scheduler::manager::{daily_optimizer_catchup_date, daily_optimizer_clock};

use crate::auth::AuthContext;
use crate::routes::capabilities::optimizer_enabled;
use crate::routes::{
    optional_str, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::optimizer_fetch_quality as quality;

enum OptimizerRoute {
    Evidence,
    ListProposals,
    GetProposal(String),
    ApproveProposal(String),
    RejectProposal(String),
    RevertProposal(String),
    RunNow,
}

fn match_route(path: &str) -> Option<OptimizerRoute> {
    if path == "/api/v4/optimizer/proposals" {
        return Some(OptimizerRoute::ListProposals);
    }
    if path == "/api/v4/optimizer/evidence" {
        return Some(OptimizerRoute::Evidence);
    }
    if path == "/api/v4/optimizer/run-now" {
        return Some(OptimizerRoute::RunNow);
    }
    let rest = path.strip_prefix("/api/v4/optimizer/proposals/")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(raw_id) = rest.strip_suffix("/approve") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some(OptimizerRoute::ApproveProposal(percent_decode_segment(
                raw_id,
            )?));
        }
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
    if let Some(raw_id) = rest.strip_suffix("/revert") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some(OptimizerRoute::RevertProposal(percent_decode_segment(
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
    *method == Method::POST
        && matches!(
            match_route(path),
            Some(
                OptimizerRoute::ApproveProposal(_)
                    | OptimizerRoute::RejectProposal(_)
                    | OptimizerRoute::RevertProposal(_)
                    | OptimizerRoute::RunNow
            )
        )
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
        OptimizerRoute::Evidence => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_evidence(routes, method, path, query, principal, request_id).await)
        }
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
        OptimizerRoute::ApproveProposal(proposal_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_approve_proposal(routes, &proposal_id, method, path, principal, request_id).await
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
        OptimizerRoute::RevertProposal(proposal_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_revert_proposal(routes, &proposal_id, method, path, principal, request_id).await
        }
        OptimizerRoute::RunNow => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_run_now(routes, method, path, headers, body, principal, request_id).await)
        }
    }
}

async fn handle_run_now(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some((actor, owner)) = principal.zip(require_owner_id(principal)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !actor.has_scope("admin") || !optimizer_read_in_scope(routes, principal, owner) {
        return v4_forbidden(
            method,
            "Optimizer run is outside the administrator's storage scope",
            path,
            request_id,
        );
    }
    if !optimizer_enabled(routes) {
        return v4_forbidden(
            method,
            "Daily Optimizer is disabled. Enable it in Settings → 功能模块 → 每日优化器.",
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["dry_run", "window_hours"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let dry_run = match parsed.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return v4_bad_request(method, "dry_run must be a boolean", path, request_id),
    };
    let window_hours = match parsed.get("window_hours") {
        None | Some(Value::Null) => tofu_contracts::optimizer_run::DEFAULT_WINDOW_HOURS,
        Some(value) => match crate::routes::is_strict_int(value)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| (1..=tofu_contracts::optimizer_run::MAX_WINDOW_HOURS).contains(value))
        {
            Some(value) => value,
            None => {
                return v4_bad_request(
                    method,
                    "window_hours must be an integer between 1 and 336",
                    path,
                    request_id,
                )
            }
        },
    };
    let Some(executor) = routes.task_execution().cloned() else {
        return v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "optimizer_execution_unavailable",
            "The native Optimizer execution owner is unavailable.",
            path,
            request_id,
        );
    };
    let Some(scope) = u64::try_from(owner)
        .ok()
        .and_then(|owner| run::scope(actor, owner, headers, window_hours, dry_run))
    else {
        return v4_bad_request(method, "Invalid Idempotency-Key", path, request_id);
    };
    let task = match run::prepare(routes, actor, scope).await {
        Ok(task) => task,
        Err(error) => return run_problem(method, path, request_id, error),
    };
    // Keep projecting an admitted run if the HTTP client disconnects.
    let finish = tokio::spawn(run::finish(routes.route_store().clone(), executor, task));
    match finish.await {
        Ok(Ok(result)) => v4_json_response(method, StatusCode::OK, &result, request_id),
        Ok(Err(error)) => run_problem(method, path, request_id, error),
        Err(_) => run_problem(method, path, request_id, run::Failure::Worker),
    }
}

fn run_problem(
    method: &Method,
    path: &str,
    request_id: &str,
    error: run::Failure,
) -> Response<BoxBody> {
    let (status, code, detail) = match error {
        run::Failure::Storage(error) => {
            return v4_storage_problem(method, &error, path, request_id, false)
        }
        run::Failure::Execution(error) => {
            return crate::routes::v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            );
        }
        run::Failure::Worker => (
            StatusCode::SERVICE_UNAVAILABLE,
            "optimizer_execution_unavailable",
            "The native Optimizer execution owner could not complete this request.",
        ),
        run::Failure::Evidence => (
            StatusCode::BAD_GATEWAY,
            "optimizer_evidence_integrity",
            "Retained optimizer evidence could not be verified.",
        ),
        run::Failure::ModelUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "optimizer_model_unavailable",
            "The owner has no verified low-cost model route.",
        ),
        run::Failure::InvalidResult => (
            StatusCode::BAD_GATEWAY,
            "optimizer_proposal_invalid",
            "The saved model response contains no valid optimizer proposal.",
        ),
    };
    v4_problem_with_code(method, status, code, detail, path, request_id)
}

async fn handle_evidence(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("admin"))
        || !optimizer_read_in_scope(routes, principal, owner)
    {
        return v4_forbidden(
            method,
            "Optimizer access requires an administrator in this storage scope",
            path,
            request_id,
        );
    }
    let window = match query {
        None | Some("") => Some(evidence::DEFAULT_WINDOW_HOURS),
        Some(query) => {
            let mut parameters = url::form_urlencoded::parse(query.as_bytes());
            let first = parameters.next();
            match (first, parameters.next()) {
                (Some((name, value)), None) if name == "window_hours" => value
                    .parse::<i64>()
                    .ok()
                    .filter(|hours| (1..=evidence::MAX_WINDOW_HOURS).contains(hours)),
                _ => None,
            }
        }
    };
    let Some(window) = window else {
        return v4_bad_request(
            method,
            "window_hours must be an integer between 1 and 336",
            path,
            request_id,
        );
    };
    match evidence::collect(routes, owner, window).await {
        Ok(bundle) => v4_json_response(method, StatusCode::OK, &bundle, request_id),
        Err(evidence::EvidenceError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, false)
        }
        Err(evidence::EvidenceError::Invalid) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "optimizer_evidence_integrity",
            "Retained optimizer evidence could not be verified.",
            path,
            request_id,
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

fn optimizer_read_in_scope(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
) -> bool {
    let authenticated_tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        return u64::try_from(owner).ok() == Some(bound_owner) && authenticated_tenant.is_none();
    }
    authenticated_tenant.is_none_or(|tenant| {
        routes
            .store
            .bound_tofudb_tenant()
            .is_some_and(|bound| bound.to_string() == tenant)
    })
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
    if !optimizer_read_in_scope(routes, principal, owner_id) {
        return v4_forbidden(
            method,
            "Optimizer proposals belong to a different storage scope",
            path,
            request_id,
        );
    }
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
    if !optimizer_read_in_scope(routes, principal, owner_id) {
        return v4_forbidden(
            method,
            "Optimizer proposals belong to a different storage scope",
            path,
            request_id,
        );
    }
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
    if principal.is_none_or(|ctx| !ctx.has_scope("admin"))
        || !optimizer_read_in_scope(routes, principal, owner_id)
    {
        return v4_forbidden(method, "admin scope required", path, request_id);
    }
    if !optimizer_enabled(routes) {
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
    update_payload.insert("expected_status".to_owned(), json!("pending_review"));

    let cmd_id = random_hex(12)
        .ok()
        .map(|s| format!("optimizer.proposal.update:{s}"));
    match routes
        .command("optimizer.proposal.update", update_payload, cmd_id)
        .await
    {
        Ok(changed) if changed["changed"] == true => {}
        Ok(_) => match routes.query("optimizer.proposal.get", get_payload).await {
            Ok(row) if row.is_null() => {
                return v4_not_found(method, "Proposal not found", path, request_id);
            }
            Ok(row) if row["status"] == "rejected" => {}
            Ok(_) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "optimizer_review_closed",
                    "Only a proposal awaiting review can be rejected.",
                    path,
                    request_id,
                )
            }
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        },
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"status": "rejected"}),
        request_id,
    )
}

async fn handle_approve_proposal(
    routes: &NativeRoutes,
    proposal_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
        return Some(v4_forbidden(
            method,
            "admin scope required",
            path,
            request_id,
        ));
    }
    if !optimizer_read_in_scope(routes, principal, owner_id) {
        return Some(v4_forbidden(
            method,
            "Optimizer proposals belong to a different storage scope",
            path,
            request_id,
        ));
    }
    if !optimizer_enabled(routes) {
        return Some(v4_forbidden(
            method,
            "Daily Optimizer is disabled. Enable it in Settings → 功能模块 → 每日优化器.",
            path,
            request_id,
        ));
    }
    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    get_payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    let prop = match routes
        .query("optimizer.proposal.get", get_payload.clone())
        .await
    {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => return Some(v4_not_found(method, "Proposal not found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    if prop.get("status").and_then(Value::as_str) == Some("applied") {
        let receipt = match routes
            .query("optimizer.action.for_proposal", get_payload)
            .await
        {
            Ok(receipt) => receipt,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        if receipt["user_id"].as_i64() != Some(owner_id)
            || receipt["proposal_id"].as_str() != Some(proposal_id)
            || receipt["reverted_at"].as_str() != Some("")
            || ["id", "applied_at"].into_iter().any(|field| {
                receipt[field]
                    .as_str()
                    .is_none_or(|value| value.trim().is_empty())
            })
        {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "optimizer_action_unconfirmed",
                "The applied proposal has no matching saved application receipt.",
                path,
                request_id,
            ));
        }
        if receipt["id"]
            .as_str()
            .is_some_and(|id| id.starts_with(quality::ID_PREFIX))
        {
            return Some(
                transition_fetch_quality(
                    routes,
                    method,
                    path,
                    request_id,
                    owner_id,
                    proposal_id,
                    quality::APPLY,
                )
                .await,
            );
        }
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"status": "applied", "detail": "already applied"}),
            request_id,
        ));
    }
    if prop.get("status").and_then(Value::as_str) != Some("pending_review") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "optimizer_review_closed",
            "Only a proposal awaiting review can be approved.",
            path,
            request_id,
        ));
    }
    let action_type = prop
        .get("action_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if action_type == quality::ACTION_TYPE {
        return Some(
            transition_fetch_quality(
                routes,
                method,
                path,
                request_id,
                owner_id,
                proposal_id,
                quality::APPLY,
            )
            .await,
        );
    }
    // Permit explicit manual administrator approval for all 10 bounded action
    // types proposed by Daily Optimizer (previously 9/10 were unconditionally
    // force-rejected with HTTP 400).
    let bounded_manual_actions = [
        "suggest_model_fallback",
        "extend_cache_ttl",
        "disable_failing_scheduled_task",
        "relax_proactive_poll_schedule",
        "tighten_compaction_threshold",
        "promote_memory_note",
        "raise_rate_limit_cooldown",
        "flag_expensive_model_pair",
        "other",
    ];
    if bounded_manual_actions.contains(&action_type) {
        let mut update_payload = Map::new();
        update_payload.insert("user_id".to_owned(), Value::from(owner_id));
        update_payload.insert(
            "proposal_id".to_owned(),
            Value::String(proposal_id.to_owned()),
        );
        update_payload.insert("status".to_owned(), Value::String("applied".to_owned()));
        update_payload.insert("expected_status".to_owned(), json!("pending_review"));
        update_payload.insert(
            "reason".to_owned(),
            Value::String(format!(
                "manually approved by administrator ({action_type})"
            )),
        );
        let cmd_id = random_hex(12)
            .ok()
            .map(|s| format!("optimizer.proposal.approve:{s}"));
        if let Err(err) = routes
            .command("optimizer.proposal.update", update_payload, cmd_id)
            .await
        {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "status": "applied",
                "proposal_id": proposal_id,
                "action_type": action_type,
                "detail": "approved by administrator",
            }),
            request_id,
        ));
    }
    let mut update_payload = Map::new();
    update_payload.insert("user_id".to_owned(), Value::from(owner_id));
    update_payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    update_payload.insert("status".to_owned(), Value::String("rejected".to_owned()));
    update_payload.insert("expected_status".to_owned(), json!("pending_review"));
    update_payload.insert(
        "reason".to_owned(),
        Value::String("manual approve blocked: action_type not in auto-apply whitelist".to_owned()),
    );
    let cmd_id = random_hex(12)
        .ok()
        .map(|s| format!("optimizer.proposal.update:{s}"));
    if let Err(err) = routes
        .command("optimizer.proposal.update", update_payload, cmd_id)
        .await
    {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    Some(v4_bad_request(
        method,
        &format!("action_type {action_type} is not in the auto-apply whitelist"),
        path,
        request_id,
    ))
}

async fn handle_revert_proposal(
    routes: &NativeRoutes,
    proposal_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
        return Some(v4_forbidden(
            method,
            "admin scope required",
            path,
            request_id,
        ));
    }
    if !optimizer_read_in_scope(routes, principal, owner_id) {
        return Some(v4_forbidden(
            method,
            "Optimizer proposals belong to a different storage scope",
            path,
            request_id,
        ));
    }
    if !optimizer_enabled(routes) {
        return Some(v4_forbidden(
            method,
            "Daily Optimizer is disabled. Enable it in Settings → 功能模块 → 每日优化器.",
            path,
            request_id,
        ));
    }
    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    get_payload.insert(
        "proposal_id".to_owned(),
        Value::String(proposal_id.to_owned()),
    );
    let prop = match routes.query("optimizer.proposal.get", get_payload).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => return Some(v4_not_found(method, "Proposal not found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let status = prop.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "applied" | "reverted") {
        return Some(v4_bad_request(
            method,
            &format!("can only revert applied proposals (current status={status})"),
            path,
            request_id,
        ));
    }
    let action_type = prop
        .get("action_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if action_type == quality::ACTION_TYPE {
        return Some(
            transition_fetch_quality(
                routes,
                method,
                path,
                request_id,
                owner_id,
                proposal_id,
                quality::REVERT,
            )
            .await,
        );
    }
    Some(v4_bad_request(
        method,
        &format!("no revert handler for {action_type}"),
        path,
        request_id,
    ))
}

async fn transition_fetch_quality(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    proposal_id: &str,
    operation: &'static str,
) -> Response<BoxBody> {
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("proposal_id".into(), json!(proposal_id)),
        (quality::FLAG.into(), json!(true)),
    ]);
    let result = match routes.command(operation, payload, None).await {
        Ok(result) => result,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let (status, code, detail) = match result["status"].as_str() {
        Some("applied") if operation == quality::APPLY => {
            return v4_json_response(method, StatusCode::OK, &result, request_id);
        }
        Some("reverted") if operation == quality::REVERT => {
            return v4_json_response(method, StatusCode::OK, &result, request_id);
        }
        Some("missing") => return v4_not_found(method, "Proposal not found", path, request_id),
        Some("invalid") => (
            StatusCode::BAD_REQUEST,
            "optimizer_fetch_quality_invalid",
            "The proposal must contain a host and a valid fetch-quality rule lifetime.",
        ),
        Some("closed") => (
            StatusCode::CONFLICT,
            "optimizer_review_closed",
            "The proposal or its fetch-quality rule has expired or reached a terminal state.",
        ),
        Some("unconfirmed") => (
            StatusCode::CONFLICT,
            "optimizer_action_unconfirmed",
            "Revoking a fetch-quality rule requires its native ownership receipt.",
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "optimizer_action_unconfirmed",
            "The storage authority returned an invalid fetch-quality receipt.",
        ),
    };
    v4_problem_with_code(method, status, code, detail, path, request_id)
}
