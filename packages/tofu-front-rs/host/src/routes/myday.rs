//! Native Rust handlers for API v4 My Day goals CRUD and linkable requests routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-business-domains/src/myday/{goals,evidence}.py`):
//! - `GET` / `HEAD` `/api/v4/myday/goals`
//! - `POST` `/api/v4/myday/goals`
//! - `PATCH` `/api/v4/myday/goals/{goal_id}`
//! - `POST` `/api/v4/myday/goals/{goal_id}/items`
//! - `PATCH` `/api/v4/myday/goals/{goal_id}/items/{item_id}`
//! - `DELETE` `/api/v4/myday/goals/{goal_id}/items/{item_id}`
//! - `POST` `/api/v4/myday/goals/{goal_id}/suggestions`
//! - `POST` / `DELETE` `/api/v4/myday/goals/{goal_id}/link`
//! - `GET` / `HEAD` `/api/v4/myday/requests`
//!
//! - `POST /api/v4/myday/goals/{id}/decompose`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sha256_hex, v4_bad_request, v4_conditional_read_response, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError, RouteStore,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use tofu_contracts::project_dispatch::HISTORY_PAGE_ROWS;

pub(super) mod decomposition;
mod evidence;

const MYDAY_NAMESPACE: &str = "myday.goal.v1";
const COORDINATION_NAMESPACE: &str = "project.coordination.binding.v1";
const DISPATCH_LEGACY_NAMESPACE: &str = "project.dispatch.v1";
const DISPATCH_STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
const DISPATCH_CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
const CAS_ATTEMPTS: usize = 8;
const MAX_ITEMS: usize = 128;
const LIST_PAGE: usize = 1000;
const REQUEST_TITLE_CHARS: usize = 200;

enum MyDayRoute {
    GoalsListOrCreate,
    GoalUpdate(String),
    ItemAdd(String),
    ItemUpdateOrDelete(String, String),
    SuggestionsDecide(String),
    Decompose(String),
    Unlink(String),
    RequestsList,
}

fn match_route(path: &str) -> Option<MyDayRoute> {
    if path == "/api/v4/myday/goals" {
        return Some(MyDayRoute::GoalsListOrCreate);
    }
    if path == "/api/v4/myday/requests" {
        return Some(MyDayRoute::RequestsList);
    }
    let rest = path.strip_prefix("/api/v4/myday/goals/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [raw_goal_id] => Some(MyDayRoute::GoalUpdate(percent_decode_segment(raw_goal_id)?)),
        [raw_goal_id, "items"] => Some(MyDayRoute::ItemAdd(percent_decode_segment(raw_goal_id)?)),
        [raw_goal_id, "items", raw_item_id] => Some(MyDayRoute::ItemUpdateOrDelete(
            percent_decode_segment(raw_goal_id)?,
            percent_decode_segment(raw_item_id)?,
        )),
        [raw_goal_id, "suggestions"] => Some(MyDayRoute::SuggestionsDecide(
            percent_decode_segment(raw_goal_id)?,
        )),
        [raw_goal_id, "decompose"] => {
            Some(MyDayRoute::Decompose(percent_decode_segment(raw_goal_id)?))
        }
        [raw_goal_id, "link"] => Some(MyDayRoute::Unlink(percent_decode_segment(raw_goal_id)?)),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(MyDayRoute::GoalsListOrCreate) => method == Method::POST,
        Some(MyDayRoute::GoalUpdate(_)) => method == Method::PATCH,
        Some(
            MyDayRoute::ItemAdd(_) | MyDayRoute::SuggestionsDecide(_) | MyDayRoute::Decompose(_),
        ) => method == Method::POST,
        Some(MyDayRoute::ItemUpdateOrDelete(_, _)) => {
            matches!(method, &Method::PATCH | &Method::DELETE)
        }
        Some(MyDayRoute::Unlink(_)) => matches!(method, &Method::DELETE | &Method::POST),
        Some(MyDayRoute::RequestsList) | None => false,
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        MyDayRoute::GoalsListOrCreate => match *method {
            Method::GET | Method::HEAD => {
                handle_list_goals(routes, method, path, headers, principal, request_id).await
            }
            Method::POST => Some(
                handle_create_goal(routes, method, path, headers, body, principal, request_id)
                    .await,
            ),
            _ => None,
        },
        MyDayRoute::GoalUpdate(goal_id) => {
            if method != Method::PATCH {
                return None;
            }
            handle_update_goal(
                routes, &goal_id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        MyDayRoute::ItemAdd(goal_id) => {
            if method != Method::POST {
                return None;
            }
            handle_add_item(
                routes, &goal_id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        MyDayRoute::ItemUpdateOrDelete(goal_id, item_id) => match *method {
            Method::PATCH => {
                handle_update_item(
                    routes, &goal_id, &item_id, method, path, headers, body, principal, request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_remove_item(
                    routes, &goal_id, &item_id, method, path, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        MyDayRoute::SuggestionsDecide(goal_id) => {
            if method != Method::POST {
                return None;
            }
            handle_decide_suggestions(
                routes, &goal_id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        MyDayRoute::Decompose(goal_id) => {
            if method != Method::POST {
                return None;
            }
            Some(decomposition::handle(routes, goal_id, method, path, principal, request_id).await)
        }
        MyDayRoute::Unlink(goal_id) => match *method {
            Method::DELETE => {
                Some(handle_unlink(routes, &goal_id, method, path, principal, request_id).await)
            }
            Method::POST => {
                handle_link(
                    routes, &goal_id, method, path, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        MyDayRoute::RequestsList => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_linkable_requests(routes, method, path, headers, principal, request_id)
                    .await,
            )
        }
    }
}

// ── Validators & projections ──────────────────────────────────────────

fn is_lower_hex_16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_goal_id(id: &str) -> bool {
    id.strip_prefix("g-").is_some_and(is_lower_hex_16)
}

fn is_valid_item_id(id: &str) -> bool {
    id.strip_prefix("i-")
        .or_else(|| id.strip_prefix("a-"))
        .or_else(|| id.strip_prefix("w-"))
        .is_some_and(is_lower_hex_16)
}

fn normalize_item_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn new_owner_item(item_id: String, text: String, now: i64) -> Map<String, Value> {
    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(item_id));
    item.insert("text".to_owned(), Value::String(text));
    item.insert("origin".to_owned(), Value::String("owner".to_owned()));
    item.insert("status".to_owned(), Value::String("pending".to_owned()));
    item.insert("manual".to_owned(), Value::Bool(false));
    item.insert("createdAt".to_owned(), Value::from(now));
    item.insert("statusChangedAt".to_owned(), Value::from(now));
    item.insert("startedAt".to_owned(), Value::Null);
    item.insert("completedAt".to_owned(), Value::Null);
    item
}

fn goal_is_linked(goal: &Map<String, Value>) -> bool {
    goal.get("link").is_some_and(|v| !v.is_null())
}

fn project_unlinked_goal_view(goal: &Map<String, Value>) -> Value {
    let raw_items = goal
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut items_out: Vec<Value> = Vec::with_capacity(raw_items.len());
    let mut counted_total = 0usize;
    let mut completed_count = 0usize;
    let mut in_progress_count = 0usize;
    let mut pending_count = 0usize;
    let mut suggested_count = 0usize;

    for raw in raw_items {
        let Some(item) = raw.as_object() else {
            continue;
        };
        let origin = item.get("origin").and_then(Value::as_str).unwrap_or("");
        let proposal = item.get("proposal").and_then(Value::as_str);
        if origin == "evidence" || (origin == "agent" && proposal == Some("dismissed")) {
            continue;
        }
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        let counted = if origin == "agent" && proposal != Some("accepted") {
            false
        } else {
            status != "cancelled"
        };
        if counted {
            counted_total += 1;
            match status {
                "completed" => completed_count += 1,
                "in_progress" => in_progress_count += 1,
                "pending" => pending_count += 1,
                _ => {}
            }
        }
        if origin == "agent" && proposal == Some("pending") {
            suggested_count += 1;
        }
        let mut view = Map::new();
        for key in [
            "id",
            "text",
            "origin",
            "status",
            "manual",
            "createdAt",
            "statusChangedAt",
            "startedAt",
            "completedAt",
        ] {
            view.insert(
                key.to_owned(),
                item.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        if origin == "agent" {
            view.insert(
                "proposal".to_owned(),
                item.get("proposal").cloned().unwrap_or(Value::Null),
            );
        }
        view.insert("counted".to_owned(), Value::Bool(counted));
        items_out.push(Value::Object(view));
    }

    let percent = (completed_count * 100)
        .checked_div(counted_total)
        .map(Value::from)
        .unwrap_or(Value::Null);

    json!({
        "id": goal.get("id").cloned().unwrap_or(Value::Null),
        "text": goal.get("text").cloned().unwrap_or(Value::Null),
        "origin": goal.get("origin").cloned().unwrap_or_else(|| Value::String("owner".to_owned())),
        "state": goal.get("state").cloned().unwrap_or_else(|| Value::String("active".to_owned())),
        "createdAt": goal.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": goal.get("updatedAt").cloned().unwrap_or(Value::Null),
        "archivedAt": goal.get("archivedAt").cloned().unwrap_or(Value::Null),
        "decomposedAt": goal.get("decomposedAt").cloned().unwrap_or(Value::Null),
        "decomposing": false,
        "items": items_out,
        "progress": {
            "counted": counted_total,
            "completed": completed_count,
            "inProgress": in_progress_count,
            "pending": pending_count,
            "suggested": suggested_count,
            "percent": percent,
        },
        "link": Value::Null,
        "request": Value::Null,
    })
}

async fn project_ordinary_goal_edit(
    routes: &NativeRoutes,
    owner: i64,
    principal: Option<&AuthContext>,
    goal: &Map<String, Value>,
) -> Value {
    if !goal_is_linked(goal) {
        return project_unlinked_goal_view(goal);
    }
    let active = routes
        .myday_decompositions
        .active_goals(owner, &crate::routes::tenant_id_str(principal));
    let decomposing = goal
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| active.contains(id));
    let store = routes.route_store();
    let running = evidence::busy(store, owner).await.ok();
    evidence::project_goal(store, owner, goal, running.as_deref(), decomposing).await
}

#[derive(Clone)]
enum GoalError {
    NotFound,
    LinkChanged,
    BadRequest(String),
    Storage(RouteStorageError),
    Fallthrough,
}

impl GoalError {
    fn into_opt_response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Option<Response<BoxBody>> {
        match self {
            Self::Fallthrough => Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "goal_linked",
                "Unlink the goal before editing it",
                path,
                request_id,
            )),
            Self::LinkChanged => Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "goal_link_changed",
                "The goal link changed. Refresh the goal and try again.",
                path,
                request_id,
            )),
            Self::NotFound => Some(v4_not_found(method, "Unknown goal", path, request_id)),
            Self::BadRequest(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
            Self::Storage(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
}

async fn get_goal_row(
    store: &RouteStore,
    owner_id: i64,
    goal_id: &str,
) -> Result<(Map<String, Value>, i64), GoalError> {
    if !is_valid_goal_id(goal_id) {
        return Err(GoalError::NotFound);
    }
    let key = format!("{owner_id}:{goal_id}");
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(MYDAY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = store
        .query("record.get", payload)
        .await
        .map_err(GoalError::Storage)?;
    if row.is_null() {
        return Err(GoalError::NotFound);
    }
    let Some(row_obj) = row.as_object() else {
        return Err(GoalError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid My Day goal record",
            false,
            None,
            None,
        )));
    };
    let Some(version) = row_obj
        .get("version")
        .and_then(is_strict_int)
        .filter(|v| *v >= 1)
    else {
        return Err(GoalError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid My Day goal record",
            false,
            None,
            None,
        )));
    };
    let Some(val) = row_obj.get("value").and_then(Value::as_object) else {
        return Err(GoalError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid My Day goal record",
            false,
            None,
            None,
        )));
    };
    if val.get("owner").and_then(is_strict_int) != Some(owner_id)
        || val.get("id").and_then(Value::as_str) != Some(goal_id)
    {
        return Err(GoalError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid My Day goal record",
            false,
            None,
            None,
        )));
    }
    Ok((val.clone(), version))
}

async fn put_goal_row(
    store: &RouteStore,
    owner_id: i64,
    goal_id: &str,
    goal: Map<String, Value>,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(MYDAY_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{owner_id}:{goal_id}")),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("value".to_owned(), Value::Object(goal));
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    store
        .command(
            "record.put",
            payload,
            Some(format!("myday-goal:{owner_id}:{goal_id}:{suffix}")),
        )
        .await?;
    Ok(())
}

async fn cas_update_goal<F>(
    store: &RouteStore,
    owner_id: i64,
    goal_id: &str,
    allow_linked: bool,
    mut mutator: F,
) -> Result<Map<String, Value>, GoalError>
where
    F: FnMut(&mut Map<String, Value>) -> Result<bool, GoalError>,
{
    for _ in 0..CAS_ATTEMPTS {
        let (mut goal, version) = get_goal_row(store, owner_id, goal_id).await?;
        if !allow_linked && goal_is_linked(&goal) {
            return Err(GoalError::Fallthrough);
        }
        let changed = mutator(&mut goal)?;
        if !changed {
            return Ok(goal);
        }
        let prev_updated = goal.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        goal.insert(
            "updatedAt".to_owned(),
            Value::from(now_millis().max(prev_updated)),
        );
        match put_goal_row(store, owner_id, goal_id, goal.clone(), version).await {
            Ok(()) => return Ok(goal),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Err(GoalError::Storage(err)),
        }
    }
    Err(GoalError::Storage(RouteStorageError::new(
        "database_conflict",
        "Goal changed concurrently; retry",
        true,
        None,
        None,
    )))
}

// ── Route handlers ────────────────────────────────────────────────────

async fn handle_list_goals(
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
    let prefix = format!("{owner_id}:");
    let mut after_key = String::new();
    let mut goals: Vec<Map<String, Value>> = Vec::new();
    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(MYDAY_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        payload.insert("limit".to_owned(), Value::from(LIST_PAGE as i64));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        let rows = match routes.query("record.list", payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let count = rows.len();
        let mut last_key = String::new();
        for row in &rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                continue;
            };
            if !key.starts_with(&prefix) {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Goal record escaped its owner",
                    false,
                    None,
                    None,
                );
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            last_key = key.to_owned();
            let Some(val) = obj.get("value").and_then(Value::as_object) else {
                continue;
            };
            if val.get("owner").and_then(is_strict_int) != Some(owner_id) {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Goal record escaped its owner",
                    false,
                    None,
                    None,
                );
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            goals.push(val.clone());
        }
        if count < LIST_PAGE || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }

    goals.sort_by(|a, b| {
        let ca = a.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        (ca, ia).cmp(&(cb, ib))
    });
    let active = routes
        .myday_decompositions
        .active_goals(owner_id, &crate::routes::tenant_id_str(principal));
    let busy = if goals.iter().any(goal_is_linked) {
        evidence::busy(routes.route_store(), owner_id).await.ok()
    } else {
        None
    };
    let mut views = Vec::with_capacity(goals.len());
    for goal in &goals {
        let decomposing = goal["id"].as_str().is_some_and(|id| active.contains(id));
        views.push(
            evidence::project_goal(
                routes.route_store(),
                owner_id,
                goal,
                busy.as_deref(),
                decomposing,
            )
            .await,
        );
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"goals": views}),
        request_id,
    ))
}

async fn handle_create_goal(
    routes: &NativeRoutes,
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
    let parsed = match parse_json_body(body, headers, false, true, Some(&["text"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(raw_text) = parsed.get("text").and_then(Value::as_str) else {
        return v4_bad_request(
            method,
            "Invalid My Day goalCreateRequest (text): 'text' is required",
            path,
            request_id,
        );
    };
    let text = raw_text.trim();
    if text.is_empty() || raw_text.chars().count() > 1000 {
        return v4_bad_request(
            method,
            "Invalid My Day goalCreateRequest (text): text must be 1..=1000 non-blank characters",
            path,
            request_id,
        );
    }
    let suffix = match random_hex(8) {
        Ok(h) => h,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let goal_id = format!("g-{suffix}");
    let now = now_millis();
    let mut goal = Map::new();
    goal.insert("version".to_owned(), Value::from(1));
    goal.insert("owner".to_owned(), Value::from(owner_id));
    goal.insert("id".to_owned(), Value::String(goal_id.clone()));
    goal.insert("text".to_owned(), Value::String(text.to_owned()));
    goal.insert("origin".to_owned(), Value::String("owner".to_owned()));
    goal.insert("state".to_owned(), Value::String("active".to_owned()));
    goal.insert("createdAt".to_owned(), Value::from(now));
    goal.insert("updatedAt".to_owned(), Value::from(now));
    goal.insert("archivedAt".to_owned(), Value::Null);
    goal.insert("decomposedAt".to_owned(), Value::Null);
    goal.insert("items".to_owned(), Value::Array(Vec::new()));
    goal.insert("link".to_owned(), Value::Null);

    if let Err(err) = put_goal_row(routes.route_store(), owner_id, &goal_id, goal.clone(), 0).await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let view = project_unlinked_goal_view(&goal);
    v4_json_response(method, StatusCode::OK, &json!({"goal": view}), request_id)
}

async fn handle_update_goal(
    routes: &NativeRoutes,
    goal_id: &str,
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
    let parsed = match parse_json_body(body, headers, false, true, Some(&["text", "state"])) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if parsed.is_empty() {
        return Some(v4_bad_request(
            method,
            "Nothing to change",
            path,
            request_id,
        ));
    }
    let text_opt = match parsed.get("text") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 1000 => {
            Some(s.trim().to_owned())
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid My Day goalUpdateRequest (text): invalid text",
                path,
                request_id,
            ));
        }
    };
    let state_opt = match parsed.get("state") {
        None => None,
        Some(Value::String(s)) if matches!(s.as_str(), "active" | "archived") => Some(s.clone()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid My Day goalUpdateRequest (state): state must be active or archived",
                path,
                request_id,
            ));
        }
    };

    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let mut changed = false;
        if let Some(ref new_text) = text_opt {
            if goal.get("text").and_then(Value::as_str) != Some(new_text.as_str()) {
                goal.insert("text".to_owned(), Value::String(new_text.clone()));
                changed = true;
            }
        }
        if let Some(ref new_state) = state_opt {
            if goal.get("state").and_then(Value::as_str) != Some(new_state.as_str()) {
                goal.insert("state".to_owned(), Value::String(new_state.clone()));
                goal.insert(
                    "archivedAt".to_owned(),
                    if new_state == "archived" {
                        Value::from(now_millis())
                    } else {
                        Value::Null
                    },
                );
                changed = true;
            }
        }
        Ok(changed)
    })
    .await
    {
        Ok(g) => g,
        Err(err) => return err.into_opt_response(method, path, request_id),
    };
    let view = project_ordinary_goal_edit(routes, owner_id, principal, &updated).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

async fn handle_add_item(
    routes: &NativeRoutes,
    goal_id: &str,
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
    let parsed = match parse_json_body(body, headers, false, true, Some(&["text"])) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(raw_text) = parsed.get("text").and_then(Value::as_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid My Day itemCreateRequest (text): 'text' is required",
            path,
            request_id,
        ));
    };
    let norm_text = normalize_item_text(raw_text);
    if norm_text.is_empty() || raw_text.chars().count() > 200 {
        return Some(v4_bad_request(
            method,
            "Invalid My Day itemCreateRequest (text): text must be 1..=200 non-blank characters",
            path,
            request_id,
        ));
    }
    let suffix = match random_hex(8) {
        Ok(h) => h,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    let item_id = format!("i-{suffix}");

    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let items = goal
            .entry("items".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| GoalError::BadRequest("Invalid goal items".to_owned()))?;
        if items.len() + 1 > MAX_ITEMS {
            return Err(GoalError::BadRequest(format!(
                "A goal holds at most {MAX_ITEMS} items; archive it or remove items first"
            )));
        }
        let item = new_owner_item(item_id.clone(), norm_text.clone(), now_millis());
        items.push(Value::Object(item));
        Ok(true)
    })
    .await
    {
        Ok(g) => g,
        Err(err) => return err.into_opt_response(method, path, request_id),
    };
    let view = project_ordinary_goal_edit(routes, owner_id, principal, &updated).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

async fn handle_update_item(
    routes: &NativeRoutes,
    goal_id: &str,
    item_id: &str,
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["status", "text", "proposal", "followEvidence"]),
    ) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let status_opt = match parsed.get("status") {
        None => None,
        Some(Value::String(s)) if matches!(s.as_str(), "pending" | "in_progress" | "completed") => {
            Some(s.clone())
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "status must be pending, in_progress or completed",
                path,
                request_id,
            ));
        }
    };
    let text_opt = match parsed.get("text") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 200 => {
            Some(normalize_item_text(s))
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid My Day itemUpdateRequest (text): invalid text",
                path,
                request_id,
            ));
        }
    };
    let proposal_opt = match parsed.get("proposal") {
        None => None,
        Some(Value::String(s)) if s == "accepted" => Some(s.clone()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "proposal can only be accepted; remove the item to dismiss it",
                path,
                request_id,
            ));
        }
    };
    let follow_evidence = match parsed.get("followEvidence") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid My Day itemUpdateRequest (followEvidence): must be a boolean",
                path,
                request_id,
            ));
        }
    };
    if status_opt.is_none() && text_opt.is_none() && proposal_opt.is_none() && !follow_evidence {
        return Some(v4_bad_request(
            method,
            "Nothing to change",
            path,
            request_id,
        ));
    }
    if !is_valid_item_id(item_id) {
        return Some(v4_bad_request(method, "Unknown item", path, request_id));
    }

    if item_id.starts_with("w-") {
        if text_opt.is_some()
            || proposal_opt.is_some()
            || (parsed.contains_key("followEvidence") && (!follow_evidence || parsed.len() != 1))
        {
            return Some(v4_bad_request(
                method,
                "Set a Worker status or follow its evidence",
                path,
                request_id,
            ));
        }
        let store = routes.route_store();
        let updated = match update_worker_status(
            store,
            owner_id,
            goal_id,
            item_id,
            status_opt.as_deref(),
            follow_evidence,
        )
        .await
        {
            Ok(goal) => goal,
            Err(error) => return error.into_opt_response(method, path, request_id),
        };
        let busy = evidence::busy(store, owner_id).await.ok();
        let active = routes
            .myday_decompositions
            .active_goals(owner_id, &crate::routes::tenant_id_str(principal));
        let view = evidence::project_goal(
            store,
            owner_id,
            &updated,
            busy.as_deref(),
            active.contains(goal_id),
        )
        .await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"goal":view}),
            request_id,
        ));
    }

    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let items = goal
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| GoalError::BadRequest("Unknown item".to_owned()))?;
        let Some(pos) = items
            .iter()
            .position(|it| it.get("id").and_then(Value::as_str) == Some(item_id))
        else {
            return Err(GoalError::BadRequest("Unknown item".to_owned()));
        };
        let before = items[pos].clone();
        let item = items[pos]
            .as_object_mut()
            .ok_or_else(|| GoalError::BadRequest("Unknown item".to_owned()))?;
        let origin = item
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if follow_evidence {
            if origin != "evidence" {
                return Err(GoalError::BadRequest(
                    "Only a linked Worker item follows evidence".to_owned(),
                ));
            }
            items.remove(pos);
            return Ok(true);
        }
        if origin == "agent" && item.get("proposal").and_then(Value::as_str) == Some("dismissed") {
            return Err(GoalError::BadRequest(
                "This suggestion was dismissed".to_owned(),
            ));
        }
        let adopt = |obj: &mut Map<String, Value>| {
            if obj.get("origin").and_then(Value::as_str) == Some("agent")
                && obj.get("proposal").and_then(Value::as_str) == Some("pending")
            {
                obj.insert("proposal".to_owned(), Value::String("accepted".to_owned()));
            }
        };
        if let Some(ref new_text) = text_opt {
            if origin == "evidence" {
                return Err(GoalError::BadRequest(
                    "A linked Worker item keeps its Worker title".to_owned(),
                ));
            }
            item.insert("text".to_owned(), Value::String(new_text.clone()));
            adopt(item);
        }
        if proposal_opt.as_deref() == Some("accepted") {
            if origin != "agent" {
                return Err(GoalError::BadRequest(
                    "Only a suggestion can be accepted".to_owned(),
                ));
            }
            adopt(item);
        }
        if let Some(ref new_status) = status_opt {
            let now = now_millis();
            let cur_status = item.get("status").and_then(Value::as_str).unwrap_or("");
            let cur_manual = item.get("manual").and_then(Value::as_bool).unwrap_or(false);
            if cur_status != new_status || !cur_manual {
                if cur_status != new_status {
                    item.insert("statusChangedAt".to_owned(), Value::from(now));
                    if new_status == "in_progress"
                        && item.get("startedAt").is_none_or(Value::is_null)
                    {
                        item.insert("startedAt".to_owned(), Value::from(now));
                    }
                    item.insert(
                        "completedAt".to_owned(),
                        if new_status == "completed" {
                            Value::from(now)
                        } else {
                            Value::Null
                        },
                    );
                    item.insert("status".to_owned(), Value::String(new_status.clone()));
                }
                item.insert("manual".to_owned(), Value::Bool(true));
            }
            adopt(item);
        }
        Ok(items[pos] != before)
    })
    .await
    {
        Ok(g) => g,
        Err(err) => return err.into_opt_response(method, path, request_id),
    };
    let view = project_ordinary_goal_edit(routes, owner_id, principal, &updated).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

async fn update_worker_status(
    store: &RouteStore,
    owner: i64,
    goal_id: &str,
    item_id: &str,
    status: Option<&str>,
    follow_evidence: bool,
) -> Result<Map<String, Value>, GoalError> {
    use tofu_business_domains::myday::{dispatch, evidence_item_id, MyDayState};

    let unknown = || GoalError::BadRequest("Unknown Worker item".to_owned());
    let (goal, _) = get_goal_row(store, owner, goal_id).await?;
    let link = goal
        .get("link")
        .filter(|link| !link.is_null())
        .ok_or_else(unknown)?;
    let (workers, _) = evidence::linked_workers(store, owner, link, &[])
        .await
        .map_err(GoalError::Storage)?;
    let worker = workers
        .iter()
        .find(|worker| {
            worker["assignmentId"]
                .as_str()
                .is_some_and(|id| evidence_item_id(id) == item_id)
        })
        .ok_or_else(unknown)?;
    cas_update_goal(store, owner, goal_id, true, |current| {
        if current.get("link") != Some(link) {
            return Err(GoalError::LinkChanged);
        }
        if let Some(item) = current
            .get("items")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["id"].as_str() == Some(item_id))
            })
        {
            if item["origin"] != "evidence" || item["assignmentId"] != worker["assignmentId"] {
                return Err(unknown());
            }
        }
        let mutation = dispatch(
            &mut MyDayState,
            "myday_goal_mutate_update_item",
            &json!({
                "goal":current, "item_id":item_id, "evidence":worker, "status":status,
                "follow_evidence":follow_evidence, "now_ms":now_millis(),
            }),
        )
        .map_err(|error| GoalError::BadRequest(error.message))?;
        if let Value::Object(next) = mutation {
            *current = next;
            return Ok(true);
        }
        Ok(false)
    })
    .await
}

async fn handle_remove_item(
    routes: &NativeRoutes,
    goal_id: &str,
    item_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let items = goal
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| GoalError::BadRequest("Unknown item".to_owned()))?;
        let Some(pos) = items
            .iter()
            .position(|it| it.get("id").and_then(Value::as_str) == Some(item_id))
        else {
            return Err(GoalError::BadRequest("Unknown item".to_owned()));
        };
        let origin = items[pos]
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if origin == "evidence" {
            return Err(GoalError::BadRequest(
                "A linked Worker cannot be removed; unlink the request instead".to_owned(),
            ));
        }
        if origin == "agent" {
            let obj = items[pos]
                .as_object_mut()
                .ok_or_else(|| GoalError::BadRequest("Unknown item".to_owned()))?;
            if obj.get("proposal").and_then(Value::as_str) == Some("dismissed") {
                return Ok(false);
            }
            obj.insert("proposal".to_owned(), Value::String("dismissed".to_owned()));
            return Ok(true);
        }
        items.remove(pos);
        Ok(true)
    })
    .await
    {
        Ok(g) => g,
        Err(err) => return err.into_opt_response(method, path, request_id),
    };
    let view = project_ordinary_goal_edit(routes, owner_id, principal, &updated).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

async fn handle_decide_suggestions(
    routes: &NativeRoutes,
    goal_id: &str,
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
    let parsed = match parse_json_body(body, headers, false, true, Some(&["decision"])) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(decision) = parsed
        .get("decision")
        .and_then(Value::as_str)
        .filter(|d| matches!(*d, "accept" | "dismiss"))
    else {
        return Some(v4_bad_request(
            method,
            "decision must be accept or dismiss",
            path,
            request_id,
        ));
    };
    let target_proposal = if decision == "accept" {
        "accepted"
    } else {
        "dismissed"
    };

    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let Some(items) = goal.get_mut("items").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let mut changed = false;
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if obj.get("origin").and_then(Value::as_str) == Some("agent")
                && obj.get("proposal").and_then(Value::as_str) == Some("pending")
            {
                obj.insert(
                    "proposal".to_owned(),
                    Value::String(target_proposal.to_owned()),
                );
                changed = true;
            }
        }
        Ok(changed)
    })
    .await
    {
        Ok(g) => g,
        Err(err) => return err.into_opt_response(method, path, request_id),
    };
    let view = project_ordinary_goal_edit(routes, owner_id, principal, &updated).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

async fn handle_link(
    routes: &NativeRoutes,
    goal_id: &str,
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["projectPath", "sourceAttemptId"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(project_path) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "projectPath must be a non-empty string",
            path,
            request_id,
        ));
    };
    let Some(source_attempt_id) = parsed
        .get("sourceAttemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
    else {
        return Some(v4_bad_request(
            method,
            "sourceAttemptId must be a non-empty string",
            path,
            request_id,
        ));
    };

    use tofu_business_domains::myday::{dispatch, MyDayState};

    let cohort = match evidence::cohort(
        routes.route_store(),
        owner_id,
        project_path,
        source_attempt_id,
    )
    .await
    {
        Ok(cohort) => cohort,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let resolved = match dispatch(
        &mut MyDayState,
        "myday_evidence_resolve_request",
        &json!({
            "rows": cohort.rows, "project_path":project_path, "source_attempt_id":source_attempt_id,
        }),
    ) {
        Ok(value) => value,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "No Worker of this owner belongs to that request",
                path,
                request_id,
            ))
        }
    };
    let mut link = resolved["link"].clone();
    let coordinator = &link["coordinatorId"];
    if coordinator.as_str().is_none_or(str::is_empty)
        || cohort
            .rows
            .iter()
            .any(|row| &row["request"]["coordinatorId"] != coordinator)
    {
        return Some(v4_bad_request(
            method,
            "Request lacks one Coordinator",
            path,
            request_id,
        ));
    }
    if resolved["needs_request_text"] == true {
        let mut request = Map::new();
        request.insert("user_id".to_owned(), Value::from(owner_id));
        request.insert("conversation_id".to_owned(), coordinator.clone());
        request.insert("turn_id".to_owned(), link["requestTurnId"].clone());
        if let Ok(Value::Object(turn)) = routes.query("turn.get", request).await {
            let text = authored_text_from_turn(&turn);
            if !text.is_empty() {
                link["label"] = json!(request_title(&text));
            }
        }
    }
    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        let mutation = dispatch(
            &mut MyDayState,
            "myday_goal_mutate_link",
            &json!({
                "goal":goal, "link":link, "now_ms":now_millis(),
            }),
        )
        .map_err(|_| GoalError::BadRequest("Invalid Worker request link".to_owned()))?;
        if let Value::Object(next) = mutation {
            *goal = next;
            return Ok(true);
        }
        Ok(false)
    })
    .await
    {
        Ok(goal) => goal,
        Err(error) => return error.into_opt_response(method, path, request_id),
    };
    let busy = evidence::busy(routes.route_store(), owner_id).await.ok();
    let view = evidence::project_goal(
        routes.route_store(),
        owner_id,
        &updated,
        busy.as_deref(),
        false,
    )
    .await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal":view}),
        request_id,
    ))
}

async fn handle_unlink(
    routes: &NativeRoutes,
    goal_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let updated = match cas_update_goal(routes.route_store(), owner_id, goal_id, true, |goal| {
        if !goal_is_linked(goal) {
            return Ok(false);
        }
        goal.insert("link".to_owned(), Value::Null);
        if let Some(items) = goal.get_mut("items").and_then(Value::as_array_mut) {
            items.retain(|it| it.get("origin").and_then(Value::as_str) != Some("evidence"));
        }
        Ok(true)
    })
    .await
    {
        Ok(g) => g,
        Err(GoalError::NotFound) => return v4_not_found(method, "Unknown goal", path, request_id),
        Err(GoalError::BadRequest(msg)) => return v4_bad_request(method, &msg, path, request_id),
        Err(GoalError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(GoalError::Fallthrough | GoalError::LinkChanged) => {
            return crate::routes::v4_conflict(
                method,
                "Goal changed concurrently; retry unlink",
                path,
                request_id,
            );
        }
    };
    let view = project_unlinked_goal_view(&updated);
    v4_json_response(method, StatusCode::OK, &json!({"goal": view}), request_id)
}

// ── GET /api/v4/myday/requests ──────────────────────────────────────────

fn normalize_myday_project_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_trailing = crate::routes::normalize_project_path(trimmed);
    if without_trailing.is_empty() {
        "/".to_owned()
    } else {
        without_trailing
    }
}

fn router_home_and_watchdog_paths(routes: &NativeRoutes, owner: i64) -> (String, String) {
    (
        super::router::router_home_location(routes, owner),
        super::router::watchdog_home_location(routes, owner),
    )
}

fn request_title(text: &str) -> String {
    for line in text.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return collapsed.chars().take(REQUEST_TITLE_CHARS).collect();
        }
    }
    "Worker".to_owned()
}

fn authored_text_from_turn(turn: &Map<String, Value>) -> String {
    if let Some(text) = turn.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return text.to_owned();
        }
    }
    if let Some(content) = turn.get("content").and_then(Value::as_str) {
        if !content.trim().is_empty() {
            return content.to_owned();
        }
    }
    if let Some(parts) = turn.get("content").and_then(Value::as_array) {
        let mut out = Vec::new();
        for p in parts {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                out.push(t);
            }
        }
        if !out.is_empty() {
            return out.join("\n");
        }
    }
    String::new()
}

async fn load_newest_dispatch_rows(
    store: &RouteStore,
    owner: i64,
    project: &str,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let mut head_payload = Map::new();
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    head_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_payload.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_payload.insert("id".to_owned(), Value::String("root".to_owned()));

    let head_raw = store.query("project.dispatch.get", head_payload).await?;
    let head_ready = head_raw.as_object().and_then(|row| {
        let val = row.get("value")?.as_object()?;
        if val.get("format").and_then(Value::as_str) != Some(DISPATCH_STORAGE_FORMAT)
            || val.get("owner").and_then(Value::as_i64) != Some(owner)
            || val.get("projectPath").and_then(Value::as_str) != Some(project)
        {
            return None;
        }
        let state = val.get("state")?.as_object()?;
        if state.get("format").and_then(Value::as_str) != Some(DISPATCH_CUTOVER_FORMAT) {
            return None;
        }
        (state.get("phase").and_then(Value::as_str) == Some("ready")).then_some(())
    });

    if head_ready.is_some() {
        let mut list_payload = Map::new();
        list_payload.insert("user_id".to_owned(), Value::from(owner));
        list_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
        list_payload.insert("collection".to_owned(), Value::String("indexes".to_owned()));
        list_payload.insert(
            "prefix".to_owned(),
            Value::String("assignments:order:".to_owned()),
        );
        list_payload.insert("reverse".to_owned(), Value::Bool(true));
        list_payload.insert("after_key".to_owned(), Value::String(String::new()));
        list_payload.insert("limit".to_owned(), Value::from(HISTORY_PAGE_ROWS));
        let page_raw = store.query("project.dispatch.list", list_payload).await?;
        let entries = page_raw
            .as_array()
            .filter(|rows| rows.len() <= HISTORY_PAGE_ROWS)
            .ok_or_else(|| {
                RouteStorageError::new(
                    "database_integrity",
                    "Invalid newest dispatch page",
                    false,
                    None,
                    None,
                )
            })?;
        let payloads: Vec<Map<String, Value>> = entries
            .iter()
            .filter_map(|entry| {
                let aid = entry
                    .get("value")
                    .and_then(Value::as_object)
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_str)?;
                let mut get_payload = Map::new();
                get_payload.insert("user_id".to_owned(), Value::from(owner));
                get_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
                get_payload.insert(
                    "collection".to_owned(),
                    Value::String("assignments".to_owned()),
                );
                get_payload.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
                Some(get_payload)
            })
            .collect();
        let mut rows = if payloads.is_empty() {
            Vec::new()
        } else {
            store
                .query_many("project.dispatch.get", payloads)
                .await?
                .into_iter()
                .filter_map(|doc_raw| {
                    doc_raw
                        .as_object()
                        .and_then(|d| d.get("value"))
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("record"))
                        .and_then(Value::as_object)
                        .cloned()
                })
                .collect()
        };
        rows.reverse();
        return Ok(rows);
    }

    // Legacy `project.dispatch.v1` fallback.
    let key = format!("{owner}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_payload = Map::new();
    legacy_payload.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_payload.insert("key".to_owned(), Value::String(key));
    let raw = store.query("record.get", legacy_payload).await?;
    let Some(val) = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
    else {
        return Ok(Vec::new());
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("source").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(assignments) = doc
        .and_then(|d| d.get("assignments"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let skip = assignments.len().saturating_sub(HISTORY_PAGE_ROWS);
    Ok(assignments
        .iter()
        .skip(skip)
        .filter_map(Value::as_object)
        .cloned()
        .collect())
}

async fn handle_linkable_requests(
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
    let (home_norm, watchdog_norm) = router_home_and_watchdog_paths(routes, owner);
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut bound_projects: Vec<(String, String)> = Vec::new();

    loop {
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(COORDINATION_NAMESPACE.to_owned()),
        );
        list_payload.insert("user_id".to_owned(), Value::from(owner));
        list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        list_payload.insert("after_key".to_owned(), Value::String(after.clone()));
        list_payload.insert("limit".to_owned(), Value::from(LIST_PAGE as i64));

        let raw = match routes.query("record.list", list_payload).await {
            Ok(val) => val,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some(rows) = raw.as_array() else {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid coordination binding page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        };
        if rows.len() > LIST_PAGE {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid coordination binding page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let mut page_candidates: Vec<(String, String)> = Vec::new();
        for row in rows {
            let key = row.get("key").and_then(Value::as_str).unwrap_or_default();
            if !key.starts_with(&prefix)
                || (!after.is_empty() && key <= after.as_str())
                || row["value"]["user_id"].as_i64() != Some(owner)
            {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Coordination binding page escaped its owner",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            after = key.to_owned();
            let val = &row["value"];
            let Some(project) = val.get("projectPath").and_then(Value::as_str) else {
                continue;
            };
            let proj_norm = normalize_myday_project_path(project);
            if proj_norm == home_norm || proj_norm == watchdog_norm {
                continue;
            }
            let Some(conv_id) = val
                .get("conversationId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            page_candidates.push((project.to_owned(), conv_id.to_owned()));
        }
        if !page_candidates.is_empty() {
            let conv_payloads: Vec<Map<String, Value>> = page_candidates
                .iter()
                .map(|(_, conv_id)| {
                    let mut conv_payload = Map::new();
                    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
                    conv_payload.insert("user_id".to_owned(), Value::from(owner));
                    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
                    conv_payload
                })
                .collect();
            let conv_results = routes
                .query_many_results("conversation.get", conv_payloads)
                .await;
            for ((project, conv_id), res) in page_candidates.into_iter().zip(conv_results) {
                let conv = match res {
                    Ok(Value::Object(conv)) => conv,
                    Ok(Value::Null) => continue,
                    Err(error) if error.code == "database_not_found" => continue,
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                    Ok(_) => {
                        let error = RouteStorageError::new(
                            "database_integrity",
                            "Invalid Coordinator snapshot",
                            false,
                            None,
                            None,
                        );
                        return v4_storage_problem(method, &error, path, request_id, false);
                    }
                };
                let settings = conv.get("settings").and_then(Value::as_object).or_else(|| {
                    conv.get("metadata")
                        .and_then(Value::as_object)
                        .and_then(|m| m.get("settings"))
                        .and_then(Value::as_object)
                });
                let archived = settings
                    .and_then(|s| s.get("archived"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !archived {
                    bound_projects.push((project, conv_id));
                }
            }
        }
        if rows.len() < LIST_PAGE {
            break;
        }
    }

    struct ReqGroup {
        project_path: String,
        coordinator_id: String,
        source_attempt_id: String,
        request_turn_id: String,
        created_at: i64,
        workers: i64,
        brief: String,
        steered: bool,
    }

    let mut requests: Vec<Value> = Vec::new();
    for (project, coordinator_id) in bound_projects {
        let rows = match load_newest_dispatch_rows(routes.route_store(), owner, &project).await {
            Ok(rows) => rows,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let mut groups: HashMap<String, ReqGroup> = HashMap::new();
        for row in rows {
            let Some(req) = row.get("request").and_then(Value::as_object) else {
                continue;
            };
            let is_coordinator_mode = req
                .get("profile")
                .and_then(Value::as_object)
                .and_then(|p| p.get("mode"))
                .and_then(Value::as_str)
                == Some("coordinator");
            if is_coordinator_mode {
                continue;
            }
            if req.get("coordinatorId").and_then(Value::as_str) != Some(coordinator_id.as_str()) {
                continue;
            }
            let Some(source) = req
                .get("delegation")
                .and_then(Value::as_object)
                .and_then(|d| d.get("attemptId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(auth_source) = req.get("authorizationSource").and_then(Value::as_object)
            else {
                continue;
            };
            let Some(turn_id) = auth_source.get("turnId").and_then(Value::as_str) else {
                continue;
            };
            let created = row
                .get("grant")
                .and_then(Value::as_object)
                .and_then(|g| g.get("createdAt"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
                * 1000;
            let steered =
                auth_source.contains_key("steerId") || auth_source.contains_key("ownerDelegation");
            let entry = groups.entry(source.to_owned()).or_insert_with(|| ReqGroup {
                project_path: project.clone(),
                coordinator_id: coordinator_id.clone(),
                source_attempt_id: source.to_owned(),
                request_turn_id: turn_id.to_owned(),
                created_at: created,
                workers: 0,
                brief: req
                    .get("brief")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                steered,
            });
            entry.workers += 1;
            if created < entry.created_at {
                entry.created_at = created;
            }
        }
        let all_groups: Vec<ReqGroup> = groups.into_values().collect();
        let turn_indices: Vec<usize> = all_groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| (!g.steered).then_some(i))
            .collect();
        let mut fetched_turns: HashMap<usize, Map<String, Value>> =
            HashMap::with_capacity(turn_indices.len());
        if !turn_indices.is_empty() {
            let turn_payloads: Vec<Map<String, Value>> = turn_indices
                .iter()
                .map(|&i| {
                    let g = &all_groups[i];
                    let mut turn_payload = Map::new();
                    turn_payload.insert(
                        "conversation_id".to_owned(),
                        Value::String(g.coordinator_id.clone()),
                    );
                    turn_payload.insert(
                        "turn_id".to_owned(),
                        Value::String(g.request_turn_id.clone()),
                    );
                    turn_payload.insert("user_id".to_owned(), Value::from(owner));
                    turn_payload
                })
                .collect();
            let turn_results = routes.query_many_results("turn.get", turn_payloads).await;
            for (i, res) in turn_indices.into_iter().zip(turn_results) {
                if let Ok(Value::Object(turn_obj)) = res {
                    fetched_turns.insert(i, turn_obj);
                }
            }
        }
        for (i, group) in all_groups.into_iter().enumerate() {
            let mut label = request_title(&group.brief);
            if let Some(turn_obj) = fetched_turns.get(&i) {
                let text = authored_text_from_turn(turn_obj);
                if !text.is_empty() {
                    label = request_title(&text);
                }
            }
            requests.push(json!({
                "projectPath": group.project_path,
                "coordinatorId": group.coordinator_id,
                "sourceAttemptId": group.source_attempt_id,
                "requestTurnId": group.request_turn_id,
                "createdAt": group.created_at,
                "workers": group.workers,
                "label": label,
            }));
        }
    }
    requests.sort_by(|a, b| {
        let ca = a.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        cb.cmp(&ca)
    });

    v4_conditional_read_response(method, headers, &json!({"requests": requests}), request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct CountingMyDayStore {
        rpc_calls: AtomicUsize,
        query_many_calls: AtomicUsize,
        query_many_batch_sizes: Mutex<Vec<usize>>,
        num_assignments: usize,
    }

    impl CountingMyDayStore {
        fn eval_one(&self, operation: &str, payload: &Map<String, Value>) -> Value {
            let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
            let project = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            match operation {
                "project.dispatch.get" => {
                    let col = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if col == "head" {
                        return json!({
                            "version": 1,
                            "value": {
                                "format": DISPATCH_STORAGE_FORMAT,
                                "owner": owner,
                                "projectPath": project,
                                "state": {
                                    "format": DISPATCH_CUTOVER_FORMAT,
                                    "phase": "ready"
                                }
                            }
                        });
                    }
                    if col == "assignments" {
                        let id_hash = payload.get("id").and_then(Value::as_str).unwrap_or("");
                        for i in 0..self.num_assignments {
                            let aid = format!("asgn-{i:03}");
                            if sha256_hex(aid.as_bytes()) == id_hash {
                                return json!({
                                    "version": 1,
                                    "value": {
                                        "record": {
                                            "id": aid,
                                            "seq": i
                                        }
                                    }
                                });
                            }
                        }
                    }
                    Value::Null
                }
                "project.dispatch.list" => {
                    // Reverse chronological order as returned by reverse=true on assignments:order:
                    let entries: Vec<Value> = (0..self.num_assignments)
                        .rev()
                        .map(|i| {
                            json!({
                                "key": format!("assignments:order:{i:06}"),
                                "version": 1,
                                "value": { "id": format!("asgn-{i:03}") }
                            })
                        })
                        .collect();
                    Value::Array(entries)
                }
                _ => Value::Null,
            }
        }
    }

    impl ApiStoragePort for CountingMyDayStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.rpc_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.eval_one(operation, payload))
        }

        fn query_many(
            &self,
            operation: &str,
            payloads: Vec<Map<String, Value>>,
        ) -> Result<Vec<Value>, RouteStorageError> {
            self.rpc_calls.fetch_add(1, Ordering::SeqCst);
            self.query_many_calls.fetch_add(1, Ordering::SeqCst);
            self.query_many_batch_sizes
                .lock()
                .unwrap()
                .push(payloads.len());
            Ok(payloads
                .iter()
                .map(|p| self.eval_one(operation, p))
                .collect())
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({"ok": true}))
        }
    }

    #[tokio::test]
    async fn load_newest_dispatch_rows_batches_assignments_into_single_query_many() {
        let count = HISTORY_PAGE_ROWS;
        let port = Arc::new(CountingMyDayStore {
            rpc_calls: AtomicUsize::new(0),
            query_many_calls: AtomicUsize::new(0),
            query_many_batch_sizes: Mutex::new(Vec::new()),
            num_assignments: count,
        });
        let routes = NativeRoutes::with_store(port.clone());
        let rows = load_newest_dispatch_rows(routes.route_store(), 7, "/work/myday-proj")
            .await
            .unwrap();

        assert_eq!(rows.len(), count);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(
                row.get("id").and_then(Value::as_str),
                Some(format!("asgn-{i:03}").as_str())
            );
        }
        // 1 head get + 1 indexes list + 1 batched query_many(get) = 3 total RPCs (down from 52!).
        assert_eq!(port.rpc_calls.load(Ordering::SeqCst), 3);
        assert_eq!(port.query_many_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*port.query_many_batch_sizes.lock().unwrap(), vec![count]);
    }
}
