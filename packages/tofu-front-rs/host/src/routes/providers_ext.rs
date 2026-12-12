//! Native Rust handlers for remaining provider & model-routing endpoints
//! (mirrors `routes/api_v1/providers.py`):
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

use crate::auth::AuthContext;
use crate::routes::fernet::{mark_model_routing_secrets_changed, open_bound_secret};
use crate::routes::http_client::{request_bytes, ResolvedProviderTarget};
use crate::routes::llm_live::{build_upstream_chat_request, extract_completion_parts};
use crate::routes::providers::{
    align_probe_snapshot, live_probe_get, live_probe_remove_if_started_at, live_probe_set,
    live_probe_update_if_started_at, normalize_probe_snapshot, probe_cache_key, probe_cache_path,
    stage_model_routing_secret, MAX_MODEL_ROUTING_SECRET_BYTES, MODEL_ROUTING_SECRET_PURPOSE,
    PROBE_SCHEMA_VERSION,
};
use crate::routes::{
    is_strict_int, now_seconds, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, tenant_id_str, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, ApiStoragePort,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;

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

fn is_valid_routing_identifier(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 256 && !value.chars().any(|c| (c as u32) < 32)
}

fn extract_string_headers(obj: &Map<String, Value>, field: &str) -> Vec<(String, String)> {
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

fn merge_header_pairs(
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

struct DecryptedCredential {
    api_key: String,
    oauth: String,
    extra_headers: Vec<(String, String)>,
}

async fn decrypt_credential_secret_from_store(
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
        tokio::task::spawn_blocking(move || store.query("model_routing.secret.get", &payload))
            .await
            .map_err(|e| format!("secret query task failed: {e}"))?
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
    let plaintext = tokio::task::spawn_blocking(move || {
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

fn price_names_from_pricing_rows(rows: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (model_id, row) in rows {
        if let Some(name) = row
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(
                tofu_model_routing::display_names::spelling_key(model_id),
                Value::String(name.to_owned()),
            );
        }
    }
    out
}

fn redact_migration_plan(plan: &Value) -> Value {
    let contract_version = plan
        .get("contract_version")
        .and_then(Value::as_str)
        .unwrap_or("tofu.model-routing/v2");
    let source_digest = plan
        .get("source_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let issues = plan
        .get("issues")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_blocking = issues
        .iter()
        .any(|issue| issue.get("severity").and_then(Value::as_str) == Some("error"));
    let doc = plan.get("document").cloned().unwrap_or_else(|| json!({}));
    let mut entity_counts = Map::new();
    for collection in [
        "creators",
        "models",
        "providers",
        "provider_accesses",
        "connections",
        "credentials",
        "offerings",
        "deployments",
    ] {
        let count = doc
            .get(collection)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        entity_counts.insert(collection.to_owned(), Value::from(count as i64));
    }
    let public_secrets: Vec<Value> = plan
        .get("secrets")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .map(|row| {
                    json!({
                        "credential_id": row
                            .get("credential_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        "secret_reference": row
                            .get("secret_reference")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        "key_hint": row
                            .get("key_hint")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "contract_version": contract_version,
        "source_digest": source_digest,
        "entity_counts": Value::Object(entity_counts),
        "secrets": public_secrets,
        "issues": issues,
        "ready": !has_blocking,
        "document": doc,
    })
}

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
async fn load_legacy_migration_sources(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    parsed: &Map<String, Value>,
) -> Result<(Value, Vec<Value>), Response<BoxBody>> {
    let server_config = match parsed.get("server_config") {
        Some(val) if !val.is_null() => {
            if !val.is_object() {
                return Err(v4_bad_request(
                    method,
                    "server_config must be a JSON object",
                    path,
                    request_id,
                ));
            }
            val.clone()
        }
        _ => {
            let sc_path = routes.config_dir().join("server_config.json");
            tokio::task::spawn_blocking(move || {
                std::fs::read_to_string(&sc_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}))
            })
            .await
            .unwrap_or_else(|_| json!({}))
        }
    };

    let byo_providers = match parsed.get("byo_providers") {
        Some(val) if !val.is_null() => {
            let Some(arr) = val.as_array() else {
                return Err(v4_bad_request(
                    method,
                    "byo_providers must be an array",
                    path,
                    request_id,
                ));
            };
            arr.clone()
        }
        _ => {
            let mut boundary = Map::new();
            boundary.insert("owner_user_id".to_owned(), Value::from(owner));
            boundary.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
            match routes.query("provider.list", boundary).await {
                Ok(Value::Array(rows)) => {
                    let mut hydrated = Vec::with_capacity(rows.len());
                    for row in rows {
                        let Some(mut obj) = row.as_object().cloned() else {
                            continue;
                        };
                        if let Some(pid) = obj
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                        {
                            let mut get_payload = Map::new();
                            get_payload.insert("owner_user_id".to_owned(), Value::from(owner));
                            get_payload.insert(
                                "tenant_id".to_owned(),
                                Value::String(tenant_id.to_owned()),
                            );
                            get_payload
                                .insert("provider_id".to_owned(), Value::String(pid.clone()));
                            if let Ok(Value::Object(detail)) =
                                routes.query("provider.get", get_payload).await
                            {
                                let ct = detail
                                    .get("api_key_ciphertext")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim()
                                    .to_owned();
                                if !ct.is_empty() {
                                    let config_dir = routes.config_dir();
                                    let opened = tokio::task::spawn_blocking(move || {
                                        open_bound_secret(
                                            &config_dir,
                                            &ct,
                                            "byo-provider",
                                            owner,
                                            &pid,
                                        )
                                        .or_else(|_| {
                                            open_bound_secret(
                                                &config_dir,
                                                &ct,
                                                "provider-api-key",
                                                owner,
                                                &pid,
                                            )
                                        })
                                    })
                                    .await;
                                    if let Ok(Ok(api_key)) = opened {
                                        if !api_key.trim().is_empty() {
                                            obj.insert(
                                                "api_key".to_owned(),
                                                Value::String(api_key),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        obj.remove("api_key_ciphertext");
                        hydrated.push(Value::Object(obj));
                    }
                    hydrated
                }
                Ok(_) => Vec::new(),
                Err(err)
                    if matches!(
                        err.code.as_str(),
                        "unknown_operation" | "unsupported_operation" | "database_not_found"
                    ) =>
                {
                    Vec::new()
                }
                Err(err) => {
                    return Err(v4_storage_problem(method, &err, path, request_id, false));
                }
            }
        }
    };

    Ok((server_config, byo_providers))
}

#[allow(clippy::too_many_arguments)]
async fn handle_migration_plan(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let (server_config, byo_providers) = match load_legacy_migration_sources(
        routes, method, path, request_id, owner, tenant_id, &parsed,
    )
    .await
    {
        Ok(sources) => sources,
        Err(response) => return response,
    };
    let (_, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let official_directory = current_document
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let price_names = price_names_from_pricing_rows(&inputs.official_pricing_rows);
    let plan = match tofu_model_routing::migration::plan_legacy_migration(
        &server_config,
        &byo_providers,
        &official_directory,
        &price_names,
        &inputs.defaults,
        &[],
    ) {
        Ok(plan) => plan,
        Err(error) => return routing_error_response(method, path, request_id, error),
    };
    let public_plan = redact_migration_plan(&plan);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "migration_plan": public_plan }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_migration_commit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let explicit_expected = match parsed.get("expected_revision") {
        None | Some(Value::Null) => None,
        Some(val) => match is_strict_int(val).filter(|v| *v >= 0) {
            Some(rev) => Some(rev),
            None => {
                return v4_bad_request(
                    method,
                    "$.expected_revision: must be a non-negative integer",
                    path,
                    request_id,
                )
            }
        },
    };
    let (current_revision, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let expected_revision = explicit_expected.unwrap_or(current_revision);
    if current_revision != expected_revision {
        return v4_conflict(
            method,
            "model-routing aggregate changed concurrently",
            path,
            request_id,
        );
    }
    let (server_config, byo_providers) = match load_legacy_migration_sources(
        routes, method, path, request_id, owner, tenant_id, &parsed,
    )
    .await
    {
        Ok(sources) => sources,
        Err(response) => return response,
    };
    let official_directory = current_document
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let price_names = price_names_from_pricing_rows(&inputs.official_pricing_rows);
    let plan = match tofu_model_routing::migration::plan_legacy_migration(
        &server_config,
        &byo_providers,
        &official_directory,
        &price_names,
        &inputs.defaults,
        &[],
    ) {
        Ok(plan) => plan,
        Err(error) => return routing_error_response(method, path, request_id, error),
    };
    let has_blocking_issues = plan
        .get("issues")
        .and_then(Value::as_array)
        .is_some_and(|issues| {
            issues
                .iter()
                .any(|issue| issue.get("severity").and_then(Value::as_str) == Some("error"))
        });
    let mut candidate = plan.get("document").cloned().unwrap_or_else(|| json!({}));
    if has_blocking_issues {
        if let Err(error) = tofu_model_routing::migration::validate_migration_plan(
            &candidate,
            true,
            &[],
            &[],
            &inputs.defaults,
            &[],
            now_seconds(),
        ) {
            return routing_error_response(method, path, request_id, error);
        }
    }

    let mut staged_refs: Vec<String> = Vec::new();
    let mut cred_remap: HashMap<String, (String, String)> = HashMap::new();
    let mut ref_remap: HashMap<String, (String, String)> = HashMap::new();
    if let Some(pending_secrets) = plan.get("secrets").and_then(Value::as_array) {
        for row in pending_secrets {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let credential_id = obj
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let old_ref = obj
                .get("secret_reference")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let plaintext = obj
                .get("plaintext")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let planned_hint = obj
                .get("key_hint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if plaintext.is_empty() || plaintext.len() > MAX_MODEL_ROUTING_SECRET_BYTES {
                delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
                return v4_bad_request(
                    method,
                    "migration credential secret must be a non-empty string within 8192 bytes",
                    path,
                    request_id,
                );
            }
            match stage_model_routing_secret(
                routes, owner, tenant_id, plaintext, method, path, request_id,
            )
            .await
            {
                Ok(staged) => {
                    let hint = if !staged.key_hint.is_empty() {
                        staged.key_hint
                    } else {
                        planned_hint
                    };
                    staged_refs.push(staged.reference.clone());
                    if !credential_id.is_empty() {
                        cred_remap.insert(credential_id, (staged.reference.clone(), hint.clone()));
                    }
                    if !old_ref.is_empty() {
                        ref_remap.insert(old_ref, (staged.reference, hint));
                    }
                }
                Err(response) => {
                    delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
                    return response;
                }
            }
        }
    }

    if let Some(creds) = candidate
        .as_object_mut()
        .and_then(|doc| doc.get_mut("credentials"))
        .and_then(Value::as_array_mut)
    {
        for cred in creds.iter_mut() {
            let Some(cobj) = cred.as_object_mut() else {
                continue;
            };
            let cid = cobj
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let old_ref = cobj
                .get("secret_reference")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some((new_ref, hint)) = cred_remap.get(&cid).or_else(|| ref_remap.get(&old_ref))
            {
                cobj.insert(
                    "secret_reference".to_owned(),
                    Value::String(new_ref.clone()),
                );
                cobj.insert("key_hint".to_owned(), Value::String(hint.clone()));
            }
        }
    }

    let existing_secret_refs: Vec<String> = current_document
        .get("credentials")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.get("secret_reference")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    if let Err(error) = tofu_model_routing::migration::validate_migration_plan(
        &candidate,
        has_blocking_issues,
        &staged_refs,
        &existing_secret_refs,
        &inputs.defaults,
        &[],
        now_seconds(),
    ) {
        delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
        return routing_error_response(method, path, request_id, error);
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
        Err(response) => {
            delete_secret_refs(routes, owner, tenant_id, &staged_refs).await;
            return response;
        }
    };

    let committed_value = Value::Object(committed_document.clone());
    let reclaim = unreferenced_secrets(&committed_value, &existing_secret_refs);
    delete_secret_refs(routes, owner, tenant_id, &reclaim).await;

    if !staged_refs.is_empty() {
        let stamp_dir = routes.config_dir();
        let _ = tokio::task::spawn_blocking(move || {
            mark_model_routing_secrets_changed(&stamp_dir, owner);
        })
        .await;
    }
    routes.notify_model_routing_changed(owner);

    let (public_doc, _) =
        crate::routes::model_routing::project_model_routing_document(routes, &committed_document);
    let receipt_id = format!("mig_{}", random_hex(8).unwrap_or_else(|_| "0".to_owned()));
    let source_digest = plan
        .get("source_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let migrated_at = now_seconds();

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "model_routing": Value::Object(public_doc),
            "revision": committed_revision,
            "migration_receipt": {
                "receipt_id": receipt_id,
                "source_digest": source_digest,
                "migrated_at": migrated_at,
            },
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_listed_models_import(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    provider_id: &str,
) -> Response<BoxBody> {
    if let Err(msg) = parse_json_body(body, headers, false, false, None) {
        return v4_bad_request(method, &msg, path, request_id);
    }
    let (current_revision, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let Some(doc_obj) = current_document.as_object() else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };
    let provider_found = doc_obj
        .get("providers")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .any(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        });
    let access_id = doc_obj
        .get("provider_accesses")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        })
        .and_then(|a| a.get("provider_access_id").and_then(Value::as_str))
        .map(str::to_owned);
    let (true, Some(access_id)) = (provider_found, access_id) else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };

    let mut enabled_conns: Vec<&Map<String, Value>> = doc_obj
        .get("connections")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                        && c.get("enabled").and_then(Value::as_bool) != Some(false)
                })
                .collect()
        })
        .unwrap_or_default();
    enabled_conns.sort_by_key(|c| c.get("priority").and_then(Value::as_i64).unwrap_or(100));
    let Some(primary_conn) = enabled_conns.into_iter().find(|c| {
        c.get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| url::Url::parse(raw).ok())
            .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
    }) else {
        return v4_bad_request(
            method,
            "Provider has no usable HTTP(S) connection base_url",
            path,
            request_id,
        );
    };
    let connection_id = primary_conn
        .get("connection_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let base_url = primary_conn
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_owned();
    let protocol = primary_conn
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai")
        .trim()
        .to_ascii_lowercase();
    let conn_headers = extract_string_headers(primary_conn, "extra_headers");

    let first_cred = doc_obj
        .get("credentials")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter().filter_map(Value::as_object).find(|c| {
                c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                    && c.get("enabled").and_then(Value::as_bool) != Some(false)
            })
        });
    let decrypted = if let Some(cred) = first_cred {
        let kind = cred
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("api_key")
            .to_owned();
        let secret_ref = cred
            .get("secret_reference")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if secret_ref.is_empty() || secret_ref.starts_with("oauth_") || kind == "local_identity" {
            DecryptedCredential {
                api_key: String::new(),
                oauth: String::new(),
                extra_headers: Vec::new(),
            }
        } else {
            match decrypt_credential_secret_from_store(
                routes.store_arc(),
                routes.config_dir(),
                owner,
                tenant_id.to_owned(),
                kind,
                secret_ref,
            )
            .await
            {
                Ok(val) => val,
                Err(detail) => {
                    return v4_bad_request(
                        method,
                        &format!("Could not resolve provider credential: {detail}"),
                        path,
                        request_id,
                    )
                }
            }
        }
    } else {
        DecryptedCredential {
            api_key: String::new(),
            oauth: String::new(),
            extra_headers: Vec::new(),
        }
    };

    let models_url = format!("{base_url}/models");
    let base_headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    let merged_conn = merge_header_pairs(&base_headers, &conn_headers);
    let mut req_headers = merge_header_pairs(&merged_conn, &decrypted.extra_headers);
    if !decrypted.api_key.is_empty() {
        if protocol == "anthropic" {
            if !req_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
            {
                req_headers.push(("x-api-key".to_owned(), decrypted.api_key.clone()));
            }
            if !req_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
            {
                req_headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
            }
        } else if !req_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
            req_headers.push((
                "Authorization".to_owned(),
                format!("Bearer {}", decrypted.api_key),
            ));
        }
    }

    let response = match request_bytes(
        "GET",
        &models_url,
        &req_headers,
        None,
        20,
        true,
        4 * 1024 * 1024,
    )
    .await
    {
        Ok(resp) => resp,
        Err(error) => {
            return v4_bad_request(
                method,
                &format!("listed models fetch failed: {}", error.detail),
                path,
                request_id,
            )
        }
    };
    if !(200..300).contains(&response.status) {
        return v4_bad_request(
            method,
            &format!("listed models endpoint returned HTTP {}", response.status),
            path,
            request_id,
        );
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
        let Some(raw) = raw
            .map(str::trim)
            .filter(|value| is_valid_routing_identifier(value))
        else {
            continue;
        };
        if !model_ids.iter().any(|existing| existing == raw) {
            model_ids.push(raw.to_owned());
        }
    }
    let listed_model_count = model_ids.len();

    let access_offering_ids: HashSet<&str> = doc_obj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|o| {
                    o.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|o| o.get("offering_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let access_connection_ids: HashSet<&str> = doc_obj
        .get("connections")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|c| c.get("connection_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut existing_wires: HashSet<String> = doc_obj
        .get("deployments")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|d| {
                    d.get("offering_id")
                        .and_then(Value::as_str)
                        .is_some_and(|oid| access_offering_ids.contains(oid))
                        || d.get("connection_id")
                            .and_then(Value::as_str)
                            .is_some_and(|cid| access_connection_ids.contains(cid))
                })
                .filter_map(|d| {
                    d.get("wire_model_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut known_by_pair: HashMap<(String, String), &Map<String, Value>> = HashMap::new();
    let mut known_by_model: HashMap<&str, &Map<String, Value>> = HashMap::new();
    if let Some(models) = doc_obj.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let (Some(cid), Some(mid)) = (
                model.get("creator_id").and_then(Value::as_str),
                model.get("model_id").and_then(Value::as_str),
            ) {
                known_by_pair.insert((cid.to_owned(), mid.to_owned()), model);
                known_by_model.entry(mid).or_insert(model);
            }
        }
    }

    // A listed wire id that matches a maintained media fact registers with
    // that fact's kind and canonical Creator/Model identity instead of the
    // chat-shaped custom/text fallback below.
    let media_facts = crate::routes::model_routing::projection_inputs(routes).media_facts;
    // Index facts once by canonical model key; the per-wire lookup below then
    // only filters the few creator-compatible rows instead of re-running the
    // canonicalization (regexes) for every fact on every listed model.
    let mut media_facts_by_key: HashMap<String, Vec<(String, String, Vec<String>)>> =
        HashMap::new();
    for ((creator, model), facts) in &media_facts {
        let caps: Vec<String> = match facts.get("kind").and_then(Value::as_str) {
            Some("video_generation") => vec!["video_gen".to_owned()],
            Some("image_generation") => vec!["image_gen".to_owned()],
            Some("audio_generation") => vec!["audio_gen".to_owned()],
            Some("speech_synthesis") => vec!["tts".to_owned()],
            Some("speech_recognition") => vec!["transcription".to_owned()],
            Some("embedding") => vec!["embedding".to_owned()],
            Some("reranking") => vec!["reranking".to_owned()],
            _ => continue,
        };
        media_facts_by_key
            .entry(tofu_model_routing::creator_identity::canonical_key(model))
            .or_default()
            .push((creator.clone(), model.clone(), caps));
    }
    let mut incoming_creators: Vec<Value> = Vec::new();
    let mut incoming_models: Vec<Value> = Vec::new();
    let mut new_offerings: Vec<Value> = Vec::new();
    let mut new_deployments: Vec<Value> = Vec::new();
    let mut imported_model_refs: Vec<(String, String)> = Vec::new();

    for raw_model_id in &model_ids {
        if existing_wires.contains(raw_model_id.as_str()) {
            continue;
        }
        let (inferred_creator, inferred_model) = probe_creator_and_model(raw_model_id);
        if !is_valid_routing_identifier(&inferred_creator)
            || !is_valid_routing_identifier(&inferred_model)
        {
            continue;
        }
        let existing_model = known_by_pair
            .get(&(inferred_creator.clone(), inferred_model.clone()))
            .copied()
            .or_else(|| known_by_model.get(inferred_model.as_str()).copied())
            .or_else(|| known_by_model.get(raw_model_id.as_str()).copied());
        let (creator_id, model_id, capabilities, context_window) = match existing_model {
            Some(row) => {
                let cid = row
                    .get("creator_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&inferred_creator)
                    .to_owned();
                let mid = row
                    .get("model_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&inferred_model)
                    .to_owned();
                let caps = row
                    .get("capabilities")
                    .cloned()
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    .unwrap_or_else(|| json!(["text"]));
                let ctx = row
                    .get("context_window")
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0)
                    .unwrap_or(128_000);
                (cid, mid, caps, ctx)
            }
            None => {
                let (creator_id, model_id, caps) = match media_fact_for(
                    &media_facts_by_key,
                    raw_model_id,
                    &inferred_creator,
                    &inferred_model,
                ) {
                    Some((creator, model, caps)) => (creator, model, caps),
                    None => (
                        inferred_creator.clone(),
                        inferred_model.clone(),
                        vec!["text".to_owned()],
                    ),
                };
                let caps_value =
                    Value::Array(caps.iter().map(|cap| Value::String(cap.clone())).collect());
                incoming_creators.push(json!({
                    "creator_id": creator_id,
                    "name": creator_id,
                }));
                incoming_models.push(json!({
                    "creator_id": creator_id,
                    "model_id": model_id,
                    "display_name": model_id,
                    "capabilities": caps_value.clone(),
                    "context_window": 128_000,
                    "quality_rank": 0.5,
                }));
                (creator_id, model_id, caps_value, 128_000)
            }
        };

        let offering_id = format!(
            "off_{}",
            random_hex(8).unwrap_or_else(|_| "import".to_owned())
        );
        let deployment_id = format!(
            "dep_{}",
            random_hex(8).unwrap_or_else(|_| "import".to_owned())
        );
        new_offerings.push(json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "model": { "creator_id": creator_id, "model_id": model_id },
            "capabilities": capabilities,
            "context_window": context_window,
            "identity_state": "confirmed",
            "enabled": true,
        }));
        new_deployments.push(json!({
            "deployment_id": deployment_id,
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": raw_model_id,
            "identity_confidence": "high",
            "probe_status": "unprobed",
            "enabled": true,
        }));
        imported_model_refs.push((creator_id, model_id));
        existing_wires.insert(raw_model_id.clone());
    }

    let added_model_count = new_deployments.len();
    if added_model_count == 0 {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "provider_id": provider_id,
                "listed_model_count": listed_model_count,
                "added_model_count": 0,
                "revision": current_revision,
            }),
            request_id,
        );
    }

    let mut candidate = current_document.clone();
    if let Err(error) = tofu_model_routing::catalog::merge_missing_catalog_entities(
        &mut candidate,
        &json!({
            "creators": incoming_creators,
            "models": incoming_models,
        }),
    ) {
        return routing_error_response(method, path, request_id, error);
    }
    if let Some(obj) = candidate.as_object_mut() {
        if let Some(arr) = obj
            .entry("offerings".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
        {
            arr.extend(new_offerings);
        }
        if let Some(arr) = obj
            .entry("deployments".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
        {
            arr.extend(new_deployments);
        }
        // Grant newly imported models on this provider's enabled credentials
        // (respecting explicit owner revocations) so imported models are
        // immediately callable without manual matrix toggling.
        let mut revoked: HashSet<(String, String, String)> = HashSet::new();
        if let Some(revs) = obj.get("revocation_history").and_then(Value::as_array) {
            for r in revs.iter().filter_map(Value::as_object) {
                if r.get("model_revoked").and_then(Value::as_bool) == Some(true) {
                    if let (Some(cid), Some(cr), Some(mid)) = (
                        r.get("credential_id").and_then(Value::as_str),
                        r.get("creator_id").and_then(Value::as_str),
                        r.get("model_id").and_then(Value::as_str),
                    ) {
                        revoked.insert((cid.to_owned(), cr.to_owned(), mid.to_owned()));
                    }
                }
            }
        }
        if let Some(creds) = obj.get_mut("credentials").and_then(Value::as_array_mut) {
            for cred in creds.iter_mut().filter_map(Value::as_object_mut) {
                if cred.get("provider_access_id").and_then(Value::as_str)
                    != Some(access_id.as_str())
                    || cred.get("enabled").and_then(Value::as_bool) != Some(true)
                {
                    continue;
                }
                let cred_id = cred
                    .get("credential_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let Some(models_arr) = cred
                    .get_mut("authorization")
                    .and_then(Value::as_object_mut)
                    .and_then(|a| a.get_mut("models"))
                    .and_then(Value::as_array_mut)
                else {
                    continue;
                };
                for (cr, mid) in &imported_model_refs {
                    if revoked.contains(&(cred_id.clone(), cr.clone(), mid.clone())) {
                        continue;
                    }
                    let already = models_arr.iter().filter_map(Value::as_object).any(|g| {
                        g.get("creator_id").and_then(Value::as_str) == Some(cr.as_str())
                            && g.get("model_id").and_then(Value::as_str) == Some(mid.as_str())
                    });
                    if !already {
                        models_arr.push(json!({"creator_id": cr, "model_id": mid}));
                    }
                }
            }
        }
    }

    let (committed_revision, _) = match commit_candidate_document(
        routes,
        method,
        path,
        request_id,
        owner,
        tenant_id,
        current_revision,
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
    routes.notify_model_routing_changed(owner);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "provider_id": provider_id,
            "listed_model_count": listed_model_count,
            "added_model_count": added_model_count,
            "revision": committed_revision,
        }),
        request_id,
    )
}

#[derive(Clone)]
struct ResolvedProbeTarget {
    wire_model_id: String,
    root_model_id: String,
    base_url: String,
    protocol: String,
    extra_headers: Vec<(String, String)>,
}

#[derive(Clone)]
struct ProbeCredentialSpec {
    credential_id: String,
    kind: String,
    secret_reference: String,
}

fn probe_validation_error(
    method: &Method,
    path: &str,
    request_id: &str,
    code: &str,
    detail: &str,
) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::BAD_REQUEST,
        code,
        detail,
        path,
        request_id,
    )
}

fn root_model_id_for_offering(offering: &Map<String, Value>, fallback_wire: &str) -> String {
    offering
        .get("model")
        .and_then(Value::as_object)
        .and_then(|m| m.get("model_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            offering
                .get("pending_model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(fallback_wire)
        .to_owned()
}

async fn flush_probe_snapshot(cache_path: PathBuf, snapshot: Value) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        update_json_file_atomic(&cache_path, json!({}), false, |_| {
            Ok::<_, ()>((Some(snapshot), ()))
        })
        .map_err(|err| format!("{err:?}"))
    })
    .await
    .map_err(|err| format!("probe snapshot task failed: {err}"))?
}

async fn run_probe_cell(
    provider_id: &str,
    key_idx: usize,
    credential_id: &str,
    decrypted: Result<&DecryptedCredential, &str>,
    target: &ResolvedProbeTarget,
    timeout_secs: u64,
    attempts: u32,
) -> Map<String, Value> {
    let mut cell = Map::new();
    cell.insert("key_idx".to_owned(), Value::from(key_idx as i64));
    cell.insert(
        "credential_id".to_owned(),
        Value::String(credential_id.to_owned()),
    );
    cell.insert(
        "model_id".to_owned(),
        Value::String(target.wire_model_id.clone()),
    );
    cell.insert(
        "root_model_id".to_owned(),
        Value::String(target.root_model_id.clone()),
    );
    cell.insert("probe_surface".to_owned(), Value::String("chat".to_owned()));

    let cred = match decrypted {
        Ok(c) => c,
        Err(reason) => {
            let status = if reason.contains("oauth") {
                "not_logged_in"
            } else {
                "auth_error"
            };
            cell.insert("status".to_owned(), Value::String(status.to_owned()));
            cell.insert("detail".to_owned(), Value::String(reason.to_owned()));
            cell.insert(
                "recommend_disable".to_owned(),
                Value::Bool(status == "auth_error"),
            );
            return cell;
        }
    };

    let merged_headers = merge_header_pairs(&target.extra_headers, &cred.extra_headers);
    let api_key = if !cred.api_key.is_empty() {
        cred.api_key.clone()
    } else {
        cred.oauth.clone()
    };
    let resolved = ResolvedProviderTarget {
        model_id: target.root_model_id.clone(),
        wire_model: target.wire_model_id.clone(),
        provider_id: provider_id.to_owned(),
        base_url: target.base_url.clone(),
        protocol: target.protocol.clone(),
        api_key,
        extra_headers: merged_headers,
        paid_chat: None,
    };
    let messages = vec![json!({ "role": "user", "content": "Reply with OK" })];
    let (probe_url, probe_headers, probe_body) =
        build_upstream_chat_request(&resolved, &messages, None, false, Some(0.0), Some(8), None);

    let mut final_status = "error";
    let mut final_detail = String::new();
    let mut final_http: Option<i64> = None;
    let mut final_proof: Option<&'static str> = None;
    let mut recommend_disable = true;

    for attempt in 1..=attempts {
        match request_bytes(
            "POST",
            &probe_url,
            &probe_headers,
            Some(probe_body.clone()),
            timeout_secs,
            false,
            256 * 1024,
        )
        .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                final_http = Some(i64::from(resp.status));
                let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                if parsed.get("error").is_some_and(|e| !e.is_null()) {
                    final_status = "error";
                    final_detail = format!("HTTP {} — upstream error payload", resp.status);
                    recommend_disable = true;
                    break;
                }
                let (text, _, _) = extract_completion_parts(&target.protocol, &parsed);
                let has_reasoning = parsed
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("reasoning_content"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if !text.trim().is_empty() || has_reasoning {
                    final_status = "ok";
                    final_detail = "OK".to_owned();
                    final_proof = Some("generated_text");
                    recommend_disable = false;
                } else {
                    final_status = "error";
                    final_detail =
                        format!("HTTP {} — provider returned no generated text", resp.status);
                    recommend_disable = true;
                }
                break;
            }
            Ok(resp) if matches!(resp.status, 401 | 403) => {
                final_http = Some(i64::from(resp.status));
                final_status = "auth_error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Ok(resp) if resp.status == 404 => {
                final_http = Some(404);
                final_status = "not_found";
                final_detail = "HTTP 404".to_owned();
                recommend_disable = true;
                break;
            }
            Ok(resp) if matches!(resp.status, 400 | 422) => {
                final_http = Some(i64::from(resp.status));
                final_status = "bad_request";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Ok(resp) if resp.status == 429 => {
                final_http = Some(429);
                final_status = "rate_limited";
                final_detail = "HTTP 429".to_owned();
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Ok(resp) if (500..=599).contains(&resp.status) => {
                final_http = Some(i64::from(resp.status));
                final_status = "error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Ok(resp) => {
                final_http = Some(i64::from(resp.status));
                final_status = "error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Err(err) if err.timed_out => {
                final_http = None;
                final_status = "timeout";
                final_detail = err.detail;
                recommend_disable = false;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Err(err) => {
                final_http = None;
                final_status = "error";
                final_detail = err.detail;
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
        }
    }

    cell.insert("status".to_owned(), Value::String(final_status.to_owned()));
    cell.insert("detail".to_owned(), Value::String(final_detail));
    cell.insert(
        "recommend_disable".to_owned(),
        Value::Bool(recommend_disable),
    );
    if let Some(code) = final_http {
        cell.insert("http_status".to_owned(), Value::from(code));
    }
    if let Some(proof) = final_proof {
        cell.insert("proof".to_owned(), Value::String(proof.to_owned()));
    }
    cell
}

#[allow(clippy::too_many_arguments)]
async fn handle_probe_cells_start(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    provider_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let attempts: u32 = match parsed.get("attempts") {
        None | Some(Value::Null) => 3,
        Some(val) => match is_strict_int(val).filter(|v| (1..=5).contains(v)) {
            Some(v) => v as u32,
            None => {
                return v4_bad_request(
                    method,
                    "attempts must be an integer between 1 and 5",
                    path,
                    request_id,
                )
            }
        },
    };
    let timeout_secs: u64 = match parsed.get("timeout") {
        None | Some(Value::Null) => 20,
        Some(val) if val.is_boolean() => {
            return v4_bad_request(
                method,
                "timeout must be a positive number up to 120 seconds",
                path,
                request_id,
            )
        }
        Some(val) => match val
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 120.0)
        {
            Some(v) => v.ceil().clamp(1.0, 120.0) as u64,
            None => {
                return v4_bad_request(
                    method,
                    "timeout must be a positive number up to 120 seconds",
                    path,
                    request_id,
                )
            }
        },
    };
    let force: bool = match parsed.get("force") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return v4_bad_request(method, "force must be a boolean", path, request_id),
    };

    let (_, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let Some(doc_obj) = current_document.as_object() else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };
    let provider_found = doc_obj
        .get("providers")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .any(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        });
    let access_id = doc_obj
        .get("provider_accesses")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        })
        .and_then(|a| a.get("provider_access_id").and_then(Value::as_str))
        .map(str::to_owned);
    let (true, Some(access_id)) = (provider_found, access_id) else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };

    let saved_offerings: HashMap<&str, &Map<String, Value>> = doc_obj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|o| {
                    o.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|o| Some((o.get("offering_id")?.as_str()?, o)))
                .collect()
        })
        .unwrap_or_default();
    let saved_connections: HashMap<&str, &Map<String, Value>> = doc_obj
        .get("connections")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|c| Some((c.get("connection_id")?.as_str()?, c)))
                .collect()
        })
        .unwrap_or_default();
    let saved_creds_ordered: Vec<&Map<String, Value>> = doc_obj
        .get("credentials")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .collect()
        })
        .unwrap_or_default();
    let saved_creds_map: HashMap<&str, &Map<String, Value>> = saved_creds_ordered
        .iter()
        .filter_map(|c| Some((c.get("credential_id")?.as_str()?, *c)))
        .collect();

    let selected_creds: Vec<ProbeCredentialSpec> = match parsed.get("credential_ids") {
        Some(val) if !val.is_null() => {
            let Some(arr) = val.as_array() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "credential_ids must be an array of strings",
                );
            };
            if arr.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "credential_ids cannot be empty",
                );
            }
            if arr.len() > 128 {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "credential_ids exceeds the maximum of 128 entries",
                );
            }
            let mut seen = HashSet::new();
            let mut specs = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(cid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "each credential_id must be a non-empty string",
                    );
                };
                if !seen.insert(cid.to_owned()) {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "credential_ids must not contain duplicates",
                    );
                }
                let Some(cred_obj) = saved_creds_map.get(cid) else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_stale_selection",
                        "credential selection no longer matches the saved provider access",
                    );
                };
                specs.push(ProbeCredentialSpec {
                    credential_id: cid.to_owned(),
                    kind: cred_obj
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("api_key")
                        .to_owned(),
                    secret_reference: cred_obj
                        .get("secret_reference")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                });
            }
            specs
        }
        _ => {
            let specs: Vec<ProbeCredentialSpec> = saved_creds_ordered
                .iter()
                .filter_map(|c| {
                    let cid = c.get("credential_id")?.as_str()?.trim();
                    (!cid.is_empty()).then(|| ProbeCredentialSpec {
                        credential_id: cid.to_owned(),
                        kind: c
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("api_key")
                            .to_owned(),
                        secret_reference: c
                            .get("secret_reference")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned(),
                    })
                })
                .collect();
            if specs.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "provider has no saved credentials to probe",
                );
            }
            specs
        }
    };
    let credential_ids: Vec<String> = selected_creds
        .iter()
        .map(|c| c.credential_id.clone())
        .collect();

    let build_target = |offering_id: &str,
                        connection_id: &str,
                        wire_model_id: &str|
     -> Result<ResolvedProbeTarget, (&'static str, &'static str)> {
        if !is_valid_routing_identifier(wire_model_id) {
            return Err((
                "provider_probe_invalid_target",
                "target wire_model_id must be a non-empty printable string",
            ));
        }
        let Some(offering) = saved_offerings.get(offering_id) else {
            return Err((
                "provider_probe_stale_selection",
                "target offering_id no longer matches the saved provider access",
            ));
        };
        let Some(conn) = saved_connections.get(connection_id) else {
            return Err((
                "provider_probe_stale_selection",
                "target connection_id no longer matches the saved provider access",
            ));
        };
        let base_url = conn
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .trim_end_matches('/')
            .to_owned();
        if url::Url::parse(&base_url)
            .ok()
            .is_none_or(|u| !matches!(u.scheme(), "http" | "https"))
        {
            return Err((
                "provider_probe_invalid_target",
                "target connection does not have a usable http(s) base_url",
            ));
        }
        let protocol = conn
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("openai")
            .trim()
            .to_ascii_lowercase();
        let extra_headers = extract_string_headers(conn, "extra_headers");
        Ok(ResolvedProbeTarget {
            wire_model_id: wire_model_id.to_owned(),
            root_model_id: root_model_id_for_offering(offering, wire_model_id),
            base_url,
            protocol,
            extra_headers,
        })
    };

    let targets: Vec<ResolvedProbeTarget> = match parsed.get("targets") {
        Some(val) if !val.is_null() => {
            let Some(arr) = val.as_array() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "targets must be an array",
                );
            };
            if arr.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "targets cannot be empty",
                );
            }
            if arr.len() > 1024 {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "targets exceeds the maximum of 1024 entries",
                );
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "each target must be an object",
                    );
                };
                let Some(oid) = obj
                    .get("offering_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target offering_id must be a non-empty string",
                    );
                };
                let Some(cid) = obj
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target connection_id must be a non-empty string",
                    );
                };
                let Some(wire) = obj
                    .get("wire_model_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target wire_model_id must be a non-empty string",
                    );
                };
                match build_target(oid, cid, wire) {
                    Ok(resolved) => out.push(resolved),
                    Err((code, detail)) => {
                        return probe_validation_error(method, path, request_id, code, detail)
                    }
                }
            }
            out
        }
        _ => {
            let mut out = Vec::new();
            if let Some(deployments) = doc_obj.get("deployments").and_then(Value::as_array) {
                for dep in deployments.iter().filter_map(Value::as_object) {
                    let oid = dep.get("offering_id").and_then(Value::as_str).unwrap_or("");
                    let cid = dep
                        .get("connection_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !saved_offerings.contains_key(oid) || !saved_connections.contains_key(cid) {
                        continue;
                    }
                    let wire = dep
                        .get("wire_model_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if let Ok(resolved) = build_target(oid, cid, wire) {
                        out.push(resolved);
                    }
                }
            }
            if out.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "provider has no probeable deployments",
                );
            }
            out
        }
    };

    let mut has_only = false;
    let mut only_key_idxs: Option<HashSet<usize>> = None;
    let mut only_model_ids: Option<HashSet<String>> = None;
    if let Some(only_val) = parsed.get("only") {
        if !only_val.is_null() {
            let Some(only_obj) = only_val.as_object() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "only must be an object",
                );
            };
            has_only = true;
            if let Some(k_val) = only_obj.get("key_idxs") {
                if !k_val.is_null() {
                    let Some(arr) = k_val.as_array() else {
                        return probe_validation_error(
                            method,
                            path,
                            request_id,
                            "provider_probe_invalid_target",
                            "only.key_idxs must be an array",
                        );
                    };
                    let mut set = HashSet::with_capacity(arr.len());
                    for entry in arr {
                        let Some(idx) = is_strict_int(entry)
                            .and_then(|v| usize::try_from(v).ok())
                            .filter(|&v| v < credential_ids.len())
                        else {
                            return probe_validation_error(
                                method,
                                path,
                                request_id,
                                "provider_probe_invalid_target",
                                "only.key_idxs contains an out-of-range index",
                            );
                        };
                        set.insert(idx);
                    }
                    only_key_idxs = Some(set);
                }
            }
            if let Some(m_val) = only_obj.get("model_ids") {
                if !m_val.is_null() {
                    let Some(arr) = m_val.as_array() else {
                        return probe_validation_error(
                            method,
                            path,
                            request_id,
                            "provider_probe_invalid_target",
                            "only.model_ids must be an array",
                        );
                    };
                    let mut set = HashSet::with_capacity(arr.len());
                    for entry in arr {
                        let Some(mid) = entry.as_str().map(str::trim).filter(|s| !s.is_empty())
                        else {
                            return probe_validation_error(
                                method,
                                path,
                                request_id,
                                "provider_probe_invalid_target",
                                "only.model_ids entries must be non-empty strings",
                            );
                        };
                        set.insert(mid.to_owned());
                    }
                    only_model_ids = Some(set);
                }
            }
        }
    }

    let mut valid_grid_keys: HashSet<String> = HashSet::new();
    let mut scoped_work: Vec<(usize, usize)> = Vec::new();
    let mut scoped_keys: HashSet<String> = HashSet::new();
    for key_idx in 0..credential_ids.len() {
        for (target_idx, target) in targets.iter().enumerate() {
            let cell_key = format!("{key_idx}::{}", target.wire_model_id);
            valid_grid_keys.insert(cell_key.clone());
            let key_ok = only_key_idxs
                .as_ref()
                .is_none_or(|set| set.contains(&key_idx));
            let model_ok = only_model_ids.as_ref().is_none_or(|set| {
                set.contains(&target.wire_model_id) || set.contains(&target.root_model_id)
            });
            if key_ok && model_ok && scoped_keys.insert(cell_key) {
                scoped_work.push((key_idx, target_idx));
            }
        }
    }
    if scoped_work.is_empty() {
        return probe_validation_error(
            method,
            path,
            request_id,
            "provider_probe_empty_scope",
            "probe scope matched zero cells",
        );
    }

    let cache_key = probe_cache_key(owner, provider_id);
    let cache_path = probe_cache_path(&routes.config_dir(), &cache_key);
    let force_clear = force && !has_only;

    if !force && !has_only {
        if let Some(Value::Object(existing)) = live_probe_get(&cache_key) {
            let owned_match = existing
                .get("credential_ids")
                .and_then(Value::as_array)
                .is_some_and(|saved| {
                    !saved.is_empty()
                        && saved.iter().all(|id| {
                            id.as_str()
                                .is_some_and(|cid| saved_creds_map.contains_key(cid))
                        })
                });
            if existing.get("status").and_then(Value::as_str) == Some("running") && owned_match {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(existing),
                    request_id,
                );
            }
        }
    }

    let mut preserved_cells = Map::new();
    if !force_clear {
        let prior_raw = match live_probe_get(&cache_key) {
            Some(val) => Some(val),
            None => {
                let read_path = cache_path.clone();
                tokio::task::spawn_blocking(move || {
                    std::fs::read_to_string(&read_path)
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                })
                .await
                .ok()
                .flatten()
            }
        };
        if let Some(Value::Object(prior_obj)) = prior_raw {
            let aligned = align_probe_snapshot(&prior_obj, &credential_ids);
            if let Some(prior_cells) = aligned.get("cells").and_then(Value::as_object) {
                for (k, v) in prior_cells {
                    if !valid_grid_keys.contains(k) {
                        continue;
                    }
                    if has_only && scoped_keys.contains(k) {
                        continue;
                    }
                    preserved_cells.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let cells_to_probe: Vec<(usize, usize)> = if has_only || force_clear {
        scoped_work
    } else {
        scoped_work
            .into_iter()
            .filter(|&(key_idx, target_idx)| {
                let key = format!("{key_idx}::{}", targets[target_idx].wire_model_id);
                !preserved_cells.contains_key(&key)
            })
            .collect()
    };

    let started_at = now_seconds();
    let total = preserved_cells.len() + cells_to_probe.len();
    let done_count = preserved_cells.len();
    let is_immediate_done = cells_to_probe.is_empty();

    let mut snapshot_map = Map::new();
    snapshot_map.insert(
        "probe_schema_version".to_owned(),
        Value::from(PROBE_SCHEMA_VERSION),
    );
    snapshot_map.insert("provider_id".to_owned(), Value::String(cache_key.clone()));
    snapshot_map.insert(
        "credential_ids".to_owned(),
        Value::Array(credential_ids.iter().cloned().map(Value::String).collect()),
    );
    snapshot_map.insert(
        "status".to_owned(),
        Value::String(if is_immediate_done { "done" } else { "running" }.to_owned()),
    );
    snapshot_map.insert("started_at".to_owned(), Value::from(started_at));
    snapshot_map.insert(
        "finished_at".to_owned(),
        if is_immediate_done {
            Value::from(started_at)
        } else {
            Value::Null
        },
    );
    snapshot_map.insert("total".to_owned(), Value::from(total as i64));
    snapshot_map.insert("done_count".to_owned(), Value::from(done_count as i64));
    snapshot_map.insert("attempts".to_owned(), Value::from(i64::from(attempts)));
    snapshot_map.insert("cells".to_owned(), Value::Object(preserved_cells));
    snapshot_map.insert("error".to_owned(), Value::Null);
    let initial_snapshot = normalize_probe_snapshot(&snapshot_map);

    if let Err(err) =
        flush_probe_snapshot(cache_path.clone(), Value::Object(initial_snapshot.clone())).await
    {
        return v4_internal_error(
            method,
            &format!("Could not persist probe snapshot: {err}"),
            path,
            request_id,
        );
    }

    if is_immediate_done {
        return v4_json_response(
            method,
            StatusCode::OK,
            &Value::Object(initial_snapshot),
            request_id,
        );
    }

    live_probe_set(cache_key.clone(), Value::Object(initial_snapshot.clone()));

    let store_arc = routes.store_arc();
    let config_dir = routes.config_dir();
    let tenant_owned = tenant_id.to_owned();
    let provider_owned = provider_id.to_owned();
    let worker_snapshot = Arc::new(tokio::sync::Mutex::new(initial_snapshot.clone()));
    let worker_cache_key = cache_key.clone();
    let worker_cache_path = cache_path.clone();
    let targets_arc = Arc::new(targets);
    let creds_arc = Arc::new(selected_creds);

    tokio::spawn(async move {
        let mut decrypted_by_idx: Vec<Result<DecryptedCredential, String>> =
            Vec::with_capacity(creds_arc.len());
        for spec in creds_arc.iter() {
            if spec.secret_reference.starts_with("oauth_") {
                decrypted_by_idx.push(Err("oauth credential requires active login".to_owned()));
            } else {
                let res = decrypt_credential_secret_from_store(
                    Arc::clone(&store_arc),
                    config_dir.clone(),
                    owner,
                    tenant_owned.clone(),
                    spec.kind.clone(),
                    spec.secret_reference.clone(),
                )
                .await;
                decrypted_by_idx.push(res);
            }
        }
        let decrypted_arc = Arc::new(decrypted_by_idx);
        let semaphore = Arc::new(Semaphore::new(4));
        let flush_lock = Arc::new(tokio::sync::Mutex::new(()));
        let mut handles = Vec::with_capacity(cells_to_probe.len());

        for (key_idx, target_idx) in cells_to_probe {
            let sem = Arc::clone(&semaphore);
            let snapshot_lock = Arc::clone(&worker_snapshot);
            let disk_lock = Arc::clone(&flush_lock);
            let decrypted = Arc::clone(&decrypted_arc);
            let targets = Arc::clone(&targets_arc);
            let creds = Arc::clone(&creds_arc);
            let provider = provider_owned.clone();
            let ckey = worker_cache_key.clone();
            let cpath = worker_cache_path.clone();

            handles.push(tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let target = &targets[target_idx];
                let cred_id = &creds[key_idx].credential_id;
                let cred_ref = match &decrypted[key_idx] {
                    Ok(c) => Ok(c),
                    Err(msg) => Err(msg.as_str()),
                };
                let cell = run_probe_cell(
                    &provider,
                    key_idx,
                    cred_id,
                    cred_ref,
                    target,
                    timeout_secs,
                    attempts,
                )
                .await;
                let cell_key = format!("{key_idx}::{}", target.wire_model_id);
                let still_active = {
                    let mut guard = snapshot_lock.lock().await;
                    if let Some(cells) = guard.get_mut("cells").and_then(Value::as_object_mut) {
                        cells.insert(cell_key, Value::Object(cell));
                        let done = cells.len() as i64;
                        guard.insert("done_count".to_owned(), Value::from(done));
                    }
                    let normalized = normalize_probe_snapshot(&guard);
                    *guard = normalized.clone();
                    live_probe_update_if_started_at(&ckey, started_at, Value::Object(normalized))
                };
                if still_active {
                    let _disk_guard = disk_lock.lock().await;
                    let latest = {
                        let guard = snapshot_lock.lock().await;
                        Value::Object(guard.clone())
                    };
                    let _ = flush_probe_snapshot(cpath, latest).await;
                }
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }

        let final_snapshot = {
            let mut guard = worker_snapshot.lock().await;
            guard.insert("status".to_owned(), Value::String("done".to_owned()));
            guard.insert("finished_at".to_owned(), Value::from(now_seconds()));
            let done = guard
                .get("cells")
                .and_then(Value::as_object)
                .map_or(0, Map::len) as i64;
            guard.insert("done_count".to_owned(), Value::from(done));
            let normalized = normalize_probe_snapshot(&guard);
            *guard = normalized.clone();
            Value::Object(normalized)
        };
        if live_probe_update_if_started_at(&worker_cache_key, started_at, final_snapshot.clone()) {
            let _ = flush_probe_snapshot(worker_cache_path, final_snapshot).await;
            live_probe_remove_if_started_at(&worker_cache_key, started_at);
        }
    });

    v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(initial_snapshot),
        request_id,
    )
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

/// Compile one packaged onboarding recipe into a secret-free provider bundle.
/// Recipes whose model is not in the owner's current catalog are skipped,
/// except media-kind recipes, which seed their Creator Model into the bundle
/// so maintained media facts can admit it; the provider card can import
/// listed models once it has a credential.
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
    let mut known_by_canonical: std::collections::HashMap<String, &Map<String, Value>> =
        std::collections::HashMap::new();
    if let Some(models) = current_document.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let Some(model_id) = model.get("model_id").and_then(Value::as_str) {
                known.insert(model_id, model);
                known_by_canonical
                    .entry(tofu_model_routing::creator_identity::canonical_key(
                        model_id,
                    ))
                    .or_insert(model);
            }
        }
    }
    // Media-kind recipes seed their Creator Model into the bundle when the
    // owner's catalog does not carry it yet; admission then decides readiness
    // from the maintained media facts. Chat recipes keep the skip behavior
    // and register through listed-model import instead.
    let mut seeded_models: Vec<Value> = Vec::new();
    let mut seeded_creators: Vec<Value> = Vec::new();
    let mut seeded_keys: HashSet<(String, String)> = HashSet::new();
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
            let model_row = known
                .get(raw_model_id)
                .copied()
                .or_else(|| known.get(bare_model_id).copied())
                .or_else(|| {
                    known_by_canonical
                        .get(&tofu_model_routing::creator_identity::canonical_key(
                            raw_model_id,
                        ))
                        .copied()
                })
                .or_else(|| {
                    known_by_canonical
                        .get(&tofu_model_routing::creator_identity::canonical_key(
                            bare_model_id,
                        ))
                        .copied()
                });
            let recipe_caps: Vec<String> = recipe
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|cap| !cap.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let recipe_context = recipe
                .get("context_window")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .unwrap_or(128_000);
            let (creator_id, model_id, capabilities, context_window) = if let Some(model_row) =
                model_row
            {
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
                (creator_id, model_id, capabilities, context_window)
            } else if recipe_caps.iter().any(|cap| {
                matches!(
                    cap.as_str(),
                    "image_gen" | "video_gen" | "audio_gen" | "tts" | "transcription"
                )
            }) {
                let brand = template
                    .get("brand")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let creator_id = tofu_model_routing::creator_identity::creator_family(raw_model_id)
                    .map(str::to_owned)
                    .or_else(|| {
                        tofu_model_routing::creator_identity::brand_family(brand).map(str::to_owned)
                    })
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| {
                        if brand.is_empty() {
                            "custom".to_owned()
                        } else {
                            brand.to_owned()
                        }
                    });
                let model_id = bare_model_id.to_owned();
                if seeded_keys.insert((creator_id.clone(), model_id.clone())) {
                    let display_name = recipe
                        .get("display_name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            recipe
                                .get("pricing")
                                .and_then(Value::as_object)
                                .and_then(|pricing| pricing.get("name"))
                                .and_then(Value::as_str)
                        })
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(&model_id)
                        .trim()
                        .to_owned();
                    seeded_creators.push(json!({
                        "creator_id": creator_id,
                        "name": creator_id,
                    }));
                    seeded_models.push(json!({
                        "creator_id": creator_id,
                        "model_id": model_id,
                        "display_name": display_name,
                        "capabilities": recipe_caps,
                        "context_window": recipe_context,
                        "quality_rank": 0.5,
                    }));
                }
                let capabilities = recipe
                    .get("capabilities")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                (creator_id, model_id, capabilities, recipe_context)
            } else {
                continue;
            };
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
            offering.insert(
                "identity_state".to_owned(),
                Value::String("confirmed".to_owned()),
            );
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
        "creators": seeded_creators,
        "models": seeded_models,
    }))
}

/// Match a listed wire id against maintained media facts by canonical
/// model key. Creator-compatible rows win; a single fact row for the key
/// also wins regardless of creator inference (bare relay wires such as
/// "wan2.7-videoedit" or "v6" yield no creator family at all), while
/// ambiguous keys fall through to the caller's text fallback.
fn media_fact_for(
    index: &HashMap<String, Vec<(String, String, Vec<String>)>>,
    raw: &str,
    inferred_creator: &str,
    inferred_model: &str,
) -> Option<(String, String, Vec<String>)> {
    let candidates = [inferred_model, raw.rsplit('/').next().unwrap_or(raw), raw];
    for candidate in candidates {
        let key = tofu_model_routing::creator_identity::canonical_key(candidate);
        let Some(rows) = index.get(&key) else {
            continue;
        };
        for (creator, model, caps) in rows {
            if creator == inferred_creator
                || tofu_model_routing::creator_identity::creator_family(raw)
                    == Some(creator.as_str())
                || tofu_model_routing::creator_identity::creator_family(model)
                    == Some(creator.as_str())
            {
                return Some((creator.clone(), model.clone(), caps.clone()));
            }
        }
        if rows.len() == 1 {
            let (creator, model, caps) = &rows[0];
            return Some((creator.clone(), model.clone(), caps.clone()));
        }
    }
    None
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
        .unwrap_or_else(|| {
            parsed_url
                .host_str()
                .unwrap_or("Custom provider")
                .to_owned()
        });
    let mut creators = Vec::new();
    let mut models = Vec::new();
    let mut seen_creators = std::collections::HashSet::new();
    let mut offerings = Vec::new();
    let mut deployments = Vec::new();
    let mut authorized_models = Vec::new();
    let mut seen_authorized = std::collections::HashSet::new();
    for raw_model_id in &model_ids {
        let (creator_id, model_id) = probe_creator_and_model(raw_model_id);
        let existing = known
            .get(model_id.as_str())
            .or_else(|| known.get(raw_model_id.as_str()))
            .copied();
        let (creator_id, model_id, capabilities, context_window) = existing
            .map(|row| {
                (
                    row.get("creator_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&creator_id)
                        .to_owned(),
                    row.get("model_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&model_id)
                        .to_owned(),
                    row.get("capabilities")
                        .cloned()
                        .unwrap_or_else(|| json!(["text"])),
                    row.get("context_window")
                        .and_then(Value::as_i64)
                        .filter(|value| *value > 0)
                        .unwrap_or(128_000),
                )
            })
            .unwrap_or_else(|| (creator_id, model_id, json!(["text"]), 128_000));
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
        if seen_authorized.insert((creator_id.clone(), model_id.clone())) {
            authorized_models.push(json!({
                "creator_id": creator_id,
                "model_id": model_id,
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
            "wire_model_id": raw_model_id,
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
                    "models": authorized_models,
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
        match stage_model_routing_secret(routes, owner, tenant_id, secret, method, path, request_id)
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
