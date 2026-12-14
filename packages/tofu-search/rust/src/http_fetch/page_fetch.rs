use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, LOCATION, USER_AGENT,
};
use reqwest::Method;

use crate::passages::select_relevant_passages;
use crate::pyurl;
use crate::readability::{decode_html_bytes, extract_readable_document, parse_charset_from_ct};
use crate::safety::{
    check_url_fetchable_async, is_text_asset_ct, looks_like_text_asset, normalize_code_hosting_url,
};

use super::config::*;
use super::SearchRuntime;

/// A loopback HTTP proxy is the local network authority: it resolves the
/// destination hostname inside the tunnel. Resolving it first on this host is
/// both redundant and wrong when the system resolver is poisoned (for example
/// `en.wikipedia.org` returns NXDOMAIN while the proxy reaches it). Remote
/// proxies keep the local preflight so a proxy cannot be used to reach a
/// private address chosen by the model.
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

        for hop in 0..=MAX_REDIRECTS {
            // Validate every hop against blocklist + SSRF guard BEFORE connecting!
            if enforce_fetch_skip {
                if let Err(refusal) = check_url_fetchable_async(
                    &current_url,
                    &policy,
                    loopback_proxy_resolves_dns(self.config.proxy_url.as_deref()),
                )
                .await
                {
                    return Err((refusal.reason, refusal.detail));
                }
            } else {
                // Still enforce skip_domains + SSRF on API/provider calls.
                let mut api_policy = policy.clone();
                api_policy.fetch_skip_domains.clear();
                let Ok(parsed) = pyurl::urlsplit(&current_url, "") else {
                    return Err((
                        "bad_url".into(),
                        format!("Invalid HTTP(S) URL: {current_url}"),
                    ));
                };
                if !matches!(parsed.scheme.as_str(), "http" | "https") || parsed.netloc.is_empty() {
                    return Err((
                        "bad_url".into(),
                        format!("Invalid HTTP(S) URL: {current_url}"),
                    ));
                }
                if let Some(entry) =
                    crate::safety::blocked_url(&current_url, &api_policy.skip_domains)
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
                        .zip(reqwest::Url::parse(&current_url).ok())
                        .is_some_and(|(configured, requested)| {
                            configured.origin() == requested.origin()
                        });
                if api_policy.block_private_addresses
                    && !same_configured_metasearch
                    && !loopback_proxy_resolves_dns(self.config.proxy_url.as_deref())
                {
                    let host = pyurl::hostname(&parsed.netloc).unwrap_or_default();
                    if !crate::safety::check_host_safe_async(&host, &api_policy.allow_private_hosts)
                        .await
                    {
                        return Err((
                            "ssrf_blocked".into(),
                            format!("Blocked by SSRF guard: private host '{host}'"),
                        ));
                    }
                }
            }

            let mut hdrs = HeaderMap::new();
            if let Ok(ua) = HeaderValue::from_str(&self.config.user_agent) {
                hdrs.insert(USER_AGENT, ua);
            }
            hdrs.insert(
                ACCEPT,
                HeaderValue::from_static(
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                ),
            );
            hdrs.insert(
                ACCEPT_LANGUAGE,
                HeaderValue::from_static("en-US,en;q=0.9,zh-CN;q=0.8"),
            );
            for (k, v) in &self.config.custom_headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    hdrs.insert(hn, hv);
                }
            }
            for (k, v) in extra_headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    hdrs.insert(hn, hv);
                }
            }

            let mut req = self
                .client
                .request(current_method.clone(), &current_url)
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
                    if e.is_timeout() {
                        ("timeout".to_string(), format!("Request timed out: {e}"))
                    } else if e.is_connect() {
                        (
                            "connect_error".to_string(),
                            format!("Connection failed: {e}"),
                        )
                    } else {
                        ("http_error".to_string(), format!("HTTP error: {e}"))
                    }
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
                let next = request_url
                    .join(loc.trim())
                    .map_err(|_| ("bad_url".into(), "Invalid redirect target.".into()))?;
                if self.transport.is_some() && request_url.origin() != next.origin() {
                    return Err((
                        "redirect_refused".into(),
                        "Cross-origin redirect refused for a provider or credentialed request."
                            .into(),
                    ));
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
                let chunk = chunk_res
                    .map_err(|e| ("read_error".to_string(), format!("Body stream error: {e}")))?;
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
