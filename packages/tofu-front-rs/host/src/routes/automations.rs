//! Native Rust handlers for API v4 automation read & storage-mutation routes
//! (mirrors `routes/api_v1/automations.py` + `lib/automations/*`):
//! - `GET` / `HEAD` `/api/v4/automations/actions`
//! - `GET` / `HEAD` `/api/v4/automations/skill-source`
//! - `GET` / `HEAD` `/api/v4/automations/definitions`
//! - `GET` / `HEAD` `/api/v4/automations/definitions/{entity_id}`
//! - `POST` `/api/v4/automations/definitions/{entity_id}/pause`
//! - `DELETE` `/api/v4/automations/definitions/{entity_id}`
//! - `GET` / `HEAD` `/api/v4/automations/definitions/{entity_id}/runs`
//! - `GET` / `HEAD` `/api/v4/automations/runs/{entity_id}`
//! - `POST` `/api/v4/automations/runs/{entity_id}/cancel`
//! - `GET` / `HEAD` `/api/v4/automations/projects`
//! - `PUT` `/api/v4/automations/projects`
//! - `GET` / `HEAD` `/api/v4/automations/projects/{entity_id}`
//! - `GET` / `HEAD` `/api/v4/automations/conversations/{conv_id}/attempts/{attempt_id}/presentations`
//!
//! Intentionally kept proxied to Python:
//! - `PUT /definitions/{id}` (compiles trigger/condition/schedule graphs)
//! - `POST /definitions/{id}/runs` (admits new run + manual trigger evaluation)
//! - `POST /runs/{id}/approve` (validates action JSON Schema arguments)
//! - `PUT /skill-source` (executes Fernet vault credential sealing).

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

const ACTIONS_CONTRACT_JSON: &str =
    include_str!("../../../../../contracts/automation_actions_v1.json");

const NS_DEFINITION: &str = "automation.definitions.v1";
const NS_RUN: &str = "automation.runs.v1";
const NS_HISTORY: &str = "automation.history.v1";
const NS_TARGET: &str = "automation.targets.v1";
const NS_PRESENTATION: &str = "automation.presentations.v1";
const NS_SKILL_SOURCE: &str = "automation.skillSources.v1";

const SKILL_SOURCE_ID: &str = "mtskills";
const SKILL_SOURCE_CONTRACT: &str = "tofu.automation-skill-source/v1";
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
        Some(AutomationRoute::DefinitionPause(_)) => method == Method::POST,
        Some(AutomationRoute::Definition(_)) => method == Method::DELETE,
        Some(AutomationRoute::Projects) => method == Method::PUT,
        Some(AutomationRoute::RunCancel(_)) => method == Method::POST,
        _ => false,
    }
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
    let route = match_route(path)?;
    match (method, route) {
        (&Method::GET | &Method::HEAD, AutomationRoute::Actions) => {
            Some(handle_actions(method, path, headers, principal, request_id))
        }
        (&Method::GET | &Method::HEAD, AutomationRoute::SkillSource) => {
            Some(handle_skill_source(routes, method, path, headers, principal, request_id).await)
        }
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
        (&Method::GET | &Method::HEAD, AutomationRoute::Run(id)) => {
            Some(handle_run(routes, &id, method, path, headers, principal, request_id).await)
        }
        (&Method::POST, AutomationRoute::RunCancel(id)) => Some(
            handle_run_cancel(
                routes, &id, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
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

// ── Errors, identity scope & validation ───────────────────────────────

struct AutoErr {
    code: &'static str,
    detail: String,
    status: StatusCode,
}

impl AutoErr {
    fn bad_request(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            status: StatusCode::BAD_REQUEST,
        }
    }

    fn not_found(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_not_found",
            detail: detail.into(),
            status: StatusCode::NOT_FOUND,
        }
    }

    fn conflict(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_conflict",
            detail: detail.into(),
            status: StatusCode::CONFLICT,
        }
    }

    fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            code: "forbidden",
            detail: detail.into(),
            status: StatusCode::FORBIDDEN,
        }
    }

    fn integrity(detail: impl Into<String>) -> Self {
        Self {
            code: "automation_storage_integrity",
            detail: detail.into(),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn into_response(self, method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
        if self.status == StatusCode::INTERNAL_SERVER_ERROR {
            return crate::routes::v4_internal_error(
                method,
                "Internal server error",
                path,
                request_id,
            );
        }
        v4_problem_with_code(
            method,
            self.status,
            self.code,
            &self.detail,
            path,
            request_id,
        )
    }
}

enum AutoFetchErr {
    Domain(AutoErr),
    Storage(RouteStorageError),
}

impl AutoFetchErr {
    fn into_response(self, method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
        match self {
            Self::Domain(err) => err.into_response(method, path, request_id),
            Self::Storage(err) => v4_storage_problem(method, &err, path, request_id, false),
        }
    }
}

struct Scope {
    owner_id: i64,
    tenant_opt: Option<String>,
    prefix: String,
}

fn scope_from_principal(principal: Option<&AuthContext>) -> Option<Scope> {
    let owner_id = require_owner_id(principal)?;
    let tenant_str = tenant_id_str(principal);
    let tenant_opt = (!tenant_str.is_empty()).then_some(tenant_str.clone());
    let digest = sha256_hex(tenant_str.as_bytes());
    let prefix = format!("{owner_id}:{}:", &digest[..32]);
    Some(Scope {
        owner_id,
        tenant_opt,
        prefix,
    })
}

fn is_valid_entity_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 160 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_valid_history_cursor(cursor: &str) -> bool {
    let Some((digits, id)) = cursor.split_once(':') else {
        return false;
    };
    digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_digit()) && is_valid_entity_id(id)
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_project_id(id: &str) -> bool {
    id.strip_prefix("project_").is_some_and(is_lower_hex_64)
}

fn parse_pagination(query: Option<&str>, cursor_name: &str) -> Result<(usize, String), AutoErr> {
    let pairs = parse_query_pairs(query);
    let mut seen = HashSet::new();
    let mut limit_raw: Option<String> = None;
    let mut cursor_val = String::new();
    for (k, v) in pairs {
        if (k != "limit" && k != cursor_name) || !seen.insert(k.clone()) {
            return Err(AutoErr::bad_request(
                "invalid_pagination",
                "Invalid automation page query",
            ));
        }
        if k == "limit" {
            limit_raw = Some(v);
        } else {
            cursor_val = v;
        }
    }
    let limit = match limit_raw {
        None => 8usize,
        Some(raw) => {
            if raw.is_empty() || raw.len() > 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(AutoErr::bad_request(
                    "invalid_page_limit",
                    "Invalid automation page limit",
                ));
            }
            let n = raw.parse::<usize>().unwrap_or(0);
            if !(1..=MAX_PAGE_ROWS).contains(&n) {
                return Err(AutoErr::bad_request(
                    "invalid_page_limit",
                    "Automation page limit must be 1..8",
                ));
            }
            n
        }
    };
    Ok((limit, cursor_val))
}

struct VersionedEntity {
    id: String,
    version: i64,
    value: Map<String, Value>,
}

fn decode_entity(
    scope: &Scope,
    entity_id: &str,
    row: &Value,
) -> Result<Option<VersionedEntity>, AutoErr> {
    if row.is_null() {
        return Ok(None);
    }
    let Some(row_obj) = row.as_object() else {
        return Err(AutoErr::integrity("Invalid automation record envelope"));
    };
    let Some(version) = row_obj
        .get("version")
        .and_then(is_strict_int)
        .filter(|v| *v >= 1)
    else {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    };
    let Some(value) = row_obj.get("value").and_then(Value::as_object) else {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    };
    let stored_owner = value.get("ownerId").and_then(is_strict_int);
    let stored_tenant = match value.get("tenantId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(AutoErr::integrity("Invalid automation record identity")),
    };
    let stored_id = value.get("id").and_then(Value::as_str);
    if stored_owner != Some(scope.owner_id)
        || stored_tenant != scope.tenant_opt.as_deref()
        || stored_id != Some(entity_id)
    {
        return Err(AutoErr::integrity("Invalid automation record identity"));
    }
    Ok(Some(VersionedEntity {
        id: entity_id.to_owned(),
        version,
        value: value.clone(),
    }))
}

async fn repo_get(
    routes: &NativeRoutes,
    scope: &Scope,
    namespace: &'static str,
    entity_id: &str,
) -> Result<Option<VersionedEntity>, AutoFetchErr> {
    if !is_valid_entity_id(entity_id) {
        return Err(AutoFetchErr::Domain(AutoErr::bad_request(
            "invalid_entity_id",
            "Invalid automation entity id",
        )));
    }
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
    );
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(AutoFetchErr::Storage)?;
    decode_entity(scope, entity_id, &row).map_err(AutoFetchErr::Domain)
}

async fn repo_page(
    routes: &NativeRoutes,
    scope: &Scope,
    namespace: &'static str,
    limit: usize,
    after: &str,
) -> Result<(Vec<VersionedEntity>, String), AutoFetchErr> {
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(scope.prefix.clone()));
    payload.insert("limit".to_owned(), Value::from(limit as i64));
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    if !after.is_empty() {
        if !is_valid_entity_id(after) {
            return Err(AutoFetchErr::Domain(AutoErr::bad_request(
                "invalid_entity_id",
                "Invalid automation entity id",
            )));
        }
        payload.insert(
            "after_key".to_owned(),
            Value::String(format!("{}{after}", scope.prefix)),
        );
    }
    let raw = routes
        .query("record.list", payload)
        .await
        .map_err(AutoFetchErr::Storage)?;
    let Some(rows) = raw.as_array() else {
        return Err(AutoFetchErr::Domain(AutoErr::integrity(
            "Invalid automation page",
        )));
    };
    if rows.len() > limit {
        return Err(AutoFetchErr::Domain(AutoErr::integrity(
            "Invalid automation page",
        )));
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Automation page escaped its owner",
            )));
        };
        let Some(entity_id) = key.strip_prefix(&scope.prefix) else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Automation page escaped its owner",
            )));
        };
        if !is_valid_entity_id(entity_id) {
            return Err(AutoFetchErr::Domain(AutoErr::bad_request(
                "invalid_entity_id",
                "Invalid automation entity id",
            )));
        }
        let Some(entity) = decode_entity(scope, entity_id, row).map_err(AutoFetchErr::Domain)?
        else {
            return Err(AutoFetchErr::Domain(AutoErr::integrity(
                "Invalid automation record envelope",
            )));
        };
        items.push(entity);
    }
    let next_cursor = if items.len() == limit {
        items.last().map(|e| e.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    Ok((items, next_cursor))
}

// ── Projections ───────────────────────────────────────────────────────

fn definition_view(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let def = val
        .get("definition")
        .and_then(Value::as_object)
        .ok_or_else(|| AutoErr::integrity("Invalid automation definition"))?;
    let digest = val
        .get("compiled")
        .and_then(Value::as_object)
        .and_then(|c| c.get("digest"))
        .cloned()
        .ok_or_else(|| AutoErr::integrity("Invalid automation definition"))?;
    let deleted = val.get("deleted").and_then(Value::as_bool).unwrap_or(false);
    let has_grant = match val.get("grant") {
        None | Some(Value::Null) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Bool(b)) => *b,
        _ => true,
    };
    let enabled = def.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let status = if deleted {
        "retired"
    } else if !has_grant {
        "draft"
    } else if enabled {
        "published"
    } else {
        "paused"
    };
    Ok(json!({
        "id": entity.id,
        "revision": entity.version,
        "definition": Value::Object(def.clone()),
        "digest": digest,
        "status": status,
        "updatedAt": val.get("updatedAt").cloned().unwrap_or(Value::Null),
    }))
}

fn run_view(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(entity.id.clone()));
    out.insert("revision".to_owned(), Value::from(entity.version));
    for field in [
        "definitionId",
        "definitionRevision",
        "definitionDigest",
        "status",
        "createdAt",
        "updatedAt",
        "deadlineAt",
        "trigger",
        "completedAt",
        "cancelReason",
    ] {
        if let Some(v) = val.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    let steps_obj = val
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| AutoErr::integrity("Invalid automation run steps"))?;
    let mut steps_out = Map::new();
    for (step_key, step_val) in steps_obj {
        let Some(sobj) = step_val.as_object() else {
            return Err(AutoErr::integrity("Invalid automation run step"));
        };
        let mut s_out = Map::new();
        for f in [
            "status",
            "attempts",
            "arguments",
            "output",
            "error",
            "startedAt",
            "completedAt",
        ] {
            if let Some(v) = sobj.get(f) {
                s_out.insert(f.to_owned(), v.clone());
            }
        }
        if let Some(approval) = sobj.get("approval").and_then(Value::as_object) {
            let mut a_out = Map::new();
            a_out.insert(
                "requestId".to_owned(),
                approval.get("requestId").cloned().unwrap_or(Value::Null),
            );
            a_out.insert(
                "approvedAt".to_owned(),
                approval.get("approvedAt").cloned().unwrap_or(Value::Null),
            );
            s_out.insert("approval".to_owned(), Value::Object(a_out));
        }
        steps_out.insert(step_key.clone(), Value::Object(s_out));
    }
    out.insert("steps".to_owned(), Value::Object(steps_out));
    Ok(Value::Object(out))
}

fn validate_and_project_binding(entity: &VersionedEntity) -> Result<Value, AutoErr> {
    let val = &entity.value;
    let contract_ok = val.get("contract").and_then(Value::as_str) == Some(PROJECT_CONTRACT);
    let active = val.get("active").and_then(Value::as_bool);
    let root = val.get("root").and_then(Value::as_str).filter(|s| {
        !s.is_empty() && s.chars().count() <= PROJECT_ROOT_MAX_CHARS && !s.contains('\0')
    });
    let label = val
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_LABEL_MAX_CHARS);
    let created_at = val
        .get("createdAt")
        .and_then(is_strict_int)
        .filter(|n| (1..=SAFE_INTEGER_MAX).contains(n));
    let updated_at = val
        .get("updatedAt")
        .and_then(is_strict_int)
        .filter(|n| (1..=SAFE_INTEGER_MAX).contains(n));
    let (Some(active), Some(root), Some(label), Some(created_at), Some(updated_at)) =
        (active, root, label, created_at, updated_at)
    else {
        return Err(AutoErr::integrity("Invalid project binding"));
    };
    let expected_id = format!("project_{}", sha256_hex(root.as_bytes()));
    if !contract_ok || entity.version > SAFE_INTEGER_MAX || expected_id != entity.id {
        return Err(AutoErr::integrity("Invalid project binding"));
    }
    Ok(json!({
        "revision": entity.version,
        "id": entity.id,
        "root": root,
        "label": label,
        "active": active,
        "createdAt": created_at,
        "updatedAt": updated_at,
    }))
}

// ── Route handlers ────────────────────────────────────────────────────

fn cached_actions() -> &'static Vec<Value> {
    static ACTIONS: OnceLock<Vec<Value>> = OnceLock::new();
    ACTIONS.get_or_init(|| {
        let doc: Value = serde_json::from_str(ACTIONS_CONTRACT_JSON)
            .expect("contracts/automation_actions_v1.json must be valid JSON");
        let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(items) = doc.get("actions").and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    by_id.insert(id.to_owned(), item.clone());
                }
            }
        }
        by_id.into_values().collect()
    })
}

fn handle_actions(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": cached_actions()}),
        request_id,
    )
}

async fn handle_skill_source(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(NS_SKILL_SOURCE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{}{SKILL_SOURCE_ID}", scope.prefix)),
    );
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    let row = match routes.query("record.get", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let entity = match decode_entity(&scope, SKILL_SOURCE_ID, &row) {
        Ok(e) => e,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let Some(entity) = entity else {
        let data = json!({
            "id": SKILL_SOURCE_ID,
            "revision": 0,
            "environment": "prod",
            "active": false,
            "credentialConfigured": false,
        });
        return v4_conditional_read_response(method, headers, &data, request_id);
    };
    let val = &entity.value;
    let exact_keys = [
        "contract",
        "id",
        "ownerId",
        "tenantId",
        "environment",
        "active",
        "credentialRef",
        "credentialSeal",
        "createdAt",
        "updatedAt",
        "command",
    ];
    let keys_ok = val.len() == exact_keys.len() && exact_keys.iter().all(|k| val.contains_key(*k));
    let valid = keys_ok
        && val.get("contract").and_then(Value::as_str) == Some(SKILL_SOURCE_CONTRACT)
        && val.get("id").and_then(Value::as_str) == Some(SKILL_SOURCE_ID)
        && val.get("active").is_some_and(Value::is_boolean)
        && val.get("environment").is_some_and(Value::is_string)
        && val.get("createdAt").and_then(is_strict_int).is_some()
        && val.get("updatedAt").and_then(is_strict_int).is_some()
        && entity.version <= SAFE_INTEGER_MAX;
    if !valid {
        return AutoErr::integrity("Invalid owned source record")
            .into_response(method, path, request_id);
    }
    let cred_configured = !val.get("credentialRef").is_none_or(Value::is_null);
    let data = json!({
        "id": SKILL_SOURCE_ID,
        "revision": entity.version,
        "credentialConfigured": cred_configured,
        "environment": val["environment"],
        "active": val["active"],
        "createdAt": val["createdAt"],
        "updatedAt": val["updatedAt"],
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_definitions(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (limit, after) = match parse_pagination(query, "after") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let (rows, next_cursor) = match repo_page(routes, &scope, NS_DEFINITION, limit, &after).await {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let mut items = Vec::with_capacity(rows.len());
    for entity in &rows {
        match definition_view(entity) {
            Ok(v) => items.push(v),
            Err(err) => return err.into_response(method, path, request_id),
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": items, "nextCursor": next_cursor}),
        request_id,
    )
}

async fn handle_definition(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let entity = match repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match definition_view(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_definition_runs(
    routes: &NativeRoutes,
    definition_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (limit, before) = match parse_pagination(query, "before") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    // Verify owned definition exists first (mirrors AutomationManagement.history).
    match repo_get(routes, &scope, NS_DEFINITION, definition_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    }
    if !before.is_empty() && !is_valid_history_cursor(&before) {
        return AutoErr::bad_request(
            "invalid_history_cursor",
            "Invalid automation history cursor",
        )
        .into_response(method, path, request_id);
    }
    let hist_prefix = format!("{}{definition_id}:", scope.prefix);
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(NS_HISTORY.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(hist_prefix.clone()));
    payload.insert(
        "before_key".to_owned(),
        Value::String(format!(
            "{hist_prefix}{}",
            if before.is_empty() { "~" } else { &before }
        )),
    );
    payload.insert("limit".to_owned(), Value::from(limit as i64));
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    let raw = match routes.query("record.list", payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return AutoErr::integrity("Invalid automation history page")
            .into_response(method, path, request_id);
    };
    if rows.len() > limit {
        return AutoErr::integrity("Invalid automation history page")
            .into_response(method, path, request_id);
    }

    let mut views = Vec::with_capacity(rows.len());
    let mut prev_cursor: Option<String> = None;
    for row in rows {
        let Some(pointer) = row.get("value").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid owned history pointer")
                .into_response(method, path, request_id);
        };
        let ptr_tenant = match pointer.get("tenantId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::integrity("Invalid owned history pointer")
                    .into_response(method, path, request_id);
            }
        };
        let ptr_created = pointer
            .get("createdAt")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let ptr_id = pointer.get("id").and_then(Value::as_str);
        if pointer.get("definitionId").and_then(Value::as_str) != Some(definition_id)
            || pointer.get("ownerId").and_then(is_strict_int) != Some(scope.owner_id)
            || ptr_tenant != scope.tenant_opt.as_deref()
            || ptr_created.is_none()
            || ptr_id.is_none()
        {
            return AutoErr::integrity("Invalid owned history pointer")
                .into_response(method, path, request_id);
        }
        let run_entity = match repo_get(routes, &scope, NS_RUN, ptr_id.unwrap()).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return AutoErr::integrity("History has no matching run")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        let run_created = run_entity.value.get("createdAt").and_then(Value::as_f64);
        if run_entity.value.get("definitionId").and_then(Value::as_str) != Some(definition_id)
            || run_created != ptr_created
        {
            return AutoErr::integrity("History has no matching run")
                .into_response(method, path, request_id);
        }
        let cursor = format!(
            "{:016}:{}",
            (run_created.unwrap() * 1000.0) as i64,
            run_entity.id
        );
        if row.get("key").and_then(Value::as_str) != Some(format!("{hist_prefix}{cursor}").as_str())
        {
            return AutoErr::integrity("Invalid history index key")
                .into_response(method, path, request_id);
        }
        if let Some(ref prev) = prev_cursor {
            if cursor >= *prev {
                return AutoErr::integrity("Invalid history ordering")
                    .into_response(method, path, request_id);
            }
        }
        prev_cursor = Some(cursor);
        match run_view(&run_entity) {
            Ok(v) => views.push(v),
            Err(err) => return err.into_response(method, path, request_id),
        }
    }
    let next_cursor = if views.len() == limit {
        prev_cursor.unwrap_or_default()
    } else {
        String::new()
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": views, "nextCursor": next_cursor}),
        request_id,
    )
}

async fn handle_run(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let entity = match repo_get(routes, &scope, NS_RUN, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match run_view(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

async fn handle_projects(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (limit, after) = match parse_pagination(query, "after") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let (rows, next_cursor) = match repo_page(routes, &scope, NS_TARGET, limit, &after).await {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let mut items = Vec::with_capacity(rows.len());
    for entity in &rows {
        match validate_and_project_binding(entity) {
            Ok(v) => items.push(v),
            Err(err) => return err.into_response(method, path, request_id),
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": items, "nextCursor": next_cursor}),
        request_id,
    )
}

async fn handle_project(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    // Mirrors `AutomationProjects.binding`: non-project id returns 404, not 400.
    if !is_valid_project_id(entity_id) {
        return AutoErr::not_found("Automation project does not exist")
            .into_response(method, path, request_id);
    }
    let entity = match repo_get(routes, &scope, NS_TARGET, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation project does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match validate_and_project_binding(&entity) {
        Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_presentations(
    routes: &NativeRoutes,
    conv_id: &str,
    attempt_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (limit, after) = match parse_pagination(query, "after") {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    if conv_id.is_empty() || conv_id.chars().count() > 256 {
        return AutoErr::bad_request("invalid_entity_id", "Invalid presentation conversation")
            .into_response(method, path, request_id);
    }
    if attempt_id.is_empty() || attempt_id.chars().count() > 128 {
        return AutoErr::bad_request("invalid_entity_id", "Invalid presentation attempt")
            .into_response(method, path, request_id);
    }
    if !after.is_empty() && !is_lower_hex_64(&after) {
        return AutoErr::bad_request("invalid_history_cursor", "Invalid presentation cursor")
            .into_response(method, path, request_id);
    }

    let mut att_payload = Map::new();
    att_payload.insert(
        "attempt_id".to_owned(),
        Value::String(attempt_id.to_owned()),
    );
    att_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    let attempt = match routes.query("turn.attempt.get", att_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return AutoErr::not_found("Presentation attempt does not exist")
                .into_response(method, path, request_id);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if attempt.get("conversationId").and_then(Value::as_str) != Some(conv_id) {
        return AutoErr::not_found("Presentation attempt does not exist")
            .into_response(method, path, request_id);
    }

    let pres_prefix = format!(
        "{}{}:{}:",
        scope.prefix,
        sha256_hex(conv_id.as_bytes()),
        sha256_hex(attempt_id.as_bytes())
    );
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(NS_PRESENTATION.to_owned()),
    );
    list_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    list_payload.insert("prefix".to_owned(), Value::String(pres_prefix.clone()));
    list_payload.insert("limit".to_owned(), Value::from(limit as i64));
    if !after.is_empty() {
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(format!("{pres_prefix}{after}")),
        );
    }
    let raw = match routes.query("record.list", list_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return AutoErr::integrity("Invalid presentation page")
            .into_response(method, path, request_id);
    };
    if rows.len() > limit {
        return AutoErr::integrity("Invalid presentation page")
            .into_response(method, path, request_id);
    }

    let mut result = Vec::with_capacity(rows.len());
    let mut last_cursor = String::new();
    for row in rows {
        let Some(pointer) = row.get("value").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        };
        let ptr_tenant = match pointer.get("tenantId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::integrity("Invalid owned presentation reference")
                    .into_response(method, path, request_id);
            }
        };
        let Some(ptr_id) = pointer
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| is_lower_hex_64(s))
        else {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        };
        if pointer.get("ownerId").and_then(is_strict_int) != Some(scope.owner_id)
            || ptr_tenant != scope.tenant_opt.as_deref()
            || pointer.get("conversationId").and_then(Value::as_str) != Some(conv_id)
            || pointer.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
            || row.get("key").and_then(Value::as_str)
                != Some(format!("{pres_prefix}{ptr_id}").as_str())
            || (!last_cursor.is_empty() && ptr_id <= last_cursor.as_str())
        {
            return AutoErr::integrity("Invalid owned presentation reference")
                .into_response(method, path, request_id);
        }
        last_cursor = ptr_id.to_owned();
        let Some(run_id) = pointer.get("runId").and_then(Value::as_str) else {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        };
        let Some(step_id) = pointer.get("stepId").and_then(Value::as_str) else {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        };
        let run_entity = match repo_get(routes, &scope, NS_RUN, run_id).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                return AutoErr::integrity("Presentation has no matching run output")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        let step_state = run_entity
            .value
            .get("steps")
            .and_then(Value::as_object)
            .and_then(|s| s.get(step_id))
            .and_then(Value::as_object);
        let evidence = run_entity
            .value
            .get("trigger")
            .and_then(Value::as_object)
            .and_then(|t| t.get("evidence"))
            .and_then(Value::as_object);
        let step_ok = step_state.is_some_and(|st| {
            st.get("status").and_then(Value::as_str) == Some("succeeded")
                && st
                    .get("effectKey")
                    .and_then(Value::as_str)
                    .is_some_and(|ek| sha256_hex(ek.as_bytes()) == ptr_id)
        });
        let evidence_ok = evidence.is_some_and(|ev| {
            ["attemptId", "turnId", "conversationId"]
                .iter()
                .all(|k| ev.get(*k) == pointer.get(*k))
        });
        if !step_ok || !evidence_ok {
            return AutoErr::integrity("Presentation has no matching run output")
                .into_response(method, path, request_id);
        }
        // Validate target against attempt (mirrors presentation_index.validate_target).
        let ev = evidence.unwrap();
        let target_ok = ev.get("conversationId") == attempt.get("conversationId")
            && ev.get("attemptId") == attempt.get("attemptId")
            && ev.get("turnId") == attempt.get("turnId");
        if !target_ok {
            return AutoErr::integrity("Presentation target does not match attempt")
                .into_response(method, path, request_id);
        }
        let mut item = Map::new();
        for (k, v) in pointer {
            if k != "ownerId" && k != "tenantId" {
                item.insert(k.clone(), v.clone());
            }
        }
        item.insert(
            "output".to_owned(),
            step_state
                .and_then(|st| st.get("output"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        result.push(Value::Object(item));
    }

    let next_cursor = if rows.len() == limit {
        last_cursor
    } else {
        String::new()
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"items": result, "nextCursor": next_cursor}),
        request_id,
    )
}

// ── Wave 4 Automation storage mutations ──────────────────────────────

fn is_valid_request_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn canonical_json_str(value: &Value) -> String {
    serde_json::to_string(&sort_json_value(value)).unwrap_or_else(|_| "{}".to_owned())
}

fn actor_subject_id(principal: &AuthContext, owner_id: i64) -> String {
    if !principal.key_id.is_empty() {
        principal.key_id.clone()
    } else {
        format!("user:{owner_id}")
    }
}

fn require_manage_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read") || !ctx.has_scope("automations:manage") {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn lexical_normpath(raw: &str) -> String {
    let path = Path::new(raw);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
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

fn canonical_project_root(
    value: &str,
    must_exist: bool,
    follow_aliases: bool,
) -> Result<String, AutoErr> {
    if value.is_empty()
        || value.contains('\0')
        || value.chars().count() > PROJECT_ROOT_MAX_CHARS
        || !Path::new(value).is_absolute()
    {
        return Err(AutoErr::bad_request(
            "invalid_project_root",
            "Project root must be an absolute bounded path",
        ));
    }
    let root = if follow_aliases {
        let resolved = std::fs::canonicalize(value).map_err(|_| {
            AutoErr::bad_request("invalid_project_root", "Project root is unavailable")
        })?;
        if must_exist && !resolved.is_dir() {
            return Err(AutoErr::bad_request(
                "invalid_project_root",
                "Project root is unavailable",
            ));
        }
        resolved.to_string_lossy().into_owned()
    } else {
        let norm = lexical_normpath(value);
        if must_exist && !Path::new(&norm).is_dir() {
            return Err(AutoErr::bad_request(
                "invalid_project_root",
                "Project root is unavailable",
            ));
        }
        norm
    };
    if root.chars().count() > PROJECT_ROOT_MAX_CHARS {
        return Err(AutoErr::bad_request(
            "invalid_project_root",
            "Canonical project root exceeds its bound",
        ));
    }
    Ok(root)
}

#[allow(clippy::too_many_arguments)]
async fn handle_definition_inactive(
    routes: &NativeRoutes,
    entity_id: &str,
    retire: bool,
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
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    let (ctx, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(expected_rev), Some(req_id)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| v >= 0),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation RevisionRequest",
        )
        .into_response(method, path, request_id);
    };

    let entity = match repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::not_found("Automation resource does not exist")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    let cmd_id_stored = entity
        .value
        .get("publicationCommand")
        .and_then(Value::as_object)
        .and_then(|c| c.get("id"))
        .and_then(Value::as_str);
    let cas_version = if entity.version == expected_rev {
        entity.version
    } else if entity.version == expected_rev + 1 && cmd_id_stored == Some(req_id) {
        expected_rev
    } else {
        return AutoErr::conflict("Automation definition revision changed")
            .into_response(method, path, request_id);
    };

    let Some(mut definition) = entity
        .value
        .get("definition")
        .and_then(Value::as_object)
        .cloned()
    else {
        return AutoErr::integrity("Invalid automation definition")
            .into_response(method, path, request_id);
    };
    definition.insert("enabled".to_owned(), Value::Bool(false));
    let Some(actions) = entity
        .value
        .get("compiled")
        .and_then(Value::as_object)
        .and_then(|c| c.get("actions"))
    else {
        return AutoErr::integrity("Invalid automation definition")
            .into_response(method, path, request_id);
    };

    let mode = if retire { "retire" } else { "pause" };
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let def_key = format!("{}{}", scope.prefix, entity.id);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("definition_key".to_owned(), Value::String(def_key));
    payload.insert("expected_version".to_owned(), Value::from(cas_version));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
    payload.insert("record".to_owned(), Value::Null);
    payload.insert(
        "definition_json".to_owned(),
        Value::String(canonical_json_str(&Value::Object(definition))),
    );
    payload.insert(
        "actions_json".to_owned(),
        Value::String(canonical_json_str(actions)),
    );
    payload.insert("first_due_ms".to_owned(), Value::Null);
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let row = match routes
        .command("automation.definition.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let saved = match decode_entity(&scope, entity_id, &row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match definition_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_project_update(
    routes: &NativeRoutes,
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
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    let (ctx, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedRevision", "requestId", "root", "label", "active"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(expected_rev), Some(req_id), Some(raw_root), Some(label), Some(active)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|v| (0..=SAFE_INTEGER_MAX).contains(v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("root")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_ROOT_MAX_CHARS),
        parsed
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= PROJECT_LABEL_MAX_CHARS),
        parsed.get("active").and_then(Value::as_bool),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation ProjectUpdateRequest",
        )
        .into_response(method, path, request_id);
    };

    let raw_root_owned = raw_root.to_owned();
    let root = match tokio::task::spawn_blocking(move || {
        canonical_project_root(&raw_root_owned, active, active)
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => return err.into_response(method, path, request_id),
        Err(_) => {
            return AutoErr::bad_request("invalid_project_root", "Project root is unavailable")
                .into_response(method, path, request_id)
        }
    };
    let identity = format!("project_{}", sha256_hex(root.as_bytes()));
    let project_key = format!("{}{identity}", scope.prefix);
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("project_key".to_owned(), Value::String(project_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("root".to_owned(), Value::String(root));
    payload.insert("label".to_owned(), Value::String(label.to_owned()));
    payload.insert("active".to_owned(), Value::Bool(active));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let row = match routes
        .command("automation.project.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let saved = match decode_entity(&scope, &identity, &row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid project binding")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match validate_and_project_binding(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_run_cancel(
    routes: &NativeRoutes,
    entity_id: &str,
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
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    let (_, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["requestId", "reason"])) {
        Ok(map) => map,
        Err(detail) => {
            return AutoErr::bad_request("invalid_management_request", detail)
                .into_response(method, path, request_id)
        }
    };
    let (Some(req_id), Some(reason)) = (
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 1000),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation CancelRequest",
        )
        .into_response(method, path, request_id);
    };
    if !is_valid_entity_id(entity_id) {
        return AutoErr::bad_request("invalid_entity_id", "Invalid automation entity id")
            .into_response(method, path, request_id);
    }

    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert(
        "run_key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
    );
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let res = match routes.command("automation.run.cancel", payload, None).await {
        Ok(val) => val,
        Err(err) if err.code == "database_not_found" => {
            return AutoErr::not_found("Automation run does not exist")
                .into_response(method, path, request_id)
        }
        Err(err) if err.code == "database_conflict" => {
            return AutoErr::conflict(err.message).into_response(method, path, request_id)
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(run_row) = res.get("run") else {
        return AutoErr::integrity("Invalid automation record envelope")
            .into_response(method, path, request_id);
    };
    let saved = match decode_entity(&scope, entity_id, run_row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id)
        }
        Err(err) => return err.into_response(method, path, request_id),
    };
    match run_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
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
