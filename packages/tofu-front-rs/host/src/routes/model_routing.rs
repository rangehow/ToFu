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
    if_none_match_matches, json_bytes_response, now_millis, percent_decode_segment,
    require_owner_id, tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, ApiStoragePort, NativeRoutes,
    RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_ENCODING, ETAG, IF_NONE_MATCH, RETRY_AFTER, VARY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};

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
// Evict-only retention bounds (AGENTS.md Principle 3 — never admission limits).
const PROJECTION_INPUTS_CACHE_CAP: usize = 64;
const PROJECTED_ROUTING_CACHE_CAP: usize = 128;
const OWNER_EPOCH_CACHE_CAP: usize = 1024;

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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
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

/// Exact filesystem metadata stamp for invalidation without TTLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    #[cfg(unix)]
    mtime_sec: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(not(unix))]
    modified_ns: Option<u128>,
}

pub(crate) fn file_stamp_from_meta(meta: &std::fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
    #[cfg(not(unix))]
    {
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        FileStamp {
            len: meta.len(),
            modified_ns,
        }
    }
}

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| file_stamp_from_meta(&meta))
}

fn read_to_string_with_stamp(path: &Path) -> (Option<FileStamp>, Option<String>) {
    use std::io::Read as _;

    let Ok(file) = crate::routes::database_panel::open_regular_nofollow(path) else {
        return (None, None);
    };
    let Ok(meta) = file.metadata() else {
        return (None, None);
    };
    let stamp = Some(file_stamp_from_meta(&meta));
    let limit = crate::MAX_NATIVE_JSON_BODY_BYTES;
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if meta.len() > limit_u64 {
        return (stamp, None);
    }
    let mut buf = Vec::new();
    if file
        .take(limit_u64.saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() > limit
    {
        return (stamp, None);
    }
    let Ok(text) = String::from_utf8(buf) else {
        return (stamp, None);
    };
    (stamp, Some(text))
}

pub(super) fn store_identity(routes: &NativeRoutes) -> (usize, Weak<dyn ApiStoragePort>) {
    let ptr = Arc::as_ptr(&routes.store.0) as *const () as usize;
    (ptr, Arc::downgrade(&routes.store.0))
}

pub(super) fn same_store(
    routes: &NativeRoutes,
    weak: &Weak<dyn ApiStoragePort>,
    ptr: usize,
) -> bool {
    let current_ptr = Arc::as_ptr(&routes.store.0) as *const () as usize;
    current_ptr == ptr
        && weak
            .upgrade()
            .is_some_and(|alive| (Arc::as_ptr(&alive) as *const () as usize) == current_ptr)
}

#[derive(Default)]
struct OwnerRoutingEpochs {
    map: HashMap<i64, u64>,
    floor: u64,
}

fn owner_routing_epochs() -> &'static RwLock<OwnerRoutingEpochs> {
    static EPOCHS: OnceLock<RwLock<OwnerRoutingEpochs>> = OnceLock::new();
    EPOCHS.get_or_init(|| RwLock::new(OwnerRoutingEpochs::default()))
}

fn next_routing_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::AcqRel)
}

pub(super) fn model_routing_epoch(owner_user_id: i64) -> u64 {
    let guard = owner_routing_epochs()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .map
        .get(&owner_user_id)
        .copied()
        .unwrap_or(guard.floor)
}

/// Advance the owner's monotonic invalidation epoch and evict cached projected
/// `/api/v4/model-routing` payloads for that owner.
pub(super) fn bump_model_routing_epoch(owner_user_id: i64) {
    let next = next_routing_epoch();
    {
        let mut guard = owner_routing_epochs()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.map.contains_key(&owner_user_id) && guard.map.len() >= OWNER_EPOCH_CACHE_CAP {
            if let Some((oldest_owner, oldest_epoch)) = guard
                .map
                .iter()
                .min_by_key(|(_, epoch)| **epoch)
                .map(|(k, v)| (*k, *v))
            {
                guard.map.remove(&oldest_owner);
                guard.floor = guard.floor.max(oldest_epoch);
            }
        }
        guard.map.insert(owner_user_id, next);
    }
    let mut cache = projected_routing_cache()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    cache.retain(|(_, owner, _), entry| *owner != owner_user_id && entry.store.strong_count() > 0);
}

type OverlayVersionKey = Option<(String, String, String, usize)>;

fn overlay_version_key(
    overlay: Option<&Arc<tofu_model_routing::catalog_overlay::CatalogOverlay>>,
) -> OverlayVersionKey {
    overlay.map(|o| {
        (
            o.catalog_version.clone(),
            o.published_at.clone(),
            o.verified_key_id.clone(),
            Arc::as_ptr(o) as usize,
        )
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ProjectionInputsKey {
    project_root: PathBuf,
    defaults_stamp: Option<FileStamp>,
    media_facts_stamp: Option<FileStamp>,
    pricing_digest: [u8; 32],
    pricing_overlay_version: Option<String>,
    overlay_version: OverlayVersionKey,
}

struct CachedProjectionInputs {
    key: ProjectionInputsKey,
    inputs: Arc<ProjectionInputs>,
    access_seq: AtomicU64,
}

fn projection_inputs_cache() -> &'static RwLock<HashMap<PathBuf, CachedProjectionInputs>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedProjectionInputs>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn next_cache_access_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn projection_inputs_key_with_overlay(
    project_root: &Path,
    overlay: Option<&Arc<tofu_model_routing::catalog_overlay::CatalogOverlay>>,
) -> ProjectionInputsKey {
    let defaults_path = project_root.join("lib/model_info/model_inference_defaults.json");
    let media_path = project_root.join("lib/model_info/media_model_facts.json");
    ProjectionInputsKey {
        project_root: project_root.to_path_buf(),
        defaults_stamp: file_stamp(&defaults_path),
        media_facts_stamp: file_stamp(&media_path),
        pricing_digest: tofu_core_utils::pricing::effective_pricing_tables_digest(),
        pricing_overlay_version: tofu_core_utils::pricing::active_pricing_overlay_version(),
        overlay_version: overlay_version_key(overlay),
    }
}

pub(super) fn projection_inputs_key(project_root: &Path) -> ProjectionInputsKey {
    let overlay = tofu_model_routing::catalog_overlay::active_catalog_overlay();
    projection_inputs_key_with_overlay(project_root, overlay.as_ref())
}

/// Projection inputs the retired Python read-boundary used to gather from
/// `lib/model_info` and `lib/pricing`. The maintained data files and the
/// embedded pricing tables stay the authorities; this only loads them.
#[derive(Clone)]
pub(crate) struct ProjectionInputs {
    pub(crate) defaults: tofu_model_routing::model_defaults::ModelDefaultsTable,
    pub(crate) official_pricing_rows: Map<String, Value>,
    pub(crate) media_facts: BTreeMap<(String, String), Value>,
}

pub(super) fn projection_inputs_cached_at(
    project_root: &Path,
) -> (ProjectionInputsKey, Arc<ProjectionInputs>) {
    let overlay = tofu_model_routing::catalog_overlay::active_catalog_overlay();
    let probe_key = projection_inputs_key_with_overlay(project_root, overlay.as_ref());
    {
        let guard = projection_inputs_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(project_root) {
            if entry.key == probe_key {
                entry
                    .access_seq
                    .store(next_cache_access_seq(), Ordering::Relaxed);
                return (probe_key, Arc::clone(&entry.inputs));
            }
        }
    }

    let defaults_path = project_root.join("lib/model_info/model_inference_defaults.json");
    let (defaults_stamp, defaults_text) = read_to_string_with_stamp(&defaults_path);
    let mut defaults = defaults_text
        .and_then(|text| tofu_model_routing::model_defaults::ModelDefaultsTable::parse(&text).ok())
        .unwrap_or_default();

    let pricing_digest_before = tofu_core_utils::pricing::effective_pricing_tables_digest();
    let official_pricing_rows = tofu_core_utils::pricing::effective_pricing_tables()
        .get("model_pricing")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pricing_overlay_version = tofu_core_utils::pricing::active_pricing_overlay_version();
    let pricing_digest_after = tofu_core_utils::pricing::effective_pricing_tables_digest();

    let media_path = project_root.join("lib/model_info/media_model_facts.json");
    let (media_facts_stamp, media_text) = read_to_string_with_stamp(&media_path);
    let mut media_facts = BTreeMap::new();
    if let Some(rows) = media_text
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
    if let Some(active) = overlay.as_ref() {
        defaults = active.merged_defaults(&defaults);
        media_facts = active.merged_media_facts(&media_facts);
    }

    let actual_key = ProjectionInputsKey {
        project_root: project_root.to_path_buf(),
        defaults_stamp,
        media_facts_stamp,
        pricing_digest: pricing_digest_after,
        pricing_overlay_version,
        overlay_version: overlay_version_key(overlay.as_ref()),
    };
    let inputs = Arc::new(ProjectionInputs {
        defaults,
        official_pricing_rows,
        media_facts,
    });
    if pricing_digest_before == pricing_digest_after {
        let mut guard = projection_inputs_cache()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(project_root) && guard.len() >= PROJECTION_INPUTS_CACHE_CAP {
            if let Some(evict_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.access_seq.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            {
                guard.remove(&evict_key);
            }
        }
        guard.insert(
            project_root.to_path_buf(),
            CachedProjectionInputs {
                key: actual_key.clone(),
                inputs: Arc::clone(&inputs),
                access_seq: AtomicU64::new(next_cache_access_seq()),
            },
        );
    }
    (actual_key, inputs)
}

pub(crate) fn projection_inputs(routes: &NativeRoutes) -> ProjectionInputs {
    let root = routes.project_root();
    projection_inputs_cached_at(&root).1.as_ref().clone()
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
    let root = routes.project_root();
    let (_, inputs) = projection_inputs_cached_at(&root);
    project_owned_model_routing_document(
        Value::Object(document.clone()),
        &inputs,
        excluded_connection_ids,
    )
}

fn project_owned_model_routing_document(
    raw: Value,
    inputs: &ProjectionInputs,
    excluded_connection_ids: &BTreeSet<String>,
) -> (Map<String, Value>, Vec<Value>) {
    let Some(document) = raw.as_object() else {
        return (Map::new(), Vec::new());
    };
    let release_dates = release_dates_for(document);
    let pricing_rows = pricing_rows_for(document, &inputs.official_pricing_rows);
    let (projected, controls) =
        match tofu_model_routing::domain::normalize_document(&raw, None, &inputs.defaults, &[]) {
            Ok(normalized) => {
                let projected = tofu_model_routing::registration::project_normalized_document(
                    normalized.clone(),
                    &release_dates,
                    &pricing_rows,
                    &inputs.media_facts,
                );
                let controls =
                    tofu_model_routing::selection::CompiledAuthority::from_normalized(normalized)
                        .and_then(|authority| {
                            tofu_model_routing::controls::reasoning_controls_with_authority(
                                &raw,
                                &authority,
                                &BTreeSet::new(),
                                false,
                                crate::routes::now_seconds(),
                                excluded_connection_ids,
                            )
                        })
                        .map(|(rows, _resolved)| rows)
                        .unwrap_or_default();
                (projected, controls)
            }
            Err(_) => (
                tofu_model_routing::registration::project_normalized_document(
                    raw,
                    &release_dates,
                    &pricing_rows,
                    &inputs.media_facts,
                ),
                Vec::new(),
            ),
        };
    let mut public_document = match projected {
        Value::Object(obj) => obj,
        _ => Map::new(),
    };
    public_document.remove("subscription_accounts");
    public_document.remove("subscription_tiers");
    (public_document, controls)
}

type ProjectedSlotKey = (usize, i64, String);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectedRoutingKey {
    owner_id: i64,
    tenant_id: String,
    revision: i64,
    inputs_key: ProjectionInputsKey,
    excluded_connection_ids: BTreeSet<String>,
    routing_epoch: u64,
}

struct CachedProjectedPayload {
    sorted_data_json: Bytes,
    etag_tag: String,
}

struct CachedProjectedEntry {
    store: Weak<dyn ApiStoragePort>,
    store_ptr: usize,
    key: ProjectedRoutingKey,
    payload: Arc<CachedProjectedPayload>,
    access_seq: AtomicU64,
}

fn projected_routing_cache() -> &'static RwLock<HashMap<ProjectedSlotKey, CachedProjectedEntry>> {
    static CACHE: OnceLock<RwLock<HashMap<ProjectedSlotKey, CachedProjectedEntry>>> =
        OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

#[cfg(test)]
fn test_projection_runs() -> &'static std::sync::Mutex<HashMap<ProjectedSlotKey, u64>> {
    static RUNS: OnceLock<std::sync::Mutex<HashMap<ProjectedSlotKey, u64>>> = OnceLock::new();
    RUNS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn record_projection_run(store_ptr: usize, owner_id: i64, tenant_id: &str) {
    let mut guard = test_projection_runs()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard
        .entry((store_ptr, owner_id, tenant_id.to_owned()))
        .or_insert(0) += 1;
}

#[cfg(test)]
fn projection_run_count(routes: &NativeRoutes, owner_id: i64, tenant_id: &str) -> u64 {
    let (store_ptr, _) = store_identity(routes);
    test_projection_runs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(store_ptr, owner_id, tenant_id.to_owned()))
        .copied()
        .unwrap_or(0)
}

async fn unavailable_local_cli_connections(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    stored_row: &Value,
    document: &Map<String, Value>,
) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    let Some(connections) = document.get("connections").and_then(Value::as_array) else {
        return excluded;
    };
    if connections.is_empty() {
        return excluded;
    }
    let can_host = principal.is_some_and(|ctx| {
        ctx.has_scope("admin") && super::oauth::supports_antigravity(routes, ctx)
    });
    let mut engine_cli_ready: Option<bool> = None;
    let mut opencode_ready: Option<bool> = None;
    let mut antigravity_ready: Option<bool> = None;
    let mut codex_usable: Option<bool> = None;
    let codex_access_ids: BTreeSet<&str> = if can_host {
        document
            .get("provider_accesses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter(|a| a.get("provider_id").and_then(Value::as_str) == Some("oauth_codex"))
            .filter_map(|a| a.get("provider_access_id").and_then(Value::as_str))
            .collect()
    } else {
        BTreeSet::new()
    };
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
                        let engine_ok = if let Some(cached) = engine_cli_ready {
                            cached
                        } else {
                            let ok = super::oauth::opencode_turn_ready(routes).await;
                            engine_cli_ready = Some(ok);
                            ok
                        };
                        let ok = engine_ok && tofu_oauth::opencode::find_cli().is_some();
                        opencode_ready = Some(ok);
                        ok
                    }
                }
                "antigravity" => {
                    if let Some(cached) = antigravity_ready {
                        cached
                    } else {
                        let ok = tofu_oauth::antigravity::find_cli().is_some()
                            && tofu_oauth::antigravity::verified_account(stored_row).is_some()
                            && super::oauth::antigravity_turn_ready(routes).await;
                        antigravity_ready = Some(ok);
                        ok
                    }
                }
                // Subscriptions with direct native OAuth HTTP (`oauth_codex`,
                // `oauth_claude`) are served natively rather than bridged
                // through an external CLI subprocess in chat routing.
                "codex" | "claude" => false,
                other => {
                    if let Some(spec) =
                        tofu_agent_runtime::registry::find_spec_by_subscription(other)
                    {
                        let engine_ok = if let Some(cached) = engine_cli_ready {
                            cached
                        } else {
                            let ok = super::oauth::opencode_turn_ready(routes).await;
                            engine_cli_ready = Some(ok);
                            ok
                        };
                        engine_ok
                            && tofu_agent_runtime::registry::find_cli_executable(spec).is_some()
                    } else {
                        false
                    }
                }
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

/// Extract the stored model-routing document or seed a valid empty v2 document
/// when storage returned `null` or an uninitialized `{ revision: 0, document: {} }`.
/// Non-empty malformed documents still fail closed with `None`.
pub(super) fn stored_or_empty_document(row: &Value) -> Option<(i64, Value)> {
    if row.is_null() {
        return Some((0, empty_model_routing_document(0)));
    }
    if let Some((revision, doc)) = validate_stored_document(row) {
        return Some((revision, Value::Object(doc.clone())));
    }
    let obj = row.as_object()?;
    let revision = obj.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let doc_empty = match obj.get("document") {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.is_empty(),
        _ => false,
    };
    if revision == 0 && doc_empty {
        return Some((0, empty_model_routing_document(0)));
    }
    None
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

async fn load_model_routing_row(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner_id: i64,
    tenant_id: &str,
) -> Result<Value, RouteStorageError> {
    let mut row = routes
        .query(
            "model_routing.get",
            model_routing_boundary(owner_id, tenant_id),
        )
        .await?;
    if tenant_id.is_empty() {
        row = super::oauth::sync_cached_local_cli_catalogs(routes, principal, row).await;
    }
    let epoch_before = model_routing_epoch(owner_id);
    super::model_catalog_sync::ensure_owner_builtin_catalog_reconciled(routes, owner_id, tenant_id)
        .await;
    super::model_catalog_sync::maybe_spawn_background_auto_discovery(routes, owner_id, tenant_id);
    if model_routing_epoch(owner_id) != epoch_before {
        row = routes
            .query(
                "model_routing.get",
                model_routing_boundary(owner_id, tenant_id),
            )
            .await?;
    }
    Ok(row)
}

async fn extract_cached_v4_payload(response: Response<BoxBody>) -> Option<CachedProjectedPayload> {
    const PREFIX: &[u8] = b"{\"data\":";
    const SUFFIX_MARKER: &[u8] = b",\"meta\":{\"requestId\":\"unassigned\",\"serverTimeMs\":";
    let etag_tag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("W/\""))
        .and_then(|s| s.strip_suffix('"'))
        .map(str::to_owned)?;
    let bytes = response.into_body().collect().await.ok()?.to_bytes();
    if !bytes.starts_with(PREFIX) {
        return None;
    }
    let marker_pos = bytes
        .windows(SUFFIX_MARKER.len())
        .rposition(|window| window == SUFFIX_MARKER)?;
    if marker_pos < PREFIX.len() {
        return None;
    }
    let tail = bytes.get(marker_pos + SUFFIX_MARKER.len()..)?;
    let digits = tail.strip_suffix(b"}}")?;
    let numeric = digits.strip_prefix(b"-").unwrap_or(digits);
    if numeric.is_empty() || !numeric.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(CachedProjectedPayload {
        sorted_data_json: bytes.slice(PREFIX.len()..marker_pos),
        etag_tag,
    })
}

fn cached_v4_conditional_read_response(
    method: &Method,
    headers: &HeaderMap,
    cached: &CachedProjectedPayload,
    request_id: &str,
) -> Response<BoxBody> {
    let weak_etag = format!("W/\"{}\"", cached.etag_tag);
    if headers.contains_key(IF_NONE_MATCH) && if_none_match_matches(headers, &cached.etag_tag, true)
    {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(value) = HeaderValue::from_str(&weak_etag) {
            response.headers_mut().insert(ETAG, value);
        }
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
        return response;
    }
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let mut raw_body = Vec::with_capacity(cached.sorted_data_json.len() + rid.len() + 64);
    raw_body.extend_from_slice(b"{\"data\":");
    raw_body.extend_from_slice(&cached.sorted_data_json);
    raw_body.extend_from_slice(b",\"meta\":{\"requestId\":");
    let _ = serde_json::to_writer(&mut raw_body, rid);
    raw_body.extend_from_slice(b",\"serverTimeMs\":");
    let _ = std::io::Write::write_fmt(&mut raw_body, format_args!("{}", now_millis()));
    raw_body.extend_from_slice(b"}}");
    let mut extra = Vec::with_capacity(3);
    if let Ok(value) = HeaderValue::from_str(&weak_etag) {
        extra.push((ETAG, value));
    }
    extra.push((VARY, HeaderValue::from_static("Accept-Encoding")));
    let body: Bytes = if crate::static_http::accepts_gzip(headers) {
        if let Some(gz) = crate::static_http::gzip_if_smaller(&raw_body) {
            extra.push((CONTENT_ENCODING, HeaderValue::from_static("gzip")));
            gz
        } else {
            Bytes::from(raw_body)
        }
    } else {
        Bytes::from(raw_body)
    };
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-cache"),
        &extra,
    )
}

async fn handle_get_model_routing(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    handle_get_model_routing_inner(routes, method, headers, principal, request_id, false)
        .await
        .0
}

/// Serve `GET` / `HEAD /api/v4/model-routing` and also return the minimal
/// `offerings` / `subscription_accounts` snapshot when `load_model_routing_row`
/// runs with an empty `tenant_id` (including on a projected-payload cache hit,
/// because `load_model_routing_row` runs before the cache lookup and
/// `server_config` needs `subscription_accounts`, which projection strips).
/// Returns `None` for non-empty tenants or when loading/validation fails.
#[inline(never)]
pub(super) fn handle_get_model_routing_with_raw<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = (Option<Response<BoxBody>>, Option<Value>)> + Send + 'a>,
> {
    Box::pin(handle_get_model_routing_inner(
        routes, method, headers, principal, request_id, true,
    ))
}

async fn handle_get_model_routing_inner(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    capture_raw: bool,
) -> (Option<Response<BoxBody>>, Option<Value>) {
    let instance = "/api/v4/model-routing";
    let Some(owner_id) = require_owner_id(principal) else {
        return (
            Some(v4_not_found(
                method,
                "Model routing authority not found",
                instance,
                request_id,
            )),
            None,
        );
    };
    let tenant_id = tenant_id_str(principal);
    let mut row = match load_model_routing_row(routes, principal, owner_id, &tenant_id).await {
        Ok(val) => val,
        Err(_) => {
            return (
                Some(model_routing_unavailable_response(
                    method, instance, request_id,
                )),
                None,
            );
        }
    };
    let captured_raw =
        (capture_raw && tenant_id.is_empty()).then(|| super::oauth::minimal_routing_snapshot(&row));
    if row.is_null() {
        let data = json!({
            "metadata_inheritance_supported": true,
            "model_routing": empty_model_routing_document(0),
            "reasoning_controls": [],
            "revision": 0,
        });
        return (
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            )),
            captured_raw,
        );
    }

    let Some((revision, doc)) = validate_stored_document(&row) else {
        return (
            Some(model_routing_unavailable_response(
                method, instance, request_id,
            )),
            None,
        );
    };
    let excluded = unavailable_local_cli_connections(routes, principal, &row, doc).await;
    let project_root = routes.project_root();
    let inputs_key = projection_inputs_key(&project_root);
    let routing_epoch = model_routing_epoch(owner_id);
    let (store_ptr, store_weak) = store_identity(routes);
    let slot_key = (store_ptr, owner_id, tenant_id.clone());
    let probe_key = ProjectedRoutingKey {
        owner_id,
        tenant_id: tenant_id.clone(),
        revision,
        inputs_key,
        excluded_connection_ids: excluded.clone(),
        routing_epoch,
    };
    {
        let guard = projected_routing_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&slot_key) {
            if same_store(routes, &entry.store, entry.store_ptr) && entry.key == probe_key {
                entry
                    .access_seq
                    .store(next_cache_access_seq(), Ordering::Relaxed);
                let cached = Arc::clone(&entry.payload);
                drop(guard);
                return (
                    Some(cached_v4_conditional_read_response(
                        method, headers, &cached, request_id,
                    )),
                    captured_raw,
                );
            }
        }
    }

    let Some(doc_value) = row.as_object_mut().and_then(|obj| obj.remove("document")) else {
        return (
            Some(model_routing_unavailable_response(
                method, instance, request_id,
            )),
            None,
        );
    };
    #[cfg(test)]
    record_projection_run(store_ptr, owner_id, &tenant_id);
    let excluded_for_task = excluded;
    let Ok((actual_inputs_key, overlay_after, template_response)) =
        crate::spawn_blocking(move || {
            let (actual_inputs_key, inputs) = projection_inputs_cached_at(&project_root);
            let (public_doc, reasoning_controls) =
                project_owned_model_routing_document(doc_value, &inputs, &excluded_for_task);
            let overlay_after = overlay_version_key(
                tofu_model_routing::catalog_overlay::active_catalog_overlay().as_ref(),
            );
            let data = json!({
                "metadata_inheritance_supported": true,
                "model_routing": Value::Object(public_doc),
                "reasoning_controls": reasoning_controls,
                "revision": revision,
            });
            let template_response =
                v4_conditional_read_response(&Method::GET, &HeaderMap::new(), &data, "");
            (actual_inputs_key, overlay_after, template_response)
        })
        .await
    else {
        return (
            Some(model_routing_unavailable_response(
                method, instance, request_id,
            )),
            None,
        );
    };
    let Some(cached_payload) = extract_cached_v4_payload(template_response).await else {
        return (
            Some(model_routing_unavailable_response(
                method, instance, request_id,
            )),
            None,
        );
    };
    let cached = Arc::new(cached_payload);
    if actual_inputs_key.overlay_version == overlay_after
        && model_routing_epoch(owner_id) == routing_epoch
    {
        let mut store_key = probe_key;
        store_key.inputs_key = actual_inputs_key;
        let mut guard = projected_routing_cache()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&slot_key) && guard.len() >= PROJECTED_ROUTING_CACHE_CAP {
            guard.retain(|_, entry| entry.store.strong_count() > 0);
            if guard.len() >= PROJECTED_ROUTING_CACHE_CAP {
                if let Some(evict_key) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.access_seq.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&evict_key);
                }
            }
        }
        guard.insert(
            slot_key,
            CachedProjectedEntry {
                store: store_weak,
                store_ptr,
                key: store_key,
                payload: Arc::clone(&cached),
                access_seq: AtomicU64::new(next_cache_access_seq()),
            },
        );
    }
    (
        Some(cached_v4_conditional_read_response(
            method, headers, &cached, request_id,
        )),
        captured_raw,
    )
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
    let row = match load_model_routing_row(routes, principal, owner_id, &tenant_id).await {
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
    let row = match load_model_routing_row(routes, principal, owner_id, &tenant_id).await {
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
    use crate::routes::model_catalog_sync::CATALOG_TEST_LOCK;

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

    struct RecordingRoutingStore {
        state: std::sync::Mutex<HashMap<(i64, String), Value>>,
        get_count: AtomicU64,
        commit_count: AtomicU64,
    }

    impl RecordingRoutingStore {
        fn new() -> Self {
            Self {
                state: std::sync::Mutex::new(HashMap::new()),
                get_count: AtomicU64::new(0),
                commit_count: AtomicU64::new(0),
            }
        }

        fn set_row(&self, owner: i64, tenant: &str, row: Value) {
            self.state
                .lock()
                .unwrap()
                .insert((owner, tenant.to_owned()), row);
        }

        fn reset_counts(&self) {
            self.get_count.store(0, Ordering::SeqCst);
            self.commit_count.store(0, Ordering::SeqCst);
        }
    }

    impl crate::routes::ApiStoragePort for RecordingRoutingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            if operation == "model_routing.get" {
                self.get_count.fetch_add(1, Ordering::SeqCst);
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                return Ok(self
                    .state
                    .lock()
                    .unwrap()
                    .get(&(owner, tenant))
                    .cloned()
                    .unwrap_or(Value::Null));
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            if operation == "model_routing.commit" {
                self.commit_count.fetch_add(1, Ordering::SeqCst);
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let doc = payload.get("document").cloned().unwrap_or(Value::Null);
                let rev = doc.get("revision").and_then(Value::as_i64).unwrap_or(0);
                let row = json!({"revision": rev, "document": doc});
                self.state
                    .lock()
                    .unwrap()
                    .insert((owner, tenant), row.clone());
                return Ok(row);
            }
            Ok(Value::Null)
        }
    }

    fn test_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: "test-key".to_owned(),
            name: "test".to_owned(),
            scopes: BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: true,
            owner_user_id: Some(owner_id),
            account_user_id: format!("u{owner_id}"),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    fn sample_routing_row(revision: i64, display_name: &str, verified_ag: bool) -> Value {
        let mut doc = json!({
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": revision,
            "creators": [{"creator_id": "acme", "name": "Acme"}],
            "models": [{
                "creator_id": "acme",
                "model_id": "alpha",
                "display_name": display_name,
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 1,
                "lifecycle": "active"
            }],
            "providers": [],
            "provider_accesses": [],
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": []
        });
        if verified_ag {
            let bound = tofu_oauth::accounts::accounts_bind_local_cli(
                &[],
                "antigravity",
                "test-antigravity-subject",
                4_102_444_800.0,
            )
            .unwrap();
            doc["subscription_accounts"] = bound["rows"].clone();
        }
        json!({"revision": revision, "document": doc})
    }

    async fn read_body_bytes(resp: Response<BoxBody>) -> Bytes {
        resp.into_body().collect().await.unwrap().to_bytes()
    }

    fn strip_server_time_ms(body: &[u8]) -> Value {
        let mut val: Value = serde_json::from_slice(body).unwrap();
        val["meta"]["serverTimeMs"] = json!(0);
        val
    }

    fn extract_raw_data_slice(body: &[u8]) -> &[u8] {
        let rest = body.strip_prefix(b"{\"data\":").unwrap();
        let pos = rest
            .windows(b",\"meta\":".len())
            .rposition(|w| w == b",\"meta\":")
            .unwrap();
        &rest[..pos]
    }

    #[tokio::test]
    async fn model_routing_cache_hits_and_exact_invalidations() {
        let _catalog = CATALOG_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let model_info_dir = tmp.path().join("lib/model_info");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&model_info_dir).unwrap();
        let defaults_path = model_info_dir.join("model_inference_defaults.json");
        std::fs::write(
            &defaults_path,
            r#"{"contract_version":"tofu.model-inference-defaults/v1","models":[]}"#,
        )
        .unwrap();

        let store = Arc::new(RecordingRoutingStore::new());
        let owner_a = 9_100_001;
        let owner_b = 9_100_002;
        store.set_row(
            owner_a,
            "tenant-a",
            sample_routing_row(1, "Alpha One", false),
        );
        store.set_row(
            owner_a,
            "tenant-b",
            sample_routing_row(1, "Alpha TenantB", false),
        );
        store.set_row(
            owner_b,
            "tenant-a",
            sample_routing_row(1, "Beta One", false),
        );

        let routes = NativeRoutes::with_store(store.clone())
            .with_project_root(tmp.path().to_path_buf())
            .with_data_dir(data_dir);
        let p_a = test_principal(owner_a, Some("tenant-a"));
        let p_b_tenant = test_principal(owner_a, Some("tenant-b"));
        let p_other_owner = test_principal(owner_b, Some("tenant-a"));

        // `projection_inputs_cached_at` returns the exact same Arc when stamps match.
        let (_, inputs1) = projection_inputs_cached_at(tmp.path());
        let (_, inputs2) = projection_inputs_cached_at(tmp.path());
        assert!(Arc::ptr_eq(&inputs1, &inputs2));

        // Cold miss -> projects once and matches direct `v4_conditional_read_response`.
        let resp1 = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_a),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let etag1 = resp1
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let body1 = read_body_bytes(resp1).await;
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);

        let raw_row = sample_routing_row(1, "Alpha One", false);
        let (exp_doc, exp_controls) =
            project_model_routing_document(&routes, raw_row["document"].as_object().unwrap());
        let exp_resp = v4_conditional_read_response(
            &Method::GET,
            &HeaderMap::new(),
            &json!({
                "metadata_inheritance_supported": true,
                "model_routing": Value::Object(exp_doc),
                "reasoning_controls": exp_controls,
                "revision": 1,
            }),
            "req-1",
        );
        assert_eq!(
            exp_resp.headers().get(ETAG).unwrap().to_str().unwrap(),
            etag1
        );
        let exp_body = read_body_bytes(exp_resp).await;
        assert_eq!(
            extract_raw_data_slice(&body1),
            extract_raw_data_slice(&exp_body)
        );
        assert_eq!(
            strip_server_time_ms(&body1),
            strip_server_time_ms(&exp_body)
        );

        // Warm hit -> byte-identical `data`, single `model_routing.get`, no re-projection.
        store.reset_counts();
        let resp2 = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_a),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(resp2.headers().get(ETAG).unwrap().to_str().unwrap(), etag1);
        let body2 = read_body_bytes(resp2).await;
        assert_eq!(
            extract_raw_data_slice(&body2),
            extract_raw_data_slice(&body1)
        );
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);
        assert_eq!(store.get_count.load(Ordering::SeqCst), 1);

        // Conditional `If-None-Match` -> `304 Not Modified` without re-projecting.
        let mut inm = HeaderMap::new();
        inm.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag1).unwrap());
        let resp304 = handle_get_model_routing(&routes, &Method::GET, &inm, Some(&p_a), "req-3")
            .await
            .unwrap();
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp304.headers().get(ETAG).unwrap().to_str().unwrap(),
            etag1
        );
        assert!(read_body_bytes(resp304).await.is_empty());
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);

        // Multi-tenant isolation: same owner_id, different tenant_id must not collide.
        let resp_tb = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_b_tenant),
            "req-tb",
        )
        .await
        .unwrap();
        let body_tb: Value = serde_json::from_slice(&read_body_bytes(resp_tb).await).unwrap();
        assert_eq!(
            body_tb["data"]["model_routing"]["models"][0]["display_name"],
            "Alpha TenantB"
        );

        // Warm other owner to confirm per-owner invalidation isolation.
        let _ = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_other_owner),
            "req-b",
        )
        .await
        .unwrap();
        assert_eq!(projection_run_count(&routes, owner_b, "tenant-a"), 1);

        // 1. Invalidate via revision bump.
        store.set_row(
            owner_a,
            "tenant-a",
            sample_routing_row(2, "Alpha Two", false),
        );
        let resp_rev2 = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_a),
            "req-r2",
        )
        .await
        .unwrap();
        let val_rev2: Value = serde_json::from_slice(&read_body_bytes(resp_rev2).await).unwrap();
        assert_eq!(val_rev2["data"]["revision"], 2);
        assert_eq!(
            val_rev2["data"]["model_routing"]["models"][0]["display_name"],
            "Alpha Two"
        );
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 2);

        // 2. Invalidate via `notify_model_routing_changed` even without bumping revision.
        store.set_row(
            owner_a,
            "tenant-a",
            sample_routing_row(2, "Alpha Notified", false),
        );
        routes.notify_model_routing_changed(owner_a);
        let resp_notified = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_a),
            "req-n",
        )
        .await
        .unwrap();
        let val_notified: Value =
            serde_json::from_slice(&read_body_bytes(resp_notified).await).unwrap();
        assert_eq!(
            val_notified["data"]["model_routing"]["models"][0]["display_name"],
            "Alpha Notified"
        );
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 3);
        // Other owner's cache stayed warm.
        let _ = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_other_owner),
            "req-b2",
        )
        .await
        .unwrap();
        assert_eq!(projection_run_count(&routes, owner_b, "tenant-a"), 1);

        // 3. Invalidate via `model_inference_defaults.json` stamp change.
        std::fs::write(
            &defaults_path,
            r#"{"contract_version":"tofu.model-inference-defaults/v1","models":[{"creator_id":"acme","model_id":"alpha","inference_profile":{"reasoning":{"support":"unsupported"}}}]}"#,
        )
        .unwrap();
        let (_, inputs3) = projection_inputs_cached_at(tmp.path());
        assert!(!Arc::ptr_eq(&inputs1, &inputs3));
        let _ = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&p_a),
            "req-d",
        )
        .await
        .unwrap();
        assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_cached_local_cli_catalogs_skips_unchanged_and_shares_single_get() {
        // A signed sync in another test invalidates the global overlays
        // between the warm request and the one-read assertion.
        let _catalog = CATALOG_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let cache_dir = data_dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let ag_cache = cache_dir.join(format!(
            "antigravity_u{}.json",
            crate::auth::PERSONAL_USER_ID
        ));
        std::fs::write(
            &ag_cache,
            serde_json::to_vec(&json!({
                "subscription": "antigravity",
                "models": [{"id": "ag-model-1", "name": "AG One"}]
            }))
            .unwrap(),
        )
        .unwrap();

        let owner = crate::auth::PERSONAL_USER_ID;
        let store = Arc::new(RecordingRoutingStore::new());
        let mut initial_doc = empty_model_routing_document(1);
        initial_doc["subscription_accounts"] = tofu_oauth::accounts::accounts_bind_local_cli(
            &[],
            "antigravity",
            "test-antigravity-subject",
            4_102_444_800.0,
        )
        .unwrap()["rows"]
            .clone();
        tofu_model_routing::domain::normalize_document(
            &initial_doc,
            Some(1),
            &tofu_model_routing::model_defaults::ModelDefaultsTable::default(),
            &[],
        )
        .unwrap();
        let initial_row = json!({"revision": 1, "document": initial_doc});
        store.set_row(owner, "", initial_row.clone());

        let routes = NativeRoutes::with_store(store.clone())
            .with_project_root(tmp.path().to_path_buf())
            .with_data_dir(data_dir);
        let principal = test_principal(owner, None);

        // First call syncs antigravity catalog using the passed-in row (0 extra gets!).
        store.reset_counts();
        let after1 = crate::routes::oauth::sync_cached_local_cli_catalogs(
            &routes,
            Some(&principal),
            initial_row,
        )
        .await;
        assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
            1
        );

        // Second call with unchanged cache file & revision hits skip-cache (0 gets, 0 runs).
        let after2 = crate::routes::oauth::sync_cached_local_cli_catalogs(
            &routes,
            Some(&principal),
            after1.clone(),
        )
        .await;
        assert_eq!(after2["revision"], after1["revision"]);
        assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
            1
        );

        // Editing `antigravity_u1.json` immediately invalidates the skip-cache and re-syncs.
        std::fs::write(
            &ag_cache,
            serde_json::to_vec(&json!({
                "subscription": "antigravity",
                "models": [
                    {"id": "ag-model-1", "name": "AG One"},
                    {"id": "ag-model-2", "name": "AG Two Extended"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let after3 =
            crate::routes::oauth::sync_cached_local_cli_catalogs(&routes, Some(&principal), after2)
                .await;
        assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
            2
        );
        assert_eq!(after3["revision"].as_i64(), Some(3));
        assert_eq!(store.commit_count.load(Ordering::SeqCst), 2);

        // End-to-end `handle_get_model_routing` issues only 1 `model_routing.get` once warm.
        let _ = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&principal),
            "warm",
        )
        .await
        .unwrap();
        store.reset_counts();
        let _ = handle_get_model_routing(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&principal),
            "hit",
        )
        .await
        .unwrap();
        assert_eq!(store.get_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn handle_get_model_routing_with_raw_returns_snapshot_for_empty_tenant_only() {
        let _catalog = CATALOG_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(RecordingRoutingStore::new());
        let owner = 9_100_051;
        let owner_empty = 9_100_052;
        store.set_row(owner, "", sample_routing_row(1, "Alpha Raw", true));
        store.set_row(
            owner,
            "tenant-x",
            sample_routing_row(1, "Alpha TenantX", true),
        );

        let routes = NativeRoutes::with_store(store)
            .with_project_root(tmp.path().to_path_buf())
            .with_data_dir(data_dir);
        let personal = test_principal(owner, None);
        let tenant = test_principal(owner, Some("tenant-x"));
        let missing = test_principal(owner_empty, None);

        // Cache miss with empty tenant returns minimal snapshot (offerings + accounts, no credentials).
        let (resp_miss, raw_miss) = handle_get_model_routing_with_raw(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&personal),
            "req-raw-miss",
        )
        .await;
        assert_eq!(resp_miss.unwrap().status(), StatusCode::OK);
        assert_eq!(projection_run_count(&routes, owner, ""), 1);
        let raw_miss = raw_miss.unwrap();
        assert!(raw_miss["document"]["offerings"].is_array());
        assert!(raw_miss["document"]["subscription_accounts"].is_array());
        assert!(raw_miss["document"].get("credentials").is_none());

        // Projection-cache hit with empty tenant still returns the snapshot because
        // `load_model_routing_row` runs before the cache lookup.
        let (resp_hit, raw_hit) = handle_get_model_routing_with_raw(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&personal),
            "req-raw-hit",
        )
        .await;
        assert_eq!(resp_hit.unwrap().status(), StatusCode::OK);
        assert_eq!(projection_run_count(&routes, owner, ""), 1);
        assert_eq!(raw_hit.unwrap(), raw_miss);

        // Non-empty tenant skips raw snapshot capture.
        let (resp_tenant, raw_tenant) = handle_get_model_routing_with_raw(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&tenant),
            "req-raw-tenant",
        )
        .await;
        assert_eq!(resp_tenant.unwrap().status(), StatusCode::OK);
        assert!(raw_tenant.is_none());

        // Absent stored row with empty tenant returns Some(Value::Null).
        let (resp_null, raw_null) = handle_get_model_routing_with_raw(
            &routes,
            &Method::GET,
            &HeaderMap::new(),
            Some(&missing),
            "req-raw-null",
        )
        .await;
        assert_eq!(resp_null.unwrap().status(), StatusCode::OK);
        assert_eq!(raw_null, Some(Value::Null));
    }

    #[test]
    fn model_routing_cache_read_to_string_with_stamp_rejects_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let valid = tmp.path().join("defaults.json");
        std::fs::write(&valid, r#"{"ok":true}"#).unwrap();
        let (stamp, text) = read_to_string_with_stamp(&valid);
        assert!(stamp.is_some());
        assert_eq!(text.as_deref(), Some(r#"{"ok":true}"#));

        assert_eq!(
            read_to_string_with_stamp(&tmp.path().join("missing.json")),
            (None, None)
        );

        let bad_utf8 = tmp.path().join("bad.json");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        let (bad_stamp, bad_text) = read_to_string_with_stamp(&bad_utf8);
        assert!(bad_stamp.is_some());
        assert!(bad_text.is_none());

        let oversized = tmp.path().join("oversized.json");
        let f = std::fs::File::create(&oversized).unwrap();
        f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
            .unwrap();
        let (over_stamp, over_text) = read_to_string_with_stamp(&oversized);
        assert!(over_stamp.is_some());
        assert!(
            over_text.is_none(),
            "oversized file must not be read into memory"
        );

        let dir = tmp.path().join("subdir");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(read_to_string_with_stamp(&dir), (None, None));

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert_eq!(read_to_string_with_stamp(&link), (None, None));

            let fifo = tmp.path().join("pipe.json");
            crate::test_fs_helpers::make_fifo(&fifo);
            let fifo_clone = fifo.clone();
            let res = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "read_to_string_with_stamp FIFO",
                move || read_to_string_with_stamp(&fifo_clone),
            );
            assert_eq!(res, (None, None));
        }
    }
}
