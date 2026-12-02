//! Native Rust handlers for API v4 Global Router read & standing-instruction
//! mutation routes (mirrors `routes/api_v1/router.py` + `lib/router/*` +
//! `lib/conversations/project_coordination.py`):
//! - `GET` / `HEAD` `/api/v4/router`
//! - `GET` / `HEAD` `/api/v4/router/worker-model`
//! - `POST` `/api/v4/router/worker-model` (null clears & `workerThinkingDepth`
//!   updates native; non-null model names fall through for model-catalog admission)
//! - `GET` / `HEAD` `/api/v4/router/instructions`
//! - `POST` `/api/v4/router/instructions/cancel`
//! - `POST` `/api/v4/router/instructions/pause`
//! - `POST` `/api/v4/router/instructions/resume`
//! - `GET` / `HEAD` `/api/v4/router/watchdog`
//! - `GET` / `HEAD` `/api/v4/router/portfolio`
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation` (falls through when any
//!   owner action has `status == "restarting"` with finite `acceptedAt`)
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation/history` (same fallthrough)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/router`, `POST /api/v4/router/watchdog` (provisions git home,
//!   conversations, and scheduler tasks).
//! - `POST /api/v4/router/worker-model`, `POST /api/v4/router/session-model`,
//!   `POST /api/v4/router/watchdog/review`, `POST /api/v4/router/portfolio/review`,
//!   `GET /api/v4/router/office`, `GET /api/v4/router/projects`,
//!   `POST /api/v4/router/owner-delegation/{grant,revoke}`.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, normalize_project_path, now_millis, parse_json_body, parse_query_pairs,
    random_hex, require_owner_id, resolve_realpath_lexical, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
const APPLICATION_NAMESPACE: &str = "router.instruction.application.v1";
const PORTFOLIO_OPPORTUNITY_NAMESPACE: &str = "router.portfolio.opportunity.v1";

const PAGE_ROWS: usize = 32;
const WATCHDOG_SYSTEM_KEY: &str = "router-watchdog-review";
const WATCHDOG_DEFAULT_SCHEDULE: &str = "7,37 * * * *";
const PORTFOLIO_SYSTEM_KEY: &str = "router-portfolio-review";
const PORTFOLIO_DEFAULT_SCHEDULE: &str = "30 9 * * *";

const PORTFOLIO_VALUE_UNITS: [&str; 4] = [
    "cny_per_day",
    "hours_per_week",
    "failures_per_week",
    "claims_settled",
];
const PORTFOLIO_TERMINAL_STATES: [&str; 3] = ["delivered", "negative", "dropped"];

const DELEGATION_SCOPES: [&str; 7] = [
    "restart",
    "conversation_control",
    "owner_settings",
    "project_lifecycle",
    "project_repair",
    "scheduler",
    "lead_authority",
];
const DELEGATION_STATUSES: [&str; 5] = ["accepted", "restarting", "completed", "refused", "failed"];

enum RouterRoute {
    State,
    WorkerModel,
    Instructions,
    InstructionCancel,
    InstructionPause,
    InstructionResume,
    Watchdog,
    Portfolio,
    OwnerDelegation,
    OwnerDelegationHistory,
}

fn match_route(path: &str) -> Option<RouterRoute> {
    match path {
        "/api/v4/router" => Some(RouterRoute::State),
        "/api/v4/router/worker-model" => Some(RouterRoute::WorkerModel),
        "/api/v4/router/instructions" => Some(RouterRoute::Instructions),
        "/api/v4/router/instructions/cancel" => Some(RouterRoute::InstructionCancel),
        "/api/v4/router/instructions/pause" => Some(RouterRoute::InstructionPause),
        "/api/v4/router/instructions/resume" => Some(RouterRoute::InstructionResume),
        "/api/v4/router/watchdog" => Some(RouterRoute::Watchdog),
        "/api/v4/router/portfolio" => Some(RouterRoute::Portfolio),
        "/api/v4/router/owner-delegation" => Some(RouterRoute::OwnerDelegation),
        "/api/v4/router/owner-delegation/history" => Some(RouterRoute::OwnerDelegationHistory),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            match_route(path),
            Some(
                RouterRoute::WorkerModel
                    | RouterRoute::InstructionCancel
                    | RouterRoute::InstructionPause
                    | RouterRoute::InstructionResume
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
        RouterRoute::State => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_router_state(routes, method, path, headers, principal, request_id).await)
        }
        RouterRoute::WorkerModel => match *method {
            Method::GET | Method::HEAD => Some(
                handle_worker_model(routes, method, path, query, headers, principal, request_id)
                    .await,
            ),
            Method::POST => {
                handle_set_worker_model(routes, method, path, headers, body, principal, request_id)
                    .await
            }
            _ => None,
        },
        RouterRoute::Instructions => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_instructions_read(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        RouterRoute::InstructionCancel => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_instruction_transition(
                    routes, "cancel", method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        RouterRoute::InstructionPause => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_instruction_transition(
                    routes, "pause", method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        RouterRoute::InstructionResume => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_instruction_transition(
                    routes, "resume", method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        RouterRoute::Watchdog => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_watchdog(routes, method, path, headers, principal, request_id).await)
        }
        RouterRoute::Portfolio => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_portfolio(routes, method, path, headers, principal, request_id).await)
        }
        RouterRoute::OwnerDelegation => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_owner_delegation(routes, method, path, headers, principal, request_id).await
        }
        RouterRoute::OwnerDelegationHistory => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_owner_delegation_history(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
    }
}

// ── Shared coordination binding & router home helpers ─────────────────

pub(crate) fn router_home_location(routes: &NativeRoutes, owner_id: i64) -> String {
    let home = routes.data_dir().join("router").join(owner_id.to_string());
    let resolved = resolve_realpath_lexical(&home);
    normalize_project_path(&resolved.to_string_lossy())
}

fn watchdog_location(routes: &NativeRoutes, owner_id: i64) -> String {
    let home = router_home_location(routes, owner_id);
    normalize_project_path(&format!("{home}/.tofu-watchdog"))
}

pub(crate) struct CoordinationBinding {
    pub project_path: String,
    pub conversation_id: String,
    pub revision: i64,
    pub availability: &'static str,
    pub worker_model: String,
    pub fast_worker_model: String,
    pub reviewer_model: String,
    pub worker_thinking_depth: String,
}

impl CoordinationBinding {
    fn to_router_state(&self) -> Value {
        json!({
            "projectPath": self.project_path,
            "conversationId": self.conversation_id,
            "revision": self.revision,
            "availability": self.availability,
            "capabilities": {
                "assign": false,
                "sendMessage": false,
                "steerSubagent": true,
            },
            "workerModel": self.worker_model,
            "fastWorkerModel": self.fast_worker_model,
            "reviewerModel": self.reviewer_model,
            "workerThinkingDepth": self.worker_thinking_depth,
        })
    }

    fn to_binding_only(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "projectPath".to_owned(),
            Value::String(self.project_path.clone()),
        );
        m.insert(
            "conversationId".to_owned(),
            Value::String(self.conversation_id.clone()),
        );
        m.insert("revision".to_owned(), Value::from(self.revision));
        m.insert(
            "availability".to_owned(),
            Value::String(self.availability.to_owned()),
        );
        m.insert(
            "capabilities".to_owned(),
            json!({"assign": false, "sendMessage": false, "steerSubagent": true}),
        );
        m
    }
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

enum BindingError {
    BadRequest(String),
    Storage(RouteStorageError),
}

async fn read_coordination_binding(
    routes: &NativeRoutes,
    owner_id: i64,
    raw_path: &str,
) -> Result<CoordinationBinding, BindingError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(BindingError::BadRequest(
            "path must contain 1–4096 characters".to_owned(),
        ));
    }
    let norm = normalize_project_path(trimmed);
    if norm.is_empty() {
        return Err(BindingError::BadRequest("path is required".to_owned()));
    }
    let key = format!("{owner_id}:{}", sha256_hex(norm.as_bytes()));
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_BINDING_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(BindingError::Storage)?;
    if row.is_null() {
        return Ok(CoordinationBinding {
            project_path: norm,
            conversation_id: String::new(),
            revision: 0,
            availability: "unbound",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        });
    }
    let Some(row_obj) = row.as_object() else {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding row",
            false,
            None,
            None,
        )));
    };
    let Some(val) = row_obj.get("value").and_then(Value::as_object) else {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding value",
            false,
            None,
            None,
        )));
    };
    let stored_uid = val.get("user_id").and_then(is_strict_int);
    let stored_path = val.get("projectPath").and_then(Value::as_str);
    let stored_conv = val.get("conversationId").and_then(Value::as_str);
    if stored_uid != Some(owner_id) || stored_path != Some(norm.as_str()) || stored_conv.is_none() {
        return Err(BindingError::Storage(RouteStorageError::new(
            "database_integrity",
            "Coordination binding failed ownership integrity check",
            false,
            None,
            None,
        )));
    }
    let revision = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    let conv_id = stored_conv.unwrap().to_owned();
    if conv_id.is_empty() {
        return Ok(CoordinationBinding {
            project_path: norm,
            conversation_id: String::new(),
            revision,
            availability: "unbound",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        });
    }

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv = routes
        .query("conversation.get", conv_payload)
        .await
        .map_err(BindingError::Storage)?;
    let settings_opt = conv
        .as_object()
        .and_then(|c| c.get("metadata"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object);
    let available = settings_opt.is_some_and(|s| {
        let proj = s.get("projectPath").and_then(Value::as_str).unwrap_or("");
        normalize_project_path(proj) == norm
            && !json_truthy(s.get("archived"))
            && !json_truthy(s.get("readOnly"))
    });
    if !available {
        return Ok(CoordinationBinding {
            project_path: norm,
            conversation_id: conv_id,
            revision,
            availability: "unavailable",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        });
    }
    let settings = settings_opt.unwrap();
    let get_str = |k: &str| {
        settings
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    Ok(CoordinationBinding {
        project_path: norm,
        conversation_id: conv_id,
        revision,
        availability: "available",
        worker_model: get_str("workerModel"),
        fast_worker_model: get_str("fastWorkerModel"),
        reviewer_model: get_str("reviewerModel"),
        worker_thinking_depth: get_str("workerThinkingDepth"),
    })
}

pub(crate) async fn global_router_conversation_id(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Option<String> {
    let location = router_home_location(routes, owner_id);
    let binding = read_coordination_binding(routes, owner_id, &location)
        .await
        .ok()?;
    (binding.availability == "available" && !binding.conversation_id.is_empty())
        .then_some(binding.conversation_id)
}

fn parse_unique_query(
    query: Option<&str>,
    allowed: &[&str],
    schema_name: &str,
) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for (k, v) in parse_query_pairs(query) {
        if map.contains_key(&k) {
            return Err(format!("Repeated query field: {k}"));
        }
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "Invalid router {schema_name} ({k}): Additional properties are not allowed"
            ));
        }
        map.insert(k, v);
    }
    Ok(map)
}

// ── GET /api/v4/router & GET /api/v4/router/worker-model ──────────────

async fn handle_router_state(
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

async fn handle_worker_model(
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

const WORKER_THINKING_DEPTHS: [&str; 5] = ["off", "low", "medium", "high", "max"];

async fn handle_set_worker_model(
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
    // Non-null model values require full owner model-catalog admission in Python.
    for key in ["workerModel", "fastWorkerModel", "reviewerModel"] {
        if let Some(val) = parsed.get(key) {
            if !val.is_null() {
                return None;
            }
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

    let mut updates: Vec<(&'static str, Option<String>)> = Vec::new();
    for (req_key, setting_key) in [
        ("workerModel", "workerModel"),
        ("fastWorkerModel", "fastWorkerModel"),
        ("reviewerModel", "reviewerModel"),
    ] {
        if parsed.contains_key(req_key) {
            updates.push((setting_key, None));
        }
    }
    if let Some(raw_depth) = parsed.get("workerThinkingDepth") {
        if raw_depth.is_null() || raw_depth.as_str() == Some("") {
            updates.push(("workerThinkingDepth", None));
        } else if let Some(s) = raw_depth.as_str() {
            let trimmed = s.trim();
            if !WORKER_THINKING_DEPTHS.contains(&trimmed) {
                return Some(v4_bad_request(
                    method,
                    "workerThinkingDepth must be one of high, low, max, medium, off, or null to inherit the Coordinator thinkingDepth",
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

fn check_owned_record(
    row: &Value,
    owner_id: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let Some(obj) = row.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record row",
            false,
            None,
            None,
        ));
    };
    let Some(version) = obj
        .get("version")
        .and_then(is_strict_int)
        .filter(|v| *v >= 1)
    else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record version",
            false,
            None,
            None,
        ));
    };
    let Some(val) = obj.get("value").and_then(Value::as_object) else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record value",
            false,
            None,
            None,
        ));
    };
    if val.get("owner").and_then(is_strict_int) != Some(owner_id) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Router record escaped its owner",
            false,
            None,
            None,
        ));
    }
    Ok((val.clone(), version))
}

#[allow(clippy::too_many_arguments)]
async fn handle_instructions_read(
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
    let params = match parse_unique_query(
        query,
        &["instructionId", "includeCancelled", "cursor"],
        "instructionListQuery",
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    if let Some(id) = params.get("instructionId") {
        if id.trim().is_empty() || id.chars().count() > 256 {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (instructionId): invalid instructionId",
                path,
                request_id,
            );
        }
    }
    if let Some(inc) = params.get("includeCancelled") {
        if !matches!(inc.as_str(), "true" | "false") {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (includeCancelled): must be 'true' or 'false'",
                path,
                request_id,
            );
        }
    }
    if let Some(cur) = params.get("cursor") {
        if cur.is_empty() || cur.chars().count() > 4096 {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (cursor): invalid cursor",
                path,
                request_id,
            );
        }
    }
    let cursor = params.get("cursor").map(String::as_str).unwrap_or("");

    // Mode A: single instruction + applications page.
    if let Some(instruction_id) = params.get("instructionId") {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        get_payload.insert(
            "key".to_owned(),
            Value::String(format!("{owner_id}:{instruction_id}")),
        );
        let row = match routes.query("record.get", get_payload).await {
            Ok(Value::Null) => {
                return v4_bad_request(method, "Unknown standing instruction", path, request_id);
            }
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let (instruction, _) = match check_owned_record(&row, owner_id) {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let app_prefix = format!("{owner_id}:{instruction_id}:");
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(APPLICATION_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(app_prefix.clone()));
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(if cursor.is_empty() {
                String::new()
            } else {
                format!("{app_prefix}{cursor}")
            }),
        );
        list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
        let raw_rows = match routes.query("record.list", list_payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Invalid instruction application page",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if raw_rows.len() > PAGE_ROWS + 1 {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid instruction application page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let has_more = raw_rows.len() > PAGE_ROWS;
        let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
        let mut applications = Vec::with_capacity(visible.len());
        for r in visible {
            if !r
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(&app_prefix))
            {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Application page escaped its owner",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            let (val, _) = match check_owned_record(r, owner_id) {
                Ok(pair) => pair,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
            applications.push(Value::Object(val));
        }
        let next_cursor = if has_more {
            visible
                .last()
                .and_then(|r| r.get("key"))
                .and_then(Value::as_str)
                .and_then(|k| k.strip_prefix(&app_prefix))
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        return v4_conditional_read_response(
            method,
            headers,
            &json!({
                "instruction": Value::Object(instruction),
                "applications": applications,
                "nextCursor": next_cursor,
            }),
            request_id,
        );
    }

    // Mode B: page of standing instructions.
    let include_cancelled = params.get("includeCancelled").map(String::as_str) == Some("true");
    let prefix = format!("{owner_id}:");
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(INSTRUCTION_NAMESPACE.to_owned()),
    );
    list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    list_payload.insert(
        "after_key".to_owned(),
        Value::String(if cursor.is_empty() {
            String::new()
        } else {
            format!("{prefix}{cursor}")
        }),
    );
    list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
    let raw_rows = match routes.query("record.list", list_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid instruction page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if raw_rows.len() > PAGE_ROWS + 1 {
        let err = RouteStorageError::new(
            "database_integrity",
            "Invalid instruction page",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let has_more = raw_rows.len() > PAGE_ROWS;
    let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
    // Compute nextCursor BEFORE filtering cancelled rows (mirrors Python).
    let next_cursor = if has_more {
        visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut instructions = Vec::with_capacity(visible.len());
    for r in visible {
        if !r
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|k| k.starts_with(&prefix))
        {
            let err = RouteStorageError::new(
                "database_integrity",
                "Instruction page escaped its owner",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let (val, _) = match check_owned_record(r, owner_id) {
            Ok(pair) => pair,
            Err(_) => {
                return crate::routes::v4_internal_error(
                    method,
                    "Internal server error",
                    path,
                    request_id,
                )
            }
        };
        if include_cancelled || val.get("state").and_then(Value::as_str) != Some("cancelled") {
            instructions.push(Value::Object(val));
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "instructions": instructions,
            "nextCursor": next_cursor,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_instruction_transition(
    routes: &NativeRoutes,
    action: &'static str,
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
    let idem_ok = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 256);
    if !idem_ok {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["instructionId"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(instruction_id) = parsed
        .get("instructionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
    else {
        return v4_bad_request(
            method,
            "Invalid instructionId: must be a non-empty string of at most 256 characters",
            path,
            request_id,
        );
    };

    let key = format!("{owner_id}:{instruction_id}");
    loop {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.clone()));
        let row = match routes.query("record.get", get_payload).await {
            Ok(Value::Null) => {
                return v4_bad_request(method, "Unknown standing instruction", path, request_id);
            }
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let (mut current, version) = match check_owned_record(&row, owner_id) {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let state = current
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match action {
            "cancel" => {
                if state == "cancelled" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("cancelled".to_owned()));
                current.insert("cancelledAt".to_owned(), Value::from(now_millis()));
            }
            "pause" => {
                if state == "cancelled" {
                    return v4_bad_request(
                        method,
                        "A cancelled standing instruction cannot be paused",
                        path,
                        request_id,
                    );
                }
                if state == "paused" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("paused".to_owned()));
                current.insert("pausedAt".to_owned(), Value::from(now_millis()));
            }
            "resume" => {
                if state == "cancelled" {
                    return v4_bad_request(
                        method,
                        "A cancelled standing instruction cannot be resumed; ask the Global Router to record a new one",
                        path,
                        request_id,
                    );
                }
                if state == "active" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("active".to_owned()));
                current.insert("pausedAt".to_owned(), Value::Null);
            }
            _ => unreachable!(),
        }

        let suffix = match random_hex(16) {
            Ok(h) => h,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(current.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        match routes
            .command(
                "record.put",
                put_payload,
                Some(format!("router-instruction-{action}:{suffix}")),
            )
            .await
        {
            Ok(_) => {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(current),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
}

// ── Watchdog & Portfolio reads ────────────────────────────────────────

async fn handle_watchdog(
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
    let location = watchdog_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return v4_bad_request(method, &msg, path, request_id)
        }
        Err(BindingError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = match routes.query("scheduler.task.get", task_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let review = match task.as_object() {
        Some(obj) if obj.get("system_key").and_then(Value::as_str) == Some(WATCHDOG_SYSTEM_KEY) => {
            json!({
                "enabled": json_truthy(obj.get("enabled")),
                "schedule": obj.get("schedule").cloned().unwrap_or_else(|| Value::String(WATCHDOG_DEFAULT_SCHEDULE.to_owned())),
                "taskId": obj.get("id").cloned().unwrap_or(Value::Null),
            })
        }
        _ => json!({
            "enabled": false,
            "schedule": WATCHDOG_DEFAULT_SCHEDULE,
            "taskId": Value::Null,
        }),
    };
    let mut data = binding.to_binding_only();
    data.insert("review".to_owned(), review);
    v4_conditional_read_response(method, headers, &Value::Object(data), request_id)
}

fn non_empty_str_or_null(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
        _ => Value::Null,
    }
}

async fn handle_portfolio(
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
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = match routes.query("scheduler.task.get", task_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let review = match task.as_object() {
        Some(obj)
            if obj.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY) =>
        {
            json!({
                "enabled": json_truthy(obj.get("enabled")),
                "schedule": obj.get("schedule").cloned().unwrap_or_else(|| Value::String(PORTFOLIO_DEFAULT_SCHEDULE.to_owned())),
                "taskId": obj.get("id").cloned().unwrap_or(Value::Null),
                "lastRun": non_empty_str_or_null(obj.get("last_run")),
                "lastResult": non_empty_str_or_null(obj.get("last_result")),
            })
        }
        _ => json!({
            "enabled": true,
            "schedule": PORTFOLIO_DEFAULT_SCHEDULE,
            "taskId": Value::Null,
            "lastRun": Value::Null,
            "lastResult": Value::Null,
        }),
    };

    let prefix = format!("{owner_id}:");
    let mut open_items: Vec<Map<String, Value>> = Vec::new();
    let mut first_page_closed: Vec<Map<String, Value>> = Vec::new();
    let mut all_closed: Vec<Map<String, Value>> = Vec::new();
    let mut cursor = String::new();
    let mut is_first_page = true;

    loop {
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(PORTFOLIO_OPPORTUNITY_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(if cursor.is_empty() {
                String::new()
            } else {
                format!("{prefix}{cursor}")
            }),
        );
        list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
        let raw_rows = match routes.query("record.list", list_payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Invalid portfolio page",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if raw_rows.len() > PAGE_ROWS + 1 {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid portfolio page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let has_more = raw_rows.len() > PAGE_ROWS;
        let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
        for r in visible {
            if !r
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(&prefix))
            {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Portfolio record escaped its owner",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            let (val, _) = match check_owned_record(r, owner_id) {
                Ok(pair) => pair,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
            let state = val.get("state").and_then(Value::as_str).unwrap_or("");
            if PORTFOLIO_TERMINAL_STATES.contains(&state) {
                if is_first_page {
                    first_page_closed.push(val.clone());
                }
                all_closed.push(val);
            } else {
                open_items.push(val);
            }
        }
        if !has_more {
            break;
        }
        let next_cur = visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .unwrap_or("")
            .to_owned();
        if next_cur.is_empty() || next_cur == cursor {
            break;
        }
        cursor = next_cur;
        is_first_page = false;
    }

    // Counts use open_items + first_page_closed (mirrors routes/api_v1/router.py).
    let mut proposed = 0usize;
    let mut started = 0usize;
    let mut delivered = 0usize;
    let mut negative = 0usize;
    let mut dropped = 0usize;
    let mut awaiting_owner = 0usize;
    for rec in open_items.iter().chain(first_page_closed.iter()) {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        match state {
            "proposed" => {
                proposed += 1;
                let approval = rec.get("approval").and_then(Value::as_object);
                if approval.is_some_and(|a| {
                    a.get("required").and_then(Value::as_bool) == Some(true)
                        && !json_truthy(a.get("grantedTurnId"))
                }) {
                    awaiting_owner += 1;
                }
            }
            "started" => started += 1,
            "delivered" => delivered += 1,
            "negative" => negative += 1,
            "dropped" => dropped += 1,
            _ => {}
        }
    }

    // Ledger uses open_items + all_closed across VALUE_UNITS in exact order.
    let mut ledger = Vec::new();
    for unit in PORTFOLIO_VALUE_UNITS {
        let matching: Vec<&Map<String, Value>> = open_items
            .iter()
            .chain(all_closed.iter())
            .filter(|rec| {
                rec.get("initiative")
                    .and_then(Value::as_object)
                    .and_then(|i| i.get("promise"))
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("unit"))
                    .and_then(Value::as_str)
                    == Some(unit)
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let mut running_n = 0usize;
        let mut delivered_n = 0usize;
        let mut negative_n = 0usize;
        let mut promised_sum = 0.0f64;
        let mut measured_sum = 0.0f64;
        for rec in &matching {
            let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "started" {
                running_n += 1;
            } else if state == "delivered" {
                delivered_n += 1;
                let amt = rec
                    .get("outcome")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("amount"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                measured_sum += amt;
            } else if state == "negative" {
                negative_n += 1;
            }
            if let Some(promise) = rec
                .get("initiative")
                .and_then(Value::as_object)
                .and_then(|i| i.get("promise"))
                .and_then(Value::as_object)
            {
                let amount = promise.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
                let prob = promise
                    .get("probability")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                promised_sum += amount * prob;
            }
        }
        ledger.push(json!({
            "unit": unit,
            "initiatives": matching.len(),
            "running": running_n,
            "delivered": delivered_n,
            "negative": negative_n,
            "promised": promised_sum,
            "measured": measured_sum,
        }));
    }

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "review": review,
            "counts": {
                "proposed": proposed,
                "started": started,
                "delivered": delivered,
                "negative": negative,
                "dropped": dropped,
                "awaitingOwner": awaiting_owner,
            },
            "ledger": ledger,
        }),
        request_id,
    )
}

// ── Owner delegation & history (local JSON/JSONL) ─────────────────────

fn standing_delegation_grant(owner_id: i64) -> Map<String, Value> {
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

fn read_approvals_doc(routes: &NativeRoutes) -> Result<Map<String, Value>, String> {
    let path = routes.data_dir().join("lifecycle_approvals.json");
    let text = match std::fs::read_to_string(&path) {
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

fn project_delegation_grant(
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

fn action_needs_boot_identity(record: &Map<String, Value>) -> bool {
    if record.get("status").and_then(Value::as_str) != Some("restarting") {
        return false;
    }
    record
        .get("acceptedAt")
        .and_then(Value::as_f64)
        .is_some_and(f64::is_finite)
}

fn requested_at_f64(record: &Map<String, Value>) -> f64 {
    record
        .get("requestedAt")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn is_valid_since_str(raw: &str) -> bool {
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

async fn handle_owner_delegation(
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
    let doc = match read_approvals_doc(routes) {
        Ok(d) => d,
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

    let mut actions: Vec<Map<String, Value>> = Vec::new();
    if let Some(raw_actions) = doc.get("delegatedActions").and_then(Value::as_array) {
        for item in raw_actions {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.get("owner").and_then(is_strict_int) != Some(owner_id) {
                continue;
            }
            if action_needs_boot_identity(obj) {
                return None;
            }
            actions.push(obj.clone());
        }
    }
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

#[allow(clippy::too_many_arguments)]
async fn handle_owner_delegation_history(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = match parse_unique_query(
        query,
        &["requester", "scope", "status", "since"],
        "ownerDelegationHistoryQuery",
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let requester_filter = match params.get("requester") {
        None => None,
        Some(s) if !s.trim().is_empty() && s.chars().count() <= 256 => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (requester): invalid requester",
                path,
                request_id,
            ));
        }
    };
    let scope_filter = match params.get("scope") {
        None => None,
        Some(s) if DELEGATION_SCOPES.contains(&s.as_str()) => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (scope): invalid scope",
                path,
                request_id,
            ));
        }
    };
    let status_filter = match params.get("status") {
        None => None,
        Some(s) if DELEGATION_STATUSES.contains(&s.as_str()) => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (status): invalid status",
                path,
                request_id,
            ));
        }
    };
    let since_filter = match params.get("since") {
        None => None,
        Some(s) if is_valid_since_str(s) => match s.parse::<f64>() {
            Ok(v) if v.is_finite() => Some(v),
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid router ownerDelegationHistoryQuery (since): invalid since",
                    path,
                    request_id,
                ));
            }
        },
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (since): invalid since",
                path,
                request_id,
            ));
        }
    };

    let doc = match read_approvals_doc(routes) {
        Ok(d) => d,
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

    let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut unnamed: Vec<Map<String, Value>> = Vec::new();
    let history_path = routes
        .data_dir()
        .join("lifecycle_approvals.delegated-history.jsonl");
    match std::fs::read_to_string(&history_path) {
        Ok(text) => {
            for (idx, raw_line) in text.lines().enumerate() {
                let line = raw_line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "storage_unavailable",
                        &format!("Delegated action history line {} is unreadable", idx + 1),
                        path,
                        request_id,
                    ));
                };
                if rec.get("owner").and_then(is_strict_int) != Some(owner_id) {
                    continue;
                }
                if let Some(id) = rec
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    by_id.insert(id.to_owned(), rec);
                } else {
                    unnamed.push(rec);
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "The approval store could not be read; nothing ran",
                path,
                request_id,
            ));
        }
    }

    if let Some(raw_actions) = doc.get("delegatedActions").and_then(Value::as_array) {
        for item in raw_actions {
            let Some(rec) = item.as_object() else {
                continue;
            };
            if rec.get("owner").and_then(is_strict_int) != Some(owner_id) {
                continue;
            }
            if let Some(id) = rec
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                by_id.insert(id.to_owned(), rec.clone());
            } else {
                unnamed.push(rec.clone());
            }
        }
    }

    let mut pre_status: Vec<Map<String, Value>> = Vec::new();
    for rec in by_id.into_values().chain(unnamed) {
        if let Some(req_id) = requester_filter {
            let matches_req = rec
                .get("requester")
                .and_then(Value::as_object)
                .and_then(|r| r.get("conversationId"))
                .and_then(Value::as_str)
                == Some(req_id);
            if !matches_req {
                continue;
            }
        }
        if let Some(sc) = scope_filter {
            if rec.get("scope").and_then(Value::as_str) != Some(sc) {
                continue;
            }
        }
        if let Some(since) = since_filter {
            if requested_at_f64(&rec) < since {
                continue;
            }
        }
        if action_needs_boot_identity(&rec) {
            return None;
        }
        pre_status.push(rec);
    }

    let mut actions: Vec<Map<String, Value>> = pre_status
        .into_iter()
        .filter(|rec| {
            status_filter.is_none_or(|st| rec.get("status").and_then(Value::as_str) == Some(st))
        })
        .collect();
    actions.sort_by(|a, b| {
        requested_at_f64(b)
            .partial_cmp(&requested_at_f64(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>(),
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_validator_accepts_integers_and_decimals_only() {
        assert!(is_valid_since_str("0"));
        assert!(is_valid_since_str("1733097600.5"));
        assert!(!is_valid_since_str(""));
        assert!(!is_valid_since_str("-1"));
        assert!(!is_valid_since_str("12."));
        assert!(!is_valid_since_str(".5"));
    }
}
