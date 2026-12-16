//! Native Rust handlers for model-routing v2 reads and bounded conversation
//! diagnostic reads (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/routes/conversations.rs` +
//! `packages/tofu-model-routing/src/{repository,probe_plan,domain}.py`):
//! - `GET` / `HEAD` `/api/v4/providers`
//! - `GET` / `HEAD` `/api/v4/providers/{provider_id}`
//! - `GET` / `HEAD` `/api/v4/model-routing` (every stored authority, projected
//!   through the `tofu-model-routing` domain owner: official catalog pricing,
//!   release dates, media facts, and reasoning controls)
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/diagnostic`
//!
//! Intentionally kept proxied to Python:
//! - Model-routing & provider mutations (`PUT /api/v4/model-routing`,
//!   `POST`/`PATCH`/`DELETE` `/api/v4/providers*`, secret reveal/put,
//!   migration plan/commit): run registration admission, secret-envelope
//!   encryption, revocation history, and `_hot_reload_dispatcher_slots`.
//! - `GET /api/v4/providers/templates` (multi-layer recipe loader).
//! - `PATCH /api/v4/conversations/{conv_id}/settings` and
//!   `PATCH /api/v4/conversations/{conv_id}/settings/resolve`: publish
//!   `conv_changed` push invalidations via Python's in-process `PushHub`.

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderValue, RETRY_AFTER};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const MODEL_ROUTING_CONTRACT_VERSION: &str = "tofu.model-routing/v2";
const ENTITY_COLLECTIONS: [&str; 8] = [
    "creators",
    "models",
    "providers",
    "provider_accesses",
    "connections",
    "credentials",
    "offerings",
    "deployments",
];
const RESERVED_PROVIDER_SEGMENTS: [&str; 3] = ["templates", "probe", "catpaw"];
const DIAGNOSTIC_CHUNK_BYTES: i64 = 65_536;

enum ModelRoutingRoute {
    ModelRoutingGet,
    CatalogStatus,
    ProvidersList,
    ProviderGet(String),
    ConversationDiagnostic(String),
}

fn match_route(path: &str) -> Option<ModelRoutingRoute> {
    if path == "/api/v4/model-routing" {
        return Some(ModelRoutingRoute::ModelRoutingGet);
    }
    if path == "/api/v4/model-routing/catalog/status" {
        return Some(ModelRoutingRoute::CatalogStatus);
    }
    if path == "/api/v4/providers" {
        return Some(ModelRoutingRoute::ProvidersList);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/providers/") {
        if !rest.is_empty() && !rest.contains('/') {
            let decoded = percent_decode_segment(rest)?;
            if !RESERVED_PROVIDER_SEGMENTS.contains(&decoded.as_str()) {
                return Some(ModelRoutingRoute::ProviderGet(decoded));
            }
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/conversations/") {
        if let Some(raw_conv) = rest.strip_suffix("/diagnostic") {
            if !raw_conv.is_empty() && !raw_conv.contains('/') {
                let conv_id = percent_decode_segment(raw_conv)?;
                return Some(ModelRoutingRoute::ConversationDiagnostic(conv_id));
            }
        }
    }
    None
}

/// Whether this module owns the read route. Readiness uses this instead of the
/// generated operation table: a contract entry alone does not prove that the
/// serving binary wired a handler.
pub(crate) fn claims_read(method: &Method, path: &str) -> bool {
    matches!(method, &Method::GET | &Method::HEAD) && match_route(path).is_some()
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        ModelRoutingRoute::ModelRoutingGet => {
            handle_get_model_routing(routes, method, headers, principal, request_id).await
        }
        ModelRoutingRoute::CatalogStatus => Some(
            crate::routes::model_catalog_sync::handle_get_catalog_status(
                routes, method, path, headers, principal, request_id,
            )
            .await,
        ),
        ModelRoutingRoute::ProvidersList => {
            handle_list_providers(routes, method, headers, principal, request_id).await
        }
        ModelRoutingRoute::ProviderGet(provider_id) => {
            handle_get_provider(
                routes,
                method,
                path,
                &provider_id,
                headers,
                principal,
                request_id,
            )
            .await
        }
        ModelRoutingRoute::ConversationDiagnostic(conv_id) => Some(
            handle_conversation_diagnostic(
                routes, method, path, &conv_id, query, headers, principal, request_id,
            )
            .await,
        ),
    }
}

pub(super) fn empty_model_routing_document(revision: i64) -> Value {
    let mut doc = Map::new();
    doc.insert(
        "contract_version".to_owned(),
        Value::String(MODEL_ROUTING_CONTRACT_VERSION.to_owned()),
    );
    doc.insert("revision".to_owned(), Value::from(revision));
    for collection in ENTITY_COLLECTIONS {
        doc.insert(collection.to_owned(), Value::Array(Vec::new()));
    }
    Value::Object(doc)
}

/// Projection inputs the retired Python read-boundary used to gather from
/// `lib/model_info` and `lib/pricing`. The maintained data files and the
/// embedded pricing tables stay the authorities; this only loads them.
pub(crate) struct ProjectionInputs {
    pub(crate) defaults: tofu_model_routing::model_defaults::ModelDefaultsTable,
    pub(crate) official_pricing_rows: Map<String, Value>,
    pub(crate) media_facts: BTreeMap<(String, String), Value>,
}

pub(crate) fn projection_inputs(routes: &NativeRoutes) -> ProjectionInputs {
    let mut defaults = std::fs::read_to_string(
        routes
            .project_root()
            .join("lib/model_info/model_inference_defaults.json"),
    )
    .ok()
    .and_then(|text| tofu_model_routing::model_defaults::ModelDefaultsTable::parse(&text).ok())
    .unwrap_or_default();

    let official_pricing_rows = tofu_core_utils::pricing::effective_pricing_tables()
        .get("model_pricing")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut media_facts = BTreeMap::new();
    if let Some(rows) = std::fs::read_to_string(
        routes
            .project_root()
            .join("lib/model_info/media_model_facts.json"),
    )
    .ok()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|doc| doc.get("models").and_then(Value::as_array).cloned())
    {
        for row in rows.iter().filter_map(Value::as_object) {
            let (Some(creator_id), Some(model_id)) = (
                row.get("creator_id").and_then(Value::as_str),
                row.get("model_id").and_then(Value::as_str),
            ) else {
                continue;
            };
            let mut facts = Map::new();
            if let Some(kind) = row.get("kind") {
                facts.insert("kind".to_owned(), kind.clone());
            }
            if let Some(pricing) = row.get("media_pricing") {
                facts.insert("media_pricing".to_owned(), pricing.clone());
            }
            if let Some(profile) = row.get("media_profile") {
                facts.insert("media_profile".to_owned(), profile.clone());
            }
            if !facts.is_empty() {
                media_facts.insert(
                    (creator_id.to_owned(), model_id.to_owned()),
                    Value::Object(facts),
                );
            }
        }
    }

    // Merge active signed cloud catalog overlay (zero-restart hot-update layer).
    if let Some(overlay) = tofu_model_routing::catalog_overlay::active_catalog_overlay() {
        defaults = overlay.merged_defaults(&defaults);
        media_facts = overlay.merged_media_facts(&media_facts);
    }

    ProjectionInputs {
        defaults,
        official_pricing_rows,
        media_facts,
    }
}

/// Pricing rows for every model in the document. The embedded + cloud overlay
/// table is keyed by canonical model ids; a document may carry mixed case
/// (`minimax-m4` vs `MiniMax-M4`), a dated pin (`-0902` / `-2026-03-05`), or
/// the legacy `deepseek-v4-1-flash` spelling, so resolve each model through
/// the shared `tofu-core-utils` lookup keys before projecting.
pub(crate) fn pricing_rows_for(
    document: &Map<String, Value>,
    base: &Map<String, Value>,
) -> Map<String, Value> {
    let mut rows = base.clone();
    let Some(models) = document.get("models").and_then(Value::as_array) else {
        return rows;
    };
    let mut base_lower: std::collections::HashMap<String, &Value> =
        std::collections::HashMap::with_capacity(base.len());
    for (k, v) in base {
        base_lower.entry(k.to_ascii_lowercase()).or_insert(v);
    }
    for model in models.iter().filter_map(Value::as_object) {
        let Some(model_id) = model.get("model_id").and_then(Value::as_str) else {
            continue;
        };
        if model_id.is_empty() || rows.contains_key(model_id) {
            continue;
        }
        for key in tofu_core_utils::pricing::model_lookup_keys(model_id) {
            if let Some(row) = base
                .get(&key)
                .or_else(|| base_lower.get(&key.to_ascii_lowercase()).copied())
            {
                rows.insert(model_id.to_owned(), row.clone());
                break;
            }
        }
    }
    rows
}

/// Release dates for every model in the document, from the maintained
/// `tofu-model-routing::model_info` rules. The admission pass needs them even
/// for models that already carry a `ready` registration state.
pub(crate) fn release_dates_for(document: &Map<String, Value>) -> Map<String, Value> {
    let mut dates = Map::new();
    let Some(models) = document.get("models").and_then(Value::as_array) else {
        return dates;
    };
    for model in models.iter().filter_map(Value::as_object) {
        let Some(model_id) = model.get("model_id").and_then(Value::as_str) else {
            continue;
        };
        if model_id.is_empty() || dates.contains_key(model_id) {
            continue;
        }
        if let Ok(Value::String(date)) =
            tofu_model_routing::model_info::op_release_date(&json!({"model": model_id}))
        {
            if !date.is_empty() {
                dates.insert(model_id.to_owned(), Value::String(date));
            }
        }
    }
    dates
}

/// The read-boundary projection every stored model-routing authority receives.
/// A document that no longer normalizes still gets the privacy projection:
/// credentials and subscription-owned fields are never served raw.
pub(crate) fn project_model_routing_document(
    routes: &NativeRoutes,
    document: &Map<String, Value>,
) -> (Map<String, Value>, Vec<Value>) {
    project_model_routing_document_with_excluded(routes, document, &BTreeSet::new())
}

pub(crate) fn project_model_routing_document_with_excluded(
    routes: &NativeRoutes,
    document: &Map<String, Value>,
    excluded_connection_ids: &BTreeSet<String>,
) -> (Map<String, Value>, Vec<Value>) {
    let raw = Value::Object(document.clone());
    let inputs = projection_inputs(routes);
    let release_dates = release_dates_for(document);
    let pricing_rows = pricing_rows_for(document, &inputs.official_pricing_rows);
    let projected = tofu_model_routing::registration::public_projection_document(
        &raw,
        &inputs.defaults,
        &[],
        &release_dates,
        &pricing_rows,
        &inputs.media_facts,
    )
    .unwrap_or_else(|_| {
        tofu_model_routing::registration::project_normalized_document(
            raw.clone(),
            &release_dates,
            &pricing_rows,
            &inputs.media_facts,
        )
    });
    let mut public_document = projected.as_object().cloned().unwrap_or_default();
    public_document.remove("subscription_accounts");
    public_document.remove("subscription_tiers");
    let controls = tofu_model_routing::controls::reasoning_controls_with_excluded(
        &raw,
        &inputs.defaults,
        &[],
        &BTreeSet::new(),
        false,
        crate::routes::now_seconds(),
        excluded_connection_ids,
    )
    .map(|(rows, _resolved)| rows)
    .unwrap_or_default();
    (public_document, controls)
}

async fn unavailable_local_cli_connections(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    document: &Map<String, Value>,
) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    let Some(connections) = document.get("connections").and_then(Value::as_array) else {
        return excluded;
    };
    let can_host = principal.is_some_and(|ctx| {
        ctx.has_scope("admin") && super::oauth::supports_antigravity(routes, ctx)
    });
    let mut opencode_ready: Option<bool> = None;
    let mut antigravity_ready: Option<bool> = None;
    let mut codex_usable: Option<bool> = None;
    let codex_access_ids: BTreeSet<&str> = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|a| a.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
        .filter_map(|a| a.get("provider_access_id").and_then(Value::as_str))
        .collect();
    for conn in connections {
        let Some(cobj) = conn.as_object() else {
            continue;
        };
        let Some(cid) = cobj.get("connection_id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(aid) = cobj.get("provider_access_id").and_then(Value::as_str) {
            if codex_access_ids.contains(aid) && can_host {
                let usable = if let Some(cached) = codex_usable {
                    cached
                } else {
                    let owner = principal.and_then(|ctx| ctx.owner_user_id).unwrap_or(0);
                    let cfg = routes.config_dir();
                    let ok = crate::spawn_blocking(move || {
                        super::oauth_flow::host_codex_is_usable_sync(&cfg, owner)
                    })
                    .await
                    .unwrap_or(false);
                    codex_usable = Some(ok);
                    ok
                };
                if !usable {
                    excluded.insert(cid.to_owned());
                }
                continue;
            }
        }
        if cobj.get("protocol").and_then(Value::as_str) != Some("local_cli") {
            continue;
        }
        let sub = cobj
            .get("external_runtime")
            .and_then(|e| e.get("subscription"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let ready = if !can_host {
            false
        } else {
            match sub {
                "opencode" => {
                    if let Some(cached) = opencode_ready {
                        cached
                    } else {
                        let ok = tofu_oauth::opencode::find_cli().is_some()
                            && super::oauth::opencode_turn_ready(routes).await;
                        opencode_ready = Some(ok);
                        ok
                    }
                }
                "antigravity" => {
                    if let Some(cached) = antigravity_ready {
                        cached
                    } else {
                        let wrapped = json!({"document": document});
                        let ok = tofu_oauth::antigravity::find_cli().is_some()
                            && tofu_oauth::antigravity::verified_account(&wrapped).is_some()
                            && super::oauth::antigravity_turn_ready(routes).await;
                        antigravity_ready = Some(ok);
                        ok
                    }
                }
                _ => false,
            }
        };
        if !ready {
            excluded.insert(cid.to_owned());
        }
    }
    excluded
}

fn model_routing_unavailable_response(
    method: &Method,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let mut response = v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_routing_storage_unavailable",
        "model-routing authority is temporarily unavailable",
        instance,
        request_id,
    );
    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("2"));
    response
}

pub(super) fn validate_stored_document(row: &Value) -> Option<(i64, &Map<String, Value>)> {
    let obj = row.as_object()?;
    let revision = obj.get("revision").and_then(Value::as_i64)?;
    let doc = obj.get("document").and_then(Value::as_object)?;
    if doc.get("revision").and_then(Value::as_i64) != Some(revision) {
        return None;
    }
    for collection in ENTITY_COLLECTIONS {
        if !doc.get(collection).is_some_and(Value::is_array) {
            return None;
        }
    }
    Some((revision, doc))
}

/// Mirror `packages/tofu-model-routing/src`.
pub(crate) fn provider_bundle(document: &Map<String, Value>, provider_id: &str) -> Option<Value> {
    let providers = document.get("providers")?.as_array()?;
    let provider = providers
        .iter()
        .find(|row| row.get("provider_id").and_then(Value::as_str) == Some(provider_id))?;

    let accesses: Vec<&Value> = document
        .get("provider_accesses")?
        .as_array()?
        .iter()
        .filter(|row| row.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        .collect();
    let access_ids: HashSet<&str> = accesses
        .iter()
        .filter_map(|row| row.get("provider_access_id").and_then(Value::as_str))
        .collect();

    let connections: Vec<Value> = document
        .get("connections")?
        .as_array()?
        .iter()
        .filter(|row| {
            row.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|id| access_ids.contains(id))
        })
        .cloned()
        .collect();
    let connection_ids: HashSet<&str> = connections
        .iter()
        .filter_map(|row| row.get("connection_id").and_then(Value::as_str))
        .collect();

    let credentials: Vec<Value> = document
        .get("credentials")?
        .as_array()?
        .iter()
        .filter(|row| {
            row.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|id| access_ids.contains(id))
        })
        .cloned()
        .collect();

    let offerings: Vec<Value> = document
        .get("offerings")?
        .as_array()?
        .iter()
        .filter(|row| {
            row.get("provider_access_id")
                .and_then(Value::as_str)
                .is_some_and(|id| access_ids.contains(id))
        })
        .cloned()
        .collect();
    let offering_ids: HashSet<&str> = offerings
        .iter()
        .filter_map(|row| row.get("offering_id").and_then(Value::as_str))
        .collect();

    let deployments: Vec<Value> = document
        .get("deployments")?
        .as_array()?
        .iter()
        .filter(|row| {
            row.get("offering_id")
                .and_then(Value::as_str)
                .is_some_and(|id| offering_ids.contains(id))
                && row
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| connection_ids.contains(id))
        })
        .cloned()
        .collect();

    Some(json!({
        "connections": connections,
        "credentials": credentials,
        "deployments": deployments,
        "offerings": offerings,
        "provider": provider.clone(),
        "provider_access": accesses.first().copied().cloned().unwrap_or(Value::Null),
    }))
}

pub(crate) fn model_routing_boundary(owner_user_id: i64, tenant_id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload
}

async fn handle_get_model_routing(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let instance = "/api/v4/model-routing";
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_not_found(
            method,
            "Model routing authority not found",
            instance,
            request_id,
        ));
    };
    let tenant_id = tenant_id_str(principal);
    if tenant_id.is_empty() {
        super::oauth::sync_cached_local_cli_catalogs(routes, principal).await;
    }
    super::model_catalog_sync::ensure_owner_builtin_catalog_reconciled(
        routes, owner_id, &tenant_id,
    )
    .await;
    super::model_catalog_sync::maybe_spawn_background_auto_discovery(routes, owner_id, &tenant_id);
    let row = match routes
        .query(
            "model_routing.get",
            model_routing_boundary(owner_id, &tenant_id),
        )
        .await
    {
        Ok(val) => val,
        Err(_) => {
            return Some(model_routing_unavailable_response(
                method, instance, request_id,
            ));
        }
    };
    if row.is_null() {
        let data = json!({
            "metadata_inheritance_supported": true,
            "model_routing": empty_model_routing_document(0),
            "reasoning_controls": [],
            "revision": 0,
        });
        return Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        ));
    }

    let Some((revision, doc)) = validate_stored_document(&row) else {
        return Some(model_routing_unavailable_response(
            method, instance, request_id,
        ));
    };
    let excluded = unavailable_local_cli_connections(routes, principal, doc).await;
    let (public_doc, reasoning_controls) =
        project_model_routing_document_with_excluded(routes, doc, &excluded);
    let data = json!({
        "metadata_inheritance_supported": true,
        "model_routing": Value::Object(public_doc),
        "reasoning_controls": reasoning_controls,
        "revision": revision,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

async fn handle_list_providers(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let instance = "/api/v4/providers";
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"providers": [], "revision": 0}),
            request_id,
        ));
    };
    let tenant_id = tenant_id_str(principal);
    if tenant_id.is_empty() {
        super::oauth::sync_cached_local_cli_catalogs(routes, principal).await;
    }
    super::model_catalog_sync::ensure_owner_builtin_catalog_reconciled(
        routes, owner_id, &tenant_id,
    )
    .await;
    super::model_catalog_sync::maybe_spawn_background_auto_discovery(routes, owner_id, &tenant_id);
    let row = match routes
        .query(
            "model_routing.get",
            model_routing_boundary(owner_id, &tenant_id),
        )
        .await
    {
        Ok(val) => val,
        Err(_) => {
            return Some(model_routing_unavailable_response(
                method, instance, request_id,
            ));
        }
    };
    if row.is_null() {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"providers": [], "revision": 0}),
            request_id,
        ));
    }
    let Some((revision, doc)) = validate_stored_document(&row) else {
        return Some(model_routing_unavailable_response(
            method, instance, request_id,
        ));
    };
    let Some(providers_arr) = doc.get("providers").and_then(Value::as_array) else {
        return Some(model_routing_unavailable_response(
            method, instance, request_id,
        ));
    };
    let mut bundles = Vec::with_capacity(providers_arr.len());
    for entry in providers_arr {
        let Some(provider_id) = entry.get("provider_id").and_then(Value::as_str) else {
            return Some(model_routing_unavailable_response(
                method, instance, request_id,
            ));
        };
        if let Some(bundle) = provider_bundle(doc, provider_id) {
            bundles.push(bundle);
        }
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"providers": bundles, "revision": revision}),
        request_id,
    ))
}

async fn handle_get_provider(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    provider_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_not_found(method, "Provider not found", path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    if tenant_id.is_empty() {
        super::oauth::sync_cached_local_cli_catalogs(routes, principal).await;
    }
    super::model_catalog_sync::ensure_owner_builtin_catalog_reconciled(
        routes, owner_id, &tenant_id,
    )
    .await;
    super::model_catalog_sync::maybe_spawn_background_auto_discovery(routes, owner_id, &tenant_id);
    let row = match routes
        .query(
            "model_routing.get",
            model_routing_boundary(owner_id, &tenant_id),
        )
        .await
    {
        Ok(val) => val,
        Err(_) => return Some(model_routing_unavailable_response(method, path, request_id)),
    };
    if row.is_null() {
        return Some(v4_not_found(method, "Provider not found", path, request_id));
    }
    let Some((revision, doc)) = validate_stored_document(&row) else {
        return Some(model_routing_unavailable_response(method, path, request_id));
    };
    let Some(bundle) = provider_bundle(doc, provider_id) else {
        return Some(v4_not_found(method, "Provider not found", path, request_id));
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"provider": bundle, "revision": revision}),
        request_id,
    ))
}

// ── Bounded conversation diagnostic read ──────────────────────────────

async fn handle_conversation_diagnostic(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if routes.store.bound_sqlite_owner().is_some_and(|owner| {
        u64::try_from(owner_id).ok() != Some(owner) || !tenant_id_str(principal).is_empty()
    }) {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "forbidden",
            "SQLite conversation diagnostics require the configured owner in the default tenant",
            path,
            request_id,
        );
    }

    const ALLOWED_QUERY: [&str; 6] = [
        "kind",
        "revision",
        "index",
        "offset",
        "limit",
        "source_token",
    ];
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    if let Some(q) = query {
        for (key, value) in url::form_urlencoded::parse(q.as_bytes()) {
            let k = key.into_owned();
            if !ALLOWED_QUERY.contains(&k.as_str()) || params.contains_key(&k) {
                return v4_bad_request(
                    method,
                    "Unknown or repeated diagnostic parameter",
                    path,
                    request_id,
                );
            }
            params.insert(k, value.into_owned());
        }
    }

    let kind = params.get("kind").map(String::as_str).unwrap_or("header");
    if !matches!(kind, "header" | "turn" | "chunk") {
        return v4_bad_request(
            method,
            "kind must be header, turn or chunk",
            path,
            request_id,
        );
    }
    if conv_id.trim().is_empty() {
        return v4_bad_request(method, "conversation_id is required", path, request_id);
    }

    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("kind".to_owned(), Value::String(kind.to_owned()));

    let mut parsed_ints: BTreeMap<&str, i64> = BTreeMap::new();
    for name in ["revision", "index", "offset", "limit"] {
        if let Some(raw) = params.get(name) {
            if raw.is_empty() || raw.len() > 18 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return v4_bad_request(
                    method,
                    &format!("{name} must be a non-negative integer"),
                    path,
                    request_id,
                );
            }
            let Ok(num) = raw.parse::<i64>() else {
                return v4_bad_request(
                    method,
                    &format!("{name} must be a non-negative integer"),
                    path,
                    request_id,
                );
            };
            parsed_ints.insert(name, num);
        }
    }

    let allowed_int = |name: &str| match kind {
        "header" => false,
        "turn" => matches!(name, "revision" | "index"),
        "chunk" => matches!(name, "revision" | "index" | "offset" | "limit"),
        _ => false,
    };
    for name in ["revision", "index", "offset", "limit"] {
        if let Some(&val) = parsed_ints.get(name) {
            if !allowed_int(name) || val < 0 {
                return v4_bad_request(
                    method,
                    &format!("invalid {name} for {kind} diagnostic read"),
                    path,
                    request_id,
                );
            }
            payload.insert(name.to_owned(), Value::from(val));
        }
    }

    if let Some(token) = params.get("source_token") {
        let valid_hex = token.len() == 64
            && token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if kind != "chunk" || !valid_hex {
            return v4_bad_request(
                method,
                "invalid source_token for diagnostic read",
                path,
                request_id,
            );
        }
        payload.insert("source_token".to_owned(), Value::String(token.clone()));
    }

    if kind != "header"
        && (!parsed_ints.contains_key("revision") || !parsed_ints.contains_key("index"))
    {
        return v4_bad_request(
            method,
            "revision and index are required for turn/chunk reads",
            path,
            request_id,
        );
    }
    if kind == "chunk" {
        if !parsed_ints.contains_key("offset") || !params.contains_key("source_token") {
            return v4_bad_request(
                method,
                "offset and source_token are required for chunk reads",
                path,
                request_id,
            );
        }
        if let Some(&lim) = parsed_ints.get("limit") {
            if !(1..=DIAGNOSTIC_CHUNK_BYTES).contains(&lim) {
                return v4_bad_request(
                    method,
                    &format!("limit must be between 1 and {DIAGNOSTIC_CHUNK_BYTES}"),
                    path,
                    request_id,
                );
            }
        } else {
            payload.insert("limit".to_owned(), Value::from(DIAGNOSTIC_CHUNK_BYTES));
        }
    }

    match routes.query("conversation.diagnostic", payload).await {
        Ok(Value::Null) => v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "diagnostic_conversation_not_found",
            "Conversation not found",
            path,
            request_id,
        ),
        Ok(result) => v4_conditional_read_response(method, headers, &result, request_id),
        Err(error) if error.code == "unknown_operation" => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "diagnostic_upgrade_required",
            "Bounded diagnostics require an updated storage service",
            path,
            request_id,
        ),
        Err(error) => v4_storage_problem(method, &error, path, request_id, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_id_matcher_excludes_reserved_routes() {
        for reserved in ["templates", "probe", "catpaw"] {
            assert!(match_route(&format!("/api/v4/providers/{reserved}")).is_none());
        }
        assert!(matches!(
            match_route("/api/v4/providers/openai"),
            Some(ModelRoutingRoute::ProviderGet(id)) if id == "openai"
        ));
    }

    #[test]
    fn provider_bundle_partitions_aggregate_cleanly() {
        let doc = json!({
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 2,
            "creators": [],
            "models": [],
            "providers": [
                {"provider_id": "p1", "display_name": "One"},
                {"provider_id": "p2", "display_name": "Two"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa1", "provider_id": "p1"},
                {"provider_access_id": "pa2", "provider_id": "p2"}
            ],
            "connections": [
                {"connection_id": "c1", "provider_access_id": "pa1"},
                {"connection_id": "c2", "provider_access_id": "pa2"}
            ],
            "credentials": [
                {"credential_id": "cr1", "provider_access_id": "pa1"}
            ],
            "offerings": [
                {"offering_id": "o1", "provider_access_id": "pa1"}
            ],
            "deployments": [
                {"deployment_id": "d1", "offering_id": "o1", "connection_id": "c1"},
                {"deployment_id": "d2", "offering_id": "o1", "connection_id": "c2"}
            ]
        });
        let bundle = provider_bundle(doc.as_object().unwrap(), "p1").unwrap();
        assert_eq!(bundle["provider"]["provider_id"], "p1");
        assert_eq!(bundle["provider_access"]["provider_access_id"], "pa1");
        assert_eq!(bundle["connections"].as_array().unwrap().len(), 1);
        assert_eq!(bundle["credentials"].as_array().unwrap().len(), 1);
        assert_eq!(bundle["offerings"].as_array().unwrap().len(), 1);
        assert_eq!(bundle["deployments"].as_array().unwrap().len(), 1);
        assert!(provider_bundle(doc.as_object().unwrap(), "missing").is_none());
    }

    /// Opt-in probe against one real `model_routing.get` row: the read
    /// projection and the admission/commit preparation must both accept the
    /// owner's current authority.
    #[test]
    #[ignore = "live probe: set TOFU_LIVE_MODEL_ROUTING and TOFU_PROJECT_ROOT"]
    fn live_authority_projects_and_reprepares() {
        let path = std::env::var("TOFU_LIVE_MODEL_ROUTING")
            .expect("set TOFU_LIVE_MODEL_ROUTING to a model_routing.get JSON row");
        let root =
            std::env::var("TOFU_PROJECT_ROOT").expect("set TOFU_PROJECT_ROOT to the checkout root");
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let document = raw["document"].as_object().unwrap().clone();
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let routes = crate::routes::NativeRoutes::with_store(std::sync::Arc::new(EmptyStore))
            .with_project_root(std::path::PathBuf::from(root));
        let (public, controls) = project_model_routing_document(&routes, &document);
        assert_eq!(public.get("subscription_accounts"), None);
        assert_eq!(public.get("subscription_tiers"), None);
        assert!(public["models"].as_array().unwrap().iter().any(|row| {
            row.get("official_pricing").is_some()
                || row.get("release_date").is_some()
                || row.get("list_pricing").is_some()
        }));
        assert!(controls.iter().all(Value::is_object));

        let inputs = projection_inputs(&routes);
        let current = Value::Object(document.clone());
        let release_dates = release_dates_for(&document);
        let pricing_rows = pricing_rows_for(&document, &inputs.official_pricing_rows);
        let pricing_model_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
        let retained =
            tofu_model_routing::subscriptions::retain_private_accounts(&current, &current, false)
                .unwrap();
        let retained =
            tofu_oauth::subscriptions::retain_private_tiers(&retained, &current, false).unwrap();
        let mut admitted = tofu_model_routing::registration::prepare_registration_document(
            &retained,
            &current,
            &inputs.defaults,
            &[],
            &release_dates,
            &pricing_rows,
            &pricing_model_ids,
            &inputs.media_facts,
            &BTreeSet::new(),
        )
        .unwrap();
        tofu_model_routing::revocation::record_explicit_revocations(&current, &mut admitted)
            .unwrap();
        tofu_model_routing::domain::normalize_document(&admitted, Some(321), &inputs.defaults, &[])
            .unwrap();
    }
}
