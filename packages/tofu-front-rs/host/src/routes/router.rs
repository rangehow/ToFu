//! Native Rust handlers for API v4 Global Router read & mutation routes:
//! - `GET` / `HEAD` `/api/v4/router`
//! - `POST` `/api/v4/router` (idempotent router home, Watchdog & scheduler provisioning)
//! - `GET` / `HEAD` `/api/v4/router/worker-model`
//! - `POST` `/api/v4/router/worker-model`
//! - `POST` `/api/v4/router/session-model`
//! - `GET` / `HEAD` `/api/v4/router/office` (full Office facts projection)
//! - `GET` / `HEAD` `/api/v4/router/instructions`
//! - `POST` `/api/v4/router/instructions/cancel`
//! - `POST` `/api/v4/router/instructions/pause`
//! - `POST` `/api/v4/router/instructions/resume`
//! - `GET` / `HEAD` `/api/v4/router/watchdog`
//! - `POST` `/api/v4/router/watchdog` (idempotent Watchdog & review task provisioning)
//! - `POST` `/api/v4/router/watchdog/review`
//! - `GET` / `HEAD` `/api/v4/router/portfolio`
//! - `POST` `/api/v4/router/portfolio/review`
//! - `GET` / `HEAD` `/api/v4/router/projects` (owned binding pages and execution health)
//! - `POST` `/api/v4/router/questions/confirm-default`
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation`
//! - `POST` `/api/v4/router/owner-delegation`
//! - `GET` / `HEAD` `/api/v4/router/owner-delegation/history`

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
use futures_util::future::join_all;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::Path;
use std::sync::OnceLock;

pub(in crate::routes) mod office_payroll;
mod office_reports;
pub(super) use office_payroll::OfficePayrollCache;
pub(super) use office_reports::OfficeReports;

const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
const APPLICATION_NAMESPACE: &str = "router.instruction.application.v1";
const PORTFOLIO_OPPORTUNITY_NAMESPACE: &str = "router.portfolio.opportunity.v1";
const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";
const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";
const WATCHDOG_OPEN_SIGNALS_NAMESPACE: &str = "router.watchdog.open.v1";
const WORKER_ASSIGNMENT_NAMESPACE: &str = "project.worker.assignment.v1";
const DISPATCH_CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v1";
const DISPATCH_LEGACY_NAMESPACE: &str = "project.dispatch.v1";
const PROVISION_SETTING: &str = "_coordinatorProvision";
const PROVISION_CAS_ATTEMPTS: usize = 8;
const DISPATCH_INDEX_PAGE_ROWS: usize = 64;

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
    OfficePayroll,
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
        "/api/v4/router/office/payroll" => Some(RouterRoute::OfficePayroll),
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
        RouterRoute::OfficePayroll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                office_payroll::handle_router_office_payroll(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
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

pub(crate) fn watchdog_home_location(routes: &NativeRoutes, owner_id: i64) -> String {
    watchdog_location(routes, owner_id)
}

/// Throwaway probe / live-e2e test conversations should never pollute Office
/// alarms or wake the Watchdog LLM.
pub(crate) fn is_ephemeral_probe_conv_id(conv_id: &str) -> bool {
    let cid = conv_id.trim();
    cid.starts_with("live-e2e-")
        || cid.starts_with("probe-")
        || cid.starts_with("ag-auto-")
        || cid.starts_with("ag-live-")
        || cid.starts_with("ag-prev-")
        || cid.starts_with("codex-live-verify-")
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
                "assign": true,
                "sendMessage": true,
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
            json!({"assign": true, "sendMessage": true, "steerSubagent": true}),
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

struct ParsedBindingRow {
    project_path: String,
    conversation_id: String,
    revision: i64,
}

fn parse_coordination_binding_row(
    owner_id: i64,
    norm: String,
    row: &Value,
) -> Result<Option<ParsedBindingRow>, BindingError> {
    if row.is_null() {
        return Ok(None);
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
    Ok(Some(ParsedBindingRow {
        project_path: norm,
        conversation_id: conv_id,
        revision,
    }))
}

fn finalize_coordination_binding(parsed: ParsedBindingRow, conv: &Value) -> CoordinationBinding {
    let ParsedBindingRow {
        project_path: norm,
        conversation_id: conv_id,
        revision,
    } = parsed;
    if conv_id.is_empty() {
        return CoordinationBinding {
            project_path: norm,
            conversation_id: String::new(),
            revision,
            availability: "unbound",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        };
    }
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
        return CoordinationBinding {
            project_path: norm,
            conversation_id: conv_id,
            revision,
            availability: "unavailable",
            worker_model: String::new(),
            fast_worker_model: String::new(),
            reviewer_model: String::new(),
            worker_thinking_depth: String::new(),
        };
    }
    let settings = settings_opt.unwrap();
    let get_str = |k: &str| {
        settings
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    CoordinationBinding {
        project_path: norm,
        conversation_id: conv_id,
        revision,
        availability: "available",
        worker_model: get_str("workerModel"),
        fast_worker_model: get_str("fastWorkerModel"),
        reviewer_model: get_str("reviewerModel"),
        worker_thinking_depth: get_str("workerThinkingDepth"),
    }
}

async fn resolve_coordination_binding_row(
    routes: &NativeRoutes,
    owner_id: i64,
    norm: String,
    row: &Value,
) -> Result<CoordinationBinding, BindingError> {
    let Some(parsed) = parse_coordination_binding_row(owner_id, norm.clone(), row)? else {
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
    };
    if parsed.conversation_id.is_empty() {
        return Ok(finalize_coordination_binding(parsed, &Value::Null));
    }

    let mut conv_payload = Map::new();
    conv_payload.insert(
        "conv_id".to_owned(),
        Value::String(parsed.conversation_id.clone()),
    );
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv = routes
        .query("conversation.get", conv_payload)
        .await
        .map_err(BindingError::Storage)?;
    Ok(finalize_coordination_binding(parsed, &conv))
}

/// Resolve a batch of validated coordination binding rows using a single
/// pipelined `conversation.get` round trip.
async fn resolve_coordination_binding_rows_batch(
    routes: &NativeRoutes,
    owner_id: i64,
    items: Vec<(String, &Value)>,
) -> Vec<Result<CoordinationBinding, BindingError>> {
    enum Pending {
        Ready(Result<CoordinationBinding, BindingError>),
        NeedConv(ParsedBindingRow),
    }
    let mut pending = Vec::with_capacity(items.len());
    let mut conv_payloads = Vec::new();
    for (norm, row) in items {
        match parse_coordination_binding_row(owner_id, norm.clone(), row) {
            Ok(None) => pending.push(Pending::Ready(Ok(CoordinationBinding {
                project_path: norm,
                conversation_id: String::new(),
                revision: 0,
                availability: "unbound",
                worker_model: String::new(),
                fast_worker_model: String::new(),
                reviewer_model: String::new(),
                worker_thinking_depth: String::new(),
            }))),
            Ok(Some(parsed)) if parsed.conversation_id.is_empty() => {
                pending.push(Pending::Ready(Ok(finalize_coordination_binding(
                    parsed,
                    &Value::Null,
                ))));
            }
            Ok(Some(parsed)) => {
                let mut conv_payload = Map::new();
                conv_payload.insert(
                    "conv_id".to_owned(),
                    Value::String(parsed.conversation_id.clone()),
                );
                conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
                conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
                conv_payloads.push(conv_payload);
                pending.push(Pending::NeedConv(parsed));
            }
            Err(err) => pending.push(Pending::Ready(Err(err))),
        }
    }
    let conv_res = if conv_payloads.is_empty() {
        Ok(Vec::new())
    } else {
        routes.query_many("conversation.get", conv_payloads).await
    };
    let mut conv_iter = match conv_res {
        Ok(convs) => Ok(convs.into_iter()),
        Err(err) => Err(err),
    };
    pending
        .into_iter()
        .map(|slot| match slot {
            Pending::Ready(res) => res,
            Pending::NeedConv(parsed) => match &mut conv_iter {
                Ok(iter) => {
                    let conv = iter.next().unwrap_or(Value::Null);
                    Ok(finalize_coordination_binding(parsed, &conv))
                }
                Err(err) => Err(BindingError::Storage(err.clone())),
            },
        })
        .collect()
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

const WORKER_THINKING_DEPTHS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];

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

    // Counts use open_items + first_page_closed (mirrors packages/tofu-front-rs/host/src/routes).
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

fn read_approvals_doc_in(data_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = data_dir.join("lifecycle_approvals.json");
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

async fn read_approvals_doc_async(routes: &NativeRoutes) -> Result<Map<String, Value>, String> {
    let data_dir = routes.data_dir();
    crate::spawn_blocking(move || read_approvals_doc_in(&data_dir))
        .await
        .unwrap_or_else(|_| Err("The approval store could not be read; nothing ran".to_owned()))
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
    crate::process_boot_id()
}

fn read_manager_state_in(data_dir: &Path) -> Value {
    std::fs::read_to_string(data_dir.join("server-manager-state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null)
}

/// Project the persisted manager restart outcome for a `restarting` action.
/// The manager's state file is the sole authority for restart settlement; the
/// current process generation proves a completed handover.
fn observed_delegated_action_from_state(state: &Value, record: &Map<String, Value>) -> Value {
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

fn valid_restart_timestamp(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if val.is_boolean() {
        return None;
    }
    let f = val.as_f64()?;
    f.is_finite().then_some(f)
}

fn observed_restart_outcome(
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
fn settle_observed_action_with_state(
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

async fn settle_owner_delegated_actions(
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
    let (_, wd_location) = match provision_router_home_fs(routes, owner_id).await {
        Ok(paths) => paths,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &detail,
                path,
                request_id,
            ));
        }
    };
    let binding = match ensure_coordinator_binding(
        routes,
        owner_id,
        &wd_location,
        CoordinatorRoleKind::Watchdog,
    )
    .await
    {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    if let Err(err) = ensure_default_watchdog_review_task(routes, owner_id).await {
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
            write_watchdog_heartbeat_async(routes, owner_id, &final_sched, final_enabled).await;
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

    let data_dir = routes.data_dir();
    let loaded = crate::spawn_blocking(move || {
        let doc = read_approvals_doc_in(&data_dir)?;
        let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
        let mut unnamed: Vec<Map<String, Value>> = Vec::new();
        let history_path = data_dir.join("lifecycle_approvals.delegated-history.jsonl");
        match std::fs::read_to_string(&history_path) {
            Ok(text) => {
                for (idx, raw_line) in text.lines().enumerate() {
                    let line = raw_line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
                        return Err(format!(
                            "Delegated action history line {} is unreadable",
                            idx + 1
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
                return Err("The approval store could not be read; nothing ran".to_owned());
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

        let all_records: Vec<Map<String, Value>> = by_id.into_values().chain(unnamed).collect();
        let manager_state = all_records
            .iter()
            .any(action_needs_boot_identity)
            .then(|| read_manager_state_in(&data_dir));
        Ok::<(Vec<Map<String, Value>>, Option<Value>), String>((all_records, manager_state))
    })
    .await
    .unwrap_or_else(|_| Err("The approval store could not be read; nothing ran".to_owned()));

    let (all_records, manager_state) = match loaded {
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

    let mut pre_status: Vec<Map<String, Value>> = Vec::new();
    for rec in all_records {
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
        pre_status.push(settle_observed_action_with_state(
            manager_state.as_ref(),
            &rec,
        ));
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

fn write_watchdog_heartbeat_in_dir(
    logs_dir: std::path::PathBuf,
    owner_id: i64,
    schedule: String,
    enabled: bool,
) {
    let now_local = local_now();
    let now_secs = (now_millis() as f64) / 1000.0;
    let stale_after = if enabled {
        crate::routes::scheduler::next_cron_run(&schedule, now_local).map(|due| {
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

async fn write_watchdog_heartbeat_async(
    routes: &NativeRoutes,
    owner_id: i64,
    schedule: &str,
    enabled: bool,
) {
    let logs_dir = routes.logs_dir();
    let schedule = schedule.to_owned();
    let _ = crate::spawn_blocking(move || {
        write_watchdog_heartbeat_in_dir(logs_dir, owner_id, schedule, enabled);
    })
    .await;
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
            write_watchdog_heartbeat_async(routes, owner_id, &final_sched, final_enabled).await;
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
    use tofu_api_contracts::generated_api_v1::{
        ConversationSyncV3TurnStatus, TypedErrorEnvelopeKind,
    };

    let identity = Map::from_iter([
        ("user_id".to_owned(), json!(owner)),
        ("conversation_id".to_owned(), json!(conversation)),
    ]);
    let page = routes
        .query("turn.timing_trace.list", identity.clone())
        .await
        .ok()?;
    let has_more = page["has_more"].as_bool()?;
    let records = page["records"].as_array()?;
    let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(records.len());
    let mut payloads: Vec<Map<String, Value>> = Vec::with_capacity(records.len());
    let mut had_malformed = false;
    for row in records {
        let Some(turn_id) = row["turn_id"].as_str() else {
            had_malformed = true;
            break;
        };
        let Some(attempt_id) = row["attempt_id"].as_str() else {
            had_malformed = true;
            break;
        };
        let mut request = identity.clone();
        request.insert("turn_id".to_owned(), json!(turn_id));
        request.insert("include_projection".to_owned(), json!(false));
        pairs.push((turn_id, attempt_id));
        payloads.push(request);
    }
    if !payloads.is_empty() {
        let turns = routes.query_many("turn.get", payloads).await.ok()?;
        for ((turn_id, attempt_id), turn) in pairs.into_iter().zip(turns) {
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
                serde_json::from_value::<ConversationSyncV3TurnStatus>(turn["status"].clone())
                    .ok()?;
            let cause = serde_json::from_value::<TypedErrorEnvelopeKind>(
                turn["settlement"]["cause"].clone(),
            )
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
    }
    if had_malformed {
        return None;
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
    let mut visible_items: Vec<(String, &Value)> = Vec::new();
    for row in visible {
        let proj_path = row["value"]["projectPath"]
            .as_str()
            .expect("validated binding path");
        let norm = normalize_project_path(proj_path);
        if norm != home && norm != watchdog {
            visible_items.push((norm, row));
        }
    }
    let resolved_bindings =
        resolve_coordination_binding_rows_batch(routes, owner_id, visible_items).await;
    let mut bindings = Vec::with_capacity(resolved_bindings.len());
    for res in resolved_bindings {
        match res {
            Ok(binding) => bindings.push(binding),
            Err(BindingError::Storage(error)) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false))
            }
            Err(BindingError::BadRequest(error)) => {
                return Some(v4_bad_request(method, &error, path, request_id))
            }
        }
    }
    let projects: Vec<Value> = join_all(bindings.into_iter().map(|binding| async move {
        let norm = binding.project_path.clone();
        let is_available = binding.availability == "available";
        let (follow_up, health_opt, report_opt, progress_opt, worker_opt) = tokio::join!(
            crate::project_dispatch_service::office_project_follow_up(routes, owner_id, &norm),
            async {
                if is_available {
                    Some(
                        project_execution_health(routes, owner_id, &binding.conversation_id)
                            .await
                            .unwrap_or_else(|| json!({"state":"unknown"})),
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        super::projects::coordinator_report_summary(routes, owner_id, &binding)
                            .await,
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        super::projects::coordinator_progress_summary(routes, owner_id, &binding)
                            .await,
                    )
                } else {
                    None
                }
            },
            async {
                if is_available {
                    Some(
                        super::project_workspace::read_router_worker_summary(
                            routes, auth, &binding,
                        )
                        .await,
                    )
                } else {
                    None
                }
            },
        );
        let mut project = json!({
            "projectPath": binding.project_path,
            "coordinatorConversationId": binding.conversation_id,
            "bindingRevision": binding.revision,
            "availability": binding.availability,
        });
        if is_available {
            if let Some(health) = health_opt {
                project["executionHealth"] = health;
            }
            match report_opt.expect("available report summary") {
                Ok(report) => project["lastReport"] = report,
                Err(_) => {
                    project["activityError"] = json!("The Coordinator report could not be read")
                }
            }
            match progress_opt.expect("available progress summary") {
                Ok(Some(summary)) => project
                    .as_object_mut()
                    .expect("project object")
                    .extend(summary),
                Ok(None) => {}
                Err(_) => {
                    project["activityError"] = json!("The Coordinator progress could not be read")
                }
            }
            match worker_opt.expect("available worker summary") {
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
        project
    }))
    .await;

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
                "type": "project_brain_changed",
                "projectSequence": now_millis(),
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

const ROUTER_HOME_AGENTS_MD: &str = "# Global Router home\n\n\
This workspace is the owner's Global Router home (`docs/ROUTER.md`).\n\
- `RESOURCES.md` lists owner-wide compute, queues, and storage resources without secrets.\n\
- `HOPE_QUEUE_POLICY.json` records off-limits Hope queues (`contracts/hope_queue_policy_v1.schema.json`).\n\
- Non-project delegated Workers execute in isolated worktrees and publish reviewed results here.\n\
- Do not commit credentials or runtime caches into this repository.\n";

const HOPE_QUEUE_POLICY_SEED: &str = "{\n  \"version\": 1,\n  \"off_limits\": [\n    {\n      \"id\": \"m17\",\n      \"queue\": \"root.hldy_training_cluster.your-user.h910c_m17_public\",\n      \"since\": \"2026-11-13T11:01+08:00\",\n      \"reason\": \"queue admin 杨睿 asked for release; owner decision\"\n    }\n  ]\n}\n";

#[derive(Clone, Copy)]
enum CoordinatorRoleKind {
    GlobalRouter,
    Watchdog,
}

impl CoordinatorRoleKind {
    fn title(self) -> &'static str {
        match self {
            Self::GlobalRouter => "Global Router",
            Self::Watchdog => "Router Watchdog",
        }
    }

    fn command_tag(self) -> &'static str {
        match self {
            Self::GlobalRouter => "global-router-ensure",
            Self::Watchdog => "router-watchdog-ensure",
        }
    }

    fn apply_role_settings(self, settings: &mut Map<String, Value>) {
        match self {
            Self::GlobalRouter => {
                settings.insert("_globalRouter".to_owned(), Value::Bool(true));
                settings.insert(
                    "sessionRole".to_owned(),
                    Value::String("global_router_l0".to_owned()),
                );
            }
            Self::Watchdog => {
                settings.insert("_watchdog".to_owned(), Value::Bool(true));
                settings.insert(
                    "sessionRole".to_owned(),
                    Value::String("watchdog".to_owned()),
                );
            }
        }
    }
}

fn write_seed_once(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => file.write_all(content.as_bytes()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

async fn provision_router_home_fs(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(String, String), String> {
    let data_dir = routes.data_dir();
    let home_dir = data_dir.join("router").join(owner_id.to_string());
    let watchdog_dir = home_dir.join(".tofu-watchdog");
    let home_for_fs = home_dir.clone();
    let watchdog_for_fs = watchdog_dir.clone();
    crate::spawn_blocking(move || -> Result<(), String> {
        std::fs::create_dir_all(&home_for_fs)
            .map_err(|e| format!("Failed to create router home directory: {e}"))?;
        std::fs::create_dir_all(&watchdog_for_fs)
            .map_err(|e| format!("Failed to create watchdog directory: {e}"))?;
        if !home_for_fs.join(".git").exists() {
            let _ = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&home_for_fs)
                .status();
        }
        if !watchdog_for_fs.join(".git").exists() {
            let _ = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&watchdog_for_fs)
                .status();
        }
        let seeds = tofu_channels_router::router::owner_ops::dispatch_projects_misc(
            "home.seeds",
            &json!({}),
        )
        .map_err(|e| format!("Failed to load router home seeds: {e:?}"))?;
        if let Some(readme) = seeds.get("readme").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join("README.md"), readme)
                .map_err(|e| format!("Failed to seed README.md: {e}"))?;
        }
        if let Some(gitignore) = seeds.get("gitignore").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join(".gitignore"), gitignore)
                .map_err(|e| format!("Failed to seed .gitignore: {e}"))?;
        }
        if let Some(resources) = seeds.get("resources").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join("RESOURCES.md"), resources)
                .map_err(|e| format!("Failed to seed RESOURCES.md: {e}"))?;
        }
        write_seed_once(
            &home_for_fs.join("HOPE_QUEUE_POLICY.json"),
            HOPE_QUEUE_POLICY_SEED,
        )
        .map_err(|e| format!("Failed to seed HOPE_QUEUE_POLICY.json: {e}"))?;
        write_seed_once(&home_for_fs.join("AGENTS.md"), ROUTER_HOME_AGENTS_MD)
            .map_err(|e| format!("Failed to seed AGENTS.md: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("Router home provisioning task failed: {e}"))??;
    Ok((
        router_home_location(routes, owner_id),
        watchdog_location(routes, owner_id),
    ))
}

async fn ensure_coordinator_binding(
    routes: &NativeRoutes,
    owner_id: i64,
    location: &str,
    role: CoordinatorRoleKind,
) -> Result<CoordinationBinding, BindingError> {
    for _ in 0..PROVISION_CAS_ATTEMPTS {
        let current = read_coordination_binding(routes, owner_id, location).await?;
        if current.availability == "available" {
            return Ok(current);
        }
        let key = format!("{owner_id}:{}", sha256_hex(current.project_path.as_bytes()));
        let identity_full =
            sha256_hex(format!("{key}\0{}\0{}", current.revision, role.command_tag()).as_bytes());
        let identity = &identity_full[..32];
        let conv_id = format!("coordinator-{identity}");

        let mut get_p = Map::new();
        get_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner_id));
        get_p.insert("derive_messages".to_owned(), Value::Bool(false));
        let mut existing = match routes.query("conversation.get", get_p.clone()).await {
            Ok(v) => v,
            Err(err) if err.code == "database_not_found" => Value::Null,
            Err(err) => return Err(BindingError::Storage(err)),
        };
        if existing.is_null() {
            let now = now_millis();
            let mut settings = Map::new();
            settings.insert(
                "projectPath".to_owned(),
                Value::String(current.project_path.clone()),
            );
            settings.insert(
                PROVISION_SETTING.to_owned(),
                Value::String(identity.to_owned()),
            );
            role.apply_role_settings(&mut settings);
            let mut create_p = Map::new();
            create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
            create_p.insert("user_id".to_owned(), Value::from(owner_id));
            create_p.insert("title".to_owned(), Value::String(role.title().to_owned()));
            create_p.insert("created_at".to_owned(), Value::from(now));
            create_p.insert("updated_at".to_owned(), Value::from(now));
            create_p.insert("settings".to_owned(), Value::Object(settings));
            routes
                .command(
                    "conversation.create",
                    create_p,
                    Some(format!("coordinator-provision:{identity}")),
                )
                .await
                .map_err(BindingError::Storage)?;
            existing = routes
                .query("conversation.get", get_p)
                .await
                .map_err(BindingError::Storage)?;
        }

        let actual_settings = existing
            .get("settings")
            .and_then(Value::as_object)
            .or_else(|| {
                existing
                    .get("metadata")
                    .and_then(|m| m.get("settings"))
                    .and_then(Value::as_object)
            });
        let valid_target = actual_settings.is_some_and(|s| {
            normalize_project_path(s.get("projectPath").and_then(Value::as_str).unwrap_or(""))
                == current.project_path
                && !json_truthy(s.get("archived"))
                && !json_truthy(s.get("readOnly"))
        });
        if !valid_target {
            return Err(BindingError::Storage(RouteStorageError::new(
                "database_conflict",
                "Provisioned coordinator conversation is unavailable",
                false,
                None,
                None,
            )));
        }

        let receipt_key = sha256_hex(format!("{key}\0provision:{identity}").as_bytes());
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(COORDINATION_BINDING_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key));
        put_p.insert("user_id".to_owned(), Value::from(owner_id));
        put_p.insert(
            "value".to_owned(),
            json!({
                "user_id": owner_id,
                "projectPath": current.project_path,
                "conversationId": conv_id,
            }),
        );
        put_p.insert("expected_version".to_owned(), Value::from(current.revision));
        match routes
            .command(
                "record.put",
                put_p,
                Some(format!("project-coordination:{receipt_key}")),
            )
            .await
        {
            Ok(_) => {
                routes.notify_conv_changed(owner_id, &conv_id, None, true);
                return read_coordination_binding(routes, owner_id, location).await;
            }
            Err(err) if matches!(err.code.as_str(), "database_conflict" | "version_conflict") => {
                continue;
            }
            Err(err) => return Err(BindingError::Storage(err)),
        }
    }
    read_coordination_binding(routes, owner_id, location).await
}

async fn ensure_default_watchdog_review_task(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(), RouteStorageError> {
    let task_id = format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}");
    let mut get_p = Map::new();
    get_p.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_p).await {
        Ok(v) => v,
        Err(err) if err.code == "database_not_found" => Value::Null,
        Err(err) => return Err(err),
    };
    if existing.as_object().is_some_and(|obj| {
        obj.get("system_key").and_then(Value::as_str) == Some(WATCHDOG_SYSTEM_KEY)
    }) {
        return Ok(());
    }
    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut ensure_payload = Map::new();
    ensure_payload.insert(
        "system_key".to_owned(),
        Value::String(WATCHDOG_SYSTEM_KEY.to_owned()),
    );
    ensure_payload.insert("task_id".to_owned(), Value::String(task_id));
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
    routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{WATCHDOG_SYSTEM_KEY}:{suffix}")),
        )
        .await?;
    write_watchdog_heartbeat_async(routes, owner_id, WATCHDOG_DEFAULT_SCHEDULE, true).await;
    Ok(())
}

async fn ensure_default_portfolio_review_task(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(), RouteStorageError> {
    let task_id = format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}");
    let mut get_p = Map::new();
    get_p.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_p).await {
        Ok(v) => v,
        Err(err) if err.code == "database_not_found" => Value::Null,
        Err(err) => return Err(err),
    };
    if existing.as_object().is_some_and(|obj| {
        obj.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY)
    }) {
        return Ok(());
    }
    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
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
    ensure_payload.insert("enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{PORTFOLIO_SYSTEM_KEY}:{suffix}")),
        )
        .await?;
    Ok(())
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
    let (home_location, wd_location) = match provision_router_home_fs(routes, owner_id).await {
        Ok(paths) => paths,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &detail,
                path,
                request_id,
            ));
        }
    };
    let router_binding = match ensure_coordinator_binding(
        routes,
        owner_id,
        &home_location,
        CoordinatorRoleKind::GlobalRouter,
    )
    .await
    {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    if let Err(err) = ensure_coordinator_binding(
        routes,
        owner_id,
        &wd_location,
        CoordinatorRoleKind::Watchdog,
    )
    .await
    {
        return Some(match err {
            BindingError::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
            BindingError::Storage(err) => v4_storage_problem(method, &err, path, request_id, false),
        });
    }
    if let Err(err) = ensure_default_watchdog_review_task(routes, owner_id).await {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    if let Err(err) = ensure_default_portfolio_review_task(routes, owner_id).await {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &router_binding.to_router_state(),
        request_id,
    ))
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
    busy: OfficeFactGroup,
    reports: OfficeFactGroup,
    decisions: OfficeFactGroup,
    documents: OfficeFactGroup,
    boards: OfficeFactGroup,
    alarms: OfficeFactGroup,
    board_bindings: BTreeMap<String, i64>,
    coordinator_convs: std::collections::BTreeSet<String>,
}

async fn list_namespace_records(
    routes: &NativeRoutes,
    owner_id: i64,
    namespace: &'static str,
    prefix: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let mut out = Vec::new();
    let mut after_key = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
        payload.insert("prefix".to_owned(), Value::String(prefix.to_owned()));
        payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        payload.insert("limit".to_owned(), Value::from(PAGE_ROWS as i64));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        let raw = routes.query("record.list", payload).await?;
        let rows = match raw {
            Value::Array(rows) => rows,
            Value::Null => break,
            _ => {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    format!("Invalid {namespace} record list"),
                    false,
                    None,
                    None,
                ));
            }
        };
        let count = rows.len();
        let mut last_key = String::new();
        for row in rows {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                last_key = k.to_owned();
            }
            out.push(row);
        }
        if count < PAGE_ROWS || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    Ok(out)
}

fn dispatch_head_segmented_ready(head: &Value) -> bool {
    head.get("value")
        .and_then(|v| v.get("state"))
        .and_then(Value::as_object)
        .is_some_and(|st| {
            st.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT)
                && matches!(
                    st.get("phase").and_then(Value::as_str),
                    Some("ready" | "copied")
                )
        })
}

fn dispatch_assignment_index_list_payload(owner_id: i64, project: &str) -> Map<String, Value> {
    let mut list_p = Map::new();
    list_p.insert("user_id".to_owned(), Value::from(owner_id));
    list_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
    list_p.insert("collection".to_owned(), Value::String("indexes".to_owned()));
    list_p.insert(
        "prefix".to_owned(),
        Value::String("assignments:order:".to_owned()),
    );
    list_p.insert("reverse".to_owned(), Value::Bool(true));
    list_p.insert(
        "limit".to_owned(),
        Value::from(DISPATCH_INDEX_PAGE_ROWS as i64),
    );
    list_p
}

fn dispatch_assignment_get_payload(owner_id: i64, project: &str, aid: &str) -> Map<String, Value> {
    let mut get_p = Map::new();
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    get_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
    get_p.insert(
        "collection".to_owned(),
        Value::String("assignments".to_owned()),
    );
    get_p.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
    get_p
}

fn dispatch_legacy_record_payload(owner_id: i64, project: &str) -> Map<String, Value> {
    let legacy_key = format!("{owner_id}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_p = Map::new();
    legacy_p.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_p.insert("key".to_owned(), Value::String(legacy_key));
    legacy_p.insert("user_id".to_owned(), Value::from(owner_id));
    legacy_p
}

fn decode_legacy_dispatch_assignments(raw: &Value) -> Vec<Value> {
    let Some(val) = raw.get("value").and_then(Value::as_object) else {
        return Vec::new();
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Vec::new();
    };
    doc.get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

async fn read_project_dispatch_assignments_for_office(
    routes: &NativeRoutes,
    owner_id: i64,
    project: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let mut head_p = Map::new();
    head_p.insert("user_id".to_owned(), Value::from(owner_id));
    head_p.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_p.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_p.insert("id".to_owned(), Value::String("root".to_owned()));
    let head = routes.query("project.dispatch.get", head_p).await?;
    if dispatch_head_segmented_ready(&head) {
        let list_p = dispatch_assignment_index_list_payload(owner_id, project);
        let entries = match routes.query("project.dispatch.list", list_p).await? {
            Value::Array(arr) => arr,
            Value::Null => Vec::new(),
            _ => return Ok(Vec::new()),
        };
        let payloads: Vec<Map<String, Value>> = entries
            .into_iter()
            .filter_map(|entry| {
                let aid = entry
                    .get("value")
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                Some(dispatch_assignment_get_payload(owner_id, project, aid))
            })
            .collect();
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        let docs = routes.query_many("project.dispatch.get", payloads).await?;
        let rows: Vec<Value> = docs
            .into_iter()
            .filter_map(|doc| {
                doc.get("value")
                    .and_then(|v| v.get("record"))
                    .filter(|v| v.is_object())
                    .cloned()
            })
            .collect();
        return Ok(rows);
    }

    let raw = routes
        .query(
            "record.get",
            dispatch_legacy_record_payload(owner_id, project),
        )
        .await?;
    Ok(decode_legacy_dispatch_assignments(&raw))
}

/// Batched cross-project read for office facts: collapses 3*P per-project
/// dispatch RPCs into at most 3 `query_many` exchanges while preserving exact
/// per-project error isolation on any batch failure.
async fn read_project_dispatch_assignments_for_office_batch(
    routes: &NativeRoutes,
    owner_id: i64,
    projects: &[String],
) -> Vec<Result<Vec<Value>, RouteStorageError>> {
    if projects.is_empty() {
        return Vec::new();
    }
    if projects.len() == 1 {
        return vec![
            read_project_dispatch_assignments_for_office(routes, owner_id, &projects[0]).await,
        ];
    }

    let head_payloads: Vec<Map<String, Value>> = projects
        .iter()
        .map(|project| {
            let mut head_p = Map::new();
            head_p.insert("user_id".to_owned(), Value::from(owner_id));
            head_p.insert("project_path".to_owned(), Value::String(project.clone()));
            head_p.insert("collection".to_owned(), Value::String("head".to_owned()));
            head_p.insert("id".to_owned(), Value::String("root".to_owned()));
            head_p
        })
        .collect();
    let Ok(heads) = routes
        .query_many("project.dispatch.get", head_payloads)
        .await
    else {
        return join_all(
            projects
                .iter()
                .map(|p| read_project_dispatch_assignments_for_office(routes, owner_id, p)),
        )
        .await;
    };

    let mut segmented_indices = Vec::new();
    let mut legacy_indices = Vec::new();
    for (idx, head) in heads.iter().enumerate() {
        if dispatch_head_segmented_ready(head) {
            segmented_indices.push(idx);
        } else {
            legacy_indices.push(idx);
        }
    }

    let list_fut = async {
        if segmented_indices.is_empty() {
            return Ok(Vec::new());
        }
        let payloads: Vec<Map<String, Value>> = segmented_indices
            .iter()
            .map(|&idx| dispatch_assignment_index_list_payload(owner_id, &projects[idx]))
            .collect();
        routes.query_many("project.dispatch.list", payloads).await
    };
    let legacy_fut = async {
        if legacy_indices.is_empty() {
            return Ok(Vec::new());
        }
        let payloads: Vec<Map<String, Value>> = legacy_indices
            .iter()
            .map(|&idx| dispatch_legacy_record_payload(owner_id, &projects[idx]))
            .collect();
        routes.query_many("record.get", payloads).await
    };
    let (list_res, legacy_res) = tokio::join!(list_fut, legacy_fut);

    let mut out: Vec<Option<Result<Vec<Value>, RouteStorageError>>> =
        (0..projects.len()).map(|_| None).collect();
    let mut fallback_indices = Vec::new();

    match legacy_res {
        Ok(legacy_docs) => {
            for (&idx, raw) in legacy_indices.iter().zip(legacy_docs.iter()) {
                out[idx] = Some(Ok(decode_legacy_dispatch_assignments(raw)));
            }
        }
        Err(_) => fallback_indices.extend(legacy_indices.iter().copied()),
    }

    match list_res {
        Ok(list_pages) => {
            let mut get_payloads = Vec::new();
            let mut get_owners = Vec::new();
            for (&idx, page) in segmented_indices.iter().zip(list_pages) {
                let entries = match page {
                    Value::Array(arr) => arr,
                    Value::Null => Vec::new(),
                    _ => {
                        out[idx] = Some(Ok(Vec::new()));
                        continue;
                    }
                };
                out[idx] = Some(Ok(Vec::new()));
                for entry in entries {
                    let Some(aid) = entry
                        .get("value")
                        .and_then(|v| v.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    get_payloads.push(dispatch_assignment_get_payload(
                        owner_id,
                        &projects[idx],
                        aid,
                    ));
                    get_owners.push(idx);
                }
            }
            if !get_payloads.is_empty() {
                match routes
                    .query_many("project.dispatch.get", get_payloads)
                    .await
                {
                    Ok(docs) => {
                        for (idx, doc) in get_owners.into_iter().zip(docs) {
                            if let Some(rec) = doc
                                .get("value")
                                .and_then(|v| v.get("record"))
                                .filter(|v| v.is_object())
                                .cloned()
                            {
                                if let Some(Ok(rows)) = out[idx].as_mut() {
                                    rows.push(rec);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        for &idx in &segmented_indices {
                            out[idx] = None;
                        }
                        fallback_indices.extend(segmented_indices.iter().copied());
                    }
                }
            }
        }
        Err(_) => fallback_indices.extend(segmented_indices.iter().copied()),
    }

    if !fallback_indices.is_empty() {
        let recovered = join_all(fallback_indices.iter().map(|&idx| {
            read_project_dispatch_assignments_for_office(routes, owner_id, &projects[idx])
        }))
        .await;
        for (idx, res) in fallback_indices.into_iter().zip(recovered) {
            out[idx] = Some(res);
        }
    }

    out.into_iter()
        .map(|slot| slot.unwrap_or_else(|| Ok(Vec::new())))
        .collect()
}

async fn read_office_facts(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<OfficeProjection, RouteStorageError> {
    let watchdog = watchdog_location(routes, owner_id);
    let mut busy = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut reports = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut decisions = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut documents = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut boards = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut alarms = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut board_bindings = BTreeMap::new();
    let mut coordinator_convs = std::collections::BTreeSet::new();
    let mut leads_by_conv: HashMap<String, Value> = HashMap::new();
    let mut watchdog_conv_id = String::new();
    let mut placements: Map<String, Value> = Map::new();

    // Run the 5 independent owner-wide reads concurrently with the per-project
    // binding resolution + progress/report/assignment fan-out.
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner_id));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );
    let q_prefix = format!("{owner_id}:");
    let owner_prefix = format!("{owner_id}:");

    let projects_fut = async {
        let mut all_rows: Vec<Value> = Vec::new();
        let mut after_key = String::new();
        loop {
            let rows = coordination_binding_page(routes, owner_id, &after_key).await?;
            let has_more = rows.len() > PAGE_ROWS;
            let next_after = if has_more {
                rows[PAGE_ROWS - 1]["key"]
                    .as_str()
                    .expect("validated binding key")
                    .to_owned()
            } else {
                String::new()
            };
            all_rows.extend(rows.into_iter().take(PAGE_ROWS));
            if !has_more {
                break;
            }
            after_key = next_after;
        }
        let mut wd_conv = String::new();
        let mut project_rows: Vec<(String, &Value)> = Vec::new();
        for row in &all_rows {
            let project = row["value"]["projectPath"]
                .as_str()
                .expect("validated binding path");
            let project = normalize_project_path(project);
            if project == watchdog {
                if let Some(conv_id) = row["value"]["conversationId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    wd_conv = conv_id.to_owned();
                }
                continue;
            }
            project_rows.push((project, row));
        }
        let resolved_bindings =
            resolve_coordination_binding_rows_batch(routes, owner_id, project_rows).await;
        let mut available_bindings = Vec::new();
        let mut unavailable_convs = Vec::new();
        let mut had_binding_err = false;
        for res in resolved_bindings {
            match res {
                Ok(binding) if binding.availability == "available" => {
                    available_bindings.push(binding);
                }
                Ok(binding) => {
                    if !binding.conversation_id.is_empty() {
                        unavailable_convs.push(binding.conversation_id);
                    }
                }
                Err(_) => {
                    had_binding_err = true;
                }
            }
        }
        let project_paths: Vec<String> = available_bindings
            .iter()
            .map(|binding| binding.project_path.clone())
            .collect();
        let (heads_and_reports, batched_assignments) = tokio::join!(
            join_all(available_bindings.into_iter().map(|binding| async move {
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
                (binding, head_res, report_res)
            })),
            read_project_dispatch_assignments_for_office_batch(routes, owner_id, &project_paths),
        );
        let project_results: Vec<_> = heads_and_reports
            .into_iter()
            .zip(batched_assignments)
            .map(|((binding, head_res, report_res), assignments_res)| {
                (binding, head_res, report_res, assignments_res)
            })
            .collect();
        Ok::<_, RouteStorageError>((wd_conv, unavailable_convs, had_binding_err, project_results))
    };

    let (projects_res, worker_rows_res, busy_jobs_res, questions_res, live_sigs, contract_sigs) = tokio::join!(
        projects_fut,
        list_namespace_records(routes, owner_id, WORKER_ASSIGNMENT_NAMESPACE, ""),
        routes.query("worker_job.active.list", busy_q),
        list_namespace_records(routes, owner_id, QUESTIONS_NAMESPACE, &q_prefix),
        list_namespace_records(routes, owner_id, WATCHDOG_SIGNALS_NAMESPACE, "sig:"),
        list_namespace_records(
            routes,
            owner_id,
            WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            &owner_prefix,
        ),
    );
    let (wd_conv, unavailable_convs, had_binding_err, project_results) = projects_res?;
    if !wd_conv.is_empty() {
        watchdog_conv_id = wd_conv.clone();
        coordinator_convs.insert(wd_conv);
    }
    for conv_id in unavailable_convs {
        coordinator_convs.insert(conv_id);
    }
    if had_binding_err {
        reports.coverage = "unavailable";
        boards.coverage = "unavailable";
        documents.coverage = "unavailable";
    }
    for (binding, head_res, report_res, assignments_res) in project_results {
        coordinator_convs.insert(binding.conversation_id.clone());
        let lead = json!({
            "conversationId": binding.conversation_id,
            "projectPath": binding.project_path,
        });
        leads_by_conv.insert(binding.conversation_id.clone(), lead.clone());
        match head_res {
            Ok(Some(head)) => {
                let revision = head
                    .get("board")
                    .and_then(|board| board["revision"].as_u64());
                if let Some(revision) = revision.filter(|revision| *revision > 0) {
                    let wire = json!({"lead": lead, "revision": revision});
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
                    &json!({"lead": lead, "pointer": pointer}),
                );
            }
            Ok(_) => {}
            Err(_) => reports.coverage = "unavailable",
        }
        match assignments_res {
            Ok(assignments) => {
                for asgn in assignments {
                    let aid = asgn.get("id").and_then(Value::as_str).unwrap_or("");
                    if aid.is_empty() {
                        continue;
                    }
                    let req = &asgn["request"];
                    let grant = &asgn["grant"];
                    if grant.get("owner").and_then(is_strict_int) != Some(owner_id)
                        || req.get("coordinatorId").and_then(Value::as_str)
                            != Some(binding.conversation_id.as_str())
                    {
                        continue;
                    }
                    let recipient = req.get("recipientId").and_then(Value::as_str).unwrap_or("");
                    if let Some(attempt_id) = asgn
                        .pointer("/execution/attemptId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        placements.insert(
                            format!("conversation-attempt:{attempt_id}"),
                            json!({
                                "projectPath": binding.project_path,
                                "coordinatorId": binding.conversation_id,
                                "assignmentId": aid,
                            }),
                        );
                    }
                    let turn_id = asgn.pointer("/execution/turnId").and_then(Value::as_str);
                    let review = asgn.get("review").and_then(Value::as_object);
                    if let Some(rev_obj) = review {
                        if rev_obj.get("decision").and_then(Value::as_str) == Some("accept")
                            && !recipient.is_empty()
                        {
                            let rev = rev_obj
                                .get("resultRevision")
                                .and_then(is_strict_int)
                                .or_else(|| grant.get("revision").and_then(is_strict_int))
                                .unwrap_or(1);
                            let mut doc_in = Map::new();
                            doc_in.insert("assignmentId".to_owned(), json!(aid));
                            doc_in.insert("conversationId".to_owned(), json!(recipient));
                            doc_in.insert("projectPath".to_owned(), json!(binding.project_path));
                            doc_in
                                .insert("coordinatorId".to_owned(), json!(binding.conversation_id));
                            doc_in.insert("revision".to_owned(), json!(rev));
                            if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
                                doc_in.insert("turnId".to_owned(), json!(tid));
                            }
                            documents.record(
                                "office_facts.document_fact",
                                &json!({ "result": Value::Object(doc_in) }),
                            );
                        }
                    } else if !asgn["execution"].is_null()
                        && !recipient.is_empty()
                        && grant.get("revoked") != Some(&Value::Bool(true))
                    {
                        let status = asgn
                            .pointer("/execution/status")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if status == "completed" {
                            let rev = asgn
                                .pointer("/execution/resultRevision")
                                .and_then(is_strict_int)
                                .or_else(|| grant.get("revision").and_then(is_strict_int))
                                .unwrap_or(1);
                            let mut res_in = Map::new();
                            res_in.insert("assignmentId".to_owned(), json!(aid));
                            res_in.insert("conversationId".to_owned(), json!(recipient));
                            res_in.insert("projectPath".to_owned(), json!(binding.project_path));
                            res_in
                                .insert("coordinatorId".to_owned(), json!(binding.conversation_id));
                            res_in.insert("revision".to_owned(), json!(rev));
                            if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
                                res_in.insert("turnId".to_owned(), json!(tid));
                            }
                            reports.record(
                                "office_facts.result_fact",
                                &json!({ "result": Value::Object(res_in) }),
                            );
                        }
                    }
                }
            }
            Err(_) => documents.coverage = "unavailable",
        }
    }

    // Also include published/completed worker assignments from `project.worker.assignment.v1`.
    if let Ok(worker_rows) = worker_rows_res {
        for row in worker_rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            let aid = val
                .get("assignment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let worker_conv = val
                .get("worker_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parent_conv = val
                .get("parent_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let proj_path = val
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            if aid.is_empty() || worker_conv.is_empty() || proj_path.is_empty() {
                continue;
            }
            if let Some(task_id) = val
                .get("task_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut pl = Map::new();
                pl.insert(
                    "projectPath".to_owned(),
                    json!(normalize_project_path(proj_path)),
                );
                pl.insert("assignmentId".to_owned(), json!(aid));
                if !parent_conv.is_empty() {
                    pl.insert("coordinatorId".to_owned(), json!(parent_conv));
                }
                placements
                    .entry(task_id.to_owned())
                    .or_insert(Value::Object(pl));
            }
            let status = val.get("status").and_then(Value::as_str).unwrap_or("");
            let review_decision = val
                .get("review_decision")
                .or_else(|| val.get("decision"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(status, "published" | "accepted")
                || review_decision == "accept"
                || val.get("accepted").and_then(Value::as_bool) == Some(true)
                || (status == "completed" && val.get("published_at").is_some_and(|v| !v.is_null()))
            {
                let mut doc_in = Map::new();
                doc_in.insert("assignmentId".to_owned(), json!(aid));
                doc_in.insert("conversationId".to_owned(), json!(worker_conv));
                doc_in.insert(
                    "projectPath".to_owned(),
                    json!(normalize_project_path(proj_path)),
                );
                if !parent_conv.is_empty() {
                    doc_in.insert("coordinatorId".to_owned(), json!(parent_conv));
                }
                doc_in.insert("revision".to_owned(), json!(1));
                if let Some(tid) = val
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    doc_in.insert("turnId".to_owned(), json!(tid));
                }
                documents.record(
                    "office_facts.document_fact",
                    &json!({ "result": Value::Object(doc_in) }),
                );
            }
        }
    }

    // 1. Live busy jobs via `worker_job.active.list`.
    match busy_jobs_res {
        Ok(Value::Array(jobs)) => {
            let mut running = Map::new();
            for job in jobs {
                let job_owner = job
                    .get("userId")
                    .or_else(|| job.get("user_id"))
                    .and_then(is_strict_int);
                if job_owner.is_some_and(|u| u != owner_id) {
                    continue;
                }
                let conv_id = job
                    .get("conversationId")
                    .or_else(|| job.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let task_id = job
                    .get("taskId")
                    .or_else(|| job.get("task_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if conv_id.is_empty() || task_id.is_empty() {
                    continue;
                }
                if let Some(lead) = leads_by_conv.get(conv_id) {
                    if let Some(proj) = lead.get("projectPath").and_then(Value::as_str) {
                        placements
                            .entry(task_id.to_owned())
                            .or_insert_with(|| json!({ "projectPath": proj }));
                    }
                }
                running.insert(conv_id.to_owned(), Value::String(task_id.to_owned()));
            }
            // Also include live in-process background commands & active swarms so
            // Office `busy` reflects real background/swarm work, not only durable
            // attempt jobs.
            if let Some(execution) = routes.task_execution().cloned() {
                if let Ok(Ok(activity)) =
                    crate::spawn_blocking(move || execution.background_activity(owner_id)).await
                {
                    if let Some(arr) = activity.get("backgroundCommands").and_then(Value::as_array)
                    {
                        for bg in arr {
                            let cid = bg
                                .get("conversation_id")
                                .or_else(|| bg.get("conversationId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let cmd_id = bg
                                .get("command_id")
                                .or_else(|| bg.get("commandId"))
                                .and_then(Value::as_str)
                                .unwrap_or("bg");
                            if !cid.is_empty() && !running.contains_key(cid) {
                                if let Some(lead) = leads_by_conv.get(cid) {
                                    if let Some(proj) =
                                        lead.get("projectPath").and_then(Value::as_str)
                                    {
                                        placements
                                            .entry(format!("bg:{cmd_id}"))
                                            .or_insert_with(|| json!({ "projectPath": proj }));
                                    }
                                }
                                running.insert(cid.to_owned(), json!(format!("bg:{cmd_id}")));
                            }
                        }
                    }
                    if let Some(arr) = activity.get("swarms").and_then(Value::as_array) {
                        for sw in arr {
                            let cid = sw
                                .get("conversation_id")
                                .or_else(|| sw.get("conversationId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let tid = sw
                                .get("task_id")
                                .or_else(|| sw.get("taskId"))
                                .and_then(Value::as_str)
                                .unwrap_or("swarm");
                            if !cid.is_empty() && !running.contains_key(cid) {
                                if let Some(lead) = leads_by_conv.get(cid) {
                                    if let Some(proj) =
                                        lead.get("projectPath").and_then(Value::as_str)
                                    {
                                        placements
                                            .entry(format!("swarm:{tid}"))
                                            .or_insert_with(|| json!({ "projectPath": proj }));
                                    }
                                }
                                running.insert(cid.to_owned(), json!(format!("swarm:{tid}")));
                            }
                        }
                    }
                }
            }
            match tofu_channels_router::router::dispatch(
                "office_facts.build_busy_facts",
                &json!({
                    "running": Value::Object(running),
                    "placements": Value::Object(placements),
                    "previous": [],
                }),
            ) {
                Ok(res) => {
                    if let Some(map) = res.get("facts").and_then(Value::as_object) {
                        for (k, v) in map {
                            busy.facts.insert(k.clone(), v.clone());
                        }
                    }
                }
                Err(_) => busy.coverage = "unavailable",
            }
        }
        Ok(Value::Null) => {}
        Ok(_) | Err(_) => busy.coverage = "unavailable",
    }

    // 2. Open owner decisions/questions via `router.proactive.questions.v1`.
    match questions_res {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val
                    .get("owner")
                    .and_then(is_strict_int)
                    .is_some_and(|o| o != owner_id)
                {
                    continue;
                }
                if json_truthy(val.get("answeredAt"))
                    || json_truthy(val.get("withdrawnAt"))
                    || json_truthy(val.get("defaultAcceptedAt"))
                    || val
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !matches!(s, "open" | "pending"))
                {
                    continue;
                }
                let cid = val
                    .get("coordinatorId")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let gid = val
                    .get("guidanceId")
                    .or_else(|| val.get("questionId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if cid.is_empty() || gid.is_empty() {
                    continue;
                }
                let proj = val
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(normalize_project_path)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        leads_by_conv
                            .get(cid)
                            .and_then(|l| l.get("projectPath"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    });
                let mut lead = Map::new();
                lead.insert("conversationId".to_owned(), json!(cid));
                if let Some(p) = proj {
                    lead.insert("projectPath".to_owned(), json!(p));
                }
                let mut q_fact_in = Map::new();
                q_fact_in.insert("guidanceId".to_owned(), json!(gid));
                q_fact_in.insert(
                    "blocking".to_owned(),
                    Value::Bool(json_truthy(val.get("blocking"))),
                );
                if let Some(tid) = val
                    .get("turnId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    q_fact_in.insert("turnId".to_owned(), json!(tid));
                }
                decisions.record(
                    "office_facts.question_fact",
                    &json!({
                        "lead": Value::Object(lead),
                        "question": Value::Object(q_fact_in),
                    }),
                );
            }
        }
        Err(_) => decisions.coverage = "unavailable",
    }

    // 3. Open Watchdog signals via `watchdog.signals.v1` and `router.watchdog.open.v1`.
    let mut alarm_inputs: Vec<Value> = Vec::new();
    let mut seen_signal_ids = std::collections::HashSet::new();
    match live_sigs {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val.get("status").and_then(Value::as_str) != Some("open") {
                    continue;
                }
                let sid = val
                    .get("id")
                    .or_else(|| val.get("signalId"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .unwrap_or("");
                if sid.is_empty() || !seen_signal_ids.insert(sid.to_owned()) {
                    continue;
                }
                let cid = val
                    .get("conversation_id")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_ephemeral_probe_conv_id(cid) {
                    continue;
                }
                alarm_inputs.push(json!({
                    "signalId": sid,
                    "conversationId": cid,
                }));
            }
        }
        Err(_) => alarms.coverage = "unavailable",
    }
    match contract_sigs {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val
                    .get("owner")
                    .and_then(is_strict_int)
                    .is_some_and(|u| u != owner_id)
                {
                    continue;
                }
                if json_truthy(val.get("resolvedAt"))
                    || matches!(
                        val.get("status").and_then(Value::as_str),
                        Some("resolved" | "closed")
                    )
                {
                    continue;
                }
                let sid = val
                    .get("signalId")
                    .or_else(|| val.get("id"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .unwrap_or("");
                if sid.is_empty() || !seen_signal_ids.insert(sid.to_owned()) {
                    continue;
                }
                let cid = val
                    .get("conversationId")
                    .or_else(|| val.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_ephemeral_probe_conv_id(cid) {
                    continue;
                }
                alarm_inputs.push(json!({
                    "signalId": sid,
                    "conversationId": cid,
                }));
            }
        }
        Err(_) => alarms.coverage = "unavailable",
    }
    if alarms.coverage == "complete" {
        match tofu_channels_router::router::dispatch(
            "office_facts.build_alarm_facts",
            &json!({
                "alarms": alarm_inputs,
                "fallback": watchdog_conv_id,
            }),
        ) {
            Ok(res) => {
                if let Some(map) = res.get("facts").and_then(Value::as_object) {
                    for (k, v) in map {
                        alarms.facts.insert(k.clone(), v.clone());
                    }
                }
            }
            Err(_) => alarms.coverage = "unavailable",
        }
    }

    Ok(OfficeProjection {
        busy,
        reports,
        decisions,
        documents,
        boards,
        alarms,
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

    #[ignore]
    #[tokio::test]
    async fn bench_p2_router_office_facts_and_projects() {
        use crate::routes::storage_port::StorageFuture;
        use crate::routes::ApiStoragePort;
        use std::collections::BTreeSet;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        const RTT_US: u64 = 500;
        const NUM_PROJECTS: usize = 15;
        const NUM_ASSIGNMENTS: usize = 32;

        struct BenchRouterStore {
            rpc_round_trips: AtomicUsize,
            total_ops: AtomicUsize,
            bindings: Vec<Value>,
        }

        impl BenchRouterStore {
            fn new() -> Arc<Self> {
                let mut bindings = Vec::with_capacity(NUM_PROJECTS);
                for p in 0..NUM_PROJECTS {
                    let path = format!("/workspace/proj-{p:02}");
                    let key = format!("1:{}", sha256_hex(path.as_bytes()));
                    bindings.push(json!({
                        "key": key,
                        "version": 3,
                        "value": {
                            "user_id": 1,
                            "projectPath": path,
                            "conversationId": format!("lead-{p:02}")
                        }
                    }));
                }
                bindings.sort_by(|a, b| {
                    a["key"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b["key"].as_str().unwrap_or(""))
                });
                Arc::new(Self {
                    rpc_round_trips: AtomicUsize::new(0),
                    total_ops: AtomicUsize::new(0),
                    bindings,
                })
            }

            fn reset(&self) {
                self.rpc_round_trips.store(0, Ordering::SeqCst);
                self.total_ops.store(0, Ordering::SeqCst);
            }

            fn eval(&self, operation: &str, payload: &Map<String, Value>) -> Value {
                self.total_ops.fetch_add(1, Ordering::SeqCst);
                match operation {
                    "record.list" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if ns == COORDINATION_BINDING_NAMESPACE {
                            let after = payload
                                .get("after_key")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let rows: Vec<Value> = self
                                .bindings
                                .iter()
                                .filter(|r| r["key"].as_str().unwrap_or("") > after)
                                .cloned()
                                .collect();
                            return Value::Array(rows);
                        }
                        Value::Array(Vec::new())
                    }
                    "record.get" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        if ns == COORDINATION_BINDING_NAMESPACE {
                            return self
                                .bindings
                                .iter()
                                .find(|r| r["key"].as_str() == Some(key))
                                .cloned()
                                .unwrap_or(Value::Null);
                        }
                        Value::Null
                    }
                    "conversation.get" => {
                        let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                        if let Some(num) = cid.strip_prefix("lead-") {
                            let path = format!("/workspace/proj-{num}");
                            return json!({
                                "metadata": {
                                    "id": cid,
                                    "settings": { "projectPath": path }
                                }
                            });
                        }
                        Value::Null
                    }
                    "project.dispatch.get" => {
                        let col = payload
                            .get("collection")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let proj = payload
                            .get("project_path")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let num = proj.rsplit('-').next().unwrap_or("00");
                        if col == "head" {
                            return json!({
                                "value": {
                                    "format": "tofu.project-dispatch.storage/v2",
                                    "owner": 1,
                                    "projectPath": proj,
                                    "state": {
                                        "format": DISPATCH_CUTOVER_FORMAT,
                                        "phase": "ready"
                                    }
                                }
                            });
                        }
                        if col == "assignments" {
                            let id_hash = payload.get("id").and_then(Value::as_str).unwrap_or("");
                            return json!({
                                "value": {
                                    "record": {
                                        "id": format!("asgn-{id_hash}"),
                                        "grant": { "owner": 1, "revision": 1 },
                                        "request": {
                                            "coordinatorId": format!("lead-{num}"),
                                            "recipientId": format!("worker-{num}")
                                        },
                                        "execution": {
                                            "attemptId": format!("att-{num}"),
                                            "turnId": format!("turn-{num}"),
                                            "status": "completed",
                                            "resultRevision": 1
                                        }
                                    }
                                }
                            });
                        }
                        Value::Null
                    }
                    "project.dispatch.list" => {
                        let proj = payload
                            .get("project_path")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                        if prefix == "assignments:order:" {
                            let entries: Vec<Value> = (0..NUM_ASSIGNMENTS)
                                .map(|i| {
                                    json!({
                                        "key": format!("assignments:order:{i:06}"),
                                        "value": { "id": format!("a-{proj}-{i:03}") }
                                    })
                                })
                                .collect();
                            return Value::Array(entries);
                        }
                        Value::Array(Vec::new())
                    }
                    "turn.timing_trace.list" => {
                        let cid = payload
                            .get("conversation_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let records: Vec<Value> = (0..5)
                            .map(|i| {
                                json!({
                                    "turn_id": format!("t-{cid}-{i}"),
                                    "attempt_id": format!("att-{cid}-{i}")
                                })
                            })
                            .collect();
                        json!({ "has_more": false, "records": records })
                    }
                    "turn.get" => {
                        let cid = payload
                            .get("conversation_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let tid = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
                        let is_match = tid.ends_with("-3");
                        json!({
                            "turnId": tid,
                            "conversationId": cid,
                            "laneId": if is_match { "main" } else { "side" },
                            "currentAttemptId": format!("att-{}", tid.strip_prefix("t-").unwrap_or("")),
                            "status": "completed",
                            "settlement": {}
                        })
                    }
                    "worker_job.active.list" => Value::Array(Vec::new()),
                    _ => Value::Null,
                }
            }
        }

        impl ApiStoragePort for BenchRouterStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                Ok(self.eval(operation, payload))
            }

            fn query_async<'a>(
                &'a self,
                operation: &'a str,
                payload: &'a Map<String, Value>,
            ) -> Option<StorageFuture<'a, Value>> {
                Some(Box::pin(async move {
                    self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_micros(RTT_US)).await;
                    Ok(self.eval(operation, payload))
                }))
            }

            fn query_many_async<'a>(
                &'a self,
                operation: &'a str,
                payloads: &'a [Map<String, Value>],
            ) -> Option<StorageFuture<'a, Vec<Value>>> {
                Some(Box::pin(async move {
                    self.rpc_round_trips.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_micros(RTT_US)).await;
                    Ok(payloads.iter().map(|p| self.eval(operation, p)).collect())
                }))
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let store = BenchRouterStore::new();
        let routes = NativeRoutes::with_store(store.clone());

        // 1. read_office_facts (15 projects x 32 assignments)
        store.reset();
        let t0 = Instant::now();
        let facts = read_office_facts(&routes, 1).await.unwrap();
        let facts_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let facts_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
        let facts_ops = store.total_ops.load(Ordering::SeqCst);
        assert_eq!(facts.coordinator_convs.len(), NUM_PROJECTS);

        // 2. GET /api/v4/router/projects (15 projects)
        let auth = AuthContext {
            key_id: "bench".to_owned(),
            name: "bench".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        };
        store.reset();
        let t1 = Instant::now();
        let resp = handle_router_projects(
            &routes,
            &Method::GET,
            "/api/v4/router/projects",
            None,
            &HeaderMap::new(),
            Some(&auth),
            "bench-req",
        )
        .await
        .expect("router projects response");
        let projects_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let projects_rpcs = store.rpc_round_trips.load(Ordering::SeqCst);
        let projects_ops = store.total_ops.load(Ordering::SeqCst);
        assert_eq!(resp.status(), StatusCode::OK);

        println!(
            "BENCH_P2_ROUTER read_office_facts(15x32, rtt=0.5ms): rpcs={} ops={} wall_ms={:.3} | router_projects(15, rtt=0.5ms): rpcs={} ops={} wall_ms={:.3}",
            facts_rpcs, facts_ops, facts_ms, projects_rpcs, projects_ops, projects_ms
        );
    }
}
