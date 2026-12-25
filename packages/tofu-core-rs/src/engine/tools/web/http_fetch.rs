use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::sync::Arc;

use rustls::pki_types::ServerName;
use tofu_resource_fabric::{
    network::public_page::PublicWebRead, workspace_execution::CommandServiceReview,
};

use crate::engine::cancel::CancelToken;
use crate::engine::provider_wire::{HttpScheme, HttpStreamingTransport, ParsedHttpUrl};

use super::http_wire::*;
use super::*;

pub fn http_fetch(
    config: &WebToolConfig,
    method: &str,
    url: &str,
    extra_headers: &[(String, String)],
    body: Option<&[u8]>,
    allow_private_override: bool,
    cancel: &CancelToken,
) -> Result<HttpResponse, HttpFetchError> {
    http_fetch_with_policy(
        config,
        method,
        url,
        extra_headers,
        body,
        allow_private_override,
        cancel,
        RedirectPolicy::Follow,
    )
}

/// Fetch without following any HTTP redirect response.
///
/// This is the explicit media-provider policy: a billable POST (or poll) that
/// receives a 3xx is already delivered and must never be re-dispatched to a
/// redirect target. General web fetching keeps [`RedirectPolicy::Follow`].
pub fn http_fetch_no_redirect(
    config: &WebToolConfig,
    method: &str,
    url: &str,
    extra_headers: &[(String, String)],
    body: Option<&[u8]>,
    allow_private_override: bool,
    cancel: &CancelToken,
) -> Result<HttpResponse, HttpFetchError> {
    http_fetch_with_policy(
        config,
        method,
        url,
        extra_headers,
        body,
        allow_private_override,
        cancel,
        RedirectPolicy::Never,
    )
}

fn http_fetch_with_policy(
    config: &WebToolConfig,
    method: &str,
    url: &str,
    extra_headers: &[(String, String)],
    body: Option<&[u8]>,
    allow_private_override: bool,
    cancel: &CancelToken,
    redirect_policy: RedirectPolicy,
) -> Result<HttpResponse, HttpFetchError> {
    read_http_response(
        config,
        FetchRequest {
            method,
            url,
            extra_headers,
            body,
            allow_private_override,
            download: false,
            fetch_quality_skip: &[],
            redirect_policy,
        },
        cancel,
    )
}

pub(super) fn read_http_response(
    config: &WebToolConfig,
    request: FetchRequest<'_>,
    cancel: &CancelToken,
) -> Result<HttpResponse, HttpFetchError> {
    let (final_url, headers, (body, truncated)) =
        fetch_body(config, request, cancel, |headers, body, relay_truncated| {
            if relay_truncated || headers.content_encoding.is_empty() {
                let (bytes, truncated) = read_bounded_body(body, config.max_body_bytes, cancel)?;
                return Ok((bytes, truncated || relay_truncated));
            }
            let (raw, body_truncated) = read_bounded_body(body, config.max_body_bytes, cancel)?;
            let (decoded, decode_truncated) = decompress_body(
                raw,
                &headers.content_encoding,
                config
                    .max_body_bytes
                    .saturating_mul(4)
                    .max(config.max_body_bytes),
            )?;
            Ok((decoded, body_truncated || decode_truncated))
        })?;
    Ok(HttpResponse {
        final_url,
        status: headers.status,
        content_type: headers.content_type,
        body,
        truncated,
        etag: headers.etag,
        last_modified: headers.last_modified,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RedirectPolicy {
    Follow,
    Never,
}

pub(super) struct FetchRequest<'a> {
    pub(super) method: &'a str,
    pub(super) url: &'a str,
    pub(super) extra_headers: &'a [(String, String)],
    pub(super) body: Option<&'a [u8]>,
    pub(super) allow_private_override: bool,
    pub(super) download: bool,
    pub(super) fetch_quality_skip: &'a [String],
    pub(super) redirect_policy: RedirectPolicy,
}

pub(super) fn fetch_body<T>(
    config: &WebToolConfig,
    request: FetchRequest<'_>,
    cancel: &CancelToken,
    mut receive: impl FnMut(&ResponseHeaders, &mut dyn Read, bool) -> Result<T, HttpFetchError>,
) -> Result<(String, ResponseHeaders, T), HttpFetchError> {
    let FetchRequest {
        method,
        url,
        extra_headers,
        body,
        allow_private_override,
        download,
        fetch_quality_skip,
        redirect_policy,
    } = request;
    if cancel.is_cancelled() {
        return Err(HttpFetchError::Cancelled);
    }
    let url = url.trim();
    if let Some(id) = tofu_resource_fabric::network::http_service::parse_address(url) {
        if method != "GET" || !extra_headers.is_empty() || body.is_some() {
            return Err(HttpFetchError::Refused(
                "Named HTTP resources support GET without caller headers or a body.".into(),
            ));
        }
        let reply =
            receive_shared_web_stream(config, SharedWebTarget::Service(&id), cancel, &mut receive)?;
        let direct_failure = || "No authorized paired node can read this HTTP service.".to_owned();
        return match reply {
            PublicWebRead::Response((headers, Some(body))) => Ok((url.to_owned(), headers, body)),
            PublicWebRead::ApprovalRequired { review } => {
                Err(HttpFetchError::SharedRouteApproval {
                    direct_failure: direct_failure(),
                    review,
                })
            }
            _ => Err(HttpFetchError::Network(direct_failure())),
        };
    }
    let allow_private = config.allow_private_ips || allow_private_override;
    let proxy = match &config.proxy_url {
        Some(raw) => Some(parse_proxy(raw)?),
        None => None,
    };
    let tls_cfg = match &config.tls_config {
        Some(cfg) => Arc::clone(cfg),
        None => HttpStreamingTransport::default_tls_config()
            .map_err(|err| HttpFetchError::PreSend(format!("TLS init failed: {err:?}")))?,
    };

    let mut current_url = url.trim().to_owned();
    let mut current_method = method.to_owned();
    let mut current_body = body.map(|b| b.to_vec());
    let mut request_dispatched = false;

    for hop in 0..=config.max_redirects {
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let after_dispatch = |err: HttpFetchError| {
            if request_dispatched {
                err.after_request_dispatched()
            } else {
                err
            }
        };
        let parsed = ParsedHttpUrl::parse(&current_url).map_err(|err| {
            after_dispatch(HttpFetchError::Refused(format!(
                "invalid URL {current_url:?}: {err:?}"
            )))
        })?;
        if let Some(rule) =
            tofu_search_native::safety::blocked_url(&current_url, fetch_quality_skip)
        {
            return Err(HttpFetchError::FetchQuality {
                rule,
                redirected: hop > 0 || request_dispatched,
            });
        }
        let connection = connect_http_hop(
            &parsed,
            proxy.as_ref().map(|proxy| &proxy.parsed),
            allow_private,
            config.timeout,
        )
        .map_err(after_dispatch);
        let (headers, response) = match connection {
            Ok(mut tcp) => {
                let _ = tcp.set_read_timeout(Some(config.timeout));
                let _ = tcp.set_write_timeout(Some(config.timeout));
                let _ = tcp.set_nodelay(true);

                let cancel_sock = tcp.try_clone().map_err(|err| {
                    after_dispatch(HttpFetchError::PreSend(format!(
                        "socket clone failed: {err}"
                    )))
                })?;
                let _cancel_guard = cancel.on_cancel(move || {
                    let _ = cancel_sock.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return Err(HttpFetchError::Cancelled);
                }

                let request_target = if proxy.is_some() && parsed.scheme == HttpScheme::Http {
                    current_url.as_str()
                } else {
                    parsed.path.as_str()
                };
                let encoding = if download {
                    "identity"
                } else {
                    "gzip, deflate"
                };
                let mut wire = Vec::with_capacity(256 + current_body.as_ref().map_or(0, Vec::len));
                let _ = write!(
                    wire,
                    "{current_method} {request_target} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: {encoding}\r\nConnection: close\r\n",
                    parsed.host_header()
                );
                for (name, default) in [
                    ("User-Agent", "TofuEngine/1.0"),
                    ("Accept", "text/html,application/xhtml+xml,application/json,text/plain;q=0.9,*/*;q=0.5"),
                ] {
                    if !extra_headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)) {
                        let _ = write!(wire, "{name}: {default}\r\n");
                    }
                }
                for (k, v) in extra_headers {
                    if k.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
                        || v.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
                    {
                        return Err(after_dispatch(HttpFetchError::Refused(
                            "invalid control character in request header".into(),
                        )));
                    }
                    if k.eq_ignore_ascii_case("host")
                        || k.eq_ignore_ascii_case("connection")
                        || k.eq_ignore_ascii_case("content-length")
                    {
                        continue;
                    }
                    let _ = write!(wire, "{k}: {v}\r\n");
                }
                if parsed.scheme == HttpScheme::Http {
                    if let Some(proxy) = proxy.as_ref() {
                        if let Some(authorization) = proxy.authorization.as_ref() {
                            let _ = write!(wire, "Proxy-Authorization: {authorization}\r\n");
                        }
                    }
                }
                if let Some(ref payload) = current_body {
                    let _ = write!(wire, "Content-Length: {}\r\n", payload.len());
                }
                wire.extend_from_slice(b"\r\n");
                if let Some(ref payload) = current_body {
                    wire.extend_from_slice(payload);
                }

                match parsed.scheme {
                    HttpScheme::Http => single_http_roundtrip(tcp, &wire, cancel, &mut receive)
                        .map_err(after_dispatch)?,
                    HttpScheme::Https => {
                        if let Some(proxy) = proxy.as_ref() {
                            establish_connect_tunnel(
                                &mut tcp,
                                &parsed.authority(),
                                proxy.authorization.as_deref(),
                                cancel,
                            )
                            .map_err(after_dispatch)?;
                        }
                        let server_name =
                            ServerName::try_from(parsed.host.clone()).map_err(|err| {
                                after_dispatch(HttpFetchError::Refused(format!(
                                    "invalid TLS server name: {err}"
                                )))
                            })?;
                        let conn = rustls::ClientConnection::new(Arc::clone(&tls_cfg), server_name)
                            .map_err(|err| {
                                after_dispatch(HttpFetchError::PreSend(format!(
                                    "TLS init failed: {err}"
                                )))
                            })?;
                        let tls_stream = rustls::StreamOwned::new(conn, tcp);
                        single_http_roundtrip(tls_stream, &wire, cancel, &mut receive)
                            .map_err(after_dispatch)?
                    }
                }
            }
            Err(
                HttpFetchError::Network(direct_failure) | HttpFetchError::PreSend(direct_failure),
            ) if method == "GET"
                && body.is_none()
                && extra_headers.iter().all(|(name, _)| {
                    name.eq_ignore_ascii_case("if-none-match")
                        || name.eq_ignore_ascii_case("if-modified-since")
                }) =>
            {
                let shared = if download {
                    let Some(page) =
                        tofu_resource_fabric::network::public_page::PublicPage::parse(&current_url)
                    else {
                        return Err(HttpFetchError::Network(direct_failure));
                    };
                    receive_shared_web_stream(
                        config,
                        SharedWebTarget::PublicPage(&page),
                        cancel,
                        &mut receive,
                    )?
                } else {
                    match read_shared_public_page(config, &current_url, cancel)? {
                        PublicWebRead::Response((headers, body, truncated)) => {
                            let result = if redirects(&headers) {
                                None
                            } else {
                                Some(receive(&headers, &mut body.as_slice(), truncated)?)
                            };
                            PublicWebRead::Response((headers, result))
                        }
                        PublicWebRead::Unavailable => PublicWebRead::Unavailable,
                        PublicWebRead::ApprovalRequired { review } => {
                            PublicWebRead::ApprovalRequired {
                                review: review.into(),
                            }
                        }
                    }
                };
                match shared {
                    PublicWebRead::Response(result) => result,
                    PublicWebRead::Unavailable => {
                        return Err(HttpFetchError::Network(direct_failure))
                    }
                    PublicWebRead::ApprovalRequired { review } => {
                        return Err(HttpFetchError::SharedRouteApproval {
                            direct_failure,
                            review,
                        });
                    }
                }
            }
            Err(error) => return Err(after_dispatch(error)),
        };
        request_dispatched = true;

        if matches!(headers.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(ref loc) = headers.location {
                if hop >= config.max_redirects {
                    return Err(HttpFetchError::Network(format!(
                        "exceeded maximum redirects ({})",
                        config.max_redirects
                    )));
                }
                if redirect_policy == RedirectPolicy::Never {
                    return Err(HttpFetchError::Network(format!(
                        "HTTP {} redirect not followed",
                        headers.status
                    )));
                }
                current_url = resolve_redirect_url(&parsed, loc)?;
                if headers.status == 303 {
                    current_method = "GET".to_owned();
                    current_body = None;
                }
                continue;
            }
        }

        let body =
            response.ok_or_else(|| HttpFetchError::Network("response body missing".into()))?;
        return Ok((current_url, headers, body));
    }

    Err(HttpFetchError::Network("redirect loop terminated".into()))
}

pub(in crate::engine::tools) fn download_to(
    config: &WebToolConfig,
    url: &str,
    output: &mut impl Write,
    cancel: &CancelToken,
) -> Result<(String, u64), HttpFetchError> {
    let (url, _, count) = fetch_body(
        config,
        FetchRequest {
            method: "GET",
            url,
            extra_headers: &[],
            body: None,
            allow_private_override: false,
            download: true,
            fetch_quality_skip: &[],
            redirect_policy: RedirectPolicy::Follow,
        },
        cancel,
        |headers, body, truncated| {
            if !(200..300).contains(&headers.status) || headers.status == 206 {
                return Err(HttpFetchError::Network(format!(
                    "HTTP {} did not return a complete file",
                    headers.status
                )));
            }
            if truncated
                || (!headers.content_encoding.is_empty()
                    && !headers.content_encoding.eq_ignore_ascii_case("identity"))
            {
                return Err(HttpFetchError::Network(
                    "The source did not deliver complete unencoded file bytes.".into(),
                ));
            }
            let count = io::copy(body, output).map_err(|error| {
                if cancel.is_cancelled() {
                    HttpFetchError::Cancelled
                } else {
                    HttpFetchError::Network(format!("file transfer failed: {error}"))
                }
            })?;
            if headers.status != 204
                && !headers.chunked
                && headers.content_length.is_some_and(|length| count != length)
            {
                return Err(HttpFetchError::Network(
                    "The file length did not match the source response.".into(),
                ));
            }
            Ok(count)
        },
    )?;
    Ok((url, count))
}

pub(super) enum SharedWebTarget<'a> {
    PublicPage(&'a tofu_resource_fabric::network::public_page::PublicPage),
    Service(&'a tofu_resource_fabric::ServiceId),
}

pub(super) fn receive_shared_web_stream<T>(
    config: &WebToolConfig,
    target: SharedWebTarget<'_>,
    cancel: &CancelToken,
    receive: &mut impl FnMut(&ResponseHeaders, &mut dyn Read, bool) -> Result<T, HttpFetchError>,
) -> Result<PublicWebRead<(ResponseHeaders, Option<T>), CommandServiceReview>, HttpFetchError> {
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::network::relay_socket;
        let Some(endpoint) = config.home_resources.as_ref() else {
            return Ok(PublicWebRead::Unavailable);
        };
        let Ok(stream) = relay_socket::connect(&endpoint.data_dir, config.timeout) else {
            return Ok(PublicWebRead::Unavailable);
        };
        let cancel_stream = stream
            .try_clone()
            .map_err(|e| HttpFetchError::Network(e.to_string()))?;
        let _cancel = cancel.on_cancel(move || {
            let _ = cancel_stream.shutdown(Shutdown::Both);
        });
        let reply = match target {
            SharedWebTarget::PublicPage(page) => {
                relay_socket::request_public_stream_with_review(stream, endpoint.owner, page)
                    .map(|reply| reply.map_review(CommandServiceReview::PublicWeb))
            }
            SharedWebTarget::Service(id) => {
                relay_socket::request_http_service_with_review(stream, endpoint.owner, id)
                    .map(|reply| reply.map_review(CommandServiceReview::Named))
            }
        };
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let (head, mut body) = match reply
            .map_err(|error| HttpFetchError::Network(format!("shared HTTP stream: {error}")))?
        {
            PublicWebRead::Response(value) => value,
            PublicWebRead::Unavailable => return Ok(PublicWebRead::Unavailable),
            PublicWebRead::ApprovalRequired { review } => {
                return Ok(PublicWebRead::ApprovalRequired { review })
            }
        };
        let headers = ResponseHeaders {
            status: head.status,
            location: head.location,
            content_type: head.content_type,
            content_encoding: String::new(),
            chunked: false,
            content_length: head.content_length,
            etag: String::new(),
            last_modified: String::new(),
        };
        let result = if redirects(&headers) {
            None
        } else {
            Some(receive(&headers, &mut body, false)?)
        };
        Ok(PublicWebRead::Response((headers, result)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, cancel, receive);
        match target {
            SharedWebTarget::PublicPage(page) => {
                let _ = page;
            }
            SharedWebTarget::Service(id) => {
                let _ = id;
            }
        };
        Ok(PublicWebRead::Unavailable)
    }
}
