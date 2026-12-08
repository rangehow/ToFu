//! Native Rust handlers for API v4 Global Router read & mutation routes
//! (mirrors `routes/api_v1/router.py` + `lib/router/*` +
//! `lib/conversations/{project_coordination,session_model}.py`):
//! - `GET` / `HEAD` `/api/v4/router`
//! - `GET` / `HEAD` `/api/v4/router/worker-model`
//! - `POST` `/api/v4/router/worker-model` (null clears & `workerThinkingDepth`
//!   updates native; non-null model names fall through for model-catalog admission)
//! - `POST` `/api/v4/router/session-model` (null clears & set-to-value replays
//!   native; new non-null model names fall through for route admission)
//! - `GET` / `HEAD` `/api/v4/router/office` (Coordinator report baseline)
//! - `GET` / `HEAD` `/api/v4/router/instructions`
//! - `POST` `/api/v4/router/instructions/cancel`
//! - `POST` `/api/v4/router/instructions/pause`
//! - `POST` `/api/v4/router/instructions/resume`
//! - `GET` / `HEAD` `/api/v4/router/watchdog`
//! - `POST` `/api/v4/router/watchdog/review`
//! - `GET` / `HEAD` `/api/v4/router/portfolio`
//! - `POST` `/api/v4/router/portfolio/review`
//! - `GET` / `HEAD` `/api/v4/router/projects` (owned binding pages and execution health)
//! - `POST` `/api/v4/router/questions/confirm-default`
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation` (falls through when any
//!   owner action has `status == "restarting"` with finite `acceptedAt`)
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation/history` (same fallthrough)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/router`, `POST /api/v4/router/watchdog` (provisions git home,
//!   conversations, and scheduler tasks).
//! - `POST /api/v4/router/owner-delegation`.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, local_iso_now, local_now, normalize_project_path, now_millis, now_seconds,
    parse_json_body, parse_query_pairs, random_hex, require_owner_id, require_principal,
    resolve_realpath_lexical, sha256_hex, sort_json_value, tenant_id_str, unix_secs_from_civil,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_json_response, v4_problem_with_code, v4_storage_problem, v4_unauthorized, JsonFileError,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::OnceLock;

mod office_reports;
pub(super) use office_reports::OfficeReports;

const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
const APPLICATION_NAMESPACE: &str = "router.instruction.application.v1";
const PORTFOLIO_OPPORTUNITY_NAMESPACE: &str = "router.portfolio.opportunity.v1";
const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";

const PAGE_ROWS: usize = 32;
const WATCHDOG_SYSTEM_KEY: &str = "router-watchdog-review";
const WATCHDOG_TASK_TYPE: &str = "router_watchdog_review";
const WATCHDOG_DEFAULT_SCHEDULE: &str = "7,37 * * * *";
const PORTFOLIO_SYSTEM_KEY: &str = "router-portfolio-review";
const PORTFOLIO_TASK_TYPE: &str = "router_portfolio_review";
const PORTFOLIO_DEFAULT_SCHEDULE: &str = "30 9 * * *";
const DUE_CLAIM_INTERVAL_SECONDS: i64 = 55;
const REVIEW_MAX_RUNTIME_S: i64 = 300;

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
    SessionModel,
    Instructions,
    InstructionCancel,
    InstructionPause,
    InstructionResume,
    Watchdog,
    WatchdogReview,
    Office,
    Portfolio,
    PortfolioReview,
    Projects,
    QuestionConfirmDefault,
    OwnerDelegation,
    OwnerDelegationHistory,
}

fn match_route(path: &str) -> Option<RouterRoute> {
    match path {
        "/api/v4/router" => Some(RouterRoute::State),
        "/api/v4/router/worker-model" => Some(RouterRoute::WorkerModel),
        "/api/v4/router/session-model" => Some(RouterRoute::SessionModel),
        "/api/v4/router/instructions" => Some(RouterRoute::Instructions),
        "/api/v4/router/instructions/cancel" => Some(RouterRoute::InstructionCancel),
        "/api/v4/router/instructions/pause" => Some(RouterRoute::InstructionPause),
        "/api/v4/router/instructions/resume" => Some(RouterRoute::InstructionResume),
        "/api/v4/router/watchdog" => Some(RouterRoute::Watchdog),
        "/api/v4/router/watchdog/review" => Some(RouterRoute::WatchdogReview),
        "/api/v4/router/office" => Some(RouterRoute::Office),
        "/api/v4/router/portfolio" => Some(RouterRoute::Portfolio),
        "/api/v4/router/portfolio/review" => Some(RouterRoute::PortfolioReview),
        "/api/v4/router/projects" => Some(RouterRoute::Projects),
        "/api/v4/router/questions/confirm-default" => Some(RouterRoute::QuestionConfirmDefault),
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
                RouterRoute::State
                    | RouterRoute::WorkerModel
                    | RouterRoute::SessionModel
                    | RouterRoute::InstructionCancel
                    | RouterRoute::InstructionPause
                    | RouterRoute::InstructionResume
                    | RouterRoute::Watchdog
                    | RouterRoute::WatchdogReview
                    | RouterRoute::PortfolioReview
                    | RouterRoute::QuestionConfirmDefault
                    | RouterRoute::OwnerDelegation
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
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        RouterRoute::State => match *method {
            Method::GET | Method::HEAD => Some(
                handle_router_state(routes, method, path, headers, principal, request_id).await,
            ),
            Method::POST => {
                handle_router_ensure(routes, method, path, headers, body, principal, request_id)
                    .await
            }
            _ => None,
        },
        RouterRoute::Office => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_router_office(routes, method, path, headers, principal, request_id).await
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
        RouterRoute::SessionModel => {
            if method != Method::POST {
                return None;
            }
            handle_set_session_model(routes, method, path, headers, body, principal, request_id)
                .await
        }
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
        RouterRoute::Watchdog => match *method {
            Method::GET | Method::HEAD => {
                Some(handle_watchdog(routes, method, path, headers, principal, request_id).await)
            }
            Method::POST => {
                handle_watchdog_ensure(routes, method, path, headers, body, principal, request_id)
                    .await
            }
            _ => None,
        },
        RouterRoute::WatchdogReview => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_watchdog_review(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        RouterRoute::Portfolio => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_portfolio(routes, method, path, headers, principal, request_id).await)
        }
        RouterRoute::PortfolioReview => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_portfolio_review(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        RouterRoute::Projects => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_router_projects(routes, method, path, query, headers, principal, request_id)
                .await
        }
        RouterRoute::QuestionConfirmDefault => {
            if method != Method::POST {
                return None;
            }
            Some(
                handle_confirm_default(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        RouterRoute::OwnerDelegation => match *method {
            Method::GET | Method::HEAD => {
                handle_owner_delegation(routes, method, path, headers, principal, request_id).await
            }
            Method::POST => {
                handle_owner_delegation_post(
                    routes, method, path, query, headers, body, peer_ip, principal, request_id,
                )
                .await
            }
            _ => None,
        },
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

pub(super) fn watchdog_location(routes: &NativeRoutes, owner_id: i64) -> String {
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

pub(super) enum BindingError {
    BadRequest(String),
    Storage(RouteStorageError),
}

pub(super) async fn read_coordination_binding(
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
    resolve_coordination_binding_row(routes, owner_id, norm, &row).await
}

async fn resolve_coordination_binding_row(
    routes: &NativeRoutes,
    owner_id: i64,
    norm: String,
    row: &Value,
) -> Result<CoordinationBinding, BindingError> {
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

pub(crate) async fn coordinator_report_destination(
    routes: &NativeRoutes,
    owner: i64,
    source: &Value,
) -> Option<tofu_contracts::coordinator_report::ReportScope> {
    let home = router_home_location(routes, owner);
    if source["projectPath"] == home || source["projectPath"] == watchdog_location(routes, owner) {
        return None;
    }
    let binding = read_coordination_binding(routes, owner, &home).await.ok()?;
    if binding.availability != "available" || source["coordinatorId"] == binding.conversation_id {
        return None;
    }
    Some(tofu_contracts::coordinator_report::ReportScope {
        owner: u64::try_from(owner).ok()?,
        project_path: home,
        coordinator_id: binding.conversation_id,
        binding_revision: u64::try_from(binding.revision).ok()?,
    })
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

async fn owner_catalog_has_model(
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
    match build_portfolio_state(routes, owner_id).await {
        Ok(state) => v4_conditional_read_response(method, headers, &state, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn build_portfolio_state(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<Value, RouteStorageError> {
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = routes.query("scheduler.task.get", task_payload).await?;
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
        let raw_rows = match routes.query("record.list", list_payload).await? {
            Value::Array(items) => items,
            _ => {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    "Invalid portfolio page",
                    false,
                    None,
                    None,
                ));
            }
        };
        if raw_rows.len() > PAGE_ROWS + 1 {
            return Err(RouteStorageError::new(
                "database_integrity",
                "Invalid portfolio page",
                false,
                None,
                None,
            ));
        }
        let has_more = raw_rows.len() > PAGE_ROWS;
        let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
        for r in visible {
            if !r
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(&prefix))
            {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    "Portfolio record escaped its owner",
                    false,
                    None,
                    None,
                ));
            }
            let (val, _) = check_owned_record(r, owner_id)?;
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

    Ok(json!({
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
    }))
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
    let Ok(grant) =
        read_approvals_doc(routes).and_then(|doc| project_delegation_grant(&doc, owner))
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

fn process_boot_ts() -> f64 {
    static BOOT_TS: OnceLock<f64> = OnceLock::new();
    *BOOT_TS.get_or_init(now_seconds)
}

fn process_boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID.get_or_init(|| random_hex(16).unwrap_or_else(|_| format!("boot-{}", now_millis())))
}

/// Project the persisted manager restart outcome for a `restarting` action.
/// The manager's state file is the sole authority for restart settlement; the
/// current process generation proves a completed handover.
fn observed_delegated_action(routes: &NativeRoutes, record: &Map<String, Value>) -> Value {
    let accepted = record.get("acceptedAt").cloned().unwrap_or(Value::Null);
    let state = std::fs::read_to_string(routes.data_dir().join("server-manager-state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);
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
    tofu_core_utils::ops_state::la_observed_restart(
        &accepted,
        &outcome,
        process_boot_ts(),
        process_boot_id(),
        served,
    )
}

/// Apply an observed restart settlement to a stored action record.
fn settle_observed_action(
    routes: &NativeRoutes,
    record: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = record.clone();
    if !action_needs_boot_identity(record) {
        return out;
    }
    if let Value::Object(observed) = observed_delegated_action(routes, record) {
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
            actions.push(settle_observed_action(routes, obj));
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
async fn handle_watchdog_ensure(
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
    if let Err(msg) = parse_json_body(body, headers, false, true, Some(&[])) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
    let location = watchdog_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    if binding.availability != "available" {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "watchdog_unavailable",
            "The watchdog workspace is not provisioned for this router home",
            path,
            request_id,
        ));
    }
    let state = match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(s) => s,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    if state
        .get("review")
        .and_then(|r| r.get("taskId"))
        .is_some_and(|v| !v.is_null())
    {
        return Some(v4_json_response(method, StatusCode::OK, &state, request_id));
    }
    // Install periodic review task natively with `reconcile_enabled = false`.
    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut ensure_payload = Map::new();
    ensure_payload.insert(
        "system_key".to_owned(),
        Value::String(WATCHDOG_SYSTEM_KEY.to_owned()),
    );
    ensure_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
    ensure_payload.insert(
        "name".to_owned(),
        Value::String("Watchdog review".to_owned()),
    );
    ensure_payload.insert(
        "schedule".to_owned(),
        Value::String(WATCHDOG_DEFAULT_SCHEDULE.to_owned()),
    );
    ensure_payload.insert(
        "task_type".to_owned(),
        Value::String(WATCHDOG_TASK_TYPE.to_owned()),
    );
    ensure_payload.insert(
        "command".to_owned(),
        Value::String(
            "Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: the handler builds the health snapshot and wakes the Watchdog when something needs judgment.".to_owned(),
        ),
    );
    ensure_payload.insert(
        "description".to_owned(),
        Value::String(
            "Wakes the Router Watchdog when a lead is stalled or a fault is open.".to_owned(),
        ),
    );
    ensure_payload.insert("enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    if let Err(err) = routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{WATCHDOG_SYSTEM_KEY}:{suffix}")),
        )
        .await
    {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(next_state) => {
            let final_sched = next_state
                .get("review")
                .and_then(|r| r.get("schedule"))
                .and_then(Value::as_str)
                .unwrap_or(WATCHDOG_DEFAULT_SCHEDULE)
                .to_owned();
            let final_enabled = next_state
                .get("review")
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            write_watchdog_heartbeat(routes, owner_id, &final_sched, final_enabled);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &next_state,
                request_id,
            ))
        }
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

fn revoked_delegation_default(owner_id: i64) -> Map<String, Value> {
    let mut m = standing_delegation_grant(owner_id);
    m.insert("state".to_owned(), Value::String("revoked".to_owned()));
    m.insert("revision".to_owned(), Value::from(0));
    m
}

fn delegation_coverage_is_full(rec: &Map<String, Value>) -> bool {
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

#[allow(clippy::too_many_arguments)]
async fn handle_owner_delegation_post(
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

    let update_res = tokio::task::spawn_blocking(move || {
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
    let mut actions: Vec<Map<String, Value>> = Vec::new();
    if let Some(raw_actions) = final_doc.get("delegatedActions").and_then(Value::as_array) {
        for item in raw_actions {
            if let Some(obj) = item.as_object() {
                if obj.get("owner").and_then(is_strict_int) == Some(owner_id) {
                    actions.push(settle_observed_action(routes, obj));
                }
            }
        }
    }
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
        pre_status.push(settle_observed_action(routes, &rec));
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

// ── Wave 5 Router mutations & reads ───────────────────────────────────

fn require_idempotency_key_256(headers: &HeaderMap) -> Result<String, &'static str> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if key.trim().is_empty() || key.chars().count() > 256 {
        return Err("Idempotency-Key is required");
    }
    Ok(key.to_owned())
}

async fn read_watchdog_state_value(
    routes: &NativeRoutes,
    owner_id: i64,
    binding: &CoordinationBinding,
) -> Result<Value, RouteStorageError> {
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = routes.query("scheduler.task.get", task_payload).await?;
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
    Ok(Value::Object(data))
}

fn write_watchdog_heartbeat(routes: &NativeRoutes, owner_id: i64, schedule: &str, enabled: bool) {
    let now_local = local_now();
    let now_secs = (now_millis() as f64) / 1000.0;
    let stale_after = if enabled {
        crate::routes::scheduler::next_cron_run(schedule, now_local).map(|due| {
            (unix_secs_from_civil(&due) + DUE_CLAIM_INTERVAL_SECONDS + REVIEW_MAX_RUNTIME_S) as f64
        })
    } else {
        None
    };
    let record = json!({
        "version": 1,
        "owner": owner_id,
        "at": now_secs,
        "schedule": schedule,
        "enabled": enabled,
        "staleAfter": stale_after,
    });
    let logs_dir = routes.logs_dir();
    let _ = std::fs::create_dir_all(&logs_dir);
    let target = logs_dir.join(format!("watchdog-heartbeat-{owner_id}.json"));
    let suffix = random_hex(6).unwrap_or_else(|_| format!("{}", now_millis()));
    let tmp = logs_dir.join(format!(".watchdog-heartbeat-{owner_id}-{suffix}.json"));
    if let Ok(bytes) = serde_json::to_vec(&record) {
        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &target).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_watchdog_review(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("agents:scheduler") {
        return v4_forbidden(
            method,
            "Missing required scope agents:scheduler",
            path,
            request_id,
        );
    }
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["enabled", "schedule"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(enabled) = parsed.get("enabled").and_then(Value::as_bool) else {
        return v4_bad_request(
            method,
            "Invalid router watchdogReviewRequest (enabled): boolean required",
            path,
            request_id,
        );
    };
    let requested_schedule = match parsed.get("schedule") {
        None => None,
        Some(Value::String(s))
            if (9..=512).contains(&s.chars().count()) && !s.trim().is_empty() =>
        {
            Some(s.trim().to_owned())
        }
        Some(_) => {
            return v4_bad_request(
                method,
                "Invalid router watchdogReviewRequest (schedule): invalid schedule",
                path,
                request_id,
            );
        }
    };

    let location = watchdog_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return v4_bad_request(method, &msg, path, request_id)
        }
        Err(BindingError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, false)
        }
    };
    if binding.availability != "available" {
        return v4_forbidden(
            method,
            "Open the Watchdog before configuring its review",
            path,
            request_id,
        );
    }

    let current_schedule = match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(val) => val
            .get("review")
            .and_then(|r| r.get("schedule"))
            .and_then(Value::as_str)
            .unwrap_or(WATCHDOG_DEFAULT_SCHEDULE)
            .to_owned(),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let schedule = requested_schedule.unwrap_or(current_schedule);
    if schedule.starts_with("once:") {
        return v4_bad_request(
            method,
            "The periodic review takes a recurring cron; re-checks are one-shot",
            path,
            request_id,
        );
    }
    if crate::routes::scheduler::next_cron_run(&schedule, local_now()).is_none() {
        return v4_bad_request(
            method,
            &format!("Cron expression '{schedule}' matches no date in the next year"),
            path,
            request_id,
        );
    }

    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut ensure_payload = Map::new();
    ensure_payload.insert(
        "system_key".to_owned(),
        Value::String(WATCHDOG_SYSTEM_KEY.to_owned()),
    );
    ensure_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
    ensure_payload.insert(
        "name".to_owned(),
        Value::String("Watchdog review".to_owned()),
    );
    ensure_payload.insert("schedule".to_owned(), Value::String(schedule.clone()));
    ensure_payload.insert(
        "task_type".to_owned(),
        Value::String(WATCHDOG_TASK_TYPE.to_owned()),
    );
    ensure_payload.insert(
        "command".to_owned(),
        Value::String(
            "Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: the handler builds the health snapshot and wakes the Watchdog when something needs judgment.".to_owned(),
        ),
    );
    ensure_payload.insert(
        "description".to_owned(),
        Value::String(
            "Wakes the Router Watchdog when a lead is stalled or a fault is open.".to_owned(),
        ),
    );
    ensure_payload.insert("enabled".to_owned(), Value::Bool(enabled));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    if let Err(err) = routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{WATCHDOG_SYSTEM_KEY}:{suffix}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }

    match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(state) => {
            let final_sched = state
                .get("review")
                .and_then(|r| r.get("schedule"))
                .and_then(Value::as_str)
                .unwrap_or(&schedule)
                .to_owned();
            let final_enabled = state
                .get("review")
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(enabled);
            write_watchdog_heartbeat(routes, owner_id, &final_sched, final_enabled);
            v4_json_response(method, StatusCode::OK, &state, request_id)
        }
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_portfolio_review(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("agents:scheduler") {
        return v4_forbidden(
            method,
            "Missing required scope agents:scheduler",
            path,
            request_id,
        );
    }
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["enabled"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(enabled) = parsed.get("enabled").and_then(Value::as_bool) else {
        return v4_bad_request(
            method,
            "Invalid router portfolioReviewRequest (enabled): boolean required",
            path,
            request_id,
        );
    };

    let task_id = format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}");
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let has_task = existing
        .as_object()
        .is_some_and(|o| o.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY));

    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    if !has_task {
        let mut ensure_payload = Map::new();
        ensure_payload.insert(
            "system_key".to_owned(),
            Value::String(PORTFOLIO_SYSTEM_KEY.to_owned()),
        );
        ensure_payload.insert("task_id".to_owned(), Value::String(task_id));
        ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
        ensure_payload.insert(
            "name".to_owned(),
            Value::String("Portfolio review".to_owned()),
        );
        ensure_payload.insert(
            "schedule".to_owned(),
            Value::String(PORTFOLIO_DEFAULT_SCHEDULE.to_owned()),
        );
        ensure_payload.insert(
            "task_type".to_owned(),
            Value::String(PORTFOLIO_TASK_TYPE.to_owned()),
        );
        ensure_payload.insert(
            "command".to_owned(),
            Value::String(
                "Deterministic portfolio review (docs/ROUTER.md R10): closes killed or expired initiatives and starts every opportunity the owner already authorized whose resources are available.".to_owned(),
            ),
        );
        ensure_payload.insert(
            "description".to_owned(),
            Value::String(
                "Reviews the opportunity registry and starts owner-authorized initiatives whose resources are available; no model request. Pausing stops starts, not started work.".to_owned(),
            ),
        );
        ensure_payload.insert("enabled".to_owned(), Value::Bool(enabled));
        ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
        ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
        ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
        ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
        ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
        ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
        ensure_payload.insert("tools_config".to_owned(), json!({}));
        ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
        if let Err(err) = routes
            .command(
                "scheduler.task.ensure",
                ensure_payload,
                Some(format!("scheduler.ensure:{PORTFOLIO_SYSTEM_KEY}:{suffix}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    } else {
        let mut upd = Map::new();
        upd.insert("task_id".to_owned(), Value::String(task_id.clone()));
        upd.insert("user_id".to_owned(), Value::from(owner_id));
        upd.insert("enabled".to_owned(), Value::Bool(enabled));
        upd.insert("updated_at".to_owned(), Value::String(now_iso));
        if let Err(err) = routes
            .command(
                "scheduler.task.update",
                upd,
                Some(format!("scheduler.update:{task_id}:{suffix}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    }

    match build_portfolio_state(routes, owner_id).await {
        Ok(state) => v4_json_response(method, StatusCode::OK, &state, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_set_session_model(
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

#[allow(clippy::too_many_arguments)]
async fn project_execution_health(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
) -> Option<Value> {
    use tofu_contracts::generated_api_v1::{ConversationSyncV3TurnStatus, TypedErrorEnvelopeKind};

    let identity = Map::from_iter([
        ("user_id".to_owned(), json!(owner)),
        ("conversation_id".to_owned(), json!(conversation)),
    ]);
    let page = routes
        .query("turn.timing_trace.list", identity.clone())
        .await
        .ok()?;
    let has_more = page["has_more"].as_bool()?;
    for row in page["records"].as_array()? {
        let turn_id = row["turn_id"].as_str()?;
        let attempt_id = row["attempt_id"].as_str()?;
        let mut request = identity.clone();
        request.insert("turn_id".to_owned(), json!(turn_id));
        request.insert("include_projection".to_owned(), json!(false));
        let turn = routes.query("turn.get", request).await.ok()?;
        if turn["turnId"].as_str() != Some(turn_id)
            || turn["conversationId"].as_str() != Some(conversation)
        {
            return None;
        }
        if turn["laneId"].as_str()? != "main"
            || turn["currentAttemptId"].as_str() != Some(attempt_id)
        {
            continue;
        }
        let status =
            serde_json::from_value::<ConversationSyncV3TurnStatus>(turn["status"].clone()).ok()?;
        let cause =
            serde_json::from_value::<TypedErrorEnvelopeKind>(turn["settlement"]["cause"].clone())
                .ok();
        let authority_withdrawn = matches!(
            cause,
            Some(
                TypedErrorEnvelopeKind::DispatchAuthorityLost
                    | TypedErrorEnvelopeKind::DispatchGrantRevoked
            )
        );
        return Some(json!({
            "state":"observed","turnId":turn_id,"status":status,"authorityWithdrawn":authority_withdrawn,
        }));
    }
    (!has_more).then(|| json!({"state":"no_bound_attempt"}))
}

async fn coordination_binding_page(
    routes: &NativeRoutes,
    owner: i64,
    after_key: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let query = Map::from_iter([
        ("namespace".into(), json!(COORDINATION_BINDING_NAMESPACE)),
        ("prefix".into(), json!(prefix)),
        ("after_key".into(), json!(after_key)),
        ("limit".into(), json!(PAGE_ROWS + 1)),
        ("user_id".into(), json!(owner)),
    ]);
    let records = routes.query("record.list", query).await?;
    let invalid_page = || {
        RouteStorageError::new(
            "database_integrity",
            "Invalid coordination binding page",
            false,
            None,
            None,
        )
    };
    let Value::Array(rows) = records else {
        return Err(invalid_page());
    };
    if rows.len() > PAGE_ROWS + 1 {
        return Err(invalid_page());
    }
    let mut previous = after_key;
    for row in &rows {
        let key = row["key"].as_str().ok_or_else(invalid_page)?;
        if key <= previous
            || !key.starts_with(&prefix)
            || row["value"]["user_id"].as_i64() != Some(owner)
            || row["value"]["projectPath"].as_str().is_none()
        {
            return Err(invalid_page());
        }
        previous = key;
    }
    Ok(rows)
}

async fn handle_router_projects(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(resp) => return Some(resp),
    };
    let Some(owner_id) = require_owner_id(Some(auth)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = match parse_unique_query(query, &["cursor"], "routerProjectsQuery") {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let cursor = match params.get("cursor") {
        None => "",
        Some(c) if (1..=4096).contains(&c.chars().count()) => c.as_str(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router routerProjectsQuery (cursor)",
                path,
                request_id,
            ));
        }
    };

    let prefix = format!("{owner_id}:");
    let after_key = if cursor.is_empty() {
        String::new()
    } else {
        format!("{prefix}{cursor}")
    };
    let rows = match coordination_binding_page(routes, owner_id, &after_key).await {
        Ok(rows) => rows,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let home = router_home_location(routes, owner_id);
    let watchdog = watchdog_location(routes, owner_id);
    let visible = &rows[..rows.len().min(PAGE_ROWS)];
    let mut projects = Vec::new();
    for row in visible {
        let proj_path = row["value"]["projectPath"]
            .as_str()
            .expect("validated binding path");
        let norm = normalize_project_path(proj_path);
        if norm != home && norm != watchdog {
            let binding = match read_coordination_binding(routes, owner_id, &norm).await {
                Ok(binding) => binding,
                Err(BindingError::Storage(error)) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
                Err(BindingError::BadRequest(error)) => {
                    return Some(v4_bad_request(method, &error, path, request_id))
                }
            };
            let follow_up =
                crate::project_dispatch_service::office_project_follow_up(routes, owner_id, &norm)
                    .await;
            let mut project = json!({
                "projectPath": binding.project_path,
                "coordinatorConversationId": binding.conversation_id,
                "bindingRevision": binding.revision,
                "availability": binding.availability,
            });
            if binding.availability == "available" {
                project["executionHealth"] =
                    project_execution_health(routes, owner_id, &binding.conversation_id)
                        .await
                        .unwrap_or_else(|| json!({"state":"unknown"}));
                match super::projects::coordinator_report_summary(routes, owner_id, &binding).await
                {
                    Ok(report) => project["lastReport"] = report,
                    Err(_) => {
                        project["activityError"] = json!("The Coordinator report could not be read")
                    }
                }
                match super::projects::coordinator_progress_summary(routes, owner_id, &binding)
                    .await
                {
                    Ok(Some(summary)) => project
                        .as_object_mut()
                        .expect("project object")
                        .extend(summary),
                    Ok(None) => {}
                    Err(_) => {
                        project["activityError"] =
                            json!("The Coordinator progress could not be read")
                    }
                }
                match super::project_workspace::read_router_worker_summary(routes, auth, &binding)
                    .await
                {
                    Ok(summary) => project
                        .as_object_mut()
                        .expect("project object")
                        .extend(summary),
                    Err(_) => {
                        project["activityError"] =
                            json!("The Coordinator Worker history could not be read")
                    }
                }
            }
            match follow_up {
                Ok(state) => project["followUpState"] = state,
                Err(error) => project["activityError"] = json!(error.message()),
            }
            projects.push(project);
        }
    }

    let next_cursor: Value = if rows.len() > PAGE_ROWS {
        rows[PAGE_ROWS - 1]
            .get("key")
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "projects": projects,
            "nextCursor": next_cursor,
        }),
        request_id,
    ))
}

fn question_confirm_refusal(value: &Map<String, Value>, guidance_id: &str) -> Option<String> {
    if json_truthy(value.get("defaultAcceptedAt")) {
        return None;
    }
    if json_truthy(value.get("blocking")) {
        return Some(format!(
            "{guidance_id} is blocking: the lead waits for an answer, not a default"
        ));
    }
    if json_truthy(value.get("answeredAt")) {
        return Some(format!(
            "{guidance_id} is already answered in the question index; index status alone is not evidence of an explicit owner choice or approval"
        ));
    }
    if json_truthy(value.get("withdrawnAt")) {
        let reason = value
            .get("withdrawnReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("settled");
        return Some(format!("{guidance_id} was withdrawn by its lead: {reason}"));
    }
    None
}

async fn question_record_cas(
    routes: &NativeRoutes,
    key: &str,
    mut value: Map<String, Value>,
    mut version: i64,
    mut transform: impl FnMut(&Map<String, Value>) -> Option<Map<String, Value>>,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    loop {
        let Some(updated) = transform(&value) else {
            return Ok(Some((value, version)));
        };
        let canonical = serde_json::to_string(&sort_json_value(&Value::Object(updated.clone())))
            .unwrap_or_default();
        let digest = &sha256_hex(canonical.as_bytes())[..16];
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(QUESTIONS_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.to_owned()));
        put_payload.insert("value".to_owned(), Value::Object(updated.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cmd_id = format!("owner-question:{key}:{version}:{digest}");
        match routes
            .command("record.put", put_payload, Some(cmd_id))
            .await
        {
            Ok(stored) => {
                if let Some(new_ver) = stored.get("version").and_then(is_strict_int) {
                    return Ok(Some((updated, new_ver)));
                }
            }
            Err(err) if err.code == "database_conflict" => {}
            Err(err) => return Err(err),
        }
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(QUESTIONS_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.to_owned()));
        let current = routes.query("record.get", get_payload).await?;
        let Some(obj) = current.as_object() else {
            return Ok(None);
        };
        let (Some(v), Some(ver)) = (
            obj.get("value").and_then(Value::as_object).cloned(),
            obj.get("version").and_then(is_strict_int),
        ) else {
            return Ok(None);
        };
        value = v;
        version = ver;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_confirm_default(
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
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["coordinatorId", "guidanceId"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let (Some(coordinator_id), Some(guidance_id)) = (
        parsed
            .get("coordinatorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
        parsed
            .get("guidanceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
    ) else {
        return v4_bad_request(
            method,
            "Invalid router ownerQuestionConfirmRequest",
            path,
            request_id,
        );
    };

    let key = format!("{owner_id}:{coordinator_id}:{guidance_id}");
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(QUESTIONS_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));
    let current = match routes.query("record.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(row_obj) = current.as_object() else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is not an owner question of {coordinator_id}"),
            path,
            request_id,
        );
    };
    let (Some(row_val), Some(row_ver)) = (
        row_obj.get("value").and_then(Value::as_object).cloned(),
        row_obj.get("version").and_then(is_strict_int),
    ) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is not an owner question of {coordinator_id}"),
            path,
            request_id,
        );
    };

    if let Some(reason) = question_confirm_refusal(&row_val, guidance_id) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &reason,
            path,
            request_id,
        );
    }

    let turn_id = row_val
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !json_truthy(row_val.get("defaultAcceptedAt")) && !turn_id.is_empty() {
        let mut t_payload = Map::new();
        t_payload.insert(
            "conversation_id".to_owned(),
            Value::String(coordinator_id.to_owned()),
        );
        t_payload.insert("turn_id".to_owned(), Value::String(turn_id.clone()));
        t_payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Ok(Value::Object(turn_obj)) = routes.query("turn.get", t_payload).await {
            let card_answered = turn_obj
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|p| p.get("toolRounds"))
                .and_then(Value::as_array)
                .is_some_and(|rounds| {
                    rounds.iter().any(|r| {
                        r.as_object().is_some_and(|ro| {
                            ro.get("guidanceId").and_then(Value::as_str) == Some(guidance_id)
                                && (json_truthy(ro.get("guidanceResponse"))
                                    || json_truthy(ro.get("guidanceSuperseded")))
                        })
                    })
                });
            if card_answered {
                let ans_ordinal = turn_obj.get("ordinal").and_then(is_strict_int);
                let now_ans = now_millis();
                let _ = question_record_cas(routes, &key, row_val.clone(), row_ver, |val| {
                    if json_truthy(val.get("answeredAt")) {
                        return None;
                    }
                    let mut next = val.clone();
                    next.insert("answeredAt".to_owned(), Value::from(now_ans));
                    if let Some(ord) = ans_ordinal {
                        next.insert("answeredOrdinal".to_owned(), Value::from(ord));
                    }
                    Some(next)
                })
                .await;
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "owner_question_not_confirmable",
                    &format!("{guidance_id} is already answered on its card (response or supersession); inspect the card for decision evidence"),
                    path,
                    request_id,
                );
            }
        }
    }

    let at = now_millis();
    let stored = match question_record_cas(routes, &key, row_val, row_ver, |val| {
        if json_truthy(val.get("answeredAt")) || json_truthy(val.get("withdrawnAt")) {
            return None;
        }
        let mut next = val.clone();
        next.insert("answeredAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedBy".to_owned(), Value::from(owner_id));
        Some(next)
    })
    .await
    {
        Ok(Some((v, _))) => v,
        Ok(None) => {
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "owner_question_not_confirmable",
                &format!("{guidance_id} is not an owner question of {coordinator_id}"),
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    if let Some(reason) = question_confirm_refusal(&stored, guidance_id) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &reason,
            path,
            request_id,
        );
    }
    let Some(accepted_at) = stored.get("defaultAcceptedAt").and_then(is_strict_int) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is already answered; that answer stands"),
            path,
            request_id,
        );
    };
    let accepted_by = stored
        .get("defaultAcceptedBy")
        .and_then(is_strict_int)
        .unwrap_or(owner_id);

    // Stamp `guidanceDefaultAccepted` on the question's card if the turn is settled.
    let mark = json!({"at": accepted_at, "by": accepted_by});
    let mut card_status = "unmarked";
    let stored_turn_id = stored
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or(&turn_id);
    if !stored_turn_id.is_empty() {
        for _ in 0..8 {
            let mut t_payload = Map::new();
            t_payload.insert(
                "conversation_id".to_owned(),
                Value::String(coordinator_id.to_owned()),
            );
            t_payload.insert(
                "turn_id".to_owned(),
                Value::String(stored_turn_id.to_owned()),
            );
            t_payload.insert("user_id".to_owned(), Value::from(owner_id));
            let Ok(Value::Object(turn_obj)) = routes.query("turn.get", t_payload).await else {
                break;
            };
            let st = turn_obj.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(st, "pending" | "running" | "queued" | "streaming") {
                break;
            }
            let mut proj = turn_obj
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut rounds = proj
                .get("toolRounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut found_idx = None;
            let mut already_marked = false;
            let mut answered = false;
            for (idx, r) in rounds.iter().enumerate() {
                if let Some(ro) = r.as_object() {
                    if ro.get("guidanceId").and_then(Value::as_str) == Some(guidance_id) {
                        found_idx = Some(idx);
                        if json_truthy(ro.get("guidanceResponse"))
                            || json_truthy(ro.get("guidanceSuperseded"))
                        {
                            answered = true;
                        }
                        if json_truthy(ro.get("guidanceDefaultAccepted")) {
                            already_marked = true;
                        }
                        break;
                    }
                }
            }
            let Some(idx) = found_idx else {
                break;
            };
            if answered {
                break;
            }
            if already_marked {
                card_status = "card";
                break;
            }
            if let Some(ro) = rounds[idx].as_object_mut() {
                ro.insert("guidanceDefaultAccepted".to_owned(), mark.clone());
            }
            proj.insert("toolRounds".to_owned(), Value::Array(rounds));
            let expected_rev = turn_obj
                .get("projectionRevision")
                .and_then(is_strict_int)
                .unwrap_or(0);
            let mut upd_payload = Map::new();
            upd_payload.insert(
                "conversation_id".to_owned(),
                Value::String(coordinator_id.to_owned()),
            );
            upd_payload.insert("user_id".to_owned(), Value::from(owner_id));
            upd_payload.insert(
                "turn_id".to_owned(),
                Value::String(stored_turn_id.to_owned()),
            );
            upd_payload.insert("projection".to_owned(), Value::Object(proj));
            upd_payload.insert(
                "expected_projection_revision".to_owned(),
                Value::from(expected_rev),
            );
            upd_payload.insert("preserve_activity".to_owned(), Value::Bool(false));
            let cmd_id = format!("turn-projection:{stored_turn_id}:{expected_rev}");
            match routes
                .command("turn.projection.update", upd_payload, Some(cmd_id))
                .await
            {
                Ok(_) => {
                    card_status = "card";
                    break;
                }
                Err(err) if err.code == "turn_in_progress" => break,
                Err(err)
                    if err.code == "turn_projection_stale" || err.code == "database_conflict" =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    if let Some(project_path) = stored.get("projectPath").and_then(Value::as_str) {
        routes.notify_project_push(
            owner_id,
            project_path,
            &json!({
                "projectKey": normalize_project_path(project_path),
                "kind": "owner_question",
                "conversationId": coordinator_id,
            }),
        );
    }

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "coordinatorId": coordinator_id,
            "guidanceId": guidance_id,
            "defaultAcceptedAt": accepted_at,
            "defaultAcceptedBy": accepted_by,
            "card": card_status,
        }),
        request_id,
    )
}

fn router_provisioning_unavailable(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "router_provisioning_unavailable",
        "Router provisioning needs the native project coordinator runtime",
        path,
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_router_ensure(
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
    if let Err(msg) = parse_json_body(body, headers, false, true, Some(&[])) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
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
    if binding.availability != "available" {
        return Some(router_provisioning_unavailable(method, path, request_id));
    }
    let wd_loc = watchdog_location(routes, owner_id);
    let wd_binding = match read_coordination_binding(routes, owner_id, &wd_loc).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    if wd_binding.availability != "available" {
        return Some(router_provisioning_unavailable(method, path, request_id));
    }
    Some(handle_router_state(routes, &Method::GET, path, headers, principal, request_id).await)
}

async fn handle_router_office(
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
    let snapshot = match routes.office_reports.snapshot(routes, owner_id).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    Some(v4_conditional_read_response(
        method, headers, &snapshot, request_id,
    ))
}

struct OfficeFactGroup {
    facts: BTreeMap<String, Value>,
    coverage: &'static str,
}

impl OfficeFactGroup {
    fn record(&mut self, operation: &str, payload: &Value) -> Option<String> {
        let fact = tofu_channels_router::router::dispatch(operation, payload)
            .ok()
            .and_then(|wire| wire.get("fact").cloned());
        if let Some((key, fact)) = fact.and_then(|fact| {
            fact["key"]
                .as_str()
                .map(str::to_owned)
                .map(|key| (key, fact))
        }) {
            self.facts.insert(key.clone(), fact);
            Some(key)
        } else {
            self.coverage = "unavailable";
            None
        }
    }
}

struct OfficeProjection {
    reports: OfficeFactGroup,
    boards: OfficeFactGroup,
    board_bindings: BTreeMap<String, i64>,
    coordinator_convs: std::collections::BTreeSet<String>,
}

async fn read_office_facts(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<OfficeProjection, RouteStorageError> {
    let watchdog = watchdog_location(routes, owner_id);
    let mut reports = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "unsupported",
    };
    let mut boards = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut board_bindings = BTreeMap::new();
    let mut coordinator_convs = std::collections::BTreeSet::new();
    let mut after_key = String::new();
    loop {
        let rows = coordination_binding_page(routes, owner_id, &after_key).await?;
        for row in rows.iter().take(PAGE_ROWS) {
            let project = row["value"]["projectPath"]
                .as_str()
                .expect("validated binding path");
            let project = normalize_project_path(project);
            if project == watchdog {
                if let Some(conv_id) = row["value"]["conversationId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    coordinator_convs.insert(conv_id.to_owned());
                }
                continue;
            }
            // Reuse the binding row already returned by `coordination_binding_page`
            // instead of issuing a redundant `record.get` per project.
            let binding =
                match resolve_coordination_binding_row(routes, owner_id, project, row).await {
                    Ok(binding) if binding.availability == "available" => binding,
                    Ok(binding) => {
                        if !binding.conversation_id.is_empty() {
                            coordinator_convs.insert(binding.conversation_id);
                        }
                        continue;
                    }
                    Err(_) => {
                        reports.coverage = "unavailable";
                        boards.coverage = "unavailable";
                        continue;
                    }
                };
            coordinator_convs.insert(binding.conversation_id.clone());
            let lead = json!({"conversationId":binding.conversation_id,"projectPath":binding.project_path});
            let (head_res, report_res) = tokio::join!(
                super::projects::read_progress_head(
                    routes,
                    owner_id,
                    &binding.project_path,
                    &binding.conversation_id,
                    binding.revision,
                ),
                super::projects::coordinator_report_metadata(routes, owner_id, &binding),
            );
            match head_res {
                Ok(Some(head)) => {
                    let revision = head
                        .get("board")
                        .and_then(|board| board["revision"].as_u64());
                    if let Some(revision) = revision.filter(|revision| *revision > 0) {
                        let wire = json!({"lead":lead,"revision":revision});
                        if let Some(key) = boards.record("office_facts.board_fact", &wire) {
                            board_bindings.insert(key, binding.revision);
                        }
                    } else {
                        boards.coverage = "unavailable";
                    }
                }
                Ok(None) => {}
                Err(_) => boards.coverage = "unavailable",
            }
            match report_res {
                Ok(report) if !report["latest"].is_null() => {
                    let mut pointer = report["latest"].clone();
                    pointer["unread"] = report["unread"].clone();
                    reports.record(
                        "office_facts.report_fact",
                        &json!({"lead":lead,"pointer":pointer}),
                    );
                }
                Ok(_) => {}
                Err(_) => reports.coverage = "unavailable",
            }
        }
        if rows.len() <= PAGE_ROWS {
            break;
        }
        after_key = rows[PAGE_ROWS - 1]["key"]
            .as_str()
            .expect("validated binding key")
            .to_owned();
    }
    Ok(OfficeProjection {
        reports,
        boards,
        board_bindings,
        coordinator_convs,
    })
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
