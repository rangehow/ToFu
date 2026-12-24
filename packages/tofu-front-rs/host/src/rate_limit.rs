//! Per-API-key RPM (requests per minute) and TPD (tokens per UTC day) rate
//! limiter driven directly by `AuthContext.rate_limit_rpm` and
//! `AuthContext.rate_limit_tpd` (0 = unlimited).
//!
//! Window durations are exact calendar/protocol units (60 seconds per minute,
//! UTC calendar day `YYYY-MM-DD`), introducing zero arbitrary tuning knobs.

use crate::auth::AuthContext;
use crate::BoxBody;
use bytes::Bytes;
use chrono::{TimeZone, Utc};
use http::{HeaderValue, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const RPM_WINDOW_SECS: f64 = 60.0;

#[derive(Clone, Debug, Default)]
pub struct RateLimitHeaders {
    pub limit_requests: Option<u64>,
    pub remaining_requests: Option<u64>,
    pub reset_requests_secs: Option<u64>,
    pub limit_tokens: Option<u64>,
    pub remaining_tokens: Option<u64>,
    pub reset_tokens_secs: Option<u64>,
    pub retry_after_secs: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum RateLimitDecision {
    Allowed(RateLimitHeaders),
    Exceeded {
        headers: RateLimitHeaders,
        reason: String,
    },
}

#[derive(Default)]
struct KeyWindow {
    request_timestamps: VecDeque<f64>,
    day_key: String,
    tokens_today: u64,
}

#[derive(Default)]
pub struct ApiKeyRateLimiter {
    keys: Mutex<HashMap<String, KeyWindow>>,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn utc_day_and_reset_secs(now: f64) -> (String, u64) {
    let secs = now.floor() as i64;
    let dt = Utc.timestamp_opt(secs, 0).single().unwrap_or_else(Utc::now);
    let day = dt.format("%Y-%m-%d").to_string();
    let elapsed_in_day = (secs.rem_euclid(86_400)) as u64;
    let remaining = (86_400_u64.saturating_sub(elapsed_in_day)).max(1);
    (day, remaining)
}

impl ApiKeyRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check and consume one request slot for `ctx` at the current wall time.
    pub fn check_and_consume(&self, ctx: &AuthContext) -> RateLimitDecision {
        self.check_and_consume_at(ctx, now_secs())
    }

    pub fn check_and_consume_at(&self, ctx: &AuthContext, now: f64) -> RateLimitDecision {
        if ctx.via_open_mode || (ctx.rate_limit_rpm == 0 && ctx.rate_limit_tpd == 0) {
            return RateLimitDecision::Allowed(RateLimitHeaders::default());
        }

        let (day_key, day_reset_secs) = utc_day_and_reset_secs(now);
        let mut map = self
            .keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(ctx.key_id.clone()).or_default();
        if entry.day_key != day_key {
            entry.day_key = day_key;
            entry.tokens_today = 0;
        }

        let cutoff = now - RPM_WINDOW_SECS;
        while entry
            .request_timestamps
            .front()
            .is_some_and(|&ts| ts <= cutoff)
        {
            entry.request_timestamps.pop_front();
        }

        let mut headers = RateLimitHeaders::default();
        if ctx.rate_limit_rpm > 0 {
            let current = entry.request_timestamps.len() as u64;
            let reset_secs = entry
                .request_timestamps
                .front()
                .map(|&oldest| ((oldest + RPM_WINDOW_SECS - now).ceil().max(1.0)) as u64)
                .unwrap_or(60);
            headers.limit_requests = Some(ctx.rate_limit_rpm);
            headers.reset_requests_secs = Some(reset_secs);
            if current >= ctx.rate_limit_rpm {
                headers.remaining_requests = Some(0);
                headers.retry_after_secs = Some(reset_secs);
                if ctx.rate_limit_tpd > 0 {
                    headers.limit_tokens = Some(ctx.rate_limit_tpd);
                    headers.remaining_tokens =
                        Some(ctx.rate_limit_tpd.saturating_sub(entry.tokens_today));
                    headers.reset_tokens_secs = Some(day_reset_secs);
                }
                return RateLimitDecision::Exceeded {
                    headers,
                    reason: format!(
                        "Rate limit exceeded: {} requests per minute",
                        ctx.rate_limit_rpm
                    ),
                };
            }
        }

        if ctx.rate_limit_tpd > 0 {
            headers.limit_tokens = Some(ctx.rate_limit_tpd);
            headers.reset_tokens_secs = Some(day_reset_secs);
            if entry.tokens_today >= ctx.rate_limit_tpd {
                headers.remaining_tokens = Some(0);
                headers.retry_after_secs = Some(day_reset_secs);
                if ctx.rate_limit_rpm > 0 {
                    headers.remaining_requests = Some(
                        ctx.rate_limit_rpm
                            .saturating_sub(entry.request_timestamps.len() as u64),
                    );
                }
                return RateLimitDecision::Exceeded {
                    headers,
                    reason: format!(
                        "Daily token limit exceeded: {} tokens per UTC day",
                        ctx.rate_limit_tpd
                    ),
                };
            }
            headers.remaining_tokens = Some(ctx.rate_limit_tpd.saturating_sub(entry.tokens_today));
        }

        if ctx.rate_limit_rpm > 0 {
            entry.request_timestamps.push_back(now);
            headers.remaining_requests = Some(
                ctx.rate_limit_rpm
                    .saturating_sub(entry.request_timestamps.len() as u64),
            );
            let reset_secs = entry
                .request_timestamps
                .front()
                .map(|&oldest| ((oldest + RPM_WINDOW_SECS - now).ceil().max(1.0)) as u64)
                .unwrap_or(60);
            headers.reset_requests_secs = Some(reset_secs);
        }

        RateLimitDecision::Allowed(headers)
    }

    /// Record real token consumption for `key_id` against the current UTC day.
    pub fn record_tokens(&self, key_id: &str, tokens: u64) {
        self.record_tokens_at(key_id, tokens, now_secs());
    }

    pub fn record_tokens_at(&self, key_id: &str, tokens: u64, now: f64) {
        if key_id.is_empty() || tokens == 0 {
            return;
        }
        let (day_key, _) = utc_day_and_reset_secs(now);
        let mut map = self
            .keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(key_id.to_owned()).or_default();
        if entry.day_key != day_key {
            entry.day_key = day_key;
            entry.tokens_today = 0;
        }
        entry.tokens_today = entry.tokens_today.saturating_add(tokens);
    }
}

pub fn apply_rate_limit_headers<B>(
    mut response: Response<B>,
    rl: Option<&RateLimitHeaders>,
) -> Response<B> {
    let Some(rl) = rl else {
        return response;
    };
    let headers = response.headers_mut();
    if let Some(v) = rl.limit_requests {
        if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
            headers.insert("x-ratelimit-limit-requests", hv);
        }
    }
    if let Some(v) = rl.remaining_requests {
        if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
            headers.insert("x-ratelimit-remaining-requests", hv);
        }
    }
    if let Some(v) = rl.reset_requests_secs {
        if let Ok(hv) = HeaderValue::from_str(&format!("{v}s")) {
            headers.insert("x-ratelimit-reset-requests", hv);
        }
    }
    if let Some(v) = rl.limit_tokens {
        if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
            headers.insert("x-ratelimit-limit-tokens", hv);
        }
    }
    if let Some(v) = rl.remaining_tokens {
        if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
            headers.insert("x-ratelimit-remaining-tokens", hv);
        }
    }
    if let Some(v) = rl.reset_tokens_secs {
        if let Ok(hv) = HeaderValue::from_str(&format!("{v}s")) {
            headers.insert("x-ratelimit-reset-tokens", hv);
        }
    }
    if let Some(v) = rl.retry_after_secs {
        if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
            headers.insert(http::header::RETRY_AFTER, hv);
        }
    }
    response
}

pub fn rate_limit_exceeded_response(
    path: &str,
    reason: &str,
    rl: &RateLimitHeaders,
    request_id: &str,
) -> Response<BoxBody> {
    let (content_type, body) = if path.starts_with("/v1/messages") {
        (
            "application/json",
            json!({
                "type": "error",
                "error": {
                    "type": "rate_limit_error",
                    "message": reason,
                }
            }),
        )
    } else if path.starts_with("/v1/") {
        (
            "application/json",
            json!({
                "error": {
                    "message": reason,
                    "type": "rate_limit_error",
                    "param": serde_json::Value::Null,
                    "code": "rate_limit_exceeded",
                }
            }),
        )
    } else {
        (
            "application/problem+json",
            json!({
                "type": "urn:tofu:problem:rate_limit_exceeded",
                "title": "Too Many Requests",
                "status": 429,
                "detail": reason,
                "instance": path,
                "code": "rate_limit_exceeded",
                "kind": "rate_limit",
                "requestId": request_id,
            }),
        )
    };
    let resp = Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(BoxBody::new(
            Full::new(Bytes::from(
                serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()),
            ))
            .map_err(|never| match never {}),
        ))
        .expect("valid 429 response");
    apply_rate_limit_headers(resp, Some(rl))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn ctx_with_limits(rpm: u64, tpd: u64) -> AuthContext {
        AuthContext {
            key_id: "key-1".into(),
            name: "test".into(),
            scopes: BTreeSet::from(["chat".into()]),
            rate_limit_rpm: rpm,
            rate_limit_tpd: tpd,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".into(),
            tenant_id: None,
        }
    }

    #[test]
    fn enforces_rpm_window_and_recovers_after_60s() {
        let limiter = ApiKeyRateLimiter::new();
        let ctx = ctx_with_limits(2, 0);
        let t0 = 1_700_000_000.0;
        match limiter.check_and_consume_at(&ctx, t0) {
            RateLimitDecision::Allowed(h) => {
                assert_eq!(h.limit_requests, Some(2));
                assert_eq!(h.remaining_requests, Some(1));
            }
            _ => panic!("first request should be allowed"),
        }
        match limiter.check_and_consume_at(&ctx, t0 + 10.0) {
            RateLimitDecision::Allowed(h) => assert_eq!(h.remaining_requests, Some(0)),
            _ => panic!("second request should be allowed"),
        }
        match limiter.check_and_consume_at(&ctx, t0 + 20.0) {
            RateLimitDecision::Exceeded { headers, .. } => {
                assert_eq!(headers.remaining_requests, Some(0));
                assert_eq!(headers.retry_after_secs, Some(40));
            }
            _ => panic!("third request should exceed RPM"),
        }
        match limiter.check_and_consume_at(&ctx, t0 + 61.0) {
            RateLimitDecision::Allowed(h) => assert_eq!(h.remaining_requests, Some(0)),
            _ => panic!("request after 60s window expiry should be allowed"),
        }
    }

    #[test]
    fn enforces_tpd_after_token_consumption() {
        let limiter = ApiKeyRateLimiter::new();
        let ctx = ctx_with_limits(0, 100);
        let t0 = 1_700_000_000.0;
        assert!(matches!(
            limiter.check_and_consume_at(&ctx, t0),
            RateLimitDecision::Allowed(_)
        ));
        limiter.record_tokens_at(&ctx.key_id, 100, t0);
        match limiter.check_and_consume_at(&ctx, t0 + 1.0) {
            RateLimitDecision::Exceeded { headers, .. } => {
                assert_eq!(headers.limit_tokens, Some(100));
                assert_eq!(headers.remaining_tokens, Some(0));
                assert!(headers.retry_after_secs.unwrap_or(0) >= 1);
            }
            _ => panic!("request after TPD exhausted should fail"),
        }
    }
}
