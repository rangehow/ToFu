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

struct RegisteredMediaCancel {
    runtime: MediaGenerationRuntime,
    generation_id: String,
}

impl Drop for RegisteredMediaCancel {
    fn drop(&mut self) {
        self.runtime.unregister_cancel(&self.generation_id);
    }
}

impl MediaGenerationRuntime {
    fn register_cancel(
        &self,
        generation_id: &str,
    ) -> (watch::Receiver<bool>, RegisteredMediaCancel) {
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
        (
            rx,
            RegisteredMediaCancel {
                runtime: self.clone(),
                generation_id: generation_id.to_owned(),
            },
        )
    }

    fn try_register_cancel(
        &self,
        generation_id: &str,
    ) -> Option<(watch::Receiver<bool>, RegisteredMediaCancel)> {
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
        Some((
            rx,
            RegisteredMediaCancel {
                runtime: self.clone(),
                generation_id: generation_id.to_owned(),
            },
        ))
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
                    let Some((cancel_rx, cancel_guard)) =
                        self.try_register_cancel(&job.generation_id)
                    else {
                        continue;
                    };
                    let runtime = self.clone();
                    let route_health = Arc::clone(&routes.route_health);
                    let store_for_task = store.clone();
                    let hub_for_task = push_hub.clone();
                    crate::spawn_task(async move {
                        let _cancel_guard = cancel_guard;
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
                    publish_job_updated(push_hub, job);
                    publish_job_settled(push_hub, job);
                    if let Some(cost) = job.actual_cost_usd {
                        let store_clone = store.clone();
                        let job_clone = job.clone();
                        let _ = crate::spawn_blocking(move || {
                            store_clone.record_ledger_spend(&job_clone, cost)
                        })
                        .await;
                    }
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

    if commit_job_async(&store, &job).await.is_none() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "Failed to persist media generation job".to_owned(),
        ));
    }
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
    let (cancel_rx, cancel_guard) = runtime.register_cancel(&generation_id);
    let push_hub = routes.push_hub().cloned();
    let job_for_task = job.clone();
    crate::spawn_task(async move {
        let _cancel_guard = cancel_guard;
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
        return Err(media_not_delivered_error(
            "generate_speech requires non-empty 'text' or 'segments'",
        ));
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
mod tests;
