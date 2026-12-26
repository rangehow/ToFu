//! Structured HTTP error record formatting and loopback surface-probe log
//! filtering.
//!
//! Authn/authz enforcement is NEVER altered here: unauthenticated loopback
//! readiness probes still receive HTTP `401 Unauthorized` from the auth gate.
//! This module only prevents expected routine `tofu-manager` surface-existence
//! probes (`GET`/`HEAD` on `/api/v4/server-config`, `/api/v4/model-routing`, or
//! `/` with `User-Agent: tofu-manager-probe`, direct loopback peer, no proxy
//! forwarding headers, and no credentials attempted) from flooding `WARN` logs.

use crate::auth_mode::address_is_loopback;
use crate::{RequestErrorRecord, ResponseErrorMeta, REQUEST_ERROR_MESSAGE_MAX_CHARS};
use http::header::{AUTHORIZATION, COOKIE, USER_AGENT};
use http::{HeaderMap, Method, StatusCode};
use std::net::SocketAddr;

/// Exact `User-Agent` sent by `tofu-manager`'s loopback readiness surface probes.
pub const MANAGER_PROBE_USER_AGENT: &str = "tofu-manager-probe";

pub(crate) fn status_error_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "permission_denied",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
        StatusCode::UPGRADE_REQUIRED => "upgrade_required",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        _ => "http_error",
    }
}

/// Build one server-side record for an HTTP error response. The real cause in
/// [`ResponseErrorMeta`] wins over the status fallback; secrets are redacted
/// through the shared browser-evidence rule and the message stays bounded.
pub(crate) fn request_error_record(
    status: StatusCode,
    request_id: &str,
    method: &Method,
    path: &str,
    meta: Option<ResponseErrorMeta>,
) -> RequestErrorRecord {
    let fallback_code = status_error_code(status);
    let fallback_kind = if status.is_client_error() {
        "client"
    } else {
        "server"
    };
    let fallback_message = status.canonical_reason().unwrap_or("HTTP error");
    let (error_code, error_kind, raw_message) = match meta {
        Some(meta) => (
            if meta.code.is_empty() {
                fallback_code.to_owned()
            } else {
                meta.code
            },
            if meta.kind.is_empty() {
                fallback_kind.to_owned()
            } else {
                meta.kind
            },
            if meta.message.is_empty() {
                fallback_message.to_owned()
            } else {
                meta.message
            },
        ),
        None => (
            fallback_code.to_owned(),
            fallback_kind.to_owned(),
            fallback_message.to_owned(),
        ),
    };
    let error_message = tofu_bytes_util::truncate_chars(
        &tofu_browser::network_evidence::redact_text(&raw_message),
        REQUEST_ERROR_MESSAGE_MAX_CHARS,
    );
    let route = crate::authz::operation_for(method.as_str(), path)
        .map(|operation| operation.rule.to_owned())
        .unwrap_or_else(|| path.to_owned());
    RequestErrorRecord {
        request_id: request_id.to_owned(),
        method: method.as_str().to_owned(),
        route,
        status: status.as_u16(),
        error_code,
        error_kind,
        error_message,
        dropped_since_last: 0,
    }
}

fn has_non_empty_header(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty())
}

fn has_forwarded_client_headers(headers: &HeaderMap) -> bool {
    [
        "x-forwarded-for",
        "forwarded",
        "x-real-ip",
        "cf-connecting-ip",
        "true-client-ip",
    ]
    .iter()
    .any(|name| has_non_empty_header(headers, name))
}

fn has_attempted_credentials(headers: &HeaderMap, query: Option<&str>) -> bool {
    if headers.contains_key(AUTHORIZATION)
        || headers.contains_key(COOKIE)
        || headers.contains_key("x-api-key")
        || headers.contains_key("x-auth-token")
    {
        return true;
    }
    query.is_some_and(|q| {
        q.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            key.eq_ignore_ascii_case("token") || key.eq_ignore_ascii_case("api_key")
        })
    })
}

/// True ONLY for routine unauthenticated direct-loopback `tofu-manager`
/// read-only surface existence probes whose expected `401 Unauthorized` in
/// private/multi-user mode should not spam `http.request_error` `WARN` logs.
pub(crate) fn is_expected_loopback_surface_probe(
    peer: SocketAddr,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> bool {
    if !address_is_loopback(peer) {
        return false;
    }
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return false;
    }
    if !matches!(
        path,
        "/api/v4/server-config" | "/api/v4/model-routing" | "/"
    ) {
        return false;
    }
    let user_agent = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if !user_agent.is_some_and(|ua| ua.eq_ignore_ascii_case(MANAGER_PROBE_USER_AGENT)) {
        return false;
    }
    if has_forwarded_client_headers(headers) || has_attempted_credentials(headers, query) {
        return false;
    }
    true
}

/// Decide whether `finalize_response` should emit an `http.request_error`
/// record (`WARN`/`ERROR`). Only expected unauthenticated loopback readiness
/// probe `401`s are quieted; every real auth failure and every non-401 error
/// (`403`/`404`/`405`/`5xx`) is always logged.
pub(crate) fn should_record_request_error(
    status: StatusCode,
    is_loopback_surface_probe: bool,
) -> bool {
    if status.as_u16() < 400 {
        return false;
    }
    if status == StatusCode::UNAUTHORIZED && is_loopback_surface_probe {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn loopback_v4() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41234)
    }

    fn loopback_v6() -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 41234)
    }

    fn remote_v4() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 41234)
    }

    fn probe_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            USER_AGENT,
            HeaderValue::from_static(MANAGER_PROBE_USER_AGENT),
        );
        h
    }

    #[test]
    fn suppresses_only_expected_unauthenticated_loopback_probe_401() {
        for peer in [loopback_v4(), loopback_v6()] {
            for path in ["/api/v4/server-config", "/api/v4/model-routing", "/"] {
                assert!(
                    is_expected_loopback_surface_probe(
                        peer,
                        &Method::GET,
                        path,
                        None,
                        &probe_headers(),
                    ),
                    "expected match for peer={peer} path={path}"
                );
            }
        }
        assert!(!should_record_request_error(StatusCode::UNAUTHORIZED, true));
        // Non-401 errors on the probe itself MUST still emit WARN/ERROR.
        assert!(should_record_request_error(StatusCode::FORBIDDEN, true));
        assert!(should_record_request_error(StatusCode::NOT_FOUND, true));
        assert!(should_record_request_error(
            StatusCode::METHOD_NOT_ALLOWED,
            true
        ));
        assert!(should_record_request_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            true
        ));
        // Normal non-probe 401 MUST emit WARN.
        assert!(should_record_request_error(StatusCode::UNAUTHORIZED, false));
    }

    #[test]
    fn real_unauthorized_requests_are_never_suppressed() {
        // Non-loopback peer
        assert!(!is_expected_loopback_surface_probe(
            remote_v4(),
            &Method::GET,
            "/api/v4/server-config",
            None,
            &probe_headers(),
        ));
        // Missing or different User-Agent
        assert!(!is_expected_loopback_surface_probe(
            loopback_v4(),
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
        ));
        // Non-probe route
        assert!(!is_expected_loopback_surface_probe(
            loopback_v4(),
            &Method::GET,
            "/api/v4/conversations",
            None,
            &probe_headers(),
        ));
        // Mutation method
        assert!(!is_expected_loopback_surface_probe(
            loopback_v4(),
            &Method::POST,
            "/api/v4/server-config",
            None,
            &probe_headers(),
        ));
        // Reverse-proxied request on loopback
        let mut forwarded = probe_headers();
        forwarded.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
        assert!(!is_expected_loopback_surface_probe(
            loopback_v4(),
            &Method::GET,
            "/api/v4/server-config",
            None,
            &forwarded,
        ));
        // Attempted credential (bad Bearer token / API key / Cookie / query token)
        for (hdr_name, hdr_val) in [
            ("authorization", "Bearer wrong-token"),
            ("x-api-key", "bad-key"),
            ("cookie", "tofu_session=expired"),
        ] {
            let mut h = probe_headers();
            h.insert(
                http::header::HeaderName::from_bytes(hdr_name.as_bytes()).unwrap(),
                HeaderValue::from_static(hdr_val),
            );
            assert!(
                !is_expected_loopback_surface_probe(
                    loopback_v4(),
                    &Method::GET,
                    "/api/v4/server-config",
                    None,
                    &h,
                ),
                "credential header {hdr_name} must not be treated as unauthenticated probe"
            );
        }
        assert!(!is_expected_loopback_surface_probe(
            loopback_v4(),
            &Method::GET,
            "/api/v4/server-config",
            Some("token=wrong"),
            &probe_headers(),
        ));
    }

    #[test]
    fn finalize_response_preserves_401_status_while_quieting_expected_probe_warn() {
        #[derive(Default)]
        struct Capture(std::sync::Mutex<Vec<RequestErrorRecord>>);
        impl crate::RequestErrorLog for Capture {
            fn record(&self, record: RequestErrorRecord) {
                self.0.lock().unwrap().push(record);
            }
        }

        let log = Capture::default();
        let probe_401 = crate::finalize_response(
            crate::gate_response(
                crate::storage_auth::GateDecision::Unauthorized,
                "/api/v4/server-config",
                "rid-probe",
            ),
            None,
            None,
            None,
            "rid-probe",
            &Method::GET,
            "/api/v4/server-config",
            Some(&log),
            true,
        );
        assert_eq!(
            probe_401.status(),
            StatusCode::UNAUTHORIZED,
            "authn/authz must still return 401 Unauthorized"
        );
        assert!(
            log.0.lock().unwrap().is_empty(),
            "expected loopback surface probe 401 must not emit WARN record"
        );

        let real_401 = crate::finalize_response(
            crate::gate_response(
                crate::storage_auth::GateDecision::Unauthorized,
                "/api/v4/server-config",
                "rid-real",
            ),
            None,
            None,
            None,
            "rid-real",
            &Method::GET,
            "/api/v4/server-config",
            Some(&log),
            false,
        );
        assert_eq!(real_401.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            log.0.lock().unwrap().len(),
            1,
            "real unauthorized request must still emit WARN record"
        );

        let probe_404 = crate::finalize_response(
            crate::not_found_response(&Method::GET, "/api/v4/server-config", "rid-404"),
            None,
            None,
            None,
            "rid-404",
            &Method::GET,
            "/api/v4/server-config",
            Some(&log),
            true,
        );
        assert_eq!(probe_404.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            log.0.lock().unwrap().len(),
            2,
            "probe 404 must still emit WARN record"
        );
    }
}
