//! Native Rust handlers for remaining provider & model-routing endpoints
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/providers/templates` (56 static onboarding templates)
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

mod migration;
mod probe;
mod templates;

use self::migration::{
    handle_listed_models_import, handle_migration_commit, handle_migration_plan,
};
#[cfg(test)]
use self::probe::flush_probe_snapshot;
use self::probe::{handle_probe_cells_start, probe_provider_bundle};
#[cfg(test)]
use self::templates::media_fact_for;
use self::templates::{apply_provider_bundle, compile_template_bundle, unreferenced_secrets};

use crate::auth::AuthContext;
use crate::routes::fernet::open_bound_secret;
use crate::routes::providers::MODEL_ROUTING_SECRET_PURPOSE;
#[cfg(test)]
use crate::routes::providers::{
    live_probe_remove_if_started_at, live_probe_set, probe_cache_key, probe_cache_path,
    PROBE_SCHEMA_VERSION,
};
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, random_hex, require_owner_id,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    ApiStoragePort, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
#[cfg(test)]
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use tofu_model_routing::catalog_overlay::{
    active_catalog_overlay, merge_provider_templates_with_overlay, CatalogOverlay,
};

const PROVIDER_TEMPLATES_JSON: &str = include_str!("provider_templates_static.json");

fn base_provider_templates_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(PROVIDER_TEMPLATES_JSON).unwrap_or_else(|_| json!({"items": []}))
    })
}

/// Deterministic built-in catalog baseline version (`YYYY.MM.DD.0`) derived
/// from the newest `catalog_source.checked_at` date in the compiled-in
/// templates authority (zero hardcoded version drift).
pub(crate) fn builtin_catalog_baseline_version() -> &'static str {
    static VER: OnceLock<String> = OnceLock::new();
    VER.get_or_init(|| {
        let mut max_date: Option<String> = None;
        if let Some(items) = base_provider_templates_doc()
            .get("items")
            .and_then(Value::as_array)
        {
            for item in items {
                let Some(checked) = item
                    .get("catalog_source")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("checked_at"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                else {
                    continue;
                };
                if checked.len() == 10
                    && checked.as_bytes()[4] == b'-'
                    && checked.as_bytes()[7] == b'-'
                    && max_date.as_deref().is_none_or(|cur| checked > cur)
                {
                    max_date = Some(checked.to_owned());
                }
            }
        }
        match max_date {
            Some(date) => format!("{}.0", date.replace('-', ".")),
            None => "2026.1.1.0".to_owned(),
        }
    })
}

/// Active provider onboarding templates: compiled-in baseline atomically merged
/// with any verified signed cloud `CatalogOverlay` (cached O(1) by exact
/// overlay `Arc` identity, zero restart required).
pub(crate) fn provider_templates_doc() -> Arc<Value> {
    type CacheSlot = (Option<Arc<CatalogOverlay>>, Arc<Value>);
    static MERGED: OnceLock<RwLock<Option<CacheSlot>>> = OnceLock::new();
    let cache = MERGED.get_or_init(|| RwLock::new(None));
    let active = active_catalog_overlay();
    if let Ok(guard) = cache.read() {
        if let Some((cached_ov, cached_doc)) = guard.as_ref() {
            let same = match (cached_ov, &active) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if same {
                return Arc::clone(cached_doc);
            }
        }
    }
    let merged = Arc::new(merge_provider_templates_with_overlay(
        base_provider_templates_doc(),
        active.as_deref(),
    ));
    if let Ok(mut guard) = cache.write() {
        *guard = Some((active, Arc::clone(&merged)));
    }
    merged
}

pub(crate) fn find_provider_template(key: &str) -> Option<Map<String, Value>> {
    provider_templates_doc()
        .get("items")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_object)
        .find(|tpl| tpl.get("key").and_then(Value::as_str) == Some(key))
        .cloned()
}

pub(crate) fn compile_provider_template_bundle(
    template: &Map<String, Value>,
    current_document: &Value,
) -> Result<Value, String> {
    compile_template_bundle(template, current_document, None)
}

enum ProvidersExtRoute {
    TemplatesList,
    TemplatesCompile,
    ModelRoutingPut,
    CatalogSync,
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
        (&Method::POST, "/api/v4/model-routing/catalog/sync") => {
            Some(ProvidersExtRoute::CatalogSync)
        }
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

fn is_valid_routing_identifier(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 256 && !value.chars().any(|c| (c as u32) < 32)
}

pub(crate) fn extract_string_headers(
    obj: &Map<String, Value>,
    field: &str,
) -> Vec<(String, String)> {
    obj.get(field)
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| {
                    let key = k.trim();
                    let val = v.as_str()?.trim();
                    (!key.is_empty() && !val.is_empty()).then(|| (key.to_owned(), val.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn merge_header_pairs(
    base: &[(String, String)],
    overlay: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged = base.to_vec();
    for (k, v) in overlay {
        merged.retain(|(existing, _)| !existing.eq_ignore_ascii_case(k));
        merged.push((k.clone(), v.clone()));
    }
    merged
}

pub(crate) struct DecryptedCredential {
    pub(crate) api_key: String,
    pub(crate) oauth: String,
    pub(crate) extra_headers: Vec<(String, String)>,
}

pub(crate) async fn decrypt_credential_secret_from_store(
    store: Arc<dyn ApiStoragePort>,
    config_dir: PathBuf,
    owner_user_id: i64,
    tenant_id: String,
    kind: String,
    secret_reference: String,
) -> Result<DecryptedCredential, String> {
    if secret_reference.is_empty() || kind == "local_identity" {
        return Ok(DecryptedCredential {
            api_key: String::new(),
            oauth: String::new(),
            extra_headers: Vec::new(),
        });
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(secret_reference.clone()),
    );
    let row =
        crate::routes::storage_port::port_query_async(&store, "model_routing.secret.get", payload)
            .await
            .map_err(|e| format!("secret lookup failed: {}", e.message))?;
    let ciphertext = row
        .as_object()
        .and_then(|obj| obj.get("ciphertext"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if ciphertext.is_empty() {
        return Err("credential secret reference does not exist".to_owned());
    }
    let plaintext = crate::spawn_blocking(move || {
        open_bound_secret(
            &config_dir,
            &ciphertext,
            MODEL_ROUTING_SECRET_PURPOSE,
            owner_user_id,
            &secret_reference,
        )
    })
    .await
    .map_err(|e| format!("secret decrypt task failed: {e}"))??;
    let (api_key, oauth, headers_map) =
        tofu_model_routing::envelope::decode_credential_secret(&plaintext, &kind)
            .map_err(|e| e.message)?;
    let extra_headers = headers_map
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
        .collect();
    Ok(DecryptedCredential {
        api_key,
        oauth,
        extra_headers,
    })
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
    boundary.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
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
    let revision = current.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let document = match current.get("document") {
        Some(Value::Object(document)) if !document.is_empty() => Value::Object(document.clone()),
        _ => tofu_model_routing::domain::empty_document(revision),
    };
    Ok((revision, document))
}

/// Retain private account/tier metadata, admit registration changes, record
/// explicit revocations, normalize, then CAS the aggregate.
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
        Some(document) => {
            crate::routes::model_routing::pricing_rows_for(document, &inputs.official_pricing_rows)
        }
        None => inputs.official_pricing_rows.clone(),
    };
    let pricing_model_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
    let retained = tofu_model_routing::subscriptions::retain_private_accounts(
        &candidate,
        current_document,
        account_mutation,
    )
    .map_err(|error| routing_error_response(method, path, request_id, error))?;
    let retained =
        tofu_oauth::subscriptions::retain_private_tiers(&retained, current_document, tier_mutation)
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
    commit.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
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
        payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
        payload.insert(
            "secret_reference".to_owned(),
            Value::String(reference.clone()),
        );
        let _ = routes
            .command("model_routing.secret.delete", payload, None)
            .await;
    }
}

/// Commit one complete model-routing authority through the same server-owned
/// admission path the retired Python route used.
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
            return v4_bad_request(method, "$.model_routing: required object", path, request_id)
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
    let (current_revision, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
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
    let owner = match require_providers_scope(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return Some(resp),
    };
    let tenant_id = tenant_id_str(principal);

    match route {
        ProvidersExtRoute::TemplatesList => {
            super::model_catalog_sync::maybe_spawn_background_auto_discovery(
                routes, owner, &tenant_id,
            );
            let templates = provider_templates_doc();
            Some(v4_conditional_read_response(
                method,
                headers,
                templates.as_ref(),
                request_id,
            ))
        }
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
            let templates_doc = provider_templates_doc();
            let Some(template) = templates_doc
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
            let (_, current_document) =
                match load_authority_document(routes, method, path, request_id, owner, &tenant_id)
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
                Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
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
                routes, method, path, headers, body, request_id, owner, &tenant_id,
            )
            .await,
        ),
        ProvidersExtRoute::CatalogSync => Some(
            crate::routes::model_catalog_sync::handle_post_catalog_sync(
                routes, method, path, headers, body, request_id, owner, &tenant_id,
            )
            .await,
        ),
        ProvidersExtRoute::MigrationPlan => Some(
            handle_migration_plan(
                routes, method, path, headers, body, request_id, owner, &tenant_id,
            )
            .await,
        ),
        ProvidersExtRoute::MigrationCommit => Some(
            handle_migration_commit(
                routes, method, path, headers, body, request_id, owner, &tenant_id,
            )
            .await,
        ),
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
            let (current_revision, current_document) =
                match load_authority_document(routes, method, path, request_id, owner, &tenant_id)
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
            let (public_document, _) = crate::routes::model_routing::project_model_routing_document(
                routes,
                &committed_document,
            );
            let Some(bundle) = crate::routes::model_routing::provider_bundle(
                &public_document,
                &applied.provider_id,
            ) else {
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
            let (current_revision, current_document) =
                match load_authority_document(routes, method, path, request_id, owner, &tenant_id)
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
            let old_secrets = tofu_model_routing::providers::remove_provider_resources_in_place(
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
            let (public_document, _) = crate::routes::model_routing::project_model_routing_document(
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
            let (current_revision, current_document) =
                match load_authority_document(routes, method, path, request_id, owner, &tenant_id)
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
            let old_secrets = tofu_model_routing::providers::remove_provider_resources_in_place(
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
        ProvidersExtRoute::ProviderImportListed(provider_id) => Some(
            handle_listed_models_import(
                routes,
                method,
                path,
                headers,
                body,
                request_id,
                owner,
                &tenant_id,
                &provider_id,
            )
            .await,
        ),
        ProvidersExtRoute::ProviderProbeCellsStart(provider_id) => Some(
            handle_probe_cells_start(
                routes,
                method,
                path,
                headers,
                body,
                request_id,
                owner,
                &tenant_id,
                &provider_id,
            )
            .await,
        ),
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
            let (_, current_document) =
                match load_authority_document(routes, method, path, request_id, owner, &tenant_id)
                    .await
                {
                    Ok(value) => value,
                    Err(response) => return Some(response),
                };
            match probe_provider_bundle(method, path, request_id, &current_document, &probe).await {
                Ok(data) => Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
                Err(response) => Some(response),
            }
        }
        ProvidersExtRoute::CatpawLocalImportApply | ProvidersExtRoute::CatpawLocalImportLogin => {
            if let Err(msg) = parse_json_body(body, headers, false, false, None) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "catpaw_overlay_unavailable",
                "CatPaw local credential import requires the private CatPaw overlay bundle.",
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

    #[test]
    fn media_fact_for_accepts_unique_bare_wire_and_rejects_ambiguous() {
        let key_of = tofu_model_routing::creator_identity::canonical_key;
        let mut index: HashMap<String, Vec<(String, String, Vec<String>)>> = HashMap::new();
        index.insert(
            key_of("wan2.7-videoedit"),
            vec![(
                "alibaba".to_owned(),
                "wan2.7-videoedit".to_owned(),
                vec!["video_gen".to_owned()],
            )],
        );
        // A bare Wan wire infers creator "custom" and no creator family;
        // the single fact row for the key still registers as video_gen.
        let got = media_fact_for(&index, "wan2.7-videoedit", "custom", "wan2.7-videoedit")
            .expect("unique fact row matches bare wire");
        assert_eq!(got.0, "alibaba");
        assert_eq!(got.2, vec!["video_gen".to_owned()]);

        // Ambiguous canonical key: no creator-compatible row, no fallback.
        let mut ambiguous: HashMap<String, Vec<(String, String, Vec<String>)>> = HashMap::new();
        ambiguous.insert(
            "sharedkey".to_owned(),
            vec![
                (
                    "creator-a".to_owned(),
                    "sharedkey".to_owned(),
                    vec!["video_gen".to_owned()],
                ),
                (
                    "creator-b".to_owned(),
                    "sharedkey".to_owned(),
                    vec!["video_gen".to_owned()],
                ),
            ],
        );
        assert_eq!(
            media_fact_for(&ambiguous, "sharedkey", "custom", "sharedkey"),
            None
        );
        // Creator-compatible rows still win among ambiguous rows.
        let got = media_fact_for(&ambiguous, "sharedkey", "creator-b", "sharedkey")
            .expect("creator-compatible row matches");
        assert_eq!(got.0, "creator-b");
    }

    #[test]
    fn bundled_templates_cover_every_lib_template_and_recipe() {
        // The embedded bundle (`provider_templates_static.json`) has no
        // generator in-repo; lib/model_info/data is the source layer it
        // is maintained from. Every lib template key and recipe must be
        // present in the bundle or the front host silently loses that
        // provider/model (the bundle may carry extra fields such as
        // `rpm`, so this checks coverage, not equality).
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let lib_dir = root.join("lib/model_info/data");
        let bundle: Value = serde_json::from_str(PROVIDER_TEMPLATES_JSON).unwrap();
        let mut by_key: HashMap<&str, &Value> = HashMap::new();
        for item in bundle["items"].as_array().expect("bundle items") {
            if let Some(key) = item["key"].as_str() {
                by_key.insert(key, item);
            }
        }
        let mut checked_files = 0usize;
        let mut checked_recipes = 0usize;
        for entry in std::fs::read_dir(&lib_dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", lib_dir.display()))
        {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let doc: Value = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
            )
            .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
            let key = doc["key"]
                .as_str()
                .unwrap_or_else(|| panic!("{} has no template key", path.display()));
            let item = by_key.get(key).unwrap_or_else(|| {
                panic!("bundle is missing lib template {key} ({})", path.display())
            });
            let bundle_ids: std::collections::HashSet<&str> = item["offering_recipes"]
                .as_array()
                .map(|rows| rows.iter().filter_map(|r| r["model_id"].as_str()).collect())
                .unwrap_or_default();
            for recipe in doc["offering_recipes"]
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                checked_recipes += 1;
                let model_id = recipe["model_id"].as_str().unwrap_or_default();
                assert!(
                    bundle_ids.contains(model_id),
                    "bundle template {key} is missing lib recipe {model_id} ({})",
                    path.display()
                );
            }
            checked_files += 1;
        }
        assert!(
            checked_files >= 40,
            "expected lib templates, read {checked_files}"
        );
        assert!(checked_recipes > 0);
    }

    #[tokio::test]
    async fn probe_compiles_listed_models_and_a_credential_placeholder() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::spawn_task(async move {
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
        assert_eq!(bundle["credentials"][0]["quota_policy"], json!({}));

        // Applying the probed bundle onto a fresh empty storage authority (`model_routing.get` -> Null)
        // must succeed end-to-end (regression for both `credentials[0].quota_policy must be an object`
        // and fresh-install `contract_version must be 'tofu.model-routing/v2'`).
        let mut req_body = bundle.as_object().unwrap().clone();
        let cred_id = bundle["credentials"][0]["credential_id"]
            .as_str()
            .unwrap()
            .to_owned();
        req_body.insert(
            "credential_secrets".to_owned(),
            json!({
                cred_id: serde_json::to_string(&json!({
                    "format": "tofu.credential-secret/v1",
                    "api_key": "AIzaSy-test-key",
                    "oauth": "",
                    "extra_headers": {}
                })).unwrap()
            }),
        );
        let dir = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubRoutingStore {
            routing_row: Value::Null,
        }))
        .with_data_dir(dir.path().join("data"))
        .with_project_root(dir.path());
        let (rev, mut doc) = load_authority_document(
            &routes,
            &Method::POST,
            "/api/v4/providers",
            "probe-apply-test",
            1,
            "default",
        )
        .await
        .expect("load_authority_document should seed v2 empty document on fresh install");
        assert_eq!(rev, 0);
        assert_eq!(doc["contract_version"], "tofu.model-routing/v2");
        apply_provider_bundle(
            &routes,
            &Method::POST,
            "/api/v4/providers",
            "probe-apply-test",
            1,
            "default",
            &mut doc,
            &req_body,
        )
        .await
        .expect("apply_provider_bundle should accept probed bundle");
        tofu_model_routing::domain::normalize_document(
            &doc,
            Some(1),
            &tofu_model_routing::model_defaults::ModelDefaultsTable::default(),
            &[],
        )
        .expect("probed bundle must satisfy full v2 model-routing domain validation");
    }

    #[test]
    fn probe_creator_and_model_strips_gemini_models_namespace() {
        assert_eq!(
            probe::probe_creator_and_model("models/gemini-2.5-flash"),
            ("google".to_owned(), "gemini-2.5-flash".to_owned())
        );
        assert_eq!(
            probe::probe_creator_and_model("models/gemma-3-27b-it"),
            ("google".to_owned(), "gemma-3-27b-it".to_owned())
        );
        assert_eq!(
            probe::probe_creator_and_model("openai/gpt-5"),
            ("openai".to_owned(), "gpt-5".to_owned())
        );
    }

    #[test]
    fn template_compile_seeds_missing_media_models_but_skips_unknown_chat_models() {
        let template = json!({
            "key": "minimax",
            "name": "MiniMax",
            "brand": "minimax",
            "base_url": "https://api.minimax.io/v1",
            "offering_recipes": [
                {"model_id": "MiniMax-H3", "capabilities": ["video_gen"], "context_window": 128000, "pricing": {"name": "MiniMax H3"}},
                {"model_id": "MiniMax-M4", "capabilities": ["text"], "context_window": 1000000},
                {"model_id": "MiniMax-M3", "capabilities": ["text", "video"], "context_window": 1000000}
            ]
        });
        let current = json!({"models": [{
            "creator_id": "minimax",
            "model_id": "MiniMax-M3",
            "capabilities": ["text", "video"],
            "context_window": 1000000
        }]});
        let bundle =
            compile_template_bundle(template.as_object().unwrap(), &current, None).unwrap();
        let offerings = bundle["offerings"].as_array().unwrap();
        assert_eq!(offerings.len(), 2);
        assert!(offerings
            .iter()
            .any(|offering| offering["model"]["model_id"] == "MiniMax-H3"));
        let models = bundle["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["creator_id"], "minimax");
        assert_eq!(models[0]["model_id"], "MiniMax-H3");
        assert_eq!(models[0]["capabilities"], json!(["video_gen"]));
        assert_eq!(models[0]["display_name"], "MiniMax H3");
        assert_eq!(bundle["creators"][0]["creator_id"], "minimax");
        assert_eq!(bundle["creators"][0]["name"], "minimax");
    }

    struct StubRoutingStore {
        routing_row: Value,
    }

    impl ApiStoragePort for StubRoutingStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(self.routing_row.clone()),
                "provider.list" => Ok(json!([])),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(json!({}))
        }
    }

    async fn read_json_response(resp: Response<BoxBody>) -> (StatusCode, Value) {
        use http_body_util::BodyExt as _;
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    #[tokio::test]
    async fn migration_plan_strips_plaintext_secrets_and_accepts_empty_body() {
        let dir = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubRoutingStore {
            routing_row: Value::Null,
        }))
        .with_data_dir(dir.path().join("data"))
        .with_project_root(dir.path());
        let principal = crate::auth::local_admin_context();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        let secret_val = "sk-super-secret-migration-token-9876543210";
        let payload = json!({
            "server_config": {
                "providers": [{
                    "id": "acme",
                    "name": "Acme",
                    "base_url": "https://api.acme.example/v1",
                    "api_key": secret_val,
                    "models": [{ "model_id": "gpt-4o" }]
                }]
            }
        });
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/migration/plan",
            &headers,
            payload.to_string().as_bytes(),
            Some(&principal),
            "mig-plan-1",
        )
        .await
        .expect("route handled");
        let (status, body) = read_json_response(resp).await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        assert!(
            !body.to_string().contains(secret_val),
            "plaintext secret must never appear in migration_plan response"
        );
        let secrets = body["data"]["migration_plan"]["secrets"]
            .as_array()
            .expect("secrets array");
        assert_eq!(secrets.len(), 1);
        assert!(secrets[0].get("plaintext").is_none());
        assert!(secrets[0]["credential_id"].is_string());
        assert!(secrets[0]["secret_reference"].is_string());
        assert!(secrets[0]["key_hint"].is_string());

        // Empty body is also accepted (loads absent server_config.json as {}).
        let empty_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/migration/plan",
            &headers,
            b"{}",
            Some(&principal),
            "mig-plan-empty",
        )
        .await
        .expect("route handled");
        let (empty_status, empty_body) = read_json_response(empty_resp).await;
        assert_eq!(empty_status, StatusCode::OK, "body={empty_body}");
        assert_eq!(empty_body["data"]["migration_plan"]["ready"], true);
    }

    #[tokio::test]
    async fn probe_cells_start_validates_selection_targets_and_scope_codes() {
        let dir = tempfile::tempdir().unwrap();
        let routing_row = json!({
            "revision": 1,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 1,
                "creators": [{"creator_id": "acme", "name": "Acme"}],
                "models": [{
                    "creator_id": "acme",
                    "model_id": "alpha",
                    "display_name": "Alpha",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 1.0,
                }],
                "providers": [{"provider_id": "acme", "name": "Acme", "scope": "owner"}],
                "provider_accesses": [{
                    "provider_access_id": "pa_acme",
                    "provider_id": "acme",
                    "enabled": true,
                    "quota_policy": {},
                }],
                "connections": [{
                    "connection_id": "conn_acme",
                    "provider_access_id": "pa_acme",
                    "base_url": "http://127.0.0.1:9/v1",
                    "protocol": "openai",
                    "enabled": true,
                    "priority": 0,
                    "extra_headers": {},
                }],
                "credentials": [{
                    "credential_id": "cred_acme",
                    "provider_access_id": "pa_acme",
                    "kind": "local_identity",
                    "secret_reference": "",
                    "key_hint": "",
                    "enabled": true,
                    "authorization": { "connection_ids": ["conn_acme"], "models": [] },
                    "quota_policy": {},
                }],
                "offerings": [{
                    "offering_id": "off_acme",
                    "provider_access_id": "pa_acme",
                    "identity_state": "confirmed",
                    "model": { "creator_id": "acme", "model_id": "alpha" },
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                }],
                "deployments": [{
                    "deployment_id": "dep_acme",
                    "offering_id": "off_acme",
                    "connection_id": "conn_acme",
                    "wire_model_id": "alpha",
                    "identity_confidence": "high",
                    "probe_status": "unprobed",
                    "enabled": true,
                }],
            },
        });
        let routes = NativeRoutes::with_store(Arc::new(StubRoutingStore { routing_row }))
            .with_data_dir(dir.path().join("data"))
            .with_project_root(dir.path());
        let principal = crate::auth::local_admin_context();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        let cases = [
            (
                json!({ "credential_ids": ["cred_unknown"] }),
                "provider_probe_stale_selection",
            ),
            (
                json!({
                    "targets": [{
                        "offering_id": "off_missing",
                        "connection_id": "conn_acme",
                        "wire_model_id": "alpha",
                    }]
                }),
                "provider_probe_stale_selection",
            ),
            (
                json!({
                    "targets": [{
                        "offering_id": "off_acme",
                        "connection_id": "conn_acme",
                        "wire_model_id": "   ",
                    }]
                }),
                "provider_probe_invalid_target",
            ),
            (json!({ "targets": [] }), "provider_probe_empty_scope"),
            (
                json!({ "only": { "model_ids": ["does-not-exist"] } }),
                "provider_probe_empty_scope",
            ),
            (
                json!({ "only": { "key_idxs": [99] } }),
                "provider_probe_invalid_target",
            ),
        ];

        for (payload, expected_code) in cases {
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/v4/providers/acme/probe-cells/start",
                &headers,
                payload.to_string().as_bytes(),
                Some(&principal),
                "probe-val",
            )
            .await
            .expect("route handled");
            let (status, body) = read_json_response(resp).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "payload={payload} body={body}"
            );
            assert_eq!(body["code"], expected_code, "payload={payload} body={body}");
        }

        // CatPaw local-import returns consistent typed 400 in public core.
        for catpaw_path in [
            "/api/v4/providers/catpaw/local-import",
            "/api/v4/providers/catpaw/local-import/login",
        ] {
            let resp = handle(
                &routes,
                &Method::POST,
                catpaw_path,
                &headers,
                b"{}",
                Some(&principal),
                "catpaw-refuse",
            )
            .await
            .expect("route handled");
            let (status, body) = read_json_response(resp).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "path={catpaw_path} body={body}"
            );
            assert_eq!(body["code"], "catpaw_overlay_unavailable");
        }

        // Live probe registry reports running state even while disk cache has "running",
        // and removing the live entry restores interrupted-run reporting from disk.
        let owner = require_owner_id(Some(&principal)).unwrap();
        let cache_key = probe_cache_key(owner, "acme");
        let cache_path = probe_cache_path(&routes.config_dir(), &cache_key);
        let started_at = 1_700_000_000.0;
        let running_snap = json!({
            "probe_schema_version": PROBE_SCHEMA_VERSION,
            "provider_id": cache_key,
            "credential_ids": ["cred_acme"],
            "status": "running",
            "started_at": started_at,
            "finished_at": null,
            "total": 1,
            "done_count": 0,
            "attempts": 3,
            "cells": {},
            "error": null,
        });
        flush_probe_snapshot(cache_path, running_snap.clone())
            .await
            .unwrap();
        live_probe_set(cache_key.clone(), running_snap);

        let live_resp = crate::routes::providers::handle(
            &routes,
            &Method::GET,
            "/api/v4/providers/acme/probe-cells/status",
            &HeaderMap::new(),
            b"",
            Some(&principal),
            "probe-live-status",
        )
        .await
        .expect("status route handled");
        let (live_st, live_body) = read_json_response(live_resp).await;
        assert_eq!(live_st, StatusCode::OK, "body={live_body}");
        assert_eq!(live_body["data"]["status"], "running");

        live_probe_remove_if_started_at(&cache_key, started_at);
        let stale_resp = crate::routes::providers::handle(
            &routes,
            &Method::GET,
            "/api/v4/providers/acme/probe-cells/status",
            &HeaderMap::new(),
            b"",
            Some(&principal),
            "probe-stale-status",
        )
        .await
        .expect("status route handled");
        let (stale_st, stale_body) = read_json_response(stale_resp).await;
        assert_eq!(stale_st, StatusCode::OK, "body={stale_body}");
        assert_eq!(stale_body["data"]["status"], "error");
    }
}
