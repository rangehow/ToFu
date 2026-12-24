//! Lightweight signed Cloud Model Catalog Hot-Update (`tofu.model-catalog-bundle/v1`).
//!
//! Decoupled from system binary upgrades: fetches a single Ed25519-signed JSON
//! bundle over Tofu's shared [`http_client::request_bytes`] authority with
//! conditional `ETag`/`If-None-Match` (`304 Not Modified`), verifies fail-closed
//! via [`tofu_core_utils::catalog_bundle`], persists atomically under
//! `<config_dir>/model_catalog_overlay.json`, hot-swaps both
//! `tofu_core_utils::pricing` and `tofu_model_routing::catalog_overlay` in
//! memory with zero restart, idempotently reconciles the owner's
//! `tofu.model-routing/v2` document (never overwriting user switches,
//! credentials, or priorities), and notifies connected frontends via `PushHub`.
//!
//! Endpoints:
//! - `GET` / `HEAD` `/api/v4/model-routing/catalog/status`
//! - `POST` `/api/v4/model-routing/catalog/sync`

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tofu_core_utils::catalog_bundle::{
    compare_catalog_versions, current_app_version, is_persisted_overlay_superseded_by_upgrade,
    load_and_verify_persisted_overlay, load_overlay_meta, load_trusted_catalog_keys,
    persist_overlay_meta_atomic, persist_verified_overlay_atomic, verify_bundle_bytes,
    CatalogBundleError, CatalogOverlayMeta, VerifiedCatalogBundle,
    SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
};
use tofu_core_utils::pricing::{
    active_pricing_overlay_version, effective_pricing_tables, effective_pricing_tables_digest,
    install_pricing_overlay,
};
use tofu_model_routing::auto_discovery::{
    apply_live_discovered_models, backfill_pending_models_from_public_registry,
    build_builtin_catalog_snapshot, reconcile_document_with_builtin_and_curated_scoped,
    BuiltinCatalogSnapshot, CuratedOfferingSpec, PublicModelMetadataIndex, ReconcileScope,
};
use tofu_model_routing::catalog_overlay::{
    active_catalog_overlay, install_catalog_overlay, overlay_skipped_stale,
    reconcile_document_with_catalog_overlay, set_overlay_skipped_stale, CatalogOverlay,
};
use tofu_model_routing::upstream_metadata::extract_upstream_model_metadata;

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use crate::routes::http_client::{
    request_bytes, request_bytes_public_validated_redirects, validate_public_https_fetch_url_async,
};
use crate::routes::oauth_local_tokens::read_local_token;
use crate::routes::providers_ext::{
    builtin_catalog_baseline_version, commit_candidate_document,
    decrypt_credential_secret_from_store, extract_string_headers, load_authority_document,
    merge_header_pairs, provider_templates_doc, DecryptedCredential,
};
use crate::routes::AuthMode;
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_problem_with_code, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;

/// Primary dedicated GitHub floating release tag for data-only hot-updates
/// (marked prerelease so it never hijacks `/releases/latest` from binary app releases).
const DEFAULT_CATALOG_FEED_URL: &str =
    "https://github.com/rangehow/ToFu/releases/download/data-v1/model-catalog-bundle.json";
/// Automatic official organization mirror for the `data-v1` hot-data channel.
const MIRROR_CATALOG_FEED_URL: &str =
    "https://github.com/NiuTrans/ToFu/releases/download/data-v1/model-catalog-bundle.json";
/// Legacy default feed URL retained as an automatic fallback mirror.
const LEGACY_DEFAULT_CATALOG_FEED_URL: &str =
    "https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json";
const CATALOG_FETCH_TIMEOUT_SECS: u64 = 20;
const MAX_CATALOG_BUNDLE_BYTES: usize = 8 * 1024 * 1024;
const DETACHED_SIG_MAX_BYTES: usize = 16 * 1024;
/// Daily provider & cloud catalog detection cadence per `docs/MODEL_REGISTRATION.md`.
const DAILY_DISCOVERY_CADENCE_SECS: i64 = 86_400;
const PROVIDER_LIST_TIMEOUT_SECS: u64 = 15;
const MAX_PROVIDER_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_PUBLIC_REGISTRY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MODELS_DEV_URL: &str = "https://models.dev/api.json";
const DEFAULT_OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const AUTO_DISCOVERY_STATE_FILE: &str = "model_auto_discovery_state.json";
const PUBLIC_METADATA_CACHE_FILE: &str = "public_model_metadata_cache.json";

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeedUrlTrust {
    /// Untrusted caller-supplied HTTP request body: strictly public `https://`
    /// only, validated via `validate_public_https_fetch_url_async`.
    HttpBody,
    /// Explicit server-process environment variable (`TOFU_MODEL_CATALOG_URL`):
    /// may point to a local `file://` bundle or a public `https://` URL.
    ServerEnv,
    /// Previously persisted `meta.feed_url` or `TOFU_RELEASES_BASE`: strictly
    /// public `https://` only so a legacy/poisoned metadata file can never
    /// trigger `file://` or SSRF.
    PublicHttps,
}

fn validate_feed_url_syntax(raw: &str, allow_file: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("feed_url must not be empty".to_owned());
    }
    if let Some(path) = trimmed.strip_prefix("file://") {
        if !allow_file {
            return Err(
                "file:// feed_url is only permitted via server environment TOFU_MODEL_CATALOG_URL"
                    .to_owned(),
            );
        }
        if path.trim().is_empty() {
            return Err("file:// feed_url must name a file path".to_owned());
        }
        return Ok(trimmed.to_owned());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid feed_url: {e}"))?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "unsupported feed_url scheme {:?} (only https:// is allowed)",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("feed_url must not contain credentials".to_owned());
    }
    Ok(trimmed.to_owned())
}

async fn validate_feed_url_async(raw: &str, trust: FeedUrlTrust) -> Result<String, String> {
    let allow_file = matches!(trust, FeedUrlTrust::ServerEnv);
    let normalized = validate_feed_url_syntax(raw, allow_file)?;
    if normalized.starts_with("file://") {
        return Ok(normalized);
    }
    validate_public_https_fetch_url_async(&normalized, None).await?;
    Ok(normalized)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeedUrlOrigin {
    /// Explicitly passed in the HTTP request body (`feed_url`).
    ExplicitRequest,
    /// Explicitly configured via server environment (`TOFU_MODEL_CATALOG_URL` or `TOFU_RELEASES_BASE`).
    ExplicitEnv,
    /// Previously persisted custom feed URL in `meta.feed_url` (distinct from `DEFAULT_CATALOG_FEED_URL`).
    PersistedCustom,
    /// Unconfigured built-in default GitHub release feed URL (`DEFAULT_CATALOG_FEED_URL`).
    UnconfiguredDefault,
}

impl FeedUrlOrigin {
    fn is_explicit(self) -> bool {
        !matches!(self, Self::UnconfiguredDefault)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FetchError {
    HttpStatus(u16),
    Transport(String),
}

impl FetchError {
    fn is_not_found(&self) -> bool {
        matches!(self, Self::HttpStatus(404))
    }

    fn message(&self) -> String {
        match self {
            Self::HttpStatus(code) => format!("catalog feed returned HTTP {code}"),
            Self::Transport(detail) => detail.clone(),
        }
    }
}

const LEGACY_UNCONFIGURED_404_ERROR: &str = "catalog feed returned HTTP 404";

fn is_stale_unconfigured_default_404(last_error: Option<&str>, origin: FeedUrlOrigin) -> bool {
    !origin.is_explicit()
        && last_error
            .map(str::trim)
            .is_some_and(|msg| msg == LEGACY_UNCONFIGURED_404_ERROR)
}

fn format_explicit_feed_error(feed_url: &str, origin: FeedUrlOrigin, err: &FetchError) -> String {
    if matches!(origin, FeedUrlOrigin::ExplicitRequest) && err.is_not_found() {
        if let Ok(parsed) = url::Url::parse(feed_url) {
            if let Some(host) = parsed.host_str() {
                return format!("custom catalog feed ({host}) returned HTTP 404");
            }
        }
        return "custom catalog feed returned HTTP 404".to_owned();
    }
    err.message()
}

fn is_builtin_default_feed_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed == DEFAULT_CATALOG_FEED_URL
        || trimmed == MIRROR_CATALOG_FEED_URL
        || trimmed == LEGACY_DEFAULT_CATALOG_FEED_URL
}

fn default_unconfigured_feed_mirrors() -> Vec<String> {
    let mut mirrors = Vec::new();
    if let Some(cdn) = env_non_empty("TOFU_CDN_BASE_URL") {
        let candidate = format!(
            "{}/data-v1/model-catalog-bundle.json",
            cdn.trim_end_matches('/')
        );
        if let Ok(valid) = validate_feed_url_syntax(&candidate, false) {
            mirrors.push(valid);
        }
    }
    mirrors.push(DEFAULT_CATALOG_FEED_URL.to_owned());
    mirrors.push(MIRROR_CATALOG_FEED_URL.to_owned());
    mirrors.push(LEGACY_DEFAULT_CATALOG_FEED_URL.to_owned());
    mirrors
}

fn resolve_status_feed(meta: &CatalogOverlayMeta) -> (Option<String>, FeedUrlOrigin, Vec<String>) {
    if let Some(env_raw) = env_non_empty("TOFU_MODEL_CATALOG_URL") {
        let valid_list: Vec<String> = env_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| validate_feed_url_syntax(s, true).ok())
            .collect();
        if let Some(first) = valid_list.first().cloned() {
            return (Some(first), FeedUrlOrigin::ExplicitEnv, valid_list);
        }
    }
    if let Some(saved) = meta
        .feed_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(valid) = validate_feed_url_syntax(saved, false) {
            if !is_builtin_default_feed_url(&valid) {
                return (
                    Some(valid.clone()),
                    FeedUrlOrigin::PersistedCustom,
                    vec![valid],
                );
            }
        }
    }
    if let Some(base) = env_non_empty("TOFU_RELEASES_BASE") {
        let base_trimmed = base.trim_end_matches('/');
        let candidates = [
            format!("{base_trimmed}/data-v1/model-catalog-bundle.json"),
            format!("{base_trimmed}/latest/download/model-catalog-bundle.json"),
        ];
        let valid_list: Vec<String> = candidates
            .into_iter()
            .filter_map(|c| validate_feed_url_syntax(&c, false).ok())
            .collect();
        if let Some(first) = valid_list.first().cloned() {
            return (Some(first), FeedUrlOrigin::ExplicitEnv, valid_list);
        }
    }
    let mirrors = default_unconfigured_feed_mirrors();
    (
        mirrors.first().cloned(),
        FeedUrlOrigin::UnconfiguredDefault,
        mirrors,
    )
}

async fn resolve_feed_mirrors_for_sync(
    explicit: Option<&str>,
    meta: &CatalogOverlayMeta,
) -> Result<(Vec<String>, bool, FeedUrlOrigin), String> {
    if let Some(url) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_feed_url_async(url, FeedUrlTrust::HttpBody).await?;
        return Ok((vec![validated], true, FeedUrlOrigin::ExplicitRequest));
    }
    if let Some(env_raw) = env_non_empty("TOFU_MODEL_CATALOG_URL") {
        let mut urls = Vec::new();
        let mut persistable = true;
        for part in env_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let validated = validate_feed_url_async(part, FeedUrlTrust::ServerEnv).await?;
            if validated.starts_with("file://") {
                persistable = false;
            }
            urls.push(validated);
        }
        if !urls.is_empty() {
            return Ok((urls, persistable, FeedUrlOrigin::ExplicitEnv));
        }
    }
    if let Some(saved) = meta
        .feed_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_builtin_default_feed_url(saved) {
            if let Ok(valid) = validate_feed_url_async(saved, FeedUrlTrust::PublicHttps).await {
                return Ok((vec![valid], true, FeedUrlOrigin::PersistedCustom));
            }
        }
    }
    if let Some(base) = env_non_empty("TOFU_RELEASES_BASE") {
        let base_trimmed = base.trim_end_matches('/');
        let mut urls = Vec::new();
        for suffix in [
            "data-v1/model-catalog-bundle.json",
            "latest/download/model-catalog-bundle.json",
        ] {
            let candidate = format!("{base_trimmed}/{suffix}");
            let validated = validate_feed_url_async(&candidate, FeedUrlTrust::PublicHttps).await?;
            urls.push(validated);
        }
        return Ok((urls, true, FeedUrlOrigin::ExplicitEnv));
    }
    let mut mirrors = Vec::new();
    if let Some(cdn) = env_non_empty("TOFU_CDN_BASE_URL") {
        let candidate = format!(
            "{}/data-v1/model-catalog-bundle.json",
            cdn.trim_end_matches('/')
        );
        if let Ok(valid) = validate_feed_url_async(&candidate, FeedUrlTrust::PublicHttps).await {
            mirrors.push(valid);
        }
    }
    mirrors.push(DEFAULT_CATALOG_FEED_URL.to_owned());
    mirrors.push(MIRROR_CATALOG_FEED_URL.to_owned());
    mirrors.push(LEGACY_DEFAULT_CATALOG_FEED_URL.to_owned());
    Ok((mirrors, true, FeedUrlOrigin::UnconfiguredDefault))
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    url.strip_prefix("file://").map(PathBuf::from)
}

fn apply_verified_bundle_to_memory(
    verified: &VerifiedCatalogBundle,
) -> Result<Arc<CatalogOverlay>, String> {
    let overlay = install_catalog_overlay(
        &verified.raw_value,
        &verified.catalog_version,
        &verified.published_at,
        &verified.verified_key_id,
    )
    .map_err(|e| e.message)?;
    if let Some(pricing_tables) = verified.raw_value.get("pricing_tables") {
        install_pricing_overlay(&verified.catalog_version, pricing_tables);
    }
    Ok(overlay)
}

/// Fail-closed startup loader: if `<config_dir>/model_catalog_overlay.json`
/// exists, verify its Ed25519 signature against the trusted key ring, check
/// binary-upgrade anti-rollback so an upgraded Tofu binary never downgrades to
/// an older cached overlay, and hot-install both pricing and routing overlays
/// into memory. On missing file, stale overlay, or verification failure, safely
/// keeps the built-in catalog.
pub fn bootstrap_persisted_catalog_overlay(config_dir: &Path) -> bool {
    bootstrap_persisted_catalog_overlay_with_versions(
        config_dir,
        current_app_version(),
        builtin_catalog_baseline_version(),
    )
}

pub(crate) fn bootstrap_persisted_catalog_overlay_with_versions(
    config_dir: &Path,
    current_app: &str,
    builtin_catalog_version: &str,
) -> bool {
    let trusted = match load_trusted_catalog_keys(None) {
        Ok(keys) => keys,
        Err(err) => {
            eprintln!("[catalog-sync] failed to load trusted catalog public keys: {err}");
            return false;
        }
    };
    match load_and_verify_persisted_overlay(config_dir, &trusted) {
        Ok(Some((verified, meta))) => {
            if is_persisted_overlay_superseded_by_upgrade(
                &meta,
                &verified.catalog_version,
                current_app,
                builtin_catalog_version,
            ) {
                set_overlay_skipped_stale(true);
                eprintln!(
                    "[catalog-sync] skipping stale persisted overlay {} (installed on app {:?}); built-in {} on app {} is newer",
                    verified.catalog_version,
                    meta.installed_on_app_version,
                    builtin_catalog_version,
                    current_app,
                );
                return false;
            }
            match apply_verified_bundle_to_memory(&verified) {
                Ok(_) => true,
                Err(err) => {
                    eprintln!(
                        "[catalog-sync] persisted overlay {} failed activation: {err}",
                        verified.catalog_version
                    );
                    false
                }
            }
        }
        Ok(None) => false,
        Err(err) => {
            eprintln!(
                "[catalog-sync] persisted catalog overlay rejected (falling back to builtin): {err}"
            );
            false
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct AutoDiscoverySummary {
    #[serde(default)]
    pub(crate) discovered_models: usize,
    #[serde(default)]
    pub(crate) upgraded_models: usize,
    #[serde(default)]
    pub(crate) confirmed_offerings: usize,
    #[serde(default)]
    pub(crate) surfaced_curated_offerings: usize,
    #[serde(default)]
    pub(crate) providers_scanned: usize,
    #[serde(default)]
    pub(crate) providers_failed: usize,
    #[serde(default)]
    pub(crate) catalog_version: Option<String>,
    #[serde(default)]
    pub(crate) ran_at: Option<i64>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AutoDiscoveryOwnerState {
    #[serde(default = "default_true")]
    pub(crate) auto_discovery_enabled: bool,
    #[serde(default)]
    pub(crate) last_reconciled_digest: Option<String>,
    #[serde(default)]
    pub(crate) last_auto_sync_at: Option<i64>,
    #[serde(default)]
    pub(crate) last_live_discovery_at: Option<i64>,
    #[serde(default)]
    pub(crate) last_summary: AutoDiscoverySummary,
}

impl Default for AutoDiscoveryOwnerState {
    fn default() -> Self {
        Self {
            auto_discovery_enabled: true,
            last_reconciled_digest: None,
            last_auto_sync_at: None,
            last_live_discovery_at: None,
            last_summary: AutoDiscoverySummary::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AutoDiscoveryStateFile {
    #[serde(default)]
    owners: BTreeMap<String, AutoDiscoveryOwnerState>,
}

fn owner_state_key(owner: i64, tenant_id: &str) -> String {
    if tenant_id.is_empty() {
        owner.to_string()
    } else {
        format!("{tenant_id}:{owner}")
    }
}

fn write_json_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    tofu_bytes_util::fs_safe::write_file_atomic(path, bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn load_auto_discovery_state(
    config_dir: &Path,
    owner: i64,
    tenant_id: &str,
) -> AutoDiscoveryOwnerState {
    let path = config_dir.join(AUTO_DISCOVERY_STATE_FILE);
    let Ok(bytes) = read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES) else {
        return AutoDiscoveryOwnerState::default();
    };
    let Ok(parsed) = serde_json::from_slice::<AutoDiscoveryStateFile>(&bytes) else {
        return AutoDiscoveryOwnerState::default();
    };
    parsed
        .owners
        .get(&owner_state_key(owner, tenant_id))
        .cloned()
        .unwrap_or_default()
}

#[cfg(not(test))]
pub(crate) fn is_owner_auto_discovery_enabled(
    config_dir: &Path,
    owner: i64,
    tenant_id: &str,
) -> bool {
    load_auto_discovery_state(config_dir, owner, tenant_id).auto_discovery_enabled
}

fn update_auto_discovery_state(
    config_dir: &Path,
    owner: i64,
    tenant_id: &str,
    mutate: impl FnOnce(&mut AutoDiscoveryOwnerState),
) -> AutoDiscoveryOwnerState {
    static FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = FILE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = config_dir.join(AUTO_DISCOVERY_STATE_FILE);
    let mut file: AutoDiscoveryStateFile =
        match read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(BoundedReadError::NotFound) => AutoDiscoveryStateFile::default(),
            Err(_) => return AutoDiscoveryOwnerState::default(),
        };
    let entry = file
        .owners
        .entry(owner_state_key(owner, tenant_id))
        .or_default();
    mutate(entry);
    let snapshot = entry.clone();
    if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
        let _ = write_json_atomic(&path, &bytes);
    }
    snapshot
}

type SnapshotCacheKey = (PathBuf, [u8; 32], Option<String>, Option<String>);

fn snapshot_cache() -> &'static RwLock<Option<(SnapshotCacheKey, Arc<BuiltinCatalogSnapshot>)>> {
    static CACHE: OnceLock<RwLock<Option<(SnapshotCacheKey, Arc<BuiltinCatalogSnapshot>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(None))
}

pub(crate) fn build_active_catalog_snapshot(routes: &NativeRoutes) -> Arc<BuiltinCatalogSnapshot> {
    let active_overlay = active_catalog_overlay();
    let overlay_ver = active_overlay.as_ref().map(|o| o.catalog_version.clone());
    let key: SnapshotCacheKey = (
        routes.project_root(),
        effective_pricing_tables_digest(),
        active_pricing_overlay_version(),
        overlay_ver,
    );
    if let Ok(guard) = snapshot_cache().read() {
        if let Some((cached_key, cached_snap)) = guard.as_ref() {
            if cached_key == &key {
                return Arc::clone(cached_snap);
            }
        }
    }
    let templates = provider_templates_doc()
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let snap = Arc::new(build_builtin_catalog_snapshot(
        &templates,
        &inputs.defaults,
        &inputs.official_pricing_rows,
        &inputs.media_facts,
        active_overlay.as_deref(),
    ));
    if let Ok(mut guard) = snapshot_cache().write() {
        *guard = Some((key, Arc::clone(&snap)));
    }
    snap
}

fn can_use_host_oauth_files_for_owner(routes: &NativeRoutes, owner: i64, tenant_id: &str) -> bool {
    owner == PERSONAL_USER_ID
        && (tenant_id.is_empty() || tenant_id == "1" || tenant_id == "default")
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        )
}

fn host_codex_models_cache_path() -> Option<PathBuf> {
    env_non_empty("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env_non_empty("HOME").map(|h| PathBuf::from(h).join(".codex")))
        .map(|dir| dir.join("models_cache.json"))
}

fn codex_cache_paths_ordered(config_dir: &Path, allow_host_files: bool) -> Vec<PathBuf> {
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
    let app_cache = config_dir.join("oauth").join("codex_models_cache.json");
    if let Ok(meta) = std::fs::metadata(&app_cache) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        candidates.push((mtime, app_cache));
    }
    if allow_host_files {
        if let Some(host_cache) = host_codex_models_cache_path() {
            if let Ok(meta) = std::fs::metadata(&host_cache) {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                candidates.push((mtime, host_cache));
            }
        }
    }
    // Prefer the freshest cache first so newer Codex CLI launches immediately
    // supply authoritative metadata before falling back to older caches.
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    candidates.into_iter().map(|(_, p)| p).collect()
}

fn codex_cache_fingerprint(config_dir: &Path, allow_host_files: bool) -> String {
    let paths = codex_cache_paths_ordered(config_dir, allow_host_files);
    if paths.is_empty() {
        return "none".to_owned();
    }
    paths
        .into_iter()
        .map(|path| match std::fs::metadata(&path) {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                format!("{}:{mtime}", meta.len())
            }
            Err(_) => "none".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// Build curated model specs for `oauth_codex` from the authoritative cached
/// live `codex_models_cache.json` (plus fresher host `~/.codex/models_cache.json`
/// when host OAuth files are allowed for the personal owner).
///
/// The Codex `/models` cache is the provider's declared accessible catalog, so
/// whenever at least one visible model is present it is used exclusively:
/// `tofu_oauth::cloaking::codex_tier_models` is only an offline bootstrap when
/// no cache exists. Models rejected by the Codex ChatGPT-account endpoint
/// (`provider_capabilities::is_codex_chatgpt_account_unsupported_model`, e.g.
/// `gpt-6.3-astra`) are always excluded even if an older cache still lists
/// them — they are callable only through OpenAI API-key routes.
fn load_codex_curated_specs(
    config_dir: &Path,
    plan: &str,
    allow_host_files: bool,
) -> Vec<CuratedOfferingSpec> {
    let mut specs: Vec<CuratedOfferingSpec> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for cache_path in codex_cache_paths_ordered(config_dir, allow_host_files) {
        if let Ok(bytes) = read_regular_nofollow_bounded(&cache_path, MAX_CATALOG_BUNDLE_BYTES) {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(raw_models) = parsed.get("models").and_then(Value::as_array) {
                    for entry in raw_models {
                        if entry.get("supported_in_api").and_then(Value::as_bool) == Some(false)
                            || entry.get("visibility").and_then(Value::as_str) == Some("hide")
                        {
                            continue;
                        }
                        let Some(meta) = extract_upstream_model_metadata(entry) else {
                            continue;
                        };
                        if tofu_model_routing::provider_capabilities::is_codex_chatgpt_account_unsupported_model(
                            &meta.raw_id,
                        ) {
                            continue;
                        }
                        let lower = meta.raw_id.to_ascii_lowercase();
                        if lower.is_empty() || !seen.insert(lower) {
                            continue;
                        }
                        let provenance = meta.provenance().to_owned();
                        specs.push(CuratedOfferingSpec {
                            creator_id: "openai".to_owned(),
                            model_id: meta.raw_id.clone(),
                            wire_model_id: meta.raw_id.clone(),
                            display_name: meta.display_name,
                            capabilities: meta.capabilities,
                            context_window: meta.context_window,
                            max_output_tokens: meta.max_output_tokens,
                            inference_profile: meta.inference_profile,
                            metadata_provenance: Some(provenance),
                        });
                    }
                }
            }
        }
    }

    if !specs.is_empty() {
        return specs;
    }

    for model_id in tofu_oauth::cloaking::codex_tier_models(plan) {
        let lower = model_id.to_ascii_lowercase();
        if seen.insert(lower) {
            specs.push(CuratedOfferingSpec {
                creator_id: "openai".to_owned(),
                model_id: model_id.to_owned(),
                wire_model_id: model_id.to_owned(),
                display_name: None,
                capabilities: vec![
                    "text".to_owned(),
                    "vision".to_owned(),
                    "thinking".to_owned(),
                ],
                context_window: None,
                max_output_tokens: None,
                inference_profile: None,
                metadata_provenance: Some("official_catalog".to_owned()),
            });
        }
    }

    specs
}

fn detect_codex_plan(routes: &NativeRoutes, doc: &Value) -> String {
    if let Some(tok) = read_local_token(routes, "codex") {
        if let Some(plan) = tok
            .get("plan_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return plan.to_owned();
        }
    }
    if let Some(tiers) = doc.get("subscription_tiers").and_then(Value::as_object) {
        if let Some(plan) = tiers
            .get("codex")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return plan.to_owned();
        }
    }
    "pro".to_owned()
}

type ReconcileCacheKey = (PathBuf, i64, String);

fn reconciled_digest_cache() -> &'static RwLock<HashMap<ReconcileCacheKey, (String, String)>> {
    static CACHE: OnceLock<RwLock<HashMap<ReconcileCacheKey, (String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn reconcile_in_flight() -> &'static Mutex<HashSet<ReconcileCacheKey>> {
    static LOCK: OnceLock<Mutex<HashSet<ReconcileCacheKey>>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(not(test))]
fn background_discovery_in_flight() -> &'static Mutex<HashSet<ReconcileCacheKey>> {
    static LOCK: OnceLock<Mutex<HashSet<ReconcileCacheKey>>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(HashSet::new()))
}

fn invalidate_reconcile_cache(config_dir: &Path, owner: i64, tenant_id: &str) {
    if let Ok(mut guard) = reconciled_digest_cache().write() {
        guard.remove(&(config_dir.to_path_buf(), owner, tenant_id.to_owned()));
    }
}

/// Idempotent automatic built-in + active cloud catalog reconciliation invoked
/// on startup/first-load of an owner's `tofu.model-routing/v2` document.
///
/// Fast-paths in O(1) once the owner's document is reconciled for the active
/// catalog digest + Codex cache stamp. Uses `ReconcileScope::Targeted` so
/// synthetic/unrelated documents are never spuriously modified while real
/// owners immediately get `pending_identity` upgrades (`hy4-flash`, `step-5`,
/// `MiniMax-M4`, `glm-5.4`) and newly shipped curated models (`gpt-6.3-astra`,
/// `deepseek-v4.1-flash-1214`).
pub(crate) async fn ensure_owner_builtin_catalog_reconciled(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
) {
    let config_dir = routes.config_dir();
    let allow_host_files = can_use_host_oauth_files_for_owner(routes, owner, tenant_id);
    let snapshot = build_active_catalog_snapshot(routes);
    let codex_stamp = codex_cache_fingerprint(&config_dir, allow_host_files);
    let cache_key = (config_dir.clone(), owner, tenant_id.to_owned());

    if let Ok(guard) = reconciled_digest_cache().read() {
        if let Some((cached_digest, cached_codex)) = guard.get(&cache_key) {
            if cached_digest == &snapshot.digest && cached_codex == &codex_stamp {
                return;
            }
        }
    }

    // Coalesce concurrent requests for the same owner.
    {
        let mut inflight = reconcile_in_flight()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !inflight.insert(cache_key.clone()) {
            return;
        }
    }

    struct InFlightDrop(ReconcileCacheKey);
    impl Drop for InFlightDrop {
        fn drop(&mut self) {
            if let Ok(mut inflight) = reconcile_in_flight().lock() {
                inflight.remove(&self.0);
            }
        }
    }
    let _guard = InFlightDrop(cache_key.clone());

    let dummy_method = Method::GET;
    let dummy_path = "/api/v4/model-routing";
    let Ok((current_rev, current_doc)) = load_authority_document(
        routes,
        &dummy_method,
        dummy_path,
        "auto-reconcile",
        owner,
        tenant_id,
    )
    .await
    else {
        return;
    };
    let has_existing_doc = current_doc
        .as_object()
        .is_some_and(|m| !m.is_empty() && m.get("contract_version").is_some());
    if !has_existing_doc {
        if let Ok(mut guard) = reconciled_digest_cache().write() {
            guard.insert(cache_key, (snapshot.digest.clone(), codex_stamp));
        }
        return;
    }

    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let plan = detect_codex_plan(routes, &current_doc);
    let codex_curated = load_codex_curated_specs(&config_dir, &plan, allow_host_files);
    let mut candidate = current_doc.clone();
    let mut report = match reconcile_document_with_builtin_and_curated_scoped(
        &mut candidate,
        &snapshot,
        &codex_curated,
        &inputs.defaults,
        &inputs.official_pricing_rows,
        &inputs.media_facts,
        &BTreeSet::new(),
        ReconcileScope::Targeted,
    ) {
        Ok(r) => r,
        Err(_) => return,
    };

    // Offline cache-only backfill (zero network): if the owner's local public
    // metadata cache (`models.dev` / OpenRouter) already exists on disk, fill
    // missing reasoning effort ladders / context / pricing onto any remaining
    // `pending_metadata` models and their offerings.
    let cached_public_registry = load_cached_public_metadata_index(&config_dir).await;
    if !cached_public_registry.is_empty()
        && backfill_pending_models_from_public_registry(&mut candidate, &cached_public_registry) > 0
    {
        report.changed = true;
    }

    if report.changed {
        match commit_candidate_document(
            routes,
            &dummy_method,
            dummy_path,
            "auto-reconcile",
            owner,
            tenant_id,
            current_rev,
            &current_doc,
            candidate,
            false,
            false,
        )
        .await
        {
            Ok(_) => {
                routes.notify_model_routing_changed(owner);
                let now = now_seconds() as i64;
                let cat_ver = active_catalog_overlay().map(|o| o.catalog_version.clone());
                update_auto_discovery_state(&config_dir, owner, tenant_id, |st| {
                    st.last_reconciled_digest = Some(snapshot.digest.clone());
                    st.last_summary.upgraded_models = report.upgraded_models;
                    st.last_summary.confirmed_offerings = report.confirmed_offerings;
                    st.last_summary.surfaced_curated_offerings = report.surfaced_curated_offerings;
                    st.last_summary.catalog_version = cat_ver;
                    st.last_summary.ran_at = Some(now);
                });
            }
            Err(err_resp) => {
                use http_body_util::BodyExt;
                let status = err_resp.status();
                let detail = err_resp
                    .into_body()
                    .collect()
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
                    .unwrap_or_default();
                eprintln!(
                    "[auto-reconcile] owner {owner} document commit failed (HTTP {status}): {detail}"
                );
                // Leave cache unmarked so a transient CAS conflict retries cleanly.
                return;
            }
        }
    }

    if let Ok(mut guard) = reconciled_digest_cache().write() {
        guard.insert(cache_key, (snapshot.digest.clone(), codex_stamp));
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PublicRegistryCacheEntry {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    fetched_at: Option<i64>,
    #[serde(default)]
    payload: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PublicRegistryCacheFile {
    #[serde(default)]
    sources: BTreeMap<String, PublicRegistryCacheEntry>,
}

fn public_registry_sources() -> Vec<(String, String, bool)> {
    if let Some(raw) = env_non_empty("TOFU_PUBLIC_MODEL_METADATA_URLS") {
        let mut out = Vec::new();
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let fmt = if trimmed.contains("openrouter") {
                "openrouter"
            } else {
                "models_dev"
            };
            let is_file = trimmed.starts_with("file://");
            out.push((trimmed.to_owned(), fmt.to_owned(), is_file));
        }
        return out;
    }
    vec![
        (
            DEFAULT_MODELS_DEV_URL.to_owned(),
            "models_dev".to_owned(),
            false,
        ),
        (
            DEFAULT_OPENROUTER_MODELS_URL.to_owned(),
            "openrouter".to_owned(),
            false,
        ),
    ]
}

async fn fetch_public_registry_source(
    url: &str,
    allow_file: bool,
    if_none_match: Option<&str>,
) -> Result<FetchOutcome, String> {
    if let Some(path) = file_url_to_path(url) {
        if !allow_file {
            return Err("file:// public registry only permitted via server env".to_owned());
        }
        let read_path = path.clone();
        let bytes = crate::spawn_blocking(move || {
            read_regular_nofollow_bounded(&read_path, MAX_PUBLIC_REGISTRY_BYTES)
        })
        .await
        .map_err(|e| format!("read {}: {e}", path.display()))?
        .map_err(|e| match e {
            BoundedReadError::TooLarge { .. } => {
                format!("{} exceeds public registry byte limit", path.display())
            }
            other => format!("read {}: {other}", path.display()),
        })?;
        let computed_etag = format!("\"sha256:{}\"", sha256_hex(&bytes));
        if let Some(prev) = if_none_match {
            if prev.trim() == computed_etag {
                return Ok(FetchOutcome::NotModified {
                    etag: Some(computed_etag),
                });
            }
        }
        return Ok(FetchOutcome::Updated {
            body: bytes,
            etag: Some(computed_etag),
        });
    }
    validate_public_https_fetch_url_async(url, None).await?;
    let mut req_headers = vec![
        ("Accept".to_owned(), "application/json".to_owned()),
        (
            "User-Agent".to_owned(),
            format!("Tofu/{}", env!("CARGO_PKG_VERSION")),
        ),
    ];
    if let Some(etag) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
        req_headers.push(("If-None-Match".to_owned(), etag.to_owned()));
    }
    let resp = request_bytes_public_validated_redirects(
        "GET",
        url,
        &req_headers,
        None,
        CATALOG_FETCH_TIMEOUT_SECS,
        MAX_PUBLIC_REGISTRY_BYTES,
        true,
        None,
    )
    .await
    .map_err(|e| e.detail)?;
    let resp_etag = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    if resp.status == 304 {
        return Ok(FetchOutcome::NotModified {
            etag: resp_etag.or_else(|| if_none_match.map(str::to_owned)),
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "public metadata registry returned HTTP {}",
            resp.status
        ));
    }
    Ok(FetchOutcome::Updated {
        body: resp.body,
        etag: resp_etag,
    })
}

/// Offline cache-only read of `<config_dir>/public_model_metadata_cache.json`.
/// Performs zero network I/O; used on the startup/read reconciliation fast path
/// to backfill newly parsed reasoning ladders onto existing `pending_metadata`
/// models without blocking requests.
async fn load_cached_public_metadata_index(config_dir: &Path) -> PublicModelMetadataIndex {
    let cache_path = config_dir.join(PUBLIC_METADATA_CACHE_FILE);
    let cache: PublicRegistryCacheFile = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&cache_path, MAX_PUBLIC_REGISTRY_BYTES)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default();
    let mut index = PublicModelMetadataIndex::default();
    for (url, format, _) in public_registry_sources() {
        if let Some(entry) = cache.sources.get(&url) {
            if !entry.payload.is_null() {
                if format == "openrouter" {
                    if let (Some(data_dir), Some(ts)) = (config_dir.parent(), entry.fetched_at) {
                        crate::routes::model_intelligence::sync_openrouter_cache_if_older(
                            data_dir,
                            ts as f64,
                            &entry.payload,
                        );
                    }
                    index.ingest_openrouter_payload(&entry.payload);
                } else {
                    index.ingest_models_dev_payload(&entry.payload);
                }
            }
        }
    }
    index
}

/// Conditional-`ETag` read of public open model metadata registries
/// (`https://models.dev/api.json` & `https://openrouter.ai/api/v1/models`)
/// cached on disk under `<config_dir>/public_model_metadata_cache.json`.
/// Fail-soft on all network errors; strictly provides `upstream_reported`
/// enrichment and never fabricates `official_catalog`.
async fn load_or_refresh_public_metadata_index(
    config_dir: &Path,
    force_refresh: bool,
) -> PublicModelMetadataIndex {
    let cache_path = config_dir.join(PUBLIC_METADATA_CACHE_FILE);
    let read_cache_path = cache_path.clone();
    let mut cache: PublicRegistryCacheFile = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&read_cache_path, MAX_PUBLIC_REGISTRY_BYTES)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default();
    let now = now_seconds() as i64;
    let mut cache_dirty = false;

    for (url, format, allow_file) in public_registry_sources() {
        let existing = cache.sources.get(&url);
        let stale = force_refresh
            || existing.is_none()
            || existing
                .and_then(|e| e.fetched_at)
                .is_none_or(|ts| now - ts >= DAILY_DISCOVERY_CADENCE_SECS);
        if !stale {
            continue;
        }
        let etag = if force_refresh {
            None
        } else {
            existing.and_then(|e| e.etag.as_deref())
        };
        match fetch_public_registry_source(&url, allow_file, etag).await {
            Ok(FetchOutcome::NotModified { etag: new_etag }) => {
                if let Some(entry) = cache.sources.get_mut(&url) {
                    entry.fetched_at = Some(now);
                    if new_etag.is_some() {
                        entry.etag = new_etag;
                    }
                    cache_dirty = true;
                }
            }
            Ok(FetchOutcome::Updated {
                body,
                etag: new_etag,
            }) => {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
                    if format == "openrouter" {
                        if let Some(data_dir) = config_dir.parent() {
                            crate::routes::model_intelligence::write_openrouter_cache_from_raw_payload(
                                data_dir, &parsed,
                            );
                        }
                    }
                    cache.sources.insert(
                        url.clone(),
                        PublicRegistryCacheEntry {
                            etag: new_etag,
                            fetched_at: Some(now),
                            payload: parsed,
                        },
                    );
                    cache_dirty = true;
                }
            }
            Err(_) => {
                // Fail-soft: keep cached copy (if any) without blocking discovery.
            }
        }
    }

    if cache_dirty {
        if let Ok(bytes) = serde_json::to_vec(&cache) {
            let _ = write_json_atomic(&cache_path, &bytes);
        }
    }

    let mut index = PublicModelMetadataIndex::default();
    for (url, format, _) in public_registry_sources() {
        if let Some(entry) = cache.sources.get(&url) {
            if !entry.payload.is_null() {
                if format == "openrouter" {
                    if let (Some(data_dir), Some(ts)) = (config_dir.parent(), entry.fetched_at) {
                        crate::routes::model_intelligence::sync_openrouter_cache_if_older(
                            data_dir,
                            ts as f64,
                            &entry.payload,
                        );
                    }
                    index.ingest_openrouter_payload(&entry.payload);
                } else {
                    index.ingest_models_dev_payload(&entry.payload);
                }
            }
        }
    }
    index
}

struct LiveProviderDiscoveryTarget {
    provider_id: String,
    provider_access_id: String,
    connection_id: String,
    brand: Option<String>,
    base_url: String,
    protocol: String,
    conn_headers: Vec<(String, String)>,
    cred_kind: String,
    secret_reference: String,
}

fn collect_live_discovery_targets(doc: &Value) -> Vec<LiveProviderDiscoveryTarget> {
    let Some(doc_obj) = doc.as_object() else {
        return Vec::new();
    };
    let brand_by_provider: HashMap<&str, Option<&str>> = doc_obj
        .get("providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter_map(|p| {
                    let pid = p.get("provider_id")?.as_str()?;
                    let brand = p.get("brand").and_then(Value::as_str);
                    Some((pid, brand))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    let Some(accesses) = doc_obj.get("provider_accesses").and_then(Value::as_array) else {
        return out;
    };
    for access in accesses.iter().filter_map(Value::as_object) {
        if access.get("enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let provider_id = access
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let access_id = access
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if provider_id.is_empty() || access_id.is_empty() || provider_id.starts_with("local_cli:") {
            continue;
        }

        let mut conns: Vec<&Map<String, Value>> = doc_obj
            .get("connections")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_object)
                    .filter(|c| {
                        c.get("provider_access_id").and_then(Value::as_str)
                            == Some(access_id.as_str())
                            && c.get("enabled").and_then(Value::as_bool) != Some(false)
                            && c.get("protocol").and_then(Value::as_str) != Some("local_cli")
                    })
                    .collect()
            })
            .unwrap_or_default();
        conns.sort_by_key(|c| c.get("priority").and_then(Value::as_i64).unwrap_or(100));
        let Some(primary_conn) = conns.into_iter().find(|c| {
            c.get("base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|raw| url::Url::parse(raw).ok())
                .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
        }) else {
            continue;
        };
        let Some(first_cred) = doc_obj
            .get("credentials")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter().filter_map(Value::as_object).find(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                        && c.get("enabled").and_then(Value::as_bool) == Some(true)
                })
            })
        else {
            continue;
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
        let cred_kind = first_cred
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("api_key")
            .to_owned();
        let secret_reference = first_cred
            .get("secret_reference")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let brand = brand_by_provider
            .get(provider_id.as_str())
            .copied()
            .flatten()
            .map(str::to_owned);

        out.push(LiveProviderDiscoveryTarget {
            provider_id,
            provider_access_id: access_id,
            connection_id,
            brand,
            base_url,
            protocol,
            conn_headers,
            cred_kind,
            secret_reference,
        });
    }
    out
}

async fn fetch_live_provider_models(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    target: &LiveProviderDiscoveryTarget,
    document: Option<&Map<String, Value>>,
    allow_host_files: bool,
) -> Result<Vec<Value>, String> {
    let is_codex = target.provider_id == "oauth_codex"
        || target.base_url.contains("chatgpt.com/backend-api/codex");

    // Resolve credential headers/token cleanly without ever logging secrets.
    let decrypted = if target.secret_reference.is_empty()
        || target.secret_reference.starts_with("oauth_")
        || target.cred_kind == "local_identity"
    {
        DecryptedCredential {
            api_key: String::new(),
            oauth: String::new(),
            extra_headers: Vec::new(),
        }
    } else {
        decrypt_credential_secret_from_store(
            routes.store_arc(),
            routes.config_dir(),
            owner,
            tenant_id.to_owned(),
            target.cred_kind.clone(),
            target.secret_reference.clone(),
        )
        .await
        .unwrap_or(DecryptedCredential {
            api_key: String::new(),
            oauth: String::new(),
            extra_headers: Vec::new(),
        })
    };

    let mut base_headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    let merged_conn = merge_header_pairs(&base_headers, &target.conn_headers);
    let mut req_headers = merge_header_pairs(&merged_conn, &decrypted.extra_headers);
    let mut models_url = format!("{}/models", target.base_url);

    if is_codex {
        // Resolve the real owner-scoped Codex bearer (host `~/.codex/auth.json`
        // for personal owner, or encrypted owner-scoped OAuth vault secret —
        // matching `oauth_live_quota::resolve_codex_bearer`).
        let resolved_oauth = crate::routes::oauth_live_quota::resolve_codex_bearer_for_owner(
            routes,
            owner,
            tenant_id,
            allow_host_files,
            document,
        )
        .await;
        let local_codex = if allow_host_files {
            read_local_token(routes, "codex")
        } else {
            None
        };
        let bearer = if !decrypted.oauth.is_empty() {
            decrypted.oauth.clone()
        } else if !decrypted.api_key.is_empty() {
            decrypted.api_key.clone()
        } else if let Some(ref resolved) = resolved_oauth {
            resolved.access_token.clone()
        } else {
            local_codex
                .as_ref()
                .and_then(|t| t.get("access_token"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        if bearer.is_empty() {
            return Err("codex oauth access token unavailable".to_owned());
        }
        let (client_version, user_agent) =
            tofu_oauth::cloaking::resolve_codex_client_identity_from_env();
        models_url = format!("{}/models?client_version={client_version}", target.base_url);
        req_headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization")
                && !k.eq_ignore_ascii_case("user-agent")
                && !k.eq_ignore_ascii_case("originator")
                && !k.eq_ignore_ascii_case("chatgpt-account-id")
        });
        req_headers.push(("Authorization".to_owned(), format!("Bearer {bearer}")));
        req_headers.push(("User-Agent".to_owned(), user_agent));
        req_headers.push(("originator".to_owned(), "codex_cli_rs".to_owned()));
        let acct = resolved_oauth
            .as_ref()
            .and_then(|r| r.chatgpt_account_id.clone())
            .or_else(|| {
                local_codex
                    .as_ref()
                    .and_then(|t| t.get("account_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        if let Some(acct) = acct {
            req_headers.push(("chatgpt-account-id".to_owned(), acct));
        }
    } else {
        let token = if !decrypted.api_key.is_empty() {
            decrypted.api_key.clone()
        } else if !decrypted.oauth.is_empty() {
            decrypted.oauth.clone()
        } else if target.provider_id == "oauth_claude" {
            read_local_token(routes, "claude")
                .and_then(|t| {
                    t.get("access_token")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        let is_gemini_native = (target.protocol == "gemini"
            || target
                .base_url
                .contains("generativelanguage.googleapis.com"))
            && !target.base_url.ends_with("/openai");
        let is_anthropic =
            target.protocol == "anthropic" || target.protocol == "anthropic_messages";

        if !token.is_empty() {
            if is_anthropic {
                if target.cred_kind == "oauth" {
                    req_headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
                } else if !req_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
                {
                    req_headers.push(("x-api-key".to_owned(), token));
                }
                if !req_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
                {
                    req_headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
                }
            } else if is_gemini_native {
                if !req_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-goog-api-key"))
                {
                    req_headers.push(("x-goog-api-key".to_owned(), token));
                }
            } else if !req_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            {
                req_headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
            }
        }
        base_headers.clear();
    }

    let response = request_bytes(
        "GET",
        &models_url,
        &req_headers,
        None,
        PROVIDER_LIST_TIMEOUT_SECS,
        true,
        MAX_PROVIDER_LIST_BYTES,
    )
    .await
    .map_err(|e| e.detail)?;
    if !(200..300).contains(&response.status) {
        return Err(format!("HTTP {}", response.status));
    }
    let payload: Value =
        serde_json::from_slice(&response.body).map_err(|e| format!("invalid JSON: {e}"))?;

    // Refresh local Codex cache atomically when Codex `/models` succeeds.
    if is_codex && payload.get("models").and_then(Value::as_array).is_some() {
        let cache_path = routes
            .config_dir()
            .join("oauth")
            .join("codex_models_cache.json");
        let _ = write_json_atomic(&cache_path, &response.body);
    }

    let listed = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .cloned()
        .or_else(|| payload.as_array().cloned())
        .unwrap_or_default();
    Ok(listed)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FullAutoDiscoveryOutcome {
    pub(crate) discovered_models: usize,
    pub(crate) upgraded_models: usize,
    pub(crate) confirmed_offerings: usize,
    pub(crate) surfaced_curated_offerings: usize,
    pub(crate) providers_scanned: usize,
    pub(crate) providers_failed: usize,
    pub(crate) changed: bool,
    pub(crate) revision: Option<i64>,
}

/// Run built-in + active cloud catalog reconciliation + live connected provider
/// `/models` discovery + public `models.dev`/OpenRouter fallback enrichment for
/// one owner, committing atomically and broadcasting `model_routing.changed`.
pub(crate) async fn run_full_owner_auto_discovery(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    force_public_registry_refresh: bool,
    scope: ReconcileScope,
    newly_synced_cloud_overlay: Option<&CatalogOverlay>,
) -> FullAutoDiscoveryOutcome {
    let mut outcome = FullAutoDiscoveryOutcome::default();
    let config_dir = routes.config_dir();
    let dummy_method = Method::POST;
    let dummy_path = "/api/v4/model-routing/catalog/sync";

    let Ok((current_rev, current_doc)) = load_authority_document(
        routes,
        &dummy_method,
        dummy_path,
        "auto-discover",
        owner,
        tenant_id,
    )
    .await
    else {
        return outcome;
    };
    let has_existing_doc = current_doc
        .as_object()
        .is_some_and(|m| !m.is_empty() && m.get("contract_version").is_some());
    if !has_existing_doc {
        return outcome;
    }

    let owner_state = load_auto_discovery_state(&config_dir, owner, tenant_id);
    let allow_host_files = can_use_host_oauth_files_for_owner(routes, owner, tenant_id);
    let snapshot = build_active_catalog_snapshot(routes);
    let inputs = crate::routes::model_routing::projection_inputs(routes);
    let plan = detect_codex_plan(routes, &current_doc);
    let codex_curated = load_codex_curated_specs(&config_dir, &plan, allow_host_files);

    let mut candidate = current_doc.clone();
    if let Some(cloud_ov) = newly_synced_cloud_overlay {
        if let Ok(cloud_rec) = reconcile_document_with_catalog_overlay(
            &mut candidate,
            cloud_ov,
            &inputs.defaults,
            &inputs.official_pricing_rows,
            &inputs.media_facts,
            &BTreeSet::new(),
        ) {
            outcome.upgraded_models += cloud_rec.upgraded_models;
            outcome.confirmed_offerings += cloud_rec.confirmed_offerings;
            if cloud_rec.changed {
                outcome.changed = true;
            }
        }
    }
    if let Ok(rec) = reconcile_document_with_builtin_and_curated_scoped(
        &mut candidate,
        &snapshot,
        &codex_curated,
        &inputs.defaults,
        &inputs.official_pricing_rows,
        &inputs.media_facts,
        &BTreeSet::new(),
        scope,
    ) {
        outcome.upgraded_models += rec.upgraded_models;
        outcome.confirmed_offerings += rec.confirmed_offerings;
        outcome.surfaced_curated_offerings += rec.surfaced_curated_offerings;
        if rec.changed {
            outcome.changed = true;
        }
    }

    let targets = collect_live_discovery_targets(&candidate);
    let public_registry =
        load_or_refresh_public_metadata_index(&config_dir, force_public_registry_refresh).await;
    let reg_ref = (!public_registry.is_empty()).then_some(&public_registry);
    if !targets.is_empty() {
        for target in &targets {
            outcome.providers_scanned += 1;
            match fetch_live_provider_models(
                routes,
                owner,
                tenant_id,
                target,
                candidate.as_object(),
                allow_host_files,
            )
            .await
            {
                Ok(rows) if !rows.is_empty() => {
                    if let Ok(disc) = apply_live_discovered_models(
                        &mut candidate,
                        &target.provider_id,
                        &target.provider_access_id,
                        &target.connection_id,
                        target.brand.as_deref(),
                        &rows,
                        &snapshot,
                        reg_ref,
                        owner_state.auto_discovery_enabled,
                    ) {
                        outcome.discovered_models += disc.discovered_new_models;
                        outcome.upgraded_models += disc.upgraded_official;
                        if disc.changed {
                            outcome.changed = true;
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    outcome.providers_failed += 1;
                }
            }
        }
    }
    if let Some(reg) = reg_ref {
        if backfill_pending_models_from_public_registry(&mut candidate, reg) > 0 {
            outcome.changed = true;
        }
    }

    if outcome.changed {
        match commit_candidate_document(
            routes,
            &dummy_method,
            dummy_path,
            "auto-discover",
            owner,
            tenant_id,
            current_rev,
            &current_doc,
            candidate,
            false,
            false,
        )
        .await
        {
            Ok((rev, _)) => {
                outcome.revision = Some(rev);
                routes.notify_model_routing_changed(owner);
            }
            Err(err_resp) => {
                use http_body_util::BodyExt;
                let status = err_resp.status();
                let detail = err_resp
                    .into_body()
                    .collect()
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
                    .unwrap_or_default();
                eprintln!(
                    "[auto-discovery] owner document commit failed (HTTP {status}): {detail}"
                );
                outcome.changed = false;
            }
        }
    }

    let now = now_seconds() as i64;
    let cat_ver = active_catalog_overlay().map(|o| o.catalog_version.clone());
    update_auto_discovery_state(&config_dir, owner, tenant_id, |st| {
        st.last_reconciled_digest = Some(snapshot.digest.clone());
        st.last_live_discovery_at = Some(now);
        st.last_auto_sync_at = Some(now);
        st.last_summary = AutoDiscoverySummary {
            discovered_models: outcome.discovered_models,
            upgraded_models: outcome.upgraded_models,
            confirmed_offerings: outcome.confirmed_offerings,
            surfaced_curated_offerings: outcome.surfaced_curated_offerings,
            providers_scanned: outcome.providers_scanned,
            providers_failed: outcome.providers_failed,
            catalog_version: cat_ver,
            ran_at: Some(now),
        };
    });
    if let Ok(mut guard) = reconciled_digest_cache().write() {
        let codex_stamp = codex_cache_fingerprint(&config_dir, allow_host_files);
        guard.insert(
            (config_dir, owner, tenant_id.to_owned()),
            (snapshot.digest.clone(), codex_stamp),
        );
    }

    // Refresh Artificial Analysis scores when an owner AA key is configured and
    // either the cache is stale/missing, new models were just discovered, or
    // the caller requested a forced refresh. Fail-soft on network errors.
    let force_aa = force_public_registry_refresh || outcome.discovered_models > 0;
    let _ = crate::routes::model_intelligence::refresh_aa_cache_if_needed(
        routes, owner, tenant_id, force_aa,
    )
    .await;

    outcome
}

/// Non-blocking startup & daily background auto-discovery trigger.
///
/// Reuses the existing request-driven lifecycle (zero second polling loop),
/// respects the owner's `auto_discovery_enabled` setting and the daily cadence
/// (`86_400` s), coalesces concurrent triggers via single-flight lock, and
/// fails soft on all network errors.
pub(crate) fn maybe_spawn_background_auto_discovery(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
) {
    #[cfg(test)]
    let _ = (routes, owner, tenant_id);

    #[cfg(not(test))]
    {
        if env_non_empty("TOFU_DISABLE_BACKGROUND_AUTO_DISCOVERY").as_deref() == Some("1") {
            return;
        }
        let config_dir = routes.config_dir();
        let state = load_auto_discovery_state(&config_dir, owner, tenant_id);
        if !state.auto_discovery_enabled {
            return;
        }
        let now = now_seconds() as i64;
        if let Some(last) = state.last_auto_sync_at {
            if now - last < DAILY_DISCOVERY_CADENCE_SECS {
                return;
            }
        }
        let key = (config_dir.clone(), owner, tenant_id.to_owned());
        {
            let mut inflight = background_discovery_in_flight()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(key.clone()) {
                return;
            }
        }

        let bg_routes = routes
            .clone_for_background(routes.store_arc(), routes.data_dir(), None)
            .with_project_root(routes.project_root());
        let tenant = tenant_id.to_owned();
        crate::spawn_task(async move {
            struct BgGuard(ReconcileCacheKey);
            impl Drop for BgGuard {
                fn drop(&mut self) {
                    if let Ok(mut inflight) = background_discovery_in_flight().lock() {
                        inflight.remove(&self.0);
                    }
                }
            }
            let _guard = BgGuard(key);

            // 1. Non-blocking multi-mirror conditional-ETag cloud catalog bundle check (fail-soft).
            let mut newly_synced_overlay = None;
            let existing_meta = load_overlay_meta(&config_dir);
            if let Ok((mirrors, persistable, feed_origin)) =
                resolve_feed_mirrors_for_sync(None, &existing_meta).await
            {
                let (selected_url, fetch_result) = fetch_bundle_from_mirrors_with_etag(
                    &mirrors,
                    &existing_meta,
                    persistable,
                    false,
                )
                .await;
                match fetch_result {
                    Ok(FetchOutcome::Updated { body, etag }) => {
                        if let Ok(trusted) = load_trusted_catalog_keys(None) {
                            let detached = if bundle_has_inline_signature(&body) {
                                None
                            } else {
                                fetch_optional_detached_sig(&selected_url).await
                            };
                            if let Ok(verified) =
                                verify_bundle_bytes(&body, detached.as_deref(), &trusted)
                            {
                                let rollback = active_catalog_overlay().is_some_and(|cur| {
                                    compare_catalog_versions(
                                        &verified.catalog_version,
                                        &cur.catalog_version,
                                    ) == Ordering::Less
                                });
                                if !rollback {
                                    if let Ok(ov) = apply_verified_bundle_to_memory(&verified) {
                                        let meta = CatalogOverlayMeta {
                                            catalog_version: Some(verified.catalog_version.clone()),
                                            published_at: Some(verified.published_at.clone()),
                                            synced_at: Some(now_seconds() as i64),
                                            etag,
                                            feed_url: if persistable {
                                                Some(selected_url.clone())
                                            } else {
                                                existing_meta.feed_url.clone()
                                            },
                                            active_feed_url: Some(selected_url),
                                            installed_on_app_version: Some(
                                                current_app_version().to_owned(),
                                            ),
                                            verified_key_id: Some(verified.verified_key_id.clone()),
                                            bundle_sha256: Some(verified.bundle_sha256.clone()),
                                            last_error: None,
                                        };
                                        let _ = persist_verified_overlay_atomic(
                                            &config_dir,
                                            &body,
                                            &meta,
                                        );
                                        invalidate_reconcile_cache(&config_dir, owner, &tenant);
                                        bg_routes.notify_engine_catalog_overlay_reload(owner).await;
                                        bg_routes.notify_model_routing_changed(owner);
                                        newly_synced_overlay = Some(ov);
                                    }
                                }
                            }
                        }
                    }
                    Err(err)
                        if !feed_origin.is_explicit()
                            && err.is_not_found()
                            && is_stale_unconfigured_default_404(
                                existing_meta.last_error.as_deref(),
                                feed_origin,
                            ) =>
                    {
                        let mut cleaned = existing_meta;
                        cleaned.last_error = None;
                        let _ = persist_overlay_meta_atomic(&config_dir, &cleaned);
                    }
                    _ => {}
                }
            }

            // 2. Run built-in + active cloud catalog reconcile + live provider discovery.
            let _ = run_full_owner_auto_discovery(
                &bg_routes,
                owner,
                &tenant,
                false,
                ReconcileScope::Targeted,
                newly_synced_overlay.as_deref(),
            )
            .await;
        });
    }
}

fn builtin_catalog_counts(routes: &NativeRoutes) -> (usize, usize) {
    let snapshot = build_active_catalog_snapshot(routes);
    let pricing_count = effective_pricing_tables()
        .get("model_pricing")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    (snapshot.overlay.models.len(), pricing_count)
}

pub(crate) fn build_catalog_sync_status_for_owner(
    routes: &NativeRoutes,
    owner: Option<i64>,
    tenant_id: &str,
) -> Value {
    let config_dir = routes.config_dir();
    let meta = load_overlay_meta(&config_dir);
    let active = active_catalog_overlay();
    let snapshot = build_active_catalog_snapshot(routes);
    let (builtin_models, effective_pricing_count) = builtin_catalog_counts(routes);
    let provider_template_count = provider_templates_doc()
        .get("items")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mcp_catalog_count = crate::routes::mcp::catalog_doc()
        .get("catalog")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let skills_catalog_count = crate::routes::skills::sealed_catalog().len();
    let (feed_url, feed_origin, feed_mirrors) = resolve_status_feed(&meta);
    let effective_last_error =
        if is_stale_unconfigured_default_404(meta.last_error.as_deref(), feed_origin) {
            None
        } else {
            meta.last_error.clone()
        };
    let feed_configured = feed_origin.is_explicit();
    let auto_state = owner
        .map(|o| load_auto_discovery_state(&config_dir, o, tenant_id))
        .unwrap_or_default();
    let summary_json = json!({
        "discovered_models": auto_state.last_summary.discovered_models,
        "upgraded_models": auto_state.last_summary.upgraded_models,
        "confirmed_offerings": auto_state.last_summary.confirmed_offerings,
        "surfaced_curated_offerings": auto_state.last_summary.surfaced_curated_offerings,
        "providers_scanned": auto_state.last_summary.providers_scanned,
        "providers_failed": auto_state.last_summary.providers_failed,
        "catalog_version": auto_state.last_summary.catalog_version,
        "ran_at": auto_state.last_summary.ran_at,
    });
    let builtin_ver = builtin_catalog_baseline_version();
    let skipped_stale = overlay_skipped_stale();

    if let Some(overlay) = active {
        json!({
            "source": "cloud_overlay",
            "feed_status": "cloud_overlay",
            "feed_configured": feed_configured,
            "catalog_version": overlay.catalog_version,
            "builtin_catalog_version": builtin_ver,
            "catalog_digest": snapshot.digest,
            "published_at": overlay.published_at,
            "synced_at": meta.synced_at,
            "etag": meta.etag,
            "feed_url": meta.active_feed_url.or(meta.feed_url).or(feed_url),
            "feed_mirrors": feed_mirrors,
            "verified_key_id": overlay.verified_key_id,
            "signature_verified": true,
            "supported_schema_version": SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
            "model_count": overlay.models.len(),
            "pricing_count": effective_pricing_count,
            "provider_template_count": provider_template_count,
            "mcp_catalog_count": mcp_catalog_count,
            "skills_catalog_count": skills_catalog_count,
            "overlay_skipped_stale": skipped_stale,
            "skipped_incompatible_items": overlay.skipped_incompatible_items,
            "last_error": effective_last_error,
            "auto_discovery_enabled": auto_state.auto_discovery_enabled,
            "last_auto_sync_at": auto_state.last_auto_sync_at,
            "last_live_discovery_at": auto_state.last_live_discovery_at,
            "last_discovery_summary": summary_json,
        })
    } else {
        let feed_status = if effective_last_error.is_some() {
            "custom_feed_error"
        } else if feed_configured {
            "custom_feed_pending"
        } else {
            "builtin_with_live_registries"
        };
        json!({
            "source": "builtin",
            "feed_status": feed_status,
            "feed_configured": feed_configured,
            "catalog_version": Value::Null,
            "builtin_catalog_version": builtin_ver,
            "catalog_digest": snapshot.digest,
            "published_at": Value::Null,
            "synced_at": meta.synced_at,
            "etag": meta.etag,
            "feed_url": meta.feed_url.or(feed_url),
            "feed_mirrors": feed_mirrors,
            "verified_key_id": Value::Null,
            "signature_verified": false,
            "supported_schema_version": SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
            "model_count": builtin_models,
            "pricing_count": effective_pricing_count,
            "provider_template_count": provider_template_count,
            "mcp_catalog_count": mcp_catalog_count,
            "skills_catalog_count": skills_catalog_count,
            "overlay_skipped_stale": skipped_stale,
            "skipped_incompatible_items": 0,
            "last_error": effective_last_error,
            "auto_discovery_enabled": auto_state.auto_discovery_enabled,
            "last_auto_sync_at": auto_state.last_auto_sync_at,
            "last_live_discovery_at": auto_state.last_live_discovery_at,
            "last_discovery_summary": summary_json,
        })
    }
}

pub(crate) async fn handle_get_catalog_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = crate::routes::tenant_id_str(principal);
    let data = build_catalog_sync_status_for_owner(routes, Some(owner), &tenant_id);
    v4_conditional_read_response(method, headers, &data, request_id)
}

enum FetchOutcome {
    NotModified { etag: Option<String> },
    Updated { body: Vec<u8>, etag: Option<String> },
}

async fn fetch_bundle_with_etag(
    url: &str,
    if_none_match: Option<&str>,
) -> Result<FetchOutcome, FetchError> {
    if let Some(path) = file_url_to_path(url) {
        let read_path = path.clone();
        let label = path.display().to_string();
        let bytes = crate::spawn_blocking(move || {
            read_regular_nofollow_bounded(&read_path, MAX_CATALOG_BUNDLE_BYTES)
        })
        .await
        .map_err(|e| FetchError::Transport(format!("read {label}: {e}")))?
        .map_err(|err| {
            FetchError::Transport(match err {
                BoundedReadError::TooLarge { .. } => {
                    format!("{label} exceeds {MAX_CATALOG_BUNDLE_BYTES}-byte catalog limit")
                }
                other => format!("read {label}: {other}"),
            })
        })?;
        let computed_etag = format!("\"sha256:{}\"", sha256_hex(&bytes));
        if let Some(prev) = if_none_match {
            if prev.trim() == computed_etag {
                return Ok(FetchOutcome::NotModified {
                    etag: Some(computed_etag),
                });
            }
        }
        return Ok(FetchOutcome::Updated {
            body: bytes,
            etag: Some(computed_etag),
        });
    }

    let mut req_headers = vec![
        ("Accept".to_owned(), "application/json".to_owned()),
        (
            "User-Agent".to_owned(),
            format!("Tofu/{}", env!("CARGO_PKG_VERSION")),
        ),
    ];
    if let Some(etag) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
        req_headers.push(("If-None-Match".to_owned(), etag.to_owned()));
    }
    let response = request_bytes_public_validated_redirects(
        "GET",
        url,
        &req_headers,
        None,
        CATALOG_FETCH_TIMEOUT_SECS,
        MAX_CATALOG_BUNDLE_BYTES,
        true,
        None,
    )
    .await
    .map_err(|e| FetchError::Transport(format!("catalog feed fetch failed: {}", e.detail)))?;

    let resp_etag = response
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    if response.status == 304 {
        return Ok(FetchOutcome::NotModified {
            etag: resp_etag.or_else(|| if_none_match.map(str::to_owned)),
        });
    }
    if !(200..300).contains(&response.status) {
        return Err(FetchError::HttpStatus(response.status));
    }
    Ok(FetchOutcome::Updated {
        body: response.body,
        etag: resp_etag,
    })
}

async fn fetch_bundle_from_mirrors_with_etag(
    mirrors: &[String],
    existing_meta: &CatalogOverlayMeta,
    persistable: bool,
    force: bool,
) -> (String, Result<FetchOutcome, FetchError>) {
    let mut last_url = mirrors
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_CATALOG_FEED_URL.to_owned());
    let mut last_err = FetchError::Transport("no catalog feed mirrors configured".to_owned());

    for url in mirrors {
        let if_none_match = if force {
            None
        } else if existing_meta.active_feed_url.as_deref() == Some(url.as_str())
            || existing_meta.feed_url.as_deref() == Some(url.as_str())
            || (!persistable && existing_meta.etag.is_some())
        {
            existing_meta.etag.as_deref()
        } else {
            None
        };
        match fetch_bundle_with_etag(url, if_none_match).await {
            Ok(outcome) => return (url.clone(), Ok(outcome)),
            Err(err) => {
                last_url = url.clone();
                last_err = err;
            }
        }
    }
    (last_url, Err(last_err))
}

async fn fetch_optional_detached_sig(feed_url: &str) -> Option<Vec<u8>> {
    let sig_url = format!("{feed_url}.sig");
    if let Some(path) = file_url_to_path(&sig_url) {
        return crate::spawn_blocking(move || {
            read_regular_nofollow_bounded(&path, DETACHED_SIG_MAX_BYTES).ok()
        })
        .await
        .ok()
        .flatten();
    }
    let headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    let resp = request_bytes_public_validated_redirects(
        "GET",
        &sig_url,
        &headers,
        None,
        CATALOG_FETCH_TIMEOUT_SECS,
        DETACHED_SIG_MAX_BYTES,
        true,
        None,
    )
    .await
    .ok()?;
    (200..300).contains(&resp.status).then_some(resp.body)
}

fn bundle_has_inline_signature(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.get("signature").and_then(Value::as_object).cloned())
        .is_some()
}

fn catalog_error_code(err: &CatalogBundleError) -> &'static str {
    match err {
        CatalogBundleError::MissingSignature
        | CatalogBundleError::InvalidSignature(_)
        | CatalogBundleError::UntrustedKey(_) => "catalog_bundle_signature_invalid",
        CatalogBundleError::UnsupportedSchemaVersion { .. } => "catalog_bundle_unsupported_schema",
        CatalogBundleError::InvalidBundle(_) => "catalog_bundle_invalid",
        CatalogBundleError::Io(_) => "catalog_bundle_storage_error",
    }
}

pub(crate) async fn handle_post_catalog_sync(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
) -> Response<BoxBody> {
    let parsed = if body.is_empty() {
        Map::new()
    } else {
        match parse_json_body(body, headers, true, false, None) {
            Ok(m) => m,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    };
    let force = parsed
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let discover_providers = parsed
        .get("discover_providers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let settings_only = parsed
        .get("settings_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_discovery_toggle = parsed
        .get("auto_discovery_enabled")
        .and_then(Value::as_bool);
    let explicit_feed = parsed
        .get("feed_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let config_dir = routes.config_dir();
    if let Some(enabled) = auto_discovery_toggle {
        update_auto_discovery_state(&config_dir, owner, tenant_id, |st| {
            st.auto_discovery_enabled = enabled;
        });
        if settings_only || (!discover_providers && !force && explicit_feed.is_none()) {
            let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "settings_updated",
                    "changed": false,
                    "discovered_models": 0,
                    "upgraded_models": 0,
                    "confirmed_offerings": 0,
                    "surfaced_curated_offerings": 0,
                    "providers_scanned": 0,
                    "providers_failed": 0,
                    "revision": Value::Null,
                    "status": status,
                }),
                request_id,
            );
        }
    }

    let existing_meta = load_overlay_meta(&config_dir);

    // Offline signed bundle import: accepts an inline `bundle_json` (JSON object
    // or raw UTF-8 JSON string) and puts it through the exact same fail-closed
    // Ed25519 verification, anti-rollback, atomic persistence, owner reconcile,
    // engine reload, and PushHub broadcast pipeline — zero network required.
    if let Some(raw_import) = parsed.get("bundle_json") {
        let import_bytes = match raw_import {
            Value::String(s) => s.as_bytes().to_vec(),
            Value::Object(_) => match serde_json::to_vec(raw_import) {
                Ok(b) => b,
                Err(err) => {
                    return v4_bad_request(
                        method,
                        &format!("invalid bundle_json: {err}"),
                        path,
                        request_id,
                    );
                }
            },
            _ => {
                return v4_bad_request(
                    method,
                    "bundle_json must be a JSON object or JSON string",
                    path,
                    request_id,
                );
            }
        };
        if import_bytes.len() > MAX_CATALOG_BUNDLE_BYTES {
            return v4_bad_request(
                method,
                "bundle_json exceeds maximum catalog bundle size",
                path,
                request_id,
            );
        }
        let import_etag = format!("\"sha256:{}\"", sha256_hex(&import_bytes));
        return finish_catalog_sync_with_fetch(
            routes,
            method,
            path,
            request_id,
            owner,
            tenant_id,
            force,
            discover_providers,
            existing_meta,
            "offline://signed-import".to_owned(),
            false,
            FeedUrlOrigin::ExplicitRequest,
            Ok(FetchOutcome::Updated {
                body: import_bytes,
                etag: Some(import_etag),
            }),
        )
        .await;
    }

    let (mirrors, persistable_feed_url, feed_origin) =
        match resolve_feed_mirrors_for_sync(explicit_feed, &existing_meta).await {
            Ok(resolved) => resolved,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        };

    let (selected_url, fetch_result) =
        fetch_bundle_from_mirrors_with_etag(&mirrors, &existing_meta, persistable_feed_url, force)
            .await;
    finish_catalog_sync_with_fetch(
        routes,
        method,
        path,
        request_id,
        owner,
        tenant_id,
        force,
        discover_providers,
        existing_meta,
        selected_url,
        persistable_feed_url,
        feed_origin,
        fetch_result,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_catalog_sync_with_fetch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    force: bool,
    discover_providers: bool,
    existing_meta: CatalogOverlayMeta,
    feed_url: String,
    persistable_feed_url: bool,
    feed_origin: FeedUrlOrigin,
    fetch_result: Result<FetchOutcome, FetchError>,
) -> Response<BoxBody> {
    let config_dir = routes.config_dir();
    let now = now_seconds() as i64;
    let fetched = match fetch_result {
        Ok(outcome) => outcome,
        Err(fetch_err) => {
            // Unconfigured default GitHub release feed returning HTTP 404 means no signed
            // cloud bundle asset has been published yet — NOT an error. Clear any stale
            // default-404 error and cleanly reconcile built-in catalog + live public
            // registries (`models.dev`, `openrouter.ai`) + configured provider `/models`
            // + host Codex cache.
            if !feed_origin.is_explicit() && fetch_err.is_not_found() {
                let mut clean_meta = existing_meta;
                if clean_meta.catalog_version.is_none() {
                    if let Some(active) = active_catalog_overlay() {
                        clean_meta.catalog_version = Some(active.catalog_version.clone());
                        clean_meta.published_at = Some(active.published_at.clone());
                        clean_meta.verified_key_id = Some(active.verified_key_id.clone());
                    }
                }
                clean_meta.last_error = None;
                let _ = persist_overlay_meta_atomic(&config_dir, &clean_meta);
                let disc = run_full_owner_auto_discovery(
                    routes,
                    owner,
                    tenant_id,
                    force,
                    ReconcileScope::Targeted,
                    None,
                )
                .await;
                let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "sync_outcome": if disc.changed { "discovered" } else { "builtin_with_live_registries" },
                        "changed": disc.changed,
                        "discovered_models": disc.discovered_models,
                        "upgraded_models": disc.upgraded_models,
                        "confirmed_offerings": disc.confirmed_offerings,
                        "surfaced_curated_offerings": disc.surfaced_curated_offerings,
                        "providers_scanned": disc.providers_scanned,
                        "providers_failed": disc.providers_failed,
                        "revision": disc.revision,
                        "status": status,
                    }),
                    request_id,
                );
            }

            // Explicit custom feed error or real offline/transport failure: keep active
            // verified overlay or builtin intact, report the real error, and NEVER
            // overwrite the persisted `feed_url` with an untrusted/failed URL.
            let err_msg = format_explicit_feed_error(&feed_url, feed_origin, &fetch_err);
            let mut fallback_meta = existing_meta;
            if fallback_meta.catalog_version.is_none() {
                if let Some(active) = active_catalog_overlay() {
                    fallback_meta.catalog_version = Some(active.catalog_version.clone());
                    fallback_meta.published_at = Some(active.published_at.clone());
                    fallback_meta.verified_key_id = Some(active.verified_key_id.clone());
                }
            }
            fallback_meta.last_error = Some(err_msg);
            let _ = persist_overlay_meta_atomic(&config_dir, &fallback_meta);
            if discover_providers {
                let disc = run_full_owner_auto_discovery(
                    routes,
                    owner,
                    tenant_id,
                    force,
                    ReconcileScope::Targeted,
                    None,
                )
                .await;
                let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "sync_outcome": if disc.changed { "discovered" } else { "offline_fallback" },
                        "changed": disc.changed,
                        "discovered_models": disc.discovered_models,
                        "upgraded_models": disc.upgraded_models,
                        "confirmed_offerings": disc.confirmed_offerings,
                        "surfaced_curated_offerings": disc.surfaced_curated_offerings,
                        "providers_scanned": disc.providers_scanned,
                        "providers_failed": disc.providers_failed,
                        "revision": disc.revision,
                        "status": status,
                    }),
                    request_id,
                );
            }
            let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "offline_fallback",
                    "changed": false,
                    "discovered_models": 0,
                    "upgraded_models": 0,
                    "confirmed_offerings": 0,
                    "surfaced_curated_offerings": 0,
                    "providers_scanned": 0,
                    "providers_failed": 0,
                    "revision": Value::Null,
                    "status": status,
                }),
                request_id,
            );
        }
    };

    match fetched {
        FetchOutcome::NotModified { etag } => {
            let mut meta = existing_meta;
            meta.synced_at = Some(now);
            meta.etag = etag.or(meta.etag);
            if persistable_feed_url {
                meta.feed_url = Some(feed_url);
            }
            meta.last_error = None;
            let _ = persist_overlay_meta_atomic(&config_dir, &meta);
            if discover_providers {
                let disc = run_full_owner_auto_discovery(
                    routes,
                    owner,
                    tenant_id,
                    force,
                    ReconcileScope::Targeted,
                    None,
                )
                .await;
                let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "sync_outcome": if disc.changed { "discovered" } else { "not_modified" },
                        "changed": disc.changed,
                        "discovered_models": disc.discovered_models,
                        "upgraded_models": disc.upgraded_models,
                        "confirmed_offerings": disc.confirmed_offerings,
                        "surfaced_curated_offerings": disc.surfaced_curated_offerings,
                        "providers_scanned": disc.providers_scanned,
                        "providers_failed": disc.providers_failed,
                        "revision": disc.revision,
                        "status": status,
                    }),
                    request_id,
                );
            }
            let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "not_modified",
                    "changed": false,
                    "discovered_models": 0,
                    "upgraded_models": 0,
                    "confirmed_offerings": 0,
                    "surfaced_curated_offerings": 0,
                    "providers_scanned": 0,
                    "providers_failed": 0,
                    "revision": Value::Null,
                    "status": status,
                }),
                request_id,
            )
        }
        FetchOutcome::Updated {
            body: raw_bytes,
            etag,
        } => {
            let trusted = match load_trusted_catalog_keys(None) {
                Ok(keys) => keys,
                Err(err) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "catalog_trust_root_error",
                        &err.to_string(),
                        path,
                        request_id,
                    );
                }
            };
            let detached_sig =
                if bundle_has_inline_signature(&raw_bytes) || feed_url.starts_with("offline://") {
                    None
                } else {
                    fetch_optional_detached_sig(&feed_url).await
                };
            let verified = match verify_bundle_bytes(&raw_bytes, detached_sig.as_deref(), &trusted)
            {
                Ok(v) => v,
                Err(err) => {
                    // Fail-closed: NEVER touch disk overlay or in-memory caches on invalid/tampered bundle!
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        catalog_error_code(&err),
                        &err.to_string(),
                        path,
                        request_id,
                    );
                }
            };

            // Monotonic anti-rollback protection: reject replayed older signed
            // bundles unless an admin explicitly passes `force: true`.
            if !force {
                if let Some(current) = active_catalog_overlay() {
                    if compare_catalog_versions(&verified.catalog_version, &current.catalog_version)
                        == Ordering::Less
                    {
                        return v4_problem_with_code(
                            method,
                            StatusCode::CONFLICT,
                            "catalog_bundle_rollback_rejected",
                            &format!(
                                "catalog bundle version {} is older than active verified overlay {} (pass force=true to override)",
                                verified.catalog_version, current.catalog_version
                            ),
                            path,
                            request_id,
                        );
                    }
                }
            }

            let overlay = match apply_verified_bundle_to_memory(&verified) {
                Ok(o) => o,
                Err(err) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "catalog_bundle_invalid",
                        &err,
                        path,
                        request_id,
                    );
                }
            };

            let meta = CatalogOverlayMeta {
                catalog_version: Some(verified.catalog_version.clone()),
                published_at: Some(verified.published_at.clone()),
                synced_at: Some(now),
                etag,
                feed_url: if persistable_feed_url {
                    Some(feed_url.clone())
                } else {
                    existing_meta.feed_url.clone()
                },
                active_feed_url: Some(feed_url),
                installed_on_app_version: Some(current_app_version().to_owned()),
                verified_key_id: Some(verified.verified_key_id.clone()),
                bundle_sha256: Some(verified.bundle_sha256.clone()),
                last_error: None,
            };
            // Persist verified bytes atomically (embed verified signature inline if
            // it arrived as a detached sidecar so restart verification is self-contained).
            let persist_bytes = if bundle_has_inline_signature(&raw_bytes) {
                raw_bytes
            } else {
                let mut with_sig = verified.raw_value.clone();
                if let (Some(sig_bytes), Some(obj)) =
                    (detached_sig.as_deref(), with_sig.as_object_mut())
                {
                    if let Ok(sig_val) = serde_json::from_slice::<Value>(sig_bytes) {
                        obj.insert("signature".to_owned(), sig_val);
                    }
                }
                serde_json::to_vec(&with_sig).unwrap_or(raw_bytes)
            };
            if let Err(err) = persist_verified_overlay_atomic(&config_dir, &persist_bytes, &meta) {
                return v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "catalog_bundle_storage_error",
                    &err.to_string(),
                    path,
                    request_id,
                );
            }
            invalidate_reconcile_cache(&config_dir, owner, tenant_id);

            // Idempotently reconcile the owner's model-routing v2 authority without
            // overwriting user switches, priorities, credentials, or revocations.
            let mut discovered_models = 0usize;
            let mut upgraded_models = 0usize;
            let mut confirmed_offerings = 0usize;
            let mut surfaced_curated_offerings = 0usize;
            let mut providers_scanned = 0usize;
            let mut providers_failed = 0usize;
            let mut committed_revision: Option<i64> = None;

            if discover_providers {
                let disc = run_full_owner_auto_discovery(
                    routes,
                    owner,
                    tenant_id,
                    force,
                    ReconcileScope::Targeted,
                    Some(overlay.as_ref()),
                )
                .await;
                discovered_models = disc.discovered_models;
                upgraded_models = disc.upgraded_models;
                confirmed_offerings = disc.confirmed_offerings;
                surfaced_curated_offerings = disc.surfaced_curated_offerings;
                providers_scanned = disc.providers_scanned;
                providers_failed = disc.providers_failed;
                committed_revision = disc.revision;
            } else if let Ok((current_rev, current_doc)) =
                load_authority_document(routes, method, path, request_id, owner, tenant_id).await
            {
                let has_existing_doc = current_doc
                    .as_object()
                    .is_some_and(|m| !m.is_empty() && m.get("contract_version").is_some());
                if has_existing_doc {
                    let inputs = crate::routes::model_routing::projection_inputs(routes);
                    let mut candidate = current_doc.clone();
                    if let Ok(report) = reconcile_document_with_catalog_overlay(
                        &mut candidate,
                        &overlay,
                        &inputs.defaults,
                        &inputs.official_pricing_rows,
                        &inputs.media_facts,
                        &BTreeSet::new(),
                    ) {
                        upgraded_models = report.upgraded_models;
                        confirmed_offerings = report.confirmed_offerings;
                        if report.changed {
                            match commit_candidate_document(
                                routes,
                                method,
                                path,
                                request_id,
                                owner,
                                tenant_id,
                                current_rev,
                                &current_doc,
                                candidate,
                                false,
                                false,
                            )
                            .await
                            {
                                Ok((rev, _committed)) => committed_revision = Some(rev),
                                Err(err_resp) => {
                                    eprintln!(
                                        "[catalog-sync] owner document reconciliation commit returned HTTP {}",
                                        err_resp.status()
                                    );
                                }
                            }
                        }
                    }
                }
            }

            routes.notify_engine_catalog_overlay_reload(owner).await;
            routes.notify_model_routing_changed(owner);
            let status = build_catalog_sync_status_for_owner(routes, Some(owner), tenant_id);
            let provider_templates_count = overlay.provider_templates.len();
            let mcp_catalog_count = overlay.mcp_catalog.len();
            let skills_catalog_count = overlay.skills_catalog.len();
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "updated",
                    "changed": true,
                    "discovered_models": discovered_models,
                    "upgraded_models": upgraded_models,
                    "confirmed_offerings": confirmed_offerings,
                    "surfaced_curated_offerings": surfaced_curated_offerings,
                    "provider_templates_count": provider_templates_count,
                    "mcp_catalog_count": mcp_catalog_count,
                    "skills_catalog_count": skills_catalog_count,
                    "providers_scanned": providers_scanned,
                    "providers_failed": providers_failed,
                    "revision": committed_revision,
                    "status": status,
                }),
                request_id,
            )
        }
    }
}

// A signed sync replaces both global overlays used by routing cache keys.
#[cfg(test)]
pub(super) static CATALOG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tofu_core_utils::catalog_bundle::{sign_bundle_value, MODEL_CATALOG_BUNDLE_SCHEMA};
    use tofu_core_utils::pricing::{clear_pricing_overlay, pricing_for_model_owned};
    use tofu_core_utils::self_update::ReleaseSigningKeypair;
    use tofu_model_routing::catalog_overlay::clear_catalog_overlay;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct InMemoryRoutingStore {
        revision: Mutex<i64>,
        document: Mutex<Value>,
    }

    impl InMemoryRoutingStore {
        fn new(doc: Value) -> Self {
            Self {
                revision: Mutex::new(1),
                document: Mutex::new(doc),
            }
        }
    }

    impl ApiStoragePort for InMemoryRoutingStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                let rev = *self.revision.lock().unwrap();
                let doc = self.document.lock().unwrap().clone();
                return Ok(json!({"revision": rev, "document": doc}));
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.commit" {
                let expected = payload
                    .get("expected_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let mut rev = self.revision.lock().unwrap();
                if *rev != expected {
                    return Err(RouteStorageError {
                        code: "model_routing_revision_conflict".into(),
                        message: "revision mismatch".into(),
                        retryable: false,
                        retry_after_ms: None,
                        operation_id: None,
                    });
                }
                *rev += 1;
                let mut doc = payload
                    .get("document")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = doc.as_object_mut() {
                    obj.insert("revision".into(), json!(*rev));
                }
                *self.document.lock().unwrap() = doc.clone();
                return Ok(json!({"revision": *rev, "document": doc}));
            }
            Ok(json!({}))
        }
    }

    async fn read_body_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn spawn_redirect_http_server(
        locations: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for location in locations {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/model-catalog-bundle.json"), handle)
    }

    #[tokio::test]
    async fn signed_cloud_sync_hot_reloads_reconciles_supports_304_rejects_tamper_and_persists_restart(
    ) {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();

        let keypair = ReleaseSigningKeypair::generate().unwrap();
        let pub_file = tmp.path().join("catalog_pub.json");
        keypair.save_public_file(&pub_file).unwrap();
        std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", pub_file.to_str().unwrap());

        let mut bundle = json!({
            "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
            "catalog_version": "2026.12.15.99",
            "published_at": "2026-12-15T12:00:00Z",
            "min_schema_version": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{
                "creator_id": "openai",
                "model_id": "gpt-6.4-nova",
                "display_name": "GPT-6.4 Nova",
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_050_000,
                "max_output_tokens": 128_000,
                "quality_rank": 96.0,
                "lifecycle": "stable",
                "release_date": "2026-12-15",
                "list_pricing": {
                    "input": 9.0,
                    "output": 45.0,
                    "cache_read": 0.45,
                    "currency": "USD",
                    "unit": "per_million_tokens"
                },
                "inference_profile": {
                    "reasoning": {
                        "support": "supported",
                        "wire_format": "reasoning_effort",
                        "can_disable": false,
                        "default_effort": "medium",
                        "supported_efforts": ["low", "medium", "high", "max"]
                    }
                }
            }],
            "pricing_tables": {
                "model_pricing": {
                    "gpt-6.4-nova": {
                        "name": "GPT-6.4 Nova",
                        "input": 9.0,
                        "output": 45.0,
                        "cacheReadMul": 0.05
                    }
                }
            },
            "wire_mappings": {
                "openrouter/openai/gpt-6.4-nova": {
                    "creator_id": "openai",
                    "model_id": "gpt-6.4-nova"
                }
            }
        });
        sign_bundle_value(&mut bundle, &keypair).unwrap();
        let signed_bytes = serde_json::to_vec(&bundle).unwrap();

        let initial_doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [],
            "providers": [{
                "provider_id": "openrouter",
                "name": "OpenRouter",
                "brand": "openrouter",
                "scope": "owner"
            }],
            "provider_accesses": [{
                "provider_access_id": "pa_or",
                "provider_id": "openrouter",
                "enabled": true,
                "quota_policy": {}
            }],
            "connections": [{
                "connection_id": "conn_or",
                "provider_access_id": "pa_or",
                "base_url": "https://openrouter.ai/api/v1",
                "protocol": "openai",
                "enabled": true,
                "priority": 7,
                "extra_headers": {}
            }],
            "credentials": [{
                "credential_id": "cred_or",
                "provider_access_id": "pa_or",
                "kind": "api_key",
                "key_hint": "sk-...me",
                "enabled": true,
                "secret_reference": "sec_keep_me",
                "quota_policy": {},
                "authorization": {
                    "connection_ids": ["conn_or"],
                    "models": []
                }
            }],
            "offerings": [{
                "offering_id": "off_nova",
                "provider_access_id": "pa_or",
                "identity_state": "pending_identity",
                "pending_model_id": "openrouter/openai/gpt-6.4-nova",
                "capabilities": ["text"],
                "context_window": 32_768,
                "priority": 100,
                "enabled": false
            }],
            "deployments": [{
                "deployment_id": "dep_nova",
                "offering_id": "off_nova",
                "connection_id": "conn_or",
                "wire_model_id": "openrouter/openai/gpt-6.4-nova",
                "identity_confidence": "low",
                "probe_status": "unprobed",
                "priority": 100
            }]
        });
        let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let auth = crate::auth::local_admin_context();

        // 1. Live signed catalog sync via server-env `TOFU_MODEL_CATALOG_URL=file://...`.
        let signed_path = tmp.path().join("model-catalog-bundle.json");
        std::fs::write(&signed_path, &signed_bytes).unwrap();
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            format!("file://{}", signed_path.display()),
        );
        let sync_body = b"{}";
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            sync_body,
            "req-1",
            1,
            "",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let payload = read_body_json(resp).await;
        assert_eq!(
            payload["data"]["sync_outcome"], "updated",
            "unexpected sync payload: {payload}"
        );
        assert_eq!(payload["data"]["changed"], true);
        assert_eq!(payload["data"]["confirmed_offerings"], 1);
        assert_eq!(payload["data"]["revision"], 2);
        assert_eq!(payload["data"]["status"]["source"], "cloud_overlay");
        assert_eq!(
            payload["data"]["status"]["catalog_version"],
            "2026.12.15.99"
        );
        assert_eq!(payload["data"]["status"]["signature_verified"], true);

        // Zero-restart pricing & routing activation verified immediately.
        let live_price = pricing_for_model_owned("gpt-6.4-nova").expect("hot-loaded pricing");
        assert_eq!(live_price["input"], json!(9.0));

        // Owner's stored document upgraded pending_identity -> confirmed while keeping enabled=false, priority=7, secret_reference!
        let stored_doc = store.document.lock().unwrap().clone();
        assert_eq!(stored_doc["offerings"][0]["identity_state"], "confirmed");
        assert_eq!(
            stored_doc["offerings"][0]["model"],
            json!({"creator_id": "openai", "model_id": "gpt-6.4-nova"})
        );
        assert_eq!(stored_doc["offerings"][0]["context_window"], 1_050_000);
        assert_eq!(stored_doc["offerings"][0]["enabled"], false);
        assert_eq!(stored_doc["connections"][0]["priority"], 7);
        assert_eq!(
            stored_doc["credentials"][0]["secret_reference"],
            "sec_keep_me"
        );

        // 2. Second sync with same ETag returns not_modified (zero reload).
        let resp_304 = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            sync_body,
            "req-2",
            1,
            "",
        )
        .await;
        assert_eq!(resp_304.status(), StatusCode::OK);
        let payload_304 = read_body_json(resp_304).await;
        assert_eq!(payload_304["data"]["sync_outcome"], "not_modified");
        assert_eq!(payload_304["data"]["changed"], false);

        // 3. Tampered bundle rejected fail-closed (HTTP 400) without touching active overlay.
        let mut tampered = bundle.clone();
        tampered["pricing_tables"]["model_pricing"]["gpt-6.4-nova"]["input"] = json!(0.01);
        let tampered_path = tmp.path().join("tampered.json");
        std::fs::write(&tampered_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            format!("file://{}", tampered_path.display()),
        );
        let tamper_body = serde_json::to_vec(&json!({ "force": true })).unwrap();
        let resp_tamper = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &tamper_body,
            "req-3",
            1,
            "",
        )
        .await;
        assert_eq!(resp_tamper.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            pricing_for_model_owned("gpt-6.4-nova").unwrap()["input"],
            json!(9.0)
        );

        // 4. Offline unreachable feed gracefully falls back while retaining verified overlay.
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            "file:///nonexistent-tofu-catalog-bundle-does-not-exist.json",
        );
        let offline_body = serde_json::to_vec(&json!({ "force": true })).unwrap();
        let resp_offline = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &offline_body,
            "req-4",
            1,
            "",
        )
        .await;
        assert_eq!(resp_offline.status(), StatusCode::OK);
        let payload_offline = read_body_json(resp_offline).await;
        assert_eq!(payload_offline["data"]["sync_outcome"], "offline_fallback");
        assert_eq!(payload_offline["data"]["status"]["source"], "cloud_overlay");
        assert_eq!(
            payload_offline["data"]["status"]["catalog_version"],
            "2026.12.15.99"
        );

        // 5. Simulate process restart: clear in-memory caches, bootstrap from config_dir, verify restored!
        clear_catalog_overlay();
        clear_pricing_overlay();
        assert!(pricing_for_model_owned("gpt-6.4-nova").is_none());
        assert!(bootstrap_persisted_catalog_overlay(
            &data_dir.join("config")
        ));
        assert_eq!(
            pricing_for_model_owned("gpt-6.4-nova").unwrap()["input"],
            json!(9.0)
        );

        // GET /status reflects restored cloud overlay.
        let status_resp = handle_get_catalog_status(
            &routes,
            &Method::GET,
            "/api/v4/model-routing/catalog/status",
            &headers,
            Some(&auth),
            "req-5",
        )
        .await;
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json = read_body_json(status_resp).await;
        assert_eq!(status_json["data"]["source"], "cloud_overlay");
        assert_eq!(status_json["data"]["catalog_version"], "2026.12.15.99");

        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
        std::env::remove_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS");
        clear_catalog_overlay();
        clear_pricing_overlay();
    }

    #[tokio::test]
    async fn redirect_hop_to_private_ip_or_non_https_is_blocked_fail_closed() {
        let targets = vec![
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "https://169.254.169.254/latest/meta-data/".to_owned(),
            "https://127.0.0.1:15000/api/health".to_owned(),
            "https://10.0.0.1/internal".to_owned(),
            "file:///etc/passwd".to_owned(),
            "http://github.com/downgrade.json".to_owned(),
        ];
        let (url, handle) = spawn_redirect_http_server(targets.clone()).await;
        for target in &targets {
            let err = crate::routes::http_client::request_bytes_validated_redirects_after_initial(
                "GET",
                &url,
                &[],
                None,
                5,
                MAX_CATALOG_BUNDLE_BYTES,
                true,
                None,
            )
            .await
            .expect_err(&format!("redirect to {target} must be blocked"));
            assert!(
                err.detail.contains("Blocked redirect target"),
                "expected Blocked redirect target error for {target}, got: {}",
                err.detail
            );
        }
        handle.abort();
    }

    #[tokio::test]
    async fn http_body_rejects_file_oracle_http_and_ssrf_without_poisoning_persisted_feed_url() {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();
        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
        std::env::remove_var("TOFU_RELEASES_BASE");

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let config_dir = data_dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();

        let original_feed =
            "https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json";
        let initial_meta = CatalogOverlayMeta {
            feed_url: Some(original_feed.to_owned()),
            ..Default::default()
        };
        persist_overlay_meta_atomic(&config_dir, &initial_meta).unwrap();

        let probe_file = tmp.path().join("secret.txt");
        std::fs::write(&probe_file, b"secret-content").unwrap();

        let store = Arc::new(InMemoryRoutingStore::new(json!({})));
        let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        let evil_urls = [
            format!("file://{}", probe_file.display()),
            "file:///nonexistent-tofu-oracle-probe.json".to_owned(),
            "http://127.0.0.1:15000/api/health".to_owned(),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "https://169.254.169.254/latest/meta-data/".to_owned(),
            "https://127.0.0.1/catalog.json".to_owned(),
            "https://10.0.0.1/catalog.json".to_owned(),
            "https://172.16.0.1/catalog.json".to_owned(),
            "https://192.168.1.1/catalog.json".to_owned(),
            "https://[::1]/catalog.json".to_owned(),
            "https://localhost/catalog.json".to_owned(),
            "https://localhost./catalog.json".to_owned(),
            "https://user:pass@github.com/catalog.json".to_owned(),
            "http://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json"
                .to_owned(),
        ];

        for evil in &evil_urls {
            let body = serde_json::to_vec(&json!({ "feed_url": evil, "force": true })).unwrap();
            let resp = handle_post_catalog_sync(
                &routes,
                &Method::POST,
                "/api/v4/model-routing/catalog/sync",
                &headers,
                &body,
                "req-evil",
                1,
                "",
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 rejecting unsafe HTTP body feed_url={evil}, got {}",
                resp.status()
            );
            let meta_after = load_overlay_meta(&config_dir);
            assert_eq!(
                meta_after.feed_url.as_deref(),
                Some(original_feed),
                "rejected feed_url={evil} must never poison persisted feed_url"
            );
        }

        // Offline failure via server env `TOFU_MODEL_CATALOG_URL=file://...` must also
        // preserve the persisted cloud `feed_url` rather than overwriting it.
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            "file:///nonexistent-tofu-env-fallback.json",
        );
        let resp_offline = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            b"{}",
            "req-env-offline",
            1,
            "",
        )
        .await;
        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
        assert_eq!(resp_offline.status(), StatusCode::OK);
        let payload = read_body_json(resp_offline).await;
        assert_eq!(payload["data"]["sync_outcome"], "offline_fallback");
        let meta_after_offline = load_overlay_meta(&config_dir);
        assert_eq!(
            meta_after_offline.feed_url.as_deref(),
            Some(original_feed),
            "failed sync must never overwrite persisted feed_url"
        );
    }

    #[tokio::test]
    async fn startup_builtin_reconciliation_upgrades_opencode_pending_and_surfaces_astra_and_ds1214(
    ) {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let initial_doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [],
            "models": [],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"},
                {"provider_id": "oauth_codex", "name": "Codex", "brand": "openai", "scope": "owner"},
                {"provider_id": "deepseek", "name": "DeepSeek", "brand": "deepseek", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_ds", "provider_id": "deepseek", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "c_ds", "provider_access_id": "pa_ds", "base_url": "https://api.deepseek.com", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}},
                {"credential_id": "k_codex", "provider_access_id": "pa_codex", "kind": "oauth", "secret_reference": "mrs_codex", "key_hint": "oauth", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_codex"], "models": []}},
                {"credential_id": "k_ds", "provider_access_id": "pa_ds", "kind": "api_key", "secret_reference": "mrs_ds", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_ds"], "models": []}}
            ],
            "offerings": [
                {"offering_id": "o_hy4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "hy4-flash", "enabled": false, "priority": 77, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_step5", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "step-5", "enabled": false, "priority": 88, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_mm4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "minimax-m4", "enabled": false, "priority": 55, "capabilities": ["text"], "context_window": 32768},
                {"offering_id": "o_glm54", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "glm-5.4", "enabled": true, "priority": 44, "capabilities": ["text"], "context_window": 32768}
            ],
            "deployments": [
                {"deployment_id": "d_hy4", "offering_id": "o_hy4", "connection_id": "c_oc", "wire_model_id": "hy4-flash", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_step5", "offering_id": "o_step5", "connection_id": "c_oc", "wire_model_id": "step-5", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_mm4", "offering_id": "o_mm4", "connection_id": "c_oc", "wire_model_id": "minimax-m4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
                {"deployment_id": "d_glm54", "offering_id": "o_glm54", "connection_id": "c_oc", "wire_model_id": "glm-5.4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0}
            ]
        });

        let oauth_dir = data_dir.join("config").join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        std::fs::write(
            oauth_dir.join("codex_models_cache.json"),
            serde_json::to_vec(&json!({
                "models": [
                    {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "supported_in_api": true, "visibility": "list", "priority": 1},
                    {"slug": "gpt-6-luna", "display_name": "GPT-6 Luna", "supported_in_api": true, "visibility": "list", "priority": 2}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_project_root(&repo_root);

        ensure_owner_builtin_catalog_reconciled(&routes, 1, "").await;
        assert_eq!(*store.revision.lock().unwrap(), 2);

        let doc = store.document.lock().unwrap().clone();
        // Verify all 4 pending_identity offerings upgraded while preserving owner `enabled: false` and priorities.
        for (oid, expected_model, expected_enabled, expected_prio) in [
            ("o_hy4", "hy4-flash", false, 77),
            ("o_step5", "step-5", false, 88),
            ("o_mm4", "MiniMax-M4", false, 55),
            ("o_glm54", "glm-5.4", true, 44),
        ] {
            let off = doc["offerings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["offering_id"] == oid)
                .unwrap_or_else(|| panic!("missing {oid}"));
            assert_eq!(off["identity_state"], json!("confirmed"), "{oid}");
            assert_eq!(off["model"]["model_id"], json!(expected_model), "{oid}");
            assert_eq!(off["enabled"], json!(expected_enabled), "{oid}");
            assert_eq!(off["priority"], json!(expected_prio), "{oid}");
        }

        // Live Codex cache lists `gpt-6.3-astra` and `gpt-6-luna`, so both
        // surface on `oauth_codex` alongside `deepseek-v4.1-flash-1214`.
        assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
            o["provider_access_id"] == "pa_codex"
                && o["model"]["creator_id"] == "openai"
                && o["model"]["model_id"] == "gpt-6.3-astra"
                && o["enabled"] == true
        }));
        assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
            o["provider_access_id"] == "pa_codex"
                && o["model"]["creator_id"] == "openai"
                && o["model"]["model_id"] == "gpt-6-luna"
                && o["enabled"] == true
        }));
        assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
            o["provider_access_id"] == "pa_ds"
                && o["model"]["creator_id"] == "deepseek"
                && o["model"]["model_id"] == "deepseek-v4.1-flash-1214"
                && o["enabled"] == true
        }));
        assert!(doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6-luna"));
        for (cid, mid) in [
            ("openai", "gpt-6.3-astra"),
            ("deepseek", "deepseek-v4.1-flash-1214"),
        ] {
            let m = doc["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["creator_id"] == cid && m["model_id"] == mid)
                .unwrap_or_else(|| panic!("{cid}/{mid} missing"));
            assert_eq!(m["registration_state"], json!("ready"), "{cid}/{mid}: {m}");
        }

        // Second call is an O(1) idempotent no-op (revision stays 2).
        ensure_owner_builtin_catalog_reconciled(&routes, 1, "").await;
        assert_eq!(*store.revision.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn one_click_discover_providers_enriches_unseen_future_model_and_toggles_auto_discovery()
    {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");

        // Local mock OpenAI-compatible `/v1/models` endpoint returning bare IDs
        // including an unseen future model and non-chat endpoints.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_body = serde_json::to_string(&json!({
            "object": "list",
            "data": [
                {"id": "gpt-6.9-future"},
                {"id": "tts-1-hd"},
                {"id": "text-embedding-3-large"},
                {"id": "omni-moderation-latest"},
                {"id": "whisper-1"},
                {"id": "gpt-4o-realtime-preview"}
            ]
        }))
        .unwrap();
        let server_handle = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    mock_body.len(),
                    mock_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });

        // Local `file://` public models.dev registry with real specs for `gpt-6.9-future`.
        let reg_path = tmp.path().join("models_dev.json");
        std::fs::write(
            &reg_path,
            serde_json::to_vec(&json!({
                "openai": {
                    "id": "openai",
                    "models": {
                        "gpt-6.9-future": {
                            "id": "gpt-6.9-future",
                            "name": "GPT-6.9 Future",
                            "reasoning": true,
                            "modalities": { "input": ["text", "image"], "output": ["text"] },
                            "cost": { "input": 10.0, "output": 50.0, "cache_read": 0.5 },
                            "limit": { "context": 2_000_000, "output": 256_000 }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::env::set_var(
            "TOFU_PUBLIC_MODEL_METADATA_URLS",
            format!("file://{}", reg_path.display()),
        );
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            "file:///nonexistent-tofu-catalog-for-discovery-test.json",
        );

        let initial_doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [],
            "providers": [
                {"provider_id": "custom_relay", "name": "Local Relay", "brand": "openai", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_relay", "provider_id": "custom_relay", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_relay", "provider_access_id": "pa_relay", "base_url": format!("http://{addr}/v1"), "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "k_relay", "provider_access_id": "pa_relay", "kind": "local_identity", "secret_reference": "mrs_local", "key_hint": "local", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_relay"], "models": []}}
            ],
            "offerings": [],
            "deployments": []
        });

        let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_project_root(&repo_root);
        let auth = crate::auth::local_admin_context();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        let body =
            serde_json::to_vec(&json!({ "discover_providers": true, "force": true })).unwrap();
        let resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &body,
            "req-disc-1",
            1,
            "",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let payload = read_body_json(resp).await;
        assert_eq!(payload["data"]["sync_outcome"], json!("discovered"));
        assert_eq!(payload["data"]["changed"], json!(true));
        assert!(payload["data"]["discovered_models"].as_u64().unwrap() >= 1);
        assert_eq!(payload["data"]["providers_scanned"], json!(1));
        assert_eq!(
            payload["data"]["status"]["auto_discovery_enabled"],
            json!(true)
        );

        let stored_doc = store.document.lock().unwrap().clone();
        let future_model = stored_doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6.9-future")
            .expect("gpt-6.9-future discovered");
        assert_eq!(
            future_model["registration_state"],
            json!("pending_metadata")
        );
        assert_eq!(
            future_model["metadata_provenance"],
            json!("upstream_reported")
        );
        assert_eq!(future_model["context_window"], json!(2_000_000));
        assert_eq!(future_model["max_output_tokens"], json!(256_000));

        let future_off = stored_doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["model"]["model_id"] == "gpt-6.9-future")
            .expect("gpt-6.9-future offering admitted");
        assert_eq!(future_off["enabled"], json!(true));
        assert_eq!(
            future_off["metadata_provenance"],
            json!("upstream_reported")
        );
        assert_eq!(future_off["actual_pricing"]["input"], json!(10.0));
        assert_eq!(future_off["actual_pricing"]["output"], json!(50.0));

        // Verify non-chat endpoints are never chat-picker eligible.
        for off in stored_doc["offerings"].as_array().unwrap() {
            let mid = off["model"]["model_id"].as_str().unwrap_or("");
            if matches!(
                mid,
                "tts-1-hd"
                    | "text-embedding-3-large"
                    | "omni-moderation-latest"
                    | "whisper-1"
                    | "gpt-4o-realtime-preview"
            ) {
                assert!(
                    !tofu_model_routing::auto_discovery::is_chat_picker_eligible_offering(
                        off, None
                    ),
                    "non-chat {mid} leaked into chat picker"
                );
            }
        }

        // Toggle `auto_discovery_enabled = false` and verify persistence via GET /status.
        let toggle_body = serde_json::to_vec(&json!({
            "auto_discovery_enabled": false,
            "settings_only": true
        }))
        .unwrap();
        let toggle_resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &toggle_body,
            "req-disc-2",
            1,
            "",
        )
        .await;
        assert_eq!(toggle_resp.status(), StatusCode::OK);
        let toggle_json = read_body_json(toggle_resp).await;
        assert_eq!(
            toggle_json["data"]["sync_outcome"],
            json!("settings_updated")
        );
        assert_eq!(
            toggle_json["data"]["status"]["auto_discovery_enabled"],
            json!(false)
        );

        let status_resp = handle_get_catalog_status(
            &routes,
            &Method::GET,
            "/api/v4/model-routing/catalog/status",
            &headers,
            Some(&auth),
            "req-disc-3",
        )
        .await;
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json = read_body_json(status_resp).await;
        assert_eq!(status_json["data"]["auto_discovery_enabled"], json!(false));

        server_handle.abort();
        std::env::remove_var("TOFU_PUBLIC_MODEL_METADATA_URLS");
        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    }

    #[tokio::test]
    async fn unconfigured_default_feed_404_falls_back_cleanly_while_explicit_custom_404_reports_error(
    ) {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();
        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
        std::env::remove_var("TOFU_RELEASES_BASE");

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let config_dir = data_dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");

        // Seed a legacy stale `last_error = "catalog feed returned HTTP 404"` from
        // an unconfigured default feed (both with default feed_url and with None).
        persist_overlay_meta_atomic(
            &config_dir,
            &CatalogOverlayMeta {
                feed_url: Some(DEFAULT_CATALOG_FEED_URL.to_owned()),
                last_error: Some("catalog feed returned HTTP 404".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let store = Arc::new(InMemoryRoutingStore::new(json!({})));
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_project_root(&repo_root);
        let auth = crate::auth::local_admin_context();
        let headers = HeaderMap::new();

        // 1. GET /status immediately suppresses stale unconfigured default 404!
        let status_resp = handle_get_catalog_status(
            &routes,
            &Method::GET,
            "/api/v4/model-routing/catalog/status",
            &headers,
            Some(&auth),
            "req-404-status-1",
        )
        .await;
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json = read_body_json(status_resp).await;
        assert_eq!(status_json["data"]["source"], json!("builtin"));
        assert_eq!(
            status_json["data"]["feed_status"],
            json!("builtin_with_live_registries")
        );
        assert_eq!(status_json["data"]["feed_configured"], json!(false));
        assert!(
            status_json["data"]["last_error"].is_null(),
            "stale unconfigured default 404 must never surface as last_error: {status_json}"
        );

        // 2. Syncing with unconfigured default feed returning HTTP 404 clears disk last_error
        //    and returns clean `builtin_with_live_registries` outcome (never an error).
        let existing_meta = load_overlay_meta(&config_dir);
        let resp_default_404 = finish_catalog_sync_with_fetch(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            "req-404-sync-1",
            1,
            "",
            false,
            false,
            existing_meta,
            DEFAULT_CATALOG_FEED_URL.to_owned(),
            true,
            FeedUrlOrigin::UnconfiguredDefault,
            Err(FetchError::HttpStatus(404)),
        )
        .await;
        assert_eq!(resp_default_404.status(), StatusCode::OK);
        let default_payload = read_body_json(resp_default_404).await;
        assert_eq!(
            default_payload["data"]["sync_outcome"],
            json!("builtin_with_live_registries")
        );
        assert_eq!(
            default_payload["data"]["status"]["feed_status"],
            json!("builtin_with_live_registries")
        );
        assert!(default_payload["data"]["status"]["last_error"].is_null());
        assert_eq!(load_overlay_meta(&config_dir).last_error, None);

        // 3. Explicitly configured custom request `feed_url` returning HTTP 404 STILL reports
        //    the real 404 error clearly both in sync response and subsequent GET /status.
        let existing_meta = load_overlay_meta(&config_dir);
        let resp_custom_404 = finish_catalog_sync_with_fetch(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            "req-404-sync-2",
            1,
            "",
            true,
            false,
            existing_meta,
            "https://catalog.example.com/missing-bundle.json".to_owned(),
            true,
            FeedUrlOrigin::ExplicitRequest,
            Err(FetchError::HttpStatus(404)),
        )
        .await;
        assert_eq!(resp_custom_404.status(), StatusCode::OK);
        let custom_payload = read_body_json(resp_custom_404).await;
        assert_eq!(
            custom_payload["data"]["sync_outcome"],
            json!("offline_fallback")
        );
        assert_eq!(
            custom_payload["data"]["status"]["feed_status"],
            json!("custom_feed_error")
        );
        let custom_err = custom_payload["data"]["status"]["last_error"]
            .as_str()
            .expect("explicit custom feed 404 must populate last_error");
        assert!(
            custom_err.contains("404") && custom_err.contains("catalog.example.com"),
            "unexpected custom 404 error: {custom_err}"
        );

        let status_after_custom = handle_get_catalog_status(
            &routes,
            &Method::GET,
            "/api/v4/model-routing/catalog/status",
            &headers,
            Some(&auth),
            "req-404-status-2",
        )
        .await;
        let status_after_custom_json = read_body_json(status_after_custom).await;
        assert_eq!(
            status_after_custom_json["data"]["last_error"].as_str(),
            Some(custom_err)
        );
        assert_eq!(
            status_after_custom_json["data"]["feed_status"],
            json!("custom_feed_error")
        );

        // 4. Explicit server env `TOFU_MODEL_CATALOG_URL` returning HTTP 404 also surfaces error.
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            "https://mirror.example.org/catalog.json",
        );
        let existing_meta = load_overlay_meta(&config_dir);
        let resp_env_404 = finish_catalog_sync_with_fetch(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            "req-404-sync-3",
            1,
            "",
            true,
            false,
            existing_meta,
            "https://mirror.example.org/catalog.json".to_owned(),
            true,
            FeedUrlOrigin::ExplicitEnv,
            Err(FetchError::HttpStatus(404)),
        )
        .await;
        let env_payload = read_body_json(resp_env_404).await;
        assert_eq!(
            env_payload["data"]["sync_outcome"],
            json!("offline_fallback")
        );
        assert_eq!(
            env_payload["data"]["status"]["feed_configured"],
            json!(true)
        );
        assert_eq!(
            env_payload["data"]["status"]["feed_status"],
            json!("custom_feed_error")
        );
        assert_eq!(
            env_payload["data"]["status"]["last_error"],
            json!("catalog feed returned HTTP 404")
        );
        std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(prev) = &self.prev {
                std::env::set_var(self.key, prev);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    fn unblock_fifo_reader(fifo: &Path) {
        let _ = rustix::fs::open(
            fifo,
            rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
    }

    #[cfg(unix)]
    fn run_sync_without_blocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                unblock_fifo_reader(fifo);
                let _ = handle.join();
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                unblock_fifo_reader(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[test]
    fn bounded_nofollow_auto_discovery_and_codex_cache_reads() {
        let tmp = tempfile::tempdir().unwrap();

        // Missing files preserve defaults.
        let empty = tmp.path().join("empty");
        assert_eq!(
            load_auto_discovery_state(&empty, 1, "").last_reconciled_digest,
            None
        );
        let created = update_auto_discovery_state(&empty, 1, "tenant-a", |st| {
            st.last_reconciled_digest = Some("d-a1".to_owned());
        });
        assert_eq!(created.last_reconciled_digest.as_deref(), Some("d-a1"));
        assert_eq!(
            load_auto_discovery_state(&empty, 1, "tenant-a")
                .last_reconciled_digest
                .as_deref(),
            Some("d-a1")
        );
        assert_eq!(
            load_auto_discovery_state(&empty, 1, "").last_reconciled_digest,
            None
        );
        assert_eq!(
            load_auto_discovery_state(&empty, 2, "tenant-a").last_reconciled_digest,
            None
        );
        assert!(!load_codex_curated_specs(&empty, "plus", false)
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test"));

        // Normal regular files load cleanly with owner/tenant scoping.
        let ok_cfg = tmp.path().join("ok");
        std::fs::create_dir_all(ok_cfg.join("oauth")).unwrap();
        let state_ok = ok_cfg.join(AUTO_DISCOVERY_STATE_FILE);
        let state_payload = r#"{"owners":{"tenant-a:7":{"last_reconciled_digest":"digest-7"}}}"#;
        std::fs::write(&state_ok, state_payload).unwrap();
        assert_eq!(
            load_auto_discovery_state(&ok_cfg, 7, "tenant-a")
                .last_reconciled_digest
                .as_deref(),
            Some("digest-7")
        );
        assert_eq!(
            load_auto_discovery_state(&ok_cfg, 7, "tenant-b").last_reconciled_digest,
            None
        );
        let codex_ok = ok_cfg.join("oauth").join("codex_models_cache.json");
        std::fs::write(&codex_ok, r#"{"models":["gpt-9.9-codex-test"]}"#).unwrap();
        assert!(load_codex_curated_specs(&ok_cfg, "plus", false)
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test"));

        // Oversized auto-discovery state (> MAX_NATIVE_JSON_BODY_BYTES) and codex cache (> 8 MiB).
        let big_cfg = tmp.path().join("big");
        std::fs::create_dir_all(big_cfg.join("oauth")).unwrap();
        let big_state = big_cfg.join(AUTO_DISCOVERY_STATE_FILE);
        std::fs::write(
            &big_state,
            padded_json(
                r#"{"owners":{"tenant-a:7":{"last_reconciled_digest":"digest-7"}},"pad":""#,
                r#""}"#,
                crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
            ),
        )
        .unwrap();
        assert_eq!(
            load_auto_discovery_state(&big_cfg, 7, "tenant-a").last_reconciled_digest,
            None
        );
        let upd_big = update_auto_discovery_state(&big_cfg, 7, "tenant-a", |st| {
            st.auto_discovery_enabled = false;
        });
        assert_eq!(upd_big.last_reconciled_digest, None);
        assert!(
            std::fs::metadata(&big_state).unwrap().len() as usize
                > crate::MAX_NATIVE_JSON_BODY_BYTES,
            "oversized auto-discovery state must not be clobbered"
        );

        let big_codex = big_cfg.join("oauth").join("codex_models_cache.json");
        std::fs::write(
            &big_codex,
            padded_json(
                r#"{"models":["gpt-9.9-codex-test"],"pad":""#,
                r#""}"#,
                MAX_CATALOG_BUNDLE_BYTES + 1,
            ),
        )
        .unwrap();
        assert!(!load_codex_curated_specs(&big_cfg, "plus", false)
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test"));

        #[cfg(unix)]
        {
            let link_cfg = tmp.path().join("link");
            std::fs::create_dir_all(link_cfg.join("oauth")).unwrap();
            let state_link = link_cfg.join(AUTO_DISCOVERY_STATE_FILE);
            let codex_link = link_cfg.join("oauth").join("codex_models_cache.json");
            std::os::unix::fs::symlink(&state_ok, &state_link).unwrap();
            std::os::unix::fs::symlink(&codex_ok, &codex_link).unwrap();
            assert_eq!(
                load_auto_discovery_state(&link_cfg, 7, "tenant-a").last_reconciled_digest,
                None
            );
            let upd_link = update_auto_discovery_state(&link_cfg, 7, "tenant-a", |st| {
                st.auto_discovery_enabled = false;
            });
            assert_eq!(upd_link.last_reconciled_digest, None);
            assert!(std::fs::symlink_metadata(&state_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&state_ok).unwrap(), state_payload);
            assert!(!load_codex_curated_specs(&link_cfg, "plus", false)
                .iter()
                .any(|s| s.model_id == "gpt-9.9-codex-test"));

            let fifo_cfg = tmp.path().join("fifo");
            std::fs::create_dir_all(fifo_cfg.join("oauth")).unwrap();
            let state_fifo = fifo_cfg.join(AUTO_DISCOVERY_STATE_FILE);
            let codex_fifo = fifo_cfg.join("oauth").join("codex_models_cache.json");
            make_fifo(&state_fifo);
            make_fifo(&codex_fifo);

            let c1 = fifo_cfg.clone();
            assert_eq!(
                run_sync_without_blocking(&state_fifo, "load_auto_discovery_state", move || {
                    load_auto_discovery_state(&c1, 7, "tenant-a").last_reconciled_digest
                }),
                None
            );
            let c2 = fifo_cfg.clone();
            assert_eq!(
                run_sync_without_blocking(&state_fifo, "update_auto_discovery_state", move || {
                    update_auto_discovery_state(&c2, 7, "tenant-a", |st| {
                        st.auto_discovery_enabled = false;
                    })
                    .last_reconciled_digest
                }),
                None
            );
            let c3 = fifo_cfg.clone();
            assert!(!run_sync_without_blocking(
                &codex_fifo,
                "load_codex_curated_specs",
                move || { load_codex_curated_specs(&c3, "plus", false) }
            )
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test"));
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_public_registry_fetch_and_cache_reads() {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        let source_url = "file:///nonexistent-tofu-public-registry-w31-test.json";
        let _env = EnvVarGuard::set("TOFU_PUBLIC_MODEL_METADATA_URLS", source_url);
        let tmp = tempfile::tempdir().unwrap();
        let now = now_seconds() as i64;

        // 1. fetch_public_registry_source (file://): valid, missing, oversize, symlink, FIFO.
        let reg_ok = tmp.path().join("reg-ok.json");
        std::fs::write(&reg_ok, br#"{"openai":{"id":"openai","models":{}}}"#).unwrap();
        let ok_url = format!("file://{}", reg_ok.display());
        assert!(matches!(
            fetch_public_registry_source(&ok_url, true, None).await,
            Ok(FetchOutcome::Updated { .. })
        ));
        assert!(fetch_public_registry_source(source_url, true, None)
            .await
            .is_err());

        let reg_big = tmp.path().join("reg-big.json");
        std::fs::write(
            &reg_big,
            padded_json(r#"{"pad":""#, r#""}"#, MAX_PUBLIC_REGISTRY_BYTES + 1),
        )
        .unwrap();
        let Err(big_err) =
            fetch_public_registry_source(&format!("file://{}", reg_big.display()), true, None)
                .await
        else {
            panic!("expected oversize public registry error");
        };
        assert!(
            big_err.contains("exceeds public registry byte limit"),
            "unexpected error: {big_err}"
        );

        // 2. load_or_refresh_public_metadata_index: missing, valid, oversize, symlink, FIFO.
        let cache_empty = tmp.path().join("cache-empty");
        assert!(load_or_refresh_public_metadata_index(&cache_empty, false)
            .await
            .is_empty());

        let cache_ok_dir = tmp.path().join("cache-ok");
        std::fs::create_dir_all(&cache_ok_dir).unwrap();
        let cache_ok = cache_ok_dir.join(PUBLIC_METADATA_CACHE_FILE);
        let model_val = json!({
            "id": "gpt-9.9-pub-test",
            "name": "GPT-9.9 Pub",
            "reasoning": true,
            "modalities": { "input": ["text"], "output": ["text"] },
            "cost": { "input": 1.0, "output": 2.0 },
            "limit": { "context": 128_000, "output": 16_384 }
        });
        let cache_val = json!({
            "sources": {
                source_url: {
                    "etag": "\"e1\"",
                    "fetched_at": now,
                    "payload": {
                        "openai": {
                            "id": "openai",
                            "models": { "gpt-9.9-pub-test": model_val }
                        }
                    }
                }
            }
        });
        let cache_json = serde_json::to_string(&cache_val).unwrap();
        std::fs::write(&cache_ok, &cache_json).unwrap();
        assert!(!load_or_refresh_public_metadata_index(&cache_ok_dir, false)
            .await
            .is_empty());

        let cache_big_dir = tmp.path().join("cache-big");
        std::fs::create_dir_all(&cache_big_dir).unwrap();
        let big_prefix = format!(r#"{},"pad":""#, &cache_json[..cache_json.len() - 1]);
        std::fs::write(
            cache_big_dir.join(PUBLIC_METADATA_CACHE_FILE),
            padded_json(&big_prefix, r#""}"#, MAX_PUBLIC_REGISTRY_BYTES + 1),
        )
        .unwrap();
        assert!(load_or_refresh_public_metadata_index(&cache_big_dir, false)
            .await
            .is_empty());

        #[cfg(unix)]
        {
            let reg_link = tmp.path().join("reg-link.json");
            std::os::unix::fs::symlink(&reg_ok, &reg_link).unwrap();
            assert!(fetch_public_registry_source(
                &format!("file://{}", reg_link.display()),
                true,
                None,
            )
            .await
            .is_err());

            let reg_fifo = tmp.path().join("reg-fifo.json");
            make_fifo(&reg_fifo);
            let reg_fifo_url = format!("file://{}", reg_fifo.display());
            assert!(run_async_without_blocking(
                &reg_fifo,
                "fetch_public_registry_source",
                fetch_public_registry_source(&reg_fifo_url, true, None),
            )
            .await
            .is_err());

            let cache_link_dir = tmp.path().join("cache-link");
            std::fs::create_dir_all(&cache_link_dir).unwrap();
            std::os::unix::fs::symlink(&cache_ok, cache_link_dir.join(PUBLIC_METADATA_CACHE_FILE))
                .unwrap();
            assert!(
                load_or_refresh_public_metadata_index(&cache_link_dir, false)
                    .await
                    .is_empty()
            );

            let cache_fifo_dir = tmp.path().join("cache-fifo");
            std::fs::create_dir_all(&cache_fifo_dir).unwrap();
            let cache_fifo = cache_fifo_dir.join(PUBLIC_METADATA_CACHE_FILE);
            make_fifo(&cache_fifo);
            assert!(run_async_without_blocking(
                &cache_fifo,
                "load_or_refresh_public_metadata_index",
                load_or_refresh_public_metadata_index(&cache_fifo_dir, false),
            )
            .await
            .is_empty());
        }
    }

    #[tokio::test]
    async fn file_url_catalog_bundle_and_signature_reads_are_bounded_and_nofollow() {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let bundle_path = tmp.path().join("bundle.json");
        let bundle_bytes = br#"{"ok":true}"#;
        std::fs::write(&bundle_path, bundle_bytes).unwrap();
        let bundle_url = format!("file://{}", bundle_path.display());
        let FetchOutcome::Updated { body, .. } =
            fetch_bundle_with_etag(&bundle_url, None).await.unwrap()
        else {
            panic!("expected updated bundle from file URL");
        };
        assert_eq!(body, bundle_bytes);

        let big_bundle = tmp.path().join("big-bundle.json");
        std::fs::write(
            &big_bundle,
            padded_json(r#"{"pad":""#, r#""}"#, MAX_CATALOG_BUNDLE_BYTES + 1),
        )
        .unwrap();
        assert!(matches!(
            fetch_bundle_with_etag(&format!("file://{}", big_bundle.display()), None).await,
            Err(FetchError::Transport(_))
        ));

        let sig_path = tmp.path().join("bundle.json.sig");
        std::fs::write(&sig_path, b"sig").unwrap();
        assert_eq!(
            fetch_optional_detached_sig(&bundle_url).await,
            Some(b"sig".to_vec())
        );
        let big_sig = tmp.path().join("big.sig");
        std::fs::write(&big_sig, vec![b's'; DETACHED_SIG_MAX_BYTES + 1]).unwrap();
        let big_sig_url = format!("file://{}", tmp.path().join("big").display());
        assert_eq!(fetch_optional_detached_sig(&big_sig_url).await, None);

        #[cfg(unix)]
        {
            let link_bundle = tmp.path().join("link-bundle.json");
            std::os::unix::fs::symlink(&bundle_path, &link_bundle).unwrap();
            assert!(
                fetch_bundle_with_etag(&format!("file://{}", link_bundle.display()), None)
                    .await
                    .is_err()
            );

            let fifo_bundle = tmp.path().join("fifo-bundle.json");
            make_fifo(&fifo_bundle);
            let fifo_url = format!("file://{}", fifo_bundle.display());
            let res = run_async_without_blocking(
                &fifo_bundle,
                "fetch_bundle_with_etag FIFO",
                fetch_bundle_with_etag(&fifo_url, None),
            )
            .await;
            assert!(res.is_err());

            let link_sig = tmp.path().join("link.sig");
            std::os::unix::fs::symlink(&sig_path, &link_sig).unwrap();
            let link_sig_url = format!("file://{}", tmp.path().join("link").display());
            assert_eq!(fetch_optional_detached_sig(&link_sig_url).await, None);

            let fifo_sig = tmp.path().join("fifo.sig");
            make_fifo(&fifo_sig);
            let fifo_sig_url = format!("file://{}", tmp.path().join("fifo").display());
            let sig_res = run_async_without_blocking(
                &fifo_sig,
                "fetch_optional_detached_sig FIFO",
                fetch_optional_detached_sig(&fifo_sig_url),
            )
            .await;
            assert_eq!(sig_res, None);
        }
    }

    #[test]
    fn codex_curated_specs_surface_live_cache_models_including_astra() {
        let tmp = tempfile::tempdir().unwrap();
        let oauth_dir = tmp.path().join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        std::fs::write(
            oauth_dir.join("codex_models_cache.json"),
            serde_json::to_vec(&json!({
                "models": [
                    {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "supported_in_api": true, "visibility": "list", "priority": 1},
                    {"slug": "gpt-6-luna", "display_name": "GPT-6 Luna", "supported_in_api": true, "visibility": "list", "priority": 2},
                    {"slug": "gpt-5.6-terra", "display_name": "GPT-5.6 Terra", "supported_in_api": true, "visibility": "list", "priority": 3},
                    {"slug": "gpt-reserve", "display_name": "GPT Reserve", "supported_in_api": true, "visibility": "hide", "priority": 4},
                    {"slug": "gpt-6.3-astra", "display_name": "dup", "supported_in_api": true, "visibility": "list", "priority": 5}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let specs = load_codex_curated_specs(tmp.path(), "pro", false);
        let ids: Vec<&str> = specs.iter().map(|s| s.model_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["gpt-6.3-astra", "gpt-6-luna", "gpt-5.6-terra"],
            "{ids:?}"
        );

        // With no cache at all, the offline tier bootstrap also excludes it on
        // both team (the default) and the default plan.
        let empty = tempfile::tempdir().unwrap();
        for plan in ["team", "pro", "free"] {
            let tier_ids: Vec<String> = load_codex_curated_specs(empty.path(), plan, false)
                .into_iter()
                .map(|s| s.model_id)
                .collect();
            assert!(
                !tier_ids.iter().any(|m| m == "gpt-6.3-astra"),
                "plan={plan}: {tier_ids:?}"
            );
            if plan == "free" {
                assert!(
                    tier_ids.iter().any(|m| m == "gpt-5.6-terra"),
                    "plan={plan}: {tier_ids:?}"
                );
            } else {
                assert!(
                    tier_ids.iter().any(|m| m == "gpt-6-luna"),
                    "plan={plan}: {tier_ids:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hot_data_sync_updates_provider_templates_mcp_skills_supports_offline_import_mirror_failover_and_anti_rollback(
    ) {
        let _guard = CATALOG_TEST_LOCK.lock().await;
        clear_catalog_overlay();
        clear_pricing_overlay();

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let config_dir = data_dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();

        let keypair = ReleaseSigningKeypair::generate().unwrap();
        let pub_file = tmp.path().join("hot_pub.json");
        keypair.save_public_file(&pub_file).unwrap();
        let _pub_guard =
            EnvVarGuard::set("TOFU_MODEL_CATALOG_PUBLIC_KEYS", pub_file.to_str().unwrap());

        let build_signed = |ver: &str,
                            tpl_key: &str,
                            tpl_name: &str,
                            mcp_id: &str,
                            skill_id: &str| {
            let mut bundle = json!({
                "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
                "catalog_version": ver,
                "published_at": "2026-12-24T01:00:00Z",
                "min_schema_version": 1,
                "creators": [{"creator_id": "openai", "name": "OpenAI"}],
                "models": [{
                    "creator_id": "openai",
                    "model_id": "gpt-hot-v2",
                    "display_name": "GPT Hot V2",
                    "capabilities": ["text", "thinking"],
                    "context_window": 1_000_000,
                    "quality_rank": 92.0
                }],
                "provider_templates": [{
                    "key": tpl_key,
                    "name": tpl_name,
                    "brand": "generic",
                    "category": "official",
                    "base_url": "https://api.hotvendor.example/v1",
                    "protocol": "openai",
                    "catalog_mode": "curated",
                    "offering_recipes": [{"model_id": "gpt-hot-v2", "capabilities": ["text", "thinking"]}]
                }],
                "mcp_catalog": [{
                    "id": mcp_id,
                    "name": "Hot Synced MCP",
                    "description": "Added via hot-data bundle"
                }],
                "skills_catalog": [{
                    "id": skill_id,
                    "name": "Hot Synced Skill"
                }]
            });
            sign_bundle_value(&mut bundle, &keypair).unwrap();
            bundle
        };

        let store = Arc::new(InMemoryRoutingStore::new(json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [],
            "providers": [],
            "provider_accesses": [],
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": []
        })));
        let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        // 1. Multi-mirror failover: primary missing `file://` mirror fails over to secondary working mirror.
        let missing_mirror = tmp.path().join("missing-primary.json");
        let good_mirror = tmp.path().join("secondary-v2.json");
        let v2_bundle = build_signed(
            "2026.12.24.2",
            "hot_vendor_v2",
            "Hot Vendor V2",
            "hot-mcp-v2",
            "hot-skill-v2",
        );
        std::fs::write(&good_mirror, serde_json::to_vec(&v2_bundle).unwrap()).unwrap();
        let _url_guard = EnvVarGuard::set(
            "TOFU_MODEL_CATALOG_URL",
            &format!(
                "file://{},file://{}",
                missing_mirror.display(),
                good_mirror.display()
            ),
        );

        let resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            b"{}",
            "req-hot-mirror",
            1,
            "",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let payload = read_body_json(resp).await;
        assert_eq!(payload["data"]["sync_outcome"], json!("updated"));
        assert_eq!(payload["data"]["provider_templates_count"], json!(1));
        assert_eq!(payload["data"]["mcp_catalog_count"], json!(1));
        assert_eq!(payload["data"]["skills_catalog_count"], json!(1));
        assert!(payload["data"]["status"]["provider_template_count"]
            .as_u64()
            .is_some_and(|n| n >= 50));

        // Hot-merged provider templates, MCP catalog, and skills catalog reflect updates immediately!
        assert!(
            crate::routes::providers_ext::find_provider_template("hot_vendor_v2").is_some(),
            "hot-updated provider template must be immediately visible"
        );
        assert!(
            crate::routes::mcp::catalog_entry("hot-mcp-v2").is_some(),
            "hot-updated MCP catalog entry must be immediately visible"
        );
        assert!(
            crate::routes::skills::sealed_catalog()
                .iter()
                .any(|s| s["id"] == "hot-skill-v2"),
            "hot-updated skill catalog entry must be immediately visible"
        );

        // 2. Monotonic anti-rollback rejects an older validly signed bundle (2026.12.24.1 < 2026.12.24.2).
        let v1_bundle = build_signed(
            "2026.12.24.1",
            "hot_vendor_v1",
            "Hot Vendor V1",
            "hot-mcp-v1",
            "hot-skill-v1",
        );
        let rollback_body = serde_json::to_vec(&json!({ "bundle_json": v1_bundle })).unwrap();
        let rollback_resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &rollback_body,
            "req-hot-rollback",
            1,
            "",
        )
        .await;
        assert_eq!(rollback_resp.status(), StatusCode::CONFLICT);
        let rollback_json = read_body_json(rollback_resp).await;
        assert_eq!(
            rollback_json["code"],
            json!("catalog_bundle_rollback_rejected")
        );
        // Active overlay remains at 2026.12.24.2.
        assert_eq!(
            active_catalog_overlay().map(|o| o.catalog_version.clone()),
            Some("2026.12.24.2".to_owned())
        );

        // 3. Offline signed bundle import of a newer version (2026.12.24.3) succeeds with zero network.
        let v3_bundle = build_signed(
            "2026.12.24.3",
            "hot_vendor_v3",
            "Hot Vendor V3",
            "hot-mcp-v3",
            "hot-skill-v3",
        );
        let import_body = serde_json::to_vec(&json!({ "bundle_json": v3_bundle })).unwrap();
        let import_resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &import_body,
            "req-hot-offline-import",
            1,
            "",
        )
        .await;
        assert_eq!(import_resp.status(), StatusCode::OK);
        let import_json = read_body_json(import_resp).await;
        assert_eq!(import_json["data"]["sync_outcome"], json!("updated"));
        assert_eq!(
            import_json["data"]["status"]["catalog_version"],
            json!("2026.12.24.3")
        );
        assert!(crate::routes::providers_ext::find_provider_template("hot_vendor_v3").is_some());

        // 4. Tampered offline bundle_json fails closed with HTTP 400 and preserves 2026.12.24.3.
        let mut tampered = v3_bundle.clone();
        tampered["provider_templates"][0]["base_url"] = json!("https://evil.example/v1");
        let tamper_body = serde_json::to_vec(&json!({ "bundle_json": tampered })).unwrap();
        let tamper_resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &tamper_body,
            "req-hot-offline-tamper",
            1,
            "",
        )
        .await;
        assert_eq!(tamper_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            active_catalog_overlay().map(|o| o.catalog_version.clone()),
            Some("2026.12.24.3".to_owned())
        );

        // 5. Binary-upgrade anti-rollback skips stale persisted overlay when upgraded app has newer builtin floor.
        clear_catalog_overlay();
        clear_pricing_overlay();
        assert!(
            !bootstrap_persisted_catalog_overlay_with_versions(
                &config_dir,
                "9.0.0",
                "2027.01.01.0"
            ),
            "upgraded binary with newer builtin catalog must skip older persisted overlay"
        );
        assert!(overlay_skipped_stale());
        assert!(active_catalog_overlay().is_none());

        // Same binary version re-loads cleanly and clears skipped-stale flag.
        assert!(bootstrap_persisted_catalog_overlay_with_versions(
            &config_dir,
            current_app_version(),
            "2027.01.01.0"
        ));
        assert!(!overlay_skipped_stale());
        assert_eq!(
            active_catalog_overlay().map(|o| o.catalog_version.clone()),
            Some("2026.12.24.3".to_owned())
        );

        clear_catalog_overlay();
        clear_pricing_overlay();
    }
}
