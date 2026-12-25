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
//!   document, OAuth tokens, live quota snapshots, and shared owner/tenant-scoped
//!   `OwnerRouteHealth` (hydrated from durable `SupplyHealthLedger`).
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
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use http::header::{HeaderName, HeaderValue, CONTENT_DISPOSITION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch, OnceCell};

use tofu_contracts::generated_media_generation::{
    CreateMediaGenerationRequest, ListMediaGenerationsResponse, MediaCapabilitiesCatalog,
    MediaGenerationJob, MediaGenerationStatus, MediaInputRef, MediaInputRole, MediaModality,
};
use tofu_core_utils::resilient_http::parse_retry_after_from_map;
use tofu_media_studio::generation::adapters::{
    adapter_for, AdapterContext, AdapterPollOutcome, AdapterSubmitOutcome, GenerationSubmitInput,
    MediaGenerationAdapter, PreparedHttpRequest, RawGeneratedAsset, RemoteAssetRef,
    ResolvedMediaInputs,
};
use tofu_media_studio::generation::state_machine::{
    next_generation_id, sniff_media_mime_ext, transition_job, GenerationStore, JobCommitOutcome,
};
use tofu_media_studio::motion::cinema::{
    resolve_binary,
    score::{stitch_narration_segments, NarrationSegmentInput},
};
use tofu_model_routing::candidate::{QuotaSnapshot, QuotaWindow};
use tofu_model_routing::health::{target_for_failure, HealthTable};
use tofu_model_routing::media_capabilities::{
    compile_media_routes, select_media_routes, CompiledMediaRoute, MediaDiscoveryContext,
};

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::AuthMode;
use crate::push::hub::PushHub;
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_bounded, read_regular_nofollow_in_dir_bounded,
    BoundedReadError,
};
use crate::routes::fernet::open_bound_secret;
use crate::routes::http_client::{
    request_bytes, request_bytes_public_validated_redirects,
    request_bytes_validated_redirects_after_initial, resolve_secret_plaintext,
    validate_public_fetch_url_async, OutboundError, OutboundResponse,
};
use crate::routes::oauth_live_quota::{
    resolve_claude_bearer, resolve_claude_bearer_for_owner, resolve_codex_bearer,
    resolve_codex_bearer_for_owner,
};
use crate::routes::{
    attachment_content_disposition, now_millis, now_seconds, parse_json_body,
    percent_decode_segment, query_param, random_hex, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError, SharedOwnerRouteHealth,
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

const MEDIA_NOT_DELIVERED_PREFIX: &str = "media_provider_not_delivered:";
const DELIVERY_UNKNOWN_PREFIX: &str = "delivery_unknown:";

fn media_not_delivered_error(detail: impl AsRef<str>) -> String {
    let trimmed = detail.as_ref().trim();
    if trimmed.starts_with(MEDIA_NOT_DELIVERED_PREFIX) {
        trimmed.to_owned()
    } else {
        format!("{MEDIA_NOT_DELIVERED_PREFIX} {trimmed}")
    }
}

fn delivery_unknown_error(detail: impl AsRef<str>) -> String {
    let trimmed = detail.as_ref().trim();
    if trimmed.starts_with(DELIVERY_UNKNOWN_PREFIX) {
        trimmed.to_owned()
    } else {
        format!("{DELIVERY_UNKNOWN_PREFIX} {trimmed}")
    }
}

/// Only error codes proven to have failed before any billable delivery are
/// classified as `media_provider_not_delivered:`; all other failures default
/// fail-closed to `delivery_unknown:`.
fn is_provably_not_delivered_error_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "missing_provider_credentials"
                | "adapter_prepare_failed"
                | "credential_rejected"
                | "payment_required"
                | "subscription_quota_exhausted"
                | "credential_deployment_forbidden"
                | "provider_unbilled_rejection"
        )
    )
}

struct ActiveJobControl {
    cancel_tx: watch::Sender<bool>,
    upstream_cancel_sent: bool,
}

/// Instance-scoped runtime coordinator attached to [`NativeRoutes`] (zero
/// process globals so multi-tenant and test instances stay fully isolated).
#[derive(Clone, Default)]
pub(crate) struct MediaGenerationRuntime {
    active_cancels: Arc<Mutex<HashMap<String, ActiveJobControl>>>,
    recovered: Arc<OnceCell<()>>,
}

impl MediaGenerationRuntime {
    fn register_cancel(&self, generation_id: &str) -> watch::Receiver<bool> {
        let (cancel_tx, rx) = watch::channel(false);
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(
            generation_id.to_owned(),
            ActiveJobControl {
                cancel_tx,
                upstream_cancel_sent: false,
            },
        );
        rx
    }

    fn try_register_cancel(&self, generation_id: &str) -> Option<watch::Receiver<bool>> {
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(generation_id) {
            return None;
        }
        let (cancel_tx, rx) = watch::channel(false);
        guard.insert(
            generation_id.to_owned(),
            ActiveJobControl {
                cancel_tx,
                upstream_cancel_sent: false,
            },
        );
        Some(rx)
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
        if let Some(ctrl) = guard.get(generation_id) {
            let _ = ctrl.cancel_tx.send(true);
            true
        } else {
            false
        }
    }

    /// Claim the single upstream cancel dispatch for a caller that just won
    /// the non-terminal -> `Cancelled` transition (must run before `trigger_cancel`).
    fn claim_upstream_cancel_for_terminal_transition(&self, generation_id: &str) -> bool {
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(generation_id) {
            Some(ctrl) => {
                if ctrl.upstream_cancel_sent {
                    false
                } else {
                    ctrl.upstream_cancel_sent = true;
                    true
                }
            }
            None => true,
        }
    }

    /// Claim the single upstream cancel dispatch from an active worker task
    /// (covers jobs whose `provider_task_id` arrived after `GenerationCancel` won).
    fn claim_active_upstream_cancel(&self, generation_id: &str) -> bool {
        let mut guard = self
            .active_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(generation_id) {
            Some(ctrl) if !ctrl.upstream_cancel_sent => {
                ctrl.upstream_cancel_sent = true;
                true
            }
            _ => false,
        }
    }

    async fn ensure_recovered(&self, routes: &NativeRoutes, store: &GenerationStore) {
        if self.recovered.initialized() {
            return;
        }
        let _ = self
            .recovered
            .get_or_try_init(|| async {
                let store_clone = store.clone();
                let now_ms = now_millis();
                let resumable =
                    crate::spawn_blocking(move || store_clone.recover_inflight_jobs(now_ms))
                        .await
                        .map_err(|_| ())?
                        .map_err(|_| ())?;
                if resumable.is_empty() {
                    return Ok(());
                }
                let mut owner_cache: HashMap<
                    (i64, String),
                    (Vec<CompiledMediaRoute>, Map<String, Value>),
                > = HashMap::new();
                let mut had_storage_error = false;
                let push_hub = routes.push_hub().cloned();
                for mut job in resumable {
                    let Some(provider_task_id) = job
                        .provider_task_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let key = (job.owner_user_id, job.tenant_id.clone());
                    if !owner_cache.contains_key(&key) {
                        match compile_owner_capabilities(routes, job.owner_user_id, &job.tenant_id)
                            .await
                        {
                            Ok((_, compiled, doc)) => {
                                owner_cache.insert(key.clone(), (compiled, doc));
                            }
                            Err(err) => {
                                eprintln!(
                                    "[media_generations] deferring recovery for owner={} tenant={}: {}",
                                    job.owner_user_id, job.tenant_id, err.message
                                );
                                had_storage_error = true;
                                continue;
                            }
                        }
                    }
                    let Some((compiled, doc)) = owner_cache.get(&key) else {
                        continue;
                    };
                    let Some(route) = match_job_route(compiled, &job).cloned() else {
                        settle_recovery_failure(
                            store,
                            push_hub.as_ref(),
                            &mut job,
                            "recovery_unavailable",
                            "Original provider route for in-flight generation is no longer configured",
                        )
                        .await;
                        continue;
                    };
                    let ctx = resolve_route_adapter_context(
                        routes,
                        job.owner_user_id,
                        &job.tenant_id,
                        None,
                        doc,
                        &route,
                    )
                    .await;
                    if context_missing_required_credentials(&route, &ctx) {
                        settle_recovery_failure(
                            store,
                            push_hub.as_ref(),
                            &mut job,
                            "recovery_unavailable",
                            "Provider credentials could not be resolved to resume in-flight generation",
                        )
                        .await;
                        continue;
                    }
                    let adapter = adapter_for(job.provider_adapter);
                    let Some(poll_request) =
                        adapter.prepare_poll(&ctx, job.modality, &provider_task_id)
                    else {
                        settle_recovery_failure(
                            store,
                            push_hub.as_ref(),
                            &mut job,
                            "recovery_unavailable",
                            "Adapter does not support resuming async polling for this generation",
                        )
                        .await;
                        continue;
                    };
                    let remaining = remaining_poll_wall(&job, now_millis());
                    if remaining.is_zero() {
                        settle_recovery_failure(
                            store,
                            push_hub.as_ref(),
                            &mut job,
                            "generation_timeout",
                            "Provider generation timed out before settling",
                        )
                        .await;
                        continue;
                    }
                    let Some(cancel_rx) = self.try_register_cancel(&job.generation_id) else {
                        continue;
                    };
                    let runtime = self.clone();
                    let route_health = Arc::clone(&routes.route_health);
                    let store_for_task = store.clone();
                    let hub_for_task = push_hub.clone();
                    crate::spawn_task(async move {
                        resume_generation_job(
                            runtime,
                            route_health,
                            hub_for_task,
                            store_for_task,
                            route,
                            ctx,
                            job,
                            provider_task_id,
                            poll_request,
                            remaining,
                            cancel_rx,
                        )
                        .await;
                    });
                }
                if had_storage_error {
                    Err(())
                } else {
                    Ok(())
                }
            })
            .await;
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

fn record_media_route_failure(
    route_health: &SharedOwnerRouteHealth,
    tenant_id: &str,
    owner_user_id: i64,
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
    route_health
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_failure(
            tenant_id,
            owner_user_id,
            target,
            reason,
            None,
            now_seconds(),
        );
}

fn record_media_route_success(
    route_health: &SharedOwnerRouteHealth,
    tenant_id: &str,
    owner_user_id: i64,
    route: &CompiledMediaRoute,
) {
    route_health
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_success(
            tenant_id,
            owner_user_id,
            &route.capability.provider_id,
            &route.capability.deployment_id,
            &route.connection_id,
            &route.credential_id,
            route.account_id.as_deref().unwrap_or(""),
        );
}

/// Compile the owner's full unified 4-modality catalog & ordered routes from
/// `model_routing.get`, live OAuth quotas, and the shared owner/tenant-scoped
/// `OwnerRouteHealth` hydrated from durable `SupplyHealthLedger`.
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
    let (catalog, compiled, doc, _health) =
        compile_owner_capabilities_with_health(routes, owner_user_id, tenant_id).await?;
    Ok((catalog, compiled, doc))
}

type CompiledCapabilitiesWithHealth = (
    MediaCapabilitiesCatalog,
    Vec<CompiledMediaRoute>,
    Map<String, Value>,
    HealthTable,
);

async fn compile_owner_capabilities_with_health(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Result<CompiledCapabilitiesWithHealth, RouteStorageError> {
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

    let health_snap = routes
        .route_health_for_owner(owner_user_id, tenant_id)
        .await;
    let quotas = collect_quota_snapshots(routes, owner_user_id, &doc);
    let ctx = MediaDiscoveryContext {
        now: now_seconds(),
        health: Some(&health_snap),
        account_quotas: (!quotas.is_empty()).then_some(&quotas),
        extra_media_facts: None,
    };
    let (catalog, compiled) = compile_media_routes(&doc, &ctx);
    Ok((catalog, compiled, doc, health_snap))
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
        if matches!(sub_id.as_str(), "codex" | "openai" | "chatgpt") {
            let bearer = match principal {
                Some(ctx) => resolve_codex_bearer(routes, owner_user_id, ctx, Some(doc)).await,
                None => {
                    let allow_host_files =
                        can_use_host_oauth_files_for_owner(routes, owner_user_id, tenant_id);
                    resolve_codex_bearer_for_owner(
                        routes,
                        owner_user_id,
                        tenant_id,
                        allow_host_files,
                        Some(doc),
                    )
                    .await
                }
            };
            if let Some(bearer) = bearer {
                api_key = bearer.access_token;
                if let Some(acct) = bearer.chatgpt_account_id {
                    extra_headers.push(("chatgpt-account-id".to_owned(), acct));
                }
            }
        } else if sub_id == "claude" {
            let bearer = match principal {
                Some(ctx) => resolve_claude_bearer(routes, owner_user_id, ctx, Some(doc)).await,
                None => {
                    let allow_host_files =
                        can_use_host_oauth_files_for_owner(routes, owner_user_id, tenant_id);
                    resolve_claude_bearer_for_owner(
                        routes,
                        owner_user_id,
                        tenant_id,
                        allow_host_files,
                        Some(doc),
                    )
                    .await
                }
            };
            if let Some(bearer) = bearer {
                api_key = bearer.access_token;
            }
        }
        if api_key.is_empty()
            && !sub_id.is_empty()
            && !matches!(sub_id.as_str(), "codex" | "claude")
        {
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

fn can_use_host_oauth_files_for_owner(routes: &NativeRoutes, owner: i64, tenant_id: &str) -> bool {
    owner == PERSONAL_USER_ID
        && (tenant_id.is_empty() || tenant_id == "1" || tenant_id == "default")
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        )
}

fn route_allows_anonymous(route: &CompiledMediaRoute) -> bool {
    matches!(
        route.credential_kind.trim().to_ascii_lowercase().as_str(),
        "none" | "anonymous" | "no_auth" | "auth_optional"
    ) || route.protocol.trim().eq_ignore_ascii_case("local")
}

fn context_missing_required_credentials(route: &CompiledMediaRoute, ctx: &AdapterContext) -> bool {
    ctx.api_key.trim().is_empty()
        && !is_loopback_base(&ctx.base_url)
        && !route_allows_anonymous(route)
}

/// Match the exact compiled route that owns an already-submitted generation job
/// so recovery polling and upstream cancellation never target a different
/// provider, adapter, or subscription account.
fn match_job_route<'a>(
    compiled: &'a [CompiledMediaRoute],
    job: &MediaGenerationJob,
) -> Option<&'a CompiledMediaRoute> {
    let want_cred = job
        .subscription_source
        .credential_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let want_acct = job
        .subscription_source
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut best: Option<(u8, &'a CompiledMediaRoute)> = None;
    for route in compiled {
        if route.capability.modality != job.modality
            || !route
                .capability
                .provider_id
                .eq_ignore_ascii_case(&job.provider_id)
            || route.capability.provider_adapter != job.provider_adapter
        {
            continue;
        }
        let exact_wire = route
            .capability
            .wire_model_id
            .eq_ignore_ascii_case(&job.wire_model_id);
        let exact_model = route
            .capability
            .model_id
            .eq_ignore_ascii_case(&job.model_id);
        if !exact_wire && !exact_model {
            continue;
        }
        if let Some(acct) = want_acct {
            if route.account_id.as_deref().map(str::trim) != Some(acct) {
                continue;
            }
        }
        if let Some(cid) = want_cred {
            if route.credential_id.trim() != cid {
                continue;
            }
        }
        let rank = if exact_wire { 0 } else { 1 };
        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, route));
        }
    }
    best.map(|(_, r)| r)
}

fn remaining_poll_wall(job: &MediaGenerationJob, now_ms: i64) -> Duration {
    let origin_ms = job.started_at_ms.unwrap_or(job.created_at_ms);
    let elapsed_ms = now_ms.saturating_sub(origin_ms).max(0) as u64;
    Duration::from_secs(MAX_POLL_WALL_SECS).saturating_sub(Duration::from_millis(elapsed_ms))
}

/// Parse RFC 9110 §10.2.3 `Retry-After` via the shared
/// `tofu_core_utils::resilient_http::parse_retry_after_from_map` parser.
fn parse_retry_after_delay(headers: &HashMap<String, String>, now_secs: i64) -> Option<Duration> {
    parse_retry_after_from_map(headers, now_secs)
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
    tofu_contracts::net::is_loopback_url(base_url)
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
            let bytes = match read_regular_nofollow_bounded(&path, MAX_MEDIA_ASSET_BYTES) {
                Ok(bytes) => bytes,
                Err(BoundedReadError::NotFound) => {
                    return Err(format!("input asset '{asset_id_owned}' not found"));
                }
                Err(e) => {
                    return Err(format!("failed to read input asset bytes: {e}"));
                }
            };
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
        if let Some(legacy_name) = raw_url
            .strip_prefix("/uploads/images/")
            .or_else(|| raw_url.strip_prefix("/api/images/"))
        {
            // TODO(enterprise): scope legacy uploads/images/ by owner_user_id/tenant_id
            // once `/api/images/{filename}` stores per-owner ownership metadata.
            let raw_segment = legacy_name
                .split(['?', '#'])
                .next()
                .unwrap_or(legacy_name)
                .trim();
            if raw_segment.is_empty() || raw_segment.contains('/') {
                return Err("Invalid legacy upload image reference".to_owned());
            }
            let clean = percent_decode_segment(raw_segment).unwrap_or_default();
            if clean.is_empty()
                || clean == "."
                || clean.contains('/')
                || clean.contains('\\')
                || clean.contains("..")
                || clean.contains('\0')
            {
                return Err("Invalid legacy upload image reference".to_owned());
            }
            let images_dir = routes.uploads_dir().join("images");
            let clean_owned = clean.clone();
            let bytes = crate::spawn_blocking(move || {
                read_regular_nofollow_in_dir_bounded(
                    &images_dir,
                    &clean_owned,
                    MAX_MEDIA_ASSET_BYTES,
                )
            })
            .await
            .map_err(|e| format!("legacy image task failed: {e}"))?
            .map_err(|e| match e {
                BoundedReadError::NotFound => format!("legacy image '{clean}' not found: {e}"),
                other => format!("legacy image '{clean}' rejected: {other}"),
            })?;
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
    let mut out = ResolvedMediaInputs::default();
    for item in refs {
        let resolved = resolve_single_input_ref(routes, store, owner_user_id, item).await?;
        match item.role {
            MediaInputRole::FirstFrame => {
                out.first_frame_uri = Some(resolved);
            }
            MediaInputRole::LastFrame => {
                out.last_frame_uri = Some(resolved);
            }
            MediaInputRole::ReferenceImage => {
                out.reference_image_uris.push(resolved);
            }
            MediaInputRole::SourceAudio => {
                out.source_audio_uris.push(resolved);
            }
            MediaInputRole::SourceVideo => {
                out.source_video_uris.push(resolved);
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
        "channel": "media_generation",
        "taskId": job.generation_id,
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
        "channel": "media_generation",
        "taskId": job.generation_id,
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

async fn commit_job_async(
    store: &GenerationStore,
    job: &MediaGenerationJob,
) -> Option<JobCommitOutcome> {
    let store_clone = store.clone();
    let job_clone = job.clone();
    let gen_id = job.generation_id.clone();
    match crate::spawn_blocking(move || store_clone.commit_job(&job_clone)).await {
        Ok(Ok(outcome)) => Some(outcome),
        Ok(Err(err)) => {
            eprintln!("[media_generations] failed to persist job={gen_id}: {err}");
            None
        }
        Err(err) => {
            eprintln!("[media_generations] failed to join job save task job={gen_id}: {err}");
            None
        }
    }
}

/// Persist a non-terminal progress update under the terminal fence. Returns
/// `false` if a concurrent caller already settled the job to a terminal state
/// (updating `job` to that authoritative terminal record).
async fn persist_non_terminal_and_publish(
    store: &GenerationStore,
    push_hub: Option<&Arc<PushHub>>,
    job: &mut MediaGenerationJob,
) -> bool {
    let Some(outcome) = commit_job_async(store, job).await else {
        // Storage commit failed; never broadcast uncommitted phantom progress.
        return true;
    };
    if outcome.job.status.is_terminal() && !job.status.is_terminal() {
        *job = outcome.job;
        return false;
    }
    publish_job_updated(push_hub, job);
    true
}

async fn cancel_job_if_non_terminal(
    store: &GenerationStore,
    owner_user_id: i64,
    generation_id: &str,
) -> Result<Option<JobCommitOutcome>, String> {
    let store_clone = store.clone();
    let gen_id = generation_id.to_owned();
    crate::spawn_blocking(move || {
        store_clone.update_job_if_non_terminal(owner_user_id, &gen_id, |job| {
            let pct = job.progress_percent;
            if transition_job(
                job,
                MediaGenerationStatus::Cancelled,
                pct,
                Some("Cancelled".to_owned()),
                now_millis(),
            )
            .is_ok()
            {
                job.error = Some("Generation cancelled by user".to_owned());
                job.error_code = Some("cancelled".to_owned());
            }
        })
    })
    .await
    .map_err(|e| format!("failed to join cancel task: {e}"))?
    .map_err(|e| format!("failed to update media generation: {e}"))
}

async fn settle_recovery_failure(
    store: &GenerationStore,
    push_hub: Option<&Arc<PushHub>>,
    job: &mut MediaGenerationJob,
    code: &str,
    message: &str,
) {
    let pct = job.progress_percent;
    if transition_job(
        job,
        MediaGenerationStatus::Failed,
        pct,
        Some(message.to_owned()),
        now_millis(),
    )
    .is_ok()
    {
        job.error = Some(message.to_owned());
        job.error_code = Some(code.to_owned());
    }
    if let Some(outcome) = commit_job_async(store, job).await {
        *job = outcome.job;
        if outcome.transitioned_to_terminal {
            publish_job_updated(push_hub, job);
            publish_job_settled(push_hub, job);
        }
    }
}

fn spawn_upstream_cancel(generation_id: String, provider_id: String, req: PreparedHttpRequest) {
    crate::spawn_task(async move {
        match request_bytes(
            req.method,
            &req.url,
            &req.headers,
            req.body,
            POLL_TIMEOUT_SECS,
            false,
            MAX_CONTROL_RESPONSE_BYTES,
        )
        .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {}
            Ok(resp) => {
                let snippet: String = String::from_utf8_lossy(&resp.body)
                    .chars()
                    .take(240)
                    .collect();
                eprintln!(
                    "[media_generations] upstream cancel returned HTTP {} for generation={} provider={}: {}",
                    resp.status,
                    generation_id,
                    provider_id,
                    snippet.trim()
                );
            }
            Err(err) => {
                eprintln!(
                    "[media_generations] upstream cancel failed for generation={} provider={}: {}",
                    generation_id, provider_id, err.detail
                );
            }
        }
    });
}

fn is_overflowable_http_status(status: u16, body: &[u8]) -> Option<&'static str> {
    match status {
        401 => Some("credential_rejected"),
        402 => Some("payment_required"),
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
) -> Result<Option<OutboundResponse>, OutboundError> {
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
        ) => res.map(Some),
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
        let same_origin = same_origin_host(&item.url, provider_base_url);
        let resp = tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|v| *v) => return Ok(None),
            res = async {
                if same_origin {
                    // Owner-configured provider origins may be loopback in local
                    // deployments/tests, while every redirect hop is strictly
                    // SSRF-validated against public hosts.
                    request_bytes_validated_redirects_after_initial(
                        "GET",
                        &item.url,
                        &item.headers,
                        None,
                        DOWNLOAD_TIMEOUT_SECS,
                        MAX_MEDIA_ASSET_BYTES,
                        false,
                        Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"),
                    )
                    .await
                } else {
                    request_bytes_public_validated_redirects(
                        "GET",
                        &item.url,
                        &item.headers,
                        None,
                        DOWNLOAD_TIMEOUT_SECS,
                        MAX_MEDIA_ASSET_BYTES,
                        false,
                        Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"),
                    )
                    .await
                }
            } => res.map_err(|e| format!("asset download failed: {}", e.detail))?,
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

#[derive(Debug)]
enum PollLoopOutcome {
    Cancelled,
    Failed {
        code: String,
        message: String,
    },
    Ready {
        assets: Vec<RawGeneratedAsset>,
        cost_usd: Option<f64>,
    },
}

/// Shared asynchronous poll + follow-up fetch + remote asset download loop
/// used by both fresh submissions and crash-recovery resumptions.
#[allow(clippy::too_many_arguments)]
async fn poll_async_generation(
    push_hub: Option<&Arc<PushHub>>,
    store: &GenerationStore,
    adapter: &dyn MediaGenerationAdapter,
    job: &mut MediaGenerationJob,
    ctx: &AdapterContext,
    provider_task_id: &str,
    mut poll_request: PreparedHttpRequest,
    max_poll_wall: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> PollLoopOutcome {
    let poll_started = tokio::time::Instant::now();
    let mut poll_round: u32 = 0;
    let mut expecting_followup = false;
    let mut skip_next_sleep = false;
    let mut next_delay_override: Option<Duration> = None;
    let mut last_transient_error: Option<String> = None;

    loop {
        if *cancel_rx.borrow() {
            return PollLoopOutcome::Cancelled;
        }
        let Some(remaining) = max_poll_wall
            .checked_sub(poll_started.elapsed())
            .filter(|d| !d.is_zero())
        else {
            let message = match last_transient_error {
                Some(detail) => {
                    format!("Provider generation timed out before settling (last error: {detail})")
                }
                None => "Provider generation timed out before settling".to_owned(),
            };
            return PollLoopOutcome::Failed {
                code: "generation_timeout".to_owned(),
                message,
            };
        };

        if !skip_next_sleep {
            let base_delay = if let Some(override_delay) = next_delay_override.take() {
                override_delay
            } else if is_loopback_base(&ctx.base_url) {
                Duration::from_millis(if poll_round == 0 { 20 } else { 40 })
            } else {
                Duration::from_millis(POLL_INTERVAL_MS)
            };
            let sleep_for = base_delay.min(remaining);
            if !sleep_for.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel_rx.wait_for(|v| *v) => return PollLoopOutcome::Cancelled,
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
        skip_next_sleep = false;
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
            Ok(None) => return PollLoopOutcome::Cancelled,
            Err(err) => {
                // Retry transient poll network errors until `max_poll_wall` expires
                // rather than abandoning a live paid provider render.
                last_transient_error = Some(err.detail);
                continue;
            }
        };

        if poll_resp.status == 429 || (500..600).contains(&poll_resp.status) {
            next_delay_override = parse_retry_after_delay(&poll_resp.headers, now_seconds() as i64);
            let snippet: String = String::from_utf8_lossy(&poll_resp.body)
                .chars()
                .take(240)
                .collect();
            last_transient_error = Some(format!("HTTP {}: {}", poll_resp.status, snippet.trim()));
            continue;
        }
        last_transient_error = None;

        let is_followup = expecting_followup;
        expecting_followup = false;
        let outcome = if is_followup {
            adapter.parse_followup(ctx, job.modality, poll_resp.status, &poll_resp.body)
        } else {
            adapter.parse_poll(
                ctx,
                job.modality,
                provider_task_id,
                poll_resp.status,
                &poll_resp.body,
            )
        };
        let outcome = match outcome {
            Ok(o) => o,
            Err(msg) => {
                return PollLoopOutcome::Failed {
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
                if !persist_non_terminal_and_publish(store, push_hub, job).await {
                    return PollLoopOutcome::Cancelled;
                }
            }
            AdapterPollOutcome::FollowUpFetch {
                next_request,
                stage_message,
            } => {
                poll_request = next_request;
                expecting_followup = true;
                skip_next_sleep = true;
                let _ = transition_job(
                    job,
                    MediaGenerationStatus::Downloading,
                    Some(86),
                    Some(stage_message),
                    now_millis(),
                );
                if !persist_non_terminal_and_publish(store, push_hub, job).await {
                    return PollLoopOutcome::Cancelled;
                }
            }
            AdapterPollOutcome::ReadyAssets { assets, cost_usd } => {
                return PollLoopOutcome::Ready { assets, cost_usd };
            }
            AdapterPollOutcome::ReadyUrls { urls, cost_usd } => {
                let _ = transition_job(
                    job,
                    MediaGenerationStatus::Downloading,
                    Some(90),
                    Some("Downloading final media files...".to_owned()),
                    now_millis(),
                );
                if !persist_non_terminal_and_publish(store, push_hub, job).await {
                    return PollLoopOutcome::Cancelled;
                }
                match download_remote_assets(&urls, &ctx.base_url, cancel_rx).await {
                    Ok(Some(assets)) => return PollLoopOutcome::Ready { assets, cost_usd },
                    Ok(None) => return PollLoopOutcome::Cancelled,
                    Err(msg) => {
                        return PollLoopOutcome::Failed {
                            code: "asset_download_failed".to_owned(),
                            message: msg,
                        };
                    }
                }
            }
            AdapterPollOutcome::Failed { message, code } => {
                return PollLoopOutcome::Failed { code, message };
            }
        }
    }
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

        let partial_already_delivered = !all_assets.is_empty();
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
            Err(err) => {
                if partial_already_delivered {
                    return AttemptOutcome::Failed {
                        code: "partial_batch_failed".to_owned(),
                        message: err.detail,
                    };
                }
                if err.pre_send {
                    return AttemptOutcome::Overflow {
                        status_code: None,
                        kind: "network",
                        reason: err.detail,
                    };
                }
                // The request may have reached the provider (post-POST EOF,
                // timeout, or response-body failure): never replay another
                // candidate under this single authorization.
                return AttemptOutcome::Failed {
                    code: "provider_transport_failed".to_owned(),
                    message: err.detail,
                };
            }
        };

        if let Some(kind) = is_overflowable_http_status(resp.status, &resp.body) {
            let preview: String = String::from_utf8_lossy(&resp.body)
                .chars()
                .take(240)
                .collect();
            let detail = format!("HTTP {}: {}", resp.status, preview.trim());
            if partial_already_delivered {
                return AttemptOutcome::Failed {
                    code: "partial_batch_failed".to_owned(),
                    message: detail,
                };
            }
            return AttemptOutcome::Overflow {
                status_code: Some(i64::from(resp.status)),
                kind,
                reason: detail,
            };
        }

        // HTTP 429 is a provably unbilled rejection, but a single authorization
        // must never replay a different candidate after it.
        if resp.status == 429 {
            let preview: String = String::from_utf8_lossy(&resp.body)
                .chars()
                .take(240)
                .collect();
            let detail = format!("HTTP 429 without fallback/replay: {}", preview.trim());
            if partial_already_delivered {
                return AttemptOutcome::Failed {
                    code: "partial_batch_failed".to_owned(),
                    message: detail,
                };
            }
            return AttemptOutcome::Failed {
                code: "provider_unbilled_rejection".to_owned(),
                message: detail,
            };
        }

        let submit_outcome = match adapter.parse_submit(ctx, &iter_input, resp.status, &resp.body) {
            Ok(outcome) => outcome,
            Err(msg) => {
                let code = if partial_already_delivered {
                    "partial_batch_failed"
                } else {
                    "provider_submit_failed"
                };
                return AttemptOutcome::Failed {
                    code: code.to_owned(),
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
                    Some("Downloading generated assets...".to_owned()),
                    now_millis(),
                );
                if !persist_non_terminal_and_publish(store, push_hub, job).await {
                    return AttemptOutcome::Cancelled;
                }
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
                poll_request,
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
                if !persist_non_terminal_and_publish(store, push_hub, job).await {
                    return AttemptOutcome::Cancelled;
                }
                match poll_async_generation(
                    push_hub,
                    store,
                    adapter.as_ref(),
                    job,
                    ctx,
                    &provider_task_id,
                    poll_request,
                    Duration::from_secs(MAX_POLL_WALL_SECS),
                    cancel_rx,
                )
                .await
                {
                    PollLoopOutcome::Cancelled => return AttemptOutcome::Cancelled,
                    PollLoopOutcome::Failed { code, message } => {
                        return AttemptOutcome::Failed { code, message };
                    }
                    PollLoopOutcome::Ready { assets, cost_usd } => {
                        if let Some(c) = cost_usd {
                            final_cost = Some(final_cost.unwrap_or(0.0) + c);
                        }
                        all_assets.extend(assets);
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

/// Shared single-publish terminal settlement for both fresh and resumed jobs.
#[allow(clippy::too_many_arguments)]
async fn settle_job_terminal(
    runtime: &MediaGenerationRuntime,
    route_health: &SharedOwnerRouteHealth,
    push_hub: Option<&Arc<PushHub>>,
    store: &GenerationStore,
    owner_user_id: i64,
    job: &mut MediaGenerationJob,
    succeeded: Option<(
        &CompiledMediaRoute,
        Vec<RawGeneratedAsset>,
        Option<String>,
        Option<f64>,
    )>,
    cancel_ctx: Option<&AdapterContext>,
    last_error: Option<(String, String)>,
    cancelled: bool,
) {
    let mut ready_committed = false;
    let mut failure = last_error;

    if let Some((route, raw_assets, provider_task_id, cost_usd)) = succeeded {
        record_media_route_success(route_health, &job.tenant_id, owner_user_id, route);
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
            failure = Some(("asset_persist_failed".to_owned(), err));
        } else {
            let local_task_id = job.provider_task_id.clone();
            job.assets = saved_assets;
            job.actual_cost_usd = estimate_settled_cost(job, cost_usd);
            job.currency = job
                .pricing_estimate
                .as_ref()
                .map(|p| p.currency.clone())
                .or_else(|| Some("USD".to_owned()));
            let _ = transition_job(
                job,
                MediaGenerationStatus::Ready,
                Some(100),
                Some("Completed".to_owned()),
                now_millis(),
            );
            if let Some(outcome) = commit_job_async(store, job).await {
                *job = outcome.job;
                if outcome.transitioned_to_terminal {
                    if let Some(cost) = job.actual_cost_usd {
                        let store_clone = store.clone();
                        let job_clone = job.clone();
                        let _ = crate::spawn_blocking(move || {
                            store_clone.record_ledger_spend(&job_clone, cost)
                        })
                        .await;
                    }
                    publish_job_updated(push_hub, job);
                    publish_job_settled(push_hub, job);
                } else if job.provider_task_id.is_none() {
                    job.provider_task_id = local_task_id;
                }
            }
            ready_committed = true;
        }
    }

    let local_task_id = job.provider_task_id.clone();
    if !ready_committed {
        let pct = job.progress_percent;
        if cancelled {
            job.error = Some("Generation cancelled by user".to_owned());
            job.error_code = Some("cancelled".to_owned());
            let _ = transition_job(
                job,
                MediaGenerationStatus::Cancelled,
                pct,
                Some("Cancelled".to_owned()),
                now_millis(),
            );
        } else {
            let (code, msg) = failure.unwrap_or_else(|| {
                (
                    "no_available_provider".to_owned(),
                    "No configured multimodal provider succeeded".to_owned(),
                )
            });
            job.error = Some(msg.clone());
            job.error_code = Some(code);
            let _ = transition_job(
                job,
                MediaGenerationStatus::Failed,
                pct,
                Some(msg),
                now_millis(),
            );
        }
        if let Some(outcome) = commit_job_async(store, job).await {
            *job = outcome.job;
            if outcome.transitioned_to_terminal {
                publish_job_updated(push_hub, job);
                publish_job_settled(push_hub, job);
            }
        }
    }

    if job.status == MediaGenerationStatus::Cancelled {
        let task_id = job
            .provider_task_id
            .as_deref()
            .or(local_task_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(ctx), Some(tid)) = (cancel_ctx, task_id) {
            if runtime.claim_active_upstream_cancel(&job.generation_id) {
                if let Some(req) = adapter_for(job.provider_adapter).prepare_cancel(ctx, tid) {
                    spawn_upstream_cancel(job.generation_id.clone(), job.provider_id.clone(), req);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn resume_generation_job(
    runtime: MediaGenerationRuntime,
    route_health: SharedOwnerRouteHealth,
    push_hub: Option<Arc<PushHub>>,
    store: GenerationStore,
    route: CompiledMediaRoute,
    ctx: AdapterContext,
    mut job: MediaGenerationJob,
    provider_task_id: String,
    poll_request: PreparedHttpRequest,
    remaining_wall: Duration,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let generation_id = job.generation_id.clone();
    let owner_user_id = job.owner_user_id;
    let adapter = adapter_for(job.provider_adapter);
    match poll_async_generation(
        push_hub.as_ref(),
        &store,
        adapter.as_ref(),
        &mut job,
        &ctx,
        &provider_task_id,
        poll_request,
        remaining_wall,
        &mut cancel_rx,
    )
    .await
    {
        PollLoopOutcome::Ready { assets, cost_usd } => {
            settle_job_terminal(
                &runtime,
                &route_health,
                push_hub.as_ref(),
                &store,
                owner_user_id,
                &mut job,
                Some((&route, assets, Some(provider_task_id), cost_usd)),
                Some(&ctx),
                None,
                false,
            )
            .await;
        }
        PollLoopOutcome::Failed { code, message } => {
            settle_job_terminal(
                &runtime,
                &route_health,
                push_hub.as_ref(),
                &store,
                owner_user_id,
                &mut job,
                None,
                Some(&ctx),
                Some((code, message)),
                false,
            )
            .await;
        }
        PollLoopOutcome::Cancelled => {
            settle_job_terminal(
                &runtime,
                &route_health,
                push_hub.as_ref(),
                &store,
                owner_user_id,
                &mut job,
                None,
                Some(&ctx),
                None,
                true,
            )
            .await;
        }
    }
    runtime.unregister_cancel(&generation_id);
}

#[allow(clippy::too_many_arguments)]
async fn execute_generation_job(
    runtime: MediaGenerationRuntime,
    route_health: SharedOwnerRouteHealth,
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
    let mut active_ctx: Option<&AdapterContext> = None;

    for (idx, (candidate, ctx)) in resolved_candidates.iter().enumerate() {
        if *cancel_rx.borrow() {
            break;
        }
        if context_missing_required_credentials(candidate, ctx) {
            if last_error.is_none() {
                last_error = Some((
                    "missing_provider_credentials".to_owned(),
                    format!(
                        "Provider '{}' has no configured credentials for non-loopback endpoint",
                        candidate.capability.provider_name
                    ),
                ));
            }
            continue;
        }
        active_ctx = Some(ctx);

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
            format!("Submitting to {} ({})...", job.provider_name, job.model_id)
        } else {
            format!(
                "Primary route unavailable, switching to {} ({})...",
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
        if !persist_non_terminal_and_publish(&store, push_hub.as_ref(), &mut job).await {
            break;
        }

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
                record_media_route_failure(
                    &route_health,
                    &job.tenant_id,
                    owner_user_id,
                    candidate,
                    status_code,
                    kind,
                    &reason,
                );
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
                settle_job_terminal(
                    &runtime,
                    &route_health,
                    push_hub.as_ref(),
                    &store,
                    owner_user_id,
                    &mut job,
                    Some((candidate, raw_assets, provider_task_id, cost_usd)),
                    Some(ctx),
                    None,
                    false,
                )
                .await;
                settled = true;
                break;
            }
        }
    }

    if !settled {
        let cancelled = *cancel_rx.borrow() || job.status == MediaGenerationStatus::Cancelled;
        settle_job_terminal(
            &runtime,
            &route_health,
            push_hub.as_ref(),
            &store,
            owner_user_id,
            &mut job,
            None,
            active_ctx,
            last_error,
            cancelled,
        )
        .await;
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
    routes
        .media_generation_runtime()
        .ensure_recovered(routes, &store)
        .await;

    let (_catalog, _compiled, doc, health_snap) =
        compile_owner_capabilities_with_health(routes, owner_user_id, tenant_id)
            .await
            .map_err(|e| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_unavailable",
                    e.message,
                )
            })?;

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
        stage_message: Some("Queued".to_owned()),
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

    let _ = commit_job_async(&store, &job).await;
    publish_job_updated(routes.push_hub(), &job);

    let wait_for_done = req.wait.unwrap_or(false);
    let (done_tx, done_rx) = if wait_for_done {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let runtime = routes.media_generation_runtime().clone();
    let route_health = Arc::clone(&routes.route_health);
    let cancel_rx = runtime.register_cancel(&generation_id);
    let push_hub = routes.push_hub().cloned();
    let job_for_task = job.clone();
    crate::spawn_task(async move {
        execute_generation_job(
            runtime,
            route_health,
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
#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
    routes
        .media_generation_runtime()
        .ensure_recovered(routes, &store)
        .await;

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
            let outcome = match cancel_job_if_non_terminal(&store, owner_id, &generation_id).await {
                Ok(Some(o)) => o,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Media generation not found",
                        path,
                        request_id,
                    ));
                }
                Err(_) => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to load media generation",
                        path,
                        request_id,
                    ));
                }
            };
            let job = outcome.job;
            let runtime = routes.media_generation_runtime();
            let upstream_task_id = job
                .provider_task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let should_send_upstream = outcome.transitioned_to_terminal
                && upstream_task_id.is_some()
                && runtime.claim_upstream_cancel_for_terminal_transition(&generation_id);
            runtime.trigger_cancel(&generation_id);
            if outcome.transitioned_to_terminal {
                publish_job_updated(routes.push_hub(), &job);
                publish_job_settled(routes.push_hub(), &job);
                if should_send_upstream {
                    if let Some(task_id) = upstream_task_id {
                        let job_tenant = if job.tenant_id.is_empty() {
                            tenant.as_str()
                        } else {
                            job.tenant_id.as_str()
                        };
                        if let Ok((_, compiled, doc)) =
                            compile_owner_capabilities(routes, owner_id, job_tenant).await
                        {
                            if let Some(route) = match_job_route(&compiled, &job) {
                                let ctx = resolve_route_adapter_context(
                                    routes, owner_id, job_tenant, principal, &doc, route,
                                )
                                .await;
                                if !context_missing_required_credentials(route, &ctx) {
                                    if let Some(req) = adapter_for(job.provider_adapter)
                                        .prepare_cancel(&ctx, &task_id)
                                    {
                                        spawn_upstream_cancel(
                                            job.generation_id.clone(),
                                            job.provider_id.clone(),
                                            req,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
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
                    let (asset, blob_path) = match store_clone.read_asset(owner_id, &aid) {
                        Ok(Some(found)) => found,
                        Ok(None) => return Ok(None),
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
                            ) =>
                        {
                            return Ok(None);
                        }
                        Err(err) => return Err(err),
                    };
                    let file = match open_regular_nofollow(&blob_path) {
                        Ok(file) => file,
                        Err(
                            BoundedReadError::NotFound
                            | BoundedReadError::Symlink
                            | BoundedReadError::NotRegularFile,
                        ) => return Ok(None),
                        Err(BoundedReadError::TooLarge { limit }) => {
                            return Err(std::io::Error::other(format!(
                                "media asset exceeds maximum size of {limit} bytes"
                            )));
                        }
                        Err(BoundedReadError::Io(err)) => return Err(err),
                    };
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

    let Ok((_catalog, _compiled, doc, health_snap)) =
        compile_owner_capabilities_with_health(routes, owner_user_id, tenant_id).await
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
                            let src = open_regular_nofollow(&blob_path)
                                .map_err(|e| std::io::Error::other(e.to_string()))?;
                            let limit_u64 = u64::try_from(MAX_MEDIA_ASSET_BYTES).unwrap_or(u64::MAX);
                            if src.metadata()?.len() > limit_u64 {
                                return Err(std::io::Error::other(format!(
                                    "media blob exceeds maximum size of {MAX_MEDIA_ASSET_BYTES} bytes"
                                )));
                            }
                            std::fs::create_dir_all(&images_dir)?;
                            let dst_path = images_dir.join(&legacy_name_clone);
                            let mut dst = std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&dst_path)?;
                            let copy_res = std::io::copy(
                                &mut src.take(limit_u64.saturating_add(1)),
                                &mut dst,
                            );
                            match copy_res {
                                Ok(copied) if copied <= limit_u64 => return Ok(true),
                                Ok(_) => {
                                    drop(dst);
                                    let _ = std::fs::remove_file(&dst_path);
                                    return Err(std::io::Error::other(format!(
                                        "media blob exceeds maximum size of {MAX_MEDIA_ASSET_BYTES} bytes"
                                    )));
                                }
                                Err(err) => {
                                    drop(dst);
                                    let _ = std::fs::remove_file(&dst_path);
                                    return Err(err);
                                }
                            }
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

fn reject_symlink_ancestors(path: &Path) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    for comp in path.components() {
        prefix.push(comp.as_os_str());
        if !matches!(comp, Component::Normal(_)) {
            continue;
        }
        match std::fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "refusing to traverse symlink '{}'",
                    prefix.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "failed to inspect path '{}': {e}",
                    prefix.display()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_dir_no_symlinks(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let mut prefix = PathBuf::new();
    for comp in dir.components() {
        prefix.push(comp.as_os_str());
        if !matches!(comp, Component::Normal(_)) {
            continue;
        }
        match std::fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to traverse symlink directory '{}'",
                        prefix.display()
                    ));
                }
                if !meta.file_type().is_dir() {
                    return Err(format!(
                        "expected directory, found non-directory '{}'",
                        prefix.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&prefix) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = std::fs::symlink_metadata(&prefix).map_err(|se| {
                            format!("failed to inspect directory '{}': {se}", prefix.display())
                        })?;
                        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                            return Err(format!(
                                "refusing to use non-directory or symlink '{}'",
                                prefix.display()
                            ));
                        }
                    }
                    Err(err) => {
                        return Err(format!(
                            "failed to create directory '{}': {err}",
                            prefix.display()
                        ));
                    }
                }
            }
            Err(e) => {
                return Err(format!(
                    "failed to inspect directory '{}': {e}",
                    prefix.display()
                ));
            }
        }
    }
    Ok(())
}

fn reject_symlink_destination(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        reject_symlink_ancestors(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to write through symlink '{}'",
                    path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "refusing to overwrite non-regular file '{}'",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "failed to inspect destination '{}': {e}",
            path.display()
        )),
    }
}

fn write_file_no_symlinks(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_dir_no_symlinks(parent)?;
    }
    reject_symlink_destination(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let mut file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return format!("refusing to write through symlink '{}'", path.display());
        }
        format!("failed to open '{}' for writing: {e}", path.display())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed to inspect '{}': {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing to write to non-regular file '{}'",
            path.display()
        ));
    }
    if meta.len() > 0 {
        file.set_len(0)
            .map_err(|e| format!("failed to truncate '{}': {e}", path.display()))?;
    }
    file.write_all(bytes)
        .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
    Ok(())
}

/// Read a local workspace image file into a data URI for unified adapter input.
fn local_image_file_to_data_uri(path: &Path) -> Result<String, String> {
    local_image_file_to_data_uri_with_limit(path, MAX_MEDIA_ASSET_BYTES)
}

fn local_image_file_to_data_uri_with_limit(
    path: &Path,
    max_bytes: usize,
) -> Result<String, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        reject_symlink_ancestors(parent)?;
    }
    let lmeta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("failed to read media input '{}': {e}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        return Err(format!(
            "media input must not be a symlink: {}",
            path.display()
        ));
    }
    if !lmeta.file_type().is_file() {
        return Err(format!(
            "media input must be a regular file: {}",
            path.display()
        ));
    }
    let limit = max_bytes as u64;
    if lmeta.len() > limit {
        return Err(format!(
            "media input '{}' exceeds maximum size of {} bytes (got {} bytes)",
            path.display(),
            max_bytes,
            lmeta.len()
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return format!("media input must not be a symlink: {}", path.display());
        }
        format!("failed to read media input '{}': {e}", path.display())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed to inspect media input '{}': {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "media input must be a regular file: {}",
            path.display()
        ));
    }
    if meta.len() > limit {
        return Err(format!(
            "media input '{}' exceeds maximum size of {} bytes (got {} bytes)",
            path.display(),
            max_bytes,
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read media input '{}': {e}", path.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "media input '{}' exceeds maximum size of {} bytes",
            path.display(),
            max_bytes
        ));
    }
    let (mime, _) = sniff_media_mime_ext(&bytes, MediaModality::Image, None);
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(&bytes)))
}

fn push_tool_media_input_ref(
    out: &mut Vec<MediaInputRef>,
    role: MediaInputRole,
    raw: &str,
) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.starts_with("data:") {
        out.push(MediaInputRef {
            role,
            asset_id: None,
            url: None,
            data_uri: Some(trimmed.to_owned()),
            mime_type: None,
            name: None,
        });
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        out.push(MediaInputRef {
            role,
            asset_id: None,
            url: Some(trimmed.to_owned()),
            data_uri: None,
            mime_type: None,
            name: None,
        });
    } else if trimmed.starts_with("masset_") {
        out.push(MediaInputRef {
            role,
            asset_id: Some(trimmed.to_owned()),
            url: None,
            data_uri: None,
            mime_type: None,
            name: None,
        });
    } else {
        let data_uri = local_image_file_to_data_uri(Path::new(trimmed))?;
        out.push(MediaInputRef {
            role,
            asset_id: None,
            url: None,
            data_uri: Some(data_uri),
            mime_type: None,
            name: Path::new(trimmed)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned),
        });
    }
    Ok(())
}

fn read_persisted_asset_bytes(
    store: &GenerationStore,
    owner_user_id: i64,
    asset_id: &str,
) -> Result<Vec<u8>, String> {
    let (_, blob_path) = store
        .read_asset(owner_user_id, asset_id)
        .map_err(|e| format!("failed to read persisted media asset '{asset_id}': {e}"))?
        .ok_or_else(|| format!("persisted media asset '{asset_id}' missing on disk"))?;
    match read_regular_nofollow_bounded(&blob_path, MAX_MEDIA_ASSET_BYTES) {
        Ok(bytes) => Ok(bytes),
        Err(BoundedReadError::NotFound) => Err(format!(
            "persisted media asset '{asset_id}' missing on disk"
        )),
        Err(e) => Err(format!(
            "failed to read media blob '{}': {e}",
            blob_path.display()
        )),
    }
}

async fn run_unified_generation_and_wait(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    req: CreateMediaGenerationRequest,
) -> Result<(MediaGenerationJob, Vec<u8>), String> {
    let (job, done_rx) = start_media_generation(routes, owner_user_id, tenant_id, None, req)
        .await
        .map_err(|(_, _, msg)| media_not_delivered_error(msg))?;
    let settled = match done_rx {
        Some(rx) => rx.await.unwrap_or(job),
        None => job,
    };
    if settled.status != MediaGenerationStatus::Ready || settled.assets.is_empty() {
        let detail = settled
            .error
            .unwrap_or_else(|| "media generation failed without output assets".to_owned());
        return Err(
            if is_provably_not_delivered_error_code(settled.error_code.as_deref()) {
                media_not_delivered_error(detail)
            } else {
                delivery_unknown_error(detail)
            },
        );
    }
    let first_asset_id = settled.assets[0].asset_id.clone();
    let store = GenerationStore::open(&routes.data_dir());
    let bytes = crate::spawn_blocking(move || {
        read_persisted_asset_bytes(&store, owner_user_id, &first_asset_id)
    })
    .await
    .map_err(|e| format!("failed to join media asset read: {e}"))??;
    Ok((settled, bytes))
}

async fn execute_tool_speech_generation(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let requested_model = args
        .get("model_id")
        .or_else(|| args.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let preferred_provider = args
        .get("provider_id")
        .or_else(|| args.get("creator_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let conversation_id = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let default_voice = args.get("voice").and_then(Value::as_str).unwrap_or("");
    let default_speed = args.get("speed").and_then(Value::as_f64);
    let default_instructions = args.get("instructions").and_then(Value::as_str);
    let default_format = args.get("format").and_then(Value::as_str);
    let default_pause = args
        .get("pause_after_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.35);

    struct SegReq {
        id: String,
        text: String,
        voice: String,
        speed: Option<f64>,
        instructions: Option<String>,
        pause_after_s: f64,
    }

    let mut seg_reqs = Vec::new();
    if let Some(arr) = args.get("segments").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.get("input"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Err(media_not_delivered_error(format!(
                    "generate_speech segment {} has empty text; refusing before send",
                    idx + 1
                )));
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("seg-{:02}", idx + 1));
            let voice = item
                .get("voice")
                .and_then(Value::as_str)
                .unwrap_or(default_voice)
                .to_owned();
            let speed = item.get("speed").and_then(Value::as_f64).or(default_speed);
            let instructions = item
                .get("instructions")
                .and_then(Value::as_str)
                .or(default_instructions)
                .map(str::to_owned);
            let pause_after_s = item.get("pause_after_s").and_then(Value::as_f64).unwrap_or(
                if idx + 1 == arr.len() {
                    0.2
                } else {
                    default_pause
                },
            );
            seg_reqs.push(SegReq {
                id,
                text: text.to_owned(),
                voice,
                speed,
                instructions,
                pause_after_s,
            });
        }
    } else if let Some(text) = args
        .get("text")
        .or_else(|| args.get("prompt"))
        .or_else(|| args.get("input"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        seg_reqs.push(SegReq {
            id: "seg-01".to_owned(),
            text: text.to_owned(),
            voice: default_voice.to_owned(),
            speed: default_speed,
            instructions: default_instructions.map(str::to_owned),
            pause_after_s: args
                .get("pause_after_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.2),
        });
    }

    if seg_reqs.is_empty() {
        return Err("generate_speech requires non-empty 'text' or 'segments'".to_owned());
    }

    let out_str = args
        .get("output_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Single-clip speech without explicit narration output_path can return directly from the unified job.
    if out_str.is_none() && seg_reqs.len() == 1 {
        let seg = &seg_reqs[0];
        let mut params = Map::new();
        if !seg.voice.is_empty() {
            params.insert("voice".into(), json!(seg.voice));
        }
        if let Some(sp) = seg.speed {
            params.insert("speed".into(), json!(sp));
        }
        if let Some(inst) = seg.instructions.as_deref() {
            params.insert("instructions".into(), json!(inst));
        }
        if let Some(fmt) = default_format {
            params.insert("format".into(), json!(fmt));
        }
        let req = CreateMediaGenerationRequest {
            modality: MediaModality::Speech,
            prompt: seg.text.clone(),
            model_id: requested_model,
            provider_id: preferred_provider,
            conversation_id,
            params,
            input_refs: Vec::new(),
            wait: Some(true),
        };
        let (settled, bytes) =
            run_unified_generation_and_wait(routes, owner_user_id, tenant_id, req).await?;
        let first = &settled.assets[0];
        return Ok(json!({
            "ok": true,
            "modality": "speech",
            "bytes": bytes.len(),
            "mime": first.mime_type,
            "provider": settled.provider_id,
            "model": settled.model_id,
            "wire_model": settled.wire_model_id,
            "voice": if seg.voice.is_empty() { "default" } else { seg.voice.as_str() },
            "request_id": settled.provider_task_id,
            "generation_id": settled.generation_id,
            "asset_id": first.asset_id,
            "asset_url": first.asset_url,
            "cost_usd": settled.actual_cost_usd,
        }));
    }

    let out_path = PathBuf::from(
        out_str
            .ok_or_else(|| "generate_speech with 'segments' requires 'output_path'".to_owned())?,
    );
    let out_dir = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cache_dir = out_dir.join(".tts_cache");
    let srt_path = args
        .get("srt_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("srt"));
    let vtt_path = args
        .get("vtt_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("vtt"));
    let out_dir_for_create = out_dir.clone();
    let cache_dir_for_create = cache_dir.clone();
    let out_path_for_check = out_path.clone();
    let srt_for_check = srt_path.clone();
    let vtt_for_check = vtt_path.clone();
    crate::spawn_blocking(move || -> Result<(), String> {
        ensure_dir_no_symlinks(&out_dir_for_create)?;
        ensure_dir_no_symlinks(&cache_dir_for_create)?;
        reject_symlink_destination(&out_path_for_check)?;
        reject_symlink_destination(&srt_for_check)?;
        reject_symlink_destination(&vtt_for_check)?;
        Ok(())
    })
    .await
    .map_err(|e| format!("failed to join speech output directory setup: {e}"))??;

    let mut stitched_inputs: Vec<NarrationSegmentInput> = Vec::with_capacity(seg_reqs.len());
    let mut cache_hits = 0usize;
    let mut last_job: Option<MediaGenerationJob> = None;
    let mut total_cost = 0.0f64;
    let mut any_cost = false;

    for seg in &seg_reqs {
        let mut h = Sha256::new();
        h.update(preferred_provider.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(requested_model.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(seg.voice.as_bytes());
        h.update(b"\0");
        h.update(format!("{:.3}", seg.speed.unwrap_or(1.0)).as_bytes());
        h.update(b"\0");
        h.update(seg.instructions.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(seg.text.as_bytes());
        let key = hex::encode(&h.finalize()[..12]);

        let cached_wav = cache_dir.join(format!("{key}.wav"));
        let cached_mp3 = cache_dir.join(format!("{key}.mp3"));
        let cached_path = crate::spawn_blocking(move || -> Result<Option<PathBuf>, String> {
            for candidate in [cached_wav, cached_mp3] {
                match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_file() && !meta.file_type().is_symlink() => {
                        return Ok(Some(candidate));
                    }
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!(
                            "refusing to read symlinked speech cache file '{}'",
                            candidate.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(format!(
                            "failed to inspect speech cache file '{}': {e}",
                            candidate.display()
                        ));
                    }
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| format!("failed to join speech cache lookup: {e}"))??;
        let seg_path = if let Some(cached) = cached_path {
            cache_hits += 1;
            cached
        } else {
            let mut params = Map::new();
            if !seg.voice.is_empty() {
                params.insert("voice".into(), json!(seg.voice));
            }
            if let Some(sp) = seg.speed {
                params.insert("speed".into(), json!(sp));
            }
            if let Some(inst) = seg.instructions.as_deref() {
                params.insert("instructions".into(), json!(inst));
            }
            if let Some(fmt) = default_format {
                params.insert("format".into(), json!(fmt));
            }
            let req = CreateMediaGenerationRequest {
                modality: MediaModality::Speech,
                prompt: seg.text.clone(),
                model_id: requested_model.clone(),
                provider_id: preferred_provider.clone(),
                conversation_id: conversation_id.clone(),
                params,
                input_refs: Vec::new(),
                wait: Some(true),
            };
            let (settled, bytes) =
                run_unified_generation_and_wait(routes, owner_user_id, tenant_id, req).await?;
            if let Some(c) = settled.actual_cost_usd {
                total_cost += c;
                any_cost = true;
            }
            let (_, ext_with_dot) = sniff_media_mime_ext(
                &bytes,
                MediaModality::Speech,
                settled.assets.first().map(|a| a.mime_type.as_str()),
            );
            let ext = ext_with_dot.trim_start_matches('.');
            let target = cache_dir.join(format!("{key}.{ext}"));
            let target_for_write = target.clone();
            crate::spawn_blocking(move || write_file_no_symlinks(&target_for_write, &bytes))
                .await
                .map_err(|e| format!("failed to join speech cache write: {e}"))??;
            last_job = Some(settled);
            target
        };

        stitched_inputs.push(NarrationSegmentInput {
            id: seg.id.clone(),
            text: seg.text.clone(),
            audio_path: seg_path,
            pause_after_s: seg.pause_after_s,
        });
    }

    let out_path_clone = out_path.clone();
    let mut receipt = crate::spawn_blocking(move || -> Result<Value, String> {
        reject_symlink_destination(&out_path_clone)?;
        reject_symlink_destination(&srt_path)?;
        reject_symlink_destination(&vtt_path)?;
        let ffmpeg = resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg");
        stitch_narration_segments(
            &stitched_inputs,
            &out_path_clone,
            Some(&srt_path),
            Some(&vtt_path),
            ffmpeg.as_deref(),
        )
        .map_err(|e| format!("failed to stitch synthesized narration segments: {e}"))
    })
    .await
    .map_err(|e| format!("failed to join narration stitching: {e}"))??;

    if let Some(obj) = receipt.as_object_mut() {
        obj.insert(
            "provider".into(),
            json!(last_job
                .as_ref()
                .map(|j| j.provider_id.as_str())
                .or(preferred_provider.as_deref())
                .unwrap_or("cached")),
        );
        obj.insert(
            "model".into(),
            json!(last_job
                .as_ref()
                .map(|j| j.model_id.as_str())
                .or(requested_model.as_deref())
                .unwrap_or("cached")),
        );
        obj.insert(
            "voice".into(),
            json!(if default_voice.is_empty() {
                "default"
            } else {
                default_voice
            }),
        );
        obj.insert("cache_hits".into(), json!(cache_hits));
        if let Some(ref job) = last_job {
            obj.insert("request_id".into(), json!(job.provider_task_id));
            obj.insert("generation_id".into(), json!(job.generation_id));
            if let Some(first) = job.assets.first() {
                obj.insert("asset_id".into(), json!(first.asset_id));
                obj.insert("asset_url".into(), json!(first.asset_url));
            }
        }
        if any_cost {
            obj.insert("cost_usd".into(), json!(total_cost));
        }
    }
    Ok(receipt)
}

/// Unified agent-tool entry point backing `NativeExecutionHost` (`composition.rs`)
/// for all five multimodal tools: `generate_image`, `generate_video`,
/// `generate_music`, `generate_audio_stem`, and `generate_speech`.
///
/// Routes every agent media creation through the single `28.0` multimodal
/// generation engine (`start_media_generation` + `GenerationStore` + `PushHub` +
/// multi-subscription OAuth & companion-credit overflow), so agent creations
/// emit live PushHub progress cards and appear automatically in Creation Studio
/// Gallery.
pub async fn execute_tool_media_generation(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    tool_name: &str,
    args: &Value,
) -> Result<Value, String> {
    if tool_name == "generate_speech" {
        return execute_tool_speech_generation(routes, owner_user_id, tenant_id, args).await;
    }

    let modality = match tool_name {
        "generate_image" => MediaModality::Image,
        "generate_video" => MediaModality::Video,
        "generate_music" | "generate_audio_stem" => MediaModality::Music,
        other => return Err(format!("unsupported media generation tool '{other}'")),
    };

    let prompt = args
        .get("prompt")
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{tool_name} requires a non-empty 'prompt'"))?
        .to_owned();

    let model_id = args
        .get("model_id")
        .or_else(|| args.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let provider_id = args
        .get("provider_id")
        .or_else(|| args.get("creator_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let conversation_id = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut raw_inputs: Vec<(MediaInputRole, String)> = Vec::new();
    let has_first_frame = args
        .get("first_frame_path")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if let Some(ff) = args.get("first_frame_path").and_then(Value::as_str) {
        raw_inputs.push((MediaInputRole::FirstFrame, ff.to_owned()));
    }
    if let Some(lf) = args.get("last_frame_path").and_then(Value::as_str) {
        raw_inputs.push((MediaInputRole::LastFrame, lf.to_owned()));
    }
    if let Some(refs) = args.get("reference_images").and_then(Value::as_array) {
        for r in refs {
            if let Some(raw) = r.as_str() {
                raw_inputs.push((MediaInputRole::ReferenceImage, raw.to_owned()));
            }
        }
    }
    let out_path = args
        .get("output_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let out_path_for_check = out_path.clone();
    let input_refs = if raw_inputs.is_empty() && out_path_for_check.is_none() {
        Vec::new()
    } else {
        crate::spawn_blocking(move || -> Result<Vec<MediaInputRef>, String> {
            if let Some(ref dest) = out_path_for_check {
                reject_symlink_destination(dest)?;
            }
            let mut refs = Vec::with_capacity(raw_inputs.len());
            for (role, raw) in raw_inputs {
                push_tool_media_input_ref(&mut refs, role, &raw)?;
            }
            Ok(refs)
        })
        .await
        .map_err(|e| format!("failed to join media input preparation: {e}"))??
    };

    let mut params = Map::new();
    for key in [
        "aspect_ratio",
        "resolution",
        "size",
        "quality",
        "n",
        "count",
        "seed",
        "duration_s",
        "duration_seconds",
        "generate_audio",
        "lyrics",
        "instrumental",
        "style",
        "format",
    ] {
        if let Some(v) = args.get(key) {
            if !v.is_null() {
                let target_key = if key == "duration_seconds" {
                    "duration_s"
                } else {
                    key
                };
                params.insert(target_key.to_owned(), v.clone());
            }
        }
    }
    if modality == MediaModality::Music
        && tool_name == "generate_audio_stem"
        && !params.contains_key("instrumental")
    {
        params.insert("instrumental".into(), Value::Bool(true));
    }

    let req = CreateMediaGenerationRequest {
        modality,
        prompt: prompt.clone(),
        model_id,
        provider_id,
        conversation_id,
        params,
        input_refs,
        wait: Some(true),
    };
    let (settled, bytes) =
        run_unified_generation_and_wait(routes, owner_user_id, tenant_id, req).await?;
    let first = &settled.assets[0];

    let byte_len = bytes.len();
    let output_path_str = if let Some(out_path) = out_path {
        let out_path_display = out_path.to_string_lossy().into_owned();
        let tool_label = tool_name.to_owned();
        crate::spawn_blocking(move || {
            write_file_no_symlinks(&out_path, &bytes).map_err(|e| {
                format!(
                    "failed to write {tool_label} output '{}': {e}",
                    out_path.display()
                )
            })
        })
        .await
        .map_err(|e| format!("failed to join {tool_name} output write: {e}"))??;
        Some(out_path_display)
    } else {
        None
    };

    let mut receipt = Map::new();
    receipt.insert("ok".into(), Value::Bool(true));
    receipt.insert("modality".into(), json!(modality.as_str()));
    receipt.insert("provider".into(), json!(settled.provider_id));
    receipt.insert("model".into(), json!(settled.model_id));
    receipt.insert("wire_model".into(), json!(settled.wire_model_id));
    receipt.insert("bytes".into(), json!(byte_len));
    receipt.insert("mime".into(), json!(first.mime_type));
    receipt.insert("prompt".into(), json!(prompt));
    receipt.insert("request_id".into(), json!(settled.provider_task_id));
    receipt.insert("generation_id".into(), json!(settled.generation_id));
    receipt.insert("asset_id".into(), json!(first.asset_id));
    receipt.insert("asset_url".into(), json!(first.asset_url));
    if let Some(out_p) = output_path_str {
        receipt.insert("output_path".into(), json!(out_p));
    }
    if let Some(dur) = first.duration_s {
        receipt.insert("duration_s".into(), json!(dur));
    }
    if let Some(cost) = settled.actual_cost_usd {
        receipt.insert("cost_usd".into(), json!(cost));
    }
    if modality == MediaModality::Video {
        receipt.insert(
            "mode".into(),
            json!(if has_first_frame { "i2v" } else { "t2v" }),
        );
        receipt.insert(
            "generate_audio".into(),
            json!(args
                .get("generate_audio")
                .and_then(Value::as_bool)
                .unwrap_or(false)),
        );
    }
    Ok(Value::Object(receipt))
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_contracts::generated_media_generation::MediaExecutionProtocol;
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
    async fn async_video_polls_pushes_events_and_overflows_on_402() {
        let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
        let primary_url = spawn_mock_http_server(|_m, _p| {
            (
                402,
                "application/json",
                br#"{"error":{"message":"insufficient credits"}}"#.to_vec(),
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

    #[tokio::test]
    async fn execute_tool_media_generation_routes_music_and_speech_through_unified_engine() {
        // Minimal valid 24kHz mono 16-bit PCM WAV (1200 samples = 50ms) so stitch_narration_segments succeeds without ffmpeg.
        let mut wav = Vec::new();
        let data_len: u32 = 2400;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&24000u32.to_le_bytes());
        wav.extend_from_slice(&48000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0u8);

        let wav_b64 = STANDARD.encode(&wav);
        // 50ms 440Hz audible sine wave (24kHz mono s16le) so audio QA passes without silence warning.
        let mut pcm_bytes = Vec::with_capacity(2400);
        for i in 0..1200usize {
            let t = i as f64 / 24_000.0;
            let sample = (0.35 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let pcm_b64 = STANDARD.encode(&pcm_bytes);
        let mock_url = spawn_mock_http_server(move |_method, path| {
            if path.contains("tts") || path.contains("generateContent") {
                // Gemini TTS / Lyria generateContent response with inline audio
                let body = json!({
                    "candidates": [{
                        "content": {
                            "parts": [{
                                "inlineData": {
                                    "mimeType": "audio/L16;codec=pcm;rate=24000",
                                    "data": pcm_b64
                                }
                            }]
                        }
                    }]
                });
                (200, "application/json", serde_json::to_vec(&body).unwrap())
            } else {
                let body = json!({
                    "predictions": [{
                        "bytesBase64Encoded": wav_b64,
                        "mimeType": "audio/wav"
                    }]
                });
                (200, "application/json", serde_json::to_vec(&body).unwrap())
            }
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let push_hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new(
            "1".to_owned(),
            "test-client-tools".to_owned(),
            64,
        ));
        let sock_id = push_hub
            .register(Arc::clone(&client), push_hub.generation())
            .unwrap();
        push_hub.subscribe(sock_id, "media_generation", "*");

        let store = Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&mock_url, None),
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(tmp.path())
            .with_push_hub(Arc::clone(&push_hub));

        // 1. generate_music
        let music_out = tmp.path().join("score.wav");
        let music_receipt = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_music",
            &json!({
                "prompt": "Warm acoustic guitar underscore",
                "output_path": music_out.to_string_lossy(),
                "conversation_id": "conv-tool-1"
            }),
        )
        .await
        .expect("generate_music should succeed through unified engine");
        assert_eq!(music_receipt["ok"], true);
        assert_eq!(music_receipt["modality"], "music");
        assert!(music_out.is_file());
        let music_gen_id = music_receipt["generation_id"].as_str().unwrap();
        assert!(music_gen_id.starts_with("mgen_"));
        assert!(music_receipt["asset_url"]
            .as_str()
            .unwrap()
            .starts_with("/api/v4/media/assets/masset_"));

        // 2. generate_speech (multi-segment narration for slides_to_video)
        let speech_out = tmp.path().join("narration.wav");
        let speech_receipt = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_speech",
            &json!({
                "segments": [
                    { "id": "slide-1", "text": "Welcome to ToFu." },
                    { "id": "slide-2", "text": "All four modalities share one engine." }
                ],
                "output_path": speech_out.to_string_lossy(),
                "conversation_id": "conv-tool-1"
            }),
        )
        .await
        .expect("generate_speech should succeed through unified engine");
        assert_eq!(speech_receipt["ok"], true);
        assert_eq!(speech_receipt["segment_count"], 2);
        assert!(speech_out.is_file());
        assert!(speech_out.with_extension("srt").is_file());
        assert!(speech_receipt["generation_id"]
            .as_str()
            .unwrap()
            .starts_with("mgen_"));

        // 3. Verify jobs persisted in GenerationStore (appear in Media Studio Gallery)
        let gen_store = GenerationStore::open(tmp.path());
        let (jobs, total) = gen_store
            .list_jobs(1, None, None, Some("conv-tool-1"), 20)
            .unwrap();
        assert!(
            total >= 3 && jobs.len() >= 3,
            "music + 2 speech segments should appear in GenerationStore gallery"
        );

        // 4. Verify PushHub frames include channel & taskId for frontend push.js routing
        let mut saw_routed_updated = false;
        let mut saw_routed_settled = false;
        while let Some(outgoing) = client.try_next() {
            if let crate::push::client::Outgoing::Text(frame) = outgoing {
                let parsed: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(parsed["channel"], "media_generation");
                assert_eq!(parsed["taskId"], parsed["generationId"]);
                if parsed["type"] == "media_generation.updated" {
                    saw_routed_updated = true;
                } else if parsed["type"] == "media_generation.settled" {
                    saw_routed_settled = true;
                }
            }
        }
        assert!(saw_routed_updated && saw_routed_settled);
    }

    #[tokio::test]
    async fn followup_fetch_parses_minimax_video_file_retrieve() {
        let mp4_bytes: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00,
            0x00, 0x00,
        ];
        let mp4_clone = mp4_bytes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mm_addr = listener.local_addr().unwrap();
        let minimax_url = format!("http://{mm_addr}");
        let mm_base_for_resp = minimax_url.clone();
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mp4 = mp4_clone.clone();
                let base = mm_base_for_resp.clone();
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, ct, body) = if path.contains("/v2/video_generation")
                        || path.contains("/v1/video_generation")
                    {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(
                                &json!({"task_id": "mm-task-1", "base_resp": {"status_code": 0}}),
                            )
                            .unwrap(),
                        )
                    } else if path.contains("/v2/query/video_generation")
                        || path.contains("/v1/query/video_generation")
                    {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(&json!({
                                "status": "Success",
                                "file_id": "mm-file-42",
                                "base_resp": {"status_code": 0}
                            }))
                            .unwrap(),
                        )
                    } else if path.contains("/v1/files/retrieve") {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(&json!({
                                "file": {"download_url": format!("{base}/clip.mp4")},
                                "base_resp": {"status_code": 0}
                            }))
                            .unwrap(),
                        )
                    } else if path.contains("/clip.mp4") {
                        (200, "video/mp4", mp4)
                    } else {
                        (404, "text/plain", b"not found".to_vec())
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

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "providers": [{
                "provider_id": "minimax",
                "display_name": "MiniMax",
                "protocol": "openai",
                "base_url": format!("{minimax_url}/v1")
            }],
            "provider_accesses": [{
                "provider_access_id": "acc_mm",
                "provider_id": "minimax",
                "enabled": true
            }],
            "connections": [{
                "connection_id": "conn_mm",
                "provider_access_id": "acc_mm",
                "provider_id": "minimax",
                "base_url": format!("{minimax_url}/v1"),
                "protocol": "openai",
                "enabled": true
            }],
            "credentials": [{
                "credential_id": "cred_mm",
                "provider_access_id": "acc_mm",
                "provider_id": "minimax",
                "kind": "api_key",
                "enabled": true
            }],
            "offerings": [{
                "offering_id": "off_hailuo_23",
                "provider_access_id": "acc_mm",
                "connection_id": "conn_mm",
                "credential_id": "cred_mm",
                "model": {
                    "creator_id": "minimax",
                    "model_id": "MiniMax-Hailuo-2.3"
                },
                "wire_model_id": "MiniMax-Hailuo-2.3",
                "capabilities": ["video_gen"],
                "enabled": true,
                "priority": 1
            }],
            "deployments": [{
                "deployment_id": "dep_hailuo_23",
                "offering_id": "off_hailuo_23",
                "connection_id": "conn_mm",
                "credential_id": "cred_mm",
                "wire_model_id": "MiniMax-Hailuo-2.3",
                "enabled": true,
                "priority": 1
            }]
        });

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FakeRoutingStore { doc });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let receipt = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_video",
            &json!({
                "prompt": "Sunlit bamboo forest breeze",
                "model_id": "MiniMax-Hailuo-2.3"
            }),
        )
        .await
        .expect("MiniMax video with FollowUpFetch should settle cleanly");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["mime"], "video/mp4");
        assert_eq!(receipt["bytes"], mp4_bytes.len());
    }

    fn count_settled_frames(client: &PushClient, generation_id: &str) -> usize {
        let mut count = 0;
        while let Some(outgoing) = client.try_next() {
            if let crate::push::client::Outgoing::Text(frame) = outgoing {
                if let Ok(parsed) = serde_json::from_str::<Value>(&frame) {
                    if parsed["type"] == "media_generation.settled"
                        && parsed["generationId"] == generation_id
                    {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    fn make_persisted_job(
        generation_id: &str,
        owner_user_id: i64,
        modality: MediaModality,
        status: MediaGenerationStatus,
        model_id: &str,
        provider_id: &str,
        credential_id: Option<&str>,
        adapter: tofu_contracts::generated_media_generation::MediaProviderAdapter,
        provider_task_id: Option<&str>,
    ) -> MediaGenerationJob {
        use tofu_contracts::generated_media_generation::{
            MediaQuotaStatus, SubscriptionSource, SubscriptionSourceKind,
        };
        let now_ms = now_millis();
        MediaGenerationJob {
            generation_id: generation_id.to_owned(),
            owner_user_id,
            tenant_id: String::new(),
            conversation_id: None,
            modality,
            status,
            progress_percent: Some(25),
            stage_message: Some("Rendering".to_owned()),
            prompt: "Recovered prompt".to_owned(),
            model_id: model_id.to_owned(),
            creator_id: "google".to_owned(),
            wire_model_id: model_id.to_owned(),
            provider_id: provider_id.to_owned(),
            provider_name: "Provider".to_owned(),
            provider_adapter: adapter,
            execution_protocol: MediaExecutionProtocol::AsyncPoll,
            subscription_source: SubscriptionSource {
                source_kind: SubscriptionSourceKind::Oauth,
                provider_id: provider_id.to_owned(),
                provider_name: "Provider".to_owned(),
                subscription_id: None,
                credential_id: credential_id.map(str::to_owned),
                account_id: None,
                account_alias: None,
                channel_tier: 0,
                quota_status: MediaQuotaStatus::Ok,
                quota_remaining_percent: None,
                overflow_available: false,
                unlocked_modalities: vec![modality],
            },
            params: Map::new(),
            input_refs: Vec::new(),
            provider_task_id: provider_task_id.map(str::to_owned),
            assets: Vec::new(),
            revised_prompt: None,
            response_text: None,
            pricing_estimate: None,
            actual_cost_usd: None,
            currency: Some("USD".to_owned()),
            error: None,
            error_code: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            started_at_ms: Some(now_ms),
            finished_at_ms: None,
        }
    }

    #[tokio::test]
    async fn ensure_recovered_resumes_rendering_job_and_fails_unsupported_poll() {
        use tofu_contracts::generated_media_generation::MediaProviderAdapter;

        let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_srv = base_url.clone();
        let mp4_for_srv = mp4_bytes.clone();
        let poll_hits = Arc::new(AtomicUsize::new(0));
        let poll_hits_srv = Arc::clone(&poll_hits);
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let base = base_for_srv.clone();
                let mp4 = mp4_for_srv.clone();
                let hits = Arc::clone(&poll_hits_srv);
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body) = if path.contains("operations/veo-rec-1") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(&json!({
                                "done": true,
                                "response": {
                                    "generateVideoResponse": {
                                        "generatedSamples": [{
                                            "video": {"uri": format!("{base}/files/rec.mp4")}
                                        }]
                                    }
                                }
                            }))
                            .unwrap(),
                        )
                    } else if path.contains("operations/veo-rec-cancel") {
                        (200, "application/json", br#"{"done":false}"#.to_vec())
                    } else if path.contains("/files/rec.mp4") {
                        (200, "video/mp4", mp4)
                    } else {
                        (404, "text/plain", b"missing".to_vec())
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
        let gen_store = GenerationStore::open(tmp.path());
        let resumable_job = make_persisted_job(
            "mgen_rec_ok",
            1,
            MediaModality::Video,
            MediaGenerationStatus::Rendering,
            "veo-3.1-generate-preview",
            "oauth_google_gemini",
            Some("cred_gemini"),
            MediaProviderAdapter::GoogleGemini,
            Some("operations/veo-rec-1"),
        );
        gen_store.save_job(&resumable_job).unwrap();

        let cancellable_job = make_persisted_job(
            "mgen_rec_cancel",
            1,
            MediaModality::Video,
            MediaGenerationStatus::Rendering,
            "veo-3.1-generate-preview",
            "oauth_google_gemini",
            Some("cred_gemini"),
            MediaProviderAdapter::GoogleGemini,
            Some("operations/veo-rec-cancel"),
        );
        gen_store.save_job(&cancellable_job).unwrap();

        // Sync-only modality (image on GoogleGemini) has no prepare_poll target -> recovery_unavailable.
        let unsupported_job = make_persisted_job(
            "mgen_rec_unsup",
            1,
            MediaModality::Image,
            MediaGenerationStatus::Rendering,
            "gemini-3.1-flash-image-preview",
            "oauth_google_gemini",
            Some("cred_gemini"),
            MediaProviderAdapter::GoogleGemini,
            Some("resp-sync-1"),
        );
        gen_store.save_job(&unsupported_job).unwrap();

        // Fresh NativeRoutes simulates process restart with empty in-memory runtime.
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new("1".to_owned(), "req-rec".to_owned(), 64));
        let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        hub.subscribe(sock_id, "media_generation", "*");
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&base_url, None),
        }))
        .with_data_dir(tmp.path())
        .with_push_hub(Arc::clone(&hub));

        routes
            .media_generation_runtime()
            .ensure_recovered(&routes, &gen_store)
            .await;

        // Unsupported job settles immediately to Failed(recovery_unavailable).
        let unsup = gen_store.get_job(1, "mgen_rec_unsup").unwrap().unwrap();
        assert_eq!(unsup.status, MediaGenerationStatus::Failed);
        assert_eq!(unsup.error_code.as_deref(), Some("recovery_unavailable"));

        // Resumed job is registered in active cancellation map and can be cancelled.
        let owner1 = owner_ctx(1);
        let cancel_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations/mgen_rec_cancel/cancel",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "req-rec-cancel",
        )
        .await
        .unwrap();
        assert_eq!(cancel_resp.status(), StatusCode::OK);
        assert_eq!(
            gen_store
                .get_job(1, "mgen_rec_cancel")
                .unwrap()
                .unwrap()
                .status,
            MediaGenerationStatus::Cancelled
        );

        // Resumable job finishes polling and transitions to Ready.
        let mut recovered_status = MediaGenerationStatus::Rendering;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let current = gen_store.get_job(1, "mgen_rec_ok").unwrap().unwrap();
            recovered_status = current.status;
            if recovered_status.is_terminal() {
                assert_eq!(current.assets.len(), 1);
                assert_eq!(current.assets[0].mime_type, "video/mp4");
                break;
            }
        }
        assert_eq!(recovered_status, MediaGenerationStatus::Ready);
        assert_eq!(poll_hits.load(Ordering::SeqCst), 1);

        // Wait briefly for cancelled resumed worker to exit and confirm single settled events.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut counts: HashMap<String, usize> = HashMap::new();
        while let Some(outgoing) = client.try_next() {
            if let crate::push::client::Outgoing::Text(frame) = outgoing {
                let parsed: Value = serde_json::from_str(&frame).unwrap();
                if parsed["type"] == "media_generation.settled" {
                    if let Some(id) = parsed["generationId"].as_str() {
                        *counts.entry(id.to_owned()).or_insert(0) += 1;
                    }
                }
            }
        }
        assert_eq!(counts.get("mgen_rec_ok").copied(), Some(1));
        assert_eq!(counts.get("mgen_rec_cancel").copied(), Some(1));
        assert_eq!(counts.get("mgen_rec_unsup").copied(), Some(1));
    }

    #[tokio::test]
    async fn poll_retries_transient_503_and_429_retry_after_and_fails_fast_on_404() {
        use tofu_contracts::generated_media_generation::MediaProviderAdapter;

        let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
        let transient_hits = Arc::new(AtomicUsize::new(0));
        let permanent_hits = Arc::new(AtomicUsize::new(0));
        let retry_timestamps = Arc::new(Mutex::new(Vec::<std::time::Instant>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_srv = base_url.clone();
        let t_hits_srv = Arc::clone(&transient_hits);
        let p_hits_srv = Arc::clone(&permanent_hits);
        let ts_srv = Arc::clone(&retry_timestamps);
        let mp4_srv = mp4_bytes.clone();
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let base = base_srv.clone();
                let t_hits = Arc::clone(&t_hits_srv);
                let p_hits = Arc::clone(&p_hits_srv);
                let ts = Arc::clone(&ts_srv);
                let mp4 = mp4_srv.clone();
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let reply = if path.contains("operations/flaky") {
                        let attempt = t_hits.fetch_add(1, Ordering::SeqCst);
                        ts.lock().unwrap().push(std::time::Instant::now());
                        match attempt {
                            0 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".as_bytes().to_vec(),
                            1 => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow".as_bytes().to_vec(),
                            _ => {
                                let body = serde_json::to_vec(&json!({
                                    "done": true,
                                    "response": {
                                        "generateVideoResponse": {
                                            "generatedSamples": [{
                                                "video": {"uri": format!("{base}/ok.mp4")}
                                            }]
                                        }
                                    }
                                })).unwrap();
                                let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                                out.extend_from_slice(&body);
                                out
                            }
                        }
                    } else if path.contains("operations/gone") {
                        p_hits.fetch_add(1, Ordering::SeqCst);
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\ngone".to_vec()
                    } else {
                        let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", mp4.len()).into_bytes();
                        out.extend_from_slice(&mp4);
                        out
                    };
                    let _ = socket.write_all(&reply).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let store = GenerationStore::open(tmp.path());
        let adapter = adapter_for(MediaProviderAdapter::GoogleGemini);
        let ctx = AdapterContext {
            base_url: base_url.clone(),
            wire_model_id: "veo-3.1-generate-preview".to_owned(),
            provider_id: "oauth_google_gemini".to_owned(),
            api_key: String::new(),
            use_oauth_bearer: false,
            extra_headers: Vec::new(),
        };

        let mut flaky_job = make_persisted_job(
            "mgen_flaky",
            1,
            MediaModality::Video,
            MediaGenerationStatus::Rendering,
            "veo-3.1-generate-preview",
            "oauth_google_gemini",
            None,
            MediaProviderAdapter::GoogleGemini,
            Some("operations/flaky"),
        );
        store.save_job(&flaky_job).unwrap();
        let poll_req = adapter
            .prepare_poll(&ctx, MediaModality::Video, "operations/flaky")
            .unwrap();
        let (_tx, mut cancel_rx) = watch::channel(false);
        let outcome = poll_async_generation(
            None,
            &store,
            adapter.as_ref(),
            &mut flaky_job,
            &ctx,
            "operations/flaky",
            poll_req,
            Duration::from_secs(10),
            &mut cancel_rx,
        )
        .await;
        match outcome {
            PollLoopOutcome::Ready { assets, .. } => assert_eq!(assets[0].bytes, mp4_bytes),
            other => panic!("expected Ready after transient 503/429 retries, got {other:?}"),
        }
        assert_eq!(transient_hits.load(Ordering::SeqCst), 3);
        let times = retry_timestamps.lock().unwrap().clone();
        assert_eq!(times.len(), 3);
        assert!(
            times[2].duration_since(times[1]) >= Duration::from_millis(850),
            "expected Retry-After: 1 delay between attempt 2 and 3, got {:?}",
            times[2].duration_since(times[1])
        );

        let mut gone_job = make_persisted_job(
            "mgen_gone",
            1,
            MediaModality::Video,
            MediaGenerationStatus::Rendering,
            "veo-3.1-generate-preview",
            "oauth_google_gemini",
            None,
            MediaProviderAdapter::GoogleGemini,
            Some("operations/gone"),
        );
        store.save_job(&gone_job).unwrap();
        let gone_req = adapter
            .prepare_poll(&ctx, MediaModality::Video, "operations/gone")
            .unwrap();
        let gone_outcome = poll_async_generation(
            None,
            &store,
            adapter.as_ref(),
            &mut gone_job,
            &ctx,
            "operations/gone",
            gone_req,
            Duration::from_secs(10),
            &mut cancel_rx,
        )
        .await;
        assert!(matches!(gone_outcome, PollLoopOutcome::Failed { .. }));
        assert_eq!(
            permanent_hits.load(Ordering::SeqCst),
            1,
            "permanent 404 must fail immediately without retrying"
        );
    }

    #[tokio::test]
    async fn empty_api_key_on_non_loopback_last_candidate_fails_without_http() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FakeRoutingStore {
            doc: sample_v2_doc("http://198.51.100.1:9", None),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = owner_ctx(1);
        let create_body = serde_json::to_vec(&json!({
            "modality": "image",
            "prompt": "Should fail before sending HTTP",
            "model_id": "gemini-3.1-flash-image-preview",
            "wait": true
        }))
        .unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));
        let started = std::time::Instant::now();
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner1),
            "req-no-cred",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body = read_body_json(resp).await;
        assert_eq!(body["data"]["status"], "failed");
        assert_eq!(body["data"]["error_code"], "missing_provider_credentials");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "must fail immediately without attempting outbound connect to 198.51.100.1"
        );
    }

    #[tokio::test]
    async fn cancel_invokes_upstream_prepare_cancel_and_publishes_settled_once() {
        let cancel_hits = Arc::new(AtomicUsize::new(0));
        let cancel_hits_srv = Arc::clone(&cancel_hits);
        let saw_runway_version = Arc::new(Mutex::new(false));
        let saw_ver_srv = Arc::clone(&saw_runway_version);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits = Arc::clone(&cancel_hits_srv);
                let saw_ver = Arc::clone(&saw_ver_srv);
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let first = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let (status, ct, body) = if method == "POST" && path.contains("/text_to_video")
                    {
                        (200, "application/json", br#"{"id":"rw-task-99"}"#.to_vec())
                    } else if method == "DELETE" && path == "/v1/tasks/rw-task-99" {
                        if raw
                            .to_ascii_lowercase()
                            .contains("x-runway-version: 2024-11-06")
                        {
                            *saw_ver.lock().unwrap() = true;
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        (204, "application/json", Vec::new())
                    } else if method == "GET" && path == "/v1/tasks/rw-task-99" {
                        (
                            200,
                            "application/json",
                            br#"{"id":"rw-task-99","status":"RUNNING","progress":0.3}"#.to_vec(),
                        )
                    } else {
                        (404, "text/plain", b"not found".to_vec())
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

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "providers": [{
                "provider_id": "runway",
                "display_name": "Runway",
                "protocol": "openai",
                "base_url": base_url
            }],
            "provider_accesses": [{
                "provider_access_id": "acc_rw",
                "provider_id": "runway",
                "enabled": true
            }],
            "connections": [{
                "connection_id": "conn_rw",
                "provider_access_id": "acc_rw",
                "provider_id": "runway",
                "base_url": base_url,
                "protocol": "openai",
                "enabled": true
            }],
            "credentials": [{
                "credential_id": "cred_rw",
                "provider_access_id": "acc_rw",
                "provider_id": "runway",
                "kind": "api_key",
                "enabled": true
            }],
            "offerings": [{
                "offering_id": "off_gen4",
                "provider_access_id": "acc_rw",
                "connection_id": "conn_rw",
                "credential_id": "cred_rw",
                "model": {
                    "creator_id": "runway",
                    "model_id": "gen4_turbo"
                },
                "wire_model_id": "gen4_turbo",
                "capabilities": ["video_gen"],
                "enabled": true,
                "priority": 1
            }],
            "deployments": [{
                "deployment_id": "dep_gen4",
                "offering_id": "off_gen4",
                "connection_id": "conn_rw",
                "credential_id": "cred_rw",
                "wire_model_id": "gen4_turbo",
                "enabled": true,
                "priority": 1
            }]
        });

        let tmp = tempfile::tempdir().unwrap();
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new(
            "1".to_owned(),
            "req-ws-cancel".to_owned(),
            64,
        ));
        let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        hub.subscribe(sock_id, "media_generation", "*");
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc }))
            .with_data_dir(tmp.path())
            .with_push_hub(Arc::clone(&hub));
        let owner1 = owner_ctx(1);

        let create_body = serde_json::to_vec(&json!({
            "modality": "video",
            "prompt": "Slow pan across alpine lake",
            "model_id": "gen4_turbo",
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
            "req-rw-create",
        )
        .await
        .unwrap();
        let gen_id = read_body_json(create_resp).await["data"]["generation_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Wait until provider_task_id is persisted (Rendering).
        let gen_store = GenerationStore::open(tmp.path());
        for _ in 0..80 {
            if let Some(j) = gen_store.get_job(1, &gen_id).unwrap() {
                if j.provider_task_id.as_deref() == Some("rw-task-99") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Cancel twice; only 1 upstream DELETE and 1 media_generation.settled must fire.
        for req_id in ["req-rw-cancel-1", "req-rw-cancel-2"] {
            let resp = handle(
                &routes,
                &Method::POST,
                &format!("/api/v4/media/generations/{gen_id}/cancel"),
                None,
                &HeaderMap::new(),
                &[],
                Some(&owner1),
                req_id,
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(read_body_json(resp).await["data"]["status"], "cancelled");
        }

        for _ in 0..80 {
            if cancel_hits.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(cancel_hits.load(Ordering::SeqCst), 1);
        assert!(*saw_runway_version.lock().unwrap());
        assert_eq!(count_settled_frames(&client, &gen_id), 1);
    }

    #[tokio::test]
    async fn resolve_input_refs_roundtrips_api_images_rejects_traversal_and_routes_av_slots() {
        let tmp = tempfile::tempdir().unwrap();
        let uploads = tmp.path().join("uploads");
        let images_dir = uploads.join("images");
        std::fs::create_dir_all(&images_dir).unwrap();
        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
        std::fs::write(images_dir.join("gen_42.png"), &png).unwrap();
        std::fs::write(uploads.join("secret.txt"), b"top-secret").unwrap();

        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc: json!({}) }))
            .with_data_dir(tmp.path().join("data"))
            .with_uploads_dir(&uploads);
        let store = GenerationStore::open(&routes.data_dir());

        let ok_ref = MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: None,
            url: Some("/api/images/gen_42.png?v=1".to_owned()),
            data_uri: None,
            mime_type: None,
            name: None,
        };
        let uri = resolve_single_input_ref(&routes, &store, 1, &ok_ref)
            .await
            .unwrap();
        assert_eq!(
            uri,
            format!("data:image/png;base64,{}", STANDARD.encode(&png))
        );

        for bad in [
            "/api/images/../secret.txt",
            "/api/images/%2e%2e%2fsecret.txt",
            "/api/images/%2e%2e%5csecret.txt",
            "/api/images/sub/gen_42.png",
            "/api/images/.",
            "/api/images/..",
        ] {
            let bad_ref = MediaInputRef {
                role: MediaInputRole::ReferenceImage,
                asset_id: None,
                url: Some(bad.to_owned()),
                data_uri: None,
                mime_type: None,
                name: None,
            };
            assert!(
                resolve_single_input_ref(&routes, &store, 1, &bad_ref)
                    .await
                    .is_err(),
                "traversal ref {bad} must be rejected"
            );
        }

        let refs = vec![
            MediaInputRef {
                role: MediaInputRole::ReferenceImage,
                asset_id: None,
                url: None,
                data_uri: Some("data:image/png;base64,AA==".to_owned()),
                mime_type: None,
                name: None,
            },
            MediaInputRef {
                role: MediaInputRole::SourceAudio,
                asset_id: None,
                url: None,
                data_uri: Some("data:audio/mpeg;base64,BB==".to_owned()),
                mime_type: None,
                name: None,
            },
            MediaInputRef {
                role: MediaInputRole::SourceVideo,
                asset_id: None,
                url: None,
                data_uri: Some("data:video/mp4;base64,CC==".to_owned()),
                mime_type: None,
                name: None,
            },
        ];
        let resolved = resolve_media_inputs(&routes, &store, 1, &refs)
            .await
            .unwrap();
        assert_eq!(
            resolved.reference_image_uris,
            vec!["data:image/png;base64,AA=="]
        );
        assert_eq!(
            resolved.source_audio_uris,
            vec!["data:audio/mpeg;base64,BB=="]
        );
        assert_eq!(
            resolved.source_video_uris,
            vec!["data:video/mp4;base64,CC=="]
        );
    }

    #[tokio::test]
    async fn download_remote_assets_blocks_redirect_to_loopback() {
        let secret_hits = Arc::new(AtomicUsize::new(0));
        let secret_hits_srv = Arc::clone(&secret_hits);
        let secret_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let secret_addr = secret_listener.local_addr().unwrap();
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = secret_listener.accept().await {
                secret_hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        crate::spawn_task(async move {
            let (mut socket, _) = redirect_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{secret_addr}/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        });

        let provider_base = format!("http://{redirect_addr}");
        let (_tx, mut cancel_rx) = watch::channel(false);
        let err = download_remote_assets(
            &[RemoteAssetRef {
                url: format!("{provider_base}/asset.png"),
                headers: vec![("Authorization".to_owned(), "Bearer secret".to_owned())],
                mime_hint: Some("image/png".to_owned()),
                duration_s: None,
                revised_prompt: None,
            }],
            &provider_base,
            &mut cancel_rx,
        )
        .await
        .expect_err("302 redirect to 127.0.0.1 must be blocked");
        assert!(
            err.contains("Blocked redirect target"),
            "unexpected redirect error: {err}"
        );
        assert_eq!(secret_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn resolve_route_adapter_context_resolves_oauth_bearers_without_principal() {
        use crate::routes::fernet::seal_bound_secret;
        use tofu_contracts::generated_media_generation::{
            MediaModelCapability, MediaProviderAdapter, MediaQuotaStatus, PricingEstimate,
            SubscriptionSource, SubscriptionSourceKind,
        };

        struct SecretStore {
            secrets: Mutex<HashMap<(i64, String, String), String>>,
        }
        impl ApiStoragePort for SecretStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "model_routing.secret.get" {
                    let key = (
                        payload["owner_user_id"].as_i64().unwrap_or(0),
                        payload["tenant_id"].as_str().unwrap_or("").to_owned(),
                        payload["secret_reference"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned(),
                    );
                    if let Some(ct) = self.secrets.lock().unwrap().get(&key).cloned() {
                        return Ok(json!({"ciphertext": ct}));
                    }
                }
                Ok(Value::Null)
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(SecretStore {
            secrets: Mutex::new(HashMap::new()),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        let future_exp = now_seconds() + 3600.0;
        for (reference, payload) in [
            (
                "oauth_token:codex",
                json!({
                    "credential_source": "tofu",
                    "access_token": "codex-tool-bearer",
                    "account_id": "acct-tool-1",
                    "expire": future_exp,
                }),
            ),
            (
                "oauth_token:claude",
                json!({
                    "credential_source": "tofu",
                    "access_token": "claude-tool-bearer",
                    "expire": future_exp,
                }),
            ),
        ] {
            let ct = seal_bound_secret(
                &routes.config_dir(),
                &payload.to_string(),
                super::super::providers::MODEL_ROUTING_SECRET_PURPOSE,
                9,
                reference,
            )
            .unwrap();
            store
                .secrets
                .lock()
                .unwrap()
                .insert((9, "tenant-x".to_owned(), reference.to_owned()), ct);
        }

        let make_route = |sub_id: &str| CompiledMediaRoute {
            capability: MediaModelCapability {
                creator_id: sub_id.to_owned(),
                model_id: "m1".to_owned(),
                wire_model_id: "m1".to_owned(),
                display_name: "M1".to_owned(),
                provider_id: format!("oauth_{sub_id}"),
                provider_name: sub_id.to_owned(),
                offering_id: "off-1".to_owned(),
                deployment_id: "dep-1".to_owned(),
                modality: MediaModality::Image,
                capability: "image_gen".to_owned(),
                input_modalities: Vec::new(),
                output_modalities: Vec::new(),
                execution_protocol: MediaExecutionProtocol::Sync,
                provider_adapter: MediaProviderAdapter::Openai,
                supports_edit: false,
                supports_first_last_frame: false,
                supports_lyrics: false,
                supports_instrumental: false,
                supports_native_audio: false,
                parameters: Vec::new(),
                media_profile: None,
                media_pricing: None,
                subscription_source: SubscriptionSource {
                    source_kind: SubscriptionSourceKind::Oauth,
                    provider_id: format!("oauth_{sub_id}"),
                    provider_name: sub_id.to_owned(),
                    subscription_id: Some(sub_id.to_owned()),
                    credential_id: None,
                    account_id: None,
                    account_alias: None,
                    channel_tier: 0,
                    quota_status: MediaQuotaStatus::Ok,
                    quota_remaining_percent: None,
                    overflow_available: false,
                    unlocked_modalities: vec![MediaModality::Image],
                },
                pricing_estimate: PricingEstimate {
                    currency: "USD".to_owned(),
                    unit: "per_image".to_owned(),
                    unit_price: None,
                    estimated_cost: None,
                    tier: None,
                    estimated: false,
                    pricing_known: false,
                    included_in_subscription: true,
                },
                priority: 1,
            },
            base_url: "https://api.example.invalid/v1".to_owned(),
            protocol: "openai".to_owned(),
            connection_id: "c1".to_owned(),
            provider_access_id: "a1".to_owned(),
            credential_id: "cr1".to_owned(),
            credential_kind: "oauth".to_owned(),
            secret_reference: String::new(),
            account_secret_reference: None,
            account_id: None,
            extra_headers: Vec::new(),
        };

        let empty_doc = Map::new();
        let codex_ctx = resolve_route_adapter_context(
            &routes,
            9,
            "tenant-x",
            None,
            &empty_doc,
            &make_route("codex"),
        )
        .await;
        assert_eq!(codex_ctx.api_key, "codex-tool-bearer");
        assert!(codex_ctx
            .extra_headers
            .iter()
            .any(|(k, v)| k == "chatgpt-account-id" && v == "acct-tool-1"));

        let claude_ctx = resolve_route_adapter_context(
            &routes,
            9,
            "tenant-x",
            None,
            &empty_doc,
            &make_route("claude"),
        )
        .await;
        assert_eq!(claude_ctx.api_key, "claude-tool-bearer");
    }

    #[tokio::test]
    async fn media_generations_isolates_owner_tenant_cooldowns_and_hydrates_supply_ledger() {
        use tofu_contracts::generated_media_generation::MediaQuotaStatus;
        use tofu_model_routing::health::HealthTarget;
        use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

        struct LedgerRoutingStore {
            doc: Value,
            records: Mutex<HashMap<(String, String), Value>>,
        }

        impl ApiStoragePort for LedgerRoutingStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "model_routing.get" => Ok(json!({ "document": self.doc })),
                    "record.get" => {
                        let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                        let key = payload["key"].as_str().unwrap_or("").to_owned();
                        if let Some(val) =
                            self.records.lock().unwrap().get(&(ns.clone(), key.clone()))
                        {
                            return Ok(
                                json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                            );
                        }
                        Ok(Value::Null)
                    }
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

        let png_bytes: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00,
            0x00,
        ];
        let b64 = STANDARD.encode(&png_bytes);
        let ok_body = serde_json::to_vec(&json!({
            "candidates": [{
                "content": {
                    "parts": [{ "inlineData": { "mimeType": "image/png", "data": b64 } }]
                }
            }]
        }))
        .unwrap();

        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&primary_hits);
        let primary_ok = ok_body.clone();
        let primary_url = spawn_mock_http_server(move |_m, _p| {
            let n = ph.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    402,
                    "application/json",
                    br#"{"error":{"message":"insufficient credits"}}"#.to_vec(),
                )
            } else {
                (200, "application/json", primary_ok.clone())
            }
        })
        .await;
        let ov_hits = Arc::new(AtomicUsize::new(0));
        let oh = Arc::clone(&ov_hits);
        let ov_url = spawn_mock_http_server(move |_m, _p| {
            oh.fetch_add(1, Ordering::SeqCst);
            (200, "application/json", ok_body.clone())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(LedgerRoutingStore {
            doc: sample_v2_doc(&ov_url, Some(&primary_url)),
            records: Mutex::new(HashMap::new()),
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());

        let mut owner1_t1 = owner_ctx(1);
        owner1_t1.tenant_id = Some("t1".to_owned());
        let create_body = serde_json::to_vec(&json!({
            "modality": "image",
            "prompt": "Warm sunlight over cedar table",
            "model_id": "gemini-3.1-flash-image-preview",
            "wait": true
        }))
        .unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", HeaderValue::from_static("application/json"));

        // Owner 1 in tenant t1 hits 402 payment_required on primary and overflows to companion credit.
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner1_t1),
            "req-media-iso-1",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let created = read_body_json(resp).await;
        assert_eq!(created["data"]["status"], "ready");
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(ov_hits.load(Ordering::SeqCst), 1);

        let primary_status = |compiled: &[CompiledMediaRoute]| {
            compiled
                .iter()
                .find(|r| {
                    r.capability.model_id == "gemini-3.1-flash-image-preview"
                        && r.capability.provider_id == "sub_credit_google_gemini"
                })
                .expect("primary route present")
                .capability
                .subscription_source
                .quota_status
        };

        let (_, c_1_t1, _) = compile_owner_capabilities(&routes, 1, "t1").await.unwrap();
        let (_, c_2_t1, _) = compile_owner_capabilities(&routes, 2, "t1").await.unwrap();
        let (_, c_1_t2, _) = compile_owner_capabilities(&routes, 1, "t2").await.unwrap();
        assert_eq!(primary_status(&c_1_t1), MediaQuotaStatus::Cooldown);
        assert_eq!(
            primary_status(&c_2_t1),
            MediaQuotaStatus::Ok,
            "owner 1 cooldown must not leak to owner 2"
        );
        assert_eq!(
            primary_status(&c_1_t2),
            MediaQuotaStatus::Ok,
            "tenant t1 cooldown must not leak to tenant t2"
        );
        let target = HealthTarget::new("credential", "cred_gemini_credit", "");
        let now_s = now_seconds();
        {
            let shared = routes.route_health.lock().unwrap();
            assert!(shared.target_unavailable_for_owner("t1", 1, &target, now_s));
            assert!(!shared.target_unavailable_for_owner("t1", 2, &target, now_s));
            assert!(!shared.target_unavailable_for_owner("t2", 1, &target, now_s));
        }

        // Success on owner 2 in tenant t1 clears owner 2's cooldown without touching owner 1.
        routes.record_route_failure("t1", 2, target.clone(), "subscription_account", None, now_s);
        assert_eq!(
            primary_status(
                &compile_owner_capabilities(&routes, 2, "t1")
                    .await
                    .unwrap()
                    .1
            ),
            MediaQuotaStatus::Cooldown
        );
        let primary_route = c_2_t1
            .iter()
            .find(|r| {
                r.capability.model_id == "gemini-3.1-flash-image-preview"
                    && r.capability.provider_id == "sub_credit_google_gemini"
            })
            .unwrap();
        record_media_route_success(&routes.route_health, "t1", 2, primary_route);
        assert_eq!(
            primary_status(
                &compile_owner_capabilities(&routes, 2, "t1")
                    .await
                    .unwrap()
                    .1
            ),
            MediaQuotaStatus::Ok
        );
        assert_eq!(
            primary_status(
                &compile_owner_capabilities(&routes, 1, "t1")
                    .await
                    .unwrap()
                    .1
            ),
            MediaQuotaStatus::Cooldown
        );

        // Durable SupplyHealthLedger exhaustion is hydrated on a fresh NativeRoutes for owner 3 only.
        let now_ms = now_millis();
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id(
                "sub_credit_google_gemini",
                "cred_gemini_credit",
                "",
            ),
            "quota exhausted",
            Some(now_ms + 3 * 86_400_000),
            now_ms,
        );
        store.records.lock().unwrap().insert(
            (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(3),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let fresh_routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        let (_, c_3_t1, _) = compile_owner_capabilities(&fresh_routes, 3, "t1")
            .await
            .unwrap();
        let (_, c_4_t1, _) = compile_owner_capabilities(&fresh_routes, 4, "t1")
            .await
            .unwrap();
        assert_eq!(
            primary_status(&c_3_t1),
            MediaQuotaStatus::Cooldown,
            "fresh NativeRoutes must hydrate exhausted SupplyHealthLedger entry for owner 3"
        );
        assert_eq!(primary_status(&c_4_t1), MediaQuotaStatus::Ok);

        // Selecting a generation for owner 3 routes directly to companion credit without hitting primary.
        let mut owner3_t1 = owner_ctx(3);
        owner3_t1.tenant_id = Some("t1".to_owned());
        let before_primary = primary_hits.load(Ordering::SeqCst);
        let resp3 = handle(
            &fresh_routes,
            &Method::POST,
            "/api/v4/media/generations",
            None,
            &hdrs,
            &create_body,
            Some(&owner3_t1),
            "req-media-ledger-3",
        )
        .await
        .unwrap();
        assert_eq!(resp3.status(), StatusCode::OK);
        let created3 = read_body_json(resp3).await;
        assert_eq!(created3["data"]["status"], "ready");
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            before_primary,
            "exhausted primary in SupplyHealthLedger must not be attempted before healthy overflow"
        );
    }

    #[test]
    fn local_image_file_to_data_uri_rejects_symlink_directory_and_oversized_file() {
        let tmp = tempfile::tempdir().unwrap();
        let regular = tmp.path().join("ok.png");
        std::fs::write(&regular, b"\x89PNG\r\n\x1a\n12345678").unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();

        assert!(local_image_file_to_data_uri(&regular)
            .unwrap()
            .starts_with("data:"));
        let dir_err = local_image_file_to_data_uri(&dir).expect_err("directory must be rejected");
        assert!(
            dir_err.contains("regular file"),
            "unexpected directory error: {dir_err}"
        );

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.png");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            let err = local_image_file_to_data_uri(&link).expect_err("symlink must be rejected");
            assert!(err.contains("symlink"), "unexpected symlink error: {err}");
        }

        let err = local_image_file_to_data_uri_with_limit(&regular, 8)
            .expect_err("oversized file must be rejected");
        assert!(err.contains("exceeds"), "unexpected size error: {err}");

        let sparse = tmp.path().join("sparse.png");
        let sparse_file = std::fs::File::create(&sparse).unwrap();
        sparse_file
            .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
            .unwrap();
        drop(sparse_file);
        let sparse_err = local_image_file_to_data_uri(&sparse)
            .expect_err("file above MAX_MEDIA_ASSET_BYTES must be rejected");
        assert!(
            sparse_err.contains("exceeds"),
            "unexpected sparse error: {sparse_err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_media_fs_helpers_reject_symlink_ancestors_and_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target_file = outside.path().join("secret.bin");
        std::fs::write(&target_file, b"keep-me").unwrap();

        let nested = tmp.path().join("a").join("b").join("out.bin");
        write_file_no_symlinks(&nested, b"first").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"first");
        write_file_no_symlinks(&nested, b"second").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"second");

        let file_link = tmp.path().join("link.bin");
        std::os::unix::fs::symlink(&target_file, &file_link).unwrap();
        let err = write_file_no_symlinks(&file_link, b"overwrite").unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert_eq!(std::fs::read(&target_file).unwrap(), b"keep-me");

        let dangling_target = outside.path().join("created.bin");
        let dangling_link = tmp.path().join("dangling.bin");
        std::os::unix::fs::symlink(&dangling_target, &dangling_link).unwrap();
        let err = write_file_no_symlinks(&dangling_link, b"nope").unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert!(!dangling_target.exists());

        let dir_link = tmp.path().join("dir_link");
        std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
        let via_dir_link = dir_link.join("sub").join("out.bin");
        let err = write_file_no_symlinks(&via_dir_link, b"nope").unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert!(!outside.path().join("sub").exists());

        let store = Arc::new(FakeRoutingStore { doc: json!({}) });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let img_err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_image",
            &json!({
                "prompt": "test",
                "output_path": file_link.to_string_lossy()
            }),
        )
        .await
        .unwrap_err();
        assert!(img_err.contains("symlink"), "unexpected error: {img_err}");

        let ref_err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_image",
            &json!({
                "prompt": "test",
                "reference_images": [file_link.to_string_lossy()]
            }),
        )
        .await
        .unwrap_err();
        assert!(ref_err.contains("symlink"), "unexpected error: {ref_err}");

        let speech_err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_speech",
            &json!({
                "text": "hello",
                "output_path": via_dir_link.to_string_lossy()
            }),
        )
        .await
        .unwrap_err();
        assert!(
            speech_err.contains("symlink"),
            "unexpected error: {speech_err}"
        );
    }

    #[test]
    fn parse_retry_after_delay_matches_canonical_rate_limit_parser() {
        let mut hdrs = HashMap::new();
        assert_eq!(parse_retry_after_delay(&hdrs, 100), None);

        hdrs.insert("retry-after".to_owned(), "0".to_owned());
        assert_eq!(parse_retry_after_delay(&hdrs, 100), Some(Duration::ZERO));

        hdrs.insert("retry-after".to_owned(), "  12  ".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_secs(12))
        );

        hdrs.insert("retry-after".to_owned(), "1.5".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_millis(1_500))
        );

        hdrs.clear();
        hdrs.insert("Retry-After".to_owned(), " 2.25 ".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_millis(2_250))
        );

        let base = crate::static_http::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        hdrs.clear();
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:47 GMT".to_owned(),
        );
        assert_eq!(
            parse_retry_after_delay(&hdrs, base),
            Some(Duration::from_secs(10))
        );
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:47 UTC".to_owned(),
        );
        assert_eq!(
            parse_retry_after_delay(&hdrs, base),
            Some(Duration::from_secs(10))
        );
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:27 GMT".to_owned(),
        );
        assert_eq!(parse_retry_after_delay(&hdrs, base), Some(Duration::ZERO));

        hdrs.insert("retry-after".to_owned(), u64::MAX.to_string());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_secs(u64::MAX))
        );
        hdrs.insert("retry-after".to_owned(), "7".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, i64::MAX),
            Some(Duration::from_secs(7))
        );

        for invalid in ["", "   ", "-5", "NaN", "inf", "not-a-date"] {
            hdrs.insert("retry-after".to_owned(), invalid.to_owned());
            assert_eq!(
                parse_retry_after_delay(&hdrs, 100),
                None,
                "expected None for Retry-After={invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn media_asset_and_legacy_image_reads_reject_symlinks_and_oversized_sparse_files() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let uploads = tmp.path().join("uploads");
        let images_dir = uploads.join("images");
        std::fs::create_dir_all(&images_dir).unwrap();
        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
        let real_legacy = images_dir.join("real.png");
        std::fs::write(&real_legacy, &png).unwrap();
        let outside_png = outside.path().join("secret.png");
        std::fs::write(&outside_png, &png).unwrap();

        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc: json!({}) }))
            .with_data_dir(tmp.path().join("data"))
            .with_uploads_dir(&uploads);
        let store = GenerationStore::open(&routes.data_dir());
        let saved = store
            .save_asset(
                1,
                "gen_1",
                MediaModality::Image,
                &png,
                Some("image/png"),
                None,
                1000,
            )
            .unwrap();
        let (_, blob_path) = store.read_asset(1, &saved.asset_id).unwrap().unwrap();

        // 1. Legacy image symlink (even inside images_dir) and oversized sparse file rejected.
        #[cfg(unix)]
        {
            let internal_link = images_dir.join("link.png");
            std::os::unix::fs::symlink(&real_legacy, &internal_link).unwrap();
            let link_ref = MediaInputRef {
                role: MediaInputRole::ReferenceImage,
                asset_id: None,
                url: Some("/api/images/link.png".to_owned()),
                data_uri: None,
                mime_type: None,
                name: None,
            };
            let err = resolve_single_input_ref(&routes, &store, 1, &link_ref)
                .await
                .expect_err("legacy image symlink must be rejected");
            assert!(err.contains("symlink"), "unexpected legacy link err: {err}");
        }
        let sparse_legacy = images_dir.join("sparse.png");
        std::fs::File::create(&sparse_legacy)
            .unwrap()
            .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
            .unwrap();
        let sparse_ref = MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: None,
            url: Some("/uploads/images/sparse.png".to_owned()),
            data_uri: None,
            mime_type: None,
            name: None,
        };
        let err = resolve_single_input_ref(&routes, &store, 1, &sparse_ref)
            .await
            .expect_err("oversized sparse legacy image must be rejected");
        assert!(
            err.contains("exceeds"),
            "unexpected legacy sparse err: {err}"
        );

        // 2. Stored asset blob replaced with symlink is rejected on input resolution and AssetGet.
        let asset_ref = MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: Some(saved.asset_id.clone()),
            url: None,
            data_uri: None,
            mime_type: None,
            name: None,
        };
        #[cfg(unix)]
        {
            std::fs::remove_file(&blob_path).unwrap();
            std::os::unix::fs::symlink(&outside_png, &blob_path).unwrap();
            let err = resolve_single_input_ref(&routes, &store, 1, &asset_ref)
                .await
                .expect_err("symlinked asset blob must be rejected");
            assert!(err.contains("symlink"), "unexpected asset link err: {err}");

            let principal = crate::auth::local_admin_context();
            let resp = handle(
                &routes,
                &Method::GET,
                &format!("/api/v4/media/assets/{}", saved.asset_id),
                None,
                &HeaderMap::new(),
                &[],
                Some(&principal),
                "mg-asset-link",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        // 3. Stored asset blob replaced with oversized sparse file is rejected.
        let _ = std::fs::remove_file(&blob_path);
        std::fs::File::create(&blob_path)
            .unwrap()
            .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
            .unwrap();
        let err = resolve_single_input_ref(&routes, &store, 1, &asset_ref)
            .await
            .expect_err("oversized sparse asset blob must be rejected");
        assert!(
            err.contains("exceeds"),
            "unexpected asset sparse err: {err}"
        );

        // 4. Persisted asset read helper (run_unified_generation_and_wait) enforces same bounds.
        let err = read_persisted_asset_bytes(&store, 1, &saved.asset_id)
            .expect_err("read_persisted_asset_bytes must reject oversized sparse blob");
        assert!(
            err.contains("exceeds"),
            "unexpected persisted sparse err: {err}"
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&blob_path).unwrap();
            std::os::unix::fs::symlink(&outside_png, &blob_path).unwrap();
            let err = read_persisted_asset_bytes(&store, 1, &saved.asset_id)
                .expect_err("read_persisted_asset_bytes must reject symlinked blob");
            assert!(
                err.contains("symlink"),
                "unexpected persisted link err: {err}"
            );
        }
        let _ = std::fs::remove_file(&blob_path);
        std::fs::write(&blob_path, &png).unwrap();
        assert_eq!(
            read_persisted_asset_bytes(&store, 1, &saved.asset_id).unwrap(),
            png
        );

        // 5. Tampered traversal filename (InvalidData) returns NOT_FOUND on AssetGet.
        let meta_path = blob_path.with_file_name(format!("{}.meta.json", saved.asset_id));
        let mut tampered = saved.clone();
        tampered.filename = "../secret.png".to_owned();
        std::fs::write(&meta_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let principal = crate::auth::local_admin_context();
        let resp = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/assets/{}", saved.asset_id),
            None,
            &HeaderMap::new(),
            &[],
            Some(&principal),
            "mg-asset-traversal",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn is_loopback_base_handles_ipv4_mapped_ipv6_loopback() {
        assert!(is_loopback_base("http://127.0.0.1:8000/v1"));
        assert!(is_loopback_base("http://127.0.0.2:8000/v1"));
        assert!(is_loopback_base("http://[::1]:8000/v1"));
        assert!(is_loopback_base("http://[::ffff:127.0.0.1]:8000/v1"));
        assert!(!is_loopback_base("http://[::ffff:10.0.0.1]:8000/v1"));
        assert!(!is_loopback_base("https://api.example.com/v1"));
    }

    /// Loopback mock that consumes the complete POST request (headers + body),
    /// counts the billable dispatch, then closes the connection without writing
    /// a response (post-POST EOF).
    async fn spawn_post_then_eof_mock_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits_c = Arc::clone(&hits_srv);
                crate::spawn_task(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 8192];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head =
                                    String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                                content_len = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            hits_c.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    drop(socket);
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn sample_png_b64() -> String {
        STANDARD.encode([
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00,
            0x00,
        ])
    }

    #[tokio::test]
    async fn host_http_429_fails_without_fallback_and_preserves_unknown_cost() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&primary_hits);
        let primary_url = spawn_mock_http_server(move |_m, _p| {
            ph.fetch_add(1, Ordering::SeqCst);
            (
                429,
                "application/json",
                br#"{"error":{"message":"rate limited"}}"#.to_vec(),
            )
        })
        .await;

        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fh = Arc::clone(&fallback_hits);
        let png_b64 = sample_png_b64();
        let fallback_url = spawn_mock_http_server(move |_m, _p| {
            fh.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                    }
                }],
                "cost_usd": 0.04
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_no_fallback_on_429");
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
        }))
        .with_data_dir(&data_dir);
        let err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_image",
            &json!({
                "prompt": "429 must fail without replaying a fallback candidate",
                "model_id": "gemini-3.1-flash-image-preview"
            }),
        )
        .await
        .expect_err("HTTP 429 must fail without sending the fallback candidate");
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            1,
            "429 primary candidate must be dispatched exactly once"
        );
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            0,
            "single authorized request must NOT send a fallback candidate after 429"
        );
        assert!(
            err.starts_with("media_provider_not_delivered:"),
            "429 is a provably unbilled rejection: {err}"
        );
        assert!(
            !data_dir
                .join("media_generations/owner_1/ledger.jsonl")
                .exists(),
            "unknown cost failure must not write a spend ledger entry"
        );
        let jobs = GenerationStore::open(&data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status.as_str(), "failed");
        assert_eq!(
            jobs[0].actual_cost_usd, None,
            "429 failure must keep actual cost unknown instead of fabricating an estimate"
        );
    }

    #[tokio::test]
    async fn host_post_post_eof_fails_without_fallback_and_preserves_unknown_cost() {
        let (primary_url, primary_hits) = spawn_post_then_eof_mock_server().await;
        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fh = Arc::clone(&fallback_hits);
        let png_b64 = sample_png_b64();
        let fallback_url = spawn_mock_http_server(move |_m, _p| {
            fh.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                    }
                }],
                "cost_usd": 0.04
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_no_fallback_on_post_eof");
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
        }))
        .with_data_dir(&data_dir);
        let err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_image",
            &json!({
                "prompt": "post-POST EOF must not replay another candidate",
                "model_id": "gemini-3.1-flash-image-preview"
            }),
        )
        .await
        .expect_err("post-POST EOF must fail without sending the fallback candidate");
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            1,
            "EOF primary candidate must receive the POST exactly once"
        );
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            0,
            "single authorized request must NOT send a fallback candidate after post-POST EOF"
        );
        assert!(
            err.starts_with("delivery_unknown:"),
            "post-POST EOF has unknown billing outcome: {err}"
        );
        assert!(
            !data_dir
                .join("media_generations/owner_1/ledger.jsonl")
                .exists(),
            "ambiguous failure must not write a spend ledger entry"
        );
        let jobs = GenerationStore::open(&data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status.as_str(), "failed");
        assert_eq!(
            jobs[0].actual_cost_usd, None,
            "ambiguous post-POST EOF must preserve unknown cost, never fallback cost"
        );
    }

    #[tokio::test]
    async fn blank_speech_segments_fail_full_precheck_before_any_provider_call() {
        let mut pcm_bytes = Vec::with_capacity(2400);
        for i in 0..1200usize {
            let t = i as f64 / 24_000.0;
            let sample = (0.35 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let pcm_b64 = STANDARD.encode(&pcm_bytes);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let base_url = spawn_mock_http_server(move |_m, _p| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/L16;codec=pcm;rate=24000",
                                "data": pcm_b64
                            }
                        }]
                    }
                }]
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        for (label, segments) in [
            (
                "blank_second",
                json!([
                    { "id": "s1", "text": "Opening narration." },
                    { "id": "s2", "text": "   \t  " }
                ]),
            ),
            (
                "blank_first",
                json!([
                    { "id": "s1", "text": "\n  " },
                    { "id": "s2", "text": "Second narration." }
                ]),
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
                doc: sample_v2_doc(&base_url, None),
            }))
            .with_data_dir(&data_dir);
            let speech_out = tmp
                .path()
                .join(format!("out_{label}"))
                .join("narration.wav");
            let err = execute_tool_media_generation(
                &routes,
                1,
                "default",
                "generate_speech",
                &json!({
                    "segments": segments,
                    "output_path": speech_out.to_string_lossy()
                }),
            )
            .await
            .expect_err("blank speech segment must fail before any provider send");
            assert!(
                err.starts_with("media_provider_not_delivered:"),
                "case {label}: blank segment is a pre-send rejection: {err}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "case {label}: blank segment precheck must send ZERO provider requests"
            );
            assert!(
                !speech_out.exists(),
                "case {label}: must not write output wav"
            );
            assert!(!speech_out.with_extension("srt").exists());
            assert!(!speech_out.with_extension("vtt").exists());
            assert!(
                !data_dir
                    .join("media_generations/owner_1/ledger.jsonl")
                    .exists(),
                "case {label}: blank precheck must not write ledger"
            );
            let jobs = GenerationStore::open(&data_dir)
                .list_jobs(1, None, None, None, 20)
                .unwrap()
                .0;
            assert!(
                jobs.is_empty(),
                "case {label}: blank segment precheck must not create a generation job"
            );
        }
    }

    #[tokio::test]
    async fn host_pre_send_connect_failure_still_overflows_to_companion_candidate() {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let primary_url = format!("http://{closed_addr}");

        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fh = Arc::clone(&fallback_hits);
        let png_b64 = sample_png_b64();
        let fallback_url = spawn_mock_http_server(move |_m, _p| {
            fh.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                    }
                }],
                "cost_usd": 0.04
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_pre_send_overflow");
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
        }))
        .with_data_dir(&data_dir);
        let receipt = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_image",
            &json!({
                "prompt": "pre-send connect failure may overflow",
                "model_id": "gemini-3.1-flash-image-preview"
            }),
        )
        .await
        .expect("provably pre-send connect failure must still overflow");
        assert_eq!(receipt["provider"], "oauth_google_gemini");
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            1,
            "pre-send connect failure must dispatch the companion candidate exactly once"
        );
        let jobs = GenerationStore::open(&data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status.as_str(), "ready");
    }

    #[tokio::test]
    async fn empty_or_missing_speech_input_fails_with_not_delivered_prefix_before_side_effects()
    {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let base_url = spawn_mock_http_server(move |_m, _p| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            (
                200,
                "application/json",
                br#"{"candidates":[]}"#.to_vec(),
            )
        })
        .await;

        for (label, mut args) in [
            ("empty_segments", json!({ "segments": [] })),
            ("missing_input", json!({})),
            ("empty_text", json!({ "text": "" })),
            ("blank_text_only", json!({ "text": " \n\t " })),
            ("empty_prompt", json!({ "prompt": "" })),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
                doc: sample_v2_doc(&base_url, None),
            }))
            .with_data_dir(&data_dir);
            let speech_out = tmp
                .path()
                .join(format!("out_{label}"))
                .join("narration.wav");
            args["output_path"] = json!(speech_out.to_string_lossy());
            let err = execute_tool_media_generation(
                &routes,
                1,
                "default",
                "generate_speech",
                &args,
            )
            .await
            .expect_err("empty or missing speech input must fail before any provider send");
            assert!(
                err.starts_with("media_provider_not_delivered:"),
                "case {label}: speech input validation must use inner-error prefix: {err}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "case {label}: invalid speech input must send ZERO provider requests"
            );
            assert!(
                !speech_out.exists(),
                "case {label}: must not write output wav"
            );
            assert!(!speech_out.with_extension("srt").exists());
            assert!(!speech_out.with_extension("vtt").exists());
            assert!(
                !data_dir
                    .join("media_generations/owner_1/ledger.jsonl")
                    .exists(),
                "case {label}: invalid speech input must not write ledger"
            );
            let jobs = GenerationStore::open(&data_dir)
                .list_jobs(1, None, None, None, 20)
                .unwrap()
                .0;
            assert!(
                jobs.is_empty(),
                "case {label}: invalid speech input must not create a generation job"
            );
        }
    }
}
