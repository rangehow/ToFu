//! Resident-engine owner-scoped paid media generation adapter
//! (`generate_image`, `generate_video`, `generate_music`, `generate_audio_stem`,
//! `generate_speech`).
//!
//! Routes ALL five multimodal agent tools through the single-authority `28.0`
//! `tofu_media_studio::generation::adapters` protocol engine, multi-subscription
//! / companion-credit overflow (`StorageProviderResolver::resolve_media_candidates`),
//! and crash-consistent `GenerationStore` persistence (so creations from
//! `tofu-engine serve` automatically appear in Media Studio Gallery).

#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_media_generation::{
    MediaAsset, MediaGenerationJob, MediaGenerationStatus, MediaModality, MediaQuotaStatus,
    SubscriptionSource, SubscriptionSourceKind,
};
use tofu_media_studio::generation::adapters::{
    adapter_for, AdapterContext, AdapterPollOutcome, AdapterSubmitOutcome, GenerationSubmitInput,
    PreparedHttpRequest, ResolvedMediaInputs,
};
use tofu_media_studio::generation::state_machine::{
    next_generation_id, sniff_media_mime_ext, GenerationStore,
};
use tofu_media_studio::motion::cinema::{
    resolve_binary,
    score::{stitch_narration_segments, NarrationSegmentInput},
};
use tofu_model_routing::media_capabilities::{detect_provider_adapter, execution_protocol_for};
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::oauth::OAuthTokenManager;
use crate::engine::provider_routing::{
    ModelRoutingStore, ResolvedProviderRoute, StorageProviderResolver,
};

use super::web::{http_fetch, http_fetch_no_redirect, WebToolConfig};
use super::MediaGenTool;

const TASK_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const VIDEO_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const AUDIO_RESPONSE_BYTES: usize = 48 * 1024 * 1024;
// mirrors packages/tofu-front-rs/host/src/routes/media_generations.rs:92
const MAX_MEDIA_ASSET_BYTES: usize = 128 * 1024 * 1024;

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

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn data_dir_from_config_dir(config_dir: &Path) -> PathBuf {
    if config_dir.file_name() == Some(OsStr::new("config")) {
        config_dir.parent().unwrap_or(config_dir).to_path_buf()
    } else {
        config_dir.to_path_buf()
    }
}

pub(super) fn ensure_regular_file_nofollow(
    path: &Path,
    label: &str,
) -> Result<std::fs::Metadata, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{label} not found: {}", path.display())
        } else {
            format!("failed to read {label} '{}': {e}", path.display())
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "{label} must be a regular file: {}",
            path.display()
        ));
    }
    Ok(meta)
}

pub(super) fn open_regular_file_nofollow(
    path: &Path,
    label: &str,
) -> Result<(std::fs::File, std::fs::Metadata), String> {
    ensure_regular_file_nofollow(path, label)?;
    tofu_bytes_util::fs_safe::open_regular_nofollow_with_meta(path).map_err(|e| {
        if tofu_bytes_util::fs_safe::is_nofollow_symlink_error(&e) {
            format!("{label} must not be a symlink: {}", path.display())
        } else if tofu_bytes_util::fs_safe::is_nofollow_non_regular_error(&e) {
            format!("{label} must be a regular file: {}", path.display())
        } else if e.kind() == std::io::ErrorKind::NotFound {
            format!("{label} not found: {}", path.display())
        } else {
            format!("failed to read {label} '{}': {e}", path.display())
        }
    })
}

fn file_to_data_uri(path: &Path) -> Result<String, String> {
    file_to_data_uri_with_limit(path, MAX_MEDIA_ASSET_BYTES)
}

fn file_to_data_uri_with_limit(path: &Path, max_bytes: usize) -> Result<String, String> {
    let (file, meta) = open_regular_file_nofollow(path, "media input")?;
    let limit = max_bytes as u64;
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

fn resolve_media_input_uri(raw: &str) -> Result<String, String> {
    if raw.starts_with("data:") || raw.starts_with("http://") || raw.starts_with("https://") {
        Ok(raw.to_owned())
    } else {
        file_to_data_uri(Path::new(raw))
    }
}

fn cfg_for_media(base: &WebToolConfig, timeout_s: u64, max_bytes: usize) -> WebToolConfig {
    let mut cfg = base.clone();
    cfg.timeout = Duration::from_secs(timeout_s);
    cfg.max_body_bytes = max_bytes;
    cfg
}

fn get_bytes_sync(
    base_cfg: &WebToolConfig,
    url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let cfg = cfg_for_media(base_cfg, timeout_s, max_bytes);
    let cancel = CancelToken::new();
    let resp = http_fetch(&cfg, "GET", url, headers, None, false, &cancel)
        .map_err(|e| format!("media provider GET failed: {e:?}"))?;
    if resp.status / 100 != 2 {
        let preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = preview.chars().take(400).collect();
        return Err(format!(
            "media GET returned HTTP {}: {}",
            resp.status, snippet
        ));
    }
    Ok(resp.body)
}

fn is_overflowable_http_status(status: u16, body: &[u8]) -> bool {
    match status {
        401 | 402 => true,
        403 => {
            let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
            lower.contains("quota")
                || lower.contains("credit")
                || lower.contains("balance")
                || lower.contains("billing")
        }
        _ => false,
    }
}

fn is_loopback_base(base_url: &str) -> bool {
    tofu_contracts::net::is_loopback_url(base_url)
}

struct UnifiedAttemptOutput {
    route: ResolvedProviderRoute,
    bytes: Vec<u8>,
    mime: String,
    duration_s: Option<f64>,
    cost_usd: Option<f64>,
    task_id: Option<String>,
}

enum SingleAttemptResult {
    Ok(Box<UnifiedAttemptOutput>),
    Overflow(String),
    Fatal(String),
}

#[derive(Debug, Clone)]
struct MediaSendError {
    detail: String,
    /// True only when the failure proves no request bytes reached the peer.
    pre_send: bool,
}

/// Execute any multimodal generation modality (`image`, `video`, `music`,
/// `speech`) through the single-authority `tofu-media-studio::generation::adapters`
/// engine over `web::http_fetch`, unlocking all 12 provider protocols (OpenAI,
/// Google Gemini/Imagen/Veo/Lyria/TTS, MiniMax, DashScope, Volcengine Ark,
/// Kling, Runway, PixVerse, xAI, Suno, OpenRouter).
fn execute_unified_adapter_single(
    web_cfg: &WebToolConfig,
    route: &ResolvedProviderRoute,
    modality: MediaModality,
    prompt: &str,
    params: &Map<String, Value>,
    inputs: &ResolvedMediaInputs,
    max_download_bytes: usize,
) -> SingleAttemptResult {
    let adapter_kind = detect_provider_adapter(
        &route.base_url,
        &route.wire_model_id,
        &route.provider_id,
        &route.creator_id,
    );
    let adapter = adapter_for(adapter_kind);
    let ctx = AdapterContext {
        base_url: route.base_url.clone(),
        wire_model_id: route.wire_model_id.clone(),
        provider_id: route.provider_id.clone(),
        api_key: route.api_key.clone(),
        use_oauth_bearer: route.oauth_bearer,
        extra_headers: route.extra_headers.clone(),
    };
    let input = GenerationSubmitInput {
        modality,
        prompt: prompt.to_owned(),
        params: params.clone(),
        inputs: inputs.clone(),
    };
    let send_req = |req: &PreparedHttpRequest,
                    timeout_s: u64,
                    max_bytes: usize|
     -> Result<(u16, Vec<u8>), MediaSendError> {
        let cfg = cfg_for_media(web_cfg, timeout_s, max_bytes);
        let cancel = CancelToken::new();
        let resp = http_fetch_no_redirect(
            &cfg,
            req.method,
            &req.url,
            &req.headers,
            req.body.as_deref(),
            false,
            &cancel,
        )
        .map_err(|e| MediaSendError {
            detail: format!("media provider {} failed: {e:?}", req.method),
            pre_send: e.is_provably_pre_send(),
        })?;
        Ok((resp.status, resp.body))
    };

    let submit_req = match adapter.prepare_submit(&ctx, &input) {
        Ok(r) => r,
        Err(e) => return SingleAttemptResult::Fatal(media_not_delivered_error(e)),
    };
    let (status, body) = match send_req(&submit_req, 180, max_download_bytes) {
        Ok(r) => r,
        Err(err) => {
            if err.pre_send {
                return SingleAttemptResult::Overflow(media_not_delivered_error(err.detail));
            }
            // The request may have reached the provider (post-POST EOF,
            // timeout, or response-body failure): never replay another
            // candidate under this single authorization.
            return SingleAttemptResult::Fatal(delivery_unknown_error(err.detail));
        }
    };
    if is_overflowable_http_status(status, &body) {
        let preview = String::from_utf8_lossy(&body);
        let snippet: String = preview.chars().take(240).collect();
        return SingleAttemptResult::Overflow(media_not_delivered_error(format!(
            "provider '{}' returned HTTP {status}: {snippet}",
            route.provider_id
        )));
    }
    // HTTP 429 is a provably unbilled rejection, but a single authorization
    // must never replay a different candidate after it.
    if status == 429 {
        let preview = String::from_utf8_lossy(&body);
        let snippet: String = preview.chars().take(240).collect();
        let detail = format!("HTTP 429 without fallback/replay: {}", snippet.trim());
        return SingleAttemptResult::Fatal(media_not_delivered_error(detail));
    }
    let outcome = match adapter.parse_submit(&ctx, &input, status, &body) {
        Ok(o) => o,
        Err(e) => return SingleAttemptResult::Fatal(delivery_unknown_error(e)),
    };

    let (raw_bytes, mime_hint, duration_s, cost_usd, task_id) = match outcome {
        AdapterSubmitOutcome::ImmediateAssets {
            assets,
            provider_task_id,
            cost_usd,
        } => {
            let Some(first) = assets.into_iter().next() else {
                return SingleAttemptResult::Fatal("provider returned no media asset".to_owned());
            };
            (
                first.bytes,
                first.mime_hint,
                first.duration_s,
                cost_usd,
                provider_task_id,
            )
        }
        AdapterSubmitOutcome::ImmediateUrls {
            urls,
            provider_task_id,
            cost_usd,
        } => {
            let Some(first) = urls.into_iter().next() else {
                return SingleAttemptResult::Fatal("provider returned no media URL".to_owned());
            };
            let bytes = match get_bytes_sync(
                web_cfg,
                &first.url,
                &first.headers,
                180,
                max_download_bytes,
            ) {
                Ok(b) => b,
                Err(e) => return SingleAttemptResult::Fatal(e),
            };
            (
                bytes,
                first.mime_hint,
                first.duration_s,
                cost_usd,
                provider_task_id,
            )
        }
        AdapterSubmitOutcome::AsyncJob {
            provider_task_id,
            mut poll_request,
            ..
        } => {
            let started = Instant::now();
            let mut expecting_followup = false;
            loop {
                if started.elapsed() > Duration::from_secs(30 * 60) {
                    return SingleAttemptResult::Fatal(format!(
                        "async media task '{provider_task_id}' timed out before settling"
                    ));
                }
                if !expecting_followup {
                    let delay = if is_loopback_base(&ctx.base_url) {
                        Duration::from_millis(25)
                    } else {
                        Duration::from_secs(2)
                    };
                    thread::sleep(delay);
                }
                let (p_status, p_body) = match send_req(&poll_request, 60, TASK_RESPONSE_BYTES) {
                    Ok(r) => r,
                    Err(err) => return SingleAttemptResult::Fatal(err.detail),
                };
                let parsed = if expecting_followup {
                    expecting_followup = false;
                    adapter.parse_followup(&ctx, modality, p_status, &p_body)
                } else {
                    adapter.parse_poll(&ctx, modality, &provider_task_id, p_status, &p_body)
                };
                let poll_outcome = match parsed {
                    Ok(o) => o,
                    Err(e) => return SingleAttemptResult::Fatal(e),
                };
                match poll_outcome {
                    AdapterPollOutcome::Pending { next_poll, .. } => {
                        if let Some(np) = next_poll {
                            poll_request = np;
                        }
                    }
                    AdapterPollOutcome::FollowUpFetch { next_request, .. } => {
                        poll_request = next_request;
                        expecting_followup = true;
                    }
                    AdapterPollOutcome::ReadyAssets { assets, cost_usd } => {
                        let Some(first) = assets.into_iter().next() else {
                            return SingleAttemptResult::Fatal(
                                "async media task produced no assets".to_owned(),
                            );
                        };
                        break (
                            first.bytes,
                            first.mime_hint,
                            first.duration_s,
                            cost_usd,
                            Some(provider_task_id),
                        );
                    }
                    AdapterPollOutcome::ReadyUrls { urls, cost_usd } => {
                        let Some(first) = urls.into_iter().next() else {
                            return SingleAttemptResult::Fatal(
                                "async media task produced no URLs".to_owned(),
                            );
                        };
                        let bytes = match get_bytes_sync(
                            web_cfg,
                            &first.url,
                            &first.headers,
                            180,
                            max_download_bytes,
                        ) {
                            Ok(b) => b,
                            Err(e) => return SingleAttemptResult::Fatal(e),
                        };
                        break (
                            bytes,
                            first.mime_hint,
                            first.duration_s,
                            cost_usd,
                            Some(provider_task_id),
                        );
                    }
                    AdapterPollOutcome::Failed { message, .. } => {
                        return SingleAttemptResult::Fatal(message);
                    }
                }
            }
        }
    };

    let (mime, _) = sniff_media_mime_ext(&raw_bytes, modality, mime_hint.as_deref());
    SingleAttemptResult::Ok(Box::new(UnifiedAttemptOutput {
        route: route.clone(),
        bytes: raw_bytes,
        mime: mime.to_owned(),
        duration_s,
        cost_usd,
        task_id,
    }))
}

fn execute_with_candidate_overflow(
    web_cfg: &WebToolConfig,
    candidates: &[ResolvedProviderRoute],
    modality: MediaModality,
    prompt: &str,
    params: &Map<String, Value>,
    inputs: &ResolvedMediaInputs,
    max_download_bytes: usize,
) -> Result<UnifiedAttemptOutput, String> {
    let mut last_err = String::from("no candidate media provider succeeded");
    for (idx, route) in candidates.iter().enumerate() {
        let is_last = idx + 1 >= candidates.len();
        match execute_unified_adapter_single(
            web_cfg,
            route,
            modality,
            prompt,
            params,
            inputs,
            max_download_bytes,
        ) {
            SingleAttemptResult::Ok(out) => return Ok(*out),
            SingleAttemptResult::Overflow(msg) => {
                last_err = msg;
                if is_last {
                    return Err(last_err);
                }
            }
            SingleAttemptResult::Fatal(msg) => {
                return Err(msg);
            }
        }
    }
    Err(last_err)
}

fn persist_settled_engine_job(
    data_dir: &Path,
    owner_user_id: u64,
    tenant_id: &str,
    conversation_id: Option<String>,
    modality: MediaModality,
    prompt: &str,
    params: Map<String, Value>,
    out: &UnifiedAttemptOutput,
) -> Option<(String, MediaAsset)> {
    let owner = i64::try_from(owner_user_id).ok()?;
    let store = GenerationStore::open(data_dir);
    let now_ms = now_millis();
    let generation_id = next_generation_id(now_ms);
    let asset = store
        .save_asset(
            owner,
            &generation_id,
            modality,
            &out.bytes,
            Some(&out.mime),
            out.duration_s,
            now_ms,
        )
        .ok()?;
    let adapter = detect_provider_adapter(
        &out.route.base_url,
        &out.route.wire_model_id,
        &out.route.provider_id,
        &out.route.creator_id,
    );
    let source_kind = if out.route.provider_id.starts_with("oauth_") || out.route.oauth_bearer {
        SubscriptionSourceKind::Oauth
    } else if out.route.provider_id.starts_with("sub_credit_") {
        SubscriptionSourceKind::ApiCredit
    } else if out.route.keyless_local {
        SubscriptionSourceKind::Local
    } else {
        SubscriptionSourceKind::ApiKey
    };
    let job = MediaGenerationJob {
        generation_id: generation_id.clone(),
        owner_user_id: owner,
        tenant_id: tenant_id.to_owned(),
        conversation_id,
        modality,
        status: MediaGenerationStatus::Ready,
        progress_percent: Some(100),
        stage_message: Some("已完成".to_owned()),
        prompt: prompt.to_owned(),
        model_id: out.route.logical_model_id.clone(),
        creator_id: out.route.creator_id.clone(),
        wire_model_id: out.route.wire_model_id.clone(),
        provider_id: out.route.provider_id.clone(),
        provider_name: out.route.provider_id.clone(),
        provider_adapter: adapter,
        execution_protocol: execution_protocol_for(modality, adapter, None),
        subscription_source: SubscriptionSource {
            source_kind,
            provider_id: out.route.provider_id.clone(),
            provider_name: out.route.provider_id.clone(),
            subscription_id: (!out.route.subscription_provider.is_empty())
                .then(|| out.route.subscription_provider.clone()),
            credential_id: (!out.route.credential_id.is_empty())
                .then(|| out.route.credential_id.clone()),
            account_id: (!out.route.account_id.is_empty()).then(|| out.route.account_id.clone()),
            account_alias: (!out.route.account_label.is_empty())
                .then(|| out.route.account_label.clone()),
            channel_tier: if out.route.provider_id.starts_with("sub_credit_") {
                1
            } else {
                0
            },
            quota_status: MediaQuotaStatus::Unknown,
            quota_remaining_percent: None,
            overflow_available: false,
            unlocked_modalities: vec![modality],
        },
        params,
        input_refs: Vec::new(),
        provider_task_id: out.task_id.clone(),
        assets: vec![asset.clone()],
        revised_prompt: None,
        response_text: None,
        pricing_estimate: None,
        actual_cost_usd: out.cost_usd,
        currency: Some("USD".to_owned()),
        error: None,
        error_code: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        started_at_ms: Some(now_ms),
        finished_at_ms: Some(now_ms),
    };
    let _ = store.save_job(&job);
    if let Some(cost) = out.cost_usd {
        let _ = store.record_ledger_spend(&job, cost);
    }
    Some((generation_id, asset))
}

fn resolve_candidates_for_caps<S: ModelRoutingStore>(
    resolver: &StorageProviderResolver<S>,
    owner_user_id: u64,
    tenant_id: &str,
    caps: &[&str],
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
) -> Result<Vec<ResolvedProviderRoute>, String> {
    let mut last_err = None;
    for cap in caps {
        match resolver.resolve_media_candidates(
            owner_user_id,
            tenant_id,
            cap,
            requested_model,
            preferred_provider,
        ) {
            Ok(cands) if !cands.is_empty() => return Ok(cands),
            Ok(_) => {}
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        format!(
            "no provider configured for owner supporting capability '{}'",
            caps.first().copied().unwrap_or("media")
        )
    }))
}

fn generate_single_modality_sync<S: ModelRoutingStore>(
    resolver: &StorageProviderResolver<S>,
    data_dir: &Path,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    tool_name: &str,
    modality: MediaModality,
    caps: &[&str],
    max_download_bytes: usize,
    args: &Value,
) -> Result<Value, String> {
    let requested_model = args
        .get("model_id")
        .or_else(|| args.get("model"))
        .and_then(Value::as_str);
    let preferred_provider = args
        .get("provider_id")
        .or_else(|| args.get("creator_id"))
        .and_then(Value::as_str);

    let candidates = resolve_candidates_for_caps(
        resolver,
        owner_user_id,
        tenant_id,
        caps,
        requested_model,
        preferred_provider,
    )?;
    generate_single_modality_with_candidates(
        &candidates,
        data_dir,
        web_cfg,
        owner_user_id,
        tenant_id,
        tool_name,
        modality,
        max_download_bytes,
        args,
    )
}

fn generate_single_modality_with_candidates(
    candidates: &[ResolvedProviderRoute],
    data_dir: &Path,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    tool_name: &str,
    modality: MediaModality,
    max_download_bytes: usize,
    args: &Value,
) -> Result<Value, String> {
    let prompt = args
        .get("prompt")
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{tool_name} requires a non-empty 'prompt'"))?;

    let conversation_id = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut ref_uris = Vec::new();
    if let Some(refs) = args.get("reference_images").and_then(Value::as_array) {
        for r in refs {
            if let Some(raw) = r.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                ref_uris.push(resolve_media_input_uri(raw)?);
            }
        }
    }
    let first_frame_uri = match args
        .get("first_frame_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(resolve_media_input_uri(raw)?),
        None => None,
    };
    let last_frame_uri = match args
        .get("last_frame_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(resolve_media_input_uri(raw)?),
        None => None,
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
    if tool_name == "generate_audio_stem" && !params.contains_key("instrumental") {
        params.insert("instrumental".into(), Value::Bool(true));
    }

    let inputs = ResolvedMediaInputs {
        reference_image_uris: ref_uris,
        first_frame_uri: first_frame_uri.clone(),
        last_frame_uri,
        ..Default::default()
    };
    let out = execute_with_candidate_overflow(
        web_cfg,
        candidates,
        modality,
        prompt,
        &params,
        &inputs,
        max_download_bytes,
    )?;

    let persisted = persist_settled_engine_job(
        data_dir,
        owner_user_id,
        tenant_id,
        conversation_id,
        modality,
        prompt,
        params,
        &out,
    );

    let out_path_str = if let Some(raw) = args
        .get("output_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let out_path = PathBuf::from(raw);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create output dir for {tool_name}: {e}"))?;
        }
        std::fs::write(&out_path, &out.bytes)
            .map_err(|e| format!("failed to write {tool_name} output: {e}"))?;
        Some(out_path.to_string_lossy().into_owned())
    } else {
        None
    };

    let mut receipt = Map::new();
    receipt.insert("ok".into(), Value::Bool(true));
    receipt.insert("modality".into(), json!(modality.as_str()));
    receipt.insert("provider".into(), json!(out.route.provider_id));
    receipt.insert("model".into(), json!(out.route.logical_model_id));
    receipt.insert("wire_model".into(), json!(out.route.wire_model_id));
    receipt.insert("bytes".into(), json!(out.bytes.len()));
    receipt.insert("mime".into(), json!(out.mime));
    receipt.insert("prompt".into(), json!(prompt));
    receipt.insert("request_id".into(), json!(out.task_id));
    if let Some(p) = out_path_str {
        receipt.insert("output_path".into(), json!(p));
    }
    if let Some(d) = out.duration_s {
        receipt.insert("duration_s".into(), json!(d));
    }
    if let Some(c) = out.cost_usd {
        receipt.insert("cost_usd".into(), json!(c));
    }
    if let Some((gen_id, asset)) = persisted {
        receipt.insert("generation_id".into(), json!(gen_id));
        receipt.insert("asset_id".into(), json!(asset.asset_id));
        receipt.insert("asset_url".into(), json!(asset.asset_url));
    }
    if modality == MediaModality::Video {
        receipt.insert(
            "mode".into(),
            json!(if first_frame_uri.is_some() {
                "i2v"
            } else {
                "t2v"
            }),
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

fn blank_speech_segment_error(idx: usize) -> String {
    media_not_delivered_error(format!(
        "generate_speech segment {} has empty text; refusing before send",
        idx + 1
    ))
}

fn speech_input_required_error() -> String {
    media_not_delivered_error("generate_speech requires non-empty 'text' or 'segments'")
}

/// Whole-batch speech input precheck. Every request shape must be non-empty
/// (including empty `segments: []`, missing text, and whitespace-only scalar
/// input) before candidate or OAuth resolution, any provider request, output
/// write, or job creation.
fn precheck_speech_request(args: &Value) -> Result<(), String> {
    if let Some(arr) = args.get("segments").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err(speech_input_required_error());
        }
        for (idx, item) in arr.iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.get("input"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Err(blank_speech_segment_error(idx));
            }
        }
        return Ok(());
    }
    let scalar = args
        .get("text")
        .or_else(|| args.get("prompt"))
        .or_else(|| args.get("input"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if scalar.is_empty() {
        return Err(speech_input_required_error());
    }
    Ok(())
}

fn generate_speech_sync<S: ModelRoutingStore>(
    resolver: &StorageProviderResolver<S>,
    data_dir: &Path,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    precheck_speech_request(args)?;
    let requested_model = args
        .get("model_id")
        .or_else(|| args.get("model"))
        .and_then(Value::as_str);
    let preferred_provider = args
        .get("provider_id")
        .or_else(|| args.get("creator_id"))
        .and_then(Value::as_str);

    let candidates = resolve_candidates_for_caps(
        resolver,
        owner_user_id,
        tenant_id,
        &["tts", "audio_speech", "speech"],
        requested_model,
        preferred_provider,
    )
    .map_err(|_| {
        "no TTS / speech provider configured for owner (configure a model with capability 'tts' in ToFu Settings)".to_owned()
    })?;
    generate_speech_with_candidates(
        &candidates,
        data_dir,
        web_cfg,
        owner_user_id,
        tenant_id,
        args,
    )
}

fn generate_speech_with_candidates(
    candidates: &[ResolvedProviderRoute],
    data_dir: &Path,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    precheck_speech_request(args)?;
    let Some(primary) = candidates.first() else {
        return Err(media_not_delivered_error(
            "no TTS / speech provider candidates available",
        ));
    };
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

    let mut seg_reqs: Vec<SegReq> = Vec::new();
    if let Some(arr) = args.get("segments").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.get("input"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Err(blank_speech_segment_error(idx));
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
        return Err(speech_input_required_error());
    }

    let out_str = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "generate_speech requires 'output_path'".to_string())?;
    let out_path = PathBuf::from(out_str);
    let out_dir = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let cache_dir = out_dir.join(".tts_cache");
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;

    let mut stitched_inputs: Vec<NarrationSegmentInput> = Vec::with_capacity(seg_reqs.len());
    let mut cache_hits = 0usize;
    let mut last_out: Option<UnifiedAttemptOutput> = None;
    let mut last_persisted: Option<(String, MediaAsset)> = None;
    let empty_inputs = ResolvedMediaInputs::default();

    for seg in &seg_reqs {
        let mut h = Sha256::new();
        h.update(primary.provider_id.as_bytes());
        h.update(b"\0");
        h.update(primary.wire_model_id.as_bytes());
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
        let seg_path = if cached_wav.is_file() {
            cache_hits += 1;
            cached_wav
        } else if cached_mp3.is_file() {
            cache_hits += 1;
            cached_mp3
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
            let out = execute_with_candidate_overflow(
                web_cfg,
                candidates,
                MediaModality::Speech,
                &seg.text,
                &params,
                &empty_inputs,
                AUDIO_RESPONSE_BYTES,
            )?;
            let persisted = persist_settled_engine_job(
                data_dir,
                owner_user_id,
                tenant_id,
                conversation_id.clone(),
                MediaModality::Speech,
                &seg.text,
                params,
                &out,
            );
            let (_, ext_with_dot) =
                sniff_media_mime_ext(&out.bytes, MediaModality::Speech, Some(&out.mime));
            let ext = ext_with_dot.trim_start_matches('.');
            let target = cache_dir.join(format!("{key}.{ext}"));
            std::fs::write(&target, &out.bytes).map_err(|e| e.to_string())?;
            last_out = Some(out);
            last_persisted = persisted;
            target
        };

        stitched_inputs.push(NarrationSegmentInput {
            id: seg.id.clone(),
            text: seg.text.clone(),
            audio_path: seg_path,
            pause_after_s: seg.pause_after_s,
        });
    }

    let srt_path = args
        .get("srt_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("srt"));
    let vtt_path = args
        .get("vtt_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("vtt"));
    let ffmpeg = resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg");

    let mut receipt = stitch_narration_segments(
        &stitched_inputs,
        &out_path,
        Some(&srt_path),
        Some(&vtt_path),
        ffmpeg.as_deref(),
    )
    .map_err(|e| format!("failed to stitch synthesized narration segments: {e}"))?;

    let used_route = last_out.as_ref().map(|o| &o.route).unwrap_or(primary);
    if let Some(obj) = receipt.as_object_mut() {
        obj.insert("provider".into(), json!(used_route.provider_id));
        obj.insert("model".into(), json!(used_route.wire_model_id));
        obj.insert(
            "voice".into(),
            json!(if default_voice.is_empty() {
                "default"
            } else {
                default_voice
            }),
        );
        obj.insert("cache_hits".into(), json!(cache_hits));
        obj.insert(
            "request_id".into(),
            json!(last_out.as_ref().and_then(|o| o.task_id.clone())),
        );
        if let Some((gen_id, asset)) = last_persisted {
            obj.insert("generation_id".into(), json!(gen_id));
            obj.insert("asset_id".into(), json!(asset.asset_id));
            obj.insert("asset_url".into(), json!(asset.asset_url));
        }
    }
    Ok(receipt)
}

/// Build an owner-scoped `MediaGenTool` backed directly by `StorageProviderResolver`,
/// the unified `28.0` `tofu-media-studio` adapter engine, `GenerationStore`, and
/// `web::http_fetch` for `tofu-engine serve`.
pub fn build_storage_media_provider(
    client: Arc<StorageV2Client>,
    config_dir: PathBuf,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
    tenant_id: String,
    web_cfg: WebToolConfig,
) -> Arc<MediaGenTool> {
    let data_dir = data_dir_from_config_dir(&config_dir);
    Arc::new(move |tool_name, owner_user_id, args| {
        let mut resolver =
            StorageProviderResolver::for_storage_client(Arc::clone(&client), config_dir.clone());
        if let Some(ref mgr) = oauth_manager {
            resolver = resolver.with_oauth_manager(Arc::clone(mgr));
        }
        match tool_name {
            "generate_image" => generate_single_modality_sync(
                &resolver,
                &data_dir,
                &web_cfg,
                owner_user_id,
                &tenant_id,
                "generate_image",
                MediaModality::Image,
                &["image_gen", "image"],
                IMAGE_RESPONSE_BYTES,
                args,
            ),
            "generate_video" => generate_single_modality_sync(
                &resolver,
                &data_dir,
                &web_cfg,
                owner_user_id,
                &tenant_id,
                "generate_video",
                MediaModality::Video,
                &["video_gen", "video"],
                VIDEO_RESPONSE_BYTES,
                args,
            ),
            "generate_music" => generate_single_modality_sync(
                &resolver,
                &data_dir,
                &web_cfg,
                owner_user_id,
                &tenant_id,
                "generate_music",
                MediaModality::Music,
                &["audio_gen", "music"],
                AUDIO_RESPONSE_BYTES,
                args,
            ),
            "generate_audio_stem" => generate_single_modality_sync(
                &resolver,
                &data_dir,
                &web_cfg,
                owner_user_id,
                &tenant_id,
                "generate_audio_stem",
                MediaModality::Music,
                &["audio_gen", "music"],
                AUDIO_RESPONSE_BYTES,
                args,
            ),
            "generate_speech" => generate_speech_sync(
                &resolver,
                &data_dir,
                &web_cfg,
                owner_user_id,
                &tenant_id,
                args,
            ),
            other => Err(format!("unsupported media provider tool '{other}'")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_contracts::generated_media_generation::MediaProviderAdapter;

    #[test]
    fn unified_adapter_detection_and_overflow_status_classification() {
        assert_eq!(
            detect_provider_adapter(
                "https://ark.cn-beijing.volces.com/api/v3",
                "doubao-seedream-5-0",
                "volcengine",
                "bytedance",
            ),
            MediaProviderAdapter::VolcengineArk
        );
        assert_eq!(
            detect_provider_adapter(
                "https://api.minimax.io/v1",
                "MiniMax-Hailuo-02",
                "minimax",
                "minimax",
            ),
            MediaProviderAdapter::Minimax
        );
        assert_eq!(
            detect_provider_adapter(
                "https://generativelanguage.googleapis.com/v1beta",
                "veo-3.1-fast",
                "google",
                "google",
            ),
            MediaProviderAdapter::GoogleGemini
        );
        // HTTP 429 and 5xx are never replays across candidates under one
        // authorization; only 401/402/403 credential/quota failures overflow.
        assert!(!is_overflowable_http_status(429, b"rate limited"));
        assert!(!is_overflowable_http_status(502, b"bad gateway"));
        assert!(!is_overflowable_http_status(503, b"service unavailable"));
        assert!(!is_overflowable_http_status(504, b"gateway timeout"));
        assert!(is_overflowable_http_status(401, b"expired token"));
        assert!(is_overflowable_http_status(402, b"insufficient credits"));
        assert!(is_overflowable_http_status(
            403,
            b"{\"error\":\"quota exceeded\"}"
        ));
        assert!(!is_overflowable_http_status(
            403,
            b"{\"error\":\"safety policy violation\"}"
        ));
        assert!(!is_overflowable_http_status(
            403,
            b"{\"error\":\"insufficient permissions\"}"
        ));
        assert!(!is_overflowable_http_status(
            403,
            b"{\"error\":\"rate limit exceeded\"}"
        ));
        assert!(is_overflowable_http_status(
            403,
            b"{\"error\":\"billing quota exhausted\"}"
        ));
        assert!(!is_overflowable_http_status(400, b"bad request"));
    }

    #[test]
    fn data_dir_resolution_strips_config_suffix() {
        assert_eq!(
            data_dir_from_config_dir(Path::new("/tmp/tofu_data/config")),
            PathBuf::from("/tmp/tofu_data")
        );
        assert_eq!(
            data_dir_from_config_dir(Path::new("/tmp/tofu_data")),
            PathBuf::from("/tmp/tofu_data")
        );
    }

    #[test]
    fn resolve_media_input_uri_treats_http_prefix_without_scheme_as_local_path() {
        assert_eq!(
            resolve_media_input_uri("http://example.com/a.png").unwrap(),
            "http://example.com/a.png"
        );
        assert_eq!(
            resolve_media_input_uri("https://example.com/a.png").unwrap(),
            "https://example.com/a.png"
        );
        assert_eq!(
            resolve_media_input_uri("data:image/png;base64,AA==").unwrap(),
            "data:image/png;base64,AA=="
        );
        assert!(
            resolve_media_input_uri("httpfoo.png").is_err(),
            "httpfoo.png must be resolved as a local path, not treated as an HTTP URL"
        );
        assert!(
            resolve_media_input_uri("httpsbar.png").is_err(),
            "httpsbar.png must be resolved as a local path, not treated as an HTTPS URL"
        );
    }

    #[test]
    fn file_to_data_uri_rejects_symlink_directory_and_oversized_file() {
        let tmp = tempfile::tempdir().unwrap();
        let regular = tmp.path().join("ok.png");
        std::fs::write(&regular, b"\x89PNG\r\n\x1a\n12345678").unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();

        assert!(file_to_data_uri(&regular).unwrap().starts_with("data:"));
        assert!(file_to_data_uri(&dir).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.png");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            let err = file_to_data_uri(&link).expect_err("symlink must be rejected");
            assert!(err.contains("symlink"), "unexpected error: {err}");
        }

        let err =
            file_to_data_uri_with_limit(&regular, 8).expect_err("oversized file must be rejected");
        assert!(err.contains("exceeds"), "unexpected error: {err}");

        let sparse = tmp.path().join("sparse.png");
        let sparse_file = std::fs::File::create(&sparse).unwrap();
        sparse_file
            .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
            .unwrap();
        drop(sparse_file);
        let sparse_err = file_to_data_uri(&sparse)
            .expect_err("file above MAX_MEDIA_ASSET_BYTES must be rejected");
        assert!(
            sparse_err.contains("exceeds"),
            "unexpected sparse error: {sparse_err}"
        );
    }

    const NOT_DELIVERED_PREFIX: &str = "media_provider_not_delivered:";
    const DELIVERY_UNKNOWN_PREFIX: &str = "delivery_unknown:";

    fn test_web_cfg() -> WebToolConfig {
        WebToolConfig {
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            max_body_bytes: 8 * 1024 * 1024,
            ..WebToolConfig::default()
        }
    }

    fn image_test_route(provider_id: &str, base_url: &str) -> ResolvedProviderRoute {
        crate::engine::provider_routing::test_resolved_media_route(
            provider_id,
            base_url,
            "google",
            "gemini-3.1-flash-image-preview",
            "gemini-3.1-flash-image-preview",
        )
    }

    fn speech_test_route(provider_id: &str, base_url: &str) -> ResolvedProviderRoute {
        crate::engine::provider_routing::test_resolved_media_route(
            provider_id,
            base_url,
            "google",
            "gemini-2.5-flash-preview-tts",
            "gemini-2.5-flash-preview-tts",
        )
    }

    fn openrouter_test_route(provider_id: &str, base_url: &str) -> ResolvedProviderRoute {
        crate::engine::provider_routing::test_resolved_media_route(
            provider_id,
            base_url,
            "openrouter",
            "google/lyria-3-clip-preview",
            "google/lyria-3-clip-preview",
        )
    }

    fn openrouter_sse_response(cost_usd: f64) -> Vec<u8> {
        let audio = STANDARD.encode(b"ID3\x03\x00\x00\x00\x00\x00\x00");
        format!(
            "data: {{\"id\":\"or-req-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{audio}\"}}}}}}],\"usage\":{{\"cost\":{cost_usd}}}}}\n\ndata: [DONE]\n\n"
        )
        .into_bytes()
    }

    fn sample_png_b64() -> String {
        STANDARD.encode([
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00,
            0x00,
        ])
    }

    fn gemini_png_response() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "candidates": [{
                "content": {
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": sample_png_b64()}}]
                }
            }]
        }))
        .unwrap()
    }

    fn gemini_speech_response() -> Vec<u8> {
        let pcm: Vec<u8> = (0..4800u32).map(|i| (i % 251) as u8).collect();
        let data = STANDARD.encode(&pcm);
        serde_json::to_vec(&json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "inlineData": {
                            "mimeType": "audio/L16;codec=pcm;rate=24000",
                            "data": data
                        }
                    }]
                }
            }]
        }))
        .unwrap()
    }

    fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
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
        let head_end = header_end?;
        if raw.len() < head_end + content_len {
            return None;
        }
        Some((String::from_utf8_lossy(&raw[..head_end]).into_owned(), raw))
    }

    fn spawn_mock_http_server(
        handler: impl Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let hits = Arc::clone(&hits_srv);
                let handler = Arc::clone(&handler);
                thread::spawn(move || {
                    let Some((head, _raw)) = read_http_request(&mut stream) else {
                        return;
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    let first_line = head.lines().next().unwrap_or("POST / HTTP/1.1");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("POST");
                    let path = parts.next().unwrap_or("/");
                    let (status, ct, body) = handler(method, path);
                    let reason = match status {
                        200 => "OK",
                        401 => "Unauthorized",
                        402 => "Payment Required",
                        403 => "Forbidden",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    /// Loopback mock that consumes the complete POST (headers + body), counts
    /// the billable dispatch, then closes without writing a response.
    fn spawn_post_then_eof_mock_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let hits = Arc::clone(&hits_srv);
                thread::spawn(move || {
                    if read_http_request(&mut stream).is_some() {
                        hits.fetch_add(1, Ordering::SeqCst);
                    }
                    drop(stream);
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn spawn_redirect_mock_server(status: u16, location: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let hits = Arc::clone(&hits_srv);
                let location = location.clone();
                thread::spawn(move || {
                    if read_http_request(&mut stream).is_some() {
                        hits.fetch_add(1, Ordering::SeqCst);
                    }
                    let head = format!(
                        "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn owner_ledger_path(data_dir: &Path) -> PathBuf {
        data_dir
            .join("media_generations")
            .join("owner_1")
            .join("ledger.jsonl")
    }

    fn owner_jobs(data_dir: &Path) -> Vec<MediaGenerationJob> {
        GenerationStore::open(data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0
    }

    fn call_image(
        routes: &[ResolvedProviderRoute],
        data_dir: &Path,
        out_path: &Path,
    ) -> Result<Value, String> {
        generate_single_modality_with_candidates(
            routes,
            data_dir,
            &test_web_cfg(),
            1,
            "default",
            "generate_image",
            MediaModality::Image,
            IMAGE_RESPONSE_BYTES,
            &json!({
                "prompt": "single-auth no replay test image",
                "model_id": "gemini-3.1-flash-image-preview",
                "output_path": out_path.to_string_lossy(),
            }),
        )
    }

    fn call_music(
        routes: &[ResolvedProviderRoute],
        data_dir: &Path,
        out_path: &Path,
    ) -> Result<Value, String> {
        generate_single_modality_with_candidates(
            routes,
            data_dir,
            &test_web_cfg(),
            1,
            "default",
            "generate_music",
            MediaModality::Music,
            AUDIO_RESPONSE_BYTES,
            &json!({
                "prompt": "single-auth no replay cost ledger test music",
                "model_id": "google/lyria-3-clip-preview",
                "output_path": out_path.to_string_lossy(),
            }),
        )
    }

    fn ledger_entries(data_dir: &Path) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(owner_ledger_path(data_dir)) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    struct CountingRoutingStore {
        authority_calls: Arc<AtomicUsize>,
    }

    impl ModelRoutingStore for CountingRoutingStore {
        fn get_authority(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
        ) -> Result<Option<Value>, crate::engine::provider_routing::RouteResolveError> {
            self.authority_calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        fn get_secret(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
            _secret_reference: &str,
        ) -> Result<Option<String>, crate::engine::provider_routing::RouteResolveError> {
            Ok(None)
        }
    }

    #[test]
    fn sync_image_http_429_fails_without_fallback_and_writes_no_ledger() {
        let (primary_url, primary_hits) = spawn_mock_http_server(|_, _| {
            (
                429,
                "application/json",
                br#"{"error":{"message":"rate limited"}}"#.to_vec(),
            )
        });
        let (fallback_url, fallback_hits) =
            spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_429");
        let out_path = tmp.path().join("out_429").join("image.png");
        let routes = vec![
            image_test_route("oauth_google_gemini", &primary_url),
            image_test_route("sub_credit_google_gemini", &fallback_url),
        ];
        let err = call_image(&routes, &data_dir, &out_path)
            .expect_err("HTTP 429 must fail without replaying the fallback candidate");
        assert!(
            err.starts_with(NOT_DELIVERED_PREFIX),
            "429 is a provably unbilled rejection: {err}"
        );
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
            !owner_ledger_path(&data_dir).exists(),
            "unknown cost failure must not write a spend ledger entry"
        );
        assert!(!out_path.exists(), "failed 429 must not write output");
    }

    #[test]
    fn sync_image_http_5xx_fails_without_fallback_and_unknown_cost() {
        for status in [500u16, 502, 503, 504] {
            let (primary_url, primary_hits) = spawn_mock_http_server(move |_, _| {
                (
                    status,
                    "application/json",
                    br#"{"error":{"message":"upstream failure"}}"#.to_vec(),
                )
            });
            let (fallback_url, fallback_hits) =
                spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{status}"));
            let out_path = tmp.path().join(format!("out_{status}")).join("image.png");
            let routes = vec![
                image_test_route("oauth_google_gemini", &primary_url),
                image_test_route("sub_credit_google_gemini", &fallback_url),
            ];
            let err = call_image(&routes, &data_dir, &out_path)
                .expect_err("HTTP 5xx must fail without replaying the fallback candidate");
            assert!(
                err.starts_with(DELIVERY_UNKNOWN_PREFIX),
                "HTTP {status} has unknown delivery/billing outcome: {err}"
            );
            assert_eq!(
                primary_hits.load(Ordering::SeqCst),
                1,
                "HTTP {status} primary candidate must be dispatched exactly once"
            );
            assert_eq!(
                fallback_hits.load(Ordering::SeqCst),
                0,
                "single authorized request must NOT send a fallback candidate after HTTP {status}"
            );
            assert!(
                !owner_ledger_path(&data_dir).exists(),
                "HTTP {status} must not fabricate a spend ledger entry"
            );
            assert!(!out_path.exists(), "HTTP {status} must not write output");
        }
    }

    #[test]
    fn sync_image_post_post_eof_fails_without_fallback_and_unknown_cost() {
        let (primary_url, primary_hits) = spawn_post_then_eof_mock_server();
        let (fallback_url, fallback_hits) =
            spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_post_eof");
        let out_path = tmp.path().join("out_post_eof").join("image.png");
        let routes = vec![
            image_test_route("oauth_google_gemini", &primary_url),
            image_test_route("sub_credit_google_gemini", &fallback_url),
        ];
        let err = call_image(&routes, &data_dir, &out_path)
            .expect_err("post-POST EOF must fail without replaying the fallback candidate");
        assert!(
            err.starts_with(DELIVERY_UNKNOWN_PREFIX),
            "post-POST EOF has unknown billing outcome: {err}"
        );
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
            !owner_ledger_path(&data_dir).exists(),
            "ambiguous failure must not write a spend ledger entry"
        );
        assert!(
            !out_path.exists(),
            "failed post-POST EOF must not write output"
        );
    }

    #[test]
    fn sync_image_pre_send_connect_failure_still_overflows_to_fallback_once() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let primary_url = format!("http://{closed_addr}");
        let (fallback_url, fallback_hits) =
            spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_pre_send");
        let out_path = tmp.path().join("out_pre_send").join("image.png");
        let routes = vec![
            image_test_route("oauth_google_gemini", &primary_url),
            image_test_route("sub_credit_google_gemini", &fallback_url),
        ];
        let receipt = call_image(&routes, &data_dir, &out_path)
            .expect("provably pre-send connect failure must still overflow");
        assert_eq!(receipt["provider"], "sub_credit_google_gemini");
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            1,
            "pre-send connect failure must dispatch the companion candidate exactly once"
        );
        assert!(out_path.exists(), "successful fallback must write output");
    }

    #[test]
    fn sync_image_existing_401_402_403_quota_still_overflow_to_fallback() {
        let cases: [(u16, &'static [u8]); 3] = [
            (401, br#"{"error":"expired token"}"#),
            (402, br#"{"error":"insufficient credits"}"#),
            (403, br#"{"error":"quota exceeded"}"#),
        ];
        for (status, body) in cases {
            let (primary_url, primary_hits) =
                spawn_mock_http_server(move |_, _| (status, "application/json", body.to_vec()));
            let (fallback_url, fallback_hits) =
                spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{status}"));
            let out_path = tmp.path().join(format!("out_{status}")).join("image.png");
            let routes = vec![
                image_test_route("oauth_google_gemini", &primary_url),
                image_test_route("sub_credit_google_gemini", &fallback_url),
            ];
            let receipt = call_image(&routes, &data_dir, &out_path)
                .unwrap_or_else(|err| panic!("HTTP {status} must still overflow: {err}"));
            assert_eq!(receipt["provider"], "sub_credit_google_gemini");
            assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
            assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn blank_speech_segments_fail_whole_batch_precheck_before_any_send_or_write() {
        let (base_url, hits) =
            spawn_mock_http_server(|_, _| (200, "application/json", gemini_speech_response()));
        let routes = vec![speech_test_route("oauth_google_gemini", &base_url)];
        for (label, segments) in [
            (
                "blank_second",
                json!([
                    {"id": "s1", "text": "Opening narration."},
                    {"id": "s2", "text": "   \t  "}
                ]),
            ),
            (
                "blank_first",
                json!([
                    {"id": "s1", "text": "\n  "},
                    {"id": "s2", "text": "Second narration."}
                ]),
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let out_dir = tmp.path().join(format!("out_{label}"));
            let speech_out = out_dir.join("narration.wav");
            let hits_before = hits.load(Ordering::SeqCst);
            let err = generate_speech_with_candidates(
                &routes,
                &data_dir,
                &test_web_cfg(),
                1,
                "default",
                &json!({
                    "segments": segments,
                    "output_path": speech_out.to_string_lossy(),
                }),
            )
            .expect_err("blank speech segment must fail before any provider send");
            assert!(
                err.starts_with(NOT_DELIVERED_PREFIX),
                "case {label}: blank segment is a pre-send rejection: {err}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                hits_before,
                "case {label}: blank segment precheck must send ZERO provider requests"
            );
            assert!(
                !out_dir.exists(),
                "case {label}: must not create output directories/files"
            );
            assert!(
                !speech_out.exists(),
                "case {label}: must not write output wav"
            );
            assert!(
                !speech_out.with_extension("srt").exists(),
                "case {label}: must not write srt"
            );
            assert!(
                !speech_out.with_extension("vtt").exists(),
                "case {label}: must not write vtt"
            );
            assert!(
                !owner_ledger_path(&data_dir).exists(),
                "case {label}: blank precheck must not write ledger"
            );
            assert!(
                owner_jobs(&data_dir).is_empty(),
                "case {label}: blank segment precheck must not create a generation job"
            );
        }
    }

    #[test]
    fn sync_music_post_redirect_never_resends_body_or_replays_fallback_and_writes_no_ledger() {
        for status in [301u16, 302, 303, 307, 308] {
            let (hop2_url, hop2_hits) = spawn_mock_http_server(|_, _| {
                (200, "text/event-stream", openrouter_sse_response(0.03))
            });
            let (primary_url, primary_hits) =
                spawn_redirect_mock_server(status, format!("{hop2_url}/redirected"));
            let (fallback_url, fallback_hits) = spawn_mock_http_server(|_, _| {
                (200, "text/event-stream", openrouter_sse_response(0.03))
            });
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{status}"));
            let out_path = tmp.path().join(format!("out_{status}")).join("music.mp3");
            let routes = vec![
                openrouter_test_route("openrouter_media", &primary_url),
                openrouter_test_route("sub_credit_openrouter", &fallback_url),
            ];
            let err = call_music(&routes, &data_dir, &out_path)
                .expect_err("redirected media POST must not be re-sent or replayed");
            assert!(
                err.starts_with(DELIVERY_UNKNOWN_PREFIX),
                "HTTP {status} redirect has unknown delivery outcome: {err}"
            );
            assert_eq!(
                primary_hits.load(Ordering::SeqCst),
                1,
                "HTTP {status} primary POST must be dispatched exactly once"
            );
            assert_eq!(
                hop2_hits.load(Ordering::SeqCst),
                0,
                "HTTP {status} redirect target must receive ZERO second POST requests"
            );
            assert_eq!(
                fallback_hits.load(Ordering::SeqCst),
                0,
                "HTTP {status} redirect must not overflow to the fallback candidate"
            );
            assert!(
                ledger_entries(&data_dir).is_empty(),
                "HTTP {status} redirect must not write a spend ledger entry"
            );
            assert!(
                !out_path.exists(),
                "HTTP {status} redirect must not write output"
            );
        }
        for (label, location) in [
            ("closed_hop2", {
                let closed = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = closed.local_addr().unwrap();
                drop(closed);
                format!("http://{addr}/next")
            }),
            (
                "blocked_ssrf_hop2",
                "http://169.254.169.254/latest/meta-data".to_owned(),
            ),
            ("file_scheme", "file:///etc/passwd".to_owned()),
        ] {
            let (primary_url, primary_hits) = spawn_redirect_mock_server(302, location);
            let (fallback_url, fallback_hits) = spawn_mock_http_server(|_, _| {
                (200, "text/event-stream", openrouter_sse_response(0.03))
            });
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let out_path = tmp.path().join(format!("out_{label}")).join("music.mp3");
            let routes = vec![
                openrouter_test_route("openrouter_media", &primary_url),
                openrouter_test_route("sub_credit_openrouter", &fallback_url),
            ];
            let err = call_music(&routes, &data_dir, &out_path)
                .expect_err("redirected media POST must fail without replay");
            assert!(
                err.starts_with(DELIVERY_UNKNOWN_PREFIX),
                "case {label}: redirect has unknown delivery outcome: {err}"
            );
            assert_eq!(primary_hits.load(Ordering::SeqCst), 1, "case {label}");
            assert_eq!(fallback_hits.load(Ordering::SeqCst), 0, "case {label}");
            assert!(
                ledger_entries(&data_dir).is_empty(),
                "case {label}: redirect must not write ledger"
            );
            assert!(
                !out_path.exists(),
                "case {label}: redirect must not write output"
            );
        }
    }

    #[test]
    fn sync_music_pre_send_fallback_success_writes_one_cost_ledger_entry() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let primary_url = format!("http://{closed_addr}");
        let (fallback_url, fallback_hits) = spawn_mock_http_server(|_, _| {
            (200, "text/event-stream", openrouter_sse_response(0.03))
        });
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data_cost_ledger");
        let out_path = tmp.path().join("out_cost_ledger").join("music.mp3");
        let routes = vec![
            openrouter_test_route("openrouter_media", &primary_url),
            openrouter_test_route("sub_credit_openrouter", &fallback_url),
        ];
        let receipt = call_music(&routes, &data_dir, &out_path)
            .expect("pre-send connect failure must overflow to cost-bearing fallback");
        assert_eq!(receipt["provider"], "sub_credit_openrouter");
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);
        assert_eq!(receipt["cost_usd"].as_f64(), Some(0.03));
        let entries = ledger_entries(&data_dir);
        assert_eq!(
            entries.len(),
            1,
            "successful paid call writes exactly one ledger row"
        );
        assert_eq!(entries[0]["cost_usd"].as_f64(), Some(0.03));
        let jobs = owner_jobs(&data_dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status.as_str(), "ready");
        assert_eq!(jobs[0].actual_cost_usd, Some(0.03));
        assert!(out_path.exists());
    }

    #[test]
    fn sync_music_cost_bearing_failures_never_write_ledger_or_output() {
        for (label, kind, expected_prefix) in [
            ("429", 0u8, MEDIA_NOT_DELIVERED_PREFIX),
            ("503", 1u8, DELIVERY_UNKNOWN_PREFIX),
            ("eof", 2u8, DELIVERY_UNKNOWN_PREFIX),
        ] {
            let (primary_url, primary_hits): (String, Arc<AtomicUsize>) = match kind {
                0 => spawn_mock_http_server(|_, _| {
                    (429, "application/json", b"rate limited".to_vec())
                }),
                1 => spawn_mock_http_server(|_, _| {
                    (503, "application/json", b"service unavailable".to_vec())
                }),
                _ => spawn_post_then_eof_mock_server(),
            };
            let (fallback_url, fallback_hits) = spawn_mock_http_server(|_, _| {
                (200, "text/event-stream", openrouter_sse_response(0.03))
            });
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_fail_{label}"));
            let out_path = tmp
                .path()
                .join(format!("out_fail_{label}"))
                .join("music.mp3");
            let routes = vec![
                openrouter_test_route("openrouter_media", &primary_url),
                openrouter_test_route("sub_credit_openrouter", &fallback_url),
            ];
            let err = call_music(&routes, &data_dir, &out_path)
                .expect_err("cost-bearing fallback must not be replayed after provider failure");
            assert!(
                err.starts_with(expected_prefix),
                "case {label}: unexpected error prefix: {err}"
            );
            assert_eq!(primary_hits.load(Ordering::SeqCst), 1, "case {label}");
            assert_eq!(fallback_hits.load(Ordering::SeqCst), 0, "case {label}");
            assert!(
                ledger_entries(&data_dir).is_empty(),
                "case {label}: failure must not write ledger"
            );
            assert!(
                !out_path.exists(),
                "case {label}: failure must not write output"
            );
            assert!(
                owner_jobs(&data_dir).is_empty(),
                "case {label}: failure must not create a job"
            );
        }
    }

    #[test]
    fn sync_image_403_non_quota_permissions_or_rate_limit_does_not_overflow() {
        for (label, body) in [
            (
                "insufficient_permissions",
                br#"{"error":"insufficient permissions"}"#.as_slice(),
            ),
            (
                "rate_limit",
                br#"{"error":"rate limit exceeded"}"#.as_slice(),
            ),
        ] {
            let (primary_url, primary_hits) =
                spawn_mock_http_server(move |_, _| (403, "application/json", body.to_vec()));
            let (fallback_url, fallback_hits) =
                spawn_mock_http_server(|_, _| (200, "application/json", gemini_png_response()));
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let out_path = tmp.path().join(format!("out_{label}")).join("image.png");
            let routes = vec![
                image_test_route("oauth_google_gemini", &primary_url),
                image_test_route("sub_credit_google_gemini", &fallback_url),
            ];
            let err = call_image(&routes, &data_dir, &out_path)
                .expect_err("403 permission/rate-limit must not overflow");
            assert!(
                err.starts_with(DELIVERY_UNKNOWN_PREFIX),
                "case {label}: {err}"
            );
            assert_eq!(primary_hits.load(Ordering::SeqCst), 1, "case {label}");
            assert_eq!(fallback_hits.load(Ordering::SeqCst), 0, "case {label}");
            assert!(
                ledger_entries(&data_dir).is_empty(),
                "case {label}: must not write ledger"
            );
            assert!(!out_path.exists(), "case {label}: must not write output");
        }
    }

    #[test]
    fn empty_or_blank_speech_input_rejected_before_candidate_or_oauth_resolution() {
        for (label, args) in [
            (
                "empty_segments_array",
                json!({"segments": [], "output_path": "out/empty.wav"}),
            ),
            (
                "empty_segments_without_output_path",
                json!({"segments": []}),
            ),
            ("missing_input", json!({"output_path": "out/missing.wav"})),
            (
                "blank_scalar_text",
                json!({"text": "  \n\t ", "output_path": "out/blank.wav"}),
            ),
            (
                "blank_scalar_prompt",
                json!({"prompt": "\n  ", "output_path": "out/blank_prompt.wav"}),
            ),
            (
                "non_array_segments_and_blank_text",
                json!({"segments": "not-an-array", "text": " ", "output_path": "out/bad.wav"}),
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join(format!("data_{label}"));
            let calls = Arc::new(AtomicUsize::new(0));
            let store = CountingRoutingStore {
                authority_calls: Arc::clone(&calls),
            };
            let resolver = StorageProviderResolver::new(
                store,
                crate::engine::provider_routing::SecretKeySource::Explicit(vec![0x42u8; 32]),
            );
            let err =
                generate_speech_sync(&resolver, &data_dir, &test_web_cfg(), 1, "default", &args)
                    .expect_err("empty/blank speech input must fail before candidate resolution");
            assert!(
                err.starts_with(NOT_DELIVERED_PREFIX),
                "case {label}: empty/blank speech input must be a not-delivered precheck: {err}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "case {label}: candidate/OAuth resolver must NOT be called before speech precheck"
            );
            assert!(
                ledger_entries(&data_dir).is_empty(),
                "case {label}: precheck must not write ledger"
            );
            assert!(
                owner_jobs(&data_dir).is_empty(),
                "case {label}: precheck must not create jobs"
            );
            assert!(
                !data_dir.exists(),
                "case {label}: precheck must not create data directories"
            );
        }
    }
}
