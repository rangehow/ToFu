//! Shared HTTP probe, expiring token cache, and session readiness helpers for
//! native channel bridges (`feishu_bridge`, `qq_bridge`, `telegram_bridge`, etc.).

use serde_json::{Map, Value};
use std::future::Future;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::routes::now_seconds;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeProbeError {
    AuthFailed(String),
    Unavailable(String),
}

/// Parse an upstream HTTP response body as JSON while distinguishing non-JSON
/// proxy/CDN/captive-portal pages from genuine credential rejections.
/// A non-JSON response (even with HTTP 200) ALWAYS classifies as `Unavailable`,
/// never `AuthFailed`, so transient proxy HTML pages never force `needs_login`.
pub fn parse_upstream_json(
    body: &[u8],
    status: u16,
    label: &str,
) -> Result<Value, BridgeProbeError> {
    serde_json::from_slice::<Value>(body).map_err(|_| {
        let preview: String = String::from_utf8_lossy(body)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect();
        if preview.is_empty() {
            BridgeProbeError::Unavailable(format!(
                "{label} returned empty non-JSON response (HTTP {status})"
            ))
        } else {
            BridgeProbeError::Unavailable(format!(
                "{label} returned non-JSON response (HTTP {status}): {preview}"
            ))
        }
    })
}

/// Check whether a channel account has `enabled: true`, a non-empty vault
/// credential name, and (when `require_app_id` is set) a non-empty `appId`.
pub fn account_ready_for_session(account: &Map<String, Value>, require_app_id: bool) -> bool {
    let enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_app_id = !require_app_id
        || account
            .get("appId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
    let has_cred = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    enabled && has_app_id && has_cred
}

#[derive(Default)]
struct CachedToken {
    token: Option<String>,
    expires_at_s: f64,
}

/// Per-owner expiring access-token cache shared by OAuth/bot-token bridges.
#[derive(Clone, Default)]
pub struct ExpiringTokenCache {
    inner: Arc<Mutex<CachedToken>>,
}

impl ExpiringTokenCache {
    pub async fn get_or_refresh<E, Fut, F>(
        &self,
        refresh_lead_s: f64,
        fetch: F,
    ) -> Result<String, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(String, f64), E>>,
    {
        let mut guard = self.inner.lock().await;
        let now = now_seconds();
        if let Some(ref tok) = guard.token {
            if now < guard.expires_at_s - refresh_lead_s {
                return Ok(tok.clone());
            }
        }
        let (tok, expires_in) = fetch().await?;
        guard.token = Some(tok.clone());
        guard.expires_at_s = now + expires_in;
        Ok(tok)
    }

    pub async fn forget(&self) {
        let mut guard = self.inner.lock().await;
        guard.token = None;
        guard.expires_at_s = 0.0;
    }
}
