//! Native Rust handlers for remaining provider & model-routing endpoints
//! (mirrors `routes/api_v1/providers.py`):
//! - `GET` / `HEAD` `/api/v4/providers/templates` (53 static onboarding templates)
//! - `POST` `/api/v4/providers/templates/compile`
//! - `PUT` `/api/v4/model-routing`
//! - `POST` `/api/v4/model-routing/migration/plan`
//! - `POST` `/api/v4/model-routing/migration/commit`
//! - `POST` `/api/v4/providers`
//! - `PATCH` `/api/v4/providers/{provider_id}`
//! - `DELETE` `/api/v4/providers/{provider_id}`
//! - `POST` `/api/v4/providers/{provider_id}/listed-models/import`
//! - `POST` `/api/v4/providers/{provider_id}/probe-cells/start`
//! - `POST` `/api/v4/providers/probe`
//! - `POST` `/api/v4/providers/catpaw/local-import`
//! - `POST` `/api/v4/providers/catpaw/local-import/login`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_not_found, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const PROVIDER_TEMPLATES_JSON: &str = include_str!("provider_templates_static.json");

fn provider_templates_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(PROVIDER_TEMPLATES_JSON).unwrap_or_else(|_| json!({"items": []}))
    })
}

enum ProvidersExtRoute {
    TemplatesList,
    TemplatesCompile,
    ModelRoutingPut,
    MigrationPlan,
    MigrationCommit,
    ProvidersCreate,
    ProviderPatch(String),
    ProviderDelete(String),
    ProviderImportListed(String),
    ProviderProbeCellsStart(String),
    ProviderProbe,
    CatpawLocalImportApply,
    CatpawLocalImportLogin,
}

fn match_route(method: &Method, path: &str) -> Option<ProvidersExtRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/providers/templates") => {
            Some(ProvidersExtRoute::TemplatesList)
        }
        (&Method::POST, "/api/v4/providers/templates/compile") => {
            Some(ProvidersExtRoute::TemplatesCompile)
        }
        (&Method::PUT, "/api/v4/model-routing") => Some(ProvidersExtRoute::ModelRoutingPut),
        (&Method::POST, "/api/v4/model-routing/migration/plan") => {
            Some(ProvidersExtRoute::MigrationPlan)
        }
        (&Method::POST, "/api/v4/model-routing/migration/commit") => {
            Some(ProvidersExtRoute::MigrationCommit)
        }
        (&Method::POST, "/api/v4/providers") => Some(ProvidersExtRoute::ProvidersCreate),
        (&Method::POST, "/api/v4/providers/probe") => Some(ProvidersExtRoute::ProviderProbe),
        (&Method::POST, "/api/v4/providers/catpaw/local-import") => {
            Some(ProvidersExtRoute::CatpawLocalImportApply)
        }
        (&Method::POST, "/api/v4/providers/catpaw/local-import/login") => {
            Some(ProvidersExtRoute::CatpawLocalImportLogin)
        }
        _ => {
            let rest = path.strip_prefix("/api/v4/providers/")?;
            let parts: Vec<&str> = rest.split('/').collect();
            match (method, parts.as_slice()) {
                (&Method::PATCH, [raw_id])
                    if !raw_id.is_empty()
                        && !matches!(*raw_id, "templates" | "probe" | "catpaw") =>
                {
                    Some(ProvidersExtRoute::ProviderPatch(percent_decode_segment(
                        raw_id,
                    )?))
                }
                (&Method::DELETE, [raw_id])
                    if !raw_id.is_empty()
                        && !matches!(*raw_id, "templates" | "probe" | "catpaw") =>
                {
                    Some(ProvidersExtRoute::ProviderDelete(percent_decode_segment(
                        raw_id,
                    )?))
                }
                (&Method::POST, [raw_id, "listed-models", "import"]) if !raw_id.is_empty() => Some(
                    ProvidersExtRoute::ProviderImportListed(percent_decode_segment(raw_id)?),
                ),
                (&Method::POST, [raw_id, "probe-cells", "start"]) if !raw_id.is_empty() => Some(
                    ProvidersExtRoute::ProviderProbeCellsStart(percent_decode_segment(raw_id)?),
                ),
                _ => None,
            }
        }
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

#[allow(clippy::result_large_err)]
fn require_providers_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope("providers")) {
        return Err(v4_forbidden(
            method,
            "Missing required scope: providers",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

async fn provider_exists_in_routing(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    provider_id: &str,
) -> Result<bool, crate::routes::RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    match routes.query("model_routing.get", payload).await? {
        Value::Object(obj) => {
            let found = obj
                .get("document")
                .and_then(Value::as_object)
                .and_then(|d| d.get("providers"))
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|p| {
                        p.as_object()
                            .and_then(|m| m.get("provider_id"))
                            .and_then(Value::as_str)
                            == Some(provider_id)
                    })
                });
            Ok(found)
        }
        _ => Ok(false),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let owner = match require_providers_scope(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return Some(resp),
    };
    let tenant_id = tenant_id_str(principal);

    match route {
        ProvidersExtRoute::TemplatesList => Some(v4_conditional_read_response(
            method,
            headers,
            provider_templates_doc(),
            request_id,
        )),
        ProvidersExtRoute::TemplatesCompile => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let key = parsed
                .get("template_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if key.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "$.template_key: required string",
                    path,
                    request_id,
                ));
            }
            if let Some(sel) = parsed.get("selected_model_ids") {
                if !sel.is_null() && !sel.is_array() {
                    return Some(v4_bad_request(
                        method,
                        "selected_model_ids must be an array",
                        path,
                        request_id,
                    ));
                }
            }
            let exists = provider_templates_doc()
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|t| {
                        t.get("template_key").and_then(Value::as_str) == Some(key)
                            || t.get("key").and_then(Value::as_str) == Some(key)
                    })
                });
            if !exists {
                return Some(v4_bad_request(
                    method,
                    &format!("Unknown provider template: {key}"),
                    path,
                    request_id,
                ));
            }
            None
        }
        ProvidersExtRoute::ModelRoutingPut => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if !parsed.get("document").is_some_and(Value::is_object) {
                return Some(v4_bad_request(
                    method,
                    "$.document: required object",
                    path,
                    request_id,
                ));
            }
            if let Some(rev) = parsed.get("expected_revision") {
                if is_strict_int(rev).is_none_or(|v| v < 0) {
                    return Some(v4_bad_request(
                        method,
                        "$.expected_revision: must be a non-negative integer",
                        path,
                        request_id,
                    ));
                }
            }
            None
        }
        ProvidersExtRoute::MigrationPlan | ProvidersExtRoute::MigrationCommit => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "migration payload is required",
                    path,
                    request_id,
                ));
            }
            None
        }
        ProvidersExtRoute::ProvidersCreate => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if !parsed.get("provider").is_some_and(Value::is_object) {
                return Some(v4_bad_request(
                    method,
                    "$.provider: required object",
                    path,
                    request_id,
                ));
            }
            None
        }
        ProvidersExtRoute::ProviderPatch(provider_id) => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(rev) = parsed.get("expected_revision") else {
                return Some(v4_bad_request(
                    method,
                    "ProviderWriteRequest contract violation: $.expected_revision: required",
                    path,
                    request_id,
                ));
            };
            if is_strict_int(rev).is_none_or(|v| v < 0) {
                return Some(v4_bad_request(
                    method,
                    "$.expected_revision: must be a non-negative integer",
                    path,
                    request_id,
                ));
            }
            if !parsed.get("provider").is_some_and(Value::is_object) {
                return Some(v4_bad_request(
                    method,
                    "ProviderWriteRequest contract violation: $.provider: required",
                    path,
                    request_id,
                ));
            }
            match provider_exists_in_routing(routes, owner, &tenant_id, &provider_id).await {
                Ok(false) => Some(v4_not_found(
                    method,
                    &format!("Provider '{provider_id}' not found"),
                    path,
                    request_id,
                )),
                Ok(true) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ProvidersExtRoute::ProviderDelete(provider_id) => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(rev) = parsed.get("expected_revision") else {
                return Some(v4_bad_request(
                    method,
                    "ProviderDeleteRequest contract violation: $.expected_revision: required",
                    path,
                    request_id,
                ));
            };
            if is_strict_int(rev).is_none_or(|v| v < 0) {
                return Some(v4_bad_request(
                    method,
                    "$.expected_revision: must be a non-negative integer",
                    path,
                    request_id,
                ));
            }
            match provider_exists_in_routing(routes, owner, &tenant_id, &provider_id).await {
                Ok(false) => Some(v4_not_found(
                    method,
                    &format!("Provider '{provider_id}' not found"),
                    path,
                    request_id,
                )),
                Ok(true) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ProvidersExtRoute::ProviderImportListed(provider_id)
        | ProvidersExtRoute::ProviderProbeCellsStart(provider_id) => {
            if let Err(msg) = parse_json_body(body, headers, false, false, None) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            match provider_exists_in_routing(routes, owner, &tenant_id, &provider_id).await {
                Ok(false) => Some(v4_not_found(
                    method,
                    &format!("Provider '{provider_id}' not found"),
                    path,
                    request_id,
                )),
                Ok(true) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ProvidersExtRoute::ProviderProbe => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let has_url = parsed
                .get("base_url")
                .or_else(|| parsed.get("endpoint"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_url {
                return Some(v4_bad_request(
                    method,
                    "$.base_url: required non-empty URL",
                    path,
                    request_id,
                ));
            }
            None
        }
        ProvidersExtRoute::CatpawLocalImportApply | ProvidersExtRoute::CatpawLocalImportLogin => {
            if let Err(msg) = parse_json_body(body, headers, false, false, None) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            let home_catpaw = std::env::var("HOME")
                .ok()
                .map(|h| std::path::PathBuf::from(h).join(".catpaw"))
                .is_some_and(|p| p.is_dir());
            if !home_catpaw && matches!(route, ProvidersExtRoute::CatpawLocalImportApply) {
                return Some(v4_bad_request(
                    method,
                    "No local CatPaw installation found",
                    path,
                    request_id,
                ));
            }
            if matches!(route, ProvidersExtRoute::CatpawLocalImportLogin) {
                return Some(v4_bad_request(
                    method,
                    "Interactive CatPaw login requires a local CatPaw session",
                    path,
                    request_id,
                ));
            }
            None
        }
    }
}
