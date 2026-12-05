//! Native Rust handlers for ALL API v4 automation read & write routes (17/17 = 100%
//! of `routes/api_v1/automations.py` + `lib/automations/*`):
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
    civil_from_unix_secs, is_strict_int, now_millis, parse_json_body, parse_query_pairs,
    percent_decode_segment, require_owner_id, sha256_hex, sort_json_value, tenant_id_str,
    unix_secs_from_civil, v4_conditional_read_response, v4_json_response, v4_payload_too_large,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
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

#[derive(Clone)]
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

fn skill_source_cred_scope(owner_id: i64, tenant: &str) -> String {
    let raw = format!("tofu.mtskills-credential-scope/v1\n{owner_id}\n{tenant}");
    sha256_hex(raw.as_bytes())[..24].to_owned()
}

fn skill_source_cred_seal(owner_id: i64, tenant: &str, token: &str) -> String {
    let payload = json!([
        "tofu.mtskills-credential-content/v1",
        owner_id,
        tenant,
        token
    ]);
    let encoded = serde_json::to_string(&payload).unwrap_or_default();
    sha256_hex(encoded.as_bytes())
}

fn is_valid_skill_source_cred_ref(owner_id: i64, tenant: &str, reference: &str) -> bool {
    let expected_prefix = skill_source_cred_scope(owner_id, tenant);
    reference.split_once('_').is_some_and(|(p, hex32)| {
        p == expected_prefix
            && hex32.len() == 32
            && hex32
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn validate_skill_source_entity(scope: &Scope, entity: &VersionedEntity) -> Result<Value, AutoErr> {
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
    let tenant_str = scope.tenant_opt.as_deref().unwrap_or("");
    let keys_ok = val.len() == exact_keys.len() && exact_keys.iter().all(|k| val.contains_key(*k));
    let env_ok = val
        .get("environment")
        .and_then(Value::as_str)
        .is_some_and(|e| matches!(e, "prod" | "test" | "dev"));
    let owner_ok = val.get("ownerId").and_then(is_strict_int) == Some(scope.owner_id);
    let tenant_ok = match &scope.tenant_opt {
        None => val.get("tenantId").is_some_and(Value::is_null),
        Some(t) => val.get("tenantId").and_then(Value::as_str) == Some(t.as_str()),
    };
    let active = val.get("active").and_then(Value::as_bool);
    let cred_ref = val.get("credentialRef");
    let cred_seal = val.get("credentialSeal");
    let cred_ok = match (cred_ref, cred_seal, active) {
        (Some(Value::Null), Some(Value::Null), Some(false)) => true,
        (Some(Value::String(r)), Some(Value::String(s)), Some(_)) => {
            is_valid_skill_source_cred_ref(scope.owner_id, tenant_str, r) && is_lower_hex_64(s)
        }
        _ => false,
    };
    let cmd_ok = val
        .get("command")
        .and_then(Value::as_object)
        .is_some_and(|c| {
            c.len() == 3
                && c.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(is_valid_request_id)
                && c.get("digest")
                    .and_then(Value::as_str)
                    .is_some_and(is_lower_hex_64)
                && c.get("actorSubjectId")
                    .and_then(Value::as_str)
                    .is_some_and(|a| !a.is_empty() && a.chars().count() <= 256)
        });
    let valid = keys_ok
        && val.get("contract").and_then(Value::as_str) == Some(SKILL_SOURCE_CONTRACT)
        && val.get("id").and_then(Value::as_str) == Some(SKILL_SOURCE_ID)
        && owner_ok
        && tenant_ok
        && env_ok
        && cred_ok
        && cmd_ok
        && val
            .get("createdAt")
            .and_then(is_strict_int)
            .is_some_and(|t| (1..=SAFE_INTEGER_MAX).contains(&t))
        && val
            .get("updatedAt")
            .and_then(is_strict_int)
            .is_some_and(|t| (1..=SAFE_INTEGER_MAX).contains(&t))
        && entity.version <= SAFE_INTEGER_MAX;
    if !valid {
        return Err(AutoErr::integrity("Invalid owned source record"));
    }
    let cred_configured = !val.get("credentialRef").is_none_or(Value::is_null);
    Ok(json!({
        "id": SKILL_SOURCE_ID,
        "revision": entity.version,
        "credentialConfigured": cred_configured,
        "environment": val["environment"],
        "active": val["active"],
        "createdAt": val["createdAt"],
        "updatedAt": val["updatedAt"],
    }))
}

async fn fetch_skill_source_binding(
    routes: &NativeRoutes,
    scope: &Scope,
) -> Result<Option<VersionedEntity>, AutoFetchErr> {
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
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(AutoFetchErr::Storage)?;
    let entity = decode_entity(scope, SKILL_SOURCE_ID, &row).map_err(AutoFetchErr::Domain)?;
    if let Some(ref ent) = entity {
        validate_skill_source_entity(scope, ent).map_err(AutoFetchErr::Domain)?;
    }
    Ok(entity)
}

fn cleanup_obsolete_skill_source_stages(
    config_dir: &Path,
    owner_id: i64,
    tenant: &str,
    entity: &VersionedEntity,
) {
    let prefix = format!("skill.{}_", skill_source_cred_scope(owner_id, tenant));
    let current_name = entity
        .value
        .get("credentialRef")
        .and_then(Value::as_str)
        .map(|r| format!("skill.{r}"));
    for row in crate::routes::fernet::vault_list_entries_raw(config_dir) {
        let Some(name) = row.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !name.starts_with(&prefix) || current_name.as_deref() == Some(name) {
            continue;
        }
        let note = row.get("note").and_then(Value::as_str).unwrap_or("");
        let parts: Vec<&str> = note.split(':').collect();
        if parts.len() == 3
            && parts[0] == "as"
            && !parts[1].is_empty()
            && parts[1].bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(stage_rev) = parts[1].parse::<i64>() {
                if stage_rev < entity.version {
                    let _ = crate::routes::fernet::vault_delete_entry(config_dir, name);
                }
            }
        }
    }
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
    let entity = match fetch_skill_source_binding(routes, &scope).await {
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
    match validate_skill_source_entity(&scope, &entity) {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => err.into_response(method, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_skill_source_update(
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
    let Some(scope) = scope_from_principal(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if body.len() > MAX_REQUEST_BYTES {
        return v4_payload_too_large(method, MAX_REQUEST_BYTES, path, request_id);
    }
    for req_scope in ["automations:read", "automations:manage", "skills:install"] {
        if !ctx.has_scope(req_scope) {
            return AutoErr::forbidden(format!("Missing required scope: {req_scope}"))
                .into_response(method, path, request_id);
        }
    }
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(_) => {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Source configuration requires an object",
            )
            .into_response(method, path, request_id);
        }
    };
    let has_cred_key = parsed.contains_key("credential");
    let token_opt: Option<&str> = if has_cred_key {
        match parsed.get("credential") {
            Some(Value::Null) => None,
            Some(Value::String(s))
                if !s.is_empty()
                    && s.len() <= 8192
                    && s.bytes().all(|b| (33..=126).contains(&b)) =>
            {
                Some(s.as_str())
            }
            _ => {
                return AutoErr::bad_request(
                    "skills_provider_configuration",
                    "Invalid skill source credential",
                )
                .into_response(method, path, request_id);
            }
        }
    } else {
        None
    };

    let allowed_keys = [
        "expectedRevision",
        "requestId",
        "environment",
        "active",
        "credential",
    ];
    let unknown_key = parsed.keys().any(|k| !allowed_keys.contains(&k.as_str()));
    let (Some(expected_rev), Some(req_id), Some(environment), Some(active)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|v| (0..=SAFE_INTEGER_MAX).contains(v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed
            .get("environment")
            .and_then(Value::as_str)
            .filter(|e| matches!(*e, "prod" | "test" | "dev")),
        parsed.get("active").and_then(Value::as_bool),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid skill source configuration",
        )
        .into_response(method, path, request_id);
    };
    if unknown_key {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid skill source configuration",
        )
        .into_response(method, path, request_id);
    }

    let current = match fetch_skill_source_binding(routes, &scope).await {
        Ok(e) => e,
        Err(err) => return err.into_response(method, path, request_id),
    };
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut reference = current
        .as_ref()
        .and_then(|e| e.value.get("credentialRef"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut seal = current
        .as_ref()
        .and_then(|e| e.value.get("credentialSeal"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if has_cred_key {
        if let Some(tok) = token_opt {
            let Ok(rand_bytes) = crate::routes::fernet::random_bytes(16) else {
                return AutoErr::bad_request(
                    "skills_provider_configuration",
                    "Credential staging is unavailable",
                )
                .into_response(method, path, request_id);
            };
            let suffix = hex::encode(rand_bytes);
            reference = Some(format!(
                "{}_{suffix}",
                skill_source_cred_scope(scope.owner_id, &tenant_str)
            ));
            seal = Some(skill_source_cred_seal(scope.owner_id, &tenant_str, tok));
        } else {
            reference = None;
            seal = None;
        }
    }

    if (reference.is_none() != seal.is_none()) || (active && reference.is_none()) {
        return AutoErr::bad_request(
            "skills_provider_configuration",
            "Invalid owned source configuration",
        )
        .into_response(method, path, request_id);
    }
    if let Some(ref r) = reference {
        if !is_valid_skill_source_cred_ref(scope.owner_id, &tenant_str, r) {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Invalid owned source configuration",
            )
            .into_response(method, path, request_id);
        }
    }

    let source_key = format!("{}{SKILL_SOURCE_ID}", scope.prefix);
    let actor = actor_subject_id(ctx, scope.owner_id);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str.clone()));
    payload.insert("source_key".to_owned(), Value::String(source_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("actor_subject_id".to_owned(), Value::String(actor));
    payload.insert(
        "environment".to_owned(),
        Value::String(environment.to_owned()),
    );
    payload.insert("active".to_owned(), Value::Bool(active));
    payload.insert(
        "credential_ref".to_owned(),
        reference.clone().map_or(Value::Null, Value::String),
    );
    payload.insert(
        "credential_seal".to_owned(),
        seal.clone().map_or(Value::Null, Value::String),
    );
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));

    let mut digest_map = payload.clone();
    digest_map.remove("credential_ref");
    digest_map.remove("now_ms");
    let digest = sha256_hex(canonical_json_str(&Value::Object(digest_map)).as_bytes());

    if let Some(ref cur) = current {
        let cur_cmd_id = cur
            .value
            .get("command")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str);
        let cur_digest = cur
            .value
            .get("command")
            .and_then(|c| c.get("digest"))
            .and_then(Value::as_str);
        if cur.version == expected_rev + 1
            && cur_cmd_id == Some(req_id)
            && cur_digest == Some(digest.as_str())
        {
            return match validate_skill_source_entity(&scope, cur) {
                Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                Err(err) => err.into_response(method, path, request_id),
            };
        }
    }

    let config_dir = routes.config_dir();
    if let Some(cur) = current.clone() {
        let cfg = config_dir.clone();
        let owner = scope.owner_id;
        let tenant_copy = tenant_str.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_obsolete_skill_source_stages(&cfg, owner, &tenant_copy, &cur);
        })
        .await;
    }

    let staged: Option<String> = if has_cred_key && token_opt.is_some() {
        reference.as_ref().map(|r| format!("skill.{r}"))
    } else {
        None
    };
    if let (Some(ref staged_name), Some(tok)) = (&staged, token_opt) {
        let cfg = config_dir.clone();
        let name_owned = staged_name.clone();
        let tok_owned = tok.to_owned();
        let note = format!("as:{expected_rev}:{digest}");
        let stage_res = tokio::task::spawn_blocking(move || {
            crate::routes::fernet::vault_create_entry_unique(
                &cfg,
                &name_owned,
                &tok_owned,
                Some(&note),
            )
        })
        .await;
        if !matches!(stage_res, Ok(Ok(_))) {
            return AutoErr::bad_request(
                "skills_provider_configuration",
                "Credential staging is unavailable",
            )
            .into_response(method, path, request_id);
        }
    }

    let accepted: VersionedEntity = match routes
        .command("automation.skills.source.update", payload, None)
        .await
    {
        Ok(row) => match decode_entity(&scope, SKILL_SOURCE_ID, &row) {
            Ok(Some(ent)) => ent,
            Ok(None) => {
                return AutoErr::integrity("Skill source acknowledgement is missing")
                    .into_response(method, path, request_id);
            }
            Err(err) => return err.into_response(method, path, request_id),
        },
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_conflict" | "database_invalid_payload" | "database_forbidden"
            ) =>
        {
            if let Some(staged_name) = staged {
                let cfg = config_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::routes::fernet::vault_delete_entry(&cfg, &staged_name);
                })
                .await;
            }
            if err.code == "database_conflict" {
                return AutoErr::conflict("Skill source revision or request changed")
                    .into_response(method, path, request_id);
            }
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_unavailable" | "database_timeout"
            ) =>
        {
            match fetch_skill_source_binding(routes, &scope).await {
                Ok(Some(ent))
                    if ent.version == expected_rev + 1
                        && ent
                            .value
                            .get("command")
                            .and_then(|c| c.get("id"))
                            .and_then(Value::as_str)
                            == Some(req_id)
                        && ent
                            .value
                            .get("command")
                            .and_then(|c| c.get("digest"))
                            .and_then(Value::as_str)
                            == Some(digest.as_str()) =>
                {
                    ent
                }
                _ => return v4_storage_problem(method, &err, path, request_id, false),
            }
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let view = match validate_skill_source_entity(&scope, &accepted) {
        Ok(v) => v,
        Err(err) => return err.into_response(method, path, request_id),
    };

    let accepted_ref_name = accepted
        .value
        .get("credentialRef")
        .and_then(Value::as_str)
        .map(|r| format!("skill.{r}"));
    let cfg = config_dir;
    let owner = scope.owner_id;
    let tenant_copy = tenant_str;
    let accepted_clone = accepted.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(staged_name) = staged {
            if accepted_ref_name.as_deref() != Some(staged_name.as_str()) {
                let _ = crate::routes::fernet::vault_delete_entry(&cfg, &staged_name);
            }
        }
        cleanup_obsolete_skill_source_stages(&cfg, owner, &tenant_copy, &accepted_clone);
    })
    .await;

    v4_json_response(method, StatusCode::OK, &view, request_id)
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

const RUN_CONTRACT: &str = "tofu.automation-run/v1";

fn require_execute_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read") || !ctx.has_scope("automations:execute") {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn require_approve_scopes(
    principal: Option<&AuthContext>,
) -> Result<(&AuthContext, Scope), AutoErr> {
    let Some(ctx) = principal else {
        return Err(AutoErr::forbidden("Missing authenticated principal"));
    };
    if !ctx.has_scope("automations:read")
        || !ctx.has_scope("automations:manage")
        || !ctx.has_scope("automations:execute")
    {
        return Err(AutoErr::forbidden("Missing required automation scopes"));
    }
    let Some(scope) = scope_from_principal(Some(ctx)) else {
        return Err(AutoErr::forbidden("Missing authenticated owner"));
    };
    Ok((ctx, scope))
}

fn occurrence_id(definition_id: &str, event_kind: &str, event_id: &str) -> String {
    let payload = json!({
        "definitionId": definition_id,
        "eventKind": event_kind,
        "eventId": event_id,
    });
    format!("ar_{}", sha256_hex(canonical_json_str(&payload).as_bytes()))
}

fn is_valid_str_len(v: Option<&Value>, min: usize, max: usize) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| (min..=max).contains(&s.chars().count()))
}

fn validate_builtin_action_args(action_id: &str, args: &Map<String, Value>) -> Option<bool> {
    let only_keys = |allowed: &[&str]| args.keys().all(|k| allowed.contains(&k.as_str()));
    match action_id {
        "project.responsibility.run" => Some(
            only_keys(&["projectPath", "responsibilityId"])
                && is_valid_str_len(args.get("projectPath"), 1, 4096)
                && is_valid_str_len(args.get("responsibilityId"), 1, 256),
        ),
        "task.show_time" => Some(
            only_keys(&["timezone"])
                && args
                    .get("timezone")
                    .is_none_or(|v| is_valid_str_len(Some(v), 1, 100)),
        ),
        "skills.check" => {
            if !only_keys(&["provider", "names", "initialize"]) {
                return Some(false);
            }
            let prov_ok = args.get("provider").and_then(Value::as_str) == Some("mtskills");
            let init_ok = matches!(
                args.get("initialize").and_then(Value::as_str),
                Some("baseline" | "process")
            );
            let names_ok = args
                .get("names")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            item.as_str()
                                .is_some_and(|s| is_valid_entity_id(s) && seen.insert(s))
                        })
                });
            Some(prov_ok && init_ok && names_ok)
        }
        "skills.activate" => {
            Some(only_keys(&["snapshotId"]) && is_valid_str_len(args.get("snapshotId"), 1, 200))
        }
        "agent.run" => {
            if !only_keys(&[
                "objective",
                "skillSnapshotId",
                "targetMcpIds",
                "conversationPolicy",
                "conversationId",
            ]) {
                return Some(false);
            }
            let obj_ok = is_valid_str_len(args.get("objective"), 1, 24_000);
            let pol_ok = matches!(
                args.get("conversationPolicy").and_then(Value::as_str),
                Some("new" | "reuse")
            );
            let snap_ok = args
                .get("skillSnapshotId")
                .is_none_or(|v| is_valid_str_len(Some(v), 1, 200));
            let conv_ok = args
                .get("conversationId")
                .is_none_or(|v| is_valid_str_len(Some(v), 1, 200));
            let mcp_ok = args.get("targetMcpIds").is_none_or(|v| {
                v.as_array().is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            item.as_str().is_some_and(|s| {
                                (1..=200).contains(&s.chars().count()) && seen.insert(s)
                            })
                        })
                })
            });
            Some(obj_ok && pol_ok && snap_ok && conv_ok && mcp_ok)
        }
        "flow.run" => Some(
            only_keys(&["definitionId", "inputs"])
                && is_valid_str_len(args.get("definitionId"), 1, 200)
                && args.get("inputs").is_some_and(Value::is_object),
        ),
        "condition.agent" => Some(
            only_keys(&["question", "evidence"])
                && is_valid_str_len(args.get("question"), 1, 8000)
                && args.get("evidence").is_some_and(Value::is_object),
        ),
        "result.verify" => {
            if !only_keys(&["checks", "resultRef"]) {
                return Some(false);
            }
            let ref_ok = is_valid_str_len(args.get("resultRef"), 1, 200);
            let checks_ok = args
                .get("checks")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    let mut seen = HashSet::new();
                    (1..=32).contains(&arr.len())
                        && arr.iter().all(|item| {
                            let Some(obj) = item.as_object() else {
                                return false;
                            };
                            if obj.len() != 2 {
                                return false;
                            }
                            let kind = obj.get("kind").and_then(Value::as_str);
                            let id = obj.get("id").and_then(Value::as_str);
                            matches!(kind, Some("project_check" | "artifact" | "mcp_contract"))
                                && id.is_some_and(|s| (1..=200).contains(&s.chars().count()))
                                && seen.insert((kind.unwrap(), id.unwrap()))
                        })
                });
            Some(ref_ok && checks_ok)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_run_start(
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
    let (ctx, scope) = match require_execute_scopes(principal) {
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
            .filter(|&v| (1..=SAFE_INTEGER_MAX).contains(&v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return AutoErr::bad_request(
            "invalid_management_request",
            "Invalid automation StartRequest",
        )
        .into_response(method, path, request_id);
    };
    if !is_valid_entity_id(entity_id) {
        return AutoErr::bad_request("invalid_entity_id", "Invalid automation entity id")
            .into_response(method, path, request_id);
    }

    let now_ms = now_millis().max(1);
    let now_secs = (now_ms as f64) / 1000.0;
    let event_id = format!("manual:{req_id}");
    let run_id = occurrence_id(entity_id, "manual", &event_id);

    for attempt in 0..2 {
        let mut event = Map::new();
        event.insert("id".to_owned(), Value::String(event_id.clone()));
        event.insert("kind".to_owned(), Value::String("manual".to_owned()));
        event.insert("occurredAt".to_owned(), json!(now_secs));
        event.insert("origin".to_owned(), Value::String("human".to_owned()));
        event.insert("evidence".to_owned(), Value::Object(Map::new()));
        event.insert("automationChain".to_owned(), Value::Array(Vec::new()));

        let existing = match repo_get(routes, &scope, NS_RUN, &run_id).await {
            Ok(e) => e,
            Err(err) => return err.into_response(method, path, request_id),
        };
        if let Some(run_entity) = existing {
            let def_rev = run_entity
                .value
                .get("definitionRevision")
                .and_then(is_strict_int);
            let frozen = run_entity.value.get("trigger").and_then(Value::as_object);
            let trigger_matches = frozen.is_some_and(|f| {
                ["id", "kind", "origin", "evidence", "automationChain"]
                    .iter()
                    .all(|k| f.get(*k) == event.get(*k))
            });
            if def_rev != Some(expected_rev) || !trigger_matches {
                return AutoErr::conflict("Manual occurrence request changed")
                    .into_response(method, path, request_id);
            }
            let job_id = run_entity
                .value
                .get("jobId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut job_payload = Map::new();
            job_payload.insert("task_id".to_owned(), Value::String(job_id.to_owned()));
            job_payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
            match routes.query("worker_job.get", job_payload).await {
                Ok(Value::Null) => {
                    return AutoErr::integrity("Accepted automation has no durable job")
                        .into_response(method, path, request_id);
                }
                Ok(_) => {}
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            }
            return match run_view(&run_entity) {
                Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                Err(err) => err.into_response(method, path, request_id),
            };
        }

        let definition = match repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
            Ok(Some(d)) => d,
            Ok(None) => {
                return AutoErr::not_found("Automation resource does not exist")
                    .into_response(method, path, request_id)
            }
            Err(err) => return err.into_response(method, path, request_id),
        };
        if definition.version != expected_rev {
            return AutoErr::conflict("Automation definition revision changed")
                .into_response(method, path, request_id);
        }
        let Some(rule) = definition
            .value
            .get("definition")
            .and_then(Value::as_object)
        else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        if let Some(project_id) = rule
            .get("projectId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !is_valid_project_id(project_id) {
                return AutoErr::not_found("Automation project does not exist")
                    .into_response(method, path, request_id);
            }
            let proj = match repo_get(routes, &scope, NS_TARGET, project_id).await {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return AutoErr::not_found("Automation project does not exist")
                        .into_response(method, path, request_id)
                }
                Err(err) => return err.into_response(method, path, request_id),
            };
            if validate_and_project_binding(&proj).is_err()
                || proj.value.get("active").and_then(Value::as_bool) != Some(true)
            {
                return AutoErr::not_found("Automation project does not exist")
                    .into_response(method, path, request_id);
            }
            event.insert("projectId".to_owned(), Value::String(project_id.to_owned()));
        }

        let Some(grant) = definition
            .value
            .get("grant")
            .and_then(Value::as_object)
            .and_then(|g| g.get("principal"))
            .and_then(Value::as_object)
        else {
            return AutoErr::bad_request(
                "automation_grant_required",
                "Publish an authorized definition before running it",
            )
            .into_response(method, path, request_id);
        };
        let grant_owner = grant.get("owner_user_id").and_then(is_strict_int);
        let grant_tenant = match grant.get("tenant_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return AutoErr::bad_request(
                    "automation_grant_invalid",
                    "Automation execution grant is invalid",
                )
                .into_response(method, path, request_id);
            }
        };
        let grant_scopes: Vec<&str> = grant
            .get("scopes")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if grant_owner != Some(scope.owner_id)
            || grant_tenant != scope.tenant_opt.as_deref()
            || grant_scopes.contains(&"admin")
        {
            return AutoErr::bad_request(
                "automation_grant_invalid",
                "Automation execution grant is invalid",
            )
            .into_response(method, path, request_id);
        }
        for s in &grant_scopes {
            if !ctx.has_scope(s) {
                return AutoErr::forbidden(format!(
                    "principal '{}' lacks scope '{s}'",
                    actor_subject_id(ctx, scope.owner_id)
                ))
                .into_response(method, path, request_id);
            }
        }
        if definition
            .value
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return AutoErr::bad_request(
                "automation_disabled",
                "Automatic triggers require an enabled rule",
            )
            .into_response(method, path, request_id);
        }

        let Some(compiled) = definition.value.get("compiled").and_then(Value::as_object) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let (Some(def_digest), Some(actions), Some(step_order)) = (
            compiled.get("digest").and_then(Value::as_str),
            compiled.get("actions"),
            compiled.get("stepOrder").and_then(Value::as_array),
        ) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let max_runtime_secs = rule
            .get("policy")
            .and_then(Value::as_object)
            .and_then(|p| p.get("maxRuntimeSeconds"))
            .and_then(Value::as_f64)
            .unwrap_or(300.0);
        let Some(rule_steps) = rule.get("steps").and_then(Value::as_array) else {
            return AutoErr::integrity("Invalid automation definition")
                .into_response(method, path, request_id);
        };
        let mut steps_map = Map::new();
        for step in rule_steps {
            let Some(sid) = step.get("id").and_then(Value::as_str) else {
                return AutoErr::integrity("Invalid automation definition")
                    .into_response(method, path, request_id);
            };
            steps_map.insert(
                sid.to_owned(),
                json!({
                    "status": "pending",
                    "attempts": 0,
                    "effectKey": format!("{run_id}:{sid}"),
                }),
            );
        }
        let trigger_val = Value::Object(event);
        let trig_digest = sha256_hex(canonical_json_str(&trigger_val).as_bytes());
        let run_key = format!("{}{run_id}", scope.prefix);
        let job_id = format!("automation-run:{}", sha256_hex(run_key.as_bytes()));

        let mut new_run_obj = Map::new();
        new_run_obj.insert(
            "contract".to_owned(),
            Value::String(RUN_CONTRACT.to_owned()),
        );
        new_run_obj.insert("id".to_owned(), Value::String(run_id.clone()));
        new_run_obj.insert(
            "definitionId".to_owned(),
            Value::String(entity_id.to_owned()),
        );
        new_run_obj.insert(
            "definitionRevision".to_owned(),
            Value::from(definition.version),
        );
        new_run_obj.insert(
            "definitionDigest".to_owned(),
            Value::String(def_digest.to_owned()),
        );
        new_run_obj.insert("snapshot".to_owned(), Value::Object(rule.clone()));
        new_run_obj.insert("actions".to_owned(), actions.clone());
        new_run_obj.insert("stepOrder".to_owned(), Value::Array(step_order.clone()));
        new_run_obj.insert("trigger".to_owned(), trigger_val);
        new_run_obj.insert("triggerDigest".to_owned(), Value::String(trig_digest));
        new_run_obj.insert("automationChain".to_owned(), json!([entity_id]));
        new_run_obj.insert("status".to_owned(), Value::String("queued".to_owned()));
        new_run_obj.insert("createdAt".to_owned(), json!(now_secs));
        new_run_obj.insert("updatedAt".to_owned(), json!(now_secs));
        new_run_obj.insert("deadlineAt".to_owned(), json!(now_secs + max_runtime_secs));
        new_run_obj.insert("fence".to_owned(), Value::Null);
        new_run_obj.insert("steps".to_owned(), Value::Object(steps_map));
        new_run_obj.insert("ownerId".to_owned(), Value::from(scope.owner_id));
        new_run_obj.insert(
            "tenantId".to_owned(),
            scope
                .tenant_opt
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        new_run_obj.insert("jobId".to_owned(), Value::String(job_id));
        new_run_obj.insert("principal".to_owned(), Value::Object(grant.clone()));

        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
        payload.insert(
            "tenant_id".to_owned(),
            Value::String(scope.tenant_opt.clone().unwrap_or_default()),
        );
        payload.insert("run_key".to_owned(), Value::String(run_key));
        payload.insert("run".to_owned(), Value::Object(new_run_obj));
        payload.insert("now_ms".to_owned(), Value::from(now_ms));
        payload.insert(
            "definition_key".to_owned(),
            Value::String(format!("{}{entity_id}", scope.prefix)),
        );
        payload.insert(
            "definition_revision".to_owned(),
            Value::from(definition.version),
        );
        payload.insert(
            "definition_digest".to_owned(),
            Value::String(def_digest.to_owned()),
        );
        payload.insert("producer_fence".to_owned(), Value::Null);

        match routes.command("automation.run.admit", payload, None).await {
            Ok(res) => {
                let Some(run_row) = res.get("run") else {
                    return AutoErr::integrity("Invalid automation record envelope")
                        .into_response(method, path, request_id);
                };
                let saved = match decode_entity(&scope, &run_id, run_row) {
                    Ok(Some(e)) => e,
                    Ok(None) => {
                        return AutoErr::integrity("Invalid automation record envelope")
                            .into_response(method, path, request_id);
                    }
                    Err(err) => return err.into_response(method, path, request_id),
                };
                return match run_view(&saved) {
                    Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                    Err(err) => err.into_response(method, path, request_id),
                };
            }
            Err(err) if err.code == "database_conflict" => {
                if attempt == 0 {
                    if let Ok(Some(_)) = repo_get(routes, &scope, NS_RUN, &run_id).await {
                        continue;
                    }
                }
                return AutoErr::conflict(err.message).into_response(method, path, request_id);
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    AutoErr::conflict("Automation occurrence conflict").into_response(method, path, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_run_approve(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if body.len() > MAX_REQUEST_BYTES {
        return Some(v4_payload_too_large(
            method,
            MAX_REQUEST_BYTES,
            path,
            request_id,
        ));
    }
    let (ctx, scope) = match require_approve_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["stepId", "expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return Some(
                AutoErr::bad_request("invalid_management_request", detail)
                    .into_response(method, path, request_id),
            )
        }
    };
    let (Some(step_id), Some(expected_rev), Some(req_id)) = (
        parsed
            .get("stepId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s)),
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| (1..=SAFE_INTEGER_MAX).contains(&v)),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
    ) else {
        return Some(
            AutoErr::bad_request(
                "invalid_management_request",
                "Invalid automation ApproveRequest",
            )
            .into_response(method, path, request_id),
        );
    };
    let entity = match repo_get(routes, &scope, NS_RUN, entity_id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::not_found("Automation run does not exist")
                    .into_response(method, path, request_id),
            )
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let Some(step) = entity
        .value
        .get("snapshot")
        .and_then(Value::as_object)
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .and_then(|steps| {
            steps
                .iter()
                .find(|s| s.get("id").and_then(Value::as_str) == Some(step_id))
        })
    else {
        return Some(
            AutoErr::conflict("Approval step does not exist")
                .into_response(method, path, request_id),
        );
    };
    let Some(action_id) = step.get("action").and_then(Value::as_str) else {
        return Some(
            AutoErr::integrity("Invalid automation step action")
                .into_response(method, path, request_id),
        );
    };
    let Some(action_doc) = entity
        .value
        .get("actions")
        .and_then(Value::as_object)
        .and_then(|a| a.get(action_id))
        .and_then(Value::as_object)
    else {
        return Some(
            AutoErr::integrity("Invalid automation action contract")
                .into_response(method, path, request_id),
        );
    };
    let mut required_scopes: Vec<String> = vec![
        "automations:read".to_owned(),
        "automations:manage".to_owned(),
        "automations:execute".to_owned(),
    ];
    if let Some(arr) = action_doc.get("requiredScopes").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            if !required_scopes.iter().any(|x| x == s) {
                required_scopes.push(s.to_owned());
            }
        }
    }
    required_scopes.sort();
    for s in &required_scopes {
        if !ctx.has_scope(s) {
            return Some(
                AutoErr::forbidden(format!(
                    "principal '{}' lacks scope '{s}'",
                    actor_subject_id(ctx, scope.owner_id)
                ))
                .into_response(method, path, request_id),
            );
        }
    }
    let Some(arguments) = entity
        .value
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|s| s.get(step_id))
        .and_then(Value::as_object)
        .and_then(|st| st.get("arguments"))
        .and_then(Value::as_object)
    else {
        return Some(
            AutoErr::conflict("Approval requires concrete review arguments")
                .into_response(method, path, request_id),
        );
    };
    match validate_builtin_action_args(action_id, arguments) {
        Some(true) => {}
        Some(false) => {
            return Some(
                AutoErr::bad_request(
                    "invalid_action_arguments",
                    "Invalid automation action arguments",
                )
                .into_response(method, path, request_id),
            )
        }
        // Unknown custom action schema -> fall through to Python jsonschema validator.
        None => return None,
    }

    let actor = json!({
        "kind": "user",
        "subject_id": actor_subject_id(ctx, scope.owner_id),
        "owner_user_id": scope.owner_id,
        "tenant_id": scope.tenant_opt,
        "scopes": required_scopes,
    });
    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert(
        "run_key".to_owned(),
        Value::String(format!("{}{entity_id}", scope.prefix)),
    );
    payload.insert("step_id".to_owned(), Value::String(step_id.to_owned()));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert("now_ms".to_owned(), Value::from(now_millis()));
    payload.insert("actor_principal".to_owned(), actor);
    payload.insert(
        "arguments_json".to_owned(),
        Value::String(canonical_json_str(&Value::Object(arguments.clone()))),
    );
    payload.insert(
        "action_json".to_owned(),
        Value::String(canonical_json_str(&Value::Object(action_doc.clone()))),
    );

    let res = match routes
        .command("automation.run.approve", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return Some(AutoErr::conflict(err.message).into_response(method, path, request_id))
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(run_row) = res.get("run") else {
        return Some(
            AutoErr::integrity("Invalid automation record envelope")
                .into_response(method, path, request_id),
        );
    };
    let saved = match decode_entity(&scope, entity_id, run_row) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::integrity("Invalid automation record envelope")
                    .into_response(method, path, request_id),
            )
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    Some(match run_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    })
}

const MAX_DEFINITION_BYTES: usize = 131_072;
const MAX_JSON_DEPTH: usize = 24;
const MAX_JSON_NODES: usize = 16_384;

fn check_auto_json_bounds(value: &Value) -> Result<(), AutoErr> {
    let mut nodes = 0usize;
    fn walk(v: &Value, depth: usize, nodes: &mut usize) -> Result<(), AutoErr> {
        if depth > MAX_JSON_DEPTH {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "JSON nesting exceeds limit",
            ));
        }
        *nodes += 1;
        if *nodes > MAX_JSON_NODES {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "JSON node count exceeds limit",
            ));
        }
        match v {
            Value::Array(arr) => {
                for item in arr {
                    walk(item, depth + 1, nodes)?;
                }
            }
            Value::Object(map) => {
                for val in map.values() {
                    walk(val, depth + 1, nodes)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(value, 0, &mut nodes)
}

fn is_valid_json_pointer(ptr: &str) -> bool {
    if ptr.len() > 512 {
        return false;
    }
    if ptr.is_empty() {
        return true;
    }
    if !ptr.starts_with('/') {
        return false;
    }
    let bytes = ptr.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'~' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'0' | b'1') {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    true
}

fn validate_source_ref(obj: &Map<String, Value>) -> Result<String, AutoErr> {
    if obj.len() != 2 || !obj.contains_key("from") || !obj.contains_key("pointer") {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source reference",
        ));
    }
    let Some(from) = obj.get("from").and_then(Value::as_str) else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.from",
        ));
    };
    let valid_from = from == "event" || from.strip_prefix("steps/").is_some_and(is_valid_entity_id);
    if !valid_from {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.from",
        ));
    }
    let Some(ptr) = obj.get("pointer").and_then(Value::as_str) else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.pointer",
        ));
    };
    if !is_valid_json_pointer(ptr) {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Invalid source.pointer",
        ));
    }
    Ok(from.to_owned())
}

fn collect_sources(value: &Value, out: &mut Vec<String>) -> Result<(), AutoErr> {
    match value {
        Value::Object(map) => {
            if let Some(src) = map.get("$source") {
                if map.len() != 1 {
                    return Err(AutoErr::bad_request(
                        "invalid_source",
                        "References cannot contain literal fields",
                    ));
                }
                let Some(src_obj) = src.as_object() else {
                    return Err(AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid $source reference",
                    ));
                };
                out.push(validate_source_ref(src_obj)?);
            } else if map.contains_key("source") && map.contains_key("operator") {
                let Some(src_obj) = map.get("source").and_then(Value::as_object) else {
                    return Err(AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid condition source",
                    ));
                };
                out.push(validate_source_ref(src_obj)?);
            } else {
                for v in map.values() {
                    collect_sources(v, out)?;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_sources(v, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_condition(cond: &Value) -> Result<(), AutoErr> {
    if cond.is_boolean() {
        return Ok(());
    }
    let Some(obj) = cond.as_object() else {
        return Err(AutoErr::bad_request(
            "invalid_definition",
            "Step condition must be boolean or condition object",
        ));
    };
    if let Some(op) = obj.get("operator").and_then(Value::as_str) {
        if !matches!(
            op,
            "exists" | "eq" | "ne" | "gt" | "gte" | "lt" | "lte" | "contains"
        ) {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Unknown condition operator",
            ));
        }
        for k in obj.keys() {
            if !matches!(k.as_str(), "source" | "operator" | "value") {
                return Err(AutoErr::bad_request(
                    "invalid_definition",
                    "Unexpected condition field",
                ));
            }
        }
        let Some(src) = obj.get("source").and_then(Value::as_object) else {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Condition requires source object",
            ));
        };
        validate_source_ref(src)?;
        if op == "exists" && obj.contains_key("value") {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "exists operator does not accept value",
            ));
        }
        if op != "exists" && !obj.contains_key("value") {
            return Err(AutoErr::bad_request(
                "invalid_definition",
                "Condition operator requires value",
            ));
        }
        return Ok(());
    }
    if obj.len() == 1 {
        if let Some(arr) = obj
            .get("all")
            .or_else(|| obj.get("any"))
            .and_then(Value::as_array)
        {
            if arr.is_empty() || arr.len() > 32 {
                return Err(AutoErr::bad_request(
                    "invalid_definition",
                    "Composite condition must have 1..32 clauses",
                ));
            }
            for item in arr {
                validate_condition(item)?;
            }
            return Ok(());
        }
        if let Some(inner) = obj.get("not") {
            return validate_condition(inner);
        }
    }
    Err(AutoErr::bad_request(
        "invalid_definition",
        "Invalid condition expression",
    ))
}

fn parse_cron_field(
    field: &str,
    min: u32,
    max: u32,
    wrap_sunday: bool,
) -> Result<Vec<u32>, String> {
    let mut vals = std::collections::BTreeSet::new();
    for part in field.split(',') {
        if part.is_empty() {
            return Err(format!("Empty cron field segment in '{field}'"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step = s
                    .parse::<u32>()
                    .map_err(|_| format!("Invalid cron step '{s}'"))?;
                if step == 0 {
                    return Err("Cron step must be positive".to_owned());
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let mut sa = a
                .parse::<u32>()
                .map_err(|_| format!("Invalid cron value '{a}'"))?;
            let mut sb = b
                .parse::<u32>()
                .map_err(|_| format!("Invalid cron value '{b}'"))?;
            if wrap_sunday && sa == 7 {
                sa = 0;
            }
            if wrap_sunday && sb == 7 {
                sb = 0;
            }
            if sa < min || sb > max || sa > sb {
                return Err(format!(
                    "Cron range '{range_part}' out of bounds {min}..={max}"
                ));
            }
            (sa, sb)
        } else {
            let mut v = range_part
                .parse::<u32>()
                .map_err(|_| format!("Invalid cron value '{range_part}'"))?;
            if wrap_sunday && v == 7 {
                v = 0;
            }
            if v < min || v > max {
                return Err(format!("Cron value {v} out of bounds {min}..={max}"));
            }
            if part.contains('/') {
                (v, max)
            } else {
                (v, v)
            }
        };
        let mut cur = start;
        while cur <= end {
            vals.insert(cur);
            match cur.checked_add(step) {
                Some(n) => cur = n,
                None => break,
            }
        }
    }
    if vals.is_empty() {
        return Err("Cron field produced no values".to_owned());
    }
    Ok(vals.into_iter().collect())
}

fn is_valid_iana_timezone(tz: &str) -> bool {
    if tz.is_empty()
        || tz.len() > 100
        || tz.starts_with('/')
        || tz.contains("..")
        || tz.contains('\0')
    {
        return false;
    }
    if matches!(tz, "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Asia/Shanghai") {
        return true;
    }
    Path::new("/usr/share/zoneinfo").join(tz).is_file()
}

fn fixed_tz_offset_secs(tz: &str) -> Option<i64> {
    match tz {
        "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" => Some(0),
        "Asia/Shanghai" | "Asia/Hong_Kong" | "Asia/Singapore" | "Asia/Taipei" => Some(8 * 3600),
        "Asia/Tokyo" | "Asia/Seoul" => Some(9 * 3600),
        _ => None,
    }
}

fn next_cron_due_ms(schedule: &str, tz_offset_secs: i64, after_ms: i64) -> Result<i64, AutoErr> {
    let parts: Vec<&str> = schedule.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(AutoErr::bad_request(
            "invalid_schedule",
            "Cron schedule must have 5 fields",
        ));
    }
    let minutes = parse_cron_field(parts[0], 0, 59, false)
        .map_err(|e| AutoErr::bad_request("invalid_schedule", e))?;
    let hours = parse_cron_field(parts[1], 0, 23, false)
        .map_err(|e| AutoErr::bad_request("invalid_schedule", e))?;
    let doms = parse_cron_field(parts[2], 1, 31, false)
        .map_err(|e| AutoErr::bad_request("invalid_schedule", e))?;
    let months = parse_cron_field(parts[3], 1, 12, false)
        .map_err(|e| AutoErr::bad_request("invalid_schedule", e))?;
    let dows = parse_cron_field(parts[4], 0, 6, true)
        .map_err(|e| AutoErr::bad_request("invalid_schedule", e))?;
    let dom_star = parts[2] == "*";
    let dow_star = parts[4] == "*";

    // Advance to the start of the next whole minute after `after_ms`.
    let base_secs = (after_ms.div_euclid(1000) / 60 + 1) * 60;
    let start_local = base_secs + tz_offset_secs;
    let start_dt = civil_from_unix_secs(start_local, 0);
    let max_year = start_dt.year + 5;
    let mut cur_local = start_local;

    for _ in 0..526_000 {
        let dt = civil_from_unix_secs(cur_local, 0);
        if dt.year > max_year {
            break;
        }
        if !months.contains(&dt.month) {
            let (ny, nm) = if dt.month == 12 {
                (dt.year + 1, 1)
            } else {
                (dt.year, dt.month + 1)
            };
            cur_local = unix_secs_from_civil(&crate::routes::CivilDateTime {
                year: ny,
                month: nm,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0,
                weekday: 0,
            });
            continue;
        }
        // Sunday=0..Saturday=6: 1970-01-01 was Thursday (4).
        let days = cur_local.div_euclid(86400);
        let cron_dow = (days + 4).rem_euclid(7) as u32;
        let dom_match = doms.contains(&dt.day);
        let dow_match = dows.contains(&cron_dow);
        let day_ok = match (dom_star, dow_star) {
            (true, true) => true,
            (false, true) => dom_match,
            (true, false) => dow_match,
            (false, false) => dom_match || dow_match,
        };
        if !day_ok {
            cur_local = (days + 1) * 86400;
            continue;
        }
        if !hours.contains(&dt.hour) {
            cur_local += (60 - dt.minute as i64) * 60;
            continue;
        }
        if !minutes.contains(&dt.minute) {
            cur_local += 60;
            continue;
        }
        return Ok((cur_local - tz_offset_secs) * 1000);
    }
    Err(AutoErr::bad_request(
        "schedule_exhausted",
        "Cron schedule has no occurrence within 5 years",
    ))
}

fn validate_action_arguments_allowing_sources(
    action_id: &str,
    args: &Map<String, Value>,
) -> Option<bool> {
    // If any argument contains a `$source` wrapper, substitute a placeholder compatible with schema check,
    // or verify non-$source fields directly; fall back to existing builtin validator when literal.
    let has_source = args
        .values()
        .any(|v| v.as_object().is_some_and(|o| o.contains_key("$source")));
    if !has_source {
        return validate_builtin_action_args(action_id, args);
    }
    // Check that all `$source` objects themselves are valid; for complex nested `$source` fall back to builtin check on literals.
    let mut sources = Vec::new();
    Some(collect_sources(&Value::Object(args.clone()), &mut sources).is_ok())
}

#[allow(clippy::too_many_arguments)]
async fn handle_definition_publish(
    routes: &NativeRoutes,
    entity_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if body.len() > MAX_REQUEST_BYTES {
        return Some(v4_payload_too_large(
            method,
            MAX_REQUEST_BYTES,
            path,
            request_id,
        ));
    }
    let (ctx, scope) = match require_manage_scopes(principal) {
        Ok(pair) => pair,
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["definition", "expectedRevision", "requestId"]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return Some(
                AutoErr::bad_request("invalid_management_request", detail)
                    .into_response(method, path, request_id),
            )
        }
    };
    let (Some(expected_rev), Some(req_id), Some(def_val)) = (
        parsed
            .get("expectedRevision")
            .and_then(is_strict_int)
            .filter(|&v| v >= 0),
        parsed
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_request_id(s)),
        parsed.get("definition").filter(|v| v.is_object()),
    ) else {
        return Some(
            AutoErr::bad_request(
                "invalid_management_request",
                "Invalid automation PublishRequest",
            )
            .into_response(method, path, request_id),
        );
    };
    if let Err(err) = check_auto_json_bounds(def_val) {
        return Some(err.into_response(method, path, request_id));
    }
    let def_obj = def_val.as_object()?;
    let def_json = canonical_json_str(def_val);
    if def_json.len() > MAX_DEFINITION_BYTES {
        return Some(
            AutoErr::bad_request(
                "definition_too_large",
                "Automation definition exceeds 128 KiB",
            )
            .into_response(method, path, request_id),
        );
    }

    // Validate top-level definition fields against `contracts/automation_v1.schema.json`.
    for key in def_obj.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion"
                | "id"
                | "name"
                | "description"
                | "enabled"
                | "projectId"
                | "trigger"
                | "steps"
                | "policy"
        ) {
            return Some(
                AutoErr::bad_request(
                    "invalid_definition",
                    format!("Unexpected definition field: {key}"),
                )
                .into_response(method, path, request_id),
            );
        }
    }
    if def_obj.get("schemaVersion").and_then(is_strict_int) != Some(1) {
        return Some(
            AutoErr::bad_request("invalid_definition", "schemaVersion must be 1")
                .into_response(method, path, request_id),
        );
    }
    let Some(def_id) = def_obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_valid_entity_id(s))
    else {
        return Some(
            AutoErr::bad_request("invalid_definition", "Invalid definition id")
                .into_response(method, path, request_id),
        );
    };
    if def_id != entity_id {
        return Some(
            AutoErr::bad_request(
                "automation_identity_mismatch",
                "Automation definition id must match path identity",
            )
            .into_response(method, path, request_id),
        );
    }
    let Some(name) = def_obj.get("name").and_then(Value::as_str) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "name is required")
                .into_response(method, path, request_id),
        );
    };
    if name.is_empty() || name.chars().count() > 160 {
        return Some(
            AutoErr::bad_request("invalid_definition", "name length must be 1..160")
                .into_response(method, path, request_id),
        );
    }
    if name.trim().is_empty() {
        return Some(
            AutoErr::bad_request("invalid_definition", "Name cannot be whitespace")
                .into_response(method, path, request_id),
        );
    }
    if let Some(desc_val) = def_obj.get("description") {
        if !desc_val.as_str().is_some_and(|s| s.chars().count() <= 4000) {
            return Some(
                AutoErr::bad_request("invalid_definition", "description must be a string <= 4000")
                    .into_response(method, path, request_id),
            );
        }
    }
    let Some(enabled) = def_obj.get("enabled").and_then(Value::as_bool) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "enabled must be a boolean")
                .into_response(method, path, request_id),
        );
    };
    let project_id = match def_obj.get("projectId") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 200 => Some(s.as_str()),
        _ => {
            return Some(
                AutoErr::bad_request("invalid_definition", "projectId must be a non-empty string")
                    .into_response(method, path, request_id),
            );
        }
    };

    // Validate policy.
    let Some(policy) = def_obj.get("policy").and_then(Value::as_object) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "policy must be an object")
                .into_response(method, path, request_id),
        );
    };
    for k in policy.keys() {
        if !matches!(
            k.as_str(),
            "maxRuntimeSeconds"
                | "maxModelTokens"
                | "overlap"
                | "permissionMode"
                | "maxStepAttempts"
                | "model"
        ) {
            return Some(
                AutoErr::bad_request(
                    "invalid_definition",
                    format!("Unexpected policy field: {k}"),
                )
                .into_response(method, path, request_id),
            );
        }
    }
    let max_runtime = policy.get("maxRuntimeSeconds").and_then(is_strict_int);
    let max_tokens = policy.get("maxModelTokens").and_then(is_strict_int);
    let overlap = policy.get("overlap").and_then(Value::as_str);
    let perm_mode = policy.get("permissionMode").and_then(Value::as_str);
    if !max_runtime.is_some_and(|v| (1..=86_400).contains(&v))
        || !max_tokens.is_some_and(|v| (0..=10_000_000).contains(&v))
        || !matches!(overlap, Some("serialize" | "coalesce"))
        || !matches!(perm_mode, Some("auto" | "manual"))
    {
        return Some(
            AutoErr::bad_request("invalid_definition", "Invalid automation policy")
                .into_response(method, path, request_id),
        );
    }
    if let Some(msa) = policy.get("maxStepAttempts") {
        if !is_strict_int(msa).is_some_and(|v| (1..=16).contains(&v)) {
            return Some(
                AutoErr::bad_request("invalid_definition", "maxStepAttempts must be 1..16")
                    .into_response(method, path, request_id),
            );
        }
    }
    if let Some(mv) = policy.get("model") {
        if !mv
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 200)
        {
            return Some(
                AutoErr::bad_request("invalid_definition", "policy.model must be 1..200 chars")
                    .into_response(method, path, request_id),
            );
        }
    }

    // Validate trigger & compute `first_due_ms`.
    let Some(trigger) = def_obj.get("trigger").and_then(Value::as_object) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "trigger must be an object")
                .into_response(method, path, request_id),
        );
    };
    let now_ms_val = now_millis();
    let first_due_ms: Option<i64> = match trigger.get("kind").and_then(Value::as_str) {
        Some("manual") => {
            if trigger.len() != 1 {
                return Some(
                    AutoErr::bad_request("invalid_definition", "manual trigger accepts only kind")
                        .into_response(method, path, request_id),
                );
            }
            None
        }
        Some("event") => {
            if trigger.len() != 3
                || !matches!(
                    trigger.get("event").and_then(Value::as_str),
                    Some("task.started" | "skills.updated")
                )
                || !matches!(
                    trigger.get("scope").and_then(Value::as_str),
                    Some("human" | "automation" | "all")
                )
            {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid event trigger")
                        .into_response(method, path, request_id),
                );
            }
            None
        }
        Some("schedule") => {
            if trigger.len() != 4 {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid schedule trigger")
                        .into_response(method, path, request_id),
                );
            }
            let Some(sched) = trigger
                .get("schedule")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.chars().count() <= 160)
            else {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.schedule")
                        .into_response(method, path, request_id),
                );
            };
            let Some(tz) = trigger
                .get("timezone")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.chars().count() <= 100)
            else {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.timezone")
                        .into_response(method, path, request_id),
                );
            };
            if !matches!(
                trigger.get("catchUp").and_then(Value::as_str),
                Some("skip" | "latest")
            ) {
                return Some(
                    AutoErr::bad_request("invalid_definition", "Invalid trigger.catchUp")
                        .into_response(method, path, request_id),
                );
            }
            if !is_valid_iana_timezone(tz) {
                return Some(
                    AutoErr::bad_request("invalid_timezone", "Unknown IANA timezone")
                        .into_response(method, path, request_id),
                );
            }
            if let Some(offset) = fixed_tz_offset_secs(tz) {
                let due = match next_cron_due_ms(sched, offset, now_ms_val) {
                    Ok(ms) => ms,
                    Err(err) => return Some(err.into_response(method, path, request_id)),
                };
                if enabled {
                    Some(due)
                } else {
                    None
                }
            } else {
                // Validate cron syntax first; if enabled with a DST timezone, fall through to Python ZoneInfo.
                if let Err(err) = next_cron_due_ms(sched, 0, now_ms_val) {
                    return Some(err.into_response(method, path, request_id));
                }
                if enabled {
                    return None;
                }
                None
            }
        }
        _ => {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid trigger kind")
                    .into_response(method, path, request_id),
            );
        }
    };

    // Validate steps & DAG topological ordering.
    let Some(steps_arr) = def_obj.get("steps").and_then(Value::as_array) else {
        return Some(
            AutoErr::bad_request("invalid_definition", "steps must be a non-empty array")
                .into_response(method, path, request_id),
        );
    };
    if steps_arr.is_empty() || steps_arr.len() > 64 {
        return Some(
            AutoErr::bad_request("invalid_definition", "steps must contain 1..64 items")
                .into_response(method, path, request_id),
        );
    }
    let mut step_order_in: Vec<String> = Vec::with_capacity(steps_arr.len());
    let mut step_map: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    let mut step_after: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for step_val in steps_arr {
        let Some(step) = step_val.as_object() else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Each step must be an object")
                    .into_response(method, path, request_id),
            );
        };
        for k in step.keys() {
            if !matches!(k.as_str(), "id" | "action" | "arguments" | "after" | "when") {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        format!("Unexpected step field: {k}"),
                    )
                    .into_response(method, path, request_id),
                );
            }
        }
        let Some(sid) = step
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s))
        else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid step id")
                    .into_response(method, path, request_id),
            );
        };
        if step_map.contains_key(sid) {
            return Some(
                AutoErr::bad_request("duplicate_step", format!("Duplicate step: {sid}"))
                    .into_response(method, path, request_id),
            );
        }
        let Some(_act) = step
            .get("action")
            .and_then(Value::as_str)
            .filter(|s| is_valid_entity_id(s))
        else {
            return Some(
                AutoErr::bad_request("invalid_definition", "Invalid step action")
                    .into_response(method, path, request_id),
            );
        };
        if !step.get("arguments").is_some_and(Value::is_object) {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.arguments must be an object")
                    .into_response(method, path, request_id),
            );
        }
        let Some(after_arr) = step.get("after").and_then(Value::as_array) else {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.after must be an array")
                    .into_response(method, path, request_id),
            );
        };
        if after_arr.len() > 64 {
            return Some(
                AutoErr::bad_request("invalid_definition", "step.after exceeds 64 items")
                    .into_response(method, path, request_id),
            );
        }
        let mut after_ids = Vec::with_capacity(after_arr.len());
        let mut seen_after = HashSet::new();
        for dep in after_arr {
            let Some(dep_id) = dep.as_str().filter(|s| is_valid_entity_id(s)) else {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        "Invalid dependency id in step.after",
                    )
                    .into_response(method, path, request_id),
                );
            };
            if !seen_after.insert(dep_id) {
                return Some(
                    AutoErr::bad_request(
                        "invalid_definition",
                        "Duplicate dependency in step.after",
                    )
                    .into_response(method, path, request_id),
                );
            }
            after_ids.push(dep_id.to_owned());
        }
        if let Some(when_val) = step.get("when") {
            if let Err(err) = validate_condition(when_val) {
                return Some(err.into_response(method, path, request_id));
            }
        }
        step_order_in.push(sid.to_owned());
        step_map.insert(sid.to_owned(), step);
        step_after.insert(sid.to_owned(), after_ids);
    }
    for sid in &step_order_in {
        for dep in &step_after[sid] {
            if !step_map.contains_key(dep) {
                return Some(
                    AutoErr::bad_request(
                        "unknown_dependency",
                        format!("Unknown dependency for {sid}"),
                    )
                    .into_response(method, path, request_id),
                );
            }
        }
    }
    let mut ordered: Vec<String> = Vec::with_capacity(step_order_in.len());
    let mut ancestors: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    while ordered.len() < step_order_in.len() {
        let ready: Vec<String> = step_order_in
            .iter()
            .filter(|sid| {
                !ancestors.contains_key(*sid)
                    && step_after[*sid].iter().all(|p| ancestors.contains_key(p))
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            return Some(
                AutoErr::bad_request(
                    "dependency_cycle",
                    "Automation steps must form an acyclic graph",
                )
                .into_response(method, path, request_id),
            );
        }
        for sid in ready {
            let mut anc = HashSet::new();
            for p in &step_after[&sid] {
                anc.insert(p.clone());
                if let Some(pa) = ancestors.get(p) {
                    anc.extend(pa.iter().cloned());
                }
            }
            ancestors.insert(sid.clone(), anc);
            ordered.push(sid);
        }
    }

    // Match actions against `contracts/automation_actions_v1.json` & validate arguments/sources/scopes.
    let catalogue = cached_actions();
    let mut contracts = Map::new();
    let mut has_agent_action = false;
    let mut required_scopes: std::collections::BTreeSet<String> = [
        "automations:read".to_owned(),
        "automations:execute".to_owned(),
    ]
    .into_iter()
    .collect();
    for sid in &ordered {
        let step = step_map[sid];
        let action_id = step.get("action").and_then(Value::as_str).unwrap_or("");
        let Some(action_doc) = catalogue
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(action_id))
        else {
            return Some(
                AutoErr::bad_request("unknown_action", format!("Unknown action: {action_id}"))
                    .into_response(method, path, request_id),
            );
        };
        if action_doc.get("effect").and_then(Value::as_str) == Some("agent") {
            has_agent_action = true;
        }
        if let Some(arr) = action_doc.get("requiredScopes").and_then(Value::as_array) {
            for sc in arr.iter().filter_map(Value::as_str) {
                required_scopes.insert(sc.to_owned());
            }
        }
        contracts.insert(action_id.to_owned(), action_doc.clone());
        let args = step.get("arguments").and_then(Value::as_object)?;
        match validate_action_arguments_allowing_sources(action_id, args) {
            Some(true) => {}
            Some(false) => {
                return Some(
                    AutoErr::bad_request(
                        "invalid_action_arguments",
                        "Invalid automation action arguments",
                    )
                    .into_response(method, path, request_id),
                );
            }
            None => return None,
        }
        let mut arg_sources = Vec::new();
        if let Err(err) = collect_sources(&Value::Object(args.clone()), &mut arg_sources) {
            return Some(err.into_response(method, path, request_id));
        }
        for from in arg_sources {
            if from != "event" {
                let dep_id = &from[6..];
                if !ancestors[sid].contains(dep_id) {
                    return Some(
                        AutoErr::bad_request(
                            "unbound_source",
                            format!("{sid} references a step outside its dependencies"),
                        )
                        .into_response(method, path, request_id),
                    );
                }
            }
        }
        if let Some(when_val) = step.get("when") {
            let mut when_sources = Vec::new();
            if let Err(err) = collect_sources(when_val, &mut when_sources) {
                return Some(err.into_response(method, path, request_id));
            }
            for from in when_sources {
                if from != "event" {
                    let dep_id = &from[6..];
                    if !ancestors[sid].contains(dep_id) {
                        return Some(
                            AutoErr::bad_request(
                                "unbound_source",
                                format!(
                                    "{sid} condition references a step outside its dependencies"
                                ),
                            )
                            .into_response(method, path, request_id),
                        );
                    }
                }
            }
        }
    }
    if has_agent_action && max_tokens == Some(0) {
        return Some(
            AutoErr::bad_request(
                "agent_budget_missing",
                "Agent actions require a positive token budget",
            )
            .into_response(method, path, request_id),
        );
    }

    // Publisher must hold every required scope (`automations:manage` already checked above).
    for sc in &required_scopes {
        if !ctx.has_scope(sc) {
            return Some(
                AutoErr::forbidden(format!("Missing required scope: {sc}"))
                    .into_response(method, path, request_id),
            );
        }
    }

    // If projectId is declared, verify the target exists and is active.
    if let Some(pid) = project_id {
        let target = match repo_get(routes, &scope, NS_TARGET, pid).await {
            Ok(Some(e)) => e,
            Ok(None) => {
                return Some(
                    AutoErr::not_found("Automation project target does not exist")
                        .into_response(method, path, request_id),
                );
            }
            Err(err) => return Some(err.into_response(method, path, request_id)),
        };
        if target.value.get("active").and_then(Value::as_bool) != Some(true) {
            return Some(
                AutoErr::not_found("Automation project target is not active")
                    .into_response(method, path, request_id),
            );
        }
    }

    let actions_val = Value::Object(contracts);
    let actions_json = canonical_json_str(&actions_val);
    let digest = sha256_hex(format!("{def_json}\n{actions_json}").as_bytes());
    let grant_scopes: Vec<Value> = required_scopes.into_iter().map(Value::String).collect();
    let grant_principal = json!({
        "kind": "system",
        "subject_id": format!("automation:{}:{entity_id}", scope.owner_id),
        "owner_user_id": scope.owner_id,
        "tenant_id": scope.tenant_opt,
        "scopes": grant_scopes,
    });
    let approved_by = actor_subject_id(ctx, scope.owner_id);
    let record = json!({
        "definition": def_val,
        "compiled": {
            "digest": digest,
            "stepOrder": ordered,
            "actions": actions_val,
        },
        "grant": {
            "principal": grant_principal,
            "approvedBy": approved_by,
        },
    });

    let tenant_str = scope.tenant_opt.clone().unwrap_or_default();
    let def_key = format!("{}{entity_id}", scope.prefix);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(scope.owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_str));
    payload.insert("definition_key".to_owned(), Value::String(def_key));
    payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    payload.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
    payload.insert(
        "actor_subject_id".to_owned(),
        Value::String(actor_subject_id(ctx, scope.owner_id)),
    );
    payload.insert("mode".to_owned(), Value::String("publish".to_owned()));
    payload.insert("record".to_owned(), record);
    payload.insert("definition_json".to_owned(), Value::String(def_json));
    payload.insert("actions_json".to_owned(), Value::String(actions_json));
    payload.insert(
        "first_due_ms".to_owned(),
        first_due_ms.map(Value::from).unwrap_or(Value::Null),
    );
    payload.insert("now_ms".to_owned(), Value::from(now_ms_val));

    let res = match routes
        .command("automation.definition.update", payload, None)
        .await
    {
        Ok(val) => val,
        Err(err) if err.code == "database_conflict" => {
            return Some(AutoErr::conflict(err.message).into_response(method, path, request_id));
        }
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_timeout" | "database_unavailable" | "database_busy"
            ) =>
        {
            // Exact-ack readback on ambiguous transport error.
            if let Ok(Some(saved)) = repo_get(routes, &scope, NS_DEFINITION, entity_id).await {
                let saved_cmd = saved
                    .value
                    .get("publicationCommand")
                    .and_then(Value::as_object);
                let cmd_match = saved.version == expected_rev + 1
                    && saved_cmd.is_some_and(|command| {
                        command.get("id").and_then(Value::as_str) == Some(req_id)
                            && command.get("expectedVersion").and_then(is_strict_int) == Some(expected_rev)
                            && command.get("requestedBy").and_then(Value::as_str) == Some(approved_by.as_str())
                    })
                    && saved.value.get("deleted") == Some(&Value::Bool(false))
                    && saved.value.get("definition") == Some(def_val)
                    && saved.value.get("compiled").is_some_and(|compiled| {
                        compiled["digest"] == digest && compiled["stepOrder"] == json!(ordered)
                    })
                    && saved.value.get("grant").is_some_and(|grant| {
                        grant["principal"] == grant_principal && grant["approvedBy"] == approved_by
                    });
                if cmd_match {
                    return Some(match definition_view(&saved) {
                        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
                        Err(e) => e.into_response(method, path, request_id),
                    });
                }
            }
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };

    let saved = match decode_entity(&scope, entity_id, &res) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Some(
                AutoErr::integrity("Invalid automation record envelope")
                    .into_response(method, path, request_id),
            );
        }
        Err(err) => return Some(err.into_response(method, path, request_id)),
    };
    Some(match definition_view(&saved) {
        Ok(view) => v4_json_response(method, StatusCode::OK, &view, request_id),
        Err(err) => err.into_response(method, path, request_id),
    })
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
