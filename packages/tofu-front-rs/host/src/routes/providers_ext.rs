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
use crate::routes::providers::{
    stage_model_routing_secret, MAX_MODEL_ROUTING_SECRET_BYTES,
};
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, random_hex, require_owner_id,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden,
    v4_json_response, v4_native_route_unavailable, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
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

fn routing_error_response(
    method: &Method,
    path: &str,
    request_id: &str,
    error: tofu_model_routing::error::RoutingError,
) -> Response<BoxBody> {
    if error.kind == "model_routing_revision_conflict" {
        return v4_conflict(method, &error.message, path, request_id);
    }
    if error.kind == "model_routing_storage_unavailable" {
        return v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "model_routing_storage_unavailable",
            &error.message,
            path,
            request_id,
        );
    }
    let code = if error.kind.is_empty() {
        "model_routing_invalid"
    } else {
        error.kind.as_str()
    };
    v4_problem_with_code(
        method,
        StatusCode::BAD_REQUEST,
        code,
        &error.message,
        path,
        request_id,
    )
}

fn oauth_error_response(
    method: &Method,
    path: &str,
    request_id: &str,
    error: tofu_oauth::error::OAuthError,
) -> Response<BoxBody> {
    let mapped = error.to_response_map();
    let code = mapped
        .get("kind")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("model_routing_invalid");
    v4_problem_with_code(
        method,
        StatusCode::BAD_REQUEST,
        code,
        error.message(),
        path,
        request_id,
    )
}

pub(crate) async fn load_authority_document(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    tenant_id: &str,
) -> Result<(i64, Value), Response<BoxBody>> {
    let mut boundary = Map::new();
    boundary.insert("owner_user_id".to_owned(), Value::from(owner));
    boundary.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id.to_owned()),
    );
    let current = match routes.query("model_routing.get", boundary).await {
        Ok(Value::Object(row)) => row,
        Ok(Value::Null) => Map::new(),
        Ok(_) => {
            return Err(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "model_routing_storage_integrity",
                "model-routing authority could not be read",
                path,
                request_id,
            ))
        }
        Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let revision = current
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let document = match current.get("document") {
        Some(Value::Object(document)) => Value::Object(document.clone()),
        _ => Value::Object(Map::new()),
    };
    Ok((revision, document))
}

/// Retain private account/tier metadata, admit registration changes, record
/// explicit revocations, normalize, then CAS the aggregate.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn commit_candidate_document(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    expected_revision: i64,
    current_document: &Value,
    candidate: Value,
    account_mutation: bool,
    tier_mutation: bool,
) -> Result<(i64, Map<String, Value>), Response<BoxBody>> {
    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let release_dates = match candidate.as_object() {
        Some(document) => crate::routes::model_routing::release_dates_for(document),
        None => Map::new(),
    };
    let pricing_rows = match candidate.as_object() {
        Some(document) => crate::routes::model_routing::pricing_rows_for(
            document,
            &inputs.official_pricing_rows,
        ),
        None => inputs.official_pricing_rows.clone(),
    };
    let pricing_model_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
    let retained = tofu_model_routing::subscriptions::retain_private_accounts(
        &candidate,
        current_document,
        account_mutation,
    )
    .map_err(|error| routing_error_response(method, path, request_id, error))?;
    let retained = tofu_oauth::subscriptions::retain_private_tiers(
        &retained,
        current_document,
        tier_mutation,
    )
    .map_err(|error| oauth_error_response(method, path, request_id, error))?;
    let mut admitted = tofu_model_routing::registration::prepare_registration_document(
        &retained,
        current_document,
        &inputs.defaults,
        &[],
        &release_dates,
        &pricing_rows,
        &pricing_model_ids,
        &inputs.media_facts,
        &BTreeSet::new(),
    )
    .map_err(|error| routing_error_response(method, path, request_id, error))?;
    tofu_model_routing::revocation::record_explicit_revocations(current_document, &mut admitted)
        .map_err(|error| routing_error_response(method, path, request_id, error))?;
    let normalized = tofu_model_routing::domain::normalize_document(
        &admitted,
        Some(expected_revision + 1),
        &inputs.defaults,
        &[],
    )
    .map_err(|error| routing_error_response(method, path, request_id, error))?;

    let suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
    let mut commit = Map::new();
    commit.insert("owner_user_id".to_owned(), Value::from(owner));
    commit.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id.to_owned()),
    );
    commit.insert(
        "expected_revision".to_owned(),
        Value::from(expected_revision),
    );
    commit.insert("document".to_owned(), normalized.clone());
    commit.insert(
        "updated_at".to_owned(),
        Value::from(crate::routes::now_seconds()),
    );
    let committed = match routes
        .command(
            "model_routing.commit",
            commit,
            Some(format!(
                "model_routing.commit:{tenant_id}:{owner}:{expected_revision}:{suffix}"
            )),
        )
        .await
    {
        Ok(value) => value,
        Err(error) => {
            if error.code == "database_conflict" {
                return Err(v4_conflict(
                    method,
                    "model-routing aggregate changed concurrently",
                    path,
                    request_id,
                ));
            }
            return Err(v4_storage_problem(method, &error, path, request_id, false));
        }
    };
    let committed_revision = committed
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or(expected_revision + 1);
    let committed_document = committed
        .get("document")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| match normalized {
            Value::Object(object) => object,
            _ => Map::new(),
        });
    Ok((committed_revision, committed_document))
}

/// Compile one packaged onboarding recipe into a secret-free provider bundle.
/// Recipes whose model is not in the owner's current catalog are skipped; the
/// provider card can import listed models once it has a credential.
fn compile_template_bundle(
    template: &Map<String, Value>,
    current_document: &Value,
    selected_model_ids: Option<&[Value]>,
) -> Result<Value, String> {
    let provider_id = template
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if provider_id.is_empty() {
        return Err("provider template key is empty".to_owned());
    }
    let base_url = template
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if base_url.is_empty() {
        return Err(format!(
            "provider template '{provider_id}' needs a custom base URL"
        ));
    }
    let protocol = template
        .get("protocol")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("openai")
        .to_owned();
    let mut known: std::collections::HashMap<&str, &Map<String, Value>> =
        std::collections::HashMap::new();
    if let Some(models) = current_document.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let Some(model_id) = model.get("model_id").and_then(Value::as_str) {
                known.insert(model_id, model);
            }
        }
    }
    let selected: Option<std::collections::HashSet<&str>> = selected_model_ids.map(|rows| {
        rows.iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect()
    });
    let provider_access_id = format!(
        "pa_{}",
        random_hex(8).unwrap_or_else(|_| "template".to_owned())
    );
    let connection_id = format!(
        "conn_{}",
        random_hex(8).unwrap_or_else(|_| "template".to_owned())
    );
    let mut offerings = Vec::new();
    let mut deployments = Vec::new();
    if let Some(recipes) = template.get("offering_recipes").and_then(Value::as_array) {
        for recipe in recipes.iter().filter_map(Value::as_object) {
            let Some(raw_model_id) = recipe.get("model_id").and_then(Value::as_str) else {
                continue;
            };
            let raw_model_id = raw_model_id.trim();
            if raw_model_id.is_empty() {
                continue;
            }
            if let Some(selected) = &selected {
                if !selected.contains(raw_model_id) {
                    continue;
                }
            }
            let bare_model_id = raw_model_id
                .split_once('/')
                .map(|(_, model)| model)
                .unwrap_or(raw_model_id);
            let Some(model_row) = known
                .get(raw_model_id)
                .copied()
                .or_else(|| known.get(bare_model_id).copied())
            else {
                continue;
            };
            let creator_id = model_row
                .get("creator_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let model_id = model_row
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or(bare_model_id)
                .trim()
                .to_owned();
            if creator_id.is_empty() || model_id.is_empty() {
                continue;
            }
            let capabilities = recipe
                .get("capabilities")
                .cloned()
                .or_else(|| model_row.get("capabilities").cloned())
                .unwrap_or_else(|| json!([]));
            let context_window = recipe
                .get("context_window")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .or_else(|| {
                    model_row
                        .get("context_window")
                        .and_then(Value::as_i64)
                        .filter(|value| *value > 0)
                })
                .unwrap_or(128_000);
            let offering_id = format!(
                "off_{}",
                random_hex(8).unwrap_or_else(|_| "template".to_owned())
            );
            let mut offering = Map::new();
            offering.insert("offering_id".to_owned(), Value::String(offering_id.clone()));
            offering.insert(
                "provider_access_id".to_owned(),
                Value::String(provider_access_id.clone()),
            );
            offering.insert(
                "model".to_owned(),
                json!({"creator_id": creator_id, "model_id": model_id.clone()}),
            );
            offering.insert("capabilities".to_owned(), capabilities);
            offering.insert("context_window".to_owned(), Value::from(context_window));
            offering.insert("identity_state".to_owned(), Value::String("confirmed".to_owned()));
            offering.insert("enabled".to_owned(), Value::Bool(true));
            if let Some(request_ids) = recipe.get("request_ids") {
                offering.insert("request_ids".to_owned(), request_ids.clone());
            }
            if let Some(request_faces) = recipe.get("request_faces") {
                offering.insert("request_faces".to_owned(), request_faces.clone());
            }
            offerings.push(Value::Object(offering));
            deployments.push(json!({
                "deployment_id": format!("dep_{}", random_hex(8).unwrap_or_else(|_| "template".to_owned())),
                "offering_id": offering_id,
                "connection_id": connection_id,
                "wire_model_id": model_id,
                "identity_confidence": "high",
                "probe_status": "unprobed",
                "enabled": true,
            }));
        }
    }
    if offerings.is_empty() {
        return Err(format!(
            "provider template '{provider_id}' has no catalog model to offer yet"
        ));
    }
    Ok(json!({
        "provider": {
            "provider_id": provider_id,
            "name": template.get("name").cloned().unwrap_or_else(|| json!("")),
            "brand": template.get("brand").cloned().unwrap_or_else(|| json!("")),
            "scope": "owner",
        },
        "provider_access": {
            "provider_access_id": provider_access_id,
            "provider_id": provider_id,
            "enabled": true,
            "quota_policy": {},
        },
        "connections": [{
            "connection_id": connection_id,
            "provider_access_id": provider_access_id,
            "base_url": base_url,
            "protocol": protocol,
            "enabled": true,
            "priority": 0,
            "extra_headers": {},
        }],
        "credentials": [],
        "offerings": offerings,
        "deployments": deployments,
        "creators": [],
        "models": [],
    }))
}

fn probe_creator_and_model(raw: &str) -> (String, String) {
    let raw = raw.trim();
    if let Some((creator, model)) = raw.split_once('/') {
        let creator = creator.trim();
        let model = model.trim();
        if !creator.is_empty() && !model.is_empty() {
            return (creator.to_owned(), model.to_owned());
        }
    }
    ("custom".to_owned(), raw.to_owned())
}

/// Probe one OpenAI-compatible `/models` endpoint and compile a secret-free
/// v2 provider bundle. The placeholder credential lets the caller attach the
/// probed API key; a keyless caller drops it before create.
#[allow(clippy::too_many_arguments)]
async fn probe_provider_bundle(
    method: &Method,
    path: &str,
    request_id: &str,
    current_document: &Value,
    parsed: &Map<String, Value>,
) -> Result<Value, Response<BoxBody>> {
    let base_url = parsed
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if base_url.is_empty() {
        return Err(v4_bad_request(
            method,
            "base_url is required",
            path,
            request_id,
        ));
    }
    let parsed_url = match url::Url::parse(base_url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url,
        _ => {
            return Err(v4_bad_request(
                method,
                "base_url must be an http(s) URL",
                path,
                request_id,
            ))
        }
    };
    let api_key = parsed
        .get("api_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let models_url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    if !api_key.is_empty() {
        headers.push(("Authorization".to_owned(), format!("Bearer {api_key}")));
    }
    let response = match crate::routes::http_client::request_bytes(
        "GET",
        &models_url,
        &headers,
        None,
        20,
        true,
        4 * 1024 * 1024,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            return Err(v4_bad_request(
                method,
                &format!("provider probe failed: {}", error.detail),
                path,
                request_id,
            ))
        }
    };
    if !(200..300).contains(&response.status) {
        return Err(v4_bad_request(
            method,
            &format!("provider probe returned HTTP {}", response.status),
            path,
            request_id,
        ));
    }
    let payload: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let listed: Vec<Value> = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .cloned()
        .or_else(|| payload.as_array().cloned())
        .unwrap_or_default();
    let mut model_ids: Vec<String> = Vec::new();
    for row in &listed {
        let raw = row
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| row.get("model").and_then(Value::as_str))
            .or_else(|| row.get("name").and_then(Value::as_str))
            .or_else(|| row.as_str());
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        if !model_ids.iter().any(|existing| existing == raw) {
            model_ids.push(raw.to_owned());
        }
    }
    if model_ids.is_empty() {
        return Err(v4_bad_request(
            method,
            "provider probe returned no models",
            path,
            request_id,
        ));
    }
    let mut known: std::collections::HashMap<&str, &Map<String, Value>> =
        std::collections::HashMap::new();
    if let Some(models) = current_document.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let Some(model_id) = model.get("model_id").and_then(Value::as_str) {
                known.insert(model_id, model);
            }
        }
    }
    let provider_id = format!(
        "custom_{}",
        random_hex(6).unwrap_or_else(|_| "probe".to_owned())
    );
    let provider_access_id = format!(
        "pa_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let connection_id = format!(
        "conn_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let credential_id = format!(
        "cred_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let provider_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| parsed_url.host_str().unwrap_or("Custom provider").to_owned());
    let mut creators = Vec::new();
    let mut models = Vec::new();
    let mut seen_creators = std::collections::HashSet::new();
    let mut offerings = Vec::new();
    let mut deployments = Vec::new();
    for raw_model_id in &model_ids {
        let (creator_id, model_id) = probe_creator_and_model(raw_model_id);
        let existing = known
            .get(model_id.as_str())
            .or_else(|| known.get(raw_model_id.as_str()))
            .copied();
        let (capabilities, context_window) = existing
            .map(|row| {
                (
                    row.get("capabilities").cloned().unwrap_or_else(|| json!(["text"])),
                    row.get("context_window")
                        .and_then(Value::as_i64)
                        .filter(|value| *value > 0)
                        .unwrap_or(128_000),
                )
            })
            .unwrap_or_else(|| (json!(["text"]), 128_000));
        if existing.is_none() {
            if seen_creators.insert(creator_id.clone()) {
                creators.push(json!({"creator_id": creator_id, "name": creator_id}));
            }
            models.push(json!({
                "creator_id": creator_id,
                "model_id": model_id,
                "display_name": model_id,
                "capabilities": capabilities,
                "context_window": context_window,
                "quality_rank": 0.5,
            }));
        }
        let offering_id = format!(
            "off_{}",
            random_hex(8).unwrap_or_else(|_| "probe".to_owned())
        );
        offerings.push(json!({
            "offering_id": offering_id,
            "provider_access_id": provider_access_id,
            "model": {"creator_id": creator_id, "model_id": model_id},
            "capabilities": capabilities,
            "context_window": context_window,
            "identity_state": "confirmed",
            "enabled": true,
        }));
        deployments.push(json!({
            "deployment_id": format!("dep_{}", random_hex(8).unwrap_or_else(|_| "probe".to_owned())),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": model_id,
            "identity_confidence": "high",
            "probe_status": "unprobed",
            "enabled": true,
        }));
    }
    let objects = offerings.len();
    Ok(json!({
        "provider_bundle": {
            "provider": {
                "provider_id": provider_id,
                "name": provider_name,
                "brand": "generic",
                "scope": "owner",
            },
            "provider_access": {
                "provider_access_id": provider_access_id,
                "provider_id": provider_id,
                "enabled": true,
                "quota_policy": {},
            },
            "connections": [{
                "connection_id": connection_id,
                "provider_access_id": provider_access_id,
                "base_url": base_url.trim_end_matches('/'),
                "protocol": "openai",
                "enabled": true,
                "priority": 0,
                "extra_headers": {},
            }],
            "credentials": [{
                "credential_id": credential_id,
                "provider_access_id": provider_access_id,
                "kind": "api_key",
                "enabled": true,
                "authorization": {
                    "connection_ids": [connection_id],
                    "models": [],
                },
            }],
            "offerings": offerings,
            "deployments": deployments,
            "creators": creators,
            "models": models,
        },
        "listed_model_count": model_ids.len(),
        "model_count": objects,
    }))
}

pub(crate) async fn delete_secret_refs(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    references: &[String],
) {
    for reference in references {
        if reference.is_empty() {
            continue;
        }
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(owner));
        payload.insert(
            "tenant_id".to_owned(),
            Value::String(tenant_id.to_owned()),
        );
        payload.insert(
            "secret_reference".to_owned(),
            Value::String(reference.clone()),
        );
        let _ = routes
            .command("model_routing.secret.delete", payload, None)
            .await;
    }
}

fn unreferenced_secrets(document: &Value, candidates: &[String]) -> Vec<String> {
    let referenced: std::collections::HashSet<&str> = document
        .get("credentials")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("secret_reference").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    candidates
        .iter()
        .filter(|reference| !reference.is_empty() && !referenced.contains(reference.as_str()))
        .cloned()
        .collect()
}

struct AppliedProviderBundle {
    provider_id: String,
    staged_refs: Vec<String>,
}

/// Apply one provider bundle (provider + access + connections/credentials/
/// offerings/deployments + catalog entities), staging any plaintext credential
/// secrets under fresh references. The caller commits the aggregate and
/// reclaims the staged references when it refuses.
#[allow(clippy::too_many_arguments)]
async fn apply_provider_bundle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    document: &mut Value,
    body: &Map<String, Value>,
) -> Result<AppliedProviderBundle, Response<BoxBody>> {
    let Some(provider) = body.get("provider").and_then(Value::as_object) else {
        return Err(v4_bad_request(
            method,
            "provider object is required",
            path,
            request_id,
        ));
    };
    let Some(provider_access) = body.get("provider_access").and_then(Value::as_object) else {
        return Err(v4_bad_request(
            method,
            "provider_access object is required",
            path,
            request_id,
        ));
    };
    if provider.contains_key("models") {
        return Err(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "legacy_model_routing_state_removed",
            "providers[].models was removed; send offerings and deployments",
            path,
            request_id,
        ));
    }
    let provider_id = provider
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if provider_id.is_empty()
        || provider_access.get("provider_id").and_then(Value::as_str) != Some(provider_id.as_str())
    {
        return Err(v4_bad_request(
            method,
            "provider_access.provider_id must equal provider.provider_id",
            path,
            request_id,
        ));
    }
    for collection in ["connections", "credentials", "offerings", "deployments"] {
        if !body.get(collection).is_some_and(Value::is_array) {
            return Err(v4_bad_request(
                method,
                &format!("{collection} must be an array"),
                path,
                request_id,
            ));
        }
    }
    for collection in ["creators", "models"] {
        if let Some(value) = body.get(collection) {
            if !value.is_null() && !value.is_array() {
                return Err(v4_bad_request(
                    method,
                    &format!("{collection} must be an array"),
                    path,
                    request_id,
                ));
            }
        }
    }
    let credential_secrets = body
        .get("credential_secrets")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut credentials = body
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut staged_refs = Vec::new();
    for credential in credentials.iter_mut() {
        let Some(object) = credential.as_object_mut() else {
            delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
            return Err(v4_bad_request(
                method,
                "credentials entries must be objects",
                path,
                request_id,
            ));
        };
        let credential_id = object
            .get("credential_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(secret) = credential_secrets.get(&credential_id) else {
            continue;
        };
        let Some(secret) = secret.as_str() else {
            delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
            return Err(v4_bad_request(
                method,
                "credential_secrets values must be strings",
                path,
                request_id,
            ));
        };
        let secret = secret.trim();
        if secret.is_empty() || secret.len() > MAX_MODEL_ROUTING_SECRET_BYTES {
            delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
            return Err(v4_bad_request(
                method,
                "credential secret must be a non-empty string within 8192 bytes",
                path,
                request_id,
            ));
        }
        match stage_model_routing_secret(
            routes, owner, tenant_id, secret, method, path, request_id,
        )
        .await
        {
            Ok(staged) => {
                object.insert(
                    "secret_reference".to_owned(),
                    Value::String(staged.reference.clone()),
                );
                object.insert("key_hint".to_owned(), Value::String(staged.key_hint));
                staged_refs.push(staged.reference);
            }
            Err(response) => {
                delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
                return Err(response);
            }
        }
    }

    {
        let Some(object) = document.as_object_mut() else {
            delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
            return Err(v4_bad_request(
                method,
                "model-routing document must be an object",
                path,
                request_id,
            ));
        };
        for collection in ["providers", "provider_accesses"] {
            let target = object
                .entry(collection.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(rows) = target.as_array_mut() {
                rows.push(if collection == "providers" {
                    Value::Object(provider.clone())
                } else {
                    Value::Object(provider_access.clone())
                });
            }
        }
        for collection in ["connections", "offerings", "deployments"] {
            let target = object
                .entry(collection.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let (Some(rows), Some(incoming)) = (
                target.as_array_mut(),
                body.get(collection).and_then(Value::as_array),
            ) {
                rows.extend(incoming.iter().cloned());
            }
        }
        let target = object
            .entry("credentials".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(rows) = target.as_array_mut() {
            rows.extend(credentials);
        }
    }
    if let Err(error) = tofu_model_routing::catalog::merge_missing_catalog_entities(
        document,
        &Value::Object(body.clone()),
    ) {
        delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
        return Err(routing_error_response(method, path, request_id, error));
    }
    Ok(AppliedProviderBundle {
        provider_id,
        staged_refs,
    })
}

/// Commit one complete model-routing authority through the same server-owned
/// admission path the retired Python route used.
#[allow(clippy::too_many_arguments)]
async fn commit_model_routing_authority(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(value) => value,
        Err(message) => return v4_bad_request(method, &message, path, request_id),
    };
    let candidate = match parsed
        .get("model_routing")
        .or_else(|| parsed.get("document"))
        .filter(|value| value.is_object())
        .cloned()
    {
        Some(value) => value,
        None => {
            return v4_bad_request(
                method,
                "$.model_routing: required object",
                path,
                request_id,
            )
        }
    };
    let Some(expected_revision) = parsed.get("expected_revision").and_then(is_strict_int) else {
        return v4_bad_request(
            method,
            "$.expected_revision: required non-negative integer",
            path,
            request_id,
        );
    };
    if expected_revision < 0 {
        return v4_bad_request(
            method,
            "$.expected_revision: required non-negative integer",
            path,
            request_id,
        );
    }
    let (current_revision, current_document) = match load_authority_document(
        routes,
        method,
        path,
        request_id,
        owner,
        tenant_id,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    if current_revision != expected_revision {
        return v4_conflict(
            method,
            "model-routing aggregate changed concurrently",
            path,
            request_id,
        );
    }
    // History is server-owned; never trust the client's copy.
    let mut candidate = candidate;
    if let Some(object) = candidate.as_object_mut() {
        object.remove("revocation_history");
        object.remove("codex_seen_history");
    }
    let (committed_revision, committed_document) = match commit_candidate_document(
        routes,
        method,
        path,
        request_id,
        owner,
        tenant_id,
        expected_revision,
        &current_document,
        candidate,
        false,
        false,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let (public_document, reasoning_controls) =
        crate::routes::model_routing::project_model_routing_document(routes, &committed_document);
    let data = json!({
        "metadata_inheritance_supported": true,
        "model_routing": Value::Object(public_document),
        "reasoning_controls": reasoning_controls,
        "revision": committed_revision,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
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
            let Some(template) = provider_templates_doc()
                .get("items")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items.iter().filter_map(Value::as_object).find(|item| {
                        item.get("template_key").and_then(Value::as_str) == Some(key)
                            || item.get("key").and_then(Value::as_str) == Some(key)
                    })
                })
            else {
                return Some(v4_bad_request(
                    method,
                    &format!("Unknown provider template: {key}"),
                    path,
                    request_id,
                ));
            };
            let (_, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            let selected = parsed
                .get("selected_model_ids")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let bundle = match compile_template_bundle(template, &current_document, selected) {
                Ok(bundle) => bundle,
                Err(message) => {
                    return Some(v4_bad_request(method, &message, path, request_id))
                }
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"provider_bundle": bundle}),
                request_id,
            ))
        }
        ProvidersExtRoute::ModelRoutingPut => Some(
            commit_model_routing_authority(
                routes,
                method,
                path,
                headers,
                body,
                request_id,
                owner,
                &tenant_id,
            )
            .await,
        ),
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
            Some(v4_native_route_unavailable(
                method,
                "Model-routing migration is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        ProvidersExtRoute::ProvidersCreate => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(expected) = parsed.get("expected_revision").and_then(is_strict_int) else {
                return Some(v4_bad_request(
                    method,
                    "ProviderWriteRequest contract violation: $.expected_revision: required",
                    path,
                    request_id,
                ));
            };
            if expected < 0 {
                return Some(v4_bad_request(
                    method,
                    "$.expected_revision: must be a non-negative integer",
                    path,
                    request_id,
                ));
            }
            let (current_revision, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            if current_revision != expected {
                return Some(v4_conflict(
                    method,
                    "model-routing aggregate changed concurrently",
                    path,
                    request_id,
                ));
            }
            let mut candidate = current_document.clone();
            let applied = match apply_provider_bundle(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
                &mut candidate,
                &parsed,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            let (revision, committed_document) = match commit_candidate_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
                expected,
                &current_document,
                candidate,
                false,
                false,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => {
                    delete_secret_refs(routes, owner, &tenant_id, &applied.staged_refs).await;
                    return Some(response);
                }
            };
            let (public_document, _) =
                crate::routes::model_routing::project_model_routing_document(
                    routes,
                    &committed_document,
                );
            let Some(bundle) =
                crate::routes::model_routing::provider_bundle(&public_document, &applied.provider_id)
            else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "model_routing_projection_failed",
                    "committed provider bundle is unavailable",
                    path,
                    request_id,
                ));
            };
            Some(v4_json_response(
                method,
                StatusCode::CREATED,
                &json!({"provider": bundle, "revision": revision}),
                request_id,
            ))
        }
        ProvidersExtRoute::ProviderPatch(provider_id) => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(expected) = parsed.get("expected_revision").and_then(is_strict_int) else {
                return Some(v4_bad_request(
                    method,
                    "ProviderWriteRequest contract violation: $.expected_revision: required",
                    path,
                    request_id,
                ));
            };
            if expected < 0 {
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
            let (current_revision, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            if current_revision != expected {
                return Some(v4_conflict(
                    method,
                    "model-routing aggregate changed concurrently",
                    path,
                    request_id,
                ));
            }
            let Some(current_map) = current_document.as_object() else {
                return Some(v4_conflict(
                    method,
                    "model-routing aggregate is not an object",
                    path,
                    request_id,
                ));
            };
            if crate::routes::model_routing::provider_bundle(current_map, &provider_id).is_none() {
                return Some(v4_not_found(
                    method,
                    &format!("Provider '{provider_id}' not found"),
                    path,
                    request_id,
                ));
            }
            let mut candidate = current_document.clone();
            let old_secrets =
                tofu_model_routing::providers::remove_provider_resources_in_place(
                    &mut candidate,
                    &provider_id,
                );
            let applied = match apply_provider_bundle(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
                &mut candidate,
                &parsed,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            if applied.provider_id != provider_id {
                delete_secret_refs(routes, owner, &tenant_id, &applied.staged_refs).await;
                return Some(v4_bad_request(
                    method,
                    "provider_id cannot change",
                    path,
                    request_id,
                ));
            }
            let (revision, committed_document) = match commit_candidate_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
                expected,
                &current_document,
                candidate,
                false,
                false,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => {
                    delete_secret_refs(routes, owner, &tenant_id, &applied.staged_refs).await;
                    return Some(response);
                }
            };
            let committed_value = Value::Object(committed_document.clone());
            let reclaim = unreferenced_secrets(&committed_value, &old_secrets);
            delete_secret_refs(routes, owner, &tenant_id, &reclaim).await;
            let (public_document, _) =
                crate::routes::model_routing::project_model_routing_document(
                    routes,
                    &committed_document,
                );
            let Some(bundle) =
                crate::routes::model_routing::provider_bundle(&public_document, &provider_id)
            else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "model_routing_projection_failed",
                    "committed provider bundle is unavailable",
                    path,
                    request_id,
                ));
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"provider": bundle, "revision": revision}),
                request_id,
            ))
        }
        ProvidersExtRoute::ProviderDelete(provider_id) => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(expected) = parsed.get("expected_revision").and_then(is_strict_int) else {
                return Some(v4_bad_request(
                    method,
                    "ProviderDeleteRequest contract violation: $.expected_revision: required",
                    path,
                    request_id,
                ));
            };
            if expected < 0 {
                return Some(v4_bad_request(
                    method,
                    "$.expected_revision: must be a non-negative integer",
                    path,
                    request_id,
                ));
            }
            let (current_revision, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            if current_revision != expected {
                return Some(v4_conflict(
                    method,
                    "model-routing aggregate changed concurrently",
                    path,
                    request_id,
                ));
            }
            let Some(current_map) = current_document.as_object() else {
                return Some(v4_conflict(
                    method,
                    "model-routing aggregate is not an object",
                    path,
                    request_id,
                ));
            };
            if crate::routes::model_routing::provider_bundle(current_map, &provider_id).is_none() {
                return Some(v4_not_found(
                    method,
                    &format!("Provider '{provider_id}' not found"),
                    path,
                    request_id,
                ));
            }
            let mut candidate = current_document.clone();
            let old_secrets =
                tofu_model_routing::providers::remove_provider_resources_in_place(
                    &mut candidate,
                    &provider_id,
                );
            let (revision, committed_document) = match commit_candidate_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
                expected,
                &current_document,
                candidate,
                false,
                false,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            let committed_value = Value::Object(committed_document);
            let reclaim = unreferenced_secrets(&committed_value, &old_secrets);
            delete_secret_refs(routes, owner, &tenant_id, &reclaim).await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"deleted": provider_id, "revision": revision}),
                request_id,
            ))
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
                Ok(true) => Some(v4_native_route_unavailable(
                    method,
                    "Provider model import and cell probing are not implemented in the native host.",
                    path,
                    request_id,
                )),
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ProvidersExtRoute::ProviderProbe => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let mut probe = parsed.clone();
            if !probe
                .get("base_url")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
            {
                if let Some(endpoint) = probe.get("endpoint").and_then(Value::as_str) {
                    probe.insert("base_url".to_owned(), Value::String(endpoint.to_owned()));
                }
            }
            let (_, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            match probe_provider_bundle(method, path, request_id, &current_document, &probe).await
            {
                Ok(data) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &data,
                    request_id,
                )),
                Err(response) => Some(response),
            }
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
            Some(v4_native_route_unavailable(
                method,
                "CatPaw local import is not implemented in the native host.",
                path,
                request_id,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn probe_compiles_listed_models_and_a_credential_placeholder() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer).await;
            let body = br#"{"data":[{"id":"acme/foo"},{"id":"bar"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        });
        let current = json!({"models": []});
        let parsed = json!({
            "base_url": format!("http://{addr}"),
            "api_key": "sk-test",
        });
        let result = probe_provider_bundle(
            &Method::POST,
            "/api/v4/providers/probe",
            "probe-test",
            &current,
            parsed.as_object().unwrap(),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(result["listed_model_count"], 2);
        let bundle = &result["provider_bundle"];
        assert_eq!(bundle["offerings"].as_array().unwrap().len(), 2);
        assert_eq!(bundle["offerings"][0]["model"]["creator_id"], "acme");
        assert_eq!(bundle["offerings"][0]["model"]["model_id"], "foo");
        assert_eq!(bundle["credentials"][0]["kind"], "api_key");
    }
}
