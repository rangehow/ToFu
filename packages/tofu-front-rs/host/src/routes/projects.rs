//! Native Rust handlers for project recent history, git-root hints, Project Brain
//! projections & mutations, project coordinator bindings, coordinator reports,
//! project mailbox message receipts, and coordinator request-budget reads
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/routes/conversations/{project_brain,project_coordination,coordinator_reports,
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
//! - `GET` / `HEAD` `/api/v4/project/coordination/deliverables`
//! - `GET` / `HEAD` `/api/v4/project/coordination/assignments`
//! - `GET` / `HEAD` `/api/v4/project/coordination/scope-changes` (empty-dispatch fast-path)
//! - `GET` / `HEAD` `/api/v4/project/coordination/responsibilities`
//! - `GET` / `HEAD` `/api/v4/project/coordination/responsibilities/read`
//! - `GET` / `HEAD` `/api/v4/project/coordination/shared-files`
//! - `GET` / `HEAD` `/api/v4/project/coordination/summary`
//! - `GET` / `HEAD` `/api/v4/project/coordination/batches`
//!
//! Intentionally kept proxied to Python:
//! - Filesystem/git-worktree/subprocess endpoints (`/api/v4/project/{status,set,
//!   paths,rmdir,write,upload*,undo*,redo,rescan,gitignore/*}`,
//!   `/api/v4/project/integration/*`, `checkers/run`).
//! - Live multi-domain dispatch mutations & populated evidence reads.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, now_seconds, parse_json_body, parse_query_pairs, query_param,
    random_hex, require_owner_id, require_principal, sha256_hex, sort_json_value, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error,
    v4_json_response, v4_native_runtime_unavailable, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE;
mod lead_deliverables;
pub(super) mod scope_change_history;
mod shared_files;

mod brain;
mod coordination_mutations;
mod coordination_read;
mod coordination_summary;
mod dispatch_dag;
mod history_and_continuity;
mod memory;
mod progress_prune;
mod progress_revive;
mod shared_files_handlers;

pub(super) use brain::{brain_command, read_brain_projection};
use brain::{
    handle_brain_board, handle_brain_charter, handle_brain_checkers, handle_brain_feed,
    handle_brain_status, handle_brain_summary, handle_brain_watch, handle_brain_watch_add,
    handle_brain_watch_delete, handle_brain_watch_update, handle_checker_register,
    handle_decision_promote,
};
#[cfg(test)]
use coordination_mutations::is_forbidden_create_path;
use coordination_mutations::{
    handle_browse, handle_coordination_bind, handle_coordination_create,
    handle_coordination_reports_read, handle_git_root_hint, handle_mkdir, handle_recent,
    handle_recent_delete, handle_recent_post, handle_recent_relink, require_body_path,
    require_scope_owner, truncate_chars, value_as_string,
};
pub(crate) use coordination_mutations::{parse_browse_request, start_browse_directory};
pub(crate) use coordination_read::coordinator_conversation_id;
use coordination_read::{
    coordination_identity, handle_coordination, handle_coordination_budget,
    handle_coordination_messages, handle_coordination_reports, load_coordinator_open_questions,
    locate_mailbox_message, mailbox_key, read_coordination_binding, read_coordinator_reports,
    read_mailbox_head, read_mailbox_segment, read_mailbox_tail, report_head_key,
    CoordinationBinding, MailboxHead,
};
pub(super) use coordination_read::{
    coordinator_report_metadata_batch, coordinator_report_summary, coordinator_turn_scope,
    parse_open_question_record, project_compaction_protection,
};
use coordination_summary::handle_coordination_summary;
use dispatch_dag::{
    claims_dispatch_dag_mutation, handle_dispatch_dag_endpoints, DAG_ADMISSION_PATH,
    DAG_VERIFICATION_PATH, LIFECYCLE_PATH,
};
pub(in crate::routes) use history_and_continuity::read_progress_head;
use history_and_continuity::{
    compute_coordination_progress, dispatch_project_key, handle_coordination_assignments,
    handle_coordination_batches, handle_coordination_conversations,
    handle_coordination_deliverables, handle_coordination_progress_history,
    handle_coordination_report_links, handle_coordination_responsibilities,
    handle_coordination_responsibilities_read, handle_coordination_scope_changes,
    load_committed_history_entries, parse_continuity_query, report_links_prefix,
    responsibility_record,
};
pub(super) use history_and_continuity::{coordinator_progress_summary, read_progress_heads_batch};
#[cfg(test)]
use history_and_continuity::{
    progress_head_key, project_conv_decode_cursor, project_conv_encode_cursor,
    project_conv_scope_key,
};
use memory::{
    handle_project_memory_export, handle_project_memory_get, handle_project_memory_import,
    handle_project_memory_mutate, handle_project_memory_sync,
};
pub(crate) use progress_prune::load_live_assignment_ids_for_project;
use shared_files_handlers::{
    canonical_abs_project_path, handle_coordination_responsibilities_control,
    handle_coordination_shared_files_read, handle_coordination_shared_files_refresh,
    handle_coordination_shared_files_register, is_lower_hex_64, is_valid_continuity_id,
    validate_auth_source, verify_plain_human_source, SHARED_FILES_MAX_CONTENT_BYTES,
    SHARED_FILES_MAX_ENTRIES, SHARED_FILES_MAX_PATH_BYTES, SHARED_FILES_MAX_PURPOSE_BYTES,
    SHARED_FILES_MAX_RECORD_BYTES,
};

const COORDINATION_NAMESPACE: &str = "project.coordination.binding.v1";

const REPORT_HEAD_NAMESPACE: &str = "project.coordinator.reports.v1";

const PROGRESS_HEAD_NAMESPACE: &str = "project.coordinator.progress.v1";

const PROGRESS_HISTORY_NAMESPACE: &str = "project.coordinator.progress.history.v1";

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
    CoordinationProgressPrune,
    CoordinationProgressRevive,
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
    CoordinationSummary,
    CoordinationBatches,
    ProjectMemory,
    ProjectMemorySync,
    ProjectMemoryExport,
    ProjectMemoryImport,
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
        "/api/v4/project/coordination/progress/prune" => {
            Some(ProjectsRoute::CoordinationProgressPrune)
        }
        "/api/v4/project/coordination/progress/revive" => {
            Some(ProjectsRoute::CoordinationProgressRevive)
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
        "/api/v4/project/coordination/summary" => Some(ProjectsRoute::CoordinationSummary),
        "/api/v4/project/coordination/batches" => Some(ProjectsRoute::CoordinationBatches),
        "/api/v4/project/memory" => Some(ProjectsRoute::ProjectMemory),
        "/api/v4/project/memory/sync" => Some(ProjectsRoute::ProjectMemorySync),
        "/api/v4/project/memory/export" => Some(ProjectsRoute::ProjectMemoryExport),
        "/api/v4/project/memory/import" => Some(ProjectsRoute::ProjectMemoryImport),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::POST
        && matches!(
            path,
            LIFECYCLE_PATH | DAG_ADMISSION_PATH | DAG_VERIFICATION_PATH
        ))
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
                        | "/api/v4/project/coordination/progress/prune"
                        | "/api/v4/project/coordination/progress/revive"
                        | "/api/v4/project/coordination/responsibilities/pause"
                        | "/api/v4/project/coordination/responsibilities/cancel"
                        | "/api/v4/project/coordination/responsibilities/reconcile"
                        | "/api/v4/project/coordination/shared-files/read"
                        | "/api/v4/project/coordination/shared-files/refresh"
                        | "/api/v4/project/coordination/shared-files/register"
                        | "/api/v4/project/memory"
                        | "/api/v4/project/memory/sync"
                        | "/api/v4/project/memory/import",
                )
        )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Some(response) = handle_dispatch_dag_endpoints(
        routes, method, path, query, headers, body, principal, request_id,
    )
    .await
    {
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
        (&Method::POST, ProjectsRoute::CoordinationProgressPrune) => Some(
            progress_prune::handle_coordination_progress_prune(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::CoordinationProgressRevive) => Some(
            progress_revive::handle_coordination_progress_revive(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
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
            handle_coordination_responsibilities_control(
                routes,
                "reconcile",
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationSharedFiles) => Some(
            shared_files::handle(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::CoordinationSummary) => Some(
            handle_coordination_summary(routes, method, path, headers, principal, request_id).await,
        ),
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
        (&Method::GET | &Method::HEAD, ProjectsRoute::ProjectMemory) => Some(
            handle_project_memory_get(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
        (&Method::POST, ProjectsRoute::ProjectMemory) => Some(
            handle_project_memory_mutate(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::ProjectMemorySync) => Some(
            handle_project_memory_sync(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, ProjectsRoute::ProjectMemoryExport) => Some(
            handle_project_memory_export(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, ProjectsRoute::ProjectMemoryImport) => Some(
            handle_project_memory_import(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        _ => None,
    }
}

use crate::routes::normalize_project_path;

use crate::routes::envelopes::percent_unquote;

/// Mirror `packages/tofu-front-rs/host/src/routes/mod.rs`.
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

/// Mirror `packages/tofu-front-rs/host/src/routes`.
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
    let evidence_allowed = principal.is_some_and(|p| p.has_scope("chat"));
    let tenant_str = principal
        .and_then(|p| p.tenant_id.as_deref())
        .unwrap_or("")
        .to_owned();
    let cache_key = crate::routes::owner_coordination_cache::ProgressCacheKey {
        project_path: project.clone(),
        evidence_allowed,
        tenant_id: tenant_str.clone(),
    };
    let data = match routes
        .owner_coordination_cache
        .get_or_compute_progress(owner, cache_key, || {
            compute_coordination_progress(routes, owner, &project, evidence_allowed, &tenant_str)
        })
        .await
    {
        Ok(val) => val,
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        data.as_ref(),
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
        use tofu_turn_lifecycle::task_history::resolve_report_tasks_pure;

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
