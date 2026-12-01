//! Native Rust handlers for API v4 My Day goals CRUD routes
//! (mirrors `routes/api_v1/myday.py` + `lib/myday/goals.py`):
//! - `GET` / `HEAD` `/api/v4/myday/goals`
//! - `POST` `/api/v4/myday/goals`
//! - `PATCH` `/api/v4/myday/goals/{goal_id}`
//! - `POST` `/api/v4/myday/goals/{goal_id}/items`
//! - `PATCH` `/api/v4/myday/goals/{goal_id}/items/{item_id}`
//! - `DELETE` `/api/v4/myday/goals/{goal_id}/items/{item_id}`
//! - `POST` `/api/v4/myday/goals/{goal_id}/suggestions`
//! - `DELETE` `/api/v4/myday/goals/{goal_id}/link`
//!
//! Dynamic fallthrough to Python:
//! - Any goal carrying a non-null `link` (Coordinator request evidence) or any
//!   `w-*` evidence item falls through cleanly to Python so `request_evidence`
//!   reads live Coordinator/Worker assignments.
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/myday/goals/{id}/decompose` (LLM decomposition flight),
//!   `POST /api/v4/myday/goals/{id}/link` (resolves Coordinator request),
//!   `GET /api/v4/myday/requests` (lists linkable Coordinator requests).

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const MYDAY_NAMESPACE: &str = "myday.goal.v1";
const CAS_ATTEMPTS: usize = 8;
const MAX_ITEMS: usize = 128;
const LIST_PAGE: usize = 1000;

enum MyDayRoute {
    GoalsListOrCreate,
    GoalUpdate(String),
    ItemAdd(String),
    ItemUpdateOrDelete(String, String),
    SuggestionsDecide(String),
    Unlink(String),
}

fn match_route(path: &str) -> Option<MyDayRoute> {
    if path == "/api/v4/myday/goals" {
        return Some(MyDayRoute::GoalsListOrCreate);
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
        [raw_goal_id, "link"] => Some(MyDayRoute::Unlink(percent_decode_segment(raw_goal_id)?)),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(MyDayRoute::GoalsListOrCreate) => method == Method::POST,
        Some(MyDayRoute::GoalUpdate(_)) => method == Method::PATCH,
        Some(MyDayRoute::ItemAdd(_) | MyDayRoute::SuggestionsDecide(_)) => method == Method::POST,
        Some(MyDayRoute::ItemUpdateOrDelete(_, _)) => {
            matches!(method, &Method::PATCH | &Method::DELETE)
        }
        Some(MyDayRoute::Unlink(_)) => method == Method::DELETE,
        None => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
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
        MyDayRoute::Unlink(goal_id) => {
            if method != Method::DELETE {
                return None;
            }
            Some(handle_unlink(routes, &goal_id, method, path, principal, request_id).await)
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

enum GoalError {
    NotFound,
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
            Self::Fallthrough => None,
            Self::NotFound => Some(v4_not_found(method, "Unknown goal", path, request_id)),
            Self::BadRequest(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
            Self::Storage(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
}

async fn get_goal_row(
    routes: &NativeRoutes,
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
    let row = routes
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
    routes: &NativeRoutes,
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
    routes
        .command(
            "record.put",
            payload,
            Some(format!("myday-goal:{owner_id}:{goal_id}:{suffix}")),
        )
        .await?;
    Ok(())
}

async fn cas_update_goal<F>(
    routes: &NativeRoutes,
    owner_id: i64,
    goal_id: &str,
    allow_linked: bool,
    mut mutator: F,
) -> Result<Map<String, Value>, GoalError>
where
    F: FnMut(&mut Map<String, Value>) -> Result<bool, GoalError>,
{
    for _ in 0..CAS_ATTEMPTS {
        let (mut goal, version) = get_goal_row(routes, owner_id, goal_id).await?;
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
        match put_goal_row(routes, owner_id, goal_id, goal.clone(), version).await {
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
            if goal_is_linked(val) {
                // Linked goals need live Worker evidence from Python.
                return None;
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
    let views: Vec<Value> = goals.iter().map(project_unlinked_goal_view).collect();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"goals": views}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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

    if let Err(err) = put_goal_row(routes, owner_id, &goal_id, goal.clone(), 0).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let view = project_unlinked_goal_view(&goal);
    v4_json_response(method, StatusCode::OK, &json!({"goal": view}), request_id)
}

#[allow(clippy::too_many_arguments)]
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

    let updated = match cas_update_goal(routes, owner_id, goal_id, false, |goal| {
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
    let view = project_unlinked_goal_view(&updated);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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

    let updated = match cas_update_goal(routes, owner_id, goal_id, false, |goal| {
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
    let view = project_unlinked_goal_view(&updated);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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
    if item_id.starts_with("w-") {
        // Worker evidence item overrides need live evidence lookup in Python.
        return None;
    }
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

    let updated = match cas_update_goal(routes, owner_id, goal_id, false, |goal| {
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
    let view = project_unlinked_goal_view(&updated);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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
    let updated = match cas_update_goal(routes, owner_id, goal_id, false, |goal| {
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
            let obj = items[pos].as_object_mut().unwrap();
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
    let view = project_unlinked_goal_view(&updated);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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

    let updated = match cas_update_goal(routes, owner_id, goal_id, false, |goal| {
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
    let view = project_unlinked_goal_view(&updated);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"goal": view}),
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
    let updated = match cas_update_goal(routes, owner_id, goal_id, true, |goal| {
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
        Err(GoalError::Fallthrough) => unreachable!(),
    };
    let view = project_unlinked_goal_view(&updated);
    v4_json_response(method, StatusCode::OK, &json!({"goal": view}), request_id)
}
