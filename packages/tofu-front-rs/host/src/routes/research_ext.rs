//! Native Rust handlers for remaining Research Foundry write & resume routes
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `PUT` `/api/v4/research/workspace`
//! - `POST` `/api/v4/research/manuscript/scaffold`
//! - `POST` `/api/v4/research/workspace/draft-protocol`
//! - `POST` `/api/v4/research/records/{task_id}/resume`
//! - `POST` `/api/v4/research/actions/{task_id}/resume`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, require_owner_id, v4_bad_request,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::Value;

mod direction_draft_source;
mod manuscript_resume;
mod protocol_draft;
mod published_resume;
mod workspace_save;

pub(super) use published_resume::{ideate_resume_ready, survey_resume_ready};

const RUNS_NAMESPACE: &str = "research.runs.v1";

enum ResearchExtRoute {
    WorkspacePut,
    ManuscriptScaffold,
    DraftProtocol,
    RecordResume(String),
    ActionResume(String),
}

fn match_route(method: &Method, path: &str) -> Option<ResearchExtRoute> {
    match (method, path) {
        (&Method::PUT, "/api/v4/research/workspace") => Some(ResearchExtRoute::WorkspacePut),
        (&Method::POST, "/api/v4/research/manuscript/scaffold") => {
            Some(ResearchExtRoute::ManuscriptScaffold)
        }
        (&Method::POST, "/api/v4/research/workspace/draft-protocol") => {
            Some(ResearchExtRoute::DraftProtocol)
        }
        (&Method::POST, _) => {
            if let Some(rest) = path.strip_prefix("/api/v4/research/records/") {
                if let Some(raw_id) = rest.strip_suffix("/resume") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(ResearchExtRoute::RecordResume(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
            }
            if let Some(rest) = path.strip_prefix("/api/v4/research/actions/") {
                if let Some(raw_id) = rest.strip_suffix("/resume") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(ResearchExtRoute::ActionResume(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match_route(method, path).is_some()
}

fn valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 160
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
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
    let route = match_route(method, path)?;
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        kind @ (ResearchExtRoute::WorkspacePut | ResearchExtRoute::ManuscriptScaffold) => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(parsed) => parsed,
                Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
            };
            let direction = parsed
                .get("direction")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let Some(workspace) = parsed
                .get("workspace")
                .and_then(Value::as_object)
                .filter(|_| !direction.is_empty())
            else {
                return Some(v4_bad_request(
                    method,
                    "direction and workspace are required",
                    path,
                    request_id,
                ));
            };
            let Some(expected_revision) = parsed
                .get("expected_revision")
                .and_then(is_strict_int)
                .filter(|value| *value >= 0)
            else {
                return Some(v4_bad_request(
                    method,
                    "expected_revision must be a non-negative integer",
                    path,
                    request_id,
                ));
            };
            let kind = if matches!(kind, ResearchExtRoute::ManuscriptScaffold) {
                workspace_save::SaveKind::ManuscriptScaffold
            } else {
                workspace_save::SaveKind::Draft
            };
            let lang = parsed
                .get("lang")
                .and_then(Value::as_str)
                .unwrap_or("en")
                .trim();
            let saved = workspace_save::save(
                routes,
                owner,
                direction,
                lang,
                expected_revision,
                workspace,
                kind,
            )
            .await;
            use workspace_save::Error;
            Some(match saved {
                Ok(result) => v4_json_response(method, StatusCode::OK, &result, request_id),
                Err(Error::BadDraft(message)) => v4_bad_request(method, &message, path, request_id),
                Err(Error::Stale) => v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "research_workspace_stale",
                    "Research workspace revision changed",
                    path,
                    request_id,
                ),
                Err(Error::ProtectedWorkspace) => v4_problem_with_code(
                    method,
                    StatusCode::NOT_IMPLEMENTED,
                    "research_workspace_workflow_required",
                    "Stored Research workspace requires its evidence or artifact workflow",
                    path,
                    request_id,
                ),
                Err(Error::Integrity) => {
                    v4_internal_error(method, "internal_error", path, request_id)
                }
                Err(Error::Storage(error)) => {
                    v4_storage_problem(method, &error, path, request_id, false)
                }
            })
        }
        ResearchExtRoute::DraftProtocol => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            Some(
                protocol_draft::draft(
                    routes, method, path, headers, request_id, owner, principal, &parsed,
                )
                .await,
            )
        }
        ResearchExtRoute::RecordResume(task_id) => {
            if !valid_task_id(&task_id) {
                return Some(v4_bad_request(method, "invalid task_id", path, request_id));
            }
            Some(published_resume::resume(routes, method, path, request_id, owner, &task_id).await)
        }
        ResearchExtRoute::ActionResume(task_id) => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if !parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Resume uses the original task policy; replacement fields are not accepted",
                    path,
                    request_id,
                ));
            }
            if !valid_task_id(&task_id) {
                return Some(v4_not_found(method, "Action not found", path, request_id));
            }
            Some(manuscript_resume::resume(routes, method, path, request_id, owner, &task_id).await)
        }
    }
}
