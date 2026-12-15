//! Unified subscription-backed multimodal generation engine & HTTP routes
//! (`contracts/media_generation_v1.schema.json`).
//!
//! Endpoints:
//! - `GET` / `HEAD` `/api/v4/media/capabilities`
//! - `GET` / `HEAD` `/api/v4/media/generations`
//! - `POST` `/api/v4/media/generations`
//! - `GET` / `HEAD` `/api/v4/media/generations/{generation_id}`
//! - `POST` `/api/v4/media/generations/{generation_id}/cancel`
//! - `GET` / `HEAD` `/api/v4/media/assets/{asset_id}`
//!
//! Single-authority responsibilities:
//! - Compiles unlocked capabilities across all four modalities (`image`,
//!   `video`, `music`, `speech`) from one owner's `tofu.model-routing/v2`
//!   document, OAuth tokens, live quota snapshots, and shared `HealthTable`.
//! - Persists every generation job through the crash-consistent state machine
//!   (`queued -> submitting -> rendering -> downloading -> ready|failed|cancelled`)
//!   in `tofu_media_studio::generation::GenerationStore`.
//! - Executes every provider protocol through the unified transport-agnostic
//!   `tofu_media_studio::generation::adapters::MediaGenerationAdapter` trait
//!   over Tofu's shared async `http_client` authority, with automatic
//!   multi-account & companion-credit (`sub_credit_<id>`) overflow on quota/auth
//!   failures.
//! - Delivers real-time `media_generation.updated` and `media_generation.settled`
//!   frames through `PushHub` on channel `"media_generation"`.
//! - Saves owner-scoped assets to disk and records spend in `ledger.jsonl`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use http::header::{HeaderName, HeaderValue, CONTENT_DISPOSITION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, watch};

use tofu_contracts::generated_media_generation::{
    CreateMediaGenerationRequest, ListMediaGenerationsResponse, MediaCapabilitiesCatalog,
    MediaExecutionProtocol, MediaGenerationJob, MediaGenerationStatus, MediaInputRef,
    MediaInputRole, MediaModality,
};
use tofu_media_studio::generation::adapters::{
    adapter_for, AdapterContext, AdapterPollOutcome, AdapterSubmitOutcome, GenerationSubmitInput,
    PreparedHttpRequest, RawGeneratedAsset, RemoteAssetRef, ResolvedMediaInputs,
};
use tofu_media_studio::generation::state_machine::{
    next_generation_id, sniff_media_mime_ext, transition_job, GenerationStore,
};
use tofu_model_routing::candidate::{QuotaSnapshot, QuotaWindow};
use tofu_model_routing::health::{target_for_failure, HealthTable, HealthTarget};
use tofu_model_routing::media_capabilities::{
    compile_media_routes, select_media_routes, CompiledMediaRoute, MediaDiscoveryContext,
};

use crate::auth::AuthContext;
use crate::push::hub::PushHub;
use crate::routes::fernet::open_bound_secret;
use crate::routes::http_client::{
    request_bytes, resolve_secret_plaintext, validate_public_fetch_url_async,
};
use crate::routes::oauth_live_quota::{resolve_claude_bearer, resolve_codex_bearer};
use crate::routes::{
    attachment_content_disposition, now_millis, now_seconds, parse_json_body,
    percent_decode_segment, query_param, random_hex, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const SUBMIT_TIMEOUT_SECS: u64 = 180;
const POLL_TIMEOUT_SECS: u64 = 60;
const DOWNLOAD_TIMEOUT_SECS: u64 = 180;
const MAX_CONTROL_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEDIA_ASSET_BYTES: usize = 128 * 1024 * 1024;
const POLL_INTERVAL_MS: u64 = 2_000;
const MAX_POLL_WALL_SECS: u64 = 30 * 60;

/// Instance-scoped runtime coordinator attached to [`NativeRoutes`] (zero
/// process globals so multi-tenant and test instances stay fully isolated).
#[derive(Clone)]
pub(crate) struct MediaGenerationRuntime {
    active_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    health: Arc<Mutex<HealthTable>>,
    recovered: Arc<AtomicBool>,
}

impl Default for MediaGenerationRuntime {
    fn default() -> Self {
        Self {
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            health: Arc::new(Mutex::new(HealthTable::new(1024, 3600.0))),
            recovered: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl MediaGenerationRuntime {
    fn register_cancel(&self, generation_id: &str) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(generation_id.to_owned(), tx);
        rx
    }

    fn unregister_cancel(&self, generation_id: &str) {
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(generation_id);
    }

    fn trigger_cancel(&self, generation_id: &str) -> bool {
        let guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.get(generation_id) {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    fn health_snapshot(&self) -> HealthTable {
        self.health
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_route_failure(
        &self,
        route: &CompiledMediaRoute,
        status_code: Option<i64>,
        kind: &str,
        reason: &str,
    ) {
        let target = target_for_failure(
            &route.capability.provider_id,
            &route.capability.deployment_id,
            &route.connection_id,
            &route.credential_id,
            route.account_id.as_deref().unwrap_or(""),
            status_code,
            kind,
        );
        let mut guard = self.health.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_failure(target, reason, None, now_seconds());
    }

    fn record_route_success(&self, route: &CompiledMediaRoute) {
        let mut guard = self.health.lock().unwrap_or_else(|e| e.into_inner());
        for target in [
            HealthTarget::new("deployment", &route.capability.deployment_id, ""),
            HealthTarget::new("connection", &route.connection_id, ""),
            HealthTarget::new("credential", &route.credential_id, ""),
        ] {
            if !target.entity_id.is_empty() {
                guard.clear_target(&target);
            }
        }
        if let Some(acct) = route.account_id.as_deref().filter(|s| !s.is_empty()) {
            guard.clear_target(&HealthTarget::new(
                "subscription_account",
                acct,
                &route.capability.provider_id,
            ));
        }
    }

    fn ensure_recovered(&self, store: &GenerationStore) {
        if self
            .recovered
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = store.recover_inflight_jobs(now_millis());
        }
    }
}

enum MediaGenRoute {
    CapabilitiesGet,
    GenerationsList,
    GenerationsCreate,
    GenerationGet(String),
    GenerationCancel(String),
    AssetGet(String),
}

fn match_route(method: &Method, path: &str) -> Option<MediaGenRoute> {
    if path == "/api/v4/media/capabilities" && matches!(method, &Method::GET | &Method::HEAD) {
        return Some(MediaGenRoute::CapabilitiesGet);
    }
    if path == "/api/v4/media/generations" {
        if matches!(method, &Method::GET | &Method::HEAD) {
            return Some(MediaGenRoute::GenerationsList);
        }
        if *method == Method::POST {
            return Some(MediaGenRoute::GenerationsCreate);
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/media/generations/") {
        if rest.is_empty() {
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/cancel") {
            if *method == Method::POST && !raw_id.is_empty() && !raw_id.contains('/') {
                let id = percent_decode_segment(raw_id)?;
                return Some(MediaGenRoute::GenerationCancel(id));
            }
            return None;
        }
        if !rest.contains('/') && matches!(method, &Method::GET | &Method::HEAD) {
            let id = percent_decode_segment(rest)?;
            return Some(MediaGenRoute::GenerationGet(id));
        }
        return None;
    }
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(raw_id) = path.strip_prefix("/api/v4/media/assets/") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                let id = percent_decode_segment(raw_id)?;
                return Some(MediaGenRoute::AssetGet(id));
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(MediaGenRoute::GenerationsCreate | MediaGenRoute::GenerationCancel(_))
    )
}

fn collect_quota_snapshots(
    routes: &NativeRoutes,
    owner_user_id: i64,
    doc: &Map<String, Value>,
) -> HashMap<String, QuotaSnapshot> {
    let mut out = HashMap::new();
    let Some(accounts) = doc.get("subscription_accounts").and_then(Value::as_array) else {
        return out;
    };
    for acct in accounts.iter().filter_map(Value::as_object) {
        let Some(account_id) = acct
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let provider = acct
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let subject = acct
            .get("subject_fingerprint")
            .or_else(|| acct.get("email"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(cached) = routes
            .oauth_live_quota
            .get(owner_user_id, provider, subject)
        else {
            continue;
        };
        let mut windows = Vec::new();
        if let Some(arr) = cached
            .plan_quota
            .get("windows")
            .and_then(Value::as_array)
            .or_else(|| cached.status_quota.get("windows").and_then(Value::as_array))
        {
            for w in arr.iter().filter_map(Value::as_object) {
                let used = w
                    .get("used_percent")
                    .or_else(|| w.get("utilization"))
                    .and_then(Value::as_f64);
                if let Some(used_percent) = used {
                    windows.push(QuotaWindow {
                        resets_at: w.get("resets_at").and_then(Value::as_f64),
                        window_minutes: w.get("window_minutes").and_then(Value::as_f64),
                        used_percent,
                    });
                }
            }
        }
        if !windows.is_empty() {
            out.insert(
                account_id.to_owned(),
                QuotaSnapshot {
                    captured_at: cached.captured_at,
                    windows,
                },
            );
        }
    }
    out
}

/// Compile the owner's full unified 4-modality catalog & ordered routes from
/// `model_routing.get`, live OAuth quotas, and the shared `HealthTable`.
pub(crate) async fn compile_owner_capabilities(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Result<
    (
        MediaCapabilitiesCatalog,
        Vec<CompiledMediaRoute>,
        Map<String, Value>,
    ),
    RouteStorageError,
> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let row = routes.query("model_routing.get", payload).await?;
    let doc = row
        .as_object()
        .and_then(|o| o.get("document"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let health_snap = routes.media_generation_runtime().health_snapshot();
    let quotas = collect_quota_snapshots(routes, owner_user_id, &doc);
    let ctx = MediaDiscoveryContext {
        now: now_seconds(),
        health: Some(&health_snap),
        account_quotas: (!quotas.is_empty()).then_some(&quotas),
        extra_media_facts: None,
    };
    let (catalog, compiled) = compile_media_routes(&doc, &ctx);
    Ok((catalog, compiled, doc))
}

fn extract_token_from_secret_plaintext(plaintext: &str) -> (String, bool, Option<String>) {
    let trimmed = plaintext.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(tok) = obj
                .get("access_token")
                .or_else(|| obj.get("accessToken"))
                .or_else(|| obj.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let account_id = obj
                    .get("account_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                return (tok.to_owned(), true, account_id);
            }
            if let Some(api_key) = obj
                .get("api_key")
                .or_else(|| obj.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return (api_key.to_owned(), false, None);
            }
        }
    }
    (trimmed.to_owned(), false, None)
}

async fn read_bound_secret_plaintext(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    secret_ref: &str,
) -> Option<String> {
    if secret_ref.trim().is_empty() {
        return None;
    }
    if let Some(plain) = resolve_secret_plaintext(
        routes.route_store(),
        &routes.config_dir(),
        owner_user_id,
        tenant_id,
        secret_ref,
    )
    .await
    {
        return Some(plain);
    }
    // Also support secrets stored under the model_routing_secret purpose when
    // written by oauth_ext / subscription account helpers.
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(secret_ref.to_owned()),
    );
    let Value::Object(row) = routes
        .query("model_routing.secret.get", payload)
        .await
        .ok()?
    else {
        return None;
    };
    let ciphertext = row
        .get("ciphertext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let config_dir = routes.config_dir();
    let ref_owned = secret_ref.to_owned();
    crate::spawn_blocking(move || {
        open_bound_secret(
            &config_dir,
            &ciphertext,
            super::providers::MODEL_ROUTING_SECRET_PURPOSE,
            owner_user_id,
            &ref_owned,
        )
    })
    .await
    .ok()?
    .ok()
}

/// Resolve the live auth secret (API key or OAuth bearer token) and extra
/// headers for one compiled multimodal route.
async fn resolve_route_adapter_context(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    principal: Option<&AuthContext>,
    doc: &Map<String, Value>,
    route: &CompiledMediaRoute,
) -> AdapterContext {
    let mut api_key = String::new();
    let mut use_oauth_bearer = route.credential_kind.eq_ignore_ascii_case("oauth")
        || route.capability.provider_id.starts_with("oauth_");
    let mut extra_headers = route.extra_headers.clone();

    // 1. Explicit per-account secret reference (multi-account OAuth or plan key).
    if let Some(acct_ref) = route
        .account_secret_reference
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(plain) =
            read_bound_secret_plaintext(routes, owner_user_id, tenant_id, acct_ref).await
        {
            let (tok, is_oauth, chatgpt_acct) = extract_token_from_secret_plaintext(&plain);
            if !tok.is_empty() {
                api_key = tok;
                if is_oauth {
                    use_oauth_bearer = true;
                }
                if let Some(acct_hdr) = chatgpt_acct {
                    extra_headers.push(("chatgpt-account-id".to_owned(), acct_hdr));
                }
            }
        }
    }

    // 2. Credential secret reference (API key, plan key, or stored OAuth JSON).
    if api_key.is_empty() && !route.secret_reference.trim().is_empty() {
        if let Some(plain) =
            read_bound_secret_plaintext(routes, owner_user_id, tenant_id, &route.secret_reference)
                .await
        {
            let (tok, is_oauth, chatgpt_acct) = extract_token_from_secret_plaintext(&plain);
            if !tok.is_empty() {
                api_key = tok;
                if is_oauth {
                    use_oauth_bearer = true;
                }
                if let Some(acct_hdr) = chatgpt_acct {
                    extra_headers.push(("chatgpt-account-id".to_owned(), acct_hdr));
                }
            }
        }
    }

    // 3. Fallback to OAuth provider token store (`codex`, `claude`, `gemini`, etc.).
    if api_key.is_empty() && use_oauth_bearer {
        let sub_id = route
            .capability
            .subscription_source
            .subscription_id
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Some(ctx) = principal {
            if matches!(sub_id.as_str(), "codex" | "openai" | "chatgpt") {
                if let Some(bearer) =
                    resolve_codex_bearer(routes, owner_user_id, ctx, Some(doc)).await
                {
                    api_key = bearer.access_token;
                    if let Some(acct) = bearer.chatgpt_account_id {
                        extra_headers.push(("chatgpt-account-id".to_owned(), acct));
                    }
                }
            } else if sub_id == "claude" {
                if let Some(bearer) =
                    resolve_claude_bearer(routes, owner_user_id, ctx, Some(doc)).await
                {
                    api_key = bearer.access_token;
                }
            }
        }
        if api_key.is_empty() && !sub_id.is_empty() {
            let oauth_ref = super::oauth_ext::oauth_token_secret_reference(&sub_id);
            if let Some(plain) =
                read_bound_secret_plaintext(routes, owner_user_id, tenant_id, &oauth_ref).await
            {
                let (tok, _, chatgpt_acct) = extract_token_from_secret_plaintext(&plain);
                if !tok.is_empty() {
                    api_key = tok;
                    if let Some(acct_hdr) = chatgpt_acct {
                        extra_headers.push(("chatgpt-account-id".to_owned(), acct_hdr));
                    }
                }
            }
        }
    }

    AdapterContext {
        base_url: route.base_url.clone(),
        wire_model_id: route.capability.wire_model_id.clone(),
        provider_id: route.capability.provider_id.clone(),
        api_key,
        use_oauth_bearer,
        extra_headers,
    }
}

fn same_origin_host(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

fn is_loopback_base(base_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(base_url) else {
        return false;
    };
    matches!(
        parsed.host_str().map(str::to_ascii_lowercase).as_deref(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    )
}

async fn resolve_single_input_ref(
    routes: &NativeRoutes,
    store: &GenerationStore,
    owner_user_id: i64,
    item: &MediaInputRef,
) -> Result<String, String> {
    if let Some(data_uri) = item
        .data_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !data_uri.starts_with("data:") {
            return Err("input_refs.data_uri must be a valid data: URI".to_owned());
        }
        return Ok(data_uri.to_owned());
    }

    let asset_id_candidate = item
        .asset_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item.url
                .as_deref()
                .map(str::trim)
                .and_then(|u| u.strip_prefix("/api/v4/media/assets/"))
                .map(|s| s.split('?').next().unwrap_or(s))
                .filter(|s| !s.is_empty() && !s.contains('/'))
        });

    if let Some(asset_id) = asset_id_candidate {
        let store_clone = store.clone();
        let asset_id_owned = asset_id.to_owned();
        let loaded = crate::spawn_blocking(move || -> Result<(String, Vec<u8>), String> {
            let Some((asset, path)) = store_clone
                .read_asset(owner_user_id, &asset_id_owned)
                .map_err(|e| format!("failed to read input asset: {e}"))?
            else {
                return Err(format!("input asset '{asset_id_owned}' not found"));
            };
            let bytes = std::fs::read(&path)
                .map_err(|e| format!("failed to read input asset bytes: {e}"))?;
            Ok((asset.mime_type, bytes))
        })
        .await
        .map_err(|e| format!("input asset task failed: {e}"))??;
        return Ok(format!(
            "data:{};base64,{}",
            loaded.0,
            STANDARD.encode(&loaded.1)
        ));
    }

    if let Some(raw_url) = item.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(legacy_name) = raw_url.strip_prefix("/uploads/images/") {
            let clean = legacy_name.split('?').next().unwrap_or(legacy_name).trim();
            if clean.is_empty()
                || clean.contains('/')
                || clean.contains('\\')
                || clean.contains("..")
            {
                return Err("Invalid legacy upload image reference".to_owned());
            }
            let path = routes.uploads_dir().join("images").join(clean);
            let bytes = crate::spawn_blocking(move || std::fs::read(&path))
                .await
                .map_err(|e| format!("legacy image task failed: {e}"))?
                .map_err(|e| format!("legacy image '{clean}' not found: {e}"))?;
            let (mime, _) = sniff_media_mime_ext(&bytes, MediaModality::Image, None);
            return Ok(format!("data:{mime};base64,{}", STANDARD.encode(&bytes)));
        }
        if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
            validate_public_fetch_url_async(raw_url, Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS")).await?;
            return Ok(raw_url.to_owned());
        }
        return Err(format!("Unsupported input_refs URL: {raw_url}"));
    }

    Err("input_ref must provide asset_id, data_uri, or url".to_owned())
}

async fn resolve_media_inputs(
    routes: &NativeRoutes,
    store: &GenerationStore,
    owner_user_id: i64,
    refs: &[MediaInputRef],
) -> Result<ResolvedMediaInputs, String> {
    let mut out = ResolvedMediaInputs {
        reference_image_uris: Vec::new(),
        first_frame_uri: None,
        last_frame_uri: None,
    };
    for item in refs {
        let resolved = resolve_single_input_ref(routes, store, owner_user_id, item).await?;
        match item.role {
            MediaInputRole::FirstFrame => {
                out.first_frame_uri = Some(resolved);
            }
            MediaInputRole::LastFrame => {
                out.last_frame_uri = Some(resolved);
            }
            MediaInputRole::ReferenceImage
            | MediaInputRole::SourceAudio
            | MediaInputRole::SourceVideo => {
                out.reference_image_uris.push(resolved);
            }
        }
    }
    Ok(out)
}

fn publish_job_updated(push_hub: Option<&Arc<PushHub>>, job: &MediaGenerationJob) {
    let Some(hub) = push_hub else {
        return;
    };
    let frame = json!({
        "type": "media_generation.updated",
        "generationId": job.generation_id,
        "modality": job.modality.as_str(),
        "status": job.status.as_str(),
        "progressPercent": job.progress_percent,
        "stageMessage": job.stage_message,
        "modelId": job.model_id,
        "providerId": job.provider_id,
        "updatedAtMs": job.updated_at_ms,
    });
    if let Ok(text) = serde_json::to_string(&frame) {
        let owner = job.owner_user_id.to_string();
        hub.deliver(
            "media_generation",
            &job.generation_id,
            &owner,
            Some(&job.generation_id),
            Arc::<str>::from(text),
        );
    }
}

fn publish_job_settled(push_hub: Option<&Arc<PushHub>>, job: &MediaGenerationJob) {
    let Some(hub) = push_hub else {
        return;
    };
    let frame = json!({
        "type": "media_generation.settled",
        "generationId": job.generation_id,
        "modality": job.modality.as_str(),
        "status": job.status.as_str(),
        "assets": job.assets,
        "actualCostUsd": job.actual_cost_usd,
        "error": job.error,
        "errorCode": job.error_code,
        "finishedAtMs": job.finished_at_ms,
    });
    if let Ok(text) = serde_json::to_string(&frame) {
        let owner = job.owner_user_id.to_string();
        hub.deliver(
            "media_generation",
            &job.generation_id,
            &owner,
            None,
            Arc::<str>::from(text),
        );
    }
}

async fn persist_job(store: &GenerationStore, job: &MediaGenerationJob) {
    let store_clone = store.clone();
    let job_clone = job.clone();
    let _ = crate::spawn_blocking(move || store_clone.save_job(&job_clone)).await;
}

fn is_overflowable_http_status(status: u16, body: &[u8]) -> Option<&'static str> {
    match status {
        401 => Some("credential_rejected"),
        402 => Some("payment_required"),
        429 => Some("subscription_quota_exhausted"),
        403 => {
            let low = String::from_utf8_lossy(body).to_ascii_lowercase();
            if low.contains("quota")
                || low.contains("credit")
                || low.contains("billing")
                || low.contains("limit")
                || low.contains("permission")
                || low.contains("entitlement")
            {
                Some("credential_deployment_forbidden")
            } else {
                None
            }
        }
        _ => None,
    }
}

async fn execute_prepared_http(
    req: &PreparedHttpRequest,
    timeout_secs: u64,
    max_bytes: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Option<crate::routes::http_client::OutboundResponse>, String> {
    if *cancel_rx.borrow() {
        return Ok(None);
    }
    tokio::select! {
        biased;
        _ = cancel_rx.wait_for(|v| *v) => Ok(None),
        res = request_bytes(
            req.method,
            &req.url,
            &req.headers,
            req.body.clone(),
            timeout_secs,
            false,
            max_bytes,
        ) => res.map(Some).map_err(|e| e.detail),
    }
}

async fn download_remote_assets(
    urls: &[RemoteAssetRef],
    provider_base_url: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Option<Vec<RawGeneratedAsset>>, String> {
    let mut out = Vec::with_capacity(urls.len());
    for item in urls {
        if *cancel_rx.borrow() {
            return Ok(None);
        }
        if !same_origin_host(&item.url, provider_base_url) {
            validate_public_fetch_url_async(&item.url, Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"))
                .await?;
        }
        let resp = tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|v| *v) => return Ok(None),
            res = request_bytes(
                "GET",
                &item.url,
                &item.headers,
                None,
                DOWNLOAD_TIMEOUT_SECS,
                true,
                MAX_MEDIA_ASSET_BYTES,
            ) => res.map_err(|e| format!("asset download failed: {}", e.detail))?,
        };
        if !(200..300).contains(&resp.status) {
            return Err(format!("asset download returned HTTP {}", resp.status));
        }
        let content_type = resp
            .headers
            .get("content-type")
            .cloned()
            .or_else(|| item.mime_hint.clone());
        out.push(RawGeneratedAsset {
            bytes: resp.body,
            mime_hint: content_type,
            duration_s: item.duration_s,
            revised_prompt: item.revised_prompt.clone(),
            response_text: None,
        });
    }
    Ok(Some(out))
}

enum AttemptOutcome {
    Cancelled,
    Overflow {
        status_code: Option<i64>,
        kind: &'static str,
        reason: String,
    },
    Failed {
        code: String,
        message: String,
    },
    Succeeded {
        raw_assets: Vec<RawGeneratedAsset>,
        provider_task_id: Option<String>,
        cost_usd: Option<f64>,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_single_route_attempt(
    push_hub: Option<&Arc<PushHub>>,
    store: &GenerationStore,
    job: &mut MediaGenerationJob,
    route: &CompiledMediaRoute,
    ctx: &AdapterContext,
    submit_input: &GenerationSubmitInput,
    cancel_rx: &mut watch::Receiver<bool>,
) -> AttemptOutcome {
    let adapter = adapter_for(route.capability.provider_adapter);
    let want_count = if job.modality == MediaModality::Image {
        job.params
            .get("n")
            .or_else(|| job.params.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 4) as usize
    } else {
        1
    };

    let mut all_assets: Vec<RawGeneratedAsset> = Vec::new();
    let mut final_task_id: Option<String> = None;
    let mut final_cost: Option<f64> = None;

    // Loop up to `want_count` only when the provider returns 1 image per call
    // (e.g., Gemini generateContent / DashScope / MiniMax) so multi-image
    // generation works consistently across every provider.
    while all_assets.len() < want_count {
        if *cancel_rx.borrow() {
            return AttemptOutcome::Cancelled;
        }
        let mut iter_input = submit_input.clone();
        if all_assets.is_empty() && want_count > 1 {
            iter_input.params.insert("n".to_owned(), json!(want_count));
        } else if !all_assets.is_empty() {
            iter_input.params.insert("n".to_owned(), json!(1));
        }
        let prepared = match adapter.prepare_submit(ctx, &iter_input) {
            Ok(req) => req,
            Err(msg) => {
                return AttemptOutcome::Failed {
                    code: "adapter_prepare_failed".to_owned(),
                    message: msg,
                };
            }
        };

        let resp = match execute_prepared_http(
            &prepared,
            SUBMIT_TIMEOUT_SECS,
            MAX_CONTROL_RESPONSE_BYTES,
            cancel_rx,
        )
        .await
        {
            Ok(Some(r)) => r,
            Ok(None) => return AttemptOutcome::Cancelled,
            Err(msg) => {
                return AttemptOutcome::Overflow {
                    status_code: None,
                    kind: "network",
                    reason: msg,
                };
            }
        };

        if let Some(kind) = is_overflowable_http_status(resp.status, &resp.body) {
            let preview: String = String::from_utf8_lossy(&resp.body)
                .chars()
                .take(240)
                .collect();
            return AttemptOutcome::Overflow {
                status_code: Some(i64::from(resp.status)),
                kind,
                reason: format!("HTTP {}: {}", resp.status, preview.trim()),
            };
        }

        let submit_outcome = match adapter.parse_submit(ctx, &iter_input, resp.status, &resp.body) {
            Ok(outcome) => outcome,
            Err(msg) => {
                let low = msg.to_ascii_lowercase();
                if low.contains("quota")
                    || low.contains("insufficient")
                    || low.contains("rate limit")
                {
                    return AttemptOutcome::Overflow {
                        status_code: Some(i64::from(resp.status)),
                        kind: "subscription_quota_exhausted",
                        reason: msg,
                    };
                }
                return AttemptOutcome::Failed {
                    code: "provider_submit_failed".to_owned(),
                    message: msg,
                };
            }
        };

        match submit_outcome {
            AdapterSubmitOutcome::ImmediateAssets {
                assets,
                provider_task_id,
                cost_usd,
            } => {
                if final_task_id.is_none() {
                    final_task_id = provider_task_id;
                }
                if let Some(c) = cost_usd {
                    final_cost = Some(final_cost.unwrap_or(0.0) + c);
                }
                if assets.is_empty() {
                    return AttemptOutcome::Failed {
                        code: "empty_media_output".to_owned(),
                        message: "Provider returned no media assets".to_owned(),
                    };
                }
                all_assets.extend(assets);
            }
            AdapterSubmitOutcome::ImmediateUrls {
                urls,
                provider_task_id,
                cost_usd,
            } => {
                if final_task_id.is_none() {
                    final_task_id = provider_task_id;
                }
                if let Some(c) = cost_usd {
                    final_cost = Some(final_cost.unwrap_or(0.0) + c);
                }
                let _ = transition_job(
                    job,
                    MediaGenerationStatus::Downloading,
                    Some(82),
                    Some("正在下载生成资产...".to_owned()),
                    now_millis(),
                );
                persist_job(store, job).await;
                publish_job_updated(push_hub, job);
                match download_remote_assets(&urls, &ctx.base_url, cancel_rx).await {
                    Ok(Some(downloaded)) => all_assets.extend(downloaded),
                    Ok(None) => return AttemptOutcome::Cancelled,
                    Err(msg) => {
                        return AttemptOutcome::Failed {
                            code: "asset_download_failed".to_owned(),
                            message: msg,
                        };
                    }
                }
            }
            AdapterSubmitOutcome::AsyncJob {
                provider_task_id,
                mut poll_request,
                stage_message,
            } => {
                final_task_id = Some(provider_task_id.clone());
                job.provider_task_id = Some(provider_task_id.clone());
                let _ = transition_job(
                    job,
                    MediaGenerationStatus::Rendering,
                    Some(15),
                    Some(stage_message),
                    now_millis(),
                );
                persist_job(store, job).await;
                publish_job_updated(push_hub, job);

                let poll_started = tokio::time::Instant::now();
                let mut poll_round: u32 = 0;
                loop {
                    if *cancel_rx.borrow() {
                        return AttemptOutcome::Cancelled;
                    }
                    if poll_started.elapsed() > Duration::from_secs(MAX_POLL_WALL_SECS) {
                        return AttemptOutcome::Failed {
                            code: "generation_timeout".to_owned(),
                            message: "Provider generation timed out before settling".to_owned(),
                        };
                    }
                    // Wait between polls (skip sleep on follow-up fetch or very fast local test on round 0 after brief yield).
                    let delay_ms = if poll_round == 0 && is_loopback_base(&ctx.base_url) {
                        20
                    } else if is_loopback_base(&ctx.base_url) {
                        40
                    } else {
                        POLL_INTERVAL_MS
                    };
                    tokio::select! {
                        biased;
                        _ = cancel_rx.wait_for(|v| *v) => return AttemptOutcome::Cancelled,
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                    poll_round = poll_round.saturating_add(1);

                    let poll_resp = match execute_prepared_http(
                        &poll_request,
                        POLL_TIMEOUT_SECS,
                        MAX_CONTROL_RESPONSE_BYTES,
                        cancel_rx,
                    )
                    .await
                    {
                        Ok(Some(r)) => r,
                        Ok(None) => return AttemptOutcome::Cancelled,
                        Err(msg) => {
                            return AttemptOutcome::Failed {
                                code: "provider_poll_network_error".to_owned(),
                                message: msg,
                            };
                        }
                    };
                    let outcome = match adapter.parse_poll(
                        ctx,
                        job.modality,
                        &provider_task_id,
                        poll_resp.status,
                        &poll_resp.body,
                    ) {
                        Ok(o) => o,
                        Err(msg) => {
                            return AttemptOutcome::Failed {
                                code: "provider_poll_parse_failed".to_owned(),
                                message: msg,
                            };
                        }
                    };

                    match outcome {
                        AdapterPollOutcome::Pending {
                            progress_percent,
                            stage_message,
                            next_poll,
                        } => {
                            if let Some(next_req) = next_poll {
                                poll_request = next_req;
                            }
                            let computed_pct = progress_percent.unwrap_or_else(|| {
                                let base = job.progress_percent.unwrap_or(15);
                                base.saturating_add(5).min(85)
                            });
                            let _ = transition_job(
                                job,
                                MediaGenerationStatus::Rendering,
                                Some(computed_pct),
                                Some(stage_message),
                                now_millis(),
                            );
                            persist_job(store, job).await;
                            publish_job_updated(push_hub, job);
                        }
                        AdapterPollOutcome::FollowUpFetch {
                            next_request,
                            stage_message,
                        } => {
                            poll_request = next_request;
                            let _ = transition_job(
                                job,
                                MediaGenerationStatus::Downloading,
                                Some(86),
                                Some(stage_message),
                                now_millis(),
                            );
                            persist_job(store, job).await;
                            publish_job_updated(push_hub, job);
                        }
                        AdapterPollOutcome::ReadyAssets { assets, cost_usd } => {
                            if let Some(c) = cost_usd {
                                final_cost = Some(final_cost.unwrap_or(0.0) + c);
                            }
                            all_assets.extend(assets);
                            break;
                        }
                        AdapterPollOutcome::ReadyUrls { urls, cost_usd } => {
                            if let Some(c) = cost_usd {
                                final_cost = Some(final_cost.unwrap_or(0.0) + c);
                            }
                            let _ = transition_job(
                                job,
                                MediaGenerationStatus::Downloading,
                                Some(90),
                                Some("正在下载最终媒体文件...".to_owned()),
                                now_millis(),
                            );
                            persist_job(store, job).await;
                            publish_job_updated(push_hub, job);
                            match download_remote_assets(&urls, &ctx.base_url, cancel_rx).await {
                                Ok(Some(downloaded)) => {
                                    all_assets.extend(downloaded);
                                    break;
                                }
                                Ok(None) => return AttemptOutcome::Cancelled,
                                Err(msg) => {
                                    return AttemptOutcome::Failed {
                                        code: "asset_download_failed".to_owned(),
                                        message: msg,
                                    };
                                }
                            }
                        }
                        AdapterPollOutcome::Failed { message, code } => {
                            return AttemptOutcome::Failed { code, message };
                        }
                    }
                }
            }
        }

        // Only multi-image batch generation loops across requests.
        if job.modality != MediaModality::Image {
            break;
        }
    }

    AttemptOutcome::Succeeded {
        raw_assets: all_assets,
        provider_task_id: final_task_id,
        cost_usd: final_cost,
    }
}

fn estimate_settled_cost(job: &MediaGenerationJob, provider_cost: Option<f64>) -> Option<f64> {
    if let Some(c) = provider_cost.filter(|v| v.is_finite() && *v >= 0.0) {
        return Some(c);
    }
    let est = job.pricing_estimate.as_ref()?;
    if est.included_in_subscription {
        return Some(0.0);
    }
    if let Some(unit_price) = est.unit_price.filter(|v| v.is_finite() && *v >= 0.0) {
        let count = job.assets.len().max(1) as f64;
        return match est.unit.as_str() {
            "per_second" => {
                let dur = job.assets.iter().filter_map(|a| a.duration_s).sum::<f64>();
                let secs = if dur > 0.0 {
                    dur
                } else {
                    job.params
                        .get("duration_s")
                        .and_then(Value::as_f64)
                        .unwrap_or(5.0)
                };
                Some(unit_price * secs)
            }
            "per_1k_chars" => {
                let chars = job.prompt.chars().count().max(1) as f64;
                Some(unit_price * (chars / 1000.0))
            }
            _ => Some(unit_price * count),
        };
    }
    est.estimated_cost
}

#[allow(clippy::too_many_arguments)]
async fn execute_generation_job(
    runtime: MediaGenerationRuntime,
    push_hub: Option<Arc<PushHub>>,
    store: GenerationStore,
    owner_user_id: i64,
    resolved_candidates: Vec<(CompiledMediaRoute, AdapterContext)>,
    mut job: MediaGenerationJob,
    resolved_inputs: ResolvedMediaInputs,
    mut cancel_rx: watch::Receiver<bool>,
    completion_tx: Option<oneshot::Sender<MediaGenerationJob>>,
) {
    let generation_id = job.generation_id.clone();

    let mut settled = false;
    let mut last_error: Option<(String, String)> = None;

    for (idx, (candidate, ctx)) in resolved_candidates.iter().enumerate() {
        if *cancel_rx.borrow() {
            break;
        }
        if ctx.api_key.is_empty()
            && !is_loopback_base(&ctx.base_url)
            && idx + 1 < resolved_candidates.len()
        {
            continue;
        }

        // Reflect active candidate (may have overflowed from primary to companion API credit).
        job.model_id = candidate.capability.model_id.clone();
        job.creator_id = candidate.capability.creator_id.clone();
        job.wire_model_id = candidate.capability.wire_model_id.clone();
        job.provider_id = candidate.capability.provider_id.clone();
        job.provider_name = candidate.capability.provider_name.clone();
        job.provider_adapter = candidate.capability.provider_adapter;
        job.execution_protocol = candidate.capability.execution_protocol;
        job.subscription_source = candidate.capability.subscription_source.clone();
        job.pricing_estimate = Some(candidate.capability.pricing_estimate.clone());

        let stage_msg = if idx == 0 {
            format!("正在提交至 {} ({})...", job.provider_name, job.model_id)
        } else {
            format!(
                "主通道受限，已自动溢出至 {} ({})...",
                job.provider_name, job.model_id
            )
        };
        let _ = transition_job(
            &mut job,
            MediaGenerationStatus::Submitting,
            Some(8),
            Some(stage_msg),
            now_millis(),
        );
        persist_job(&store, &job).await;
        publish_job_updated(push_hub.as_ref(), &job);

        let submit_input = GenerationSubmitInput {
            modality: job.modality,
            prompt: job.prompt.clone(),
            params: job.params.clone(),
            inputs: resolved_inputs.clone(),
        };

        match run_single_route_attempt(
            push_hub.as_ref(),
            &store,
            &mut job,
            candidate,
            ctx,
            &submit_input,
            &mut cancel_rx,
        )
        .await
        {
            AttemptOutcome::Cancelled => {
                break;
            }
            AttemptOutcome::Overflow {
                status_code,
                kind,
                reason,
            } => {
                runtime.record_route_failure(candidate, status_code, kind, &reason);
                last_error = Some((kind.to_owned(), reason));
                continue;
            }
            AttemptOutcome::Failed { code, message } => {
                last_error = Some((code, message));
                break;
            }
            AttemptOutcome::Succeeded {
                raw_assets,
                provider_task_id,
                cost_usd,
            } => {
                runtime.record_route_success(candidate);
                if let Some(tid) = provider_task_id {
                    job.provider_task_id = Some(tid);
                }

                let mut saved_assets = Vec::with_capacity(raw_assets.len());
                let mut save_err: Option<String> = None;
                for raw in raw_assets {
                    if job.revised_prompt.is_none() {
                        job.revised_prompt = raw.revised_prompt;
                    }
                    if job.response_text.is_none() {
                        job.response_text = raw.response_text;
                    }
                    let store_clone = store.clone();
                    let gen_id = job.generation_id.clone();
                    let modality = job.modality;
                    let bytes = raw.bytes;
                    let mime_hint = raw.mime_hint;
                    let duration_s = raw.duration_s;
                    let ts = now_millis();
                    match crate::spawn_blocking(move || {
                        store_clone.save_asset(
                            owner_user_id,
                            &gen_id,
                            modality,
                            &bytes,
                            mime_hint.as_deref(),
                            duration_s,
                            ts,
                        )
                    })
                    .await
                    {
                        Ok(Ok(asset)) => saved_assets.push(asset),
                        Ok(Err(e)) => {
                            save_err = Some(format!("failed to save asset: {e}"));
                            break;
                        }
                        Err(e) => {
                            save_err = Some(format!("save asset task failed: {e}"));
                            break;
                        }
                    }
                }

                if let Some(err) = save_err {
                    last_error = Some(("asset_persist_failed".to_owned(), err));
                    break;
                }

                job.assets = saved_assets;
                job.actual_cost_usd = estimate_settled_cost(&job, cost_usd);
                job.currency = job
                    .pricing_estimate
                    .as_ref()
                    .map(|p| p.currency.clone())
                    .or_else(|| Some("USD".to_owned()));
                let _ = transition_job(
                    &mut job,
                    MediaGenerationStatus::Ready,
                    Some(100),
                    Some("生成完成".to_owned()),
                    now_millis(),
                );
                persist_job(&store, &job).await;
                if let Some(cost) = job.actual_cost_usd {
                    let store_clone = store.clone();
                    let job_clone = job.clone();
                    let _ = crate::spawn_blocking(move || {
                        store_clone.record_ledger_spend(&job_clone, cost)
                    })
                    .await;
                }
                publish_job_updated(push_hub.as_ref(), &job);
                publish_job_settled(push_hub.as_ref(), &job);
                settled = true;
                break;
            }
        }
    }

    if !settled {
        let pct = job.progress_percent;
        if *cancel_rx.borrow() {
            let _ = transition_job(
                &mut job,
                MediaGenerationStatus::Cancelled,
                pct,
                Some("已取消".to_owned()),
                now_millis(),
            );
            job.error = Some("Generation cancelled by user".to_owned());
            job.error_code = Some("cancelled".to_owned());
        } else {
            let (code, msg) = last_error.unwrap_or_else(|| {
                (
                    "no_available_provider".to_owned(),
                    "No configured multimodal provider succeeded".to_owned(),
                )
            });
            let _ = transition_job(
                &mut job,
                MediaGenerationStatus::Failed,
                pct,
                Some(msg.clone()),
                now_millis(),
            );
            job.error = Some(msg);
            job.error_code = Some(code);
        }
        persist_job(&store, &job).await;
        publish_job_updated(push_hub.as_ref(), &job);
        publish_job_settled(push_hub.as_ref(), &job);
    }

    runtime.unregister_cancel(&generation_id);
    if let Some(tx) = completion_tx {
        let _ = tx.send(job);
    }
}

/// Core launcher shared by `POST /api/v4/media/generations` and the legacy
/// compatibility bridge `POST /api/v4/images/generate`.
pub(crate) async fn start_media_generation(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    principal: Option<&AuthContext>,
    req: CreateMediaGenerationRequest,
) -> Result<
    (
        MediaGenerationJob,
        Option<oneshot::Receiver<MediaGenerationJob>>,
    ),
    (StatusCode, &'static str, String),
> {
    let prompt = req.prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_prompt",
            "prompt is required".to_owned(),
        ));
    }

    let store = GenerationStore::open(&routes.data_dir());
    routes.media_generation_runtime().ensure_recovered(&store);

    let (_catalog, _compiled, doc) = compile_owner_capabilities(routes, owner_user_id, tenant_id)
        .await
        .map_err(|e| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                e.message,
            )
        })?;

    let health_snap = routes.media_generation_runtime().health_snapshot();
    let quotas = collect_quota_snapshots(routes, owner_user_id, &doc);
    let discovery_ctx = MediaDiscoveryContext {
        now: now_seconds(),
        health: Some(&health_snap),
        account_quotas: (!quotas.is_empty()).then_some(&quotas),
        extra_media_facts: None,
    };
    let candidates = select_media_routes(
        &doc,
        req.modality,
        req.model_id.as_deref(),
        req.provider_id.as_deref(),
        &discovery_ctx,
    );
    let Some(primary) = candidates.first().cloned() else {
        let mod_name = req.modality.as_str();
        let detail = match req.model_id.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(m) => format!(
                "No unlocked {mod_name} generation route matches model '{m}'. Bind a subscription or API provider in Settings."
            ),
            None => format!(
                "No unlocked {mod_name} generation model is configured. Bind a subscription (OpenAI, Google Gemini, MiniMax, DashScope, Volcengine, Kling, Suno) in Settings."
            ),
        };
        return Err((StatusCode::SERVICE_UNAVAILABLE, "no_slot", detail));
    };

    let resolved_inputs = resolve_media_inputs(routes, &store, owner_user_id, &req.input_refs)
        .await
        .map_err(|msg| (StatusCode::BAD_REQUEST, "invalid_input_ref", msg))?;

    let mut resolved_candidates = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let ctx = resolve_route_adapter_context(
            routes,
            owner_user_id,
            tenant_id,
            principal,
            &doc,
            &candidate,
        )
        .await;
        resolved_candidates.push((candidate, ctx));
    }

    let now_ms = now_millis();
    let generation_id = next_generation_id(now_ms);
    let job = MediaGenerationJob {
        generation_id: generation_id.clone(),
        owner_user_id,
        tenant_id: tenant_id.to_owned(),
        conversation_id: req
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        modality: req.modality,
        status: MediaGenerationStatus::Queued,
        progress_percent: Some(0),
        stage_message: Some("任务已入队...".to_owned()),
        prompt,
        model_id: primary.capability.model_id.clone(),
        creator_id: primary.capability.creator_id.clone(),
        wire_model_id: primary.capability.wire_model_id.clone(),
        provider_id: primary.capability.provider_id.clone(),
        provider_name: primary.capability.provider_name.clone(),
        provider_adapter: primary.capability.provider_adapter,
        execution_protocol: primary.capability.execution_protocol,
        subscription_source: primary.capability.subscription_source.clone(),
        params: req.params,
        input_refs: req.input_refs,
        provider_task_id: None,
        assets: Vec::new(),
        revised_prompt: None,
        response_text: None,
        pricing_estimate: Some(primary.capability.pricing_estimate.clone()),
        actual_cost_usd: None,
        currency: Some(primary.capability.pricing_estimate.currency.clone()),
        error: None,
        error_code: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        started_at_ms: None,
        finished_at_ms: None,
    };

    persist_job(&store, &job).await;
    publish_job_updated(routes.push_hub(), &job);

    let wait_for_done = req.wait.unwrap_or(false);
    let (done_tx, done_rx) = if wait_for_done {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let runtime = routes.media_generation_runtime().clone();
    let cancel_rx = runtime.register_cancel(&generation_id);
    let push_hub = routes.push_hub().cloned();
    let job_for_task = job.clone();
    crate::spawn_task(async move {
        execute_generation_job(
            runtime,
            push_hub,
            store,
            owner_user_id,
            resolved_candidates,
            job_for_task,
            resolved_inputs,
            cancel_rx,
            done_tx,
        )
        .await;
    });

    Ok((job, done_rx))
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
    let matched = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let store = GenerationStore::open(&routes.data_dir());
    routes.media_generation_runtime().ensure_recovered(&store);

    match matched {
        MediaGenRoute::CapabilitiesGet => {
            match compile_owner_capabilities(routes, owner_id, &tenant).await {
                Ok((catalog, _, _)) => {
                    let payload = serde_json::to_value(&catalog).unwrap_or_else(|_| json!({}));
                    Some(v4_conditional_read_response(
                        method, headers, &payload, request_id,
                    ))
                }
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        MediaGenRoute::GenerationsList => {
            let modality = query_param(query, "modality")
                .as_deref()
                .and_then(MediaModality::parse);
            let status = query_param(query, "status").and_then(|s| match s.trim() {
                "queued" => Some(MediaGenerationStatus::Queued),
                "submitting" => Some(MediaGenerationStatus::Submitting),
                "rendering" => Some(MediaGenerationStatus::Rendering),
                "downloading" => Some(MediaGenerationStatus::Downloading),
                "ready" => Some(MediaGenerationStatus::Ready),
                "failed" => Some(MediaGenerationStatus::Failed),
                "cancelled" => Some(MediaGenerationStatus::Cancelled),
                _ => None,
            });
            let conversation_id = query_param(query, "conversation_id");
            let limit = query_param(query, "limit")
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(100);
            let store_clone = store.clone();
            let list_res = crate::spawn_blocking(move || {
                store_clone.list_jobs(
                    owner_id,
                    modality,
                    status,
                    conversation_id.as_deref(),
                    limit,
                )
            })
            .await;
            match list_res {
                Ok(Ok((generations, total))) => {
                    let resp = ListMediaGenerationsResponse { generations, total };
                    let payload = serde_json::to_value(&resp).unwrap_or_else(|_| json!({}));
                    Some(v4_conditional_read_response(
                        method, headers, &payload, request_id,
                    ))
                }
                _ => Some(v4_internal_error(
                    method,
                    "Failed to list media generations",
                    path,
                    request_id,
                )),
            }
        }
        MediaGenRoute::GenerationsCreate => {
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let parsed_req: CreateMediaGenerationRequest =
                match serde_json::from_value(Value::Object(obj)) {
                    Ok(r) => r,
                    Err(e) => {
                        return Some(v4_bad_request(
                            method,
                            &format!("Invalid media generation request: {e}"),
                            path,
                            request_id,
                        ));
                    }
                };
            match start_media_generation(routes, owner_id, &tenant, principal, parsed_req).await {
                Ok((job, Some(done_rx))) => {
                    let settled = done_rx.await.unwrap_or(job);
                    let status = match settled.status {
                        MediaGenerationStatus::Ready => StatusCode::OK,
                        MediaGenerationStatus::Cancelled => StatusCode::OK,
                        MediaGenerationStatus::Failed => StatusCode::BAD_GATEWAY,
                        _ => StatusCode::ACCEPTED,
                    };
                    let payload = serde_json::to_value(&settled).unwrap_or_else(|_| json!({}));
                    Some(v4_json_response(method, status, &payload, request_id))
                }
                Ok((job, None)) => {
                    let payload = serde_json::to_value(&job).unwrap_or_else(|_| json!({}));
                    Some(v4_json_response(
                        method,
                        StatusCode::ACCEPTED,
                        &payload,
                        request_id,
                    ))
                }
                Err((status, code, msg)) => Some(v4_problem_with_code(
                    method, status, code, &msg, path, request_id,
                )),
            }
        }
        MediaGenRoute::GenerationGet(generation_id) => {
            let store_clone = store.clone();
            let gen_id = generation_id.clone();
            let found = crate::spawn_blocking(move || store_clone.get_job(owner_id, &gen_id)).await;
            match found {
                Ok(Ok(Some(job))) => {
                    let payload = serde_json::to_value(&job).unwrap_or_else(|_| json!({}));
                    Some(v4_conditional_read_response(
                        method, headers, &payload, request_id,
                    ))
                }
                Ok(Ok(None)) => Some(v4_not_found(
                    method,
                    "Media generation not found",
                    path,
                    request_id,
                )),
                _ => Some(v4_internal_error(
                    method,
                    "Failed to load media generation",
                    path,
                    request_id,
                )),
            }
        }
        MediaGenRoute::GenerationCancel(generation_id) => {
            let store_clone = store.clone();
            let gen_id = generation_id.clone();
            let found = crate::spawn_blocking(move || store_clone.get_job(owner_id, &gen_id)).await;
            let mut job = match found {
                Ok(Ok(Some(j))) => j,
                Ok(Ok(None)) => {
                    return Some(v4_not_found(
                        method,
                        "Media generation not found",
                        path,
                        request_id,
                    ));
                }
                _ => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to load media generation",
                        path,
                        request_id,
                    ));
                }
            };
            routes
                .media_generation_runtime()
                .trigger_cancel(&generation_id);
            if !job.status.is_terminal() {
                let pct = job.progress_percent;
                let _ = transition_job(
                    &mut job,
                    MediaGenerationStatus::Cancelled,
                    pct,
                    Some("已取消".to_owned()),
                    now_millis(),
                );
                job.error = Some("Generation cancelled by user".to_owned());
                job.error_code = Some("cancelled".to_owned());
                persist_job(&store, &job).await;
                publish_job_updated(routes.push_hub(), &job);
                publish_job_settled(routes.push_hub(), &job);
            }
            let payload = serde_json::to_value(&job).unwrap_or_else(|_| json!({}));
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &payload,
                request_id,
            ))
        }
        MediaGenRoute::AssetGet(asset_id) => {
            let store_clone = store.clone();
            let aid = asset_id.clone();
            let opened =
                crate::spawn_blocking(move || -> std::io::Result<Option<(_, std::fs::File)>> {
                    let Some((asset, blob_path)) = store_clone.read_asset(owner_id, &aid)? else {
                        return Ok(None);
                    };
                    let file = std::fs::File::open(blob_path)?;
                    Ok(Some((asset, file)))
                })
                .await;
            let (asset, file) = match opened {
                Ok(Ok(Some((asset, f)))) => (asset, tokio::fs::File::from_std(f)),
                Ok(Ok(None)) => {
                    return Some(v4_not_found(
                        method,
                        "Media asset not found",
                        path,
                        request_id,
                    ));
                }
                _ => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to open media asset",
                        path,
                        request_id,
                    ));
                }
            };
            let download = query_param(query, "download")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let mut extra = vec![(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))];
            if download {
                extra.push((
                    CONTENT_DISPOSITION,
                    attachment_content_disposition(&asset.filename),
                ));
            }
            let options = crate::static_http::StaticOptions {
                content_type: Some(
                    HeaderValue::from_str(&asset.mime_type)
                        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
                ),
                cache_control: "private, no-store",
                is_font: false,
                advertise_accept_ranges: true,
                cache_representation: false,
            };
            Some(
                match crate::static_http::serve_open_file_result(method, headers, file, options)
                    .await
                {
                    Ok(mut response) => {
                        response.headers_mut().extend(extra);
                        response
                    }
                    Err(StatusCode::NOT_FOUND) => {
                        v4_not_found(method, "Media asset not found", path, request_id)
                    }
                    Err(_) => v4_internal_error(method, "Internal server error", path, request_id),
                },
            )
        }
    }
}

/// Legacy compatibility helper used by `POST /api/v4/images/generate`: routes
/// v2 owners through the unified multimodal engine so all providers (OpenAI,
/// Gemini, Seedream, MiniMax, DashScope) work seamlessly while returning the
/// legacy `/api/images/gen_...` URL fields alongside `generation_id`,
/// `asset_id`, and `assets`. Returns `None` for legacy flat non-v2 documents
/// without compiled v2 image routes so callers can fall back to flat resolution.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_execute_legacy_image_generate(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    principal: Option<&AuthContext>,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let prompt = obj
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return Some(v4_bad_request(
            method,
            "prompt is required",
            path,
            request_id,
        ));
    }

    let Ok((_catalog, _compiled, doc)) =
        compile_owner_capabilities(routes, owner_user_id, tenant_id).await
    else {
        return None;
    };
    if !doc.contains_key("contract_version") {
        return None;
    }
    let req_model = obj
        .get("model")
        .or_else(|| obj.get("model_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let req_provider = obj
        .get("provider_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let health_snap = routes.media_generation_runtime().health_snapshot();
    let quotas = collect_quota_snapshots(routes, owner_user_id, &doc);
    let discovery_ctx = MediaDiscoveryContext {
        now: now_seconds(),
        health: Some(&health_snap),
        account_quotas: (!quotas.is_empty()).then_some(&quotas),
        extra_media_facts: None,
    };
    if select_media_routes(
        &doc,
        MediaModality::Image,
        req_model.as_deref(),
        req_provider.as_deref(),
        &discovery_ctx,
    )
    .is_empty()
    {
        return None;
    }

    // Extract optional legacy reference images (`source_images` / `history`).
    let mut input_refs = Vec::new();
    for key in ["source_images", "history"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                let candidate = item.as_str().or_else(|| {
                    item.as_object()
                        .and_then(|o| o.get("url").and_then(Value::as_str))
                });
                if let Some(raw) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
                    if raw.starts_with("data:") {
                        input_refs.push(MediaInputRef {
                            role: MediaInputRole::ReferenceImage,
                            asset_id: None,
                            url: None,
                            data_uri: Some(raw.to_owned()),
                            mime_type: None,
                            name: None,
                        });
                    } else {
                        input_refs.push(MediaInputRef {
                            role: MediaInputRole::ReferenceImage,
                            asset_id: None,
                            url: Some(raw.to_owned()),
                            data_uri: None,
                            mime_type: None,
                            name: None,
                        });
                    }
                }
            }
        }
    }

    let mut params = Map::new();
    for key in [
        "aspect_ratio",
        "resolution",
        "size",
        "quality",
        "n",
        "count",
        "seed",
    ] {
        if let Some(val) = obj.get(key) {
            if !val.is_null() {
                params.insert(key.to_owned(), val.clone());
            }
        }
    }

    let req = CreateMediaGenerationRequest {
        modality: MediaModality::Image,
        prompt: prompt.to_owned(),
        model_id: req_model,
        provider_id: req_provider,
        conversation_id: obj
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        params,
        input_refs,
        wait: Some(true),
    };

    let save = obj.get("save").and_then(Value::as_bool).unwrap_or(true);
    Some(
        match start_media_generation(routes, owner_user_id, tenant_id, principal, req).await {
            Ok((job, Some(done_rx))) => {
                let settled = done_rx.await.unwrap_or(job);
                if settled.status != MediaGenerationStatus::Ready || settled.assets.is_empty() {
                    let detail = settled
                        .error
                        .unwrap_or_else(|| "Image generation failed".to_owned());
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::BAD_GATEWAY,
                        settled.error_code.as_deref().unwrap_or("generation_failed"),
                        &detail,
                        path,
                        request_id,
                    ));
                }
                let first = &settled.assets[0];
                let mut url_out = first.asset_url.clone();
                let mut filename_out = first.filename.clone();
                if save {
                    // Mirror to legacy uploads/images/gen_* so legacy consumers expecting
                    // `/api/images/gen_*` stay 100% compatible alongside `/api/v4/media/assets/*`.
                    let store = GenerationStore::open(&routes.data_dir());
                    let aid = first.asset_id.clone();
                    let images_dir = routes.uploads_dir().join("images");
                    let ext = first
                        .filename
                        .rsplit('.')
                        .next()
                        .map(|e| format!(".{e}"))
                        .unwrap_or_else(|| ".png".to_owned());
                    let legacy_name = format!(
                        "gen_{}_{}{ext}",
                        now_millis(),
                        random_hex(6).unwrap_or_else(|_| "0".to_owned())
                    );
                    let legacy_name_clone = legacy_name.clone();
                    if let Ok(Ok(true)) = crate::spawn_blocking(move || -> std::io::Result<bool> {
                        if let Some((_, blob_path)) = store.read_asset(owner_user_id, &aid)? {
                            std::fs::create_dir_all(&images_dir)?;
                            std::fs::copy(&blob_path, images_dir.join(&legacy_name_clone))?;
                            return Ok(true);
                        }
                        Ok(false)
                    })
                    .await
                    {
                        url_out = format!("/api/images/{legacy_name}");
                        filename_out = legacy_name;
                    }
                }
                let mut out = Map::new();
                out.insert("ok".to_owned(), Value::Bool(true));
                out.insert("saved".to_owned(), Value::Bool(save));
                out.insert(
                    "generation_id".to_owned(),
                    Value::String(settled.generation_id.clone()),
                );
                out.insert("asset_id".to_owned(), Value::String(first.asset_id.clone()));
                out.insert(
                    "asset_url".to_owned(),
                    Value::String(first.asset_url.clone()),
                );
                out.insert("url".to_owned(), Value::String(url_out.clone()));
                out.insert("image_url".to_owned(), Value::String(url_out));
                out.insert("filename".to_owned(), Value::String(filename_out));
                out.insert("model".to_owned(), Value::String(settled.model_id.clone()));
                out.insert(
                    "provider_id".to_owned(),
                    Value::String(settled.provider_id.clone()),
                );
                out.insert("prompt".to_owned(), Value::String(settled.prompt.clone()));
                if let Some(rp) = settled.revised_prompt.as_ref() {
                    out.insert("revised_prompt".to_owned(), Value::String(rp.clone()));
                }
                if let Some(rt) = settled.response_text.as_ref() {
                    out.insert("response_text".to_owned(), Value::String(rt.clone()));
                }
                out.insert(
                    "assets".to_owned(),
                    serde_json::to_value(&settled.assets).unwrap_or_else(|_| json!([])),
                );
                out.insert(
                    "subscription_source".to_owned(),
                    serde_json::to_value(&settled.subscription_source).unwrap_or(Value::Null),
                );
                v4_json_response(method, StatusCode::OK, &Value::Object(out), request_id)
            }
            Ok((job, None)) => {
                let payload = serde_json::to_value(&job).unwrap_or_else(|_| json!({}));
                v4_json_response(method, StatusCode::ACCEPTED, &payload, request_id)
            }
            Err((status, code, msg)) => {
                v4_problem_with_code(method, status, code, &msg, path, request_id)
            }
        },
    )
}

/// Ensure legacy `MediaExecutionProtocol` import stays active across build configs.
#[allow(dead_code)]
fn _protocol_tag(protocol: MediaExecutionProtocol) -> &'static str {
    match protocol {
        MediaExecutionProtocol::Sync => "sync",
        MediaExecutionProtocol::AsyncPoll => "async_poll",
        MediaExecutionProtocol::SseStream => "sse_stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::push::client::PushClient;
    use crate::push::hub::PushHub;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct FakeRoutingStore {
        doc: Value,
    }

    impl ApiStoragePort for FakeRoutingStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(json!({ "document": self.doc })),
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn owner_ctx(user_id: i64) -> AuthContext {
        AuthContext {
            key_id: format!("session-{user_id}"),
            name: format!("user{user_id}"),
            scopes: BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(user_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_body_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sample_v2_doc(base_url: &str, overflow_url: Option<&str>) -> Value {
        let mut providers = vec![json!({
            "provider_id": "oauth_google_gemini",
            "display_name": "Google Gemini OAuth",
            "protocol": "gemini",
            "base_url": base_url
        })];
        let mut accesses = vec![json!({
            "provider_access_id": "acc_gemini",
            "provider_id": "oauth_google_gemini",
            "enabled": true
        })];
        let mut connections = vec![json!({
            "connection_id": "conn_gemini",
            "provider_access_id": "acc_gemini",
            "provider_id": "oauth_google_gemini",
            "base_url": base_url,
            "protocol": "gemini",
            "enabled": true
        })];
        let mut credentials = vec![json!({
            "credential_id": "cred_gemini",
            "provider_access_id": "acc_gemini",
            "provider_id": "oauth_google_gemini",
            "kind": "oauth",
            "enabled": true
        })];

        if let Some(ov_url) = overflow_url {
            providers.push(json!({
                "provider_id": "sub_credit_google_gemini",
                "display_name": "Google Gemini API Credit",
                "protocol": "gemini",
                "base_url": ov_url
            }));
            accesses.push(json!({
                "provider_access_id": "acc_gemini_credit",
                "provider_id": "sub_credit_google_gemini",
                "enabled": true
            }));
            connections.push(json!({
                "connection_id": "conn_gemini_credit",
                "provider_access_id": "acc_gemini_credit",
                "provider_id": "sub_credit_google_gemini",
                "base_url": ov_url,
                "protocol": "gemini",
                "enabled": true
            }));
            credentials.push(json!({
                "credential_id": "cred_gemini_credit",
                "provider_access_id": "acc_gemini_credit",
                "provider_id": "sub_credit_google_gemini",
                "kind": "api_key",
                "enabled": true
            }));
        }

        json!({
            "contract_version": "tofu.model-routing/v2",
            "providers": providers,
            "provider_accesses": accesses,
            "connections": connections,
            "credentials": credentials,
            "offerings": [],
            "deployments": []
        })
    }

    async fn spawn_mock_http_server(
        handler: impl Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let (status, ct, body) = h(method, path);
                    let reason = match status {
                        200 => "OK",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn unified_capabilities_and_sync_image_asset_with_owner_isolation() {
        let png_bytes: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00,
            0x00,
        ];
        let b64 = STANDARD.encode(&png_bytes);
        let mock_url = spawn_mock_http_server(move |_method, _path| {
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            {"text": "Rendered editorial illustration"},
                            {"inlineData": {"mimeType": "image/png", "data": b64}}
                        ]
                    }
                }]
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&mock_url, None),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = owner_ctx(1);
        let owner2 = owner_ctx(2);

        // 1. Capabilities unlock all 4 modalities from one Google Gemini subscription.
        let cap_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/media/capabilities",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "req-cap",
        )
        .await
        .unwrap();
        assert_eq!(cap_resp.status(), StatusCode::OK);
        let cap_json = read_body_json(cap_resp).await;
        let mods = cap_json["data"]["modalities"].as_array().unwrap();
        assert_eq!(mods.len(), 4);
        assert!(mods.iter().all(|m| m["unlocked"] == true));

        // 2. Sync image generation persists job + asset + spend ledger.
        let create_body = serde_json::to_vec(&json!({
            "modality": "image",
            "prompt": "A calm editorial studio desk in warm daylight",
            "model_id": "gemini-3.1-flash-image-preview",
            "wait": true
        }))
        .unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        let create_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner1),
            "req-img",
        )
        .await
        .unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK);
        let created = read_body_json(create_resp).await;
        let job = &created["data"];
        assert_eq!(job["status"], "ready");
        let asset_id = job["assets"][0]["asset_id"].as_str().unwrap().to_owned();
        let gen_id = job["generation_id"].as_str().unwrap().to_owned();
        assert_eq!(job["assets"][0]["width"], 16);
        assert_eq!(job["assets"][0]["height"], 16);

        // 3. Asset playback serves bytes with Accept-Ranges + nosniff to owner 1.
        let asset_resp = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/assets/{asset_id}"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "req-asset-1",
        )
        .await
        .unwrap();
        assert_eq!(asset_resp.status(), StatusCode::OK);
        assert_eq!(
            asset_resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(asset_resp.headers().get("accept-ranges").unwrap(), "bytes");
        let served_bytes = asset_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(served_bytes.as_ref(), png_bytes.as_slice());

        // 4. Cross-owner isolation: owner 2 gets 404 for both job and asset.
        let cross_job = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/generations/{gen_id}"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner2),
            "req-cross-job",
        )
        .await
        .unwrap();
        assert_eq!(cross_job.status(), StatusCode::NOT_FOUND);
        let cross_asset = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/assets/{asset_id}"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner2),
            "req-cross-asset",
        )
        .await
        .unwrap();
        assert_eq!(cross_asset.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn async_video_polls_pushes_events_and_overflows_on_429() {
        let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
        let primary_url = spawn_mock_http_server(|_m, _p| {
            (
                429,
                "application/json",
                br#"{"error":{"message":"quota exhausted"}}"#.to_vec(),
            )
        })
        .await;

        let poll_hits = Arc::new(AtomicUsize::new(0));
        let poll_hits_clone = Arc::clone(&poll_hits);
        let mp4_clone = mp4_bytes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ov_addr = listener.local_addr().unwrap();
        let ov_url = format!("http://{ov_addr}");
        let ov_url_for_resp = ov_url.clone();
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits = Arc::clone(&poll_hits_clone);
                let mp4 = mp4_clone.clone();
                let base = ov_url_for_resp.clone();
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, ct, body) = if path.contains(":predictLongRunning") {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(&json!({"name": "operations/veo-op-1"})).unwrap(),
                        )
                    } else if path.contains("operations/veo-op-1") {
                        let c = hits.fetch_add(1, Ordering::SeqCst);
                        if c == 0 {
                            (
                                200,
                                "application/json",
                                serde_json::to_vec(
                                    &json!({"done": false, "metadata": {"progressPercent": 45}}),
                                )
                                .unwrap(),
                            )
                        } else {
                            (
                                200,
                                "application/json",
                                serde_json::to_vec(&json!({
                                    "done": true,
                                    "response": {
                                        "generateVideoResponse": {
                                            "generatedSamples": [{
                                                "video": {"uri": format!("{base}/files/out.mp4")}
                                            }]
                                        }
                                    }
                                }))
                                .unwrap(),
                            )
                        }
                    } else {
                        (200, "video/mp4", mp4)
                    };
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new("1".to_owned(), "req-ws".to_owned(), 64));
        let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        hub.subscribe(sock_id, "media_generation", "*");

        let store = Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&primary_url, Some(&ov_url)),
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(tmp.path())
            .with_push_hub(Arc::clone(&hub));
        let owner1 = owner_ctx(1);

        let create_body = serde_json::to_vec(&json!({
            "modality": "video",
            "prompt": "Slow dolly shot over misty mountains",
            "model_id": "veo-3.1-generate-preview",
            "wait": false
        }))
        .unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        let create_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner1),
            "req-vid",
        )
        .await
        .unwrap();
        assert_eq!(create_resp.status(), StatusCode::ACCEPTED);
        let created = read_body_json(create_resp).await;
        let gen_id = created["data"]["generation_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Wait until settled via GET poll.
        let mut final_job = Value::Null;
        for _ in 0..160 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let get_resp = handle(
                &routes,
                &Method::GET,
                &format!("/api/v4/media/generations/{gen_id}"),
                None,
                &HeaderMap::new(),
                &[],
                Some(&owner1),
                "req-poll",
            )
            .await
            .unwrap();
            let v = read_body_json(get_resp).await;
            final_job = v["data"].clone();
            if v["data"]["status"] == "ready" || v["data"]["status"] == "failed" {
                break;
            }
        }
        assert_eq!(final_job["status"], "ready", "final_job={final_job}");
        assert_eq!(final_job["provider_id"], "sub_credit_google_gemini");
        assert_eq!(final_job["assets"][0]["mime_type"], "video/mp4");
        assert!(poll_hits.load(Ordering::SeqCst) >= 2);

        // Verify PushHub received settled event.
        let mut saw_settled = false;
        while let Some(outgoing) = client.try_next() {
            if let crate::push::client::Outgoing::Text(frame) = outgoing {
                if frame.contains("\"media_generation.settled\"") {
                    saw_settled = true;
                }
            }
        }
        assert!(
            saw_settled,
            "PushHub should deliver media_generation.settled"
        );
    }

    #[tokio::test]
    async fn cancel_endpoint_stops_inflight_generation() {
        let slow_url = spawn_mock_http_server(|_m, path| {
            if path.contains(":predictLongRunning") {
                (
                    200,
                    "application/json",
                    serde_json::to_vec(&json!({"name": "operations/slow-op"})).unwrap(),
                )
            } else {
                (
                    200,
                    "application/json",
                    serde_json::to_vec(
                        &json!({"done": false, "metadata": {"progressPercent": 10}}),
                    )
                    .unwrap(),
                )
            }
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&slow_url, None),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = owner_ctx(1);

        let create_body = serde_json::to_vec(&json!({
            "modality": "video",
            "prompt": "Endless ocean waves",
            "model_id": "veo-3.1-generate-preview",
            "wait": false
        }))
        .unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        let create_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner1),
            "req-cancel-create",
        )
        .await
        .unwrap();
        let created = read_body_json(create_resp).await;
        let gen_id = created["data"]["generation_id"]
            .as_str()
            .unwrap()
            .to_owned();

        tokio::time::sleep(Duration::from_millis(60)).await;
        let cancel_resp = handle(
            &routes,
            &Method::POST,
            &format!("/api/v4/media/generations/{gen_id}/cancel"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "req-cancel",
        )
        .await
        .unwrap();
        assert_eq!(cancel_resp.status(), StatusCode::OK);
        let cancelled = read_body_json(cancel_resp).await;
        assert_eq!(cancelled["data"]["status"], "cancelled");
    }
}
