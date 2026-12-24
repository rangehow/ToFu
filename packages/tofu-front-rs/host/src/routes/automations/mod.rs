//! Native Rust handlers for ALL API v4 automation read & write routes (17/17 = 100%
//! of `packages/tofu-front-rs/host/src/routes` + `packages/tofu-business-domains/src/automations/*`):
//! - `GET` / `HEAD` `/api/v4/automations/actions`
//! - `GET` / `HEAD` / `PUT` `/api/v4/automations/skill-source`
//! - `GET` / `HEAD` `/api/v4/automations/definitions`
//! - `GET` / `HEAD` / `PUT` / `DELETE` `/api/v4/automations/definitions/{entity_id}`
//! - `POST` `/api/v4/automations/definitions/{entity_id}/pause`
//! - `GET` / `HEAD` / `POST` `/api/v4/automations/definitions/{entity_id}/runs`
//! - `GET` / `HEAD` `/api/v4/automations/runs/{entity_id}`
//! - `POST` `/api/v4/automations/runs/{entity_id}/{cancel,approve}`
//! - `GET` / `HEAD` / `PUT` `/api/v4/automations/projects`
//! - `GET` / `HEAD` `/api/v4/automations/projects/{entity_id}`
//! - `GET` / `HEAD` `/api/v4/automations/conversations/{conv_id}/attempts/{attempt_id}/presentations`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, parse_query_pairs, percent_decode_segment,
    require_owner_id, sha256_hex, sort_json_value, tenant_id_str, v4_conditional_read_response,
    v4_json_response, v4_payload_too_large, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use tofu_business_domains::automations::contract_and_conditions::storage_schema;
use tofu_business_domains::automations::definitions_and_events::{
    validate_action_contract_doc, validate_action_value,
};

mod definitions;
mod helpers;
mod runs;
mod skill_sources;

pub(super) use definitions::{
    disable_responsibility_definition, publish_responsibility_definition,
};
use definitions::{
    handle_definition, handle_definition_inactive, handle_definition_publish, handle_definitions,
};
pub(super) use helpers::actor_subject_id;
use helpers::{
    canonical_json_str, canonical_project_root, decode_entity, definition_view, is_lower_hex_64,
    is_valid_entity_id, is_valid_history_cursor, is_valid_project_id, is_valid_request_id,
    parse_pagination, repo_get, repo_page, require_manage_scopes, run_view, scope_from_principal,
    validate_and_project_binding, AutoErr, AutoFetchErr, Scope, VersionedEntity,
};
use runs::{
    handle_definition_runs, handle_run, handle_run_approve, handle_run_cancel, handle_run_start,
    validate_builtin_action_args,
};
use skill_sources::{
    cached_actions, handle_actions, handle_presentations, handle_project, handle_project_update,
    handle_projects, handle_skill_source, handle_skill_source_update,
};

const ACTIONS_CONTRACT_JSON: &str =
    include_str!("../../../../../../contracts/automation_actions_v1.json");

const NS_DEFINITION: &str = "automation.definitions.v1";

const NS_RUN: &str = "automation.runs.v1";

const NS_HISTORY: &str = "automation.history.v1";

const NS_TARGET: &str = "automation.targets.v1";

const NS_PRESENTATION: &str = "automation.presentations.v1";

const NS_SKILL_SOURCE: &str = "automation.skillSources.v1";

const SKILL_SOURCE_ID: &str = "mtskills";

const PROJECT_CONTRACT: &str = "tofu.automation-project/v1";

const SAFE_INTEGER_MAX: i64 = 9_007_199_254_740_991;

const MAX_PAGE_ROWS: usize = 8;

const MAX_REQUEST_BYTES: usize = 263_168;

const PROJECT_ROOT_MAX_CHARS: usize = 2048;

const PROJECT_LABEL_MAX_CHARS: usize = 160;

enum AutomationRoute {
    Actions,
    SkillSource,
    Definitions,
    Definition(String),
    DefinitionPause(String),
    DefinitionRuns(String),
    Run(String),
    RunCancel(String),
    RunApprove(String),
    Projects,
    Project(String),
    Presentations { conv_id: String, attempt_id: String },
}

fn match_route(path: &str) -> Option<AutomationRoute> {
    let rest = path.strip_prefix("/api/v4/automations/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["actions"] => Some(AutomationRoute::Actions),
        ["skill-source"] => Some(AutomationRoute::SkillSource),
        ["definitions"] => Some(AutomationRoute::Definitions),
        ["definitions", raw_id] => {
            Some(AutomationRoute::Definition(percent_decode_segment(raw_id)?))
        }
        ["definitions", raw_id, "pause"] => Some(AutomationRoute::DefinitionPause(
            percent_decode_segment(raw_id)?,
        )),
        ["definitions", raw_id, "runs"] => Some(AutomationRoute::DefinitionRuns(
            percent_decode_segment(raw_id)?,
        )),
        ["runs", raw_id] => Some(AutomationRoute::Run(percent_decode_segment(raw_id)?)),
        ["runs", raw_id, "cancel"] => {
            Some(AutomationRoute::RunCancel(percent_decode_segment(raw_id)?))
        }
        ["runs", raw_id, "approve"] => {
            Some(AutomationRoute::RunApprove(percent_decode_segment(raw_id)?))
        }
        ["projects"] => Some(AutomationRoute::Projects),
        ["projects", raw_id] => Some(AutomationRoute::Project(percent_decode_segment(raw_id)?)),
        ["conversations", raw_conv, "attempts", raw_attempt, "presentations"] => {
            Some(AutomationRoute::Presentations {
                conv_id: percent_decode_segment(raw_conv)?,
                attempt_id: percent_decode_segment(raw_attempt)?,
            })
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(AutomationRoute::SkillSource) => method == Method::PUT,
        Some(AutomationRoute::DefinitionPause(_)) => method == Method::POST,
        Some(AutomationRoute::Definition(_)) => matches!(*method, Method::PUT | Method::DELETE),
        Some(AutomationRoute::DefinitionRuns(_)) => method == Method::POST,
        Some(AutomationRoute::Projects) => method == Method::PUT,
        Some(AutomationRoute::RunCancel(_)) => method == Method::POST,
        Some(AutomationRoute::RunApprove(_)) => method == Method::POST,
        _ => false,
    }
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
    let route = match_route(path)?;
    match (method, route) {
        (&Method::GET | &Method::HEAD, AutomationRoute::Actions) => {
            Some(handle_actions(method, path, headers, principal, request_id))
        }
        (&Method::GET | &Method::HEAD, AutomationRoute::SkillSource) => {
            Some(handle_skill_source(routes, method, path, headers, principal, request_id).await)
        }
        (&Method::PUT, AutomationRoute::SkillSource) => Some(
            handle_skill_source_update(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::GET | &Method::HEAD, AutomationRoute::Definitions) => Some(
            handle_definitions(routes, method, path, query, headers, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, AutomationRoute::Definition(id)) => {
            Some(handle_definition(routes, &id, method, path, headers, principal, request_id).await)
        }
        (&Method::POST, AutomationRoute::DefinitionPause(id)) => Some(
            handle_definition_inactive(
                routes, &id, false, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::PUT, AutomationRoute::Definition(id)) => {
            handle_definition_publish(
                routes, &id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::DELETE, AutomationRoute::Definition(id)) => Some(
            handle_definition_inactive(
                routes, &id, true, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::GET | &Method::HEAD, AutomationRoute::DefinitionRuns(id)) => Some(
            handle_definition_runs(
                routes, &id, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, AutomationRoute::DefinitionRuns(id)) => Some(
            handle_run_start(
                routes, &id, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::GET | &Method::HEAD, AutomationRoute::Run(id)) => {
            Some(handle_run(routes, &id, method, path, headers, principal, request_id).await)
        }
        (&Method::POST, AutomationRoute::RunCancel(id)) => Some(
            handle_run_cancel(
                routes, &id, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, AutomationRoute::RunApprove(id)) => {
            handle_run_approve(
                routes, &id, method, path, headers, body, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, AutomationRoute::Projects) => {
            Some(handle_projects(routes, method, path, query, headers, principal, request_id).await)
        }
        (&Method::PUT, AutomationRoute::Projects) => Some(
            handle_project_update(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::GET | &Method::HEAD, AutomationRoute::Project(id)) => {
            Some(handle_project(routes, &id, method, path, headers, principal, request_id).await)
        }
        (
            &Method::GET | &Method::HEAD,
            AutomationRoute::Presentations {
                conv_id,
                attempt_id,
            },
        ) => Some(
            handle_presentations(
                routes,
                &conv_id,
                &attempt_id,
                method,
                path,
                query,
                headers,
                principal,
                request_id,
            )
            .await,
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_catalogue_loads_and_sorts_by_id() {
        let items = cached_actions();
        assert!(!items.is_empty());
        let ids: Vec<&str> = items
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str))
            .collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn entity_and_cursor_validators_match_python() {
        assert!(is_valid_entity_id("auto_1.test-ok"));
        assert!(!is_valid_entity_id(".bad"));
        assert!(!is_valid_entity_id(""));
        assert!(is_valid_history_cursor("0001730000000000:run_abc"));
        assert!(!is_valid_history_cursor("123:run_abc"));
        assert!(is_valid_project_id(&format!("project_{}", "a".repeat(64))));
        assert!(!is_valid_project_id("project_short"));
    }
}
