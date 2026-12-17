//! Outbound HTTP for the node: JSON POST/GET with the process proxy settings.
//!
//! Every connection is node-to-server. Like the Python node (Requests), the
//! node honours `HTTP(S)_PROXY`/`ALL_PROXY` and `NO_PROXY` (host suffixes,
//! IPv4 CIDRs, `*`), never follows a redirect (a gateway redirect is a route
//! fact, not a destination), and never attaches ambient credentials.

use std::collections::HashMap;
use std::error::Error;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::net::ToSocketAddrs;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(unix)]
use tofu_resource_fabric::network::http_service::{ForwardProtocol, PROTOCOL_MEDIA_TYPE};
use tofu_resource_fabric::network::public_page::{
    PeerPageRequest, PublicPage, PublicPageReply, MAX_REPLY_BYTES, PEER_PAGE_PATH,
    STREAM_MEDIA_TYPE,
};

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

#[derive(Debug)]
pub enum HttpError {
    Timeout,
    Unreachable(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Timeout => write!(f, "timed out"),
            HttpError::Unreachable(detail) => write!(f, "unreachable: {detail}"),
        }
    }
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

fn split_host(url: &str) -> (String, String, Option<u16>) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, tail) = stripped.split_once(']').unwrap_or((stripped, ""));
        (
            h.to_string(),
            tail.strip_prefix(':').and_then(|p| p.parse().ok()),
        )
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()),
            None => (authority.to_string(), None),
        }
    };
    (scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), port)
}

fn cidr_contains(cidr: &str, host: &str) -> bool {
    let Some((net, bits)) = cidr.split_once('/') else {
        return false;
    };
    let (Ok(net), Ok(bits), Ok(ip)) = (
        net.parse::<Ipv4Addr>(),
        bits.parse::<u32>(),
        host.parse::<Ipv4Addr>(),
    ) else {
        return false;
    };
    if bits > 32 {
        return false;
    }
    let mask = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits)
    };
    (u32::from(net) & mask) == (u32::from(ip) & mask)
}

fn bypassed(host: &str, port: Option<u16>, no_proxy: &str) -> bool {
    no_proxy
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .any(|entry| {
            if entry == "*" {
                return true;
            }
            if entry.contains('/') {
                return cidr_contains(entry, host);
            }
            let entry = entry.to_ascii_lowercase();
            let (name, entry_port) = match entry.rsplit_once(':') {
                Some((n, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
                    (n.to_string(), p.parse::<u16>().ok())
                }
                _ => (entry.clone(), None),
            };
            if entry_port.is_some() && entry_port != port {
                return false;
            }
            let name = name.trim_start_matches('.');
            host == name || host.ends_with(&format!(".{name}"))
        })
}

/// The proxy for `url` per the process environment, or None for direct.
pub fn proxy_for(url: &str) -> Option<String> {
    let (scheme, host, port) = split_host(url);
    let no_proxy = env_first(&["no_proxy", "NO_PROXY"]).unwrap_or_default();
    if bypassed(&host, port, &no_proxy) {
        return None;
    }
    match scheme.as_str() {
        "https" => env_first(&["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]),
        _ => env_first(&["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]),
    }
}

fn build_agent(
    proxy: Option<&str>,
    public_page: bool,
    idle_timeout: Option<Duration>,
) -> Result<ureq::Agent, String> {
    let mut builder = ureq::AgentBuilder::new().redirects(0).no_delay(true);
    if let Some(timeout) = idle_timeout {
        builder = builder
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout);
    }
    if let Some(proxy) = proxy {
        builder =
            builder.proxy(ureq::Proxy::new(proxy).map_err(|e| format!("proxy {proxy}: {e}"))?);
    }
    if public_page && proxy.is_none() {
        builder = builder.resolver(|host: &str| {
            let addresses: Vec<_> = host.to_socket_addrs()?.collect();
            if addresses.iter().any(|address| {
                tofu_resource_fabric::network::public_page::is_forbidden_ip(address.ip())
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "non-public address",
                ));
            }
            Ok(addresses)
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let connector = native_tls::TlsConnector::new().map_err(|e| format!("tls: {e}"))?;
        builder = builder.tls_connector(std::sync::Arc::new(connector));
    }
    Ok(builder.build())
}

fn agent_for(url: &str) -> Result<ureq::Agent, HttpError> {
    agent_with_policy(url, false, None)
}

fn agent_with_policy(
    url: &str,
    public_page: bool,
    idle_timeout: Option<Duration>,
) -> Result<ureq::Agent, HttpError> {
    type AgentKey = (Option<String>, bool, Option<Duration>);
    static AGENTS: OnceLock<Mutex<HashMap<AgentKey, ureq::Agent>>> = OnceLock::new();
    let key = (proxy_for(url), public_page, idle_timeout);
    let mut agents = AGENTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(agent) = agents.get(&key) {
        return Ok(agent.clone());
    }
    let agent = build_agent(key.0.as_deref(), key.1, key.2).map_err(HttpError::Unreachable)?;
    agents.insert(key, agent.clone());
    Ok(agent)
}

fn response(result: Result<ureq::Response, ureq::Error>) -> Result<ureq::Response, HttpError> {
    match result {
        Ok(response) | Err(ureq::Error::Status(_, response)) => Ok(response),
        Err(ureq::Error::Transport(transport)) => {
            let text = transport.to_string();
            if text.contains("timed out") || text.contains("Timeout") {
                Err(HttpError::Timeout)
            } else {
                Err(HttpError::Unreachable(text))
            }
        }
    }
}

fn read_bounded_bytes<R: Read>(reader: R, max_bytes: usize) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HttpError::Timeout
            } else {
                HttpError::Unreachable(e.to_string())
            }
        })?;
    if body.len() > max_bytes {
        return Err(HttpError::Unreachable("response body exceeds limit".into()));
    }
    Ok(body)
}

fn finish(result: Result<ureq::Response, ureq::Error>) -> Result<Response, HttpError> {
    let response = response(result)?;
    let status = response.status();
    let body = read_bounded_bytes(response.into_reader(), crate::relay::MAX_BODY)?;
    Ok(Response { status, body })
}

pub fn post_json(
    url: &str,
    body: &serde_json::Value,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<Response, HttpError> {
    let bytes = serde_json::to_vec(body).map_err(|e| HttpError::Unreachable(e.to_string()))?;
    let mut request = agent_for(url)?
        .post(url)
        .timeout(timeout)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
    for (name, value) in headers {
        request = request.set(name, value);
    }
    finish(request.send_bytes(&bytes))
}

pub fn probe_status(url: &str, timeout: Duration) -> Result<u16, HttpError> {
    response(agent_for(url)?.head(url).timeout(timeout).call()).map(|reply| reply.status())
}

pub fn request_public_page(
    page: &PublicPage,
    method: &str,
    timeout: Duration,
) -> Result<ureq::Response, HttpError> {
    response(public_page_request(page, method, timeout, false)?.call())
}

pub(crate) fn open_http_service_stream(
    service: &tofu_resource_fabric::network::http_service::HttpService,
    timeout: Duration,
) -> Result<ureq::Response, PublicPageFailure> {
    let url = service.endpoint();
    let request = agent_with_policy(url, false, Some(timeout))
        .map_err(|_| PublicPageFailure::RequestFailed)?
        .get(url)
        .set("Accept-Encoding", "identity");
    try_web_request(request)
}

fn public_page_request(
    page: &PublicPage,
    method: &str,
    timeout: Duration,
    stream: bool,
) -> Result<ureq::Request, HttpError> {
    let url = page.target();
    let request = agent_with_policy(url, true, stream.then_some(timeout))?
        .request(method, url)
        .set("Accept-Encoding", "identity");
    Ok(if stream {
        request
    } else {
        request.timeout(timeout)
    })
}

#[derive(Debug)]
pub(crate) enum PublicPageFailure {
    ConnectionUnavailable,
    RequestFailed,
}

pub(crate) fn try_public_page(
    page: &PublicPage,
    timeout: Duration,
    stream: bool,
) -> Result<ureq::Response, PublicPageFailure> {
    let request = public_page_request(page, "GET", timeout, stream)
        .map_err(|_| PublicPageFailure::RequestFailed)?;
    try_web_request(request)
}

fn try_web_request(request: ureq::Request) -> Result<ureq::Response, PublicPageFailure> {
    match request.call() {
        Ok(response) | Err(ureq::Error::Status(_, response)) => Ok(response),
        Err(ureq::Error::Transport(error)) if can_borrow_route(&error) => {
            Err(PublicPageFailure::ConnectionUnavailable)
        }
        Err(ureq::Error::Transport(_)) => Err(PublicPageFailure::RequestFailed),
    }
}

fn can_borrow_route(error: &ureq::Transport) -> bool {
    // The public resolver reports forbidden answers via PermissionDenied.
    // Only DNS and TCP availability permit trying another node. Proxy HTTP
    // refusals, TLS errors, and failures after connection stay on this path.
    let io_kind = error
        .source()
        .and_then(|cause| cause.downcast_ref::<io::Error>())
        .map(io::Error::kind);
    match error.kind() {
        ureq::ErrorKind::Dns => !matches!(
            io_kind,
            Some(
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::InvalidInput
                    | io::ErrorKind::InvalidData
            )
        ),
        ureq::ErrorKind::ConnectionFailed => matches!(
            io_kind,
            Some(
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::NetworkDown
                    | io::ErrorKind::AddrNotAvailable
            )
        ),
        _ => false,
    }
}

pub(crate) enum BorrowedPage {
    Buffered(PublicPageReply),
    Stream(ureq::Response),
}

#[derive(Debug)]
pub(crate) enum BorrowPageFailure {
    PairingDenied,
    NoRoute,
    Upstream(&'static str),
}

impl BorrowPageFailure {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::PairingDenied => "This node has no active pairing with the selected Home.",
            Self::NoRoute => "The selected Home has no authorized paired route for this page.",
            Self::Upstream(message) => message,
        }
    }

    #[cfg(unix)]
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::PairingDenied => 403,
            Self::NoRoute => 404,
            Self::Upstream(_) => 502,
        }
    }
}

pub(crate) fn borrow_public_page(
    base: &str,
    credential: &str,
    request: &PeerPageRequest,
    stream: bool,
) -> Result<BorrowedPage, BorrowPageFailure> {
    use BorrowPageFailure::Upstream;
    let accept = if stream {
        STREAM_MEDIA_TYPE
    } else {
        "application/json"
    };
    let reply = post_peer_web(base, credential, request, accept)?;
    match reply.status() {
        200 => {}
        401 | 403 => return Err(BorrowPageFailure::PairingDenied),
        404 => return Err(BorrowPageFailure::NoRoute),
        _ => return Err(Upstream("The paired Home could not read this public page.")),
    }
    if stream && reply.header("Content-Type") == Some(STREAM_MEDIA_TYPE) {
        return Ok(BorrowedPage::Stream(reply));
    }
    serde_json::from_slice(&peer_web_body(reply)?)
        .map(BorrowedPage::Buffered)
        .map_err(|_| Upstream("The paired Home returned an invalid public webpage response."))
}

#[cfg(unix)]
pub(crate) fn forward_protocol(
    base: &str,
    credential: &str,
    request: &PeerPageRequest,
) -> Result<Option<ForwardProtocol>, BorrowPageFailure> {
    use BorrowPageFailure::Upstream;
    let reply = post_peer_web(base, credential, request, PROTOCOL_MEDIA_TYPE)?;
    match reply.status() {
        200 if reply.header("Content-Type") == Some(PROTOCOL_MEDIA_TYPE) => {
            serde_json::from_slice(&peer_web_body(reply)?)
                .map_err(|_| Upstream("The paired Home returned an invalid service protocol."))
        }
        // Older Homes treat the metadata request as an unsupported named web read.
        400 | 404 => Ok(None),
        401 | 403 => Err(BorrowPageFailure::PairingDenied),
        409 => Err(Upstream(
            "Use distinct IDs for HTTP and TCP services approved for this node.",
        )),
        _ => Err(Upstream(
            "The paired Home could not resolve the service protocol.",
        )),
    }
}

fn post_peer_web(
    base: &str,
    credential: &str,
    request: &PeerPageRequest,
    accept: &str,
) -> Result<ureq::Response, BorrowPageFailure> {
    use BorrowPageFailure::Upstream;
    let stream = accept == STREAM_MEDIA_TYPE;
    let url = format!("{base}{PEER_PAGE_PATH}");
    let ttl = crate::contract::bridge()["x-resource-limits"]["replay_retention_seconds"]
        .as_f64()
        .expect("desktop command lifetime is a number");
    let timeout = Duration::from_secs_f64(ttl);
    let post = agent_with_policy(&url, false, stream.then_some(timeout))
        .map_err(|_| Upstream("The paired Home route is unavailable."))?
        .post(&url);
    let post = if stream { post } else { post.timeout(timeout) };
    let body = serde_json::to_vec(request).expect("public page request serializes");
    response(
        post.set("Content-Type", "application/json")
            .set("Accept", accept)
            .set("X-Bridge-Secret", credential)
            .send_bytes(&body),
    )
    .map_err(|_| Upstream("The paired Home route is unavailable."))
}

fn peer_web_body(reply: ureq::Response) -> Result<Vec<u8>, BorrowPageFailure> {
    use BorrowPageFailure::Upstream;
    let mut body = Vec::new();
    reply
        .into_reader()
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| Upstream("The shared webpage response ended early."))?;
    if body.len() > MAX_REPLY_BYTES {
        return Err(Upstream(
            "The shared webpage response exceeds the bridge limit.",
        ));
    }
    Ok(body)
}

pub fn get(url: &str, timeout: Duration) -> Result<Response, HttpError> {
    finish(
        agent_for(url)?
            .get(url)
            .timeout(timeout)
            .set("Accept", "application/json")
            .call(),
    )
}

#[cfg(unix)]
pub(crate) fn get_workspace_stream(url: &str, credential: &str) -> Result<ureq::Response, String> {
    let response = agent_for(url)
        .map_err(|_| "The paired Home route is unavailable.")?
        .get(url)
        .set("X-Bridge-Secret", credential)
        .call()
        .map_err(|_| "The paired Home did not open the workspace stream.")?;
    if response.status() == 200 {
        Ok(response)
    } else {
        Err("The paired Home did not open the workspace stream.".into())
    }
}

#[cfg(unix)]
pub(crate) fn put_workspace_stream(
    url: &str,
    credential: &str,
    stream: impl std::io::Read,
) -> Result<(), String> {
    put_paired_stream(url, credential, stream, None)
}

#[cfg(unix)]
pub(crate) fn put_paired_stream(
    url: &str,
    credential: &str,
    stream: impl Read,
    idle_timeout: Option<Duration>,
) -> Result<(), String> {
    let refused = if idle_timeout.is_some() {
        "The paired Home did not accept the webpage stream."
    } else {
        "The paired Home did not accept the workspace stream."
    };
    let response = agent_with_policy(url, false, idle_timeout)
        .map_err(|_| "The paired Home route is unavailable.")?
        .put(url)
        .set("X-Bridge-Secret", credential)
        .set("Content-Type", "application/octet-stream")
        .send(stream)
        .map_err(|_| refused)?;
    if response.status() == 204 {
        Ok(())
    } else {
        Err(refused.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_matches_suffixes_ports_and_cidrs() {
        let list = "localhost,127.0.0.1,.internal.example.com,10.0.0.0/8,example.org:8443";
        assert!(bypassed("localhost", None, list));
        assert!(bypassed("a.internal.example.com", None, list));
        assert!(bypassed("internal.example.com", None, list));
        assert!(!bypassed("notexample_corp.com", None, list));
        assert!(bypassed("10.2.3.4", None, list));
        assert!(!bypassed("11.2.3.4", None, list));
        assert!(bypassed("example.org", Some(8443), list));
        assert!(!bypassed("example.org", Some(443), list));
        assert!(bypassed("anything", None, "*"));
        assert!(!bypassed("anything", None, ""));
    }

    #[test]
    fn hosts_are_split_from_urls() {
        assert_eq!(
            split_host("http://h.example:8080/p?q"),
            ("http".into(), "h.example".into(), Some(8080))
        );
        assert_eq!(
            split_host("https://[::1]:9/x"),
            ("https".into(), "::1".into(), Some(9))
        );
    }

    #[test]
    fn read_bounded_bytes_allows_exact_limit_and_stops_at_limit_plus_one() {
        struct CountingReader<'a, R> {
            inner: R,
            read: &'a mut usize,
        }
        impl<R: Read> Read for CountingReader<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                *self.read += n;
                Ok(n)
            }
        }

        let limit = crate::relay::MAX_BODY;
        let exact = vec![b'x'; limit];
        let mut read_exact = 0usize;
        let body = read_bounded_bytes(
            CountingReader {
                inner: io::Cursor::new(&exact),
                read: &mut read_exact,
            },
            limit,
        )
        .expect("exact MAX_BODY succeeds");
        assert_eq!(body.len(), limit);
        assert_eq!(read_exact, limit);

        let oversized = vec![b'x'; limit + 4096];
        let mut read_over = 0usize;
        let Err(err) = read_bounded_bytes(
            CountingReader {
                inner: io::Cursor::new(&oversized),
                read: &mut read_over,
            },
            limit,
        ) else {
            panic!("oversized body must fail");
        };
        assert_eq!(read_over, limit + 1);
        assert!(
            matches!(err, HttpError::Unreachable(ref msg) if msg == "response body exceeds limit"),
            "expected HttpError::Unreachable limit error, got {err:?}"
        );
    }
}
