//! Native Rust handlers for project recent history, git-root hints, Project Brain
//! projections & mutations, project coordinator bindings, coordinator reports,
//! project mailbox message receipts, and coordinator request-budget reads
//! (mirrors `routes/api_v1/project.py` + `routes/api_v1/project_brain.py` +
//! `lib/conversations/{project_brain,project_coordination,coordinator_reports,
//! project_messages,coordinator_budget}.py`):
//! - `GET` / `HEAD` / `POST` / `DELETE` `/api/v4/project/recent`
//! - `POST` `/api/v4/project/recent/relink`
//! - `POST` `/api/v4/project/git-root-hint`
//! - `GET` / `HEAD` `/api/v4/project/board`
//! - `GET` / `HEAD` `/api/v4/project/feed`
//! - `GET` / `HEAD` `/api/v4/project/charter`
//! - `POST` `/api/v4/project/charter/decision/promote`
//! - `GET` / `HEAD` `/api/v4/project/brain/status`
//! - `GET` / `HEAD` `/api/v4/project/brain/summary`
//! - `GET` / `HEAD` `/api/v4/project/brain/watch`
//! - `POST` `/api/v4/project/brain/watch/add`
//! - `POST` `/api/v4/project/brain/watch/update`
//! - `POST` `/api/v4/project/brain/watch/delete`
//! - `GET` / `HEAD` `/api/v4/project/brain/checkers`
//! - `POST` `/api/v4/project/brain/checkers/register`
//! - `GET` / `HEAD` `/api/v4/project/coordination`
//! - `POST` `/api/v4/project/coordination/bind`
//! - `GET` / `HEAD` `/api/v4/project/coordination/reports`
//! - `POST` `/api/v4/project/coordination/reports/read`
//! - `GET` / `HEAD` `/api/v4/project/coordination/messages`
//! - `GET` / `HEAD` `/api/v4/project/coordination/budget`
//! - `POST` `/api/v4/project/browse`
//! - `POST` `/api/v4/project/mkdir`
//! - `POST` `/api/v4/project/coordination/create`
//! - `GET` / `HEAD` `/api/v4/project/coordination/conversations`
//! - `GET` / `HEAD` `/api/v4/project/coordination/progress/history`
//! - `POST` `/api/v4/project/coordination/report-links`
//! - `GET` / `HEAD` `/api/v4/project/coordination/progress` (unbound/empty-board fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/deliverables` (empty-conversation fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/assignments` (empty-dispatch fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/scope-changes` (empty-dispatch fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/responsibilities`
//! - `GET` / `HEAD` `/api/v4/project/coordination/responsibilities/read`
//! - `GET` / `HEAD` `/api/v4/project/coordination/shared-files` (empty fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/batches` (empty-dispatch fast-path)
//!
//! Intentionally kept proxied to Python:
//! - Filesystem/git-worktree/subprocess endpoints (`/api/v4/project/{status,set,
//!   paths,rmdir,write,upload*,undo*,redo,rescan,gitignore/*}`,
//!   `/api/v4/project/integration/*`, `checkers/run`).
//! - Live multi-domain dispatch mutations & populated evidence reads.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, now_seconds, parse_json_body, parse_query_pairs, query_param,
    random_hex, require_owner_id, sha256_hex, sort_json_value, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

const COORDINATION_NAMESPACE: &str = "project.coordination.binding.v1";
const REPORT_HEAD_NAMESPACE: &str = "project.coordinator.reports.v1";
const REPORT_LINK_NAMESPACE: &str = "project.coordinator.report_links.v1";
const PROGRESS_HEAD_NAMESPACE: &str = "project.coordinator.progress.v1";
const PROGRESS_HISTORY_NAMESPACE: &str = "project.coordinator.progress.history.v1";
const RESPONSIBILITIES_NAMESPACE: &str = "project.responsibilities.v1";
const SHARED_FILES_NAMESPACE: &str = "project.shared-files.v1";
const REPORT_TRANSLATED_TITLE_MAX: usize = 120;
const PROVISION_SETTING: &str = "_coordinatorProvision";
const PROJECT_ROUTER_TITLE: &str = "Project coordinator";

const BROWSE_PATH_MAX_CHARS: usize = 4096;
const PROJECT_BROWSE_MAX_ENTRIES: usize = 1024;
const PROJECT_BROWSE_MAX_DIRS: usize = 512;
const PROJECT_BROWSE_RESPONSE_BYTES: usize = 96 * 1024;
const PROGRESS_HISTORY_GROUPS: [&str; 5] = [
    "in_progress",
    "pending",
    "dropped",
    "completed",
    "cancelled",
];
const PROGRESS_HISTORY_PAGE_SIZE: usize = 64;
const COORD_CONVS_PAGE_SIZE: i64 = 64;
const REPORT_KINDS: [&str; 4] = ["progress", "decision", "blocked", "delivery"];

const FORBIDDEN_CREATE_ROOTS: [&str; 18] = [
    "/",
    "/etc",
    "/usr",
    "/bin",
    "/sbin",
    "/boot",
    "/sys",
    "/proc",
    "/dev",
    "/var",
    "/lib",
    "/lib32",
    "/lib64",
    "/root",
    "C:\\",
    "C:\\Windows",
    "C:\\Program Files",
    "C:\\Program Files (x86)",
];
const FORBIDDEN_DESCENDANT_ROOTS: [&str; 11] = [
    "/etc", "/usr", "/bin", "/sbin", "/boot", "/sys", "/proc", "/dev", "/lib", "/lib32", "/lib64",
];

const PROJECT_MESSAGES_NAMESPACE: &str = "project.conversation_messages.v1";
const PROJECT_MESSAGES_PER_SEGMENT: usize = 128;
const PROJECT_MESSAGES_PAGE_SIZE: usize = 20;
const PROJECT_MESSAGES_MAX_CHARS: usize = 4096;
const PROJECT_MESSAGE_VIEW_FIELDS: [&str; 13] = [
    "id",
    "sender",
    "kind",
    "state",
    "decision",
    "revision",
    "content",
    "decisionNote",
    "decisionAuto",
    "inputTurnId",
    "inputAttemptId",
    "senderProject",
    "attachments",
];

const DISPATCH_LEGACY_NAMESPACE: &str = "project.dispatch.v1";
const DISPATCH_STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
const DISPATCH_CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
const DISPATCH_PAGE_ROWS: i64 = 64;

const WORK_TERMINAL_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];
const TERMINAL_ATTEMPT_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "superseded",
];

enum ProjectsRoute {
    Recent,
    RecentRelink,
    GitRootHint,
    Browse,
    Mkdir,
    Board,
    Feed,
    Charter,
    CharterDecisionPromote,
    BrainStatus,
    BrainSummary,
    BrainWatch,
    BrainWatchAdd,
    BrainWatchUpdate,
    BrainWatchDelete,
    BrainCheckers,
    BrainCheckersRegister,
    Coordination,
    CoordinationBind,
    CoordinationCreate,
    CoordinationConversations,
    CoordinationReports,
    CoordinationReportsRead,
    CoordinationReportLinks,
    CoordinationMessages,
    CoordinationBudget,
    CoordinationProgress,
    CoordinationProgressHistory,
    CoordinationDeliverables,
    CoordinationAssignments,
    CoordinationScopeChanges,
    CoordinationResponsibilities,
    CoordinationResponsibilitiesRead,
    CoordinationResponsibilitiesPause,
    CoordinationResponsibilitiesCancel,
    CoordinationResponsibilitiesReconcile,
    CoordinationSharedFiles,
    CoordinationSharedFilesRead,
    CoordinationSharedFilesRefresh,
    CoordinationSharedFilesRegister,
    CoordinationBatches,
}

fn match_route(path: &str) -> Option<ProjectsRoute> {
    match path {
        "/api/v4/project/recent" => Some(ProjectsRoute::Recent),
        "/api/v4/project/recent/relink" => Some(ProjectsRoute::RecentRelink),
        "/api/v4/project/git-root-hint" => Some(ProjectsRoute::GitRootHint),
        "/api/v4/project/browse" => Some(ProjectsRoute::Browse),
        "/api/v4/project/mkdir" => Some(ProjectsRoute::Mkdir),
        "/api/v4/project/board" => Some(ProjectsRoute::Board),
        "/api/v4/project/feed" => Some(ProjectsRoute::Feed),
        "/api/v4/project/charter" => Some(ProjectsRoute::Charter),
        "/api/v4/project/charter/decision/promote" => Some(ProjectsRoute::CharterDecisionPromote),
        "/api/v4/project/brain/status" => Some(ProjectsRoute::BrainStatus),
        "/api/v4/project/brain/summary" => Some(ProjectsRoute::BrainSummary),
        "/api/v4/project/brain/watch" => Some(ProjectsRoute::BrainWatch),
        "/api/v4/project/brain/watch/add" => Some(ProjectsRoute::BrainWatchAdd),
        "/api/v4/project/brain/watch/update" => Some(ProjectsRoute::BrainWatchUpdate),
        "/api/v4/project/brain/watch/delete" => Some(ProjectsRoute::BrainWatchDelete),
        "/api/v4/project/brain/checkers" => Some(ProjectsRoute::BrainCheckers),
        "/api/v4/project/brain/checkers/register" => Some(ProjectsRoute::BrainCheckersRegister),
        "/api/v4/project/coordination" => Some(ProjectsRoute::Coordination),
        "/api/v4/project/coordination/bind" => Some(ProjectsRoute::CoordinationBind),
        "/api/v4/project/coordination/create" => Some(ProjectsRoute::CoordinationCreate),
        "/api/v4/project/coordination/conversations" => {
            Some(ProjectsRoute::CoordinationConversations)
        }
        "/api/v4/project/coordination/reports" => Some(ProjectsRoute::CoordinationReports),
        "/api/v4/project/coordination/reports/read" => Some(ProjectsRoute::CoordinationReportsRead),
        "/api/v4/project/coordination/report-links" => Some(ProjectsRoute::CoordinationReportLinks),
        "/api/v4/project/coordination/messages" => Some(ProjectsRoute::CoordinationMessages),
        "/api/v4/project/coordination/budget" => Some(ProjectsRoute::CoordinationBudget),
        "/api/v4/project/coordination/progress" => Some(ProjectsRoute::CoordinationProgress),
        "/api/v4/project/coordination/progress/history" => {
            Some(ProjectsRoute::CoordinationProgressHistory)
        }
        "/api/v4/project/coordination/deliverables" => {
            Some(ProjectsRoute::CoordinationDeliverables)
        }
        "/api/v4/project/coordination/assignments" => Some(ProjectsRoute::CoordinationAssignments),
        "/api/v4/project/coordination/scope-changes" => {
            Some(ProjectsRoute::CoordinationScopeChanges)
        }
        "/api/v4/project/coordination/responsibilities" => {
            Some(ProjectsRoute::CoordinationResponsibilities)
        }
        "/api/v4/project/coordination/responsibilities/read" => {
            Some(ProjectsRoute::CoordinationResponsibilitiesRead)
        }
        "/api/v4/project/coordination/responsibilities/pause" => {
            Some(ProjectsRoute::CoordinationResponsibilitiesPause)
        }
        "/api/v4/project/coordination/responsibilities/cancel" => {
            Some(ProjectsRoute::CoordinationResponsibilitiesCancel)
        }
        "/api/v4/project/coordination/responsibilities/reconcile" => {
            Some(ProjectsRoute::CoordinationResponsibilitiesReconcile)
        }
        "/api/v4/project/coordination/shared-files" => Some(ProjectsRoute::CoordinationSharedFiles),
        "/api/v4/project/coordination/shared-files/read" => {
            Some(ProjectsRoute::CoordinationSharedFilesRead)
        }
        "/api/v4/project/coordination/shared-files/refresh" => {
            Some(ProjectsRoute::CoordinationSharedFilesRefresh)
        }
        "/api/v4/project/coordination/shared-files/register" => {
            Some(ProjectsRoute::CoordinationSharedFilesRegister)
        }
        "/api/v4/project/coordination/batches" => Some(ProjectsRoute::CoordinationBatches),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::POST && matches!(path, LIFECYCLE_PATH | DAG_ADMISSION_PATH | DAG_VERIFICATION_PATH))
        || claims_dispatch_dag_mutation(method, path)
        || matches!(
            (method, path),
            (&Method::POST | &Method::DELETE, "/api/v4/project/recent")
                | (
                    &Method::POST,
                    "/api/v4/project/recent/relink"
                        | "/api/v4/project/git-root-hint"
                        | "/api/v4/project/browse"
                        | "/api/v4/project/mkdir"
                        | "/api/v4/project/charter/decision/promote"
                        | "/api/v4/project/brain/watch/add"
                        | "/api/v4/project/brain/watch/update"
                        | "/api/v4/project/brain/watch/delete"
                        | "/api/v4/project/brain/checkers/register"
                        | "/api/v4/project/coordination/bind"
                        | "/api/v4/project/coordination/create"
                        | "/api/v4/project/coordination/reports/read"
                        | "/api/v4/project/coordination/report-links"
                        | "/api/v4/project/coordination/responsibilities/pause"
                        | "/api/v4/project/coordination/responsibilities/cancel"
                        | "/api/v4/project/coordination/responsibilities/reconcile"
                        | "/api/v4/project/coordination/shared-files/read"
                        | "/api/v4/project/coordination/shared-files/refresh"
                        | "/api/v4/project/coordination/shared-files/register",
                )
        )
}

// ── Project dispatch DAG endpoints (api_v4.yaml, plural `/projects/…`) ─────
//
// These four native endpoints are the only owner surface for the DAG pump:
// the topology board read, redline resolution, optimistic-memo rework and
// directive revocation. Every mutation is one bounded head-CAS commit (see
// `crate::project_dispatch_service`).

const DAG_VERIFICATION_PATH: &str = "/api/v4/projects/dags/verify";
const DAG_ADMISSION_PATH: &str = "/api/v4/projects/dags";
const LIFECYCLE_PATH: &str = "/api/v4/project/coordination/lifecycle";
const TOPOLOGY_BOARD_PATH: &str = "/api/v4/projects/topology-board";
const DECISION_RESOLVE_PREFIX: &str = "/api/v4/projects/decisions/";
const MEMO_REWORK_PREFIX: &str = "/api/v4/projects/memos/";
const DIRECTIVE_REVOKE_PREFIX: &str = "/api/v4/projects/directives/";

/// `<prefix><id><suffix>` with a non-empty id of the dispatch identity charset.
fn dispatch_path_id<'a>(path: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if rest.is_empty()
        || rest.len() > 256
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(rest)
}

fn claims_dispatch_dag_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && (dispatch_path_id(path, DECISION_RESOLVE_PREFIX, "/resolve").is_some()
            || dispatch_path_id(path, MEMO_REWORK_PREFIX, "/rework").is_some()
            || dispatch_path_id(path, DIRECTIVE_REVOKE_PREFIX, "/revoke").is_some())
}

fn dispatch_error_response(
    method: &Method,
    error: &crate::project_dispatch_service::DispatchError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    use crate::project_dispatch_service::DispatchError;
    match error {
        DispatchError::Invalid(message) => v4_bad_request(method, message, path, request_id),
        DispatchError::NotFound(message) => v4_not_found(method, message, path, request_id),
        DispatchError::Conflict(message) => v4_conflict(method, message, path, request_id),
        DispatchError::Unavailable(message) => crate::routes::v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            message,
            path,
            request_id,
        ),
        DispatchError::Storage(storage) => {
            v4_storage_problem(method, storage, path, request_id, false)
        }
    }
}

fn dispatch_body_option(body: &[u8], headers: &HeaderMap) -> Result<String, String> {
    let parsed = parse_json_body(body, headers, false, true, None)?;
    parsed
        .get("chosenOptionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "chosenOptionId is required".to_owned())
}

#[allow(clippy::too_many_arguments)]
async fn handle_dispatch_dag_endpoints(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use crate::project_dispatch_service as service;

    let is_read = *method == Method::GET || *method == Method::HEAD;
    if path == LIFECYCLE_PATH && (is_read || *method == Method::POST) {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        match read_coordination_binding(routes, owner, &project).await {
            Ok(binding) if !binding.conversation_id.is_empty() => {}
            Ok(_) => return Some(v4_not_found(method, "Project coordinator is not bound", path, request_id)),
            Err(error) => return Some(project_error_response(method, path, request_id, error)),
        }
        let result = if is_read {
            service::project_lifecycle(routes, owner, &project).await
        } else {
            let parsed = match parse_json_body(
                body, headers, false, false, Some(&["action", "expectedRevision", "reason"]),
            ) {
                Ok(parsed) => parsed,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let action = parsed.get("action").cloned().and_then(|value| serde_json::from_value(value).ok());
            let expected_revision = parsed.get("expectedRevision").and_then(Value::as_u64);
            let reason = parsed.get("reason").and_then(Value::as_str).map(str::trim)
                .filter(|reason| !reason.is_empty() && reason.chars().count() <= 4096);
            let command_id = headers.get("idempotency-key").and_then(|value| value.to_str().ok())
                .filter(|value| !value.trim().is_empty() && value.chars().count() <= 256);
            let (Some(action), Some(expected_revision), Some(reason), Some(command_id)) =
                (action, expected_revision, reason, command_id) else {
                    return Some(v4_bad_request(method, "A valid action, expectedRevision, reason and Idempotency-Key are required", path, request_id));
                };
            service::change_project_lifecycle(routes, owner, &project, service::FollowUpChange {
                action, expected_revision, reason, command_id, delegated: None,
            }).await
        };
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if is_read && path == TOPOLOGY_BOARD_PATH {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let project_path = match service::query_project_path(query) {
            Ok(project_path) => project_path,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        let data =
            match service::topology_board(routes, owner_id, &project_path, now_millis()).await {
                Ok(data) => data,
                Err(error) => {
                    return Some(dispatch_error_response(method, &error, path, request_id));
                }
            };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    if *method == Method::POST && path == DAG_VERIFICATION_PATH {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        let receipt = parse_json_body(body, headers, false, false, None).and_then(|parsed| {
            serde_json::from_value(Value::Object(parsed)).map_err(|error| error.to_string())
        });
        let result = match receipt {
            Ok(receipt) => service::verify_dag_node(routes, owner, &project, receipt).await,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if *method == Method::POST && path == DAG_ADMISSION_PATH {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        if coordinator_conversation_id(routes, owner, &project).await.is_none() {
            return Some(v4_not_found(method, "Available project coordinator not found", path, request_id));
        }
        let parsed = match parse_json_body(body, headers, false, false,
            Some(&["expectedDagRevision", "nodes", "resumePaused"])) {
            Ok(parsed) => parsed,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        let specs = parsed.get("nodes").cloned()
            .and_then(|nodes| serde_json::from_value::<Vec<tofu_project::dag_pump::NodeInputSpec>>(nodes).ok());
        let expected = parsed.get("expectedDagRevision").and_then(Value::as_u64);
        let key = headers.get("idempotency-key").and_then(|value| value.to_str().ok())
            .filter(|value| !value.trim().is_empty() && value.chars().count() <= 256);
        let (Some(specs), Some(expected), Some(key)) = (specs, expected, key) else {
            return Some(v4_bad_request(method,
                "nodes, expectedDagRevision and Idempotency-Key are required", path, request_id));
        };
        let resume = parsed.get("resumePaused") == Some(&Value::Bool(true));
        let result = service::admit_dag(routes, owner, &project, expected, resume, &specs, key).await;
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if !claims_dispatch_dag_mutation(method, path) {
        return None;
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = match service::query_project_path(query) {
        Ok(project_path) => project_path,
        Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
    };

    if let Some(decision_id) = dispatch_path_id(path, DECISION_RESOLVE_PREFIX, "/resolve") {
        let chosen = match dispatch_body_option(body, headers) {
            Ok(chosen) => chosen,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        let data = match service::resolve_decision(
            routes,
            owner_id,
            &project_path,
            decision_id,
            &chosen,
            routes.dispatch_effects(),
            now_millis(),
        )
        .await
        {
            Ok(data) => data,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    if let Some(memo_id) = dispatch_path_id(path, MEMO_REWORK_PREFIX, "/rework") {
        let chosen = match dispatch_body_option(body, headers) {
            Ok(chosen) => chosen,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        let parsed = match parse_json_body(body, headers, false, true, None) {
            Ok(parsed) => parsed,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        // The caller may omit it; otherwise resolve the owner's Global Router
        // conversation from the single coordination binding.
        let source_router_conv_id = match parsed
            .get("sourceRouterConvId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(value) => value,
            None => crate::routes::router::global_router_conversation_id(routes, owner_id)
                .await
                .unwrap_or_default(),
        };
        let data = match service::rework_memo(
            routes,
            owner_id,
            &project_path,
            memo_id,
            &chosen,
            source_router_conv_id,
            routes.dispatch_effects(),
            now_millis(),
        )
        .await
        {
            Ok(data) => data,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    let directive_id = dispatch_path_id(path, DIRECTIVE_REVOKE_PREFIX, "/revoke")?;
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(parsed) => parsed,
        Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
    };
    let reason = match parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(reason) => reason.to_owned(),
        None => {
            return Some(v4_bad_request(
                method,
                "reason is required",
                path,
                request_id,
            ))
        }
    };
    let data = match service::revoke_directive(
        routes,
        owner_id,
        &project_path,
        directive_id,
        &reason,
        routes.dispatch_effects(),
        now_millis(),
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
    };
    Some(v4_json_response(method, StatusCode::OK, &data, request_id))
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
    if let Some(response) = handle_dispatch_dag_endpoints(routes, method, path, query, headers, body, principal, request_id).await {
        return Some(response);
    }
    let route = match_route(path)?;
    match (method, route) {
        (&Method::GET | &Method::HEAD, ProjectsRoute::Recent) => {
            Some(handle_recent(routes, method, path, headers, principal, request_id).await)
        }
        (&Method::POST, ProjectsRoute::Recent) => Some(
            handle_recent_post(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::DELETE, ProjectsRoute::Recent) => {
            Some(handle_recent_delete(routes, method, path, principal, request_id).await)
        }
        (&Method::POST, ProjectsRoute::RecentRelink) => Some(
            handle_recent_relink(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::POST, ProjectsRoute::GitRootHint) => {
            Some(handle_git_root_hint(method, path, headers, body, principal, request_id).await)
        }
        (&Method::POST, ProjectsRoute::Browse) => {
            Some(handle_browse(method, path, headers, body, principal, request_id).await)
        }
        (&Method::POST, ProjectsRoute::Mkdir) => {
            Some(handle_mkdir(method, path, headers, body, principal, request_id).await)
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::Board) => Some(
            handle_brain_board(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::Feed) => Some(
            handle_brain_feed(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::Charter) => Some(
            handle_brain_charter(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::POST, ProjectsRoute::CharterDecisionPromote) => Some(
            handle_decision_promote(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::BrainStatus) => Some(
            handle_brain_status(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::BrainSummary) => Some(
            handle_brain_summary(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::BrainWatch) => Some(
            handle_brain_watch(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::POST, ProjectsRoute::BrainWatchAdd) => Some(
            handle_brain_watch_add(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::POST, ProjectsRoute::BrainWatchUpdate) => Some(
            handle_brain_watch_update(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::POST, ProjectsRoute::BrainWatchDelete) => Some(
            handle_brain_watch_delete(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::BrainCheckers) => Some(
            handle_brain_checkers(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
        (&Method::POST, ProjectsRoute::BrainCheckersRegister) => Some(
            handle_checker_register(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::Coordination) => Some(
            handle_coordination(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationBind) => Some(
            handle_coordination_bind(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationCreate) => Some(
            handle_coordination_create(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationConversations) => {
            handle_coordination_conversations(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationReports) => Some(
            handle_coordination_reports(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationReportsRead) => Some(
            handle_coordination_reports_read(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationReportLinks) => Some(
            handle_coordination_report_links(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationMessages) => Some(
            handle_coordination_messages(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationBudget) => Some(
            handle_coordination_budget(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationProgress) => {
            handle_coordination_progress(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationProgressHistory) => {
            handle_coordination_progress_history(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationDeliverables) => {
            handle_coordination_deliverables(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationAssignments) => {
            handle_coordination_assignments(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationScopeChanges) => {
            handle_coordination_scope_changes(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationResponsibilities) => Some(
            handle_coordination_responsibilities(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationResponsibilitiesRead) => Some(
            handle_coordination_responsibilities_read(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationResponsibilitiesPause) => {
            handle_coordination_responsibilities_control(
                routes, "paused", method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::POST, ProjectsRoute::CoordinationResponsibilitiesCancel) => {
            handle_coordination_responsibilities_control(
                routes,
                "cancelled",
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        (&Method::POST, ProjectsRoute::CoordinationResponsibilitiesReconcile) => {
            handle_coordination_responsibilities_reconcile(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationSharedFiles) => {
            handle_coordination_shared_files(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::POST, ProjectsRoute::CoordinationSharedFilesRead) => {
            handle_coordination_shared_files_read(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::POST, ProjectsRoute::CoordinationSharedFilesRefresh) => {
            handle_coordination_shared_files_refresh(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::POST, ProjectsRoute::CoordinationSharedFilesRegister) => {
            handle_coordination_shared_files_register(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationBatches) => {
            handle_coordination_batches(routes, method, path, query, headers, principal, request_id)
                .await
        }
        _ => None,
    }
}

// ── Shared path & JSON helpers ───────────────────────────────────────

fn normalize_project_path(project_path: &str) -> String {
    if project_path.is_empty() {
        return String::new();
    }
    project_path.trim_end_matches(['/', '\\']).to_owned()
}

fn percent_unquote(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Mirror `lib/request_parser.py:decode_proxy_path_arg`.
fn decode_proxy_path_arg(query: Option<&str>, name: &str) -> String {
    let mut raw = query_param(query, name)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if raw.is_empty() {
        return raw;
    }
    for _ in 0..3 {
        let low = raw.to_ascii_lowercase();
        if !low.contains("%2f") && !low.contains("%5c") && !low.contains("%25") {
            break;
        }
        if Path::new(&raw).exists() {
            break;
        }
        let decoded = percent_unquote(&raw);
        if decoded == raw {
            break;
        }
        raw = decoded.trim().to_owned();
    }
    raw
}

fn require_path_arg(
    method: &Method,
    path: &str,
    query: Option<&str>,
    request_id: &str,
) -> Result<String, Box<Response<BoxBody>>> {
    let value = decode_proxy_path_arg(query, "path");
    if value.is_empty() {
        return Err(Box::new(v4_bad_request(
            method,
            "path is required",
            path,
            request_id,
        )));
    }
    Ok(value)
}

fn json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| "~".to_owned());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{}/{rest}", home.trim_end_matches('/'));
        }
    }
    path.to_owned()
}

/// Encode a JSON string identically to Python's `json.dumps(s, ensure_ascii=True)`.
fn python_ascii_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) < 0x80 => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Mirror `routes/api_v1/project_brain.py:_safe_route_error_response`.
pub(super) enum ProjectRouteError {
    BadRequest(String),
    Forbidden,
    Storage(RouteStorageError),
}

impl From<RouteStorageError> for ProjectRouteError {
    fn from(err: RouteStorageError) -> Self {
        Self::Storage(err)
    }
}

pub(super) fn project_error_response(
    method: &Method,
    path: &str,
    request_id: &str,
    error: ProjectRouteError,
) -> Response<BoxBody> {
    match error {
        ProjectRouteError::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
        ProjectRouteError::Forbidden => v4_forbidden(method, "forbidden", path, request_id),
        ProjectRouteError::Storage(err) => {
            v4_storage_problem(method, &err, path, request_id, false)
        }
    }
}

// ── 1. GET /api/v4/project/recent ────────────────────────────────────

async fn handle_recent(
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
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = match routes.query("project.recent.list", payload).await {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut projects: Vec<Map<String, Value>> = raw
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    // Stamp `exists` on each recent project entry via non-blocking stat.
    let paths_to_check: Vec<String> = projects
        .iter()
        .map(|item| {
            item.get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let exists_flags = tokio::task::spawn_blocking(move || {
        paths_to_check
            .into_iter()
            .map(|p| {
                if p.is_empty() {
                    false
                } else {
                    Path::new(&expand_tilde(&p)).is_dir()
                }
            })
            .collect::<Vec<bool>>()
    })
    .await
    .unwrap_or_else(|_| vec![true; projects.len()]);

    for (item, exists) in projects.iter_mut().zip(exists_flags) {
        item.insert("exists".to_owned(), Value::Bool(exists));
    }

    let data = json!({
        "projects": projects.into_iter().map(Value::Object).collect::<Vec<Value>>(),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

// ── 2–8. Project Brain projections ───────────────────────────────────

async fn read_brain_projection(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
) -> Result<Map<String, Value>, RouteStorageError> {
    let project_key = normalize_project_path(project_path);
    if project_key.is_empty() {
        return Ok(json!({
            "version": 1,
            "projectKey": "",
            "headSequence": 0,
            "checkpointSequence": 0,
            "workItems": [],
            "narratives": [],
            "charter": {"decisions": []},
            "checkers": [],
            "watch": [],
        })
        .as_object()
        .cloned()
        .unwrap_or_default());
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("project_key".to_owned(), Value::String(project_key));
    let raw = routes.query("project_brain.get", payload).await?;
    Ok(raw.as_object().cloned().unwrap_or_default())
}

fn project_board_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("workItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut active: Vec<Value> = items
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .cloned()
        .collect();
    let mut recent: Vec<Value> = items
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .cloned()
        .collect();
    active.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("startedAt"))));
    recent.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("finishedAt"))));
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "active": active,
        "recentOutcomes": recent,
    })
}

fn project_feed_view(projection: &Map<String, Value>, since_sequence: i64, limit: i64) -> Value {
    let mut events: Vec<Value> = projection
        .get("narratives")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| json_i64(item.get("sequence")) > since_sequence)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    events.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("sequence"))));
    let take_n = (if limit == 0 { 100 } else { limit }).max(1) as usize;
    events.truncate(take_n);
    json!({
        "events": events,
        "headSequence": json_i64(projection.get("headSequence")),
    })
}

fn project_status_view(projection: &Map<String, Value>) -> Value {
    let work = projection
        .get("workItems")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let active_count = work
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .count();
    let recent_count = work
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .count();
    let checker_count = projection
        .get("checkers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|c| c.get("enabled").and_then(Value::as_bool).unwrap_or(false))
                .count()
        })
        .unwrap_or(0);
    let watch_count = projection
        .get("watch")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "activeCount": active_count,
        "recentOutcomeCount": recent_count,
        "checkerCount": checker_count,
        "watchCount": watch_count,
    })
}

fn project_charter_view(projection: &Map<String, Value>) -> Value {
    let decisions = projection
        .get("charter")
        .and_then(Value::as_object)
        .and_then(|c| c.get("decisions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "decisions": decisions,
    })
}

fn project_watch_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("watch")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

fn project_checkers_view(projection: &Map<String, Value>) -> Value {
    let mut items = projection
        .get("checkers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    items.sort_by(|a, b| {
        let ca = a.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let cb = b.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let va = json_i64(a.get("version"));
        let vb = json_i64(b.get("version"));
        (ca, va).cmp(&(cb, vb))
    });
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

async fn handle_brain_board(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_board_view(&projection),
        request_id,
    )
}

async fn handle_brain_feed(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let since: i64 = match query_param(query, "since").filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("invalid literal for int() with base 10: '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => 100,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("invalid literal for int() with base 10: '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_feed_view(&projection, since, limit),
        request_id,
    )
}

async fn handle_brain_charter(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_charter_view(&projection),
        request_id,
    )
}

async fn handle_brain_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_status_view(&projection),
        request_id,
    )
}

async fn handle_brain_summary(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let data = json!({
        "board": project_board_view(&projection),
        "status": project_status_view(&projection),
        "charter": project_charter_view(&projection),
        "watch": project_watch_view(&projection),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_brain_watch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_watch_view(&projection),
        request_id,
    )
}

async fn handle_brain_checkers(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_checkers_view(&projection),
        request_id,
    )
}

// ── 9. GET /api/v4/project/coordination ──────────────────────────────

struct CoordinationBinding {
    project_path: String,
    conversation_id: String,
    revision: i64,
    availability: &'static str,
}

impl CoordinationBinding {
    fn to_json(&self) -> Value {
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
        })
    }
}

fn coordination_identity(
    owner: i64,
    raw_path: &str,
) -> Result<(String, String), ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "path must contain 1–4096 characters".to_owned(),
        ));
    }
    let normalized = normalize_project_path(trimmed);
    if normalized.is_empty() {
        return Err(ProjectRouteError::BadRequest("path is required".to_owned()));
    }
    let key = format!("{owner}:{}", sha256_hex(normalized.as_bytes()));
    Ok((normalized, key))
}

async fn conversation_settings(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
) -> Result<Option<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes.query("conversation.get", payload).await?;
    let Some(doc) = raw.as_object() else {
        return Ok(None);
    };
    // Match `ConversationRepository.get`: settings live at top-level `settings`
    // or inside `metadata.settings`.
    let settings = doc
        .get("settings")
        .and_then(Value::as_object)
        .or_else(|| {
            doc.get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("settings"))
                .and_then(Value::as_object)
        })
        .cloned()
        .unwrap_or_default();
    Ok(Some(settings))
}

/// The available project-coordinator conversation for `owner`/`project_path`,
/// or `None` when the project is unbound. Single source for every "wake L1"
/// path: the dispatch service and the router both read this binding.
pub(crate) async fn coordinator_conversation_id(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
) -> Option<String> {
    let binding = read_coordination_binding(routes, owner, project_path).await.ok()?;
    (binding.availability == "available" && !binding.conversation_id.is_empty())
        .then_some(binding.conversation_id)
}

async fn read_coordination_binding(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<CoordinationBinding, ProjectRouteError> {
    let (project_path, key) = coordination_identity(owner, raw_path)?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok(CoordinationBinding {
            project_path,
            conversation_id: String::new(),
            revision: 0,
            availability: "unbound",
        });
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    if val.get("user_id").and_then(Value::as_i64) != Some(owner)
        || val.get("projectPath").and_then(Value::as_str) != Some(project_path.as_str())
    {
        return Err(integrity_err("Invalid coordination binding").into());
    }
    let Some(conv_id) = val.get("conversationId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let Some(revision) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|version| *version > 0)
    else {
        return Err(integrity_err("Invalid coordination binding revision").into());
    };
    let availability = if conv_id.is_empty() {
        "unbound"
    } else {
        let available = match conversation_settings(routes, owner, conv_id).await? {
            Some(settings) => {
                let target_project = settings
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let archived = settings
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let read_only = settings
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                normalize_project_path(target_project) == project_path && !archived && !read_only
            }
            None => false,
        };
        if available {
            "available"
        } else {
            "unavailable"
        }
    };
    Ok(CoordinationBinding {
        project_path,
        conversation_id: conv_id.to_owned(),
        revision,
        availability,
    })
}

/// Return the compaction scheduling reason and public protection label.
pub(super) async fn project_compaction_protection(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
    conversation_id: &str,
) -> Result<Option<(&'static str, &'static str)>, ProjectRouteError> {
    let binding = read_coordination_binding(routes, owner, project_path).await?;
    if binding.conversation_id == conversation_id {
        Ok(Some((
            "coordinator_context_compaction_unsupported",
            "coordinator",
        )))
    } else if binding.revision > 0 {
        Ok(Some(("project_context_compaction_unsupported", "project")))
    } else {
        Ok(None)
    }
}

async fn handle_coordination(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordination_binding(routes, owner, &raw_path).await {
        Ok(binding) => {
            v4_conditional_read_response(method, headers, &binding.to_json(), request_id)
        }
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

// ── 10. GET /api/v4/project/coordination/reports ─────────────────────

fn report_head_key(owner: i64, project: &str) -> String {
    // Matches `coordinator_reports.py`: `_digest(project)` hashes
    // `json.dumps(project, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
    let encoded = serde_json::to_string(project).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{owner}:{}", sha256_hex(encoded.as_bytes()))
}

async fn handle_coordination_reports(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_reports(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_coordinator_reports(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "Project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    let binding = read_coordination_binding(routes, owner, &project).await?;
    let mut result = Map::new();
    result.insert("projectPath".to_owned(), Value::String(project.clone()));
    result.insert(
        "conversationId".to_owned(),
        Value::String(binding.conversation_id.clone()),
    );
    result.insert("bindingRevision".to_owned(), Value::from(binding.revision));
    result.insert("latest".to_owned(), Value::Null);
    result.insert("unread".to_owned(), Value::Bool(false));

    if binding.availability != "available" {
        return Ok(Value::Object(result));
    }

    let mut head_payload = Map::new();
    head_payload.insert(
        "namespace".to_owned(),
        Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
    );
    head_payload.insert(
        "key".to_owned(),
        Value::String(report_head_key(owner, &project)),
    );
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", head_payload).await?;
    if raw.is_null() {
        return Ok(Value::Object(result));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(version) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let _ = version;
    let Some(head) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(scope) = head.get("scope").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
    {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }
    let Some(pointer) = head.get("latest").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_ordinal) = pointer.get("ordinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(read_ordinal) = head.get("readOrdinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if read_ordinal > pointer_ordinal {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }

    // Check scope matches current binding.
    if scope.get("coordinatorId").and_then(Value::as_str) != Some(binding.conversation_id.as_str())
        || scope.get("bindingRevision").and_then(Value::as_i64) != Some(binding.revision)
    {
        return Ok(Value::Object(result));
    }

    let Some(turn_id) = pointer.get("turnId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_kind) = pointer.get("kind").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };

    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(binding.conversation_id.clone()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(owner));
    let turn_raw = match routes.query("turn.get", turn_payload).await {
        Ok(val) => Some(val),
        Err(err) if err.code == "database_not_found" => None,
        Err(err) => return Err(err.into()),
    };

    // Re-check binding scope (matches Python `self._scope(scope)`).
    let recheck = read_coordination_binding(routes, owner, &project).await?;
    if recheck.availability != "available"
        || recheck.conversation_id != binding.conversation_id
        || recheck.revision != binding.revision
    {
        return Err(ProjectRouteError::Forbidden);
    }

    let Some(turn) = turn_raw.as_ref().and_then(Value::as_object) else {
        return Ok(Value::Object(result));
    };
    let expected_kind = format!("coordinator_report.{pointer_kind}");
    if turn.get("conversationId").and_then(Value::as_str) != Some(binding.conversation_id.as_str())
        || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("ordinal").and_then(Value::as_i64) != Some(pointer_ordinal)
        || turn.get("kind").and_then(Value::as_str) != Some(expected_kind.as_str())
    {
        return Err(integrity_err("Coordinator report message is unavailable").into());
    }

    let projection = turn.get("projection").and_then(Value::as_object);
    let content = projection
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut latest = pointer.clone();
    latest.insert("content".to_owned(), Value::String(content.to_owned()));

    let translated_raw = projection
        .and_then(|p| p.get("translatedContent"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first_para = translated_raw.split("\n\n").next().unwrap_or("");
    let translated_norm: String = first_para.split_whitespace().collect::<Vec<_>>().join(" ");
    if !translated_norm.is_empty() {
        let clipped = if translated_norm.chars().count() <= REPORT_TRANSLATED_TITLE_MAX {
            translated_norm
        } else {
            let prefix: String = translated_norm
                .chars()
                .take(REPORT_TRANSLATED_TITLE_MAX - 1)
                .collect();
            format!("{prefix}\u{2026}")
        };
        latest.insert("translatedTitle".to_owned(), Value::String(clipped));
    }

    result.insert("latest".to_owned(), Value::Object(latest));
    result.insert(
        "unread".to_owned(),
        Value::Bool(pointer_ordinal > read_ordinal),
    );
    Ok(Value::Object(result))
}

// ── 11. GET /api/v4/project/coordination/messages ────────────────────

fn mailbox_key(owner: i64, project: &str, recipient: &str) -> String {
    // Matches `json.dumps({"owner": owner, "project": project, "recipient": recipient}, sort_keys=True)`.
    let canonical = format!(
        "{{\"owner\": {owner}, \"project\": {}, \"recipient\": {}}}",
        python_ascii_json_string(project),
        python_ascii_json_string(recipient),
    );
    sha256_hex(canonical.as_bytes())
}

fn is_valid_uuid_canonical(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn valid_project_message(msg: &Value) -> bool {
    let Some(m) = msg.as_object() else {
        return false;
    };
    let Some(id) = m.get("id").and_then(Value::as_str) else {
        return false;
    };
    let _ = id;
    if !matches!(
        m.get("state").and_then(Value::as_str),
        Some("submitted" | "acquired" | "delivered" | "rejected" | "deferred" | "superseded")
    ) {
        return false;
    }
    let Some(content) = m.get("content").and_then(Value::as_str) else {
        return false;
    };
    if content.chars().count() > PROJECT_MESSAGES_MAX_CHARS {
        return false;
    }
    if !m.get("sender").is_some_and(Value::is_string)
        || !m.get("revision").and_then(Value::as_i64).is_some()
    {
        return false;
    }
    if !matches!(
        m.get("kind").and_then(Value::as_str),
        Some("reference" | "consult" | "report" | "question" | "assign" | "steer")
    ) {
        return false;
    }
    if let Some(dec) = m.get("decision").filter(|v| !v.is_null()) {
        if !matches!(
            dec.as_str(),
            Some("accept" | "reject" | "defer" | "supersede")
        ) {
            return false;
        }
    }
    true
}

fn valid_message_list(msgs: &[Value]) -> bool {
    let mut seen = HashSet::new();
    for m in msgs {
        if !valid_project_message(m) {
            return false;
        }
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(id) {
            return false;
        }
    }
    true
}

fn is_void_arrival(val: &Map<String, Value>) -> bool {
    val.len() == 1 && val.get("void").and_then(Value::as_bool) == Some(true)
}

async fn mailbox_get(
    routes: &NativeRoutes,
    key: &str,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PROJECT_MESSAGES_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok((None, 0));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let version = json_i64(row.get("version"));
    Ok((Some(val.clone()), version))
}

struct MailboxHead {
    messages: Vec<Value>,
    sealed: usize,
    ticket_base: i64,
    tickets: i64,
    voided: Vec<i64>,
}

async fn read_mailbox_head(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
) -> Result<MailboxHead, RouteStorageError> {
    let (raw_opt, _) = mailbox_get(routes, mkey).await?;
    let val = match raw_opt {
        Some(v) => v,
        None => {
            return Ok(MailboxHead {
                messages: Vec::new(),
                sealed: 0,
                ticket_base: 0,
                tickets: 0,
                voided: Vec::new(),
            });
        }
    };
    if val.get("binding") != Some(expected_binding) {
        return Err(integrity_err("Invalid project mailbox"));
    }

    let (messages, sealed, unlocated, ticket_base, tickets, voided, stalled) =
        if let Some(open_arr) = val.get("open").and_then(Value::as_array) {
            let sealed = val
                .get("sealed")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let unlocated = val
                .get("unlocated")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let ticket_base = val
                .get("ticketBase")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let tickets = val
                .get("tickets")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let voided: Option<Vec<i64>> = val
                .get("voided")
                .and_then(Value::as_array)
                .and_then(|arr| arr.iter().map(Value::as_i64).collect());
            let Some(voided) = voided else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let stalled = match val.get("stalled") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => Some(
                    n.as_i64()
                        .ok_or_else(|| integrity_err("Invalid project mailbox"))?,
                ),
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            (
                open_arr.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                stalled,
            )
        } else {
            let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let (sealed, unlocated) = if val.contains_key("sealed") {
                let s = val
                    .get("sealed")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                let u = val
                    .get("unlocated")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                (s, u)
            } else {
                (0i64, msgs.len() as i64)
            };
            let tickets = val.get("tickets").and_then(Value::as_i64).unwrap_or(0);
            let voided: Vec<i64> = match val.get("voided") {
                None => Vec::new(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|x| {
                        x.as_i64()
                            .ok_or_else(|| integrity_err("Invalid project mailbox"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            let ticket_base = sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + msgs.len() as i64
                - tickets
                + voided.len() as i64;
            (
                msgs.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                None,
            )
        };

    if sealed < 0
        || ticket_base < 0
        || tickets < 0
        || messages.len() > PROJECT_MESSAGES_PER_SEGMENT
        || unlocated < 0
        || (unlocated as usize) > messages.len()
        || !valid_message_list(&messages)
    {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if voided.windows(2).any(|w| w[0] >= w[1]) || voided.iter().any(|&t| t < 1 || t > tickets) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if stalled.is_some_and(|s| s != tickets + 1) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + messages.len() as i64
        != ticket_base + tickets - voided.len() as i64
    {
        return Err(integrity_err("Invalid project mailbox"));
    }

    Ok(MailboxHead {
        messages,
        sealed: sealed as usize,
        ticket_base,
        tickets,
        voided,
    })
}

async fn read_mailbox_segment(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    number: usize,
) -> Result<Vec<Value>, RouteStorageError> {
    let seg_key = format!("{mkey}:segment:{number}");
    let (raw_opt, _) = mailbox_get(routes, &seg_key).await?;
    let Some(val) = raw_opt else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if val.get("binding") != Some(expected_binding)
        || val.get("segment").and_then(Value::as_i64) != Some(number as i64)
        || !val.get("sourceRevision").and_then(Value::as_i64).is_some()
    {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if msgs.len() != PROJECT_MESSAGES_PER_SEGMENT || !valid_message_list(msgs) {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    Ok(msgs.clone())
}

async fn read_mailbox_tail(
    routes: &NativeRoutes,
    mkey: &str,
    head: &MailboxHead,
) -> Result<Vec<Value>, RouteStorageError> {
    let (_, drawn) = mailbox_get(routes, &format!("{mkey}:tickets")).await?;
    let mut rows = Vec::new();
    let mut seen: HashSet<String> = head
        .messages
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for ticket in (head.tickets + 1)..=drawn {
        let (arrival_opt, _) = mailbox_get(routes, &format!("{mkey}:arrival:{ticket}")).await?;
        let Some(arrival_map) = arrival_opt else {
            continue;
        };
        if is_void_arrival(&arrival_map) {
            continue;
        }
        let val = Value::Object(arrival_map);
        if !valid_project_message(&val) {
            return Err(integrity_err("Invalid project mailbox arrival"));
        }
        let id = val.get("id").and_then(Value::as_str).unwrap_or("");
        if seen.insert(id.to_owned()) {
            rows.push(val);
        }
    }
    Ok(rows)
}

async fn locate_mailbox_message(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    head: &MailboxHead,
    tail: &[Value],
    before_id: &str,
) -> Result<Option<usize>, RouteStorageError> {
    let base = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    for (idx, m) in head.messages.iter().enumerate() {
        if m.get("id").and_then(Value::as_str) == Some(before_id) {
            return Ok(Some(base + idx));
        }
    }
    if !is_valid_uuid_canonical(before_id) {
        return Ok(None);
    }
    let (loc_opt, _) = mailbox_get(routes, &format!("{mkey}:message:{before_id}")).await?;
    let Some(loc) = loc_opt else {
        return Ok(None);
    };
    if loc.len() != 1 {
        return Err(integrity_err("Invalid project message locator"));
    }
    if let Some(seg_num) = loc.get("segment").and_then(Value::as_i64) {
        if seg_num < 0 {
            return Err(integrity_err("Invalid project message locator"));
        }
        let seg_idx = seg_num as usize;
        if seg_idx < head.sealed {
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    if let Some(ticket) = loc.get("ticket").and_then(Value::as_i64) {
        if ticket < 1 {
            return Err(integrity_err("Invalid project message locator"));
        }
        if ticket > head.tickets {
            let start = base + head.messages.len();
            for (idx, m) in tail.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(start + idx));
                }
            }
            return Ok(None);
        }
        if head.voided.binary_search(&ticket).is_ok() {
            return Ok(None);
        }
        let voided_before = head.voided.partition_point(|&v| v < ticket) as i64;
        let position = head.ticket_base + ticket - 1 - voided_before;
        if position >= 0 && (position as usize) < base {
            let seg_idx = (position as usize) / PROJECT_MESSAGES_PER_SEGMENT;
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    Err(integrity_err("Invalid project message locator"))
}

async fn handle_coordination_messages(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let recipient = query_param(query, "conversation_id");
    let before_id = query_param(query, "before_id").unwrap_or_default();

    match read_project_messages(routes, owner, &raw_path, recipient.as_deref(), &before_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_project_messages(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
    recipient: Option<&str>,
    before_id: &str,
) -> Result<Value, ProjectRouteError> {
    let project = normalize_project_path(raw_path);
    let Some(conv_id) = recipient.filter(|s| !s.is_empty() && s.chars().count() <= 256) else {
        return Err(ProjectRouteError::BadRequest(
            "A bounded conversation ID is required".to_owned(),
        ));
    };
    let settings = match conversation_settings(routes, owner, conv_id).await? {
        Some(s) => s,
        None => {
            return Err(ProjectRouteError::BadRequest(
                "Conversation is unavailable for project communication".to_owned(),
            ));
        }
    };
    if settings
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || settings
            .get("readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is unavailable for project communication".to_owned(),
        ));
    }
    let conv_project = normalize_project_path(
        settings
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    if conv_project.is_empty() || (!project.is_empty() && conv_project != project) {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is not in the authorized project".to_owned(),
        ));
    }

    let binding = json!({
        "owner": owner,
        "project": project,
        "recipient": conv_id,
    });
    let mkey = mailbox_key(owner, &project, conv_id);
    let head = read_mailbox_head(routes, &mkey, &binding).await?;
    let tail = read_mailbox_tail(routes, &mkey, &head).await?;

    let total = if !before_id.is_empty() {
        match locate_mailbox_message(routes, &mkey, &binding, &head, &tail, before_id).await? {
            Some(pos) => pos,
            None => {
                return Err(ProjectRouteError::BadRequest(
                    "Pagination ID is not in this scoped mailbox".to_owned(),
                ));
            }
        }
    } else {
        head.sealed * PROJECT_MESSAGES_PER_SEGMENT + head.messages.len() + tail.len()
    };

    let start = total.saturating_sub(PROJECT_MESSAGES_PAGE_SIZE);
    let sealed_end = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    let mut rows: Vec<Value> = Vec::new();
    let mut pos = start;
    while pos < total.min(sealed_end) {
        let seg_num = pos / PROJECT_MESSAGES_PER_SEGMENT;
        let offset = pos % PROJECT_MESSAGES_PER_SEGMENT;
        let stop = total.min((seg_num + 1) * PROJECT_MESSAGES_PER_SEGMENT);
        let seg_msgs = read_mailbox_segment(routes, &mkey, &binding, seg_num).await?;
        let slice_end = stop - seg_num * PROJECT_MESSAGES_PER_SEGMENT;
        rows.extend_from_slice(&seg_msgs[offset..slice_end]);
        pos = stop;
    }
    if total > sealed_end {
        let combined: Vec<&Value> = head.messages.iter().chain(tail.iter()).collect();
        let slice_start = pos.max(sealed_end) - sealed_end;
        let slice_end = total - sealed_end;
        for item in &combined[slice_start..slice_end] {
            rows.push((*item).clone());
        }
    }

    let next_before_id = if total > rows.len() {
        rows.first()
            .and_then(|r| r.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let projected: Vec<Value> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            let mut out = Map::new();
            for field in PROJECT_MESSAGE_VIEW_FIELDS {
                if let Some(val) = row.get(field) {
                    out.insert(field.to_owned(), val.clone());
                }
            }
            let content = row.get("content").and_then(Value::as_str).unwrap_or("");
            let truncated: String = content.chars().take(256).collect();
            out.insert("content".to_owned(), Value::String(truncated));
            Value::Object(out)
        })
        .collect();

    Ok(json!({
        "messages": projected,
        "next_before_id": next_before_id,
    }))
}

// ── 12. GET /api/v4/project/coordination/budget ──────────────────────

fn holder_consumption(holder: &Map<String, Value>) -> (i64, i64, bool) {
    let attempts = holder
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut observed = 0i64;
    let mut attempts_complete = true;
    for row in attempts {
        observed += json_i64(row.get("reported_tokens"));
        let phase_ok = matches!(
            row.get("phase").and_then(Value::as_str),
            Some("settled" | "voided")
        );
        let usage_ok = row
            .get("usage_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !phase_ok || !usage_ok {
            attempts_complete = false;
        }
    }
    let summary = holder.get("settledModelUsage").and_then(Value::as_object);
    let summary_tokens = summary.map(|s| json_i64(s.get("tokens"))).unwrap_or(0);
    let summary_requests = summary.map(|s| json_i64(s.get("requests"))).unwrap_or(0);
    let summary_complete = summary
        .and_then(|s| s.get("complete"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (
        observed + summary_tokens,
        attempts.len() as i64 + summary_requests,
        attempts_complete && summary_complete,
    )
}

async fn load_latest_budget_and_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<(Vec<Map<String, Value>>, Vec<Map<String, Value>>), RouteStorageError> {
    let mut head_payload = Map::new();
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    head_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_payload.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_payload.insert("id".to_owned(), Value::String("root".to_owned()));

    let head_raw = routes.query("project.dispatch.get", head_payload).await?;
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
        Some(state.clone())
    });

    if let Some(state) = head_ready {
        if state.get("phase").and_then(Value::as_str) == Some("ready") {
            let Some(latest_id) = state
                .get("latestBudgetId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok((Vec::new(), Vec::new()));
            };
            let latest_id_hash = sha256_hex(latest_id.as_bytes());
            let mut req_payload = Map::new();
            req_payload.insert("user_id".to_owned(), Value::from(owner));
            req_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
            req_payload.insert(
                "collection".to_owned(),
                Value::String("requests".to_owned()),
            );
            req_payload.insert("id".to_owned(), Value::String(latest_id_hash.clone()));
            let req_raw = routes.query("project.dispatch.get", req_payload).await?;
            let Some(budget) = req_raw
                .as_object()
                .and_then(|r| r.get("value"))
                .and_then(Value::as_object)
                .and_then(|v| v.get("record"))
                .and_then(Value::as_object)
                .cloned()
            else {
                return Err(integrity_err("Invalid dispatch request document"));
            };
            if budget.get("id").and_then(Value::as_str) != Some(latest_id) {
                return Err(integrity_err("Invalid dispatch request document"));
            }

            let prefix = format!("assignments:budget:{latest_id_hash}:");
            let mut assignment_ids: Vec<String> = Vec::new();
            let mut after_key = String::new();
            loop {
                let mut list_payload = Map::new();
                list_payload.insert("user_id".to_owned(), Value::from(owner));
                list_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
                list_payload.insert("collection".to_owned(), Value::String("indexes".to_owned()));
                list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
                list_payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
                list_payload.insert("limit".to_owned(), Value::from(DISPATCH_PAGE_ROWS));
                let page_raw = routes.query("project.dispatch.list", list_payload).await?;
                let Some(entries) = page_raw.as_array() else {
                    return Err(integrity_err("Invalid dispatch page"));
                };
                if entries.is_empty() {
                    break;
                }
                for entry in entries {
                    let Some(k) = entry.get("key").and_then(Value::as_str) else {
                        return Err(integrity_err("Invalid dispatch page cursor"));
                    };
                    if !after_key.is_empty() && k <= after_key.as_str() {
                        return Err(integrity_err("Invalid dispatch page cursor"));
                    }
                    after_key = k.to_owned();
                    if let Some(aid) = entry
                        .get("value")
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("id"))
                        .and_then(Value::as_str)
                    {
                        assignment_ids.push(aid.to_owned());
                    }
                }
                if (entries.len() as i64) < DISPATCH_PAGE_ROWS {
                    break;
                }
            }

            let mut assignments = Vec::new();
            for aid in assignment_ids {
                let mut get_payload = Map::new();
                get_payload.insert("user_id".to_owned(), Value::from(owner));
                get_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
                get_payload.insert(
                    "collection".to_owned(),
                    Value::String("assignments".to_owned()),
                );
                get_payload.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
                let doc_raw = routes.query("project.dispatch.get", get_payload).await?;
                if let Some(rec) = doc_raw
                    .as_object()
                    .and_then(|d| d.get("value"))
                    .and_then(Value::as_object)
                    .and_then(|v| v.get("record"))
                    .and_then(Value::as_object)
                {
                    assignments.push(rec.clone());
                }
            }
            return Ok((vec![budget], assignments));
        }
    }

    // Legacy v1 (or mid-cutover frozen original) fallback.
    let legacy_key = format!("{owner}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_payload = Map::new();
    legacy_payload.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_payload.insert("key".to_owned(), Value::String(legacy_key));
    legacy_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", legacy_payload).await?;
    if raw.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(val) = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
    else {
        return Err(integrity_err("Invalid dispatch record"));
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Ok((Vec::new(), Vec::new()));
    };
    let budgets = doc
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let assignments = doc
        .get("assignments")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    Ok((budgets, assignments))
}

async fn handle_coordination_budget(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_budget(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_coordinator_budget(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "A bounded project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    if project.is_empty() {
        return Err(ProjectRouteError::BadRequest(
            "A canonical project is required".to_owned(),
        ));
    }
    let (budgets, assignments) =
        load_latest_budget_and_assignments(routes, owner, &project).await?;
    let binding = read_coordination_binding(routes, owner, &project).await?;

    let latest = budgets
        .iter()
        .filter(|row| {
            row.get("coordinatorId").and_then(Value::as_str)
                == Some(binding.conversation_id.as_str())
                && row.get("bindingRevision").and_then(Value::as_i64) == Some(binding.revision)
        })
        .max_by_key(|row| json_i64(row.get("createdAt")));

    let Some(source) = latest else {
        return Ok(json!({
            "projectPath": project,
            "request": Value::Null,
        }));
    };

    let identity = source.get("id").and_then(Value::as_str).unwrap_or("");
    let (mut tokens, mut requests, mut complete) = holder_consumption(source);
    let mut tools: i64 = source
        .get("accounts")
        .and_then(Value::as_array)
        .map(|accs| accs.iter().map(|a| json_i64(a.get("toolCalls"))).sum())
        .unwrap_or(0);
    let mut active: i64 = 0;

    let mut attempt_cache: HashMap<String, Option<Map<String, Value>>> = HashMap::new();
    for row in &assignments {
        let budget_match = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("delegation"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("policy"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str)
            == Some(identity);
        if !budget_match {
            continue;
        }
        let (amount, count, known) = holder_consumption(row);
        tokens += amount;
        requests += count;
        if let Some(counter) = row.get("toolReservations").and_then(Value::as_object) {
            tools += json_i64(counter.get("count"));
        } else {
            let att_len = row
                .get("toolAttempts")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            let folded = row
                .get("settledToolUsage")
                .and_then(Value::as_object)
                .map(|s| json_i64(s.get("calls")))
                .unwrap_or(0);
            tools += att_len + folded;
        }
        complete = complete && known;

        let exec_attempt_id = row
            .get("execution")
            .and_then(Value::as_object)
            .and_then(|e| e.get("attemptId"))
            .and_then(Value::as_str);
        let terminal = if let Some(aid) = exec_attempt_id {
            let attempt = if let Some(cached) = attempt_cache.get(aid) {
                cached.clone()
            } else {
                let mut payload = Map::new();
                payload.insert("attempt_id".to_owned(), Value::String(aid.to_owned()));
                payload.insert("user_id".to_owned(), Value::from(owner));
                let fetched = routes
                    .query("turn.attempt.get", payload)
                    .await
                    .ok()
                    .and_then(|v| v.as_object().cloned());
                attempt_cache.insert(aid.to_owned(), fetched.clone());
                fetched
            };
            attempt.is_some_and(|a| {
                a.get("attemptId").and_then(Value::as_str) == Some(aid)
                    && a.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| TERMINAL_ATTEMPT_STATUSES.contains(&s))
            })
        } else {
            false
        };

        let revoked = row
            .get("grant")
            .and_then(Value::as_object)
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_coord = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("profile"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("coordinator");
        if !terminal && !revoked && !is_coord {
            active += 1;
        }
    }

    let source_turn_id = source
        .get("authorizationSource")
        .and_then(Value::as_object)
        .and_then(|a| a.get("turnId"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut view = Map::new();
    view.insert("id".to_owned(), Value::String(identity.to_owned()));
    view.insert(
        "sourceConversationId".to_owned(),
        source.get("coordinatorId").cloned().unwrap_or(Value::Null),
    );
    view.insert("sourceTurnId".to_owned(), source_turn_id);
    view.insert(
        "createdAt".to_owned(),
        source.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    view.insert(
        "usage".to_owned(),
        json!({
            "tokens": tokens,
            "modelRequests": requests,
            "toolCalls": tools,
            "usageComplete": complete,
            "activeWorkers": active,
        }),
    );
    if let Some(pending) = source
        .get("pendingDecision")
        .filter(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        view.insert("pendingDecision".to_owned(), pending.clone());
    }

    Ok(json!({
        "projectPath": project,
        "request": Value::Object(view),
    }))
}

// ── Wave 4 Project & Project Brain mutations ─────────────────────────

const RECENT_PROJECT_PATH_MAX_CHARS: usize = 4096;
const REPORT_CAS_ATTEMPTS: usize = 6;

fn abs_expanded_path(raw: &str) -> String {
    let expanded = expand_tilde(raw);
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized.to_string_lossy().into_owned()
}

fn require_body_path(data: &Map<String, Value>) -> Result<String, ProjectRouteError> {
    let raw = data
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return Err(ProjectRouteError::BadRequest("path is required".to_owned()));
    }
    Ok(raw.to_owned())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn value_as_string(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

async fn brain_command(
    routes: &NativeRoutes,
    operation: &'static str,
    project_path: &str,
    owner: i64,
    command_id: String,
    extra: Map<String, Value>,
) -> Result<Value, RouteStorageError> {
    let project_key = normalize_project_path(project_path);
    let mut payload = extra;
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("project_key".to_owned(), Value::String(project_key.clone()));
    let result = routes.command(operation, payload, Some(command_id)).await?;
    if let Some(hint) = result
        .as_object()
        .and_then(|obj| obj.get("pushHint"))
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        routes.notify_project_push(owner, &project_key, hint);
    }
    Ok(result)
}

async fn handle_recent_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match parsed.get("path") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(_) => return v4_bad_request(method, "path must be a string", path, request_id),
    };
    if !project_path.is_empty() {
        if project_path.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS {
            return v4_bad_request(
                method,
                "project_path is required and bounded",
                path,
                request_id,
            );
        }
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner));
        payload.insert("project_path".to_owned(), Value::String(project_path));
        payload.insert("last_used".to_owned(), Value::from(now_millis() / 1000));
        let cmd_id = format!(
            "project.recent.touch:{}",
            random_hex(16).unwrap_or_else(|_| request_id.to_owned())
        );
        if let Err(err) = routes
            .command("project.recent.touch", payload, Some(cmd_id))
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

async fn handle_recent_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    let cmd_id = format!(
        "project.recent.clear:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    if let Err(err) = routes
        .command("project.recent.clear", payload, Some(cmd_id))
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

async fn handle_recent_relink(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["newPath", "oldPath"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let old_path = parsed
        .get("oldPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let new_path = parsed
        .get("newPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if old_path.is_empty() {
        return v4_bad_request(method, "No oldPath provided", path, request_id);
    }
    if new_path.is_empty() {
        return v4_bad_request(method, "No newPath provided", path, request_id);
    }
    let abs_new = abs_expanded_path(&new_path);
    let check_path = abs_new.clone();
    let is_dir = tokio::task::spawn_blocking(move || Path::new(&check_path).is_dir())
        .await
        .unwrap_or(false);
    if !is_dir {
        return v4_bad_request(
            method,
            &format!("Directory not found: {abs_new}"),
            path,
            request_id,
        );
    }
    if old_path == abs_new {
        return v4_bad_request(
            method,
            "oldPath and newPath are identical",
            path,
            request_id,
        );
    }
    if old_path.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS
        || abs_new.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS
    {
        return v4_bad_request(
            method,
            "project_path is required and bounded",
            path,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("old_path".to_owned(), Value::String(old_path));
    payload.insert("new_path".to_owned(), Value::String(abs_new));
    let cmd_id = format!(
        "project.relink:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    match routes
        .command("project.relink", payload, Some(cmd_id))
        .await
    {
        Ok(res) => {
            let out = if res.is_object() { res } else { json!({}) };
            v4_json_response(method, StatusCode::OK, &out, request_id)
        }
        Err(err) if err.code == "database_not_found" => v4_not_found(
            method,
            "Old path is not in recent projects",
            path,
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_git_root_hint(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if raw_path.is_empty() {
        return v4_bad_request(method, "No path provided", path, request_id);
    }
    let abs_path = abs_expanded_path(&raw_path);
    let probe = abs_path.clone();
    let result = tokio::task::spawn_blocking(move || {
        let root = Path::new(&probe);
        if !root.is_dir() {
            return None;
        }
        let mut current = root.to_path_buf();
        loop {
            if current.join(".git").exists() {
                return Some(Some(current.to_string_lossy().into_owned()));
            }
            if !current.pop() {
                return Some(None);
            }
        }
    })
    .await
    .ok()
    .flatten();
    let Some(git_root) = result else {
        return v4_bad_request(
            method,
            &format!("Directory not found: {abs_path}"),
            path,
            request_id,
        );
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"path": abs_path, "gitRoot": git_root}),
        request_id,
    )
}

async fn handle_brain_watch_add(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "kind", "path", "text"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let text_raw = value_as_string(parsed.get("text"));
    let text = truncate_chars(text_raw.trim(), 4000);
    if text.is_empty() {
        return v4_bad_request(method, "watch text is required", path, request_id);
    }
    let kind_raw = value_as_string(parsed.get("kind"));
    let kind = truncate_chars(
        if kind_raw.is_empty() {
            "concern"
        } else {
            &kind_raw
        },
        64,
    );
    let source_conv = truncate_chars(&value_as_string(parsed.get("conversationId")), 256);
    let item_id = format!(
        "pw_{}",
        random_hex(10).unwrap_or_else(|_| "00000000000000000000".to_owned())
    );
    let now = now_millis();
    let item = json!({
        "id": item_id,
        "kind": kind,
        "text": text,
        "status": "active",
        "sourceConversationId": source_conv,
        "createdAt": now,
        "updatedAt": now,
        "latestResult": Value::Null,
    });
    let mut extra = Map::new();
    extra.insert("item".to_owned(), item.clone());
    match brain_command(
        routes,
        "project_brain.watch.add",
        &project_path,
        owner,
        format!("project-watch-add:{item_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(method, StatusCode::OK, &json!({"item": item}), request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_brain_watch_update(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["itemId", "latestResult", "path", "status", "text"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let item_id = value_as_string(parsed.get("itemId"));
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(mut item) = projection
        .get("watch")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(item_id.as_str()))
        })
        .and_then(Value::as_object)
        .cloned()
    else {
        return v4_bad_request(method, "watch item not found", path, request_id);
    };
    if let Some(raw_text) = parsed.get("text").filter(|v| !v.is_null()) {
        let t = truncate_chars(value_as_string(Some(raw_text)).trim(), 4000);
        item.insert("text".to_owned(), Value::String(t));
    }
    if let Some(raw_status) = parsed.get("status").filter(|v| !v.is_null()) {
        let Some(status) = raw_status.as_str() else {
            return v4_bad_request(
                method,
                "watch status must be active or resolved",
                path,
                request_id,
            );
        };
        if !matches!(status, "active" | "resolved") {
            return v4_bad_request(
                method,
                "watch status must be active or resolved",
                path,
                request_id,
            );
        }
        item.insert("status".to_owned(), Value::String(status.to_owned()));
    }
    if let Some(latest_res) = parsed.get("latestResult").filter(|v| !v.is_null()) {
        let Some(obj) = latest_res.as_object() else {
            return v4_bad_request(method, "latestResult must be an object", path, request_id);
        };
        item.insert("latestResult".to_owned(), Value::Object(obj.clone()));
    }
    item.insert("updatedAt".to_owned(), Value::from(now_millis()));
    let item_val = Value::Object(item);
    let mut extra = Map::new();
    extra.insert("item".to_owned(), item_val.clone());
    let cmd_id = format!(
        "project-watch-update:{item_id}:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    match brain_command(
        routes,
        "project_brain.watch.update",
        &project_path,
        owner,
        cmd_id,
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"item": item_val}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_brain_watch_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["itemId", "path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let item_id = value_as_string(parsed.get("itemId"));
    let mut extra = Map::new();
    extra.insert("item_id".to_owned(), Value::String(item_id.clone()));
    match brain_command(
        routes,
        "project_brain.watch.delete",
        &project_path,
        owner,
        format!("project-watch-delete:{item_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"deleted": true}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_checker_register(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["definition", "path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let Some(def) = parsed.get("definition").and_then(Value::as_object) else {
        return v4_bad_request(method, "definition is required", path, request_id);
    };
    let checker_id = value_as_string(def.get("checkerId")).trim().to_owned();
    let version = json_i64(def.get("version"));
    let label = value_as_string(def.get("label")).trim().to_owned();
    let cwd_raw = value_as_string(def.get("cwd"));
    let cwd = if cwd_raw.trim().is_empty() {
        ".".to_owned()
    } else {
        cwd_raw.trim().to_owned()
    };
    let timeout_ms = json_i64(def.get("timeoutMs"));
    if checker_id.is_empty() || version < 1 || label.is_empty() {
        return v4_bad_request(
            method,
            "checkerId, positive version, and label are required",
            path,
            request_id,
        );
    }
    if checker_id.chars().count() > 128 || label.chars().count() > 256 {
        return v4_bad_request(
            method,
            "checkerId and label exceed their size limits",
            path,
            request_id,
        );
    }
    let Some(argv_arr) = def.get("argv").and_then(Value::as_array) else {
        return v4_bad_request(
            method,
            "argv must contain 1-32 strings of at most 4096 chars",
            path,
            request_id,
        );
    };
    if argv_arr.is_empty()
        || argv_arr.len() > 32
        || argv_arr.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 4096)
        })
    {
        return v4_bad_request(
            method,
            "argv must contain 1-32 strings of at most 4096 chars",
            path,
            request_id,
        );
    }
    let Some(globs_arr) = def.get("pathGlobs").and_then(Value::as_array) else {
        return v4_bad_request(
            method,
            "pathGlobs must contain 1-64 strings of at most 4096 chars",
            path,
            request_id,
        );
    };
    if globs_arr.is_empty()
        || globs_arr.len() > 64
        || globs_arr.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 4096)
        })
    {
        return v4_bad_request(
            method,
            "pathGlobs must contain 1-64 strings of at most 4096 chars",
            path,
            request_id,
        );
    }
    if cwd.chars().count() > 4096 {
        return v4_bad_request(
            method,
            "cwd must contain at most 4096 chars",
            path,
            request_id,
        );
    }
    if !(100..=3_600_000).contains(&timeout_ms) {
        return v4_bad_request(
            method,
            "timeoutMs must be between 100 and 3600000",
            path,
            request_id,
        );
    }
    let enabled = match def.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    };
    let normalized = json!({
        "checkerId": checker_id,
        "version": version,
        "label": label,
        "argv": argv_arr,
        "cwd": cwd,
        "pathGlobs": globs_arr,
        "timeoutMs": timeout_ms,
        "enabled": enabled,
    });
    let canon = serde_json::to_string(&normalized).unwrap_or_default();
    let digest = &sha256_hex(canon.as_bytes())[..24];
    let mut extra = Map::new();
    extra.insert("definition".to_owned(), normalized.clone());
    match brain_command(
        routes,
        "project_brain.checker.register",
        &project_path,
        owner,
        format!("project-checker-register:{checker_id}:{version}:{digest}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"checker": normalized}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_decision_promote(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "checkerRef",
            "decisionId",
            "path",
            "sourceConversationId",
            "sourceTurnId",
            "text",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(checker_ref) = parsed.get("checkerRef").and_then(Value::as_object) else {
        return v4_bad_request(method, "checkerRef is required", path, request_id);
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let raw_id = value_as_string(parsed.get("decisionId")).trim().to_owned();
    let decision_id = if raw_id.is_empty() {
        format!(
            "pd_{}",
            random_hex(10).unwrap_or_else(|_| "00000000000000000000".to_owned())
        )
    } else {
        raw_id
    };
    let text = value_as_string(parsed.get("text")).trim().to_owned();
    let source_conv = value_as_string(parsed.get("sourceConversationId"))
        .trim()
        .to_owned();
    let source_turn = value_as_string(parsed.get("sourceTurnId"))
        .trim()
        .to_owned();
    let checker_id = value_as_string(checker_ref.get("id"));
    let checker_version = json_i64(checker_ref.get("version"));
    if text.is_empty() {
        return v4_bad_request(method, "decision text is required", path, request_id);
    }
    if source_conv.is_empty() || source_turn.is_empty() {
        return v4_bad_request(
            method,
            "decision source conversation and turn are required",
            path,
            request_id,
        );
    }
    if decision_id.chars().count() > 128
        || text.chars().count() > 4000
        || source_conv.chars().count() > 256
        || source_turn.chars().count() > 256
    {
        return v4_bad_request(
            method,
            "decision fields exceed their size limits",
            path,
            request_id,
        );
    }
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let found_checker = projection
        .get("checkers")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|c| {
                c.get("checkerId").and_then(Value::as_str) == Some(checker_id.as_str())
                    && json_i64(c.get("version")) == checker_version
            })
        });
    if !found_checker {
        return v4_bad_request(method, "unknown checker version", path, request_id);
    }
    let decision = json!({
        "decisionId": decision_id,
        "text": text,
        "checkerRef": {"id": checker_id, "version": checker_version},
        "sourceConversationId": source_conv,
        "sourceTurnId": source_turn,
        "latestVerification": Value::Null,
    });
    let mut extra = Map::new();
    extra.insert("decision".to_owned(), decision.clone());
    match brain_command(
        routes,
        "project_brain.decision.promote",
        &project_path,
        owner,
        format!("project-decision-promote:{decision_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"decision": decision}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

async fn handle_coordination_reports_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["path", "conversationId", "bindingRevision", "turnId"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (Some(raw_path), Some(conv_id), Some(binding_rev), Some(turn_id)) = (
        parsed
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 4096),
        parsed
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
        parsed
            .get("bindingRevision")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1),
        parsed
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
    ) else {
        return v4_bad_request(
            method,
            "Invalid Coordinator report reportReadRequest",
            path,
            request_id,
        );
    };
    let project = normalize_project_path(raw_path.trim());
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }

    let head_key = report_head_key(owner, &project);
    let mut updated_or_noop = false;
    for _ in 0..REPORT_CAS_ATTEMPTS {
        let binding = match read_coordination_binding(routes, owner, &project).await {
            Ok(b) => b,
            Err(err) => return project_error_response(method, path, request_id, err),
        };
        if binding.availability != "available"
            || binding.conversation_id != conv_id
            || binding.revision != binding_rev
        {
            return v4_forbidden(method, "forbidden", path, request_id);
        }

        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(head_key.clone()));
        get_payload.insert("user_id".to_owned(), Value::from(owner));
        let raw = match routes.query("record.get", get_payload).await {
            Ok(val) => val,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if raw.is_null() {
            updated_or_noop = true;
            break;
        }
        let Some(row) = raw.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(version) = row
            .get("version")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1)
        else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(mut head) = row.get("value").and_then(Value::as_object).cloned() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(scope) = head.get("scope").and_then(Value::as_object) else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let scope_rev = json_i64(scope.get("bindingRevision"));
        if scope_rev > binding_rev {
            return v4_forbidden(method, "forbidden", path, request_id);
        }
        let scope_matches = scope.get("owner").and_then(Value::as_i64) == Some(owner)
            && scope.get("projectPath").and_then(Value::as_str) == Some(project.as_str())
            && scope.get("coordinatorId").and_then(Value::as_str) == Some(conv_id)
            && scope_rev == binding_rev;
        if !scope_matches {
            updated_or_noop = true;
            break;
        }
        let latest_turn = head
            .get("latest")
            .and_then(Value::as_object)
            .and_then(|l| l.get("turnId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let latest_ord = head
            .get("latest")
            .and_then(Value::as_object)
            .map(|l| json_i64(l.get("ordinal")))
            .unwrap_or(-1);
        let cur_read_ord = json_i64(head.get("readOrdinal"));
        if latest_turn != turn_id || latest_ord <= cur_read_ord {
            updated_or_noop = true;
            break;
        }
        head.insert("readOrdinal".to_owned(), Value::from(latest_ord));
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(head_key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(head));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cmd_id = format!(
            "coordinator-report-cas:{}",
            random_hex(16).unwrap_or_else(|_| request_id.to_owned())
        );
        match routes
            .command("record.put", put_payload, Some(cmd_id))
            .await
        {
            Ok(_) => {
                updated_or_noop = true;
                break;
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    if !updated_or_noop {
        let conflict = RouteStorageError::new(
            "database_conflict",
            "Report attention changed; refresh before retrying",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &conflict, path, request_id, false);
    }

    routes.notify_conv_changed(owner, conv_id, None, false);
    routes.notify_project_push(
        owner,
        &project,
        &json!({"projectKey": project, "kind": "coordinator_report"}),
    );

    match read_coordinator_reports(routes, owner, &project).await {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn handle_coordination_bind(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["path", "conversationId", "expectedRevision"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed.get("path").and_then(Value::as_str).unwrap_or("");
    let (project_path, key) = match coordination_identity(owner, raw_path) {
        Ok(pair) => pair,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let Some(conv_id) = parsed.get("conversationId").and_then(Value::as_str) else {
        return v4_bad_request(method, "Invalid conversationId", path, request_id);
    };
    if conv_id.chars().count() > 256 || conv_id != conv_id.trim() {
        return v4_bad_request(method, "Invalid conversationId", path, request_id);
    }
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return v4_bad_request(
            method,
            "expectedRevision must be a non-negative integer",
            path,
            request_id,
        );
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if cmd_id.is_empty() || cmd_id.chars().count() > 256 {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }

    if !conv_id.is_empty() {
        let current = match read_coordination_binding(routes, owner, &project_path).await {
            Ok(b) => b,
            Err(err) => return project_error_response(method, path, request_id, err),
        };
        if current.availability == "available" && current.conversation_id == conv_id {
            return v4_json_response(method, StatusCode::OK, &current.to_json(), request_id);
        }
        return v4_bad_request(
            method,
            "Create a new coordinator; existing conversations cannot be selected",
            path,
            request_id,
        );
    }

    let receipt_key = sha256_hex(format!("{key}\0{cmd_id}").as_bytes());
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "user_id": owner,
            "projectPath": project_path,
            "conversationId": "",
        }),
    );
    put_payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    if let Err(err) = routes
        .command(
            "record.put",
            put_payload,
            Some(format!("project-coordination:{receipt_key}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }

    match read_coordination_binding(routes, owner, &project_path).await {
        Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

// ── Wave 5 Project Browse, Mkdir & Coordination Surface ──────────────

fn require_scope_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    scope: &str,
    request_id: &str,
) -> Result<i64, Box<Response<BoxBody>>> {
    let Some(ctx) = principal else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    let Some(owner) = require_owner_id(Some(ctx)) else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    if !ctx.has_scope(scope) {
        return Err(Box::new(v4_forbidden(
            method,
            &format!("Missing required scope: {scope}"),
            path,
            request_id,
        )));
    }
    Ok(owner)
}

fn abs_lexical_path(raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    let candidate = PathBuf::from(expanded);
    let base = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(candidate)
    };
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

fn is_forbidden_create_path(abs_path: &str) -> bool {
    if abs_path.is_empty() {
        return true;
    }
    let norm = abs_lexical_path(abs_path);
    let p = norm.to_string_lossy();
    let p_cmp = if p.len() > 1 && !(p.len() == 3 && p.as_bytes()[1] == b':') {
        p.trim_end_matches('/')
    } else {
        p.as_ref()
    };
    for forb in FORBIDDEN_CREATE_ROOTS {
        let forb_cmp = if forb.len() > 1 && !(forb.len() == 3 && forb.as_bytes()[1] == b':') {
            forb.trim_end_matches('/')
        } else {
            forb
        };
        if p_cmp == forb_cmp {
            return true;
        }
        if FORBIDDEN_DESCENDANT_ROOTS.contains(&forb) {
            let prefix = format!("{forb}/");
            if p_cmp.starts_with(&prefix) {
                return true;
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && home != "~" {
            let home_cmp = home.trim_end_matches('/');
            let home_cmp = if home_cmp.is_empty() { "/" } else { home_cmp };
            if p_cmp == home_cmp {
                return true;
            }
        }
    }
    false
}

// ── Wave 5.1: POST /api/v4/project/browse ────────────────────────────

async fn handle_browse(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, true, false, Some(&["path", "showHidden"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (path_arg, show_hidden) = match parse_browse_request(&parsed) {
        Ok(params) => params,
        Err(detail) => return v4_bad_request(method, detail, path, request_id),
    };
    match browse_directory(path_arg, show_hidden).await {
        Ok(value) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Err(detail) => v4_bad_request(method, &detail, path, request_id),
    }
}

pub(crate) fn parse_browse_request(
    params: &Map<String, Value>,
) -> Result<(Option<String>, bool), &'static str> {
    if params.keys().any(|key| !matches!(key.as_str(), "path" | "showHidden")) {
        return Err("Unknown project browse parameter");
    }
    let path = match params.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => {
            if path.chars().count() > BROWSE_PATH_MAX_CHARS || path.contains('\0') {
                return Err("path exceeds the project browse limit");
            }
            let path = path.trim();
            (!path.is_empty()).then(|| path.to_owned())
        }
        _ => return Err("path must be a string"),
    };
    let show_hidden = match params.get("showHidden") {
        None => false,
        Some(Value::Bool(show_hidden)) => *show_hidden,
        _ => return Err("showHidden must be a boolean"),
    };
    Ok((path, show_hidden))
}

async fn browse_directory(req_path: Option<String>, show_hidden: bool) -> Result<Value, String> {
    start_browse_directory(req_path, show_hidden)
        .await
        .unwrap_or_else(|_| Err("Unable to browse directory".to_owned()))
}

pub(crate) fn start_browse_directory(
    req_path: Option<String>,
    show_hidden: bool,
) -> tokio::task::JoinHandle<Result<Value, String>> {
    tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let raw_target = match req_path.as_deref() {
            None | Some("~") => std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()),
            Some(s) => s.to_owned(),
        };
        let abs_path_buf = abs_lexical_path(&raw_target);
        let abs_path = abs_path_buf.to_string_lossy().into_owned();
        if !abs_path_buf.is_dir() {
            return Err(format!("Not a directory: {abs_path}"));
        }
        let parent_str = abs_path_buf
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| abs_path.clone());
        let parent_val = if parent_str != abs_path {
            Value::String(parent_str)
        } else {
            Value::Null
        };

        let entries = std::fs::read_dir(&abs_path_buf)
            .map_err(|_| format!("Unable to browse: {abs_path}"))?;
        let mut dirs: Vec<(String, Map<String, Value>)> = Vec::new();
        let mut files_count: usize = 0;
        let mut truncated = false;
        let mut scanned_entries: usize = 0;
        let mut response_bytes = abs_path.len() + 256;

        for entry_res in entries {
            if scanned_entries >= PROJECT_BROWSE_MAX_ENTRIES {
                truncated = true;
                break;
            }
            scanned_entries += 1;
            let Ok(entry) = entry_res else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                if !show_hidden && name.starts_with('.') {
                    continue;
                }
                if dirs.len() >= PROJECT_BROWSE_MAX_DIRS {
                    truncated = true;
                    break;
                }
                let entry_path = entry.path().to_string_lossy().into_owned();
                let entry_bytes = name.len() + entry_path.len() + 128;
                if response_bytes + entry_bytes > PROJECT_BROWSE_RESPONSE_BYTES {
                    truncated = true;
                    break;
                }
                let mut item = Map::new();
                let hidden = name.starts_with('.');
                let sort_key = name.to_lowercase();
                item.insert("name".to_owned(), Value::String(name));
                item.insert("path".to_owned(), Value::String(entry_path));
                item.insert("itemCount".to_owned(), Value::from(0));
                item.insert("hasCode".to_owned(), Value::Bool(false));
                item.insert("hidden".to_owned(), Value::Bool(hidden));
                item.insert("detailsDeferred".to_owned(), Value::Bool(true));
                dirs.push((sort_key, item));
                response_bytes += entry_bytes;
            } else if ft.is_file() {
                files_count += 1;
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let dirs_val: Vec<Value> = dirs.into_iter().map(|(_, m)| Value::Object(m)).collect();
        Ok(json!({
            "path": abs_path,
            "parent": parent_val,
            "dirs": dirs_val,
            "filesCount": files_count,
            "showHidden": show_hidden,
            "truncated": truncated,
            "scannedEntries": scanned_entries,
            "countsExact": !truncated,
        }))
    })
}

// ── Wave 5.2: POST /api/v4/project/mkdir ─────────────────────────────

async fn handle_mkdir(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name", "parent"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let parent = parsed
        .get("parent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if parent.is_empty() {
        return v4_bad_request(method, "parent is required", path, request_id);
    }
    if name.is_empty() {
        return v4_bad_request(method, "name is required", path, request_id);
    }

    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let abs_parent_buf = abs_lexical_path(&parent);
        let abs_parent = abs_parent_buf.to_string_lossy().into_owned();
        if !abs_parent_buf.is_dir() {
            return Err(format!("Not a directory: {abs_parent}"));
        }
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Err("Invalid folder name — use a single name without slashes".to_owned());
        }
        let abs_path_buf = abs_parent_buf.join(&name);
        if abs_path_buf.parent() != Some(abs_parent_buf.as_path()) {
            return Err("Invalid folder name".to_owned());
        }
        let abs_path = abs_path_buf.to_string_lossy().into_owned();
        if is_forbidden_create_path(&abs_path) {
            return Err(format!(
                "Refusing to create a folder at a system path: {abs_path}"
            ));
        }
        if abs_path_buf.exists() || std::fs::symlink_metadata(&abs_path_buf).is_ok() {
            return Err(format!("Already exists: {name}"));
        }
        match std::fs::create_dir(&abs_path_buf) {
            Ok(()) => Ok(json!({
                "path": abs_path,
                "name": name,
                "parent": abs_parent,
            })),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(format!("Permission denied: {abs_parent}"))
            }
            Err(err) => Err(format!("Cannot create folder: {err}")),
        }
    })
    .await
    .unwrap_or_else(|_| Err("Cannot create folder".to_owned()));

    match result {
        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
        Err(msg) => v4_bad_request(method, &msg, path, request_id),
    }
}

// ── Wave 5.3: POST /api/v4/project/coordination/create ───────────────

async fn handle_coordination_create(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["expectedRevision", "folderId", "path"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_path.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let folder_id = parsed
        .get("folderId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    // Verify folder ownership and project membership via `data/config/folders.json`.
    let Ok(folders_list) = crate::routes::folders::list_owned_folders(routes, owner).await else {
        return v4_internal_error(method, "Internal server error", path, request_id);
    };
    let folder = folders_list.into_iter().find(|row| {
        row.get("id").and_then(Value::as_str) == Some(folder_id.as_str()) && !folder_id.is_empty()
    });
    let Some(folder_obj) = folder.as_ref().and_then(Value::as_object) else {
        return v4_forbidden(method, "forbidden", path, request_id);
    };
    let mut folder_paths: Vec<String> = folder_obj
        .get("projectPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(normalize_project_path)
                .collect()
        })
        .unwrap_or_default();
    if folder_paths.is_empty() {
        let single = folder_obj
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        folder_paths.push(normalize_project_path(single));
    }
    let norm_path = normalize_project_path(raw_path);
    if !folder_paths.iter().any(|p| p == &norm_path) {
        return v4_bad_request(
            method,
            "Project does not belong to the selected folder",
            path,
            request_id,
        );
    }

    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if cmd_id.is_empty() || cmd_id.chars().count() > 256 {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }

    let (project_path, key) = match coordination_identity(owner, &norm_path) {
        Ok(pair) => pair,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let current = match read_coordination_binding(routes, owner, &project_path).await {
        Ok(b) => b,
        Err(err) => return project_error_response(method, path, request_id, err),
    };

    if current.availability != "available" {
        // Mirror `_ensure_project_router` -> `bindings.provision(..., command_id='route-to-project')`.
        let identity =
            &sha256_hex(format!("{key}\0{}\0route-to-project", current.revision).as_bytes())[..32];
        let conv_id = format!("coordinator-{identity}");
        let mut get_p = Map::new();
        get_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        get_p.insert("include_messages".to_owned(), Value::Bool(false));
        let mut existing = match routes.query("conversation.get", get_p.clone()).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if existing.is_null() {
            let mut create_p = Map::new();
            create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
            create_p.insert("user_id".to_owned(), Value::from(owner));
            create_p.insert(
                "title".to_owned(),
                Value::String(PROJECT_ROUTER_TITLE.to_owned()),
            );
            create_p.insert(
                "settings".to_owned(),
                json!({
                    "folderId": folder_id,
                    "projectPath": project_path,
                    PROVISION_SETTING: identity,
                }),
            );
            if let Err(err) = routes
                .command(
                    "conversation.create",
                    create_p,
                    Some(format!("coordinator-provision:{identity}")),
                )
                .await
            {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            existing = match routes.query("conversation.get", get_p).await {
                Ok(v) => v,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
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
        let marker_ok = actual_settings.is_some_and(|s| {
            s.get("projectPath").and_then(Value::as_str) == Some(project_path.as_str())
                && s.get(PROVISION_SETTING).and_then(Value::as_str) == Some(identity)
        });
        if !marker_ok {
            return v4_conflict(
                method,
                "Coordinator provision identity is not ours",
                path,
                request_id,
            );
        }
        let receipt_key = sha256_hex(format!("{key}\0provision:{identity}").as_bytes());
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(COORDINATION_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key));
        put_p.insert(
            "value".to_owned(),
            json!({
                "user_id": owner,
                "projectPath": project_path,
                "conversationId": conv_id,
            }),
        );
        put_p.insert("expected_version".to_owned(), Value::from(current.revision));
        if let Err(err) = routes
            .command(
                "record.put",
                put_p,
                Some(format!("project-coordination:{receipt_key}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        return match read_coordination_binding(routes, owner, &project_path).await {
            Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
            Err(err) => project_error_response(method, path, request_id, err),
        };
    }

    // Available Router already exists: replace only at exact current `expectedRevision`.
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return v4_bad_request(
            method,
            "expectedRevision must be a non-negative integer",
            path,
            request_id,
        );
    };
    if folder_id.is_empty() || folder_id.chars().count() > 256 || folder_id != folder_id.trim() {
        return v4_bad_request(method, "Invalid folderId", path, request_id);
    }
    if expected_rev < current.revision {
        return v4_json_response(method, StatusCode::OK, &current.to_json(), request_id);
    }
    if expected_rev != current.revision {
        return v4_conflict(
            method,
            "Project coordinator binding changed",
            path,
            request_id,
        );
    }
    let identity = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let conv_id = format!("coordinator-{identity}");
    let mut check_p = Map::new();
    check_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    check_p.insert("user_id".to_owned(), Value::from(owner));
    check_p.insert("include_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", check_p).await {
        Ok(Value::Null) => {}
        Ok(_) => {
            return v4_conflict(
                method,
                "Coordinator creation identity already exists",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    let now = now_millis();
    let mut create_p = Map::new();
    create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    create_p.insert("user_id".to_owned(), Value::from(owner));
    create_p.insert(
        "title".to_owned(),
        Value::String(PROJECT_ROUTER_TITLE.to_owned()),
    );
    create_p.insert("created_at".to_owned(), Value::from(now));
    create_p.insert("updated_at".to_owned(), Value::from(now));
    create_p.insert(
        "settings".to_owned(),
        json!({"projectPath": project_path, "folderId": folder_id}),
    );
    if let Err(err) = routes
        .command(
            "conversation.create",
            create_p,
            Some(format!("coordinator-create:{identity}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let receipt_key = sha256_hex(format!("{key}\0create:{identity}").as_bytes());
    let mut put_p = Map::new();
    put_p.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    put_p.insert("key".to_owned(), Value::String(key));
    put_p.insert(
        "value".to_owned(),
        json!({
            "user_id": owner,
            "projectPath": project_path,
            "conversationId": conv_id,
        }),
    );
    put_p.insert("expected_version".to_owned(), Value::from(expected_rev));
    if let Err(err) = routes
        .command(
            "record.put",
            put_p,
            Some(format!("project-coordination:{receipt_key}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    match read_coordination_binding(routes, owner, &project_path).await {
        Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

// ── Base64url + Python JSON Digest Helpers for Wave 5 Coordination ───

fn b64url_encode_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        _ => {}
    }
    out
}

fn b64url_decode_no_pad(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in trimmed.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (buf & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn write_py_json_val(val: &Value, compact: bool, ensure_ascii: bool, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if ensure_ascii {
                out.push_str(&python_ascii_json_string(s));
            } else {
                out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()));
            }
        }
        Value::Array(items) => {
            out.push('[');
            let sep = if compact { "," } else { ", " };
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json_val(item, compact, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let sep = if compact { "," } else { ", " };
            let kv_sep = if compact { ":" } else { ": " };
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json_val(&Value::String(k.clone()), compact, ensure_ascii, out);
                out.push_str(kv_sep);
                write_py_json_val(v, compact, ensure_ascii, out);
            }
            out.push('}');
        }
    }
}

fn py_json_dumps_str(val: &Value, compact: bool, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_py_json_val(val, compact, ensure_ascii, &mut out);
    out
}

fn py_val_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn progress_head_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps_str(&Value::String(project.to_owned()), false, false);
    format!("{owner}:{}", sha256_hex(raw.as_bytes()))
}

fn task_history_digest_parts(parts: &[Value]) -> String {
    let raw = py_json_dumps_str(&Value::Array(parts.to_vec()), false, false);
    sha256_hex(raw.as_bytes())
}

fn task_history_scope_prefix(owner: i64, project: &str, coord_id: &str, rev: i64) -> String {
    let d = task_history_digest_parts(&[
        Value::String(project.to_owned()),
        Value::String(coord_id.to_owned()),
        Value::from(rev),
    ]);
    format!("{owner}:{d}:")
}

fn report_links_prefix(owner: i64, project: &str, coord_id: &str) -> String {
    let d = task_history_digest_parts(&[
        Value::String(project.to_owned()),
        Value::String(coord_id.to_owned()),
    ]);
    format!("{owner}:{d}:")
}

fn history_page_fingerprint(group: Option<&str>, needle: &str) -> String {
    task_history_digest_parts(&[
        Value::String("history-page".to_owned()),
        Value::String(group.unwrap_or("").to_owned()),
        Value::String(needle.to_owned()),
    ])[..16]
        .to_owned()
}

fn is_lower_hex_exact(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ── Wave 5.4: GET/HEAD /api/v4/project/coordination/conversations ────

fn project_conv_scope_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps_str(&json!([owner, project]), true, true);
    sha256_hex(raw.as_bytes())
}

fn project_conv_encode_cursor(scope: &str, updated_at: i64, id: &str) -> String {
    let raw = py_json_dumps_str(&json!([scope, 1, updated_at, id]), true, true);
    b64url_encode_no_pad(raw.as_bytes())
}

fn project_conv_decode_cursor(
    cursor: Option<&str>,
    scope: &str,
) -> Result<(Option<i64>, String), String> {
    let Some(c) = cursor.filter(|s| !s.is_empty()) else {
        return Ok((None, String::new()));
    };
    if c.chars().count() > 1024 {
        return Err("Invalid project conversation cursor".to_owned());
    }
    let raw =
        b64url_decode_no_pad(c).ok_or_else(|| "Invalid project conversation cursor".to_owned())?;
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|_| "Invalid project conversation cursor".to_owned())?;
    let arr = val
        .as_array()
        .ok_or_else(|| "Invalid project conversation cursor".to_owned())?;
    if arr.len() != 4 || arr[0].as_str() != Some(scope) || is_strict_int(&arr[1]) != Some(1) {
        return Err("Invalid project conversation cursor".to_owned());
    }
    let Some(ts) = is_strict_int(&arr[2]).filter(|&n| n >= 0) else {
        return Err("Invalid project conversation cursor".to_owned());
    };
    let Some(id) = arr[3].as_str().filter(|s| {
        let n = s.chars().count();
        (1..=256).contains(&n)
    }) else {
        return Err("Invalid project conversation cursor".to_owned());
    };
    Ok((Some(ts), id.to_owned()))
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(*resp),
    };
    let project = normalize_project_path(&raw_path);
    if project.is_empty() {
        return Some(v4_bad_request(
            method,
            "A project path is required",
            path,
            request_id,
        ));
    }
    let cursor = query_param(query, "cursor");
    let scope = project_conv_scope_key(owner, &project);
    let (timestamp, identity) = match project_conv_decode_cursor(cursor.as_deref(), &scope) {
        Ok(pair) => pair,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };

    let mut list_p = Map::new();
    list_p.insert("user_id".to_owned(), Value::from(owner));
    list_p.insert("catalog_page".to_owned(), Value::Bool(true));
    list_p.insert("include_messages".to_owned(), Value::Bool(false));
    list_p.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    list_p.insert("limit".to_owned(), Value::from(COORD_CONVS_PAGE_SIZE));
    list_p.insert("before_id".to_owned(), Value::String(identity.clone()));
    if let Some(ts) = timestamp {
        list_p.insert("before_updated_at".to_owned(), Value::from(ts));
    }
    list_p.insert(
        "settings_keys".to_owned(),
        json!([
            "projectPath",
            "_coordinatorSource",
            "archived",
            "readOnly",
            "folderId"
        ]),
    );

    let page_raw = match routes.query("conversation.list", list_p).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let page_obj = page_raw.as_object()?;
    let items = page_obj
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_more = page_obj
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Fetch live busy conversation IDs from worker_job.active.list.
    let mut busy_ids: HashSet<String> = HashSet::new();
    let mut wq = Map::new();
    wq.insert("user_id".to_owned(), Value::from(owner));
    wq.insert("task_kinds".to_owned(), json!(["conversation-attempt"]));
    if let Ok(Value::Array(jobs)) = routes.query("worker_job.active.list", wq).await {
        for job in jobs {
            if let Some(cid) = job
                .get("conversation_id")
                .or_else(|| job.get("conversationId"))
                .and_then(Value::as_str)
            {
                busy_ids.insert(cid.to_owned());
            }
        }
    }

    let mut rows = Vec::new();
    for row in &items {
        let settings = row.get("settings").and_then(Value::as_object);
        let archived = py_val_truthy(settings.and_then(|s| s.get("archived")));
        let read_only = py_val_truthy(settings.and_then(|s| s.get("readOnly")));
        let row_proj = settings
            .and_then(|s| s.get("projectPath"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if archived || read_only || normalize_project_path(row_proj) != project {
            continue;
        }
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        // A matching project row without a recorded coordinator is not a
        // member of any coordinator group. Never fall through to a missing
        // proxy for it: the Rust-only server answered the router/watchdog
        // paths HTTP 404 and the office retried the stream forever
        // (2026-12-04). The lead's own pinned entry is not in this page.
        let Some(source) = settings
            .and_then(|s| s.get("_coordinatorSource"))
            .filter(|v| py_val_truthy(Some(v)))
        else {
            continue;
        };
        let coord_id = source
            .as_str()
            .filter(|s| {
                let n = s.chars().count();
                n > 0 && n <= 256
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let folder_id = settings
            .and_then(|s| s.get("folderId"))
            .and_then(Value::as_str)
            .filter(|s| {
                let n = s.chars().count();
                n > 0 && n <= 512
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let title_raw = row
            .get("title")
            .filter(|v| py_val_truthy(Some(v)))
            .and_then(Value::as_str)
            .unwrap_or(id);
        let title: String = title_raw.chars().take(200).collect();
        let turn_count = row
            .get("msg_count")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let created_at = row
            .get("created_at")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let updated_at = row
            .get("updated_at")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let mut entry = Map::new();
        entry.insert("conversationId".to_owned(), Value::String(id.to_owned()));
        entry.insert("title".to_owned(), Value::String(title));
        entry.insert("turnCount".to_owned(), Value::from(turn_count));
        entry.insert("createdAt".to_owned(), Value::from(created_at));
        entry.insert("updatedAt".to_owned(), Value::from(updated_at));
        entry.insert("coordinatorId".to_owned(), coord_id);
        entry.insert("folderId".to_owned(), folder_id);
        if busy_ids.contains(id) {
            entry.insert("busy".to_owned(), Value::Bool(true));
        }
        rows.push(Value::Object(entry));
    }

    let next_cursor = if has_more {
        let last = items.last()?;
        let last_ts = last.get("updated_at").and_then(is_strict_int)?;
        let last_id = last.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(prev_ts) = timestamp {
            if (last_ts, last_id) >= (prev_ts, identity.as_str()) {
                return None;
            }
        }
        Value::String(project_conv_encode_cursor(&scope, last_ts, last_id))
    } else {
        Value::Null
    };
    let coverage = if next_cursor.is_null() {
        "complete"
    } else {
        "page"
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "conversations": rows,
            "nextCursor": next_cursor,
            "coverage": coverage,
        }),
        request_id,
    ))
}

// ── Shared Progress Head & Committed Task History Helpers ────────────

struct ProgressCurrentState {
    binding: CoordinationBinding,
    head: Option<Map<String, Value>>,
}

async fn read_progress_current(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<ProgressCurrentState, ProjectRouteError> {
    let binding = read_coordination_binding(routes, owner, project).await?;
    if binding.availability != "available" || binding.conversation_id.is_empty() {
        return Ok(ProgressCurrentState {
            binding,
            head: None,
        });
    }
    let key = progress_head_key(owner, project);
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
    );
    gp.insert("key".to_owned(), Value::String(key));
    let raw = routes.query("record.get", gp).await?;
    let head = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
        .filter(|val| {
            val.get("scope")
                .and_then(Value::as_object)
                .is_some_and(|s| {
                    s.get("owner").and_then(is_strict_int) == Some(owner)
                        && s.get("projectPath").and_then(Value::as_str) == Some(project)
                        && s.get("coordinatorId").and_then(Value::as_str)
                            == Some(binding.conversation_id.as_str())
                        && s.get("bindingRevision").and_then(is_strict_int)
                            == Some(binding.revision)
                })
        })
        .cloned();
    Ok(ProgressCurrentState { binding, head })
}

fn task_history_is_indexed(row: Option<&Value>, committed: &Value) -> bool {
    let Some(row) = row.filter(|v| !v.is_null()) else {
        return false;
    };
    let row_rev = row.get("changedRevision").and_then(is_strict_int);
    let com_rev = committed.get("changedRevision").and_then(is_strict_int);
    if row_rev != com_rev {
        return row_rev > com_rev;
    }
    let strip = |v: &Value| {
        let mut m = v.as_object().cloned().unwrap_or_default();
        m.remove("translation");
        m
    };
    strip(row) == strip(committed)
}

fn build_task_history_entry(
    record: &Value,
    board: Option<&Value>,
    task: Option<&Value>,
    now_ms: i64,
) -> Value {
    let mut entry = Map::new();
    for name in [
        "key",
        "title",
        "formerTitles",
        "status",
        "progress",
        "reason",
        "blocker",
        "due",
        "dueAt",
        "firstSeenAt",
        "lastSeenAt",
        "changedAt",
        "departedAt",
        "completedAt",
        "lastAssignmentId",
    ] {
        if let Some(val) = record.get(name) {
            entry.insert(name.to_owned(), val.clone());
        }
    }
    if let Some(t) = task {
        let updated_at = board
            .and_then(|b| b.get("updatedAt"))
            .and_then(is_strict_int)
            .unwrap_or(0);
        if let Some(title) = t.get("title") {
            entry.insert("title".to_owned(), title.clone());
        }
        if let Some(status) = t.get("status") {
            entry.insert("status".to_owned(), status.clone());
        }
        if let Some(progress) = t.get("progress") {
            entry.insert("progress".to_owned(), progress.clone());
        } else {
            entry.remove("progress");
        }
        if let Some(reason) = t.get("reason") {
            entry.insert("reason".to_owned(), reason.clone());
        } else {
            entry.remove("reason");
        }
        if let Some(blocker) = t.get("blocker") {
            entry.insert("blocker".to_owned(), blocker.clone());
        } else {
            entry.remove("blocker");
        }
        if let Some(due) = t.get("due") {
            entry.insert("due".to_owned(), due.clone());
        } else {
            entry.remove("due");
            entry.remove("dueAt");
        }
        entry.remove("departedAt");
        entry.insert("lastSeenAt".to_owned(), Value::from(updated_at));
    } else if let Some(tr) = record.get("translation") {
        entry.insert("translation".to_owned(), tr.clone());
    }
    entry.insert("onBoard".to_owned(), Value::Bool(task.is_some()));
    let status = entry
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let dropped = task.is_none() && matches!(status.as_str(), "pending" | "in_progress");
    entry.insert("dropped".to_owned(), Value::Bool(dropped));
    if let Some(due_at) = entry.get("dueAt").and_then(is_strict_int) {
        let outcome = if status == "cancelled" {
            "withdrawn"
        } else if status == "completed" {
            let completed_at = entry
                .get("completedAt")
                .or_else(|| entry.get("changedAt"))
                .and_then(is_strict_int)
                .unwrap_or(0);
            if completed_at <= due_at {
                "met"
            } else {
                "missed"
            }
        } else if now_ms > due_at {
            "missed"
        } else {
            "open"
        };
        entry.insert("dueOutcome".to_owned(), Value::String(outcome.to_owned()));
    }
    Value::Object(entry)
}

async fn load_committed_history_entries(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conversation_filter: Option<&str>,
) -> Result<Option<(CoordinationBinding, Option<Map<String, Value>>, Vec<Value>)>, ProjectRouteError>
{
    let state = read_progress_current(routes, owner, project).await?;
    let Some(ref head) = state.head else {
        return Ok(Some((state.binding, None, Vec::new())));
    };
    if let Some(cid) = conversation_filter {
        if state.binding.conversation_id != cid {
            return Ok(Some((state.binding, None, Vec::new())));
        }
    }
    let Some(board) = head.get("board") else {
        return Ok(Some((state.binding, state.head, Vec::new())));
    };
    let Some(task_keys) = head.get("taskKeys").and_then(Value::as_array) else {
        // Legacy head without taskKeys: fall through to Python's SequenceMatcher/transcript fallback.
        return Ok(None);
    };
    // If any board task has `due` without precomputed `dueAt` on record, fall through for ISO parser.
    if board
        .get("tasks")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|t| t.get("due").is_some()))
    {
        return Ok(None);
    }

    let prefix = task_history_scope_prefix(
        owner,
        project,
        &state.binding.conversation_id,
        state.binding.revision,
    );
    let mut shown: HashMap<String, Value> = HashMap::new();
    let mut after = String::new();
    loop {
        let mut lp = Map::new();
        lp.insert(
            "namespace".to_owned(),
            Value::String(PROGRESS_HISTORY_NAMESPACE.to_owned()),
        );
        lp.insert("prefix".to_owned(), Value::String(prefix.clone()));
        lp.insert("limit".to_owned(), Value::from(1000));
        if !after.is_empty() {
            lp.insert("after_key".to_owned(), Value::String(after.clone()));
        }
        let rows = routes.query("record.list", lp).await?;
        let arr = rows.as_array().cloned().unwrap_or_default();
        let count = arr.len();
        for row in &arr {
            let rkey = row.get("key").and_then(Value::as_str).unwrap_or("");
            let Some(val) = row.get("value") else {
                continue;
            };
            let short_key = rkey.strip_prefix(&prefix).unwrap_or(rkey).to_owned();
            shown.insert(short_key, val.clone());
        }
        if count < 1000 {
            break;
        }
        after = arr
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if after.is_empty() {
            break;
        }
    }

    let board_rev = board.get("revision").and_then(is_strict_int).unwrap_or(0);
    shown.retain(|_, rec| {
        rec.get("changedRevision")
            .and_then(is_strict_int)
            .unwrap_or(0)
            <= board_rev
    });
    if let Some(deltas) = head.get("historyDelta").and_then(Value::as_array) {
        for rec in deltas {
            if let Some(k) = rec.get("key").and_then(Value::as_str) {
                if !task_history_is_indexed(shown.get(k), rec) {
                    shown.insert(k.to_owned(), rec.clone());
                }
            }
        }
    }
    let board_tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut on_board: HashMap<String, Value> = HashMap::new();
    for (kval, tval) in task_keys.iter().zip(board_tasks.iter()) {
        if let Some(k) = kval.as_str() {
            on_board.insert(k.to_owned(), tval.clone());
        }
    }
    let now = now_millis();
    let updated_at = board.get("updatedAt").and_then(is_strict_int).unwrap_or(0);
    let mut entries: Vec<Value> = shown
        .iter()
        .map(|(k, rec)| build_task_history_entry(rec, Some(board), on_board.get(k), now))
        .collect();
    for (k, task) in &on_board {
        if !shown.contains_key(k) {
            let synth = json!({
                "key": k,
                "title": task.get("title").cloned().unwrap_or(Value::Null),
                "status": task.get("status").cloned().unwrap_or(Value::Null),
                "firstSeenAt": updated_at,
                "lastSeenAt": updated_at,
                "changedAt": updated_at,
            });
            entries.push(build_task_history_entry(
                &synth,
                Some(board),
                Some(task),
                now,
            ));
        }
    }
    Ok(Some((state.binding, state.head, entries)))
}

// ── Wave 5.5: GET/HEAD /api/v4/project/coordination/progress/history ─

fn parse_history_cursor(
    cursor: &str,
    group: Option<&str>,
    needle: &str,
) -> Result<(i64, i64, String), String> {
    let parts: Vec<&str> = cursor.split('.').collect();
    if parts.len() != 4 {
        return Err("cursor does not belong to this history query".to_owned());
    }
    if !parts[0].bytes().all(|b| b.is_ascii_digit())
        || parts[0].is_empty()
        || !parts[1].bytes().all(|b| b.is_ascii_digit())
        || parts[1].is_empty()
        || !is_lower_hex_exact(parts[2], 32)
        || !is_lower_hex_exact(parts[3], 16)
    {
        return Err("cursor does not belong to this history query".to_owned());
    }
    if parts[3] != history_page_fingerprint(group, needle) {
        return Err("cursor does not belong to this history query".to_owned());
    }
    let rank: i64 = parts[0]
        .parse()
        .map_err(|_| "cursor does not belong to this history query".to_owned())?;
    let changed: i64 = parts[1]
        .parse()
        .map_err(|_| "cursor does not belong to this history query".to_owned())?;
    Ok((rank, -changed, parts[2].to_owned()))
}

fn history_entry_group(entry: &Value) -> &str {
    if entry.get("dropped") == Some(&Value::Bool(true)) {
        "dropped"
    } else {
        entry.get("status").and_then(Value::as_str).unwrap_or("")
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_progress_history(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(*resp),
    };
    let project = normalize_project_path(&raw_path);
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let group_opt = query_param(query, "group").filter(|s| !s.is_empty());
    if let Some(ref g) = group_opt {
        if !PROGRESS_HISTORY_GROUPS.contains(&g.as_str()) {
            return Some(v4_bad_request(
                method,
                &format!(
                    "group must be one of {}",
                    PROGRESS_HISTORY_GROUPS.join(", ")
                ),
                path,
                request_id,
            ));
        }
    }
    let q_raw = query_param(query, "q").unwrap_or_default();
    let needle = collapse_ws(&q_raw).to_lowercase();
    let cursor_opt = query_param(query, "cursor").filter(|s| !s.is_empty());
    let after = match cursor_opt.as_deref() {
        None => None,
        Some(c) => match parse_history_cursor(c, group_opt.as_deref(), &needle) {
            Ok(key) => Some(key),
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        },
    };

    let loaded = match load_committed_history_entries(routes, owner, &project, None).await {
        Ok(Some(tuple)) => tuple,
        Ok(None) => return None,
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    let (binding, head_opt, entries) = loaded;
    let translation = head_opt.as_ref().and_then(|h| h.get("translation"));

    let mut shown_as: HashMap<String, String> = HashMap::new();
    if let Some(texts) = translation
        .and_then(|t| t.get("texts"))
        .and_then(Value::as_array)
    {
        for item in texts {
            if let (Some(src), Some(txt)) = (
                item.get("source").and_then(Value::as_str),
                item.get("text").and_then(Value::as_str),
            ) {
                shown_as.insert(src.to_owned(), txt.to_owned());
            }
        }
    }
    let filtered: Vec<Value> = if needle.is_empty() {
        entries
    } else {
        entries
            .into_iter()
            .filter(|entry| {
                let mut written = vec![
                    entry.get("title").and_then(Value::as_str).unwrap_or(""),
                    entry.get("progress").and_then(Value::as_str).unwrap_or(""),
                    entry.get("reason").and_then(Value::as_str).unwrap_or(""),
                ];
                if let Some(former) = entry.get("formerTitles").and_then(Value::as_array) {
                    for f in former {
                        if let Some(s) = f.as_str() {
                            written.push(s);
                        }
                    }
                }
                if written.iter().any(|t| t.to_lowercase().contains(&needle)) {
                    return true;
                }
                if let Some(own) = entry
                    .get("translation")
                    .and_then(|tr| tr.get("texts"))
                    .and_then(Value::as_array)
                {
                    if own.iter().any(|item| {
                        item.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.to_lowercase().contains(&needle))
                    }) {
                        return true;
                    }
                }
                written.iter().any(|t| {
                    shown_as
                        .get(*t)
                        .is_some_and(|tr| tr.to_lowercase().contains(&needle))
                })
            })
            .collect()
    };

    let mut counts = Map::new();
    for g in PROGRESS_HISTORY_GROUPS {
        counts.insert(g.to_owned(), Value::from(0));
    }
    for entry in &filtered {
        let g = history_entry_group(entry);
        if let Some(c) = counts.get_mut(g) {
            *c = Value::from(c.as_i64().unwrap_or(0) + 1);
        }
    }
    let mut scoped: Vec<Value> = match group_opt.as_deref() {
        Some(g) => filtered
            .into_iter()
            .filter(|e| history_entry_group(e) == g)
            .collect(),
        None => filtered,
    };
    let rank_of = |g: &str| -> i64 {
        PROGRESS_HISTORY_GROUPS
            .iter()
            .position(|&x| x == g)
            .unwrap_or(0) as i64
    };
    let order_key = |entry: &Value| -> (i64, i64, String) {
        let r = rank_of(history_entry_group(entry));
        let ch = entry.get("changedAt").and_then(is_strict_int).unwrap_or(0);
        let k = entry
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        (r, -ch, k)
    };
    scoped.sort_by_key(order_key);
    if let Some(after_key) = after {
        scoped.retain(|e| order_key(e) > after_key);
    }
    let has_more = scoped.len() > PROGRESS_HISTORY_PAGE_SIZE;
    let page_tasks: Vec<Value> = scoped
        .into_iter()
        .take(PROGRESS_HISTORY_PAGE_SIZE)
        .collect();
    let next_cursor = if has_more {
        page_tasks.last().map(|last| {
            let (rank, neg_ch, key) = order_key(last);
            Value::String(format!(
                "{rank}.{}.{key}.{}",
                -neg_ch,
                history_page_fingerprint(group_opt.as_deref(), &needle)
            ))
        })
    } else {
        None
    };

    let mut page = Map::new();
    page.insert("projectPath".to_owned(), Value::String(project));
    page.insert(
        "conversationId".to_owned(),
        Value::String(binding.conversation_id),
    );
    page.insert("bindingRevision".to_owned(), Value::from(binding.revision));
    page.insert("recorded".to_owned(), Value::Bool(true));
    page.insert("counts".to_owned(), Value::Object(counts));
    page.insert("tasks".to_owned(), Value::Array(page_tasks));
    page.insert(
        "nextCursor".to_owned(),
        next_cursor.clone().unwrap_or(Value::Null),
    );
    page.insert(
        "coverage".to_owned(),
        Value::String(
            if next_cursor.is_some() {
                "page"
            } else {
                "complete"
            }
            .to_owned(),
        ),
    );
    if let Some(tr) = translation.filter(|v| py_val_truthy(Some(v))) {
        page.insert("translation".to_owned(), tr.clone());
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(page),
        request_id,
    ))
}

// ── Wave 5.6: POST /api/v4/project/coordination/report-links ─────────

fn is_coordinator_report_turn(turn: &Value) -> bool {
    let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
    let Some(suffix) = kind.strip_prefix("coordinator_report.") else {
        return false;
    };
    REPORT_KINDS.contains(&suffix) && turn.get("actor").and_then(Value::as_str) == Some("assistant")
}

fn resolve_report_tasks_pure(known: &[Value], titles: &[String]) -> (Vec<Value>, Vec<String>) {
    let mut wanted = Vec::new();
    let mut seen_w = HashSet::new();
    for t in titles {
        let trimmed = t.trim();
        if !trimmed.is_empty() && seen_w.insert(trimmed.to_owned()) {
            wanted.push(trimmed.to_owned());
        }
    }
    if wanted.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut sorted: Vec<&Value> = known.iter().collect();
    sorted.sort_by_key(|entry| {
        let on_board = py_val_truthy(entry.get("onBoard"));
        let changed = entry.get("changedAt").and_then(is_strict_int).unwrap_or(0);
        (!on_board, -changed)
    });
    let norm = |s: &str| collapse_ws(s).to_lowercase();
    let mut found_keys = Vec::new();
    let mut found_map: HashMap<String, Value> = HashMap::new();
    let mut missing = Vec::new();
    for title in wanted {
        let exact = sorted.iter().copied().find(|entry| {
            entry.get("title").and_then(Value::as_str) == Some(title.as_str())
                || entry
                    .get("formerTitles")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|f| f.as_str() == Some(title.as_str())))
        });
        let matched = exact.or_else(|| {
            let nt = norm(&title);
            sorted.iter().copied().find(|entry| {
                let t0 = entry.get("title").and_then(Value::as_str).unwrap_or("");
                if norm(t0) == nt {
                    return true;
                }
                entry
                    .get("formerTitles")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|f| norm(f) == nt))
            })
        });
        match matched {
            None => missing.push(title),
            Some(entry) => {
                let k = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !found_map.contains_key(&k) {
                    found_keys.push(k.clone());
                    found_map.insert(
                        k.clone(),
                        json!({
                            "key": k,
                            "title": entry.get("title").cloned().unwrap_or(Value::Null),
                        }),
                    );
                }
            }
        }
    }
    let found = found_keys
        .into_iter()
        .filter_map(|k| found_map.remove(&k))
        .collect();
    (found, missing)
}

async fn handle_coordination_report_links(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "links", "path"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_path.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let project = raw_path.to_owned();
    let coord_id = parsed
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(links) = parsed
        .get("links")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    else {
        return v4_bad_request(
            method,
            "links must be a non-empty list of {turnId, tasks}",
            path,
            request_id,
        );
    };

    // Verify `owned_conversation(coordinator_id, owner)`.
    if coord_id.is_empty() {
        return v4_forbidden(method, "forbidden", path, request_id);
    }
    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(coord_id.clone()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("include_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", cg).await {
        Ok(Value::Object(_)) => {}
        Ok(_) => return v4_forbidden(method, "forbidden", path, request_id),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            return v4_forbidden(method, "forbidden", path, request_id);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }

    let known_tasks = match load_committed_history_entries(
        routes,
        owner,
        &normalize_project_path(&project),
        Some(&coord_id),
    )
    .await
    {
        Ok(Some((_, _, entries))) => entries,
        _ => Vec::new(),
    };

    let prefix = report_links_prefix(owner, &project, &coord_id);
    let mut linked = Vec::new();
    let mut unlinked = Vec::new();

    for entry in links {
        let turn_id = entry
            .as_object()
            .and_then(|o| o.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(turn_id) = turn_id else {
            return v4_bad_request(method, "each link needs a turnId", path, request_id);
        };
        let mut tq = Map::new();
        tq.insert(
            "conversation_id".to_owned(),
            Value::String(coord_id.clone()),
        );
        tq.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
        tq.insert("user_id".to_owned(), Value::from(owner));
        let turn_opt = routes.query("turn.get", tq).await.ok();
        let is_report = turn_opt.as_ref().is_some_and(is_coordinator_report_turn);
        if !is_report {
            unlinked.push(json!({"turnId": turn_id, "reason": "not a report of this lead"}));
            continue;
        }
        let titles: Vec<String> = match entry.as_object().and_then(|o| o.get("tasks")) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        let (tasks, missing) = resolve_report_tasks_pure(&known_tasks, &titles);
        for task in &tasks {
            let tkey = task.get("key").and_then(Value::as_str).unwrap_or("");
            let ttitle = task.get("title").and_then(Value::as_str).unwrap_or("");
            let full_key = format!("{prefix}{turn_id}:{tkey}");
            let mut get_p = Map::new();
            get_p.insert(
                "namespace".to_owned(),
                Value::String(REPORT_LINK_NAMESPACE.to_owned()),
            );
            get_p.insert("key".to_owned(), Value::String(full_key.clone()));
            let exists = matches!(
                routes.query("record.get", get_p).await,
                Ok(Value::Object(_))
            );
            if !exists {
                let mut put_p = Map::new();
                put_p.insert(
                    "namespace".to_owned(),
                    Value::String(REPORT_LINK_NAMESPACE.to_owned()),
                );
                put_p.insert("key".to_owned(), Value::String(full_key));
                put_p.insert(
                    "value".to_owned(),
                    json!({
                        "owner": owner,
                        "projectPath": project,
                        "coordinatorId": coord_id,
                        "reportTurnId": turn_id,
                        "task": {"key": tkey, "title": ttitle},
                        "linkedAt": now_millis(),
                    }),
                );
                put_p.insert("expected_version".to_owned(), Value::from(0));
                let cmd_id = format!(
                    "coordinator-report-link:{}",
                    random_hex(16).unwrap_or_else(|_| now_millis().to_string())
                );
                match routes.command("record.put", put_p, Some(cmd_id)).await {
                    Ok(_) => {}
                    Err(err) if err.code == "database_conflict" => {}
                    Err(err) => {
                        return v4_storage_problem(method, &err, path, request_id, false);
                    }
                }
            }
        }
        if !tasks.is_empty() {
            linked.push(json!({"turnId": turn_id, "tasks": tasks}));
        }
        if !missing.is_empty() {
            unlinked.push(json!({"turnId": turn_id, "tasks": missing}));
        }
    }

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"linked": linked, "unlinked": unlinked}),
        request_id,
    )
}

// ── Wave 5.7: GET/HEAD /api/v4/project/coordination/progress ─────────

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_progress(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(*resp),
    };
    let project = normalize_project_path(&raw_path);
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let state = match read_progress_current(routes, owner, &project).await {
        Ok(s) => s,
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    if state.head.is_some() {
        // Active task board: fall through to Python for full live work/progress evidence.
        return None;
    }
    let data = json!({
        "projectPath": project,
        "conversationId": state.binding.conversation_id,
        "bindingRevision": state.binding.revision,
        "board": Value::Null,
        "workEvidence": {
            "scope": "latest_request",
            "coverage": "unknown",
            "requestId": Value::Null,
            "sourceTurnId": Value::Null,
            "rows": [],
        },
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

// ── Wave 5.8: GET/HEAD /api/v4/project/coordination/deliverables ─────

fn validate_deliverables_query(task: Option<&str>, cursor: Option<&str>) -> Result<(), String> {
    if let Some(t) = task {
        if t != "other" && !is_lower_hex_exact(t, 32) {
            return Err("Invalid deliverables task filter".to_owned());
        }
    }
    if let Some(c) = cursor {
        let Some((ts_part, hex_part)) = c.split_once(':') else {
            return Err("Invalid deliverables cursor".to_owned());
        };
        if ts_part.is_empty()
            || !ts_part.bytes().all(|b| b.is_ascii_digit())
            || !is_lower_hex_exact(hex_part, 16)
        {
            return Err("Invalid deliverables cursor".to_owned());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_deliverables(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let conv_id = query_param(query, "conversationId").unwrap_or_default();
    if conv_id.is_empty() || conv_id.chars().count() > 256 {
        return Some(v4_bad_request(
            method,
            "conversationId is required",
            path,
            request_id,
        ));
    }
    let task_opt = query_param(query, "task").filter(|s| !s.is_empty());
    let cursor_opt = query_param(query, "cursor").filter(|s| !s.is_empty());
    if let Err(msg) = validate_deliverables_query(task_opt.as_deref(), cursor_opt.as_deref()) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
    let proj_path = decode_proxy_path_arg(query, "path");

    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv = match routes.query("conversation.get", cg).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_forbidden(method, "forbidden", path, request_id)),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let meta = conv
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(&conv);
    let msg_count = meta
        .get("msg_count")
        .or_else(|| meta.get("messageCount"))
        .and_then(is_strict_int)
        .unwrap_or(0);
    if msg_count > 0 {
        // Conversation has turns: fall through to Python for turn-facts + relay projection.
        return None;
    }

    let mut aq = Map::new();
    aq.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    aq.insert("user_id".to_owned(), Value::from(owner));
    aq.insert("include_deleted".to_owned(), Value::Bool(false));
    let has_artifacts = match routes.query("artifact.list", aq).await {
        Ok(Value::Array(arr)) => !arr.is_empty(),
        Ok(Value::Object(obj)) => obj
            .get("artifacts")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty()),
        _ => return None,
    };
    if has_artifacts {
        return None;
    }
    if !proj_path.is_empty() {
        let norm = normalize_project_path(&proj_path);
        match read_progress_current(routes, owner, &norm).await {
            Ok(state) if state.head.is_some() => return None,
            Ok(_) => {}
            Err(_) => return None,
        }
    }

    let data = json!({
        "conversationId": conv_id,
        "items": [],
        "nextCursor": Value::Null,
        "tasks": [],
        "otherCount": 0,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

// ── Shared Strict Continuity Query Helper ────────────────────────────

fn parse_continuity_query(
    query: Option<&str>,
    allowed_keys: &[&str],
    required_keys: &[&str],
) -> Result<HashMap<String, String>, String> {
    let pairs = parse_query_pairs(query);
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in pairs {
        if !allowed_keys.contains(&k.as_str()) || map.contains_key(&k) {
            return Err(format!(
                "Unexpected or repeated project continuity query field: {k}"
            ));
        }
        let val = if k == "path" {
            decode_proxy_path_arg(query, "path")
        } else {
            v
        };
        map.insert(k, val);
    }
    for &req in required_keys {
        match map.get(req) {
            Some(v) if !v.is_empty() => {}
            _ => return Err(format!("{req} is required")),
        }
    }
    if let Some(p) = map.get("path") {
        if p.chars().count() > 4096 {
            return Err("path exceeds maximum length".to_owned());
        }
    }
    for (k, v) in &map {
        if k != "path" && (v.is_empty() || v.chars().count() > 256) {
            return Err(format!("Invalid {k}"));
        }
    }
    Ok(map)
}

fn dispatch_project_key(owner: i64, project: &str) -> String {
    format!("{owner}:{}", sha256_hex(project.as_bytes()))
}

// ── Wave 5.9: GET/HEAD /api/v4/project/coordination/assignments ──────

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_assignments(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(*resp),
    };
    let project = normalize_project_path(&raw_path);
    if project.is_empty() || project.chars().count() > 4096 {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let command_id = query_param(query, "commandId");
    let assignment_id = query_param(query, "assignmentId");
    let cursor = query_param(query, "cursor");
    let present_count = usize::from(command_id.is_some())
        + usize::from(assignment_id.is_some())
        + usize::from(cursor.is_some());
    if present_count > 1 {
        return Some(v4_bad_request(
            method,
            "Invalid project dispatch query parameters",
            path,
            request_id,
        ));
    }
    if let Some(ref cid) = command_id {
        if cid.is_empty() || cid.chars().count() > 256 {
            return Some(v4_bad_request(
                method,
                "Invalid commandId",
                path,
                request_id,
            ));
        }
    }
    if assignment_id.is_some() || cursor.is_some() {
        return None;
    }

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    match routes.query("record.get", gp).await {
        Ok(Value::Null) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"assignments": [], "olderCursor": Value::Null, "newerCursor": Value::Null}),
            request_id,
        )),
        Ok(_) => None,
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

// ── Wave 5.10: GET/HEAD /api/v4/project/coordination/scope-changes ───

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_scope_changes(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let q = match parse_continuity_query(query, &["path", "commandId"], &["path"]) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let project = normalize_project_path(&q["path"]);
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    match routes.query("record.get", gp).await {
        Ok(Value::Null) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"scopeChanges": []}),
            request_id,
        )),
        Ok(Value::Object(row)) => {
            let has_changes = row
                .get("value")
                .and_then(|v| v.get("scopeChanges"))
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if has_changes {
                None
            } else {
                Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({"scopeChanges": []}),
                    request_id,
                ))
            }
        }
        Ok(_) => None,
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

// ── Wave 5.11: GET/HEAD /api/v4/project/coordination/responsibilities

async fn handle_coordination_responsibilities(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let q = match parse_continuity_query(query, &["path"], &["path"]) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let project = normalize_project_path(&q["path"]);
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let tenant = tenant_id_str(principal);

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(RESPONSIBILITIES_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    let raw = match routes.query("record.get", gp).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let list: Vec<Value> = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("responsibilities"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("view"))
                .filter(|view| view.get("tenant").and_then(Value::as_str).unwrap_or("") == tenant)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    v4_conditional_read_response(
        method,
        headers,
        &json!({"responsibilities": list}),
        request_id,
    )
}

// ── Wave 5.12: GET/HEAD /api/v4/project/coordination/responsibilities/read

async fn handle_coordination_responsibilities_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let q = match parse_continuity_query(
        query,
        &["path", "responsibilityId"],
        &["path", "responsibilityId"],
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let project = normalize_project_path(&q["path"]);
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let resp_id = &q["responsibilityId"];
    let tenant = tenant_id_str(principal);

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(RESPONSIBILITIES_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    let raw = match routes.query("record.get", gp).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let found = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("responsibilities"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(|item| item.get("view"))
                .find(|view| {
                    view.get("responsibilityId").and_then(Value::as_str) == Some(resp_id.as_str())
                })
                .cloned()
        });
    let Some(view) = found else {
        return v4_bad_request(
            method,
            "Responsibility not found in owned project",
            path,
            request_id,
        );
    };
    if view.get("tenant").and_then(Value::as_str).unwrap_or("") != tenant {
        return v4_forbidden(method, "forbidden", path, request_id);
    }
    v4_conditional_read_response(method, headers, &view, request_id)
}

// ── Wave 5.13: GET/HEAD /api/v4/project/coordination/shared-files ────

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_shared_files(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let q = match parse_continuity_query(query, &["path", "cursor"], &["path"]) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let project = normalize_project_path(&q["path"]);
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    if q.contains_key("cursor") {
        // Cursor validation + offset probing handled in Python.
        return None;
    }

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(SHARED_FILES_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    match routes.query("record.get", gp).await {
        Ok(Value::Null) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "projectPath": project,
                "revision": 0,
                "entries": [],
                "nextCursor": Value::Null,
            }),
            request_id,
        )),
        Ok(Value::Object(row)) => {
            let entries_empty = row
                .get("value")
                .and_then(|v| v.get("entries"))
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            if !entries_empty {
                return None;
            }
            let version = row.get("version").and_then(is_strict_int).unwrap_or(0);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "projectPath": project,
                    "revision": version,
                    "entries": [],
                    "nextCursor": Value::Null,
                }),
                request_id,
            ))
        }
        Ok(_) => None,
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

// ── Wave 5.14: GET/HEAD /api/v4/project/coordination/batches ─────────

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_batches(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = decode_proxy_path_arg(query, "path");
    let command_id = query_param(query, "commandId").unwrap_or_default();
    if raw_path.is_empty() || raw_path.chars().count() > 4096 {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    if command_id.is_empty() || command_id.chars().count() > 256 {
        return Some(v4_bad_request(
            method,
            "commandId is required",
            path,
            request_id,
        ));
    }
    let project = normalize_project_path(&raw_path);
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }

    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    match routes.query("record.get", gp).await {
        Ok(Value::Null) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"batch": Value::Null}),
            request_id,
        )),
        Ok(_) => None,
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

// ── Wave 6: Responsibilities pause/cancel/reconcile & Shared-Files read/refresh/register ──

const AUTOMATION_DEF_NS: &str = "automation.definition.v1";
const SHARED_FILES_MAX_CONTENT_BYTES: usize = 262_144;
const SHARED_FILES_MAX_ENTRIES: usize = 128;
const SHARED_FILES_MAX_RECORD_BYTES: usize = 524_288;
const SHARED_FILES_MAX_PATH_BYTES: usize = 1024;
const SHARED_FILES_MAX_PURPOSE_BYTES: usize = 512;

fn is_valid_continuity_id(s: &str) -> bool {
    !s.is_empty() && !s.trim().is_empty() && s.len() <= 256 && s.chars().count() <= 256
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn canonical_json_bytes(val: &Value) -> Vec<u8> {
    serde_json::to_string(&sort_json_value(val))
        .unwrap_or_default()
        .into_bytes()
}

fn canonical_abs_project_path(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > 4096 || !Path::new(raw).is_absolute() {
        return Err("Canonical absolute project path required");
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("Canonical absolute project path required");
        }
        parts.push(seg);
    }
    let norm = if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    };
    if norm != raw {
        return Err("Canonical absolute project path required");
    }
    Ok(norm)
}

fn validate_shared_relative_path(path: &str) -> Result<(), String> {
    if path.is_empty()
        || path.chars().count() > 1024
        || path != path.trim()
        || path.chars().any(|c| (c as u32) < 32)
        || path.contains('\\')
        || path.contains(':')
        || path.contains('~')
        || path.contains('%')
        || path.starts_with('/')
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err("File scope requires an unaliased canonical project-relative path".to_owned());
    }
    if path.len() > SHARED_FILES_MAX_PATH_BYTES {
        return Err("Shared-file path byte limit exceeded".to_owned());
    }
    let parts: Vec<&str> = path.split('/').collect();
    let runtime_trees = ["data", "logs", "uploads"];
    let build_parts = ["target", "dist", "build"];
    let meta_parts = [
        ".git",
        ".worktrees",
        "write-intents-v1",
        "modifications.json",
        "modifications.journal",
        "modifications.journal.fold",
        "project.json",
        ".env",
        ".venv",
        "node_modules",
        "__pycache__",
        ".native",
    ];
    let first_low = parts[0].to_ascii_lowercase();
    if runtime_trees.contains(&first_low.as_str()) {
        return Err(format!(
            "File scope cannot access root runtime tree '{}/'",
            parts[0]
        ));
    }
    for part in parts {
        let low = part.to_ascii_lowercase();
        if meta_parts.contains(&low.as_str())
            || low.starts_with(".tofu")
            || low.starts_with(".env.")
            || runtime_trees.contains(&low.as_str())
            || build_parts.contains(&low.as_str())
        {
            return Err(format!(
                "File scope cannot access runtime or checkout metadata segment '{part}'"
            ));
        }
    }
    Ok(())
}

fn parse_resp_command_body(
    body: &[u8],
    headers: &HeaderMap,
) -> Result<(String, String, i64, String), String> {
    let parsed = parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["projectPath", "responsibilityId", "expectedRevision"]),
    )?;
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let Some(resp_id) = parsed
        .get("responsibilityId")
        .and_then(Value::as_str)
        .filter(|s| is_valid_continuity_id(s))
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !is_valid_continuity_id(&cmd_id) {
        return Err("Invalid dispatch identifier".to_owned());
    }
    Ok((
        proj_raw.to_owned(),
        resp_id.to_owned(),
        expected_rev,
        cmd_id,
    ))
}

async fn automation_def_is_enabled(
    routes: &NativeRoutes,
    owner: i64,
    tenant_opt: Option<&str>,
    automation_id: &str,
) -> Option<bool> {
    let prefix = match tenant_opt {
        Some(t) if !t.is_empty() => format!("user:{owner}:tenant:{t}:"),
        _ => format!("user:{owner}:"),
    };
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(AUTOMATION_DEF_NS.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(format!("{prefix}{automation_id}")),
    );
    gp.insert("user_id".to_owned(), Value::from(owner));
    match routes.query("record.get", gp).await {
        Ok(Value::Null) => Some(false),
        Ok(Value::Object(row)) => Some(
            row.get("value")
                .and_then(|v| v.get("definition"))
                .and_then(|d| d.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_responsibilities_control(
    routes: &NativeRoutes,
    target_state: &'static str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let (proj_raw, resp_id, expected_rev, _cmd_id) = match parse_resp_command_body(body, headers) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let project = normalize_project_path(&proj_raw);
    if project.is_empty() || proj_raw != project {
        return Some(v4_bad_request(
            method,
            "Responsibility command project mismatch",
            path,
            request_id,
        ));
    }
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let tenant_opt = principal.and_then(|c| c.tenant_id.as_deref());
    let key = dispatch_project_key(owner, &project);

    for _ in 0..8 {
        let mut gp = Map::new();
        gp.insert(
            "namespace".to_owned(),
            Value::String(RESPONSIBILITIES_NAMESPACE.to_owned()),
        );
        gp.insert("key".to_owned(), Value::String(key.clone()));
        let raw = match routes.query("record.get", gp).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let Some(row_obj) = raw.as_object() else {
            return Some(v4_bad_request(
                method,
                "Responsibility not found in owned project",
                path,
                request_id,
            ));
        };
        let Some(version) = row_obj
            .get("version")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid responsibility CAS version",
                path,
                request_id,
            ));
        };
        let Some(mut doc) = row_obj.get("value").and_then(Value::as_object).cloned() else {
            return Some(v4_bad_request(
                method,
                "Responsibility record binding/capacity mismatch",
                path,
                request_id,
            ));
        };
        let Some(list) = doc
            .get_mut("responsibilities")
            .and_then(Value::as_array_mut)
        else {
            return Some(v4_bad_request(
                method,
                "Responsibility record binding/capacity mismatch",
                path,
                request_id,
            ));
        };
        let Some(idx) = list.iter().position(|item| {
            item.get("view")
                .and_then(|v| v.get("responsibilityId"))
                .and_then(Value::as_str)
                == Some(resp_id.as_str())
        }) else {
            return Some(v4_bad_request(
                method,
                "Responsibility not found in owned project",
                path,
                request_id,
            ));
        };
        let view_snapshot = list[idx].get("view").and_then(Value::as_object)?.clone();
        let row_tenant = view_snapshot.get("tenant").cloned().unwrap_or(Value::Null);
        if row_tenant != tenant_val {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        let current_state = view_snapshot
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("");
        let current_rev = view_snapshot
            .get("revision")
            .and_then(is_strict_int)
            .unwrap_or(0);
        if current_state != target_state {
            if current_rev != expected_rev {
                return Some(v4_bad_request(
                    method,
                    "Responsibility revision changed",
                    path,
                    request_id,
                ));
            }
            if target_state == "paused"
                && matches!(current_state, "cancelled" | "expired" | "exhausted")
            {
                return Some(v4_bad_request(
                    method,
                    "Terminal responsibility cannot resume",
                    path,
                    request_id,
                ));
            }
        }
        // Cancel with live occurrences requires child-revocation orchestration in Python.
        if target_state == "cancelled"
            && view_snapshot
                .get("occurrences")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            return None;
        }
        // Check if published automation definition is still enabled; if so, delegate pause to Python.
        let auto_id = view_snapshot
            .get("automationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !auto_id.is_empty()
            && automation_def_is_enabled(routes, owner, tenant_opt, auto_id).await != Some(false)
        {
            return None;
        }
        if current_state == target_state {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &Value::Object(view_snapshot),
                request_id,
            ));
        }
        let view_mut = list[idx].get_mut("view").and_then(Value::as_object_mut)?;
        view_mut.insert("state".to_owned(), Value::String(target_state.to_owned()));
        view_mut.insert("revision".to_owned(), Value::from(current_rev + 1));
        let updated_view = Value::Object(view_mut.clone());
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(RESPONSIBILITIES_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(doc));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("project-responsibility:{h}"));
        match routes.command("record.put", put_payload, cid).await {
            Ok(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &updated_view,
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_bad_request(
        method,
        "Responsibility CAS uncertain; read before retrying",
        path,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_responsibilities_reconcile(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let (proj_raw, resp_id, expected_rev, _cmd_id) = match parse_resp_command_body(body, headers) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let project = normalize_project_path(&proj_raw);
    if project.is_empty() {
        return Some(v4_bad_request(
            method,
            "Responsibility reconcile revision/project changed",
            path,
            request_id,
        ));
    }
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let tenant_opt = principal.and_then(|c| c.tenant_id.as_deref());
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(RESPONSIBILITIES_NAMESPACE.to_owned()),
    );
    gp.insert(
        "key".to_owned(),
        Value::String(dispatch_project_key(owner, &project)),
    );
    let raw = match routes.query("record.get", gp).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let found = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("responsibilities"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(|item| item.get("view"))
                .find(|view| {
                    view.get("responsibilityId").and_then(Value::as_str) == Some(resp_id.as_str())
                })
                .cloned()
        });
    let Some(Value::Object(view)) = found else {
        return Some(v4_bad_request(
            method,
            "Responsibility not found in owned project",
            path,
            request_id,
        ));
    };
    let row_tenant = view.get("tenant").cloned().unwrap_or(Value::Null);
    if row_tenant != tenant_val {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    }
    if proj_raw != project || view.get("revision").and_then(is_strict_int) != Some(expected_rev) {
        return Some(v4_bad_request(
            method,
            "Responsibility reconcile revision/project changed",
            path,
            request_id,
        ));
    }
    let state = view.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "publishing" {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "responsibility_busy",
            "The responsibility is still publishing",
            path,
            request_id,
        ));
    }
    if view
        .get("occurrences")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "responsibility_has_occurrences",
            "The responsibility has live occurrences",
            path,
            request_id,
        ));
    }
    if state != "active" {
        let auto_id = view
            .get("automationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !auto_id.is_empty()
            && automation_def_is_enabled(routes, owner, tenant_opt, auto_id).await != Some(false)
        {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "responsibility_automation_active",
                "The responsibility automation is still active",
                path,
                request_id,
            ));
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(view),
        request_id,
    ))
}

fn validate_shared_reference(val: Option<&Value>) -> Result<(String, i64, String), &'static str> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("Invalid shared-files reference");
    };
    if obj.len() != 3 {
        return Err("Invalid shared-files reference");
    }
    let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files reference");
    };
    let Some(rev) = obj
        .get("revision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid shared-files reference");
    };
    let Some(digest) = obj
        .get("digest")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_64(s))
    else {
        return Err("Invalid shared-files reference");
    };
    Ok((id.to_owned(), rev, digest.to_owned()))
}

fn validate_auth_source(val: Option<&Value>) -> Result<(String, String, i64), &'static str> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("Invalid shared-files authorizationSource");
    };
    if obj.len() != 3 {
        return Err("Invalid shared-files authorizationSource");
    }
    let Some(conv_id) = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    let Some(turn_id) = obj
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    let Some(proj_rev) = obj
        .get("projectionRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    Ok((conv_id.to_owned(), turn_id.to_owned(), proj_rev))
}

type SharedFileCapture = ([u64; 2], &'static str, Option<Vec<u8>>);

/// Safe non-symlink, single-hardlink, bounded UTF-8 file capture mirroring
/// `lib/project_dispatch/shared_files.py:_capture` + `_root_identity`.
fn capture_shared_file(
    root: &str,
    rel_path: &str,
    expected_identity: Option<[u64; 2]>,
    limit: usize,
) -> Result<SharedFileCapture, &'static str> {
    let resolved_root = std::fs::canonicalize(root)
        .map_err(|_| "Shared-file root must be canonical and not symlinked")?;
    if resolved_root.to_string_lossy() != root {
        return Err("Shared-file root must be canonical and not symlinked");
    }
    let root_meta =
        std::fs::symlink_metadata(root).map_err(|_| "Shared-file root must be a real directory")?;
    if !root_meta.is_dir() {
        return Err("Shared-file root must be a real directory");
    }
    #[cfg(unix)]
    let root_id = {
        use std::os::unix::fs::MetadataExt;
        [root_meta.dev(), root_meta.ino()]
    };
    #[cfg(not(unix))]
    let root_id = [0u64, 0u64];

    if let Some(exp) = expected_identity {
        if root_id != exp {
            return Ok((root_id, "unsafe", None));
        }
    }

    // Walk every path segment with `symlink_metadata` to ensure no symlink traversal.
    let mut cursor = PathBuf::from(root);
    let parts: Vec<&str> = rel_path.split('/').collect();
    for (idx, seg) in parts.iter().enumerate() {
        cursor.push(seg);
        let meta = match std::fs::symlink_metadata(&cursor) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((root_id, "missing", None));
            }
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        if meta.file_type().is_symlink() {
            return Ok((root_id, "unsafe", None));
        }
        if idx + 1 < parts.len() {
            if !meta.is_dir() {
                return Ok((root_id, "unsafe", None));
            }
        } else {
            if !meta.is_file() {
                return Ok((root_id, "unsafe", None));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Ok((root_id, "unsafe", None));
                }
            }
            if meta.len() as usize > limit {
                return Ok((root_id, "oversized", None));
            }
        }
    }
    let bytes = match std::fs::read(&cursor) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((root_id, "missing", None));
        }
        Err(_) => return Ok((root_id, "unavailable", None)),
    };
    if bytes.len() > limit {
        return Ok((root_id, "oversized", None));
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Ok((root_id, "unsafe", None));
    }
    Ok((root_id, "current", Some(bytes)))
}

/// Verify plain human `authorizationSource` (`conversation.get` + `turn.get`)
/// mirroring `ProjectDispatchRepository._conversation` + `validate_human_source`.
async fn verify_plain_human_source(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conv_id: &str,
    turn_id: &str,
    proj_rev: i64,
) -> Result<(), ProjectRouteError> {
    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_raw = routes.query("conversation.get", cg).await?;
    let Some(conv_obj) = conv_raw.as_object() else {
        return Err(ProjectRouteError::BadRequest(
            "Conversation unavailable in owned project".to_owned(),
        ));
    };
    let meta = conv_obj
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(conv_obj);
    let settings = meta.get("settings").and_then(Value::as_object);
    let proj_ok = settings.is_some_and(|s| {
        normalize_project_path(s.get("projectPath").and_then(Value::as_str).unwrap_or(""))
            == project
            && !s.get("archived").and_then(Value::as_bool).unwrap_or(false)
            && !s.get("readOnly").and_then(Value::as_bool).unwrap_or(false)
    });
    let meta_archived = meta
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let meta_readonly = meta
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !proj_ok || meta_archived || meta_readonly {
        return Err(ProjectRouteError::BadRequest(
            "Conversation unavailable in owned project".to_owned(),
        ));
    }

    let mut tg = Map::new();
    tg.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    tg.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    tg.insert("user_id".to_owned(), Value::from(owner));
    let turn_raw = routes.query("turn.get", tg).await?;
    let Some(turn) = turn_raw.as_object() else {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    };
    if turn.get("conversationId").and_then(Value::as_str) != Some(conv_id)
        || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || turn.get("projectionRevision").and_then(is_strict_int) != Some(proj_rev)
        || turn.get("actor").and_then(Value::as_str) != Some("human")
    {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    }
    let initiator = turn.get("initiator").and_then(Value::as_str).unwrap_or("");
    if !initiator.is_empty() && initiator != "human" {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_shared_files_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["projectPath", "reference", "maxBytes"]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files read",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files read",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let (ref_id, ref_rev, ref_digest) = match validate_shared_reference(parsed.get("reference")) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let max_bytes = match parsed.get("maxBytes") {
        None => SHARED_FILES_MAX_CONTENT_BYTES,
        Some(v) => match is_strict_int(v) {
            Some(n) if (1..=SHARED_FILES_MAX_CONTENT_BYTES as i64).contains(&n) => n as usize,
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid shared-files read",
                    path,
                    request_id,
                ));
            }
        },
    };
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let key = dispatch_project_key(owner, &project);
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(SHARED_FILES_NAMESPACE.to_owned()),
    );
    gp.insert("key".to_owned(), Value::String(key.clone()));
    let raw = match routes.query("record.get", gp.clone()).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(row_obj) = raw.as_object() else {
        return Some(v4_bad_request(
            method,
            "Shared-file reference not found in owned project",
            path,
            request_id,
        ));
    };
    let Some(doc) = row_obj.get("value").and_then(Value::as_object) else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files record",
            path,
            request_id,
        ));
    };
    if doc.get("owner").and_then(is_strict_int) != Some(owner)
        || doc.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
        || doc.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
    {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    }
    let Some(stored) = doc
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|s| {
                s.get("entry")
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
                    == Some(ref_id.as_str())
            })
        })
    else {
        return Some(v4_bad_request(
            method,
            "Shared-file reference not found in owned project",
            path,
            request_id,
        ));
    };
    let entry = stored.get("entry").and_then(Value::as_object)?;
    if entry.get("revision").and_then(is_strict_int) != Some(ref_rev)
        || entry.get("digest").and_then(Value::as_str) != Some(ref_digest.as_str())
    {
        return Some(v4_bad_request(
            method,
            "Stale shared-file version reference",
            path,
            request_id,
        ));
    }
    let source = entry.get("source").and_then(Value::as_object)?;
    if source.get("kind").and_then(Value::as_str) != Some("human") {
        // Candidate files_grant sources validate workspace ownership in Python.
        return None;
    }
    let stored_root = stored.get("root").and_then(Value::as_str).unwrap_or("");
    if stored_root != project {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    }
    let Ok((conv_id, turn_id, proj_rev)) = validate_auth_source(source.get("authorizationSource"))
    else {
        return None;
    };
    if let Err(err) =
        verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
    {
        return Some(project_error_response(method, path, request_id, err));
    }
    let rel_path = entry.get("path").and_then(Value::as_str).unwrap_or("");
    let root_id_arr = stored.get("rootIdentity").and_then(Value::as_array)?;
    let expected_id = [
        root_id_arr.first()?.as_u64()?,
        root_id_arr.get(1)?.as_u64()?,
    ];
    let (_rid, status, content_opt) =
        match capture_shared_file(stored_root, rel_path, Some(expected_id), max_bytes) {
            Ok(t) => t,
            Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
        };
    let Some(bytes) = content_opt else {
        return Some(v4_bad_request(
            method,
            &format!("Shared-file exact version unavailable: {status}"),
            path,
            request_id,
        ));
    };
    let actual_digest = sha256_hex(&bytes);
    if actual_digest != ref_digest {
        return Some(v4_bad_request(
            method,
            "Shared-file exact version unavailable: changed",
            path,
            request_id,
        ));
    }
    // Re-read record to verify exact version pin didn't change concurrently.
    let recheck = match routes.query("record.get", gp).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let still_matches = recheck
        .get("value")
        .and_then(|v| v.get("entries"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|s| {
                s.get("entry")
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
                    == Some(ref_id.as_str())
            })
        })
        .and_then(|s| s.get("entry"))
        .is_some_and(|e| {
            e.get("revision").and_then(is_strict_int) == Some(ref_rev)
                && e.get("digest").and_then(Value::as_str) == Some(ref_digest.as_str())
        });
    if !still_matches {
        return Some(v4_bad_request(
            method,
            "Stale shared-file version reference",
            path,
            request_id,
        ));
    }
    let text = String::from_utf8(bytes).ok()?;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "reference": parsed.get("reference").cloned().unwrap_or(Value::Null),
            "path": rel_path,
            "digest": ref_digest,
            "byteLength": text.len(),
            "trust": "untrusted_data",
            "content": text,
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_shared_files_refresh(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "projectPath",
            "reference",
            "replacementPath",
            "authorizationSource",
        ]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files refresh",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files refresh",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let (ref_id, ref_rev, ref_digest) = match validate_shared_reference(parsed.get("reference")) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let replacement_path = match parsed.get("replacementPath") {
        None => None,
        Some(Value::String(s)) => {
            if let Err(msg) = validate_shared_relative_path(s) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            Some(s.clone())
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files refresh",
                path,
                request_id,
            ));
        }
    };
    if replacement_path.is_some() {
        let Ok((conv_id, turn_id, proj_rev)) =
            validate_auth_source(parsed.get("authorizationSource"))
        else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files authorizationSource",
                path,
                request_id,
            ));
        };
        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
    }
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let key = dispatch_project_key(owner, &project);

    for _ in 0..8 {
        let mut gp = Map::new();
        gp.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        gp.insert("key".to_owned(), Value::String(key.clone()));
        let raw = match routes.query("record.get", gp).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let Some(row_obj) = raw.as_object() else {
            return Some(v4_bad_request(
                method,
                "Shared-file reference not found in owned project",
                path,
                request_id,
            ));
        };
        let Some(version) = row_obj
            .get("version")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-file record version",
                path,
                request_id,
            ));
        };
        let Some(mut doc) = row_obj.get("value").and_then(Value::as_object).cloned() else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        if doc.get("owner").and_then(is_strict_int) != Some(owner)
            || doc.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
            || doc.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
        {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        let Some(entries) = doc.get_mut("entries").and_then(Value::as_array_mut) else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        let Some(idx) = entries.iter().position(|s| {
            s.get("entry")
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                == Some(ref_id.as_str())
        }) else {
            return Some(v4_bad_request(
                method,
                "Shared-file reference not found in owned project",
                path,
                request_id,
            ));
        };
        let stored_clone = entries[idx].clone();
        let entry_obj = stored_clone.get("entry").and_then(Value::as_object)?;
        if entry_obj.get("revision").and_then(is_strict_int) != Some(ref_rev)
            || entry_obj.get("digest").and_then(Value::as_str) != Some(ref_digest.as_str())
        {
            return Some(v4_bad_request(
                method,
                "Stale shared-file version reference",
                path,
                request_id,
            ));
        }
        let source = entry_obj.get("source").and_then(Value::as_object)?;
        if source.get("kind").and_then(Value::as_str) != Some("human") {
            return None;
        }
        let stored_root = stored_clone
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("");
        if stored_root != project {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        let Ok((conv_id, turn_id, proj_rev)) =
            validate_auth_source(source.get("authorizationSource"))
        else {
            return None;
        };
        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
        let rel_path = entry_obj.get("path").and_then(Value::as_str).unwrap_or("");
        let root_id_arr = stored_clone.get("rootIdentity").and_then(Value::as_array)?;
        let expected_id = [
            root_id_arr.first()?.as_u64()?,
            root_id_arr.get(1)?.as_u64()?,
        ];
        let (_rid, status, content_opt) = match capture_shared_file(
            stored_root,
            rel_path,
            Some(expected_id),
            SHARED_FILES_MAX_CONTENT_BYTES,
        ) {
            Ok(t) => t,
            Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
        };
        let mut next_entry = entry_obj.clone();
        let observed_digest = content_opt.as_ref().map(|b| sha256_hex(b));
        let next_status = match observed_digest.as_deref() {
            Some(obs) if obs != ref_digest => "changed",
            _ => status,
        };
        next_entry.insert(
            "observedDigest".to_owned(),
            observed_digest.map(Value::String).unwrap_or(Value::Null),
        );
        next_entry.insert("status".to_owned(), Value::String(next_status.to_owned()));
        if let Some(ref rep) = replacement_path {
            next_entry.insert("replacementPath".to_owned(), Value::String(rep.clone()));
        }
        if &next_entry == entry_obj {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &Value::Object(next_entry),
                request_id,
            ));
        }
        next_entry.insert("updatedAt".to_owned(), Value::from(now_seconds()));
        let out_entry = Value::Object(next_entry.clone());
        if let Some(stored_mut) = entries[idx].as_object_mut() {
            stored_mut.insert("entry".to_owned(), Value::Object(next_entry));
        }
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(doc));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("project-shared-files:{h}"));
        match routes.command("record.put", put_payload, cid).await {
            Ok(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &out_entry,
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_bad_request(
        method,
        "Concurrent/uncertain shared-file update; read before retry",
        path,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_coordination_shared_files_register(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "projectPath",
            "path",
            "purpose",
            "expectedRevision",
            "authorizationSource",
            "delivery",
        ]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files register",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let Some(rel_path) = parsed.get("path").and_then(Value::as_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let Some(purpose) = parsed
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 512)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !is_valid_continuity_id(&cmd_id) {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files identifier",
            path,
            request_id,
        ));
    }
    if let Err(msg) = validate_shared_relative_path(rel_path) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
    if purpose.len() > SHARED_FILES_MAX_PURPOSE_BYTES {
        return Some(v4_bad_request(
            method,
            "Shared-file purpose byte budget exceeded",
            path,
            request_id,
        ));
    }
    if parsed.contains_key("delivery") {
        // Adopted delivery proofs verify git tree blob SHA via `git cat-file` in Python.
        return None;
    }
    let Ok((conv_id, turn_id, proj_rev)) = validate_auth_source(parsed.get("authorizationSource"))
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files authorizationSource",
            path,
            request_id,
        ));
    };
    let ctx = principal?;
    let tenant_val = ctx
        .tenant_id
        .clone()
        .map(Value::String)
        .unwrap_or(Value::Null);
    let subject_id = if !ctx.key_id.is_empty() {
        ctx.key_id.clone()
    } else {
        format!("user:{owner}")
    };
    let mut scopes_sorted: Vec<String> = ctx.scopes.iter().cloned().collect();
    scopes_sorted.sort();
    let principal_payload = json!({
        "kind": "user",
        "subject_id": subject_id,
        "owner_user_id": owner,
        "tenant_id": tenant_val,
        "scopes": scopes_sorted,
    });
    let request_digest = sha256_hex(&canonical_json_bytes(&json!({
        "request": Value::Object(parsed.clone()),
        "principal": principal_payload,
        "taskId": Value::Null,
    })));
    let key = dispatch_project_key(owner, &project);
    let identity_key = sha256_hex(&canonical_json_bytes(&json!([
        key, tenant_val, project, rel_path
    ])));

    for _ in 0..8 {
        let mut gp = Map::new();
        gp.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        gp.insert("key".to_owned(), Value::String(key.clone()));
        let raw = match routes.query("record.get", gp).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let (mut doc, version) = match raw {
            Value::Null => {
                let mut m = Map::new();
                m.insert("owner".to_owned(), Value::from(owner));
                m.insert("projectPath".to_owned(), Value::String(project.clone()));
                m.insert("tenant".to_owned(), tenant_val.clone());
                m.insert("entries".to_owned(), Value::Array(Vec::new()));
                (m, 0i64)
            }
            Value::Object(row_obj) => {
                let Some(v) = row_obj
                    .get("version")
                    .and_then(is_strict_int)
                    .filter(|&x| x >= 1)
                else {
                    return Some(v4_bad_request(
                        method,
                        "Invalid shared-file record version",
                        path,
                        request_id,
                    ));
                };
                let Some(d) = row_obj.get("value").and_then(Value::as_object).cloned() else {
                    return Some(v4_bad_request(
                        method,
                        "Invalid shared-files record",
                        path,
                        request_id,
                    ));
                };
                if d.get("owner").and_then(is_strict_int) != Some(owner)
                    || d.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
                    || d.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
                {
                    return Some(v4_forbidden(method, "forbidden", path, request_id));
                }
                (d, v)
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid shared-files record",
                    path,
                    request_id,
                ));
            }
        };
        let Some(entries) = doc.get_mut("entries").and_then(Value::as_array_mut) else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        if let Some(replay) = entries
            .iter()
            .find(|s| s.get("commandId").and_then(Value::as_str) == Some(cmd_id.as_str()))
        {
            if replay.get("requestDigest").and_then(Value::as_str) != Some(request_digest.as_str())
            {
                return Some(v4_bad_request(
                    method,
                    "Command reused with different shared-file request",
                    path,
                    request_id,
                ));
            }
            if let Err(err) =
                verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev)
                    .await
            {
                return Some(project_error_response(method, path, request_id, err));
            }
            let entry = replay.get("entry").cloned().unwrap_or(Value::Null);
            return Some(v4_json_response(method, StatusCode::OK, &entry, request_id));
        }

        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
        let (root_id, status, content_opt) =
            match capture_shared_file(&project, rel_path, None, SHARED_FILES_MAX_CONTENT_BYTES) {
                Ok(t) => t,
                Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
            };
        let Some(bytes) = content_opt else {
            return Some(v4_bad_request(
                method,
                &format!("Shared-file capture failed: {status}"),
                path,
                request_id,
            ));
        };
        let old_idx = entries.iter().position(|s| {
            s.get("entry")
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                == Some(identity_key.as_str())
        });
        let current_expected = old_idx
            .and_then(|i| entries[i].get("entry"))
            .and_then(|e| e.get("revision"))
            .and_then(is_strict_int)
            .unwrap_or(0);
        if expected_rev != current_expected {
            return Some(v4_bad_request(
                method,
                "Stale shared-file expected revision",
                path,
                request_id,
            ));
        }
        if old_idx.is_none() && entries.len() >= SHARED_FILES_MAX_ENTRIES {
            return Some(v4_bad_request(
                method,
                "Shared-file capacity reached; no evidence evicted",
                path,
                request_id,
            ));
        }
        let digest = sha256_hex(&bytes);
        let entry = json!({
            "id": identity_key,
            "revision": current_expected + 1,
            "path": rel_path,
            "purpose": purpose,
            "digest": digest,
            "byteLength": bytes.len(),
            "source": {
                "kind": "human",
                "subject": subject_id,
                "authorizationSource": parsed.get("authorizationSource").cloned().unwrap_or(Value::Null),
                "assignmentId": Value::Null,
                "grantRevision": Value::Null,
                "taskId": Value::Null,
            },
            "checkpointSha": Value::Null,
            "knowledgeState": "candidate",
            "status": "current",
            "observedDigest": digest,
            "replacementPath": Value::Null,
            "updatedAt": now_seconds(),
        });
        let stored = json!({
            "entry": entry,
            "root": project,
            "rootIdentity": [root_id[0], root_id[1]],
            "commandId": cmd_id,
            "requestDigest": request_digest,
            "tenant": tenant_val,
        });
        if let Some(i) = old_idx {
            entries[i] = stored;
        } else {
            entries.push(stored);
        }
        if canonical_json_bytes(&Value::Object(doc.clone())).len() > SHARED_FILES_MAX_RECORD_BYTES {
            return Some(v4_bad_request(
                method,
                "Shared-file record capacity exceeded; no evidence evicted",
                path,
                request_id,
            ));
        }
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(doc));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("project-shared-files:{h}"));
        match routes.command("record.put", put_payload, cid).await {
            Ok(_) => {
                return Some(v4_json_response(method, StatusCode::OK, &entry, request_id));
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_bad_request(
        method,
        "Concurrent/uncertain shared-file update; read before retry",
        path,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_conv_cursor_and_progress_keys_match_python_golden_vectors() {
        assert_eq!(
            progress_head_key(1, "/repo"),
            "1:f6c3b2d8baf6a2a04d7aacf0da366557251a38125ce2f91b2fc0bef209f37812"
        );
        let scope = project_conv_scope_key(1, "/repo");
        let cur = project_conv_encode_cursor(&scope, 1_700_000_000, "conv_abc");
        let (ts, id) = project_conv_decode_cursor(Some(&cur), &scope).expect("valid cursor");
        assert_eq!(ts, Some(1_700_000_000));
        assert_eq!(id, "conv_abc");
        assert!(project_conv_decode_cursor(Some("invalid!"), &scope).is_err());
    }

    #[test]
    fn forbidden_create_paths_reject_system_roots() {
        assert!(is_forbidden_create_path("/"));
        assert!(is_forbidden_create_path("/etc"));
        assert!(is_forbidden_create_path("/etc/myproj"));
        assert!(!is_forbidden_create_path("/tmp/myproj_test"));
    }

    #[test]
    fn report_task_resolution_matches_exact_and_case_insensitive_titles() {
        let known = vec![
            json!({"key": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "title": "Build UI", "onBoard": true, "changedAt": 200}),
            json!({"key": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "title": "Fix Tests", "formerTitles": ["Old Test Name"], "onBoard": false, "changedAt": 100}),
        ];
        let (found, missing) = resolve_report_tasks_pure(
            &known,
            &[
                "build  ui".to_owned(),
                "Old Test Name".to_owned(),
                "Unknown Task".to_owned(),
            ],
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["key"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(found[1]["key"], "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(missing, vec!["Unknown Task".to_owned()]);
    }
}
