use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, LOCATION, USER_AGENT,
};
use reqwest::Method;

use crate::passages::select_relevant_passages;
use crate::readability::{decode_html_bytes, extract_readable_document, parse_charset_from_ct};
use crate::safety::{
    check_url_fetchable_async, check_url_host_safe_async, is_text_asset_ct, looks_like_text_asset,
    normalize_code_hosting_url, parse_http_url_strict, validate_url_authority_and_controls,
};

use super::config::*;
use super::{SearchRuntime, SsrfBlockedError};

/// A loopback HTTP proxy is the local network authority: it resolves the
/// destination hostname inside the tunnel. Resolving it first on this host is
/// both redundant and wrong when the system resolver is poisoned (for example
/// `en.wikipedia.org` returns NXDOMAIN while the proxy reaches it). Remote
/// proxies keep the local preflight so a proxy cannot be used to reach a
/// private address chosen by the model.
///
/// Note: literal private/loopback/link-local/metadata IPs and reserved local
/// hostnames (`localhost`, `.local`, `.internal`, etc.) are STILL rejected
/// unconditionally even when this returns `true`.
pub(super) fn loopback_proxy_resolves_dns(proxy_url: Option<&str>) -> bool {
    proxy_url
        .and_then(|value| reqwest::Url::parse(value).ok())
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| {
            matches!(
                host.trim_matches(['[', ']']),
                "127.0.0.1" | "localhost" | "::1"
            )
        })
}

pub(super) fn is_sensitive_header(name: &str, value: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
            | "x-access-token"
            | "x-csrf-token"
            | "x-xsrf-token"
            | "x-session-token"
            | "x-secret"
            | "x-client-secret"
            | "x-github-token"
            | "x-gitlab-token"
            | "private-token"
            | "ocp-apim-subscription-key"
            | "x-flyai-sign"
    ) {
        return true;
    }
    if lower.contains("auth")
        || lower.contains("cookie")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("credential")
        || lower.contains("session")
        || lower.contains("signature")
    {
        return true;
    }
    let val_lower = value.trim().to_ascii_lowercase();
    val_lower.starts_with("bearer ") || val_lower.starts_with("basic ")
}

pub(super) fn should_strip_sensitive_headers_on_redirect(
    from: &reqwest::Url,
    to: &reqwest::Url,
) -> bool {
    from.origin() != to.origin() || (from.scheme() == "https" && to.scheme() != "https")
}

pub(super) fn build_request_headers(
    user_agent: &str,
    custom_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    strip_sensitive: bool,
) -> HeaderMap {
    let mut hdrs = HeaderMap::new();
    if let Ok(ua) = HeaderValue::from_str(user_agent) {
        hdrs.insert(USER_AGENT, ua);
    }
    hdrs.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    hdrs.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.9,zh-CN;q=0.8"),
    );
    for (k, v) in custom_headers {
        if strip_sensitive && is_sensitive_header(k, v) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            hdrs.insert(hn, hv);
        }
    }
    for (k, v) in extra_headers {
        if strip_sensitive && is_sensitive_header(k, v) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            hdrs.insert(hn, hv);
        }
    }
    hdrs
}

fn is_ssrf_blocked_error(err: &dyn std::error::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(src) = cur {
        if src.is::<SsrfBlockedError>() {
            return true;
        }
        if let Some(io_err) = src.downcast_ref::<std::io::Error>() {
            if io_err
                .get_ref()
                .is_some_and(|inner| inner.is::<SsrfBlockedError>())
            {
                return true;
            }
        }
        cur = src.source();
    }
    false
}

fn redact_parsed_url(url: &reqwest::Url) -> String {
    let Some(host) = url.host_str() else {
        return format!("{}:<redacted>", url.scheme());
    };
    match url.port() {
        Some(port) => format!("{}://{}:{}{}", url.scheme(), host, port, url.path()),
        None => format!("{}://{}{}", url.scheme(), host, url.path()),
    }
}

/// Format a URL for error messages with userinfo, query, and fragment stripped.
/// Returns a placeholder when the URL cannot be parsed cleanly.
fn redact_url_for_error(raw: &str) -> String {
    reqwest::Url::parse(raw)
        .map(|parsed| redact_parsed_url(&parsed))
        .unwrap_or_else(|_| "<redacted>".to_string())
}

fn format_reqwest_error(label: &str, err: reqwest::Error, fallback_url: &reqwest::Url) -> String {
    let target = err
        .url()
        .map(redact_parsed_url)
        .unwrap_or_else(|| redact_parsed_url(fallback_url));
    let sanitized = err.without_url();
    format!("{label} ({target}): {sanitized}")
}

impl SearchRuntime {
    /// Execute an HTTP request with per-hop URL blocklist & SSRF enforcement
    /// and streaming response byte-budget capping.
    pub async fn fetch_raw(
        &self,
        method: Method,
        url: &str,
        extra_headers: &[(String, String)],
        query_params: &[(String, String)],
        body_json: Option<&str>,
        timeout_override: Option<Duration>,
        enforce_fetch_skip: bool,
    ) -> Result<RawHttpResponse, (String, String)> {
        self.fetch_raw_body(
            method,
            url,
            extra_headers,
            query_params,
            body_json,
            timeout_override,
            enforce_fetch_skip,
            None,
        )
        .await
    }

    pub(super) async fn fetch_raw_body(
        &self,
        method: Method,
        url: &str,
        extra_headers: &[(String, String)],
        query_params: &[(String, String)],
        body_json: Option<&str>,
        timeout_override: Option<Duration>,
        enforce_fetch_skip: bool,
        body_end: Option<&[u8]>,
    ) -> Result<RawHttpResponse, (String, String)> {
        let timeout = timeout_override
            .unwrap_or_else(|| Duration::from_secs(self.config.timeout_secs.max(1)));
        tokio::time::timeout(
            timeout,
            self.fetch_http_response(
                method,
                url,
                extra_headers,
                query_params,
                body_json,
                timeout,
                enforce_fetch_skip,
                body_end,
            ),
        )
        .await
        .map_err(|_| ("timeout".into(), "HTTP request deadline expired".into()))?
    }

    pub(super) async fn fetch_http_response(
        &self,
        method: Method,
        url: &str,
        extra_headers: &[(String, String)],
        query_params: &[(String, String)],
        body_json: Option<&str>,
        timeout: Duration,
        enforce_fetch_skip: bool,
        body_end: Option<&[u8]>,
    ) -> Result<RawHttpResponse, (String, String)> {
        let mut current_url = url.to_string();
        let mut current_method = method;
        let mut current_body = body_json.map(String::from);
        let max_bytes = self.config.max_bytes.max(64 * 1024);

        let mut policy = self.config.safety.clone();
        if !enforce_fetch_skip {
            policy.fetch_skip_domains.clear();
        }
        let trust_proxy_dns = loopback_proxy_resolves_dns(self.config.proxy_url.as_deref());
        let mut strip_sensitive_headers = false;

        for hop in 0..=MAX_REDIRECTS {
            // Validate every hop against blocklist + SSRF guard BEFORE connecting,
            // parsing target URLs consistently with WHATWG `reqwest::Url`.
            let parsed_url = if enforce_fetch_skip {
                if let Err(refusal) =
                    check_url_fetchable_async(&current_url, &policy, trust_proxy_dns).await
                {
                    return Err((refusal.reason, refusal.detail));
                }
                parse_http_url_strict(&current_url)
                    .map_err(|refusal| (refusal.reason, refusal.detail))?
            } else {
                // Still enforce skip_domains + SSRF on API/provider calls.
                let mut api_policy = policy.clone();
                api_policy.fetch_skip_domains.clear();
                let Ok(parsed) = parse_http_url_strict(&current_url) else {
                    return Err((
                        "bad_url".into(),
                        format!(
                            "Invalid HTTP(S) URL: {}",
                            redact_url_for_error(&current_url)
                        ),
                    ));
                };
                if let Some(entry) =
                    crate::safety::blocked_url(&current_url, &api_policy.skip_domains).or_else(
                        || crate::safety::blocked_url(parsed.as_str(), &api_policy.skip_domains),
                    )
                {
                    return Err((
                        "skip_domain".into(),
                        format!("URL is blocked by skip_domains ({entry})"),
                    ));
                }
                let same_configured_metasearch = self.transport.is_some()
                    && self
                        .config
                        .searxng_url
                        .as_deref()
                        .and_then(|url| reqwest::Url::parse(url).ok())
                        .is_some_and(|configured| configured.origin() == parsed.origin());
                if api_policy.block_private_addresses
                    && !same_configured_metasearch
                    && !check_url_host_safe_async(
                        &parsed,
                        &api_policy.allow_private_hosts,
                        trust_proxy_dns,
                    )
                    .await
                {
                    let host = parsed.host_str().unwrap_or_default();
                    return Err((
                        "ssrf_blocked".into(),
                        format!("Blocked by SSRF guard: unresolvable or private host '{host}'"),
                    ));
                }
                parsed
            };

            let hdrs = build_request_headers(
                &self.config.user_agent,
                &self.config.custom_headers,
                extra_headers,
                strip_sensitive_headers,
            );

            let mut req = self
                .client
                .request(current_method.clone(), parsed_url)
                .headers(hdrs)
                .timeout(timeout);
            if hop == 0 && !query_params.is_empty() {
                req = req.query(query_params);
            }
            if let Some(ref body) = current_body {
                req = req.body(body.clone());
            }

            let request = req
                .build()
                .map_err(|_| ("bad_url".into(), "Invalid HTTP request.".into()))?;
            let request_url = request.url().clone();
            let resp = if let Some(transport) = &self.transport {
                transport.send(request).await
            } else {
                self.client.execute(request).await.map_err(|e| {
                    if is_ssrf_blocked_error(&e) {
                        return (
                            "ssrf_blocked".to_string(),
                            format!(
                                "Blocked by SSRF guard ({})",
                                redact_parsed_url(&request_url)
                            ),
                        );
                    }
                    let (reason, label) = if e.is_timeout() {
                        ("timeout", "Request timed out")
                    } else if e.is_connect() {
                        ("connect_error", "Connection failed")
                    } else {
                        ("http_error", "HTTP error")
                    };
                    (
                        reason.to_string(),
                        format_reqwest_error(label, e, &request_url),
                    )
                })
            }?;

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err((
                        "too_many_redirects".into(),
                        format!("Exceeded {MAX_REDIRECTS} redirects"),
                    ));
                }
                let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                    return Err((
                        "redirect_missing_location".into(),
                        format!("HTTP {status} without Location header"),
                    ));
                };
                let loc_trimmed = loc.trim();
                if validate_url_authority_and_controls(loc_trimmed).is_err() {
                    return Err(("bad_url".into(), "Invalid redirect target.".into()));
                }
                let next = request_url
                    .join(loc_trimmed)
                    .map_err(|_| ("bad_url".into(), "Invalid redirect target.".into()))?;
                if should_strip_sensitive_headers_on_redirect(&request_url, &next) {
                    strip_sensitive_headers = true;
                    if self.transport.is_some() {
                        return Err((
                            "redirect_refused".into(),
                            "Cross-origin redirect refused for a provider or credentialed request."
                                .into(),
                        ));
                    }
                }
                current_url = next.to_string();
                if matches!(status, 301..=303) && current_method == Method::POST {
                    current_method = Method::GET;
                    current_body = None;
                }
                continue;
            }

            let ct_raw = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let charset_hint = parse_charset_from_ct(&ct_raw);

            let mut buf: Vec<u8> = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|e| {
                    (
                        "read_error".to_string(),
                        format_reqwest_error("Body stream error", e, &request_url),
                    )
                })?;
                let remaining = max_bytes.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let previous_len = buf.len();
                buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if let Some(end) =
                    body_end.and_then(|marker| body_prefix_end(&buf, previous_len, marker))
                {
                    buf.truncate(end);
                    break;
                }
                if buf.len() == max_bytes {
                    break;
                }
            }

            return Ok(RawHttpResponse {
                status,
                final_url: current_url,
                content_type: ct_raw,
                charset_hint,
                body: buf,
            });
        }

        Err((
            "too_many_redirects".into(),
            "Exceeded redirect limit".into(),
        ))
    }

    /// Fetch and extract readable content from a single URL.
    pub async fn fetch_page(&self, url: &str, opts: &FetchOptions) -> FetchPageResult {
        let normalized_url = normalize_code_hosting_url(url);
        let max_chars = if opts.max_chars == 0 {
            self.config.max_chars
        } else {
            opts.max_chars
        };

        // Preflight URL admission (before cache so newly blocked domains never hit cache).
        if let Err(refusal) = check_url_fetchable_async(
            &normalized_url,
            &self.config.safety,
            loopback_proxy_resolves_dns(self.config.proxy_url.as_deref()),
        )
        .await
        {
            return FetchPageResult {
                ok: false,
                url: url.to_string(),
                final_url: normalized_url,
                status_code: None,
                content_type: String::new(),
                charset: String::new(),
                title: String::new(),
                publish_date: String::new(),
                content: None,
                quality: None,
                reason: refusal.reason,
                detail: refusal.detail,
                cached: false,
            };
        }

        if self.circuit.is_open(&normalized_url) {
            return FetchPageResult {
                ok: false,
                url: url.to_string(),
                final_url: normalized_url,
                status_code: None,
                content_type: String::new(),
                charset: String::new(),
                title: String::new(),
                publish_date: String::new(),
                content: None,
                quality: None,
                reason: "circuit_open".into(),
                detail: "Domain circuit-breaker is open after repeated failures.".into(),
                cached: false,
            };
        }

        let cache_key = format!("{}|{}", normalized_url, opts.query);
        if !opts.bypass_cache {
            if let Some(mut hit) = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&cache_key)
            {
                if let Some(ref mut c) = hit.content {
                    if max_chars > 0 && c.chars().count() > max_chars {
                        let pref: String = c.chars().take(max_chars).collect();
                        *c = format!("{pref}\n[…truncated]");
                    }
                }
                return hit;
            }
        }

        let timeout = opts.timeout_secs.map(Duration::from_secs);
        let raw = match self
            .fetch_raw(Method::GET, &normalized_url, &[], &[], None, timeout, true)
            .await
        {
            Ok(r) => r,
            Err((reason, detail)) => {
                if matches!(reason.as_str(), "timeout" | "connect_error" | "http_error") {
                    self.circuit.record_failure(&normalized_url);
                }
                return FetchPageResult {
                    ok: false,
                    url: url.to_string(),
                    final_url: normalized_url,
                    status_code: None,
                    content_type: String::new(),
                    charset: String::new(),
                    title: String::new(),
                    publish_date: String::new(),
                    content: None,
                    quality: None,
                    reason,
                    detail,
                    cached: false,
                };
            }
        };

        if raw.status >= 400 {
            if raw.status >= 500 || raw.status == 429 {
                self.circuit.record_failure(&raw.final_url);
            }
            return FetchPageResult {
                ok: false,
                url: url.to_string(),
                final_url: raw.final_url,
                status_code: Some(raw.status),
                content_type: raw.content_type,
                charset: String::new(),
                title: String::new(),
                publish_date: String::new(),
                content: None,
                quality: None,
                reason: format!("http_{}", raw.status),
                detail: format!("HTTP {}", raw.status),
                cached: false,
            };
        }

        self.circuit.record_success(&raw.final_url);
        let ct_lower = raw.content_type.to_ascii_lowercase();

        // PDF or non-text binary response
        if ct_lower.contains("application/pdf") {
            return FetchPageResult {
                ok: false,
                url: url.to_string(),
                final_url: raw.final_url,
                status_code: Some(raw.status),
                content_type: raw.content_type,
                charset: String::new(),
                title: String::new(),
                publish_date: String::new(),
                content: None,
                quality: None,
                reason: "pdf_binary".into(),
                detail: "PDF binary requires PDF text extractor".into(),
                cached: false,
            };
        }
        if ct_lower.starts_with("image/") && !ct_lower.contains("svg")
            || ct_lower.starts_with("audio/")
            || ct_lower.starts_with("video/")
            || ct_lower.contains("application/octet-stream")
            || ct_lower.contains("application/zip")
        {
            let detail = format!("Binary content type: {}", raw.content_type);
            return FetchPageResult {
                ok: false,
                url: url.to_string(),
                final_url: raw.final_url,
                status_code: Some(raw.status),
                content_type: raw.content_type,
                charset: String::new(),
                title: String::new(),
                publish_date: String::new(),
                content: None,
                quality: None,
                reason: "binary_media".into(),
                detail,
                cached: false,
            };
        }

        let (decoded, charset) = decode_html_bytes(&raw.body, raw.charset_hint.as_deref());

        // Plain text or source/markup text asset (verbatim)
        if ct_lower.starts_with("text/plain")
            || is_text_asset_ct(&ct_lower)
            || (!ct_lower.contains("html") && looks_like_text_asset(&raw.final_url))
        {
            let mut text = decoded;
            if !opts.query.is_empty() && max_chars > 0 && text.chars().count() > max_chars {
                text = select_relevant_passages(
                    &text,
                    &opts.query,
                    max_chars as i64,
                    1_200,
                    false,
                    false,
                );
            } else if max_chars > 0 && text.chars().count() > max_chars {
                let pref: String = text.chars().take(max_chars).collect();
                text = format!("{pref}\n[…truncated]");
            }
            let res = FetchPageResult {
                ok: !text.trim().is_empty(),
                url: url.to_string(),
                final_url: raw.final_url,
                status_code: Some(raw.status),
                content_type: raw.content_type,
                charset,
                title: String::new(),
                publish_date: String::new(),
                content: if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                },
                quality: None,
                reason: if decoded_non_empty(&raw.body) {
                    String::new()
                } else {
                    "empty_body".into()
                },
                detail: String::new(),
                cached: false,
            };
            if res.ok && !opts.bypass_cache {
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(cache_key, res.clone());
            }
            return res;
        }

        // HTML extraction via pure-Rust readability pipeline
        let extract_limit = if opts.query.is_empty() {
            Some(max_chars as i64)
        } else {
            None
        };
        let doc = extract_readable_document(&decoded, &raw.final_url, extract_limit, true);
        let mut final_text = doc.text;
        if !opts.query.is_empty() {
            if let Some(ref full) = final_text {
                if max_chars > 0 && full.chars().count() > max_chars {
                    final_text = Some(select_relevant_passages(
                        full,
                        &opts.query,
                        max_chars as i64,
                        1_200,
                        false,
                        false,
                    ));
                }
            }
        }
        let reason = if doc.quality.is_bot_challenge {
            "bot_protection".to_string()
        } else if doc.quality.is_login_wall {
            "login_wall".to_string()
        } else if final_text.is_none() {
            "empty_extraction".to_string()
        } else {
            String::new()
        };
        let ok =
            final_text.is_some() && !doc.quality.is_bot_challenge && !doc.quality.is_login_wall;
        let res = FetchPageResult {
            ok,
            url: url.to_string(),
            final_url: raw.final_url,
            status_code: Some(raw.status),
            content_type: raw.content_type,
            charset,
            title: doc.metadata.title,
            publish_date: doc.metadata.publish_date,
            content: if ok { final_text } else { None },
            quality: Some(doc.quality),
            reason,
            detail: String::new(),
            cached: false,
        };
        if res.ok && !opts.bypass_cache {
            self.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(cache_key, res.clone());
        }
        res
    }
}

pub(super) fn body_prefix_end(body: &[u8], previous_len: usize, marker: &[u8]) -> Option<usize> {
    // Only a partial marker at the end of the previous chunk needs rechecking.
    let search_from = previous_len.saturating_sub(marker.len() - 1);
    body[search_from..]
        .windows(marker.len())
        .position(|window| window.eq_ignore_ascii_case(marker))
        .map(|offset| search_from + offset + marker.len())
}

pub(super) fn decoded_non_empty(bytes: &[u8]) -> bool {
    !bytes.is_empty()
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn assert_no_secrets(detail: &str) {
        for secret in ["TOPSECRET_123", "PASS", "FRAGSECRET", "user:"] {
            assert!(
                !detail.contains(secret),
                "error detail leaked secret {secret:?}: {detail}"
            );
        }
    }

    #[test]
    fn redact_url_for_error_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url_for_error("http://user:PASS@[::1]:8080/api?key=TOPSECRET_123#FRAGSECRET"),
            "http://[::1]:8080/api"
        );
        assert_eq!(
            redact_url_for_error("https://user:PASS@example.com:443/v1?api_key=TOPSECRET_123"),
            "https://example.com/v1"
        );
        assert_eq!(
            redact_url_for_error("https://user:PASS@[::1/path?api_key=TOPSECRET_123"),
            "<redacted>"
        );
        assert_eq!(
            redact_url_for_error("data:text/plain,TOPSECRET_123"),
            "data:<redacted>"
        );
    }

    #[tokio::test]
    async fn page_fetch_errors_redact_userinfo_query_and_fragment() {
        // 1. SSRF-blocked loopback and unresolvable hostnames
        let strict_rt = SearchRuntime::new(RuntimeConfig::default()).unwrap();
        for blocked_url in [
            "http://user:PASS@127.0.0.1/secret?api_key=TOPSECRET_123#FRAGSECRET",
            "http://user:PASS@nonexistent.invalid/secret?api_key=TOPSECRET_123#FRAGSECRET",
        ] {
            let page = strict_rt
                .fetch_page(blocked_url, &FetchOptions::default())
                .await;
            assert!(!page.ok, "expected refusal for {blocked_url}");
            assert_eq!(page.reason, "ssrf_blocked");
            assert_no_secrets(&page.detail);

            let (reason, detail) = strict_rt
                .fetch_raw(Method::GET, blocked_url, &[], &[], None, None, false)
                .await
                .unwrap_err();
            assert_eq!(reason, "ssrf_blocked");
            assert_no_secrets(&detail);
        }

        // 2. Invalid HTTP(S) URL paths in fetch_http_response (enforce_fetch_skip = false)
        for bad_url in [
            "https://user:PASS@[::1/path?api_key=TOPSECRET_123#FRAGSECRET",
            "ftp://user:PASS@example.com/file?api_key=TOPSECRET_123#FRAGSECRET",
            "http:///only-path?api_key=TOPSECRET_123#FRAGSECRET",
            "data:text/plain,TOPSECRET_123",
        ] {
            let (reason, detail) = strict_rt
                .fetch_raw(Method::GET, bad_url, &[], &[], None, None, false)
                .await
                .unwrap_err();
            assert_eq!(reason, "bad_url", "bad_url={bad_url}");
            assert_no_secrets(&detail);
        }

        // 3. Connect error (closed loopback port), including separate query_params
        let mut local_cfg = RuntimeConfig::default();
        local_cfg.safety.block_private_addresses = false;
        let local_rt = SearchRuntime::new(local_cfg).unwrap();

        let offline = tokio::net::TcpSocket::new_v4().unwrap();
        offline.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = offline.local_addr().unwrap().port();

        let closed_url = format!(
            "http://user:PASS@127.0.0.1:{closed_port}/search?api_key=TOPSECRET_123#FRAGSECRET"
        );
        let page = local_rt
            .fetch_page(&closed_url, &FetchOptions::default())
            .await;
        assert!(!page.ok);
        assert_no_secrets(&page.detail);
        assert!(
            page.detail
                .contains(&format!("http://127.0.0.1:{closed_port}/search")),
            "expected redacted origin+path in detail: {}",
            page.detail
        );

        let (_, detail) = local_rt
            .fetch_raw(
                Method::GET,
                &format!("http://127.0.0.1:{closed_port}/query"),
                &[],
                &[("api_key".into(), "TOPSECRET_123".into())],
                None,
                None,
                false,
            )
            .await
            .unwrap_err();
        assert_no_secrets(&detail);
        assert!(
            detail.contains(&format!("http://127.0.0.1:{closed_port}/query")),
            "expected redacted origin+path in detail: {detail}"
        );

        // 4. Body stream error (truncated response)
        let trunc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trunc_port = trunc_listener.local_addr().unwrap().port();
        let trunc_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = trunc_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                    .await;
            }
        });
        let (reason, detail) = local_rt
            .fetch_raw(
                Method::GET,
                &format!(
                    "http://user:PASS@127.0.0.1:{trunc_port}/stream?api_key=TOPSECRET_123#FRAGSECRET"
                ),
                &[],
                &[],
                None,
                Some(Duration::from_secs(2)),
                false,
            )
            .await
            .unwrap_err();
        let _ = trunc_task.await;
        assert_eq!(reason, "read_error");
        assert_no_secrets(&detail);
        assert!(
            detail.contains(&format!("http://127.0.0.1:{trunc_port}/stream")),
            "expected redacted origin+path in detail: {detail}"
        );

        // 5. Reqwest timeout error (directly via fetch_http_response so reqwest emits the error)
        let silent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent_listener.local_addr().unwrap().port();
        let silent_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = silent_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        let (reason, detail) = local_rt
            .fetch_http_response(
                Method::GET,
                &format!(
                    "http://user:PASS@127.0.0.1:{silent_port}/slow?api_key=TOPSECRET_123#FRAGSECRET"
                ),
                &[],
                &[],
                None,
                Duration::from_millis(50),
                false,
                None,
            )
            .await
            .unwrap_err();
        silent_task.abort();
        assert_eq!(reason, "timeout");
        assert_no_secrets(&detail);
        assert!(
            detail.contains(&format!("http://127.0.0.1:{silent_port}/slow")),
            "expected redacted origin+path in detail: {detail}"
        );

        // 6. Redirect to a disallowed scheme with secrets
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_port = redir_listener.local_addr().unwrap().port();
        let redir_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: ftp://user:PASS@example.com/hop?api_key=TOPSECRET_123#FRAGSECRET\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let (reason, detail) = local_rt
            .fetch_raw(
                Method::GET,
                &format!("http://127.0.0.1:{redir_port}/start"),
                &[],
                &[],
                None,
                Some(Duration::from_secs(2)),
                false,
            )
            .await
            .unwrap_err();
        let _ = redir_task.await;
        assert_eq!(reason, "bad_url");
        assert_no_secrets(&detail);
        assert!(
            detail.contains("ftp://example.com/hop"),
            "expected redacted redirect target in detail: {detail}"
        );

        // 7. Malformed HTTP response (http_error branch)
        let bad_http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_http_port = bad_http_listener.local_addr().unwrap().port();
        let bad_http_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = bad_http_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(b"NOT_HTTP\r\n\r\n").await;
            }
        });
        let (reason, detail) = local_rt
            .fetch_raw(
                Method::GET,
                &format!(
                    "http://user:PASS@127.0.0.1:{bad_http_port}/broken?api_key=TOPSECRET_123#FRAGSECRET"
                ),
                &[],
                &[],
                None,
                Some(Duration::from_secs(2)),
                false,
            )
            .await
            .unwrap_err();
        let _ = bad_http_task.await;
        assert_eq!(reason, "http_error");
        assert_no_secrets(&detail);
        assert!(
            detail.contains(&format!("http://127.0.0.1:{bad_http_port}/broken")),
            "expected redacted origin+path in detail: {detail}"
        );
    }
}
