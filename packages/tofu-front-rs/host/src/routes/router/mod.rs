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
    normalize_project_path, random_hex, require_owner_id, v4_conditional_read_response,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use std::net::IpAddr;

mod bindings;
mod delegation_grants;
mod delegation_history;
mod instructions_portfolio;
mod model_routing;
mod office_facts;
mod office_facts_support;
pub(in crate::routes) mod office_payroll;
mod office_reports;
pub(in crate::routes) mod proactive_questions;
mod provision;
#[cfg(test)]
mod tests;
mod watchdog_review;

pub(super) use office_payroll::OfficePayrollCache;
pub(super) use office_reports::OfficeReports;

// Cross-module and sibling-submodule re-exports
pub(in crate::routes) use bindings::{
    coordination_binding_page_with_limit, json_truthy, resolve_coordination_binding_rows_batch,
    WORKER_ASSIGNMENT_NAMESPACE,
};
pub(crate) use bindings::{
    coordinator_report_destination, global_router_conversation_id, is_ephemeral_probe_conv_id,
    router_home_location, watchdog_home_location, CoordinationBinding,
};
pub(in crate::routes) use bindings::{read_coordination_binding, watchdog_location};
pub(crate) use delegation_grants::allows_project_follow_up;
use office_facts::read_office_facts;
use office_facts_support::OfficeProjection;
pub(in crate::routes) use office_facts_support::{
    list_namespace_records, read_project_dispatch_assignments_for_office_batch,
};
pub(crate) use proactive_questions::{is_proactive_question_open, QUESTIONS_NAMESPACE};
pub(in crate::routes) use watchdog_review::{
    WATCHDOG_OPEN_SIGNALS_NAMESPACE, WATCHDOG_SIGNALS_NAMESPACE,
};

use bindings::handle_router_projects;
use delegation_grants::{handle_owner_delegation, handle_owner_delegation_post};
use delegation_history::handle_owner_delegation_history;
use instructions_portfolio::{
    handle_instruction_transition, handle_instructions_read, handle_portfolio,
};
use model_routing::{
    handle_router_state, handle_set_session_model, handle_set_worker_model, handle_worker_model,
};
use proactive_questions::handle_confirm_default;
use provision::handle_router_ensure;
use watchdog_review::{
    handle_portfolio_review, handle_watchdog, handle_watchdog_ensure, handle_watchdog_review,
};

pub(super) const PAGE_ROWS: usize = 32;
/// Native protocol upper bound of `storage.v2` `record.list` (`1..=1000`).
pub(in crate::routes) const RECORD_LIST_PROTOCOL_MAX_PAGE: usize = 1000;

pub(super) enum RouterRoute {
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

pub(super) fn match_route(path: &str) -> Option<RouterRoute> {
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
#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, peer_ip, principal, request_id,
    ))
}

async fn handle_inner(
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

pub(super) async fn handle_router_office(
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
