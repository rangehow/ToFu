//! Opt-in CORS middleware governed by `TOFU_CORS_ORIGINS`.
//!
//! When `TOFU_CORS_ORIGINS` is unset or empty, this module emits zero CORS
//! headers so existing same-origin and static asset contracts remain unchanged.
//! When configured (comma-separated origins or `*`), it handles `OPTIONS`
//! preflight requests before `AuthGate` and appends CORS headers on `/api/*`,
//! `/v1/*`, and `/mcp` responses.

use crate::BoxBody;
use bytes::Bytes;
use http::header::{
    HeaderName, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS, ACCESS_CONTROL_REQUEST_METHOD, ORIGIN,
    VARY,
};
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full};

const DEFAULT_ALLOW_METHODS: &str = "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS";
const DEFAULT_ALLOW_HEADERS: &str = "Authorization, Content-Type, X-API-Key, X-Request-Id, Idempotency-Key, Mcp-Session-Id, Mcp-Protocol-Version, Anthropic-Version, Anthropic-Beta, X-Tofu-Caller-Conversation-Id";
const EXPOSE_HEADERS: &str = "X-Request-Id, Mcp-Session-Id, Mcp-Protocol-Version, Retry-After, X-RateLimit-Limit-Requests, X-RateLimit-Remaining-Requests, X-RateLimit-Reset-Requests, X-RateLimit-Limit-Tokens, X-RateLimit-Remaining-Tokens, X-RateLimit-Reset-Tokens";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorsPolicy {
    allow_any: bool,
    origins: Vec<String>,
}

impl CorsPolicy {
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("TOFU_CORS_ORIGINS").ok()?;
        Self::parse(&raw)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let mut allow_any = false;
        let mut origins = Vec::new();
        for entry in raw.split(',') {
            let trimmed = entry.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "*" {
                allow_any = true;
            } else {
                origins.push(trimmed.to_ascii_lowercase());
            }
        }
        if !allow_any && origins.is_empty() {
            return None;
        }
        Some(Self { allow_any, origins })
    }

    pub fn matches(&self, origin: &str) -> Option<CorsMatch> {
        let normalized = origin.trim().trim_end_matches('/');
        if normalized.is_empty() {
            return None;
        }
        let lower = normalized.to_ascii_lowercase();
        if self.origins.iter().any(|allowed| allowed == &lower) {
            return Some(CorsMatch {
                allow_origin: normalized.to_owned(),
                allow_credentials: true,
            });
        }
        if self.allow_any {
            return Some(CorsMatch {
                allow_origin: "*".to_owned(),
                allow_credentials: false,
            });
        }
        None
    }

    /// True when the policy selects per-origin CORS headers from an explicit
    /// allowlist, requiring `Vary: Origin` on eligible responses even when a
    /// particular request's `Origin` header is absent or not allowlisted.
    pub fn has_explicit_origins(&self) -> bool {
        !self.origins.is_empty()
    }
}

fn sanitize_requested_headers(raw: &str) -> Vec<String> {
    const MAX_REQUESTED_HEADERS: usize = 32;
    const MAX_HEADER_NAME_BYTES: usize = 128;

    let mut validated = Vec::new();
    for entry in raw.split(',') {
        let name = entry.trim();
        if name.is_empty() || name.len() > MAX_HEADER_NAME_BYTES {
            continue;
        }
        let Ok(parsed) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let canonical = parsed.as_str();
        if DEFAULT_ALLOW_HEADERS
            .split(',')
            .any(|existing| existing.trim().eq_ignore_ascii_case(canonical))
            || validated
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(canonical))
        {
            continue;
        }
        validated.push(canonical.to_owned());
        if validated.len() >= MAX_REQUESTED_HEADERS {
            break;
        }
    }
    validated
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorsMatch {
    pub allow_origin: String,
    pub allow_credentials: bool,
}

pub fn cors_eligible_path(path: &str) -> bool {
    path.starts_with("/api/")
        || path.starts_with("/v1/")
        || path == "/mcp"
        || path.starts_with("/mcp/")
}

pub fn resolve_cors_match(
    policy: Option<&CorsPolicy>,
    path: &str,
    headers: &HeaderMap,
) -> Option<CorsMatch> {
    let policy = policy?;
    if !cors_eligible_path(path) {
        return None;
    }
    let origin = headers.get(ORIGIN)?.to_str().ok()?;
    policy.matches(origin)
}

/// Handle `OPTIONS` CORS preflight before `AuthGate` when an allowlisted
/// `Origin` and `Access-Control-Request-Method` are present.
pub fn preflight_response(
    policy: Option<&CorsPolicy>,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Option<Response<BoxBody>> {
    if *method != Method::OPTIONS {
        return None;
    }
    headers.get(ACCESS_CONTROL_REQUEST_METHOD)?;
    let matched = resolve_cors_match(policy, path, headers)?;
    let requested_headers = headers
        .get(ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(sanitize_requested_headers)
        .unwrap_or_default();

    let allow_headers = if requested_headers.is_empty() {
        DEFAULT_ALLOW_HEADERS.to_owned()
    } else {
        format!("{DEFAULT_ALLOW_HEADERS}, {}", requested_headers.join(", "))
    };

    let mut response = Response::new(BoxBody::new(
        Full::new(Bytes::new()).map_err(|never| match never {}),
    ));
    *response.status_mut() = StatusCode::NO_CONTENT;
    let resp_headers = response.headers_mut();
    if let Ok(origin_val) = HeaderValue::from_str(&matched.allow_origin) {
        resp_headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
    }
    resp_headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(DEFAULT_ALLOW_METHODS),
    );
    if let Ok(allow_hdr_val) = HeaderValue::from_str(&allow_headers) {
        resp_headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, allow_hdr_val);
    } else {
        resp_headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(DEFAULT_ALLOW_HEADERS),
        );
    }
    resp_headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    resp_headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    resp_headers.insert(
        VARY,
        HeaderValue::from_static(
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
        ),
    );
    if matched.allow_credentials {
        resp_headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    Some(response)
}

pub fn apply_cors_headers<B>(
    mut response: Response<B>,
    matched: Option<&CorsMatch>,
) -> Response<B> {
    let Some(matched) = matched else {
        return response;
    };
    let headers = response.headers_mut();
    if let Ok(val) = HeaderValue::from_str(&matched.allow_origin) {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, val);
    }
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    if matched.allow_credentials {
        headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    append_vary(headers, ORIGIN);
    response
}

/// Apply CORS response headers and guarantee `Vary: Origin` on eligible paths
/// whenever an explicit origin allowlist is configured (even on allowlist
/// misses or requests without an `Origin` header).
pub fn apply_cors_headers_with_policy<B>(
    mut response: Response<B>,
    policy: Option<&CorsPolicy>,
    path: &str,
    matched: Option<&CorsMatch>,
) -> Response<B> {
    if matched.is_some() {
        return apply_cors_headers(response, matched);
    }
    if policy.is_some_and(CorsPolicy::has_explicit_origins) && cors_eligible_path(path) {
        append_vary(response.headers_mut(), ORIGIN);
    }
    response
}

fn append_vary(headers: &mut HeaderMap, header_name: HeaderName) {
    let target = header_name.as_str();
    let mut merged: Vec<String> = Vec::new();
    let mut has_target = false;
    for value in headers.get_all(VARY) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if token == "*" {
                return;
            }
            if token.eq_ignore_ascii_case(target) {
                has_target = true;
            }
            if !merged.iter().any(|item| item.eq_ignore_ascii_case(token)) {
                merged.push(token.to_owned());
            }
        }
    }
    if !has_target {
        merged.push(target.to_owned());
    }
    if let Ok(val) = HeaderValue::from_str(&merged.join(", ")) {
        headers.insert(VARY, val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_policy_disables_cors() {
        assert_eq!(CorsPolicy::parse(""), None);
        assert_eq!(CorsPolicy::parse(" , "), None);
    }

    #[test]
    fn explicit_origin_sets_credentials_and_wildcard_does_not() {
        let p = CorsPolicy::parse("https://app.example.com, http://localhost:3000/").unwrap();
        assert_eq!(
            p.matches("https://app.example.com"),
            Some(CorsMatch {
                allow_origin: "https://app.example.com".into(),
                allow_credentials: true,
            })
        );
        assert_eq!(p.matches("https://evil.example.com"), None);

        let wild = CorsPolicy::parse("*").unwrap();
        assert_eq!(
            wild.matches("https://any.example.com"),
            Some(CorsMatch {
                allow_origin: "*".into(),
                allow_credentials: false,
            })
        );
    }

    #[test]
    fn explicit_allowlist_emits_merged_vary_origin_even_on_origin_miss() {
        let policy = CorsPolicy::parse("https://app.example.com").unwrap();
        let mut resp = Response::new(());
        resp.headers_mut()
            .append(VARY, HeaderValue::from_static("Accept-Encoding"));
        resp.headers_mut()
            .append(VARY, HeaderValue::from_static("Accept-Language"));
        let resp = apply_cors_headers_with_policy(resp, Some(&policy), "/api/v4/meta", None);
        let vary = resp.headers().get(VARY).unwrap().to_str().unwrap();
        assert_eq!(vary, "Accept-Encoding, Accept-Language, origin");
        assert!(resp.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // Wildcard-only policy does not add Vary: Origin on misses.
        let wild = CorsPolicy::parse("*").unwrap();
        let resp =
            apply_cors_headers_with_policy(Response::new(()), Some(&wild), "/api/v4/meta", None);
        assert!(resp.headers().get(VARY).is_none());
    }

    #[test]
    fn preflight_validates_and_sanitizes_requested_headers() {
        let policy = CorsPolicy::parse("https://app.example.com").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("https://app.example.com"));
        headers.insert(
            ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("POST"),
        );
        headers.insert(
            ACCESS_CONTROL_REQUEST_HEADERS,
            HeaderValue::from_static(
                "X-Custom-Header, bad header!, Authorization, X-Custom-Header",
            ),
        );
        let resp = preflight_response(Some(&policy), &Method::OPTIONS, "/api/v4/tasks", &headers)
            .expect("preflight response");
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let allowed = resp
            .headers()
            .get(ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(allowed.contains("x-custom-header"));
        assert!(!allowed.contains("bad header!"));
        assert_eq!(allowed.matches("x-custom-header").count(), 1);
    }
}
