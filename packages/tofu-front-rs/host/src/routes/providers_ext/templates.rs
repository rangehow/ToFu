//! Provider onboarding template compilation and bundle application helpers.

use super::{delete_secret_refs, routing_error_response};
use crate::routes::providers::{stage_model_routing_secret, MAX_MODEL_ROUTING_SECRET_BYTES};
use crate::routes::{random_hex, v4_bad_request, v4_problem_with_code, NativeRoutes};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// Compile one packaged onboarding recipe into a secret-free provider bundle.
/// Recipes whose model is not in the owner's current catalog are skipped,
/// except media-kind recipes, which seed their Creator Model into the bundle
/// so maintained media facts can admit it; the provider card can import
/// listed models once it has a credential.
pub(super) fn compile_template_bundle(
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
            if let Some(max_out) = recipe
                .get("max_output_tokens")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
            {
                offering.insert("max_output_tokens".to_owned(), Value::from(max_out));
            }
            if let Some(ip) = recipe.get("inference_profile") {
                if tofu_model_routing::inference::validate_inference_profile(
                    ip,
                    "inference_profile",
                )
                .is_ok()
                {
                    offering.insert("inference_profile".to_owned(), ip.clone());
                }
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
pub(super) fn media_fact_for(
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

pub(super) fn unreferenced_secrets(document: &Value, candidates: &[String]) -> Vec<String> {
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

pub(super) struct AppliedProviderBundle {
    pub(super) provider_id: String,
    pub(super) staged_refs: Vec<String>,
}

/// Apply one provider bundle (provider + access + connections/credentials/
/// offerings/deployments + catalog entities), staging any plaintext credential
/// secrets under fresh references. The caller commits the aggregate and
/// reclaims the staged references when it refuses.
pub(super) async fn apply_provider_bundle(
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
