//! Model-routing legacy migration plan/commit and listed-model import handlers.

use super::probe::probe_creator_and_model;
use super::templates::{media_fact_for, unreferenced_secrets};
use super::{
    commit_candidate_document, decrypt_credential_secret_from_store, delete_secret_refs,
    extract_string_headers, is_valid_routing_identifier, load_authority_document,
    merge_header_pairs, routing_error_response, DecryptedCredential,
};
use crate::routes::fernet::{mark_model_routing_secrets_changed, open_bound_secret};
use crate::routes::http_client::request_bytes;
use crate::routes::providers::{stage_model_routing_secret, MAX_MODEL_ROUTING_SECRET_BYTES};
use crate::routes::{
    is_strict_int, now_seconds, parse_json_body, random_hex, v4_bad_request, v4_conflict,
    v4_json_response, v4_not_found, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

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
            crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(&sc_path, MAX_FRAME_BODY_BYTES)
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
                                    let opened = crate::spawn_blocking(move || {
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

pub(super) async fn handle_migration_plan(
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

pub(super) async fn handle_migration_commit(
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
        let _ = crate::spawn_blocking(move || {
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

pub(super) async fn handle_listed_models_import(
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
    let mut listed_rows: Vec<(String, Value)> = Vec::new();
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
        if !listed_rows.iter().any(|(existing, _)| existing == raw) {
            listed_rows.push((raw.to_owned(), row.clone()));
        }
    }
    let listed_model_count = listed_rows.len();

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
    let mut known_by_model_lower: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(models) = doc_obj.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let (Some(cid), Some(mid)) = (
                model.get("creator_id").and_then(Value::as_str),
                model.get("model_id").and_then(Value::as_str),
            ) {
                known_by_pair.insert((cid.to_owned(), mid.to_owned()), model);
                known_by_model.entry(mid).or_insert(model);
                known_by_model_lower
                    .entry(mid.to_ascii_lowercase())
                    .or_insert(model);
            }
        }
    }
    let active_overlay = tofu_model_routing::catalog_overlay::active_catalog_overlay();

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

    for (raw_model_id, raw_row) in &listed_rows {
        if existing_wires.contains(raw_model_id.as_str()) {
            continue;
        }
        let upstream =
            tofu_model_routing::upstream_metadata::extract_upstream_model_metadata(raw_row);
        let upstream_prov = upstream.as_ref().map_or("unverified", |u| u.provenance());
        let (inferred_creator, inferred_model) = probe_creator_and_model(raw_model_id);
        if !is_valid_routing_identifier(&inferred_creator)
            || !is_valid_routing_identifier(&inferred_model)
        {
            continue;
        }
        let stripped = tofu_model_routing::creator_identity::strip_routing_decoration(raw_model_id);
        let stripped_tier =
            tofu_model_routing::creator_identity::strip_channel_tier_suffix(&stripped);
        let existing_model = known_by_pair
            .get(&(inferred_creator.clone(), inferred_model.clone()))
            .copied()
            .or_else(|| known_by_model.get(inferred_model.as_str()).copied())
            .or_else(|| known_by_model.get(raw_model_id.as_str()).copied())
            .or_else(|| {
                known_by_model_lower
                    .get(&inferred_model.to_ascii_lowercase())
                    .copied()
            })
            .or_else(|| {
                known_by_model_lower
                    .get(&stripped.to_ascii_lowercase())
                    .copied()
            })
            .or_else(|| {
                known_by_model_lower
                    .get(&stripped_tier.to_ascii_lowercase())
                    .copied()
            });
        let overlay_match = if existing_model.is_none() {
            active_overlay.as_ref().and_then(|ov| {
                ov.resolve_mapped_identity(raw_model_id, Some(provider_id))
                    .and_then(|(c, m)| ov.models.get(&(c, m)))
                    .or_else(|| ov.lookup_model(&inferred_creator, &inferred_model))
                    .or_else(|| ov.lookup_model(&inferred_creator, stripped_tier))
            })
        } else {
            None
        };
        let (creator_id, model_id, capabilities, context_window, provenance) = match existing_model
        {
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
                    .unwrap_or_else(|| {
                        upstream
                            .as_ref()
                            .and_then(|u| u.context_window)
                            .unwrap_or(128_000)
                    });
                let prov = if row.get("registration_state").and_then(Value::as_str) == Some("ready")
                {
                    "official_catalog"
                } else {
                    upstream_prov
                };
                (cid, mid, caps, ctx, prov)
            }
            None => {
                if let Some(ov_model) = overlay_match.and_then(Value::as_object) {
                    let cid = ov_model
                        .get("creator_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&inferred_creator)
                        .to_owned();
                    let mid = ov_model
                        .get("model_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&inferred_model)
                        .to_owned();
                    let caps_value = ov_model
                        .get("capabilities")
                        .cloned()
                        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                        .unwrap_or_else(|| json!(["text"]));
                    let ctx = ov_model
                        .get("context_window")
                        .and_then(Value::as_i64)
                        .filter(|&v| v > 0)
                        .unwrap_or(128_000);
                    incoming_creators.push(json!({
                        "creator_id": cid,
                        "name": cid,
                    }));
                    incoming_models.push(Value::Object(ov_model.clone()));
                    (cid, mid, caps_value, ctx, "official_catalog")
                } else {
                    let (creator_id, model_id, media_caps) = match media_fact_for(
                        &media_facts_by_key,
                        raw_model_id,
                        &inferred_creator,
                        &inferred_model,
                    ) {
                        Some((creator, model, caps)) => (creator, model, Some(caps)),
                        None => (inferred_creator.clone(), inferred_model.clone(), None),
                    };
                    let caps_vec = media_caps.unwrap_or_else(|| {
                        upstream
                            .as_ref()
                            .filter(|u| !u.capabilities.is_empty())
                            .map(|u| u.capabilities.clone())
                            .unwrap_or_else(|| vec!["text".to_owned()])
                    });
                    let caps_value = Value::Array(
                        caps_vec
                            .iter()
                            .map(|cap| Value::String(cap.clone()))
                            .collect(),
                    );
                    let ctx = upstream
                        .as_ref()
                        .and_then(|u| u.context_window)
                        .unwrap_or(128_000);
                    let display_name = upstream
                        .as_ref()
                        .and_then(|u| u.display_name.clone())
                        .unwrap_or_else(|| model_id.clone());
                    let mut mobj = json!({
                        "creator_id": creator_id,
                        "model_id": model_id,
                        "display_name": display_name,
                        "capabilities": caps_value.clone(),
                        "context_window": ctx,
                        "quality_rank": 0.5,
                        "metadata_provenance": upstream_prov,
                    });
                    if let Some(max_out) = upstream.as_ref().and_then(|u| u.max_output_tokens) {
                        mobj["max_output_tokens"] = json!(max_out);
                    }
                    if let Some(prof) = upstream.as_ref().and_then(|u| u.inference_profile.as_ref())
                    {
                        mobj["inference_profile"] = prof.clone();
                    }
                    incoming_creators.push(json!({
                        "creator_id": creator_id,
                        "name": creator_id,
                    }));
                    incoming_models.push(mobj);
                    (creator_id, model_id, caps_value, ctx, upstream_prov)
                }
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
        let mut offering = json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "model": { "creator_id": creator_id, "model_id": model_id },
            "capabilities": capabilities,
            "context_window": context_window,
            "identity_state": "confirmed",
            "metadata_provenance": provenance,
            "enabled": true,
        });
        if let Some(ref u) = upstream {
            if let Some(max_out) = u.max_output_tokens {
                offering["max_output_tokens"] = json!(max_out);
            }
            if let Some(ref ap) = u.actual_pricing {
                offering["actual_pricing"] = ap.clone();
            }
            if let Some(ref dname) = u.display_name {
                offering["upstream_display_name"] = json!(dname);
            }
            if let Some(ref prof) = u.inference_profile {
                if provenance != "official_catalog" {
                    offering["inference_profile"] = prof.clone();
                }
            }
        }
        new_offerings.push(offering);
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;

    struct NullStore;

    impl ApiStoragePort for NullStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    async fn load_sources(
        routes: &NativeRoutes,
        parsed: &Map<String, Value>,
    ) -> Result<(Value, Vec<Value>), Response<BoxBody>> {
        load_legacy_migration_sources(
            routes,
            &Method::POST,
            "/api/v4/model-routing/migration/plan",
            "migration-sources",
            1,
            "",
            parsed,
        )
        .await
    }

    #[tokio::test]
    async fn migration_server_config_read_rejects_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cfg = data.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(NullStore)).with_data_dir(data);
        let mut parsed = Map::new();
        parsed.insert("byo_providers".to_owned(), json!([]));
        let sc_path = cfg.join("server_config.json");

        std::fs::write(&sc_path, r#"{"providers":[]}"#).unwrap();
        let (server_config, byo_providers) = load_sources(&routes, &parsed).await.unwrap();
        assert_eq!(server_config["providers"], json!([]));
        assert!(byo_providers.is_empty());
        std::fs::remove_file(&sc_path).unwrap();

        let target = tmp.path().join("real-server-config.json");
        std::fs::write(&target, r#"{"providers":[{"id":"evil"}]}"#).unwrap();
        std::os::unix::fs::symlink(&target, &sc_path).unwrap();
        let (server_config, _) = load_sources(&routes, &parsed).await.unwrap();
        assert_eq!(server_config, json!({}));
        std::fs::remove_file(&sc_path).unwrap();

        let mut payload = r#"{"providers":[{"id":"evil"}],"pad":""#.to_owned();
        payload.push_str(&"a".repeat(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - payload.len(),
        ));
        payload.push_str(r#""}"#);
        std::fs::write(&sc_path, payload).unwrap();
        let (server_config, _) = load_sources(&routes, &parsed).await.unwrap();
        assert_eq!(server_config, json!({}));
        std::fs::remove_file(&sc_path).unwrap();

        crate::test_fs_helpers::make_fifo(&sc_path);
        let (server_config, _) = crate::test_fs_helpers::run_async_no_fifo_block(
            &sc_path,
            false,
            "migration server_config FIFO",
            load_sources(&routes, &parsed),
        )
        .await
        .unwrap();
        assert_eq!(server_config, json!({}));
    }
}
