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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_core_utils::catalog_bundle::{
    load_and_verify_persisted_overlay, load_overlay_meta, load_trusted_catalog_keys,
    persist_overlay_meta_atomic, persist_verified_overlay_atomic, verify_bundle_bytes,
    CatalogBundleError, CatalogOverlayMeta, VerifiedCatalogBundle,
    SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
};
use tofu_core_utils::pricing::{effective_pricing_tables, install_pricing_overlay};
use tofu_model_routing::catalog_overlay::{
    active_catalog_overlay, install_catalog_overlay, reconcile_document_with_catalog_overlay,
    CatalogOverlay,
};

use crate::auth::AuthContext;
use crate::routes::http_client::{
    request_bytes_public_validated_redirects, validate_public_https_fetch_url_async,
};
use crate::routes::providers_ext::{commit_candidate_document, load_authority_document};
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_problem_with_code, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;

const DEFAULT_CATALOG_FEED_URL: &str =
    "https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json";
const CATALOG_FETCH_TIMEOUT_SECS: u64 = 20;
const MAX_CATALOG_BUNDLE_BYTES: usize = 8 * 1024 * 1024;
const DETACHED_SIG_MAX_BYTES: usize = 16 * 1024;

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

fn resolve_status_feed_url(meta: &CatalogOverlayMeta) -> Option<String> {
    if let Some(env_url) = env_non_empty("TOFU_MODEL_CATALOG_URL") {
        if let Ok(valid) = validate_feed_url_syntax(&env_url, true) {
            return Some(valid);
        }
    }
    if let Some(saved) = meta
        .feed_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(valid) = validate_feed_url_syntax(saved, false) {
            return Some(valid);
        }
    }
    if let Some(base) = env_non_empty("TOFU_RELEASES_BASE") {
        let candidate = format!(
            "{}/latest/download/model-catalog-bundle.json",
            base.trim_end_matches('/')
        );
        if let Ok(valid) = validate_feed_url_syntax(&candidate, false) {
            return Some(valid);
        }
    }
    Some(DEFAULT_CATALOG_FEED_URL.to_owned())
}

async fn resolve_feed_url_for_sync(
    explicit: Option<&str>,
    meta: &CatalogOverlayMeta,
) -> Result<(String, bool), String> {
    if let Some(url) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_feed_url_async(url, FeedUrlTrust::HttpBody).await?;
        return Ok((validated, true));
    }
    if let Some(env_url) = env_non_empty("TOFU_MODEL_CATALOG_URL") {
        let validated = validate_feed_url_async(&env_url, FeedUrlTrust::ServerEnv).await?;
        let persistable = !validated.starts_with("file://");
        return Ok((validated, persistable));
    }
    if let Some(saved) = meta
        .feed_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(valid) = validate_feed_url_async(saved, FeedUrlTrust::PublicHttps).await {
            return Ok((valid, true));
        }
    }
    if let Some(base) = env_non_empty("TOFU_RELEASES_BASE") {
        let candidate = format!(
            "{}/latest/download/model-catalog-bundle.json",
            base.trim_end_matches('/')
        );
        let validated = validate_feed_url_async(&candidate, FeedUrlTrust::PublicHttps).await?;
        return Ok((validated, true));
    }
    Ok((DEFAULT_CATALOG_FEED_URL.to_owned(), true))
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
/// exists, verify its Ed25519 signature against the trusted key ring and hot-
/// install both pricing and routing overlays into memory. On missing file or
/// verification failure, safely keeps the built-in catalog.
pub fn bootstrap_persisted_catalog_overlay(config_dir: &Path) -> bool {
    let trusted = match load_trusted_catalog_keys(None) {
        Ok(keys) => keys,
        Err(err) => {
            eprintln!("[catalog-sync] failed to load trusted catalog public keys: {err}");
            return false;
        }
    };
    match load_and_verify_persisted_overlay(config_dir, &trusted) {
        Ok(Some((verified, _meta))) => match apply_verified_bundle_to_memory(&verified) {
            Ok(_) => true,
            Err(err) => {
                eprintln!(
                    "[catalog-sync] persisted overlay {} failed activation: {err}",
                    verified.catalog_version
                );
                false
            }
        },
        Ok(None) => false,
        Err(err) => {
            eprintln!(
                "[catalog-sync] persisted catalog overlay rejected (falling back to builtin): {err}"
            );
            false
        }
    }
}

fn builtin_catalog_counts(routes: &NativeRoutes) -> (usize, usize) {
    let defaults_count = crate::routes::model_routing::projection_inputs(routes)
        .defaults
        .exact
        .len();
    let pricing_count = effective_pricing_tables()
        .get("model_pricing")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    (defaults_count, pricing_count)
}

pub(crate) fn build_catalog_sync_status(routes: &NativeRoutes) -> Value {
    let config_dir = routes.config_dir();
    let meta = load_overlay_meta(&config_dir);
    let active = active_catalog_overlay();
    let (builtin_models, effective_pricing_count) = builtin_catalog_counts(routes);
    let feed_url = resolve_status_feed_url(&meta);

    if let Some(overlay) = active {
        json!({
            "source": "cloud_overlay",
            "catalog_version": overlay.catalog_version,
            "published_at": overlay.published_at,
            "synced_at": meta.synced_at,
            "etag": meta.etag,
            "feed_url": meta.feed_url.or(feed_url),
            "verified_key_id": overlay.verified_key_id,
            "signature_verified": true,
            "supported_schema_version": SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
            "model_count": overlay.models.len(),
            "pricing_count": effective_pricing_count,
            "last_error": meta.last_error,
        })
    } else {
        json!({
            "source": "builtin",
            "catalog_version": Value::Null,
            "published_at": Value::Null,
            "synced_at": meta.synced_at,
            "etag": meta.etag,
            "feed_url": meta.feed_url.or(feed_url),
            "verified_key_id": Value::Null,
            "signature_verified": false,
            "supported_schema_version": SUPPORTED_CATALOG_BUNDLE_SCHEMA_VERSION,
            "model_count": builtin_models,
            "pricing_count": effective_pricing_count,
            "last_error": meta.last_error,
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
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let data = build_catalog_sync_status(routes);
    v4_conditional_read_response(method, headers, &data, request_id)
}

enum FetchOutcome {
    NotModified { etag: Option<String> },
    Updated { body: Vec<u8>, etag: Option<String> },
}

async fn fetch_bundle_with_etag(
    url: &str,
    if_none_match: Option<&str>,
) -> Result<FetchOutcome, String> {
    if let Some(path) = file_url_to_path(url) {
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if meta.len() as usize > MAX_CATALOG_BUNDLE_BYTES {
            return Err(format!(
                "{} exceeds {MAX_CATALOG_BUNDLE_BYTES}-byte catalog limit",
                path.display()
            ));
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("read {}: {e}", path.display()))?;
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
    .map_err(|e| format!("catalog feed fetch failed: {}", e.detail))?;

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
        return Err(format!("catalog feed returned HTTP {}", response.status));
    }
    Ok(FetchOutcome::Updated {
        body: response.body,
        etag: resp_etag,
    })
}

async fn fetch_optional_detached_sig(feed_url: &str) -> Option<Vec<u8>> {
    let sig_url = format!("{feed_url}.sig");
    if let Some(path) = file_url_to_path(&sig_url) {
        let meta = tokio::fs::metadata(&path).await.ok()?;
        if meta.len() as usize > DETACHED_SIG_MAX_BYTES {
            return None;
        }
        return tokio::fs::read(&path).await.ok();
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
    let explicit_feed = parsed
        .get("feed_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let config_dir = routes.config_dir();
    let existing_meta = load_overlay_meta(&config_dir);
    let (feed_url, persistable_feed_url) =
        match resolve_feed_url_for_sync(explicit_feed, &existing_meta).await {
            Ok(resolved) => resolved,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        };

    let if_none_match = if force {
        None
    } else if existing_meta.feed_url.as_deref() == Some(feed_url.as_str())
        || (!persistable_feed_url && existing_meta.etag.is_some())
    {
        existing_meta.etag.as_deref()
    } else {
        None
    };

    let now = now_seconds() as i64;
    let fetched = match fetch_bundle_with_etag(&feed_url, if_none_match).await {
        Ok(outcome) => outcome,
        Err(err_msg) => {
            // Offline / unreachable fallback: keep active verified overlay or builtin intact,
            // and NEVER overwrite the persisted `feed_url` with an untrusted/failed URL.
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
            let status = build_catalog_sync_status(routes);
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "offline_fallback",
                    "changed": false,
                    "upgraded_models": 0,
                    "confirmed_offerings": 0,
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
            let status = build_catalog_sync_status(routes);
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "not_modified",
                    "changed": false,
                    "upgraded_models": 0,
                    "confirmed_offerings": 0,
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
            let detached_sig = if bundle_has_inline_signature(&raw_bytes) {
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
                    Some(feed_url)
                } else {
                    existing_meta.feed_url
                },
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

            // Idempotently reconcile the owner's model-routing v2 authority without
            // overwriting user switches, priorities, credentials, or revocations.
            let mut upgraded_models = 0usize;
            let mut confirmed_offerings = 0usize;
            let mut committed_revision: Option<i64> = None;

            if let Ok((current_rev, current_doc)) =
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

            routes.notify_model_routing_changed(owner);
            let status = build_catalog_sync_status(routes);
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "sync_outcome": "updated",
                    "changed": true,
                    "upgraded_models": upgraded_models,
                    "confirmed_offerings": confirmed_offerings,
                    "revision": committed_revision,
                    "status": status,
                }),
                request_id,
            )
        }
    }
}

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

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        let _guard = ENV_LOCK.lock().await;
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
        let _guard = ENV_LOCK.lock().await;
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
}
