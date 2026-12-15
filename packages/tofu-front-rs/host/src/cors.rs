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
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let allow_headers = match requested_headers {
        Some(req_hdrs) => format!("{DEFAULT_ALLOW_HEADERS}, {req_hdrs}"),
        None => DEFAULT_ALLOW_HEADERS.to_owned(),
    };

    let mut builder = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(ACCESS_CONTROL_ALLOW_ORIGIN, matched.allow_origin)
        .header(ACCESS_CONTROL_ALLOW_METHODS, DEFAULT_ALLOW_METHODS)
        .header(ACCESS_CONTROL_ALLOW_HEADERS, allow_headers)
        .header(ACCESS_CONTROL_EXPOSE_HEADERS, EXPOSE_HEADERS)
        .header(ACCESS_CONTROL_MAX_AGE, "600")
        .header(
            VARY,
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
        );
    if matched.allow_credentials {
        builder = builder.header(ACCESS_CONTROL_ALLOW_CREDENTIALS, "true");
    }
    Some(
        builder
            .body(BoxBody::new(
                Full::new(Bytes::new()).map_err(|never| match never {}),
            ))
            .expect("valid CORS preflight response"),
    )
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

fn append_vary(headers: &mut HeaderMap, header_name: HeaderName) {
    let target = header_name.as_str();
    match headers.get(VARY).and_then(|v| v.to_str().ok()) {
        Some(existing)
            if existing
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(target)) => {}
        Some(existing) => {
            if let Ok(val) = HeaderValue::from_str(&format!("{existing}, {target}")) {
                headers.insert(VARY, val);
            }
        }
        None => {
            if let Ok(val) = HeaderValue::from_str(target) {
                headers.insert(VARY, val);
            }
        }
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
}
