//! Native Rust `web_search` and `web_fetch` / `fetch_url` built-in tool adapters.
//!
//! Responsibility:
//! - Pure-Rust HTTP/1.1 + HTTPS/TLS (`rustls` + `ring` + `webpki-roots` + `flate2`)
//!   fetch client with fail-closed SSRF protection on initial targets AND every
//!   redirect hop, bounded redirects/body size, explicit proxy routing, and
//!   immediate `CancelToken` socket shutdown.
//! - Native in-process `tofu_search_native` search provider parsing,
//!   dedup/fusion/BM25+RRF ranking, and result formatting.
//! - Shared native document extraction and query-focused passage selection.
//! - Concurrent batch `web_search` and `web_fetch` execution spawning one OS
//!   thread per query/URL (Design Principle 3: zero CPU/RAM pool caps or
//!   concurrency semaphores).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use rustls::pki_types::ServerName;
use serde_json::{json, Value};
use tofu_resource_fabric::network::public_page::is_forbidden_hostname;
pub use tofu_resource_fabric::network::public_page::is_forbidden_ip;
use tofu_resource_fabric::{
    network::public_page::PublicWebRead, workspace_execution::CommandServiceReview,
};
use tofu_search_native::evidence::{
    document_sections, select_document_sections, DocumentSection, EvidencePage,
};
use tofu_search_native::formatting::{format_search_for_tool_response, FormatOptions};
use tofu_search_native::fusion::{fuse_and_rank_batches, FusePipelineOptions, SearchCandidate};
use tofu_search_native::passages::select_relevant_passages;
use tofu_search_native::providers_api;
use tofu_search_native::readability::{
    decode_html_bytes, extract_readable_document, parse_charset_from_ct,
};
use tofu_search_native::vertical_parsers::{
    parse_ddg_instant_answer_json, parse_gateway_json, parse_searxng_json, EngineRow,
};

use crate::engine::cancel::CancelToken;
use crate::engine::provider_wire::{
    read_http1_head, Http1BodyReader, HttpScheme, HttpStreamingTransport, ParsedHttpUrl,
};
use crate::engine::types::ToolRun;

use super::browser::BrowserPageReader;
use super::mcp::McpHostClient;
use super::web_archive::{ArchivedPage, EvidenceArchive};
use super::web_evidence::{augment_search, prior_evidence_output, SearchHit};
use super::web_records::{greenhouse_posting, AshbyPosting, PublishedPosting};

/// Matches `packages/tofu-core-rs/src/tools_catalog`.
pub const WEB_SEARCH_MAX_QUERY_CHARS: usize = 400;
/// Default result count shared by managed search, candidate reads and the
/// fallback provider path. This is the caller-visible result allowance, not a
/// hidden depth cap.
pub const DEFAULT_WEB_SEARCH_RESULTS: usize = 6;
/// Soft target for one `web_search` call. Discovery has its own five-second
/// wave; any time left is available to the evidence read pass, so a fast
/// search gets more reading time instead of a fixed split. A read already in
/// flight may finish after this point when it is about to supply evidence.
const WEB_SEARCH_TOOL_BUDGET: Duration = Duration::from_millis(9_500);
/// Default maximum raw HTTP response bytes read per fetch (2 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Default maximum extracted characters returned to the model per page/search.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 20_000;
/// Default maximum HTTP redirect hops followed per fetch.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
/// Default HTTP connect / read / write timeout.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn search_parameters() -> Value {
    let freshness = json!({"type":"string","enum":["day","week","month","year"],
        "description":"Ask providers that support a time filter to prefer this period."});
    let max_results = json!({"type":"integer","minimum":1,"maximum":20});
    let depth = json!({"type":"string","enum":["scan","standard","deep"],
        "description":"scan returns discovery snippets only. standard also reads every returned result, reuses owner-scoped prior evidence, and returns exact supporting passages with coverage and gaps. deep additionally follows the strongest query-relevant source link from each page and routes named entities to their Wikidata-declared official website. Blocked sources may be retried through the paired browser and a public Internet Archive snapshot."});
    json!({"type":"object", "properties":{
        "query":{"type":"string"},
        "queries":{"type":"array","minItems":1,"description":"Independent queries for distinct sources, facets or languages.","items":{"anyOf":[
            {"type":"string"}, {"type":"object","properties":{
                "query":{"type":"string"},"freshness":freshness,"max_results":max_results,"depth":depth
            },"required":["query"]}
        ]}},
        "freshness":freshness,"max_results":max_results,"depth":depth,
        "max_chars":{"type":"integer","description":"Character budget for returned source excerpts."}
    },"anyOf":[{"required":["query"]},{"required":["queries"]}]})
}

pub(crate) fn fetch_parameters() -> Value {
    json!({"type":"object", "properties":{
        "url":{"type":"string"},
        "urls":{"type":"array","minItems":1,"items":{"type":"string"}},
        "query":{"type":"string","description":"Focus the returned original passages on this question or fact."},
        "outline":{"type":"boolean","description":"Return a numbered section outline instead of the full text. Read a section with sections:[n]."},
        "sections":{"type":"array","items":{"type":"integer","minimum":1},"description":"Read only these 1-based section numbers from the outline."},
        "max_chars":{"type":"integer","description":"Character budget for returned excerpts."}
    },"anyOf":[{"required":["url"]},{"required":["urls"]}]})
}

pub fn search_enabled(context: &serde_json::Map<String, Value>) -> bool {
    context
        .get("searchMode")
        .or_else(|| context.get("search_mode"))
        .and_then(Value::as_str)
        != Some("off")
        && !context
            .get("disabledTools")
            .or_else(|| context.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|name| name == "web_search"))
}

pub fn advertise_search(specs: &mut Vec<Value>) {
    if !specs.iter().any(is_search_spec) {
        specs.push(json!({"type":"function","function":{
            "name":"web_search",
            "description":"Research the web. standard depth reads the returned pages, reuses owner-scoped prior evidence, and gives exact supporting passages with per-facet coverage, gaps and observed value conflicts; scan returns discovery snippets only; deep also follows the strongest query-relevant link from each page and routes named entities to their Wikidata-declared official website. Blocked sources may be retried through the paired browser and a public Internet Archive snapshot, with provenance labels. Batch independent queries for distinct questions or sources. When you know an official domain or path, use site: to search that scope. Missing or partial coverage does not establish absence.",
            "parameters":search_parameters()
        }}));
    }
}

pub fn advertise_fetch(specs: &mut Vec<Value>) {
    if !specs.iter().any(|spec| {
        ["web_fetch", "fetch_url"]
            .iter()
            .any(|name| spec["name"] == *name || spec["function"]["name"] == *name)
    }) {
        specs.push(json!({"type":"function","function":{
            "name":"web_fetch",
            "description":"Read original public pages or an approved HTTP resource at its tofu://service/<id> address. Batch distinct URLs and focus query on missing evidence. For long pages use outline to map sections, then sections:[n] to read only the needed sections. Previously read pages are revalidated from the owner archive. Blocked pages may be read through the paired browser or a public Internet Archive snapshot; keep the returned Source/Archived labels. Once the requested facts have primary support and material conflicts are addressed, answer from the evidence already read. Re-read a source when a specific requested fact is still missing. Report access failures and label excerpts accurately.",
            "parameters":fetch_parameters()
        }}));
    }
}

pub fn is_search_spec(spec: &Value) -> bool {
    spec["name"] == "web_search" || spec["function"]["name"] == "web_search"
}

/// Supported search API response formats for pure-Rust `web_search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchProviderKind {
    #[default]
    Auto,
    Searxng,
    Tavily,
    Brave,
    DuckDuckGo,
    Gateway,
}

impl SearchProviderKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "searxng" => Self::Searxng,
            "tavily" => Self::Tavily,
            "brave" => Self::Brave,
            "ddg" | "duckduckgo" => Self::DuckDuckGo,
            "gateway" => Self::Gateway,
            _ => Self::Auto,
        }
    }

    pub fn cli_provider_name(self) -> Option<&'static str> {
        match self {
            Self::Searxng => Some("searxng"),
            Self::Tavily => Some("tavily"),
            Self::Brave => Some("brave"),
            Self::DuckDuckGo => Some("ddg"),
            Self::Gateway => Some("gateway"),
            Self::Auto => None,
        }
    }
}

/// The private resource endpoint for the authenticated Home of this Turn.
#[derive(Clone)]
pub struct HomeResourceEndpoint {
    pub data_dir: PathBuf,
    pub owner: u64,
}

/// Explicit configuration for native Rust `web_search` and `web_fetch` tools.
#[derive(Clone)]
pub struct WebToolConfig {
    pub search_enabled: bool,
    pub search_endpoint: Option<String>,
    pub search_provider: SearchProviderKind,
    pub search_api_key: Option<String>,
    pub proxy_url: Option<String>,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    /// When `false` (production default), `web_fetch` refuses loopback, RFC1918
    /// private, link-local (including cloud metadata `169.254.169.254`), ULA,
    /// unspecified, and multicast targets on initial URLs AND every redirect hop.
    pub allow_private_ips: bool,
    pub timeout: Duration,
    pub max_redirects: usize,
    pub max_body_bytes: usize,
    pub max_output_chars: usize,
    pub home_resources: Option<HomeResourceEndpoint>,
    /// Owner Settings used for the public reader's fetch-quality policy.
    pub fetch_quality_settings: Option<PathBuf>,
    /// Keyless Internet Archive availability endpoint, overridable by the
    /// operator or a test fixture.
    pub wayback_endpoint: String,
    /// CDX fallback when the closest Wayback capture is not a readable 200.
    pub wayback_cdx_endpoint: String,
    /// Wayback snapshot URL base (`.../web`).
    pub wayback_web_base: String,
    /// Keyless Wikidata entity search and entity-data endpoints.
    pub wikidata_api: String,
    pub wikidata_entity: String,
    /// Official EUR-Lex ELI base for deterministic EU act routing.
    pub eurlex_eli_base: String,
    /// Paired-browser reader used only after the public reader refuses or
    /// cannot extract a source. `None` keeps the existing no-browser path.
    pub browser_reader: Option<Arc<dyn BrowserPageReader>>,
}

impl Default for WebToolConfig {
    fn default() -> Self {
        Self {
            search_enabled: true,
            search_endpoint: None,
            search_provider: SearchProviderKind::Auto,
            search_api_key: None,
            proxy_url: None,
            tls_config: None,
            allow_private_ips: false,
            timeout: DEFAULT_HTTP_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            home_resources: None,
            fetch_quality_settings: None,
            wayback_endpoint: "https://archive.org/wayback/available".into(),
            wayback_cdx_endpoint: "https://web.archive.org/cdx/search/cdx".into(),
            wayback_web_base: "https://web.archive.org/web".into(),
            wikidata_api: "https://www.wikidata.org/w/api.php".into(),
            wikidata_entity: "https://www.wikidata.org/wiki/Special:EntityData".into(),
            eurlex_eli_base: "https://eur-lex.europa.eu/eli".into(),
            browser_reader: None,
        }
    }
}

impl fmt::Debug for WebToolConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebToolConfig")
            .field("search_endpoint", &self.search_endpoint)
            .field("search_provider", &self.search_provider)
            .field(
                "search_api_key",
                &self.search_api_key.as_ref().map(|_| "[redacted]"),
            )
            .field("proxy_url", &self.proxy_url)
            .field("allow_private_ips", &self.allow_private_ips)
            .field("timeout", &self.timeout)
            .field("max_redirects", &self.max_redirects)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_output_chars", &self.max_output_chars)
            .field("wayback_endpoint", &self.wayback_endpoint)
            .field("wayback_cdx_endpoint", &self.wayback_cdx_endpoint)
            .field("wayback_web_base", &self.wayback_web_base)
            .field("wikidata_api", &self.wikidata_api)
            .field("wikidata_entity", &self.wikidata_entity)
            .field("eurlex_eli_base", &self.eurlex_eli_base)
            .field("browser_reader", &self.browser_reader.is_some())
            .finish()
    }
}

// ── SSRF / Network validation ────────────────────────────────────────────────

fn resolve_checked_addrs(
    parsed: &ParsedHttpUrl,
    allow_private_ips: bool,
) -> Result<Vec<SocketAddr>, HttpFetchError> {
    if !allow_private_ips && is_forbidden_hostname(&parsed.host) {
        return Err(HttpFetchError::Refused(format!(
            "URL host {:?} is blocked by SSRF policy",
            parsed.host
        )));
    }
    if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        if !allow_private_ips && is_forbidden_ip(ip) {
            return Err(HttpFetchError::Refused(format!(
                "URL target IP {ip} is blocked by SSRF policy"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, parsed.port)]);
    }
    let addrs: Vec<SocketAddr> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|err| {
            HttpFetchError::Network(format!("DNS resolution failed for {}: {err}", parsed.host))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(HttpFetchError::Network(format!(
            "DNS resolution returned no addresses for {}",
            parsed.host
        )));
    }
    if !allow_private_ips {
        for addr in &addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(HttpFetchError::Refused(format!(
                    "resolved IP {} for {:?} is blocked by SSRF policy",
                    addr.ip(),
                    parsed.host
                )));
            }
        }
    }
    Ok(addrs)
}

// ── Pure-Rust HTTP/1.1 + HTTPS/TLS client ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpFetchError {
    /// Refused before entering network I/O (bad scheme, malformed URL, SSRF block).
    Refused(String),
    FetchQuality {
        rule: String,
        redirected: bool,
    },
    Cancelled,
    Network(String),
    SharedRouteApproval {
        direct_failure: String,
        review: CommandServiceReview,
    },
}

impl fmt::Display for HttpFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(msg) => write!(f, "refused: {msg}"),
            Self::FetchQuality { rule, .. } => {
                write!(f, "fetch_skip: the saved fetch-quality rule skips {rule}")
            }
            Self::Cancelled => write!(f, "cancelled"),
            Self::Network(msg) => write!(f, "network error: {msg}"),
            Self::SharedRouteApproval { direct_failure, .. } => {
                write!(f, "network error: {direct_failure}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub etag: String,
    pub last_modified: String,
}

struct ResponseHeaders {
    status: u16,
    chunked: bool,
    content_length: Option<u64>,
    location: Option<String>,
    content_type: String,
    content_encoding: String,
    etag: String,
    last_modified: String,
}

fn read_response_headers<R: BufRead>(reader: &mut R) -> io::Result<ResponseHeaders> {
    loop {
        let mut status_line = String::new();
        let n = reader.read_line(&mut status_line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP status line",
            ));
        }
        let trimmed = status_line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status line: {trimmed}"),
            ));
        }
        let status: u16 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status code: {trimmed}"),
            )
        })?;
        let mut chunked = false;
        let mut content_length: Option<u64> = None;
        let mut location: Option<String> = None;
        let mut content_type = String::new();
        let mut content_encoding = String::new();
        let mut etag = String::new();
        let mut last_modified = String::new();
        let mut header_count = 0usize;
        loop {
            header_count += 1;
            if header_count > 256 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many HTTP response headers",
                ));
            }
            let mut line = String::new();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before end of HTTP headers",
                ));
            }
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if value
                        .split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                    {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("content-length") {
                    if let Ok(len) = value.parse::<u64>() {
                        content_length = Some(len);
                    }
                } else if name.eq_ignore_ascii_case("location") {
                    location = Some(value.to_owned());
                } else if name.eq_ignore_ascii_case("content-type") {
                    content_type = value.to_owned();
                } else if name.eq_ignore_ascii_case("content-encoding") {
                    content_encoding = value.to_ascii_lowercase();
                } else if name.eq_ignore_ascii_case("etag") {
                    etag = value.to_owned();
                } else if name.eq_ignore_ascii_case("last-modified") {
                    last_modified = value.to_owned();
                }
            }
        }
        if status == 100 {
            continue;
        }
        return Ok(ResponseHeaders {
            status,
            chunked,
            content_length: if chunked { None } else { content_length },
            location,
            content_type,
            content_encoding,
            etag,
            last_modified,
        });
    }
}

fn resolve_redirect_url(current: &ParsedHttpUrl, location: &str) -> Result<String, HttpFetchError> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(HttpFetchError::Refused(
            "empty redirect Location header".into(),
        ));
    }
    // Reject any explicit non-HTTP(S) RFC 3986 scheme (e.g., `file:`, `ftp:`, `gopher:`)
    // fail-closed instead of treating it as a relative path!
    if let Some(colon) = loc.find(':') {
        let prefix = &loc[..colon];
        let is_scheme = !prefix.is_empty()
            && !prefix.contains(['/', '?', '#'])
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if is_scheme {
            let lower = prefix.to_ascii_lowercase();
            if (lower == "http" || lower == "https") && loc[colon..].starts_with("://") {
                return Ok(loc.to_owned());
            }
            return Err(HttpFetchError::Refused(format!(
                "unsupported URL scheme {lower:?} in redirect Location"
            )));
        }
    }
    let scheme = match current.scheme {
        HttpScheme::Http => "http",
        HttpScheme::Https => "https",
    };
    if let Some(rest) = loc.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}"));
    }
    let origin = format!("{scheme}://{}", current.host_header());
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let base_dir = match current.path.rfind('/') {
        Some(idx) => &current.path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{base_dir}{loc}"))
}

fn establish_connect_tunnel(
    stream: &mut TcpStream,
    authority: &str,
    authorization: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), HttpFetchError> {
    if authority.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(HttpFetchError::Refused(
            "invalid proxy CONNECT authority".into(),
        ));
    }
    let authorization = authorization
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{authorization}\r\n");
    if let Err(err) = stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
    {
        return Err(if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("proxy CONNECT write failed: {err}"))
        });
    }
    let mut head_bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    const MAX_HEAD: usize = 16 * 1024;
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(if cancel.is_cancelled() {
                    HttpFetchError::Cancelled
                } else {
                    HttpFetchError::Network("proxy closed connection during CONNECT".into())
                });
            }
            Ok(_) => {
                head_bytes.push(byte[0]);
                if head_bytes.len() > MAX_HEAD {
                    return Err(HttpFetchError::Network(
                        "proxy CONNECT response header exceeded bound".into(),
                    ));
                }
                if head_bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    HttpFetchError::Cancelled
                } else {
                    HttpFetchError::Network(format!("proxy CONNECT read failed: {err}"))
                });
            }
        }
    }
    let mut cursor = io::Cursor::new(head_bytes);
    let head = read_http1_head(&mut cursor)
        .map_err(|err| HttpFetchError::Network(format!("proxy CONNECT malformed: {err}")))?;
    if !(200..300).contains(&head.status) {
        return Err(HttpFetchError::Network(format!(
            "proxy CONNECT refused with HTTP {}",
            head.status
        )));
    }
    Ok(())
}

fn read_bounded_body<R: Read>(
    mut reader: R,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<(Vec<u8>, bool), HttpFetchError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                if n > remaining {
                    out.extend_from_slice(&buf[..remaining]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(HttpFetchError::Cancelled);
                }
                return Err(HttpFetchError::Network(format!(
                    "response body read failed: {err}"
                )));
            }
        }
    }
    Ok((out, truncated))
}

fn decompress_body(
    raw: Vec<u8>,
    encoding: &str,
    max_decoded_bytes: usize,
) -> Result<(Vec<u8>, bool), HttpFetchError> {
    let enc = encoding.trim();
    if enc.is_empty() || enc == "identity" {
        return Ok((raw, false));
    }
    let read_capped = |mut decoder: Box<dyn Read>| -> io::Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        let mut truncated = false;
        loop {
            let n = decoder.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let remaining = max_decoded_bytes.saturating_sub(out.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            if n > remaining {
                out.extend_from_slice(&buf[..remaining]);
                truncated = true;
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok((out, truncated))
    };
    if enc.contains("gzip") {
        let dec = GzDecoder::new(io::Cursor::new(&raw));
        return read_capped(Box::new(dec))
            .map_err(|err| HttpFetchError::Network(format!("gzip decode failed: {err}")));
    }
    if enc.contains("deflate") {
        let zlib = ZlibDecoder::new(io::Cursor::new(&raw));
        if let Ok(res) = read_capped(Box::new(zlib)) {
            return Ok(res);
        }
        let raw_deflate = DeflateDecoder::new(io::Cursor::new(&raw));
        return read_capped(Box::new(raw_deflate))
            .map_err(|err| HttpFetchError::Network(format!("deflate decode failed: {err}")));
    }
    Ok((raw, false))
}

fn single_http_roundtrip<S: Read + Write, T>(
    mut stream: S,
    wire_request: &[u8],
    cancel: &CancelToken,
    receive: &mut impl FnMut(&ResponseHeaders, &mut dyn Read, bool) -> Result<T, HttpFetchError>,
) -> Result<(ResponseHeaders, Option<T>), HttpFetchError> {
    if let Err(err) = stream.write_all(wire_request).and_then(|()| stream.flush()) {
        return Err(if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("request write failed: {err}"))
        });
    }
    let mut reader = BufReader::new(stream);
    let headers = read_response_headers(&mut reader).map_err(|err| {
        if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("response header read failed: {err}"))
        }
    })?;
    if redirects(&headers) {
        return Ok((headers, None));
    }
    let head = crate::engine::provider_wire::Http1ResponseHead {
        status: headers.status,
        chunked: headers.chunked,
        content_length: headers.content_length,
        retry_after_secs: None,
        response_meta: Default::default(),
    };
    let mut body = Http1BodyReader::new(reader, &head);
    let result = receive(&headers, &mut body, false)?;
    Ok((headers, Some(result)))
}

fn redirects(headers: &ResponseHeaders) -> bool {
    matches!(headers.status, 301 | 302 | 303 | 307 | 308) && headers.location.is_some()
}

fn read_shared_public_page(
    config: &WebToolConfig,
    url: &str,
    cancel: &CancelToken,
) -> Result<PublicWebRead<(ResponseHeaders, Vec<u8>, bool)>, HttpFetchError> {
    #[cfg(target_os = "linux")]
    {
        use base64::Engine;
        use tofu_resource_fabric::network::public_page::PublicPage;
        use tofu_resource_fabric::network::relay_socket;

        let Some(egress) = &config.home_resources else {
            return Ok(PublicWebRead::Unavailable);
        };
        let Some(page) = PublicPage::parse(url) else {
            return Ok(PublicWebRead::Unavailable);
        };
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let Ok(stream) = relay_socket::connect(&egress.data_dir, config.timeout) else {
            return Ok(PublicWebRead::Unavailable);
        };
        let Ok(cancel_stream) = stream.try_clone() else {
            return Ok(PublicWebRead::Unavailable);
        };
        let _guard = cancel.on_cancel(move || {
            let _ = cancel_stream.shutdown(Shutdown::Both);
        });
        let reply = relay_socket::request_with_review(stream, egress.owner, &page);
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let reply = match reply {
            Ok(PublicWebRead::Response(reply)) if (200..600).contains(&reply.status) => reply,
            Ok(PublicWebRead::ApprovalRequired { review }) => {
                return Ok(PublicWebRead::ApprovalRequired { review })
            }
            _ => return Ok(PublicWebRead::Unavailable),
        };
        let mut body = match base64::engine::general_purpose::STANDARD.decode(reply.body_b64) {
            Ok(body) => body,
            Err(_) => return Ok(PublicWebRead::Unavailable),
        };
        let truncated = reply.truncated || body.len() > config.max_body_bytes;
        body.truncate(config.max_body_bytes);
        let headers = ResponseHeaders {
            status: reply.status,
            location: reply.location,
            content_type: reply.content_type,
            content_encoding: String::new(),
            chunked: false,
            content_length: Some(body.len() as u64),
            etag: String::new(),
            last_modified: String::new(),
        };
        Ok(PublicWebRead::Response((headers, body, truncated)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, url, cancel);
        Ok(PublicWebRead::Unavailable)
    }
}

/// Execute a pure-Rust HTTP/HTTPS GET or POST request with SSRF protection,
/// redirect handling, gzip/deflate decoding, and immediate `CancelToken` abort.
struct ProxyConfig {
    parsed: ParsedHttpUrl,
    authorization: Option<String>,
}

fn parse_proxy(raw: &str) -> Result<ProxyConfig, HttpFetchError> {
    let url = url::Url::parse(raw)
        .map_err(|err| HttpFetchError::Refused(format!("invalid proxy URL: {err}")))?;
    if url.scheme() != "http" {
        return Err(HttpFetchError::Refused(
            "HTTP proxy URL must use the http:// scheme".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| HttpFetchError::Refused("proxy URL has no host".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| HttpFetchError::Refused("proxy URL has no port".into()))?;
    let parsed = ParsedHttpUrl::parse(&format!("http://{host}:{port}"))
        .map_err(|err| HttpFetchError::Refused(format!("invalid proxy URL: {err:?}")))?;
    let authorization = if url.username().is_empty() && url.password().is_none() {
        None
    } else {
        let credentials = format!(
            "{}:{}",
            tofu_search_native::pyurl::unquote(url.username()),
            tofu_search_native::pyurl::unquote(url.password().unwrap_or_default())
        );
        Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        ))
    };
    Ok(ProxyConfig {
        parsed,
        authorization,
    })
}

pub fn http_fetch(
    config: &WebToolConfig,
    method: &str,
    url: &str,
    extra_headers: &[(String, String)],
    body: Option<&[u8]>,
    allow_private_override: bool,
    cancel: &CancelToken,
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
        },
        cancel,
    )
}

fn read_http_response(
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

struct FetchRequest<'a> {
    method: &'a str,
    url: &'a str,
    extra_headers: &'a [(String, String)],
    body: Option<&'a [u8]>,
    allow_private_override: bool,
    download: bool,
    fetch_quality_skip: &'a [String],
}

fn fetch_body<T>(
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
            .map_err(|err| HttpFetchError::Network(format!("TLS init failed: {err:?}")))?,
    };

    let mut current_url = url.trim().to_owned();
    let mut current_method = method.to_owned();
    let mut current_body = body.map(|b| b.to_vec());

    for hop in 0..=config.max_redirects {
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let parsed = ParsedHttpUrl::parse(&current_url).map_err(|err| {
            HttpFetchError::Refused(format!("invalid URL {current_url:?}: {err:?}"))
        })?;
        if let Some(rule) =
            tofu_search_native::safety::blocked_url(&current_url, fetch_quality_skip)
        {
            return Err(HttpFetchError::FetchQuality {
                rule,
                redirected: hop > 0,
            });
        }
        let connection = connect_http_hop(
            &parsed,
            proxy.as_ref().map(|proxy| &proxy.parsed),
            allow_private,
            config.timeout,
        );
        let (headers, response) = match connection {
            Ok(mut tcp) => {
                let _ = tcp.set_read_timeout(Some(config.timeout));
                let _ = tcp.set_write_timeout(Some(config.timeout));
                let _ = tcp.set_nodelay(true);

                let cancel_sock = tcp.try_clone().map_err(|err| {
                    HttpFetchError::Network(format!("socket clone failed: {err}"))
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
                        return Err(HttpFetchError::Refused(
                            "invalid control character in request header".into(),
                        ));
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
                    HttpScheme::Http => single_http_roundtrip(tcp, &wire, cancel, &mut receive)?,
                    HttpScheme::Https => {
                        if let Some(proxy) = proxy.as_ref() {
                            establish_connect_tunnel(
                                &mut tcp,
                                &parsed.authority(),
                                proxy.authorization.as_deref(),
                                cancel,
                            )?;
                        }
                        let server_name =
                            ServerName::try_from(parsed.host.clone()).map_err(|err| {
                                HttpFetchError::Refused(format!("invalid TLS server name: {err}"))
                            })?;
                        let conn = rustls::ClientConnection::new(Arc::clone(&tls_cfg), server_name)
                            .map_err(|err| {
                                HttpFetchError::Network(format!("TLS init failed: {err}"))
                            })?;
                        let tls_stream = rustls::StreamOwned::new(conn, tcp);
                        single_http_roundtrip(tls_stream, &wire, cancel, &mut receive)?
                    }
                }
            }
            Err(HttpFetchError::Network(direct_failure))
                if method == "GET"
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
            Err(error) => return Err(error),
        };

        if matches!(headers.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(ref loc) = headers.location {
                if hop >= config.max_redirects {
                    return Err(HttpFetchError::Network(format!(
                        "exceeded maximum redirects ({})",
                        config.max_redirects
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

pub(super) fn download_to(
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

enum SharedWebTarget<'a> {
    PublicPage(&'a tofu_resource_fabric::network::public_page::PublicPage),
    Service(&'a tofu_resource_fabric::ServiceId),
}

fn receive_shared_web_stream<T>(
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

fn connect_http_hop(
    parsed: &ParsedHttpUrl,
    proxy: Option<&ParsedHttpUrl>,
    allow_private: bool,
    timeout: Duration,
) -> Result<TcpStream, HttpFetchError> {
    // Validate SSRF policy on initial request AND every redirect target!
    let target_addrs = if proxy.is_some() {
        if !allow_private && is_forbidden_hostname(&parsed.host) {
            return Err(HttpFetchError::Refused(format!(
                "URL host {:?} is blocked by SSRF policy",
                parsed.host
            )));
        }
        if let Ok(ip) = parsed.host.parse::<IpAddr>() {
            if !allow_private && is_forbidden_ip(ip) {
                return Err(HttpFetchError::Refused(format!(
                    "URL target IP {ip} is blocked by SSRF policy"
                )));
            }
        }
        Vec::new()
    } else {
        resolve_checked_addrs(parsed, allow_private)?
    };

    if let Some(p) = proxy {
        let proxy_addrs: Vec<SocketAddr> = (p.host.as_str(), p.port)
            .to_socket_addrs()
            .map_err(|err| HttpFetchError::Network(format!("proxy DNS failed: {err}")))?
            .collect();
        connect_first(&proxy_addrs, timeout)
    } else {
        connect_first(&target_addrs, timeout)
    }
}

fn connect_first(addrs: &[SocketAddr], timeout: Duration) -> Result<TcpStream, HttpFetchError> {
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(HttpFetchError::Network(format!(
        "TCP connect failed: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no addresses".into())
    )))
}

// ── Pure-Rust HTML extraction & search result helpers ───────────────────────

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }
        let mut entity = String::new();
        let mut closed = false;
        while let Some(&next) = chars.peek() {
            if next == ';' {
                chars.next();
                closed = true;
                break;
            }
            if entity.len() >= 12 || !next.is_ascii_alphanumeric() && next != '#' {
                break;
            }
            entity.push(next);
            chars.next();
        }
        if !closed {
            out.push('&');
            out.push_str(&entity);
            continue;
        }
        match entity.as_str() {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" | "#39" => out.push('\''),
            "nbsp" => out.push(' '),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&num[2..], 16) {
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                        continue;
                    }
                }
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
            num if num.starts_with('#') => {
                if let Ok(code) = num[1..].parse::<u32>() {
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                        continue;
                    }
                }
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
            _ => {
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
        }
    }
    out
}

/// Pure-Rust HTML-to-readable-text extractor used when `tofu-search-cli` is
/// unavailable or returns null. Strips script/style/svg/comments and normalizes
/// block boundaries and HTML entities.
pub fn extract_html_fallback(html: &str) -> (Option<String>, String) {
    let lower = html.to_ascii_lowercase();
    let title = lower.find("<title").and_then(|start| {
        let open_end = lower[start..].find('>')? + start + 1;
        let close = lower[open_end..].find("</title>")? + open_end;
        let raw = decode_html_entities(&html[open_end..close]);
        let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        (!trimmed.is_empty()).then_some(trimmed)
    });

    let mut stripped = String::with_capacity(html.len() / 2 + 64);
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip HTML comments <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            let tag_end = html[i..].find('>').map(|off| i + off);
            let Some(end_idx) = tag_end else {
                break;
            };
            let tag_inner = html[i + 1..end_idx].trim();
            let tag_name = tag_inner
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_closing = tag_inner.starts_with('/');
            if !is_closing && matches!(tag_name.as_str(), "script" | "style" | "noscript" | "svg") {
                let close_needle = format!("</{tag_name}");
                let search_from = end_idx + 1;
                if let Some(rel) = lower[search_from..].find(&close_needle) {
                    let close_start = search_from + rel;
                    if let Some(rel_end) = html[close_start..].find('>') {
                        i = close_start + rel_end + 1;
                        continue;
                    }
                }
                break;
            }
            if matches!(
                tag_name.as_str(),
                "p" | "br"
                    | "div"
                    | "section"
                    | "article"
                    | "main"
                    | "li"
                    | "tr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "blockquote"
                    | "pre"
            ) {
                stripped.push('\n');
            } else {
                stripped.push(' ');
            }
            i = end_idx + 1;
            continue;
        }
        if let Some(ch) = html[i..].chars().next() {
            stripped.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let decoded = decode_html_entities(&stripped);
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    (title, lines.join("\n"))
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !text.is_empty());
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (text[..byte_idx].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn append_query_param(base: &str, key: &str, value: &str) -> String {
    let sep = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}{}={}",
        percent_encode(key),
        percent_encode(value)
    )
}

#[derive(Debug, Clone)]
struct SearchResultRow {
    title: String,
    url: String,
    snippet: String,
    source: String,
}

fn parse_search_results_json(body: &str, provider: SearchProviderKind) -> Vec<SearchResultRow> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // 1. Standard `{results: [...]}` (SearXNG, Tavily, Gateway)
    if let Some(arr) = val
        .get("results")
        .or_else(|| val.get("data"))
        .or_else(|| val.get("web").and_then(|w| w.get("results")))
        .or_else(|| val.get("organic"))
        .and_then(Value::as_array)
    {
        for item in arr {
            let url = item
                .get("url")
                .or_else(|| item.get("link"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if url.is_empty() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(url)
                .trim();
            let snippet = item
                .get("snippet")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("description"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let source = item
                .get("source")
                .or_else(|| item.get("engine"))
                .and_then(Value::as_str)
                .unwrap_or(match provider {
                    SearchProviderKind::Searxng => "SearXNG",
                    SearchProviderKind::Tavily => "Tavily",
                    SearchProviderKind::Brave => "Brave",
                    SearchProviderKind::DuckDuckGo => "DuckDuckGo",
                    SearchProviderKind::Gateway | SearchProviderKind::Auto => "Web",
                });
            out.push(SearchResultRow {
                title: title.to_owned(),
                url: url.to_owned(),
                snippet: snippet.to_owned(),
                source: source.to_owned(),
            });
        }
    }

    // 2. DuckDuckGo Instant Answer `{AbstractText, AbstractURL, RelatedTopics}`
    if out.is_empty() {
        if let (Some(text), Some(url)) = (
            val.get("AbstractText")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            val.get("AbstractURL")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) {
            let title = val
                .get("Heading")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(url);
            out.push(SearchResultRow {
                title: title.to_owned(),
                url: url.to_owned(),
                snippet: text.to_owned(),
                source: "DuckDuckGo".to_owned(),
            });
        }
        if let Some(topics) = val.get("RelatedTopics").and_then(Value::as_array) {
            for topic in topics {
                let Some(url) = topic.get("FirstURL").and_then(Value::as_str) else {
                    continue;
                };
                let text = topic.get("Text").and_then(Value::as_str).unwrap_or("");
                let title = text.split(" - ").next().unwrap_or(url);
                out.push(SearchResultRow {
                    title: title.to_owned(),
                    url: url.to_owned(),
                    snippet: text.to_owned(),
                    source: "DuckDuckGo".to_owned(),
                });
            }
        }
    }

    out
}

fn candidate_from_engine_row(row: EngineRow) -> SearchCandidate {
    SearchCandidate {
        title: row.title,
        snippet: row.snippet,
        url: row.url,
        source: row.source,
        full_content: row.full_content,
        published_date: row.published_date,
        upstream_engines: row.upstream_engines,
        engine_count: row.engine_count,
        ..Default::default()
    }
}

fn parse_provider_candidates(
    body: &str,
    provider: SearchProviderKind,
    query: &str,
    max_results: usize,
    freshness: &str,
    api_key: &str,
) -> Vec<SearchCandidate> {
    match provider {
        SearchProviderKind::Searxng => parse_searxng_json(body, max_results)
            .map(|parsed| {
                parsed
                    .rows
                    .into_iter()
                    .map(candidate_from_engine_row)
                    .collect()
            })
            .unwrap_or_default(),
        SearchProviderKind::Tavily | SearchProviderKind::Brave => {
            let pname = match provider {
                SearchProviderKind::Tavily => "tavily",
                SearchProviderKind::Brave => "brave_api",
                _ => unreachable!(),
            };
            providers_api::parse_provider_response(pname, body, max_results)
                .map(|rows| {
                    rows.into_iter()
                        .map(|r| SearchCandidate {
                            title: r.title,
                            snippet: r.snippet,
                            url: r.url,
                            source: r.source,
                            full_content: r.full_content,
                            published_date: r.published_date,
                            ..Default::default()
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        SearchProviderKind::DuckDuckGo => parse_ddg_instant_answer_json(body, query, max_results)
            .map(|rows| rows.into_iter().map(candidate_from_engine_row).collect())
            .unwrap_or_default(),
        SearchProviderKind::Gateway => {
            parse_gateway_json(body, "", "Gateway", api_key, false, freshness, None)
                .ok()
                .flatten()
                .map(|rows| rows.into_iter().map(candidate_from_engine_row).collect())
                .unwrap_or_default()
        }
        SearchProviderKind::Auto => Vec::new(),
    }
}

// ── Built-in tool entry points ───────────────────────────────────────────────

type PublicFeed = OnceLock<Option<Value>>;

fn read_public_feed(config: &WebToolConfig, url: &str, cancel: &CancelToken) -> Option<Value> {
    let response = http_fetch(config, "GET", url, &[], None, false, cancel).ok()?;
    if response.status != 200 || response.truncated || response.final_url != url {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

fn project_published_posting(
    url: &str,
    source: &str,
    posting: PublishedPosting,
    query: Option<&str>,
    max_chars: usize,
) -> ToolRun {
    let (metadata, clipped) = truncate_chars(&posting.metadata, max_chars);
    let available = max_chars.saturating_sub(metadata.chars().count() + 2);
    let is_excerpt = clipped || posting.description.chars().count() > available;
    let description =
        if let Some(query) = query.filter(|query| !query.trim().is_empty() && is_excerpt) {
            select_relevant_passages(
                &posting.description,
                query,
                available as i64,
                1_200,
                true,
                false,
            )
        } else {
            truncate_chars(&posting.description, available).0
        };
    let extent = if is_excerpt {
        "focused description excerpt"
    } else {
        "published description"
    };
    ToolRun::Finished {
        output: format!(
            "URL: {url}\nSource: {source}\nEvidence: exact public posting record, {extent}.\n\n{metadata}\n\n{description}"
        ),
        is_error: false,
    }
}

struct WebPageRead<'a> {
    query: Option<&'a str>,
    max_chars: usize,
    fetch_quality_skip: &'a [String],
    outline: bool,
    sections: &'a [usize],
}

fn fetch_single_url(
    config: &WebToolConfig,
    url: &str,
    options: WebPageRead<'_>,
    cancel: &CancelToken,
    feeds: Option<&HashMap<String, PublicFeed>>,
    pending_review: &mut Option<CommandServiceReview>,
) -> ToolRun {
    let WebPageRead {
        query,
        max_chars,
        fetch_quality_skip,
        outline,
        sections,
    } = options;
    if let Some(posting) = AshbyPosting::from_url(url) {
        let local = PublicFeed::new();
        let feed = feeds
            .and_then(|feeds| feeds.get(&posting.feed))
            .unwrap_or(&local);
        if let Some(evidence) = feed
            .get_or_init(|| read_public_feed(config, &posting.feed, cancel))
            .as_ref()
            .and_then(|document| posting.evidence(document))
        {
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            return project_published_posting(url, &posting.feed, evidence, query, max_chars);
        }
    }
    let is_named_service =
        tofu_resource_fabric::network::http_service::parse_address(url).is_some();
    let archive = (!is_named_service)
        .then(|| EvidenceArchive::open(config))
        .flatten();
    let cached = archive.as_ref().and_then(|archive| archive.get(url));
    let headers = cached
        .as_ref()
        .map(ArchivedPage::conditional_headers)
        .unwrap_or_default();
    let recover_public_page = || {
        if is_named_service {
            return None;
        }
        super::web_evidence::fallback_page(config, url, "", "", cancel)
    };
    let resp = match read_http_response(
        config,
        FetchRequest {
            method: "GET",
            url,
            extra_headers: &headers,
            body: None,
            allow_private_override: false,
            download: false,
            fetch_quality_skip,
        },
        cancel,
    ) {
        Ok(r) if r.status == 304 => {
            if let Some(cached) = cached {
                if let Some(archive) = archive.as_ref() {
                    archive.touch(url);
                }
                return project_cached_page(cached, query, max_chars, cancel, outline, sections);
            }
            return ToolRun::Finished {
                output: format!("Error fetching {url}: cached response had no body"),
                is_error: true,
            };
        }
        Ok(r) => r,
        Err(HttpFetchError::Refused(reason)) => return ToolRun::RefusedBeforeEntry { reason },
        Err(
            error @ HttpFetchError::FetchQuality {
                redirected: false, ..
            },
        ) => {
            return ToolRun::RefusedBeforeEntry {
                reason: error.to_string(),
            };
        }
        Err(
            error @ HttpFetchError::FetchQuality {
                redirected: true, ..
            },
        ) => {
            return ToolRun::Finished {
                output: error.to_string(),
                is_error: true,
            };
        }
        Err(HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
        Err(error) => {
            if let Some(cached) = cached {
                if let Some(archive) = archive.as_ref() {
                    archive.touch(url);
                }
                return project_cached_page(cached, query, max_chars, cancel, outline, sections);
            }
            if let Some(page) = recover_public_page() {
                return project_evidence_page(&page, query, max_chars, cancel);
            }
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            let message = match error {
                HttpFetchError::SharedRouteApproval {
                    direct_failure,
                    review,
                } => {
                    *pending_review = Some(review);
                    direct_failure
                }
                HttpFetchError::Network(message) => message,
                other => other.to_string(),
            };
            return ToolRun::Finished {
                output: format!("Error fetching {url}: {message}"),
                is_error: true,
            };
        }
    };
    let run = project_web_response(resp, query, max_chars, cancel, outline, sections);
    if let ToolRun::Finished {
        output,
        is_error: true,
    } = &run
    {
        if should_recover_fetch_error(output) {
            if let Some(page) = recover_public_page() {
                return project_evidence_page(&page, query, max_chars, cancel);
            }
        }
    }
    run
}

fn should_recover_fetch_error(output: &str) -> bool {
    output.contains("HTTP 403")
        || output.contains("HTTP 404")
        || output.contains("HTTP 410")
        || output.contains("HTTP 429")
        || output.contains("requires sign-in or an access check")
        || output.contains("requires browser rendering")
}

fn project_evidence_page(
    page: &EvidencePage,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    let mut text = page.text.clone().unwrap_or_default();
    let mut excerpted = false;
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        if text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(&text, query, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = true;
                text = passages;
            }
        }
    }
    let (bounded, clipped) = truncate_chars(&text, max_chars);
    let mut header = format!("URL: {}\nStatus: recovered\n", page.url);
    if !page.title.is_empty() {
        header.push_str(&format!("Title: {}\n", page.title));
    }
    if !page.published.is_empty() {
        header.push_str(&format!("Published: {}\n", page.published));
    }
    if !page.archived.is_empty() {
        header.push_str(&format!("Archived: {}\n", page.archived));
    }
    header.push_str(&format!("Source: {}\n", page.source));
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the recovered source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

fn project_cached_page(
    cached: ArchivedPage,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    if outline || !sections.is_empty() {
        let mut header = format!(
            "URL: {}\nStatus: cached\n",
            if cached.meta.final_url.is_empty() {
                cached.meta.url
            } else {
                cached.meta.final_url
            }
        );
        if !cached.meta.title.is_empty() {
            header.push_str(&format!("Title: {}\n", cached.meta.title));
        }
        if !cached.meta.published.is_empty() {
            header.push_str(&format!("Published: {}\n", cached.meta.published));
        }
        if !cached.meta.archived.is_empty() {
            header.push_str(&format!("Archived: {}\n", cached.meta.archived));
        }
        header.push_str(&format!("Source: cache ({})\n", cached.meta.source));
        return project_section_read(header, &cached.text, max_chars, outline, sections);
    }
    let mut text = cached.text;
    let mut excerpted = false;
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        if text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(&text, query, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = true;
                text = passages;
            }
        }
    }
    let (bounded, clipped) = truncate_chars(&text, max_chars);
    let mut header = format!(
        "URL: {}\nStatus: cached\n",
        if cached.meta.final_url.is_empty() {
            cached.meta.url
        } else {
            cached.meta.final_url
        }
    );
    if !cached.meta.title.is_empty() {
        header.push_str(&format!("Title: {}\n", cached.meta.title));
    }
    if !cached.meta.published.is_empty() {
        header.push_str(&format!("Published: {}\n", cached.meta.published));
    }
    if !cached.meta.archived.is_empty() {
        header.push_str(&format!("Archived: {}\n", cached.meta.archived));
    }
    header.push_str(&format!("Source: cache ({})\n", cached.meta.source));
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the cached source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

/// Readable text extracted from one received response. The caller owns
/// presentation and query-focused excerpting; this owner only decides whether
/// the response can be read as source text.
pub(super) struct ReadablePage {
    pub title: Option<String>,
    pub published: String,
    pub text: String,
    pub is_html: bool,
}

/// Pure-Rust ZIP reader + OOXML (`DOCX`, `PPTX`, `XLSX`) text extractor.
/// Returns `Some(markdown)` for valid Office OpenXML archives, or `None` for
/// ordinary binary ZIP archives so binary responses stay fail-closed.
fn extract_ooxml_text_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 30 || !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    let mut entries: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pos = 0usize;
    let mut count = 0usize;
    let mut total_unpacked = 0usize;
    while pos + 30 <= bytes.len() && count < 512 {
        if &bytes[pos..pos + 4] != b"PK\x03\x04" {
            break;
        }
        let flags = u16::from_le_bytes([bytes[pos + 6], bytes[pos + 7]]);
        let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
        let comp_size = u32::from_le_bytes([
            bytes[pos + 18],
            bytes[pos + 19],
            bytes[pos + 20],
            bytes[pos + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let data_start = pos + 30 + name_len + extra_len;
        if data_start > bytes.len() {
            break;
        }
        let name = String::from_utf8_lossy(&bytes[pos + 30..pos + 30 + name_len]).into_owned();
        let data_end = if (flags & 0x08) != 0 && comp_size == 0 {
            bytes[data_start..]
                .windows(4)
                .position(|w| w == b"PK\x07\x08" || w == b"PK\x03\x04" || w == b"PK\x01\x02")
                .map(|off| data_start + off)
                .unwrap_or(bytes.len())
        } else {
            data_start.saturating_add(comp_size)
        };
        if data_end > bytes.len() {
            break;
        }
        let want_entry = name == "word/document.xml"
            || name == "xl/sharedStrings.xml"
            || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
            || (name.starts_with("ppt/slides/slide") && name.ends_with(".xml"));
        if want_entry {
            let slice = &bytes[data_start..data_end];
            let decoded = match method {
                0 => Some(slice.to_vec()),
                8 => {
                    let mut out = Vec::new();
                    let mut dec = DeflateDecoder::new(slice).take(4 * 1024 * 1024);
                    dec.read_to_end(&mut out).ok().map(|_| out)
                }
                _ => None,
            };
            if let Some(buf) = decoded {
                total_unpacked = total_unpacked.saturating_add(buf.len());
                if total_unpacked <= 16 * 1024 * 1024 {
                    entries.insert(name, buf);
                }
            }
        }
        pos = data_end;
        if pos + 4 <= bytes.len() && &bytes[pos..pos + 4] == b"PK\x07\x08" {
            pos = (pos + 16).min(bytes.len());
        }
        count += 1;
    }

    fn xml_decode(s: &str) -> String {
        s.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
    }

    fn extract_xml_tag_texts(xml: &str, open_tag: &str, close_tag: &str, sep: &str) -> String {
        let mut out = Vec::new();
        let mut cur = xml;
        while let Some(start) = cur.find(open_tag) {
            let after = &cur[start + open_tag.len()..];
            let Some(gt) = after.find('>') else { break };
            let body_start = &after[gt + 1..];
            let Some(end) = body_start.find(close_tag) else {
                break;
            };
            let txt = xml_decode(&body_start[..end]);
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur = &body_start[end + close_tag.len()..];
        }
        out.join(sep)
    }

    if let Some(doc_xml) = entries.get("word/document.xml") {
        let xml = String::from_utf8_lossy(doc_xml);
        let mut paragraphs = Vec::new();
        for para in xml.split("</w:p>") {
            let text = extract_xml_tag_texts(para, "<w:t", "</w:t>", "");
            if !text.trim().is_empty() {
                paragraphs.push(text);
            }
        }
        let joined = paragraphs.join("\n\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }

    let mut slide_keys: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("ppt/slides/slide") && k.ends_with(".xml"))
        .collect();
    if !slide_keys.is_empty() {
        slide_keys.sort();
        let mut slides = Vec::new();
        for (idx, key) in slide_keys.into_iter().enumerate() {
            let xml = String::from_utf8_lossy(&entries[key]);
            let text = extract_xml_tag_texts(&xml, "<a:t", "</a:t>", " ");
            if !text.trim().is_empty() {
                slides.push(format!("## Slide {}\n{}", idx + 1, text));
            }
        }
        if !slides.is_empty() {
            return Some(slides.join("\n\n"));
        }
    }

    let mut sheet_keys: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("xl/worksheets/sheet") && k.ends_with(".xml"))
        .collect();
    if !sheet_keys.is_empty() || entries.contains_key("xl/sharedStrings.xml") {
        let mut shared = Vec::new();
        if let Some(ss) = entries.get("xl/sharedStrings.xml") {
            let xml = String::from_utf8_lossy(ss);
            for si in xml.split("</si>") {
                let text = extract_xml_tag_texts(si, "<t", "</t>", "");
                if !text.is_empty() {
                    shared.push(text);
                }
            }
        }
        sheet_keys.sort();
        let mut out_sheets = Vec::new();
        for (idx, key) in sheet_keys.into_iter().enumerate() {
            let xml = String::from_utf8_lossy(&entries[key]);
            let mut rows = Vec::new();
            for row_xml in xml.split("</row>") {
                let mut cells = Vec::new();
                for cell in row_xml.split("</c>") {
                    if !cell.contains("<c ") {
                        continue;
                    }
                    let is_shared = cell.contains("t=\"s\"");
                    let val = extract_xml_tag_texts(cell, "<v", "</v>", "");
                    if val.is_empty() {
                        continue;
                    }
                    if is_shared {
                        if let Ok(si) = val.trim().parse::<usize>() {
                            if let Some(s) = shared.get(si) {
                                cells.push(s.clone());
                                continue;
                            }
                        }
                    }
                    cells.push(val);
                }
                if !cells.is_empty() {
                    rows.push(cells.join("\t"));
                }
            }
            if !rows.is_empty() {
                out_sheets.push(format!("## Sheet {}\n{}", idx + 1, rows.join("\n")));
            }
        }
        if !out_sheets.is_empty() {
            return Some(out_sheets.join("\n\n"));
        }
        if !shared.is_empty() {
            return Some(shared.join("\n"));
        }
    }
    None
}

/// Extract readable text from a PDF byte buffer. Prefers `pdftotext` when
/// installed, falling back to a pure-Rust PDF FlateDecode + `BT..ET` `Tj`/`TJ`
/// operator extractor. Returns `None` when the PDF contains no readable text.
fn extract_pdf_text_bytes(bytes: &[u8]) -> Option<String> {
    if !bytes.starts_with(b"%PDF-") {
        return None;
    }
    if let Ok(mut child) = std::process::Command::new("pdftotext")
        .args(["-enc", "UTF-8", "-", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
        if let Ok(out) = child.wait_with_output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }

    fn extract_pdf_text_ops(stream_text: &str, out: &mut Vec<String>) {
        if !(stream_text.contains("Tj") || stream_text.contains("TJ")) {
            return;
        }
        let bytes = stream_text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'(' {
                let mut s = String::new();
                i += 1;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    let b = bytes[i];
                    if b == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        match bytes[i] {
                            b'n' => s.push('\n'),
                            b'r' => s.push('\r'),
                            b't' => s.push('\t'),
                            other => s.push(other as char),
                        }
                    } else if b == b'(' {
                        depth += 1;
                        s.push('(');
                    } else if b == b')' {
                        depth -= 1;
                        if depth > 0 {
                            s.push(')');
                        }
                    } else if (0x20..=0x7e).contains(&b) {
                        s.push(b as char);
                    }
                    i += 1;
                }
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            } else {
                i += 1;
            }
        }
    }

    let mut pieces = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = bytes[pos..].windows(6).position(|w| w == b"stream") {
        let mut start = pos + rel + 6;
        if bytes.get(start) == Some(&b'\r') {
            start += 1;
        }
        if bytes.get(start) == Some(&b'\n') {
            start += 1;
        }
        let Some(end_rel) = bytes[start..].windows(9).position(|w| w == b"endstream") else {
            break;
        };
        let end = start + end_rel;
        let raw_stream = &bytes[start..end];
        let mut inflated = Vec::new();
        let decoded = if ZlibDecoder::new(raw_stream)
            .take(2 * 1024 * 1024)
            .read_to_end(&mut inflated)
            .is_ok()
            && !inflated.is_empty()
        {
            String::from_utf8_lossy(&inflated).into_owned()
        } else {
            String::from_utf8_lossy(raw_stream).into_owned()
        };
        extract_pdf_text_ops(&decoded, &mut pieces);
        pos = end + 9;
    }
    let combined = pieces.join(" ");
    let cleaned = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.len() >= 8 {
        Some(cleaned)
    } else {
        None
    }
}

fn find_headless_chromium_binary() -> Option<&'static str> {
    static BIN: OnceLock<Option<String>> = OnceLock::new();
    BIN.get_or_init(|| {
        for candidate in [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
        ] {
            if let Ok(path_var) = std::env::var("PATH") {
                for dir in std::env::split_paths(&path_var) {
                    let full = dir.join(candidate);
                    if full.is_file() {
                        return Some(full.to_string_lossy().into_owned());
                    }
                }
            }
        }
        None
    })
    .as_deref()
}

/// Isolated Headless Chromium fallback reader for JS-rendered SPA pages when
/// no browser extension is attached. Never runs on loopback/private URLs.
fn try_headless_chromium_render(url: &str, cancel: &CancelToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host == "localhost" || host == "127.0.0.1" || host == "::1" || is_forbidden_hostname(host) {
        return None;
    }
    let bin = find_headless_chromium_binary()?;
    let tmp_profile = std::env::temp_dir().join(format!(
        "tofu-headless-spa-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&tmp_profile);
    let mut child = std::process::Command::new(bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-extensions",
            "--virtual-time-budget=4000",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", tmp_profile.display()))
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut stdout_pipe = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let exited = loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Err(_) => break false,
        }
    };
    let bytes = reader.join().unwrap_or_default();
    let _ = std::fs::remove_dir_all(&tmp_profile);
    if !exited || bytes.is_empty() {
        return None;
    }
    let dom = String::from_utf8_lossy(&bytes).into_owned();
    (!dom.trim().is_empty()).then_some(dom)
}

pub(super) fn readable_page(
    resp: &HttpResponse,
    cancel: &CancelToken,
) -> Result<ReadablePage, String> {
    if cancel.is_cancelled() {
        return Err("__cancelled__".into());
    }
    let content_type = resp
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if resp.status >= 400 {
        let preview = String::from_utf8_lossy(&resp.body);
        let (short, _) = truncate_chars(&preview, 500);
        return Err(format!(
            "HTTP {} fetching {}: {}",
            resp.status, resp.final_url, short
        ));
    }
    // Extract readable text from PDF and Office OpenXML (DOCX/PPTX/XLSX) URLs
    // before falling through to binary rejection.
    if resp.body.starts_with(b"%PDF-") || content_type == "application/pdf" {
        if let Some(pdf_text) = extract_pdf_text_bytes(&resp.body) {
            return Ok(ReadablePage {
                title: None,
                published: String::new(),
                text: pdf_text,
                is_html: false,
            });
        }
    }
    let is_ooxml_ct = content_type.starts_with("application/vnd.openxmlformats-officedocument.");
    if is_ooxml_ct || resp.body.starts_with(b"PK\x03\x04") {
        if let Some(office_text) = extract_ooxml_text_bytes(&resp.body) {
            return Ok(ReadablePage {
                title: None,
                published: String::new(),
                text: office_text,
                is_html: false,
            });
        }
    }
    if resp.body.starts_with(b"%PDF-")
        || matches!(content_type.as_str(), "application/pdf" | "application/zip")
        || is_ooxml_ct
        || (content_type != "image/svg+xml"
            && ["image/", "audio/", "video/"]
                .iter()
                .any(|prefix| content_type.starts_with(prefix)))
    {
        return Err(format!(
            "URL: {}\nStatus: {}\nContent-Type: {}\nNo text was extracted from this binary response. Use a document reader or find an original text or HTML edition.",
            resp.final_url, resp.status, resp.content_type
        ));
    }
    let charset = parse_charset_from_ct(&resp.content_type);
    let (raw_text, _) = decode_html_bytes(&resp.body, charset.as_deref());
    let is_html = resp.content_type.to_ascii_lowercase().contains("html")
        || raw_text.trim_start().starts_with("<!")
        || raw_text.trim_start().starts_with("<html");

    let (title, text, published) = if is_html {
        let mut document = extract_readable_document(&raw_text, &resp.final_url, None, true);
        if document.quality.needs_js_rendering
            && !document.quality.is_login_wall
            && !document.quality.is_bot_challenge
        {
            if let Some(rendered_dom) = try_headless_chromium_render(&resp.final_url, cancel) {
                let rendered_doc =
                    extract_readable_document(&rendered_dom, &resp.final_url, None, true);
                if rendered_doc
                    .text
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty())
                    && !rendered_doc.quality.needs_js_rendering
                {
                    document = rendered_doc;
                }
            }
        }
        let issue = if document.quality.is_login_wall || document.quality.is_bot_challenge {
            Some("The page requires sign-in or an access check.")
        } else if document.quality.needs_js_rendering {
            Some("The page requires browser rendering to read its content.")
        } else {
            None
        };
        if let Some(issue) = issue {
            return Err(format!(
                "URL: {}\nStatus: {}\n{issue} Try the paired browser if available.",
                resp.final_url, resp.status
            ));
        }
        match document.text.filter(|text| !text.trim().is_empty()) {
            Some(text) => (
                Some(document.metadata.title).filter(|title| !title.is_empty()),
                text,
                document.metadata.publish_date,
            ),
            None => {
                let (title, text) = extract_html_fallback(&raw_text);
                (title, text, String::new())
            }
        }
    } else {
        (None, raw_text, String::new())
    };

    if cancel.is_cancelled() {
        return Err("__cancelled__".into());
    }
    Ok(ReadablePage {
        title,
        published,
        text,
        is_html,
    })
}

fn project_section_read(
    mut header: String,
    text: &str,
    max_chars: usize,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    let map = document_sections(text);
    if map.is_empty() {
        header.push_str("No addressable sections were extracted.");
        return ToolRun::Finished {
            output: header,
            is_error: true,
        };
    }
    if !sections.is_empty() {
        let Some(selected) = select_document_sections(text, sections) else {
            header.push_str(&format!(
                "Sections: {}\nError: no requested section exists. Available sections: 1..{}.",
                map.len(),
                map.len()
            ));
            return ToolRun::Finished {
                output: header,
                is_error: true,
            };
        };
        let (bounded, clipped) = truncate_chars(&selected, max_chars);
        header.push_str(&format!(
            "Sections: {} selected of {}.\n\n",
            sections.len(),
            map.len()
        ));
        header.push_str(&bounded);
        if clipped {
            header.push_str("\n\n[Content truncated]");
        }
        return ToolRun::Finished {
            output: header,
            is_error: false,
        };
    }
    if outline || sections.is_empty() {
        let outline_text = format_section_outline(&map);
        let (bounded, clipped) = truncate_chars(&outline_text, max_chars);
        header.push('\n');
        header.push_str(&bounded);
        if clipped {
            header.push_str("\n\n[Content truncated]");
        }
        return ToolRun::Finished {
            output: header,
            is_error: false,
        };
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

fn format_section_outline(sections: &[DocumentSection]) -> String {
    let mut out = format!("Sections: {}\n", sections.len());
    for section in sections {
        let heading = if section.heading.is_empty() {
            "(untitled)"
        } else {
            section.heading.as_str()
        };
        out.push_str(&format!(
            "[{}] {} — {} chars",
            section.index, heading, section.chars
        ));
        if !section.preview.is_empty() {
            out.push_str(&format!(" — {}", section.preview));
        }
        out.push('\n');
    }
    out.push_str("\nUse web_fetch with sections:[1,3] to read selected sections.");
    out
}

fn project_web_response(
    resp: HttpResponse,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    let content_type = resp
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !resp.truncated && resp.status == 200 && content_type == "application/json" {
        if let Some(posting) = greenhouse_posting(&resp.final_url, &resp.body) {
            return project_published_posting(
                &resp.final_url,
                &resp.final_url,
                posting,
                query,
                max_chars,
            );
        }
    }

    let page = match readable_page(&resp, cancel) {
        Ok(page) => page,
        Err(output) if output == "__cancelled__" => {
            return ToolRun::Cancelled { entered: true };
        }
        Err(output) => {
            return ToolRun::Finished {
                output,
                is_error: true,
            };
        }
    };
    let ReadablePage {
        title,
        text: mut extracted,
        is_html,
        ..
    } = page;

    if outline || !sections.is_empty() {
        let mut header = format!("URL: {}\nStatus: {}\n", resp.final_url, resp.status);
        if let Some(title) = title.as_deref().filter(|title| !title.is_empty()) {
            header.push_str(&format!("Title: {title}\n"));
        }
        if !resp.content_type.is_empty() {
            header.push_str(&format!("Content-Type: {}\n", resp.content_type));
        }
        return project_section_read(header, &extracted, max_chars, outline, sections);
    }

    let mut excerpted = false;
    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        let source_text = if is_html {
            extracted
                .rsplit_once("\n--- Page Links ---\n")
                .map_or(extracted.as_str(), |(body, _)| body.trim_end())
        } else {
            extracted.as_str()
        };
        if source_text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(source_text, q, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = passages != source_text;
                extracted = passages;
            }
        } else {
            let source_len = source_text.len();
            extracted.truncate(source_len);
        }
    }

    let (bounded, clipped) = truncate_chars(&extracted, max_chars);
    let mut header = format!("URL: {}\nStatus: {}\n", resp.final_url, resp.status);
    if let Some(t) = title {
        header.push_str(&format!("Title: {t}\n"));
    }
    if !resp.content_type.is_empty() {
        header.push_str(&format!("Content-Type: {}\n", resp.content_type));
    }
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if resp.truncated || clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

#[cfg(test)]
mod evidence_tests {
    use super::*;

    fn response(content_type: &str, body: &[u8]) -> HttpResponse {
        HttpResponse {
            final_url: "https://example.test/original".into(),
            status: 200,
            content_type: content_type.into(),
            body: body.to_vec(),
            truncated: false,
            etag: String::new(),
            last_modified: String::new(),
        }
    }

    #[test]
    fn public_reader_reloads_fetch_quality_without_changing_other_http_clients() {
        let directory = archive_root("quality-reload");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("server_config.json");
        std::fs::write(&path, r#"{"search":{"fetch_skip_domains":["127.0.0.1"]}}"#).unwrap();
        let config = WebToolConfig {
            fetch_quality_settings: Some(path.clone()),
            allow_private_ips: true,
            ..WebToolConfig::default()
        };
        let (address, server) = spawn_search_fixture(
            |_, _| ("text/plain".into(), "Verified local page".into()),
            2,
        );
        let cancel = CancelToken::new();
        let arguments = json!({"url":address});
        assert!(matches!(
            tool_web_fetch(&config, &arguments, &cancel, false),
            ToolRun::RefusedBeforeEntry { reason } if reason.contains("fetch_skip")
        ));
        let api = http_fetch(&config, "GET", &address, &[], None, false, &cancel).unwrap();
        assert_eq!(api.body, b"Verified local page");
        std::fs::write(path, "{}").unwrap();
        assert!(matches!(
            tool_web_fetch(&config, &arguments, &cancel, false),
            ToolRun::Finished { output, is_error: false } if output.contains("Verified local page")
        ));
        server.join().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn public_reader_checks_fetch_quality_before_following_a_redirect() {
        let directory = archive_root("quality-redirect");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("server_config.json");
        std::fs::write(&path, r#"{"search":{"fetch_skip_domains":["localhost"]}}"#).unwrap();
        let config = WebToolConfig {
            fetch_quality_settings: Some(path),
            allow_private_ips: true,
            ..WebToolConfig::default()
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (target, thread) = spawn_search_fixture(
            |_, _| ("text/plain".into(), "Redirect landed unexpectedly".into()),
            1,
        );
        // Keep the unused redirected server entirely local. Its test-only
        // shutdown request below also makes an unexpected fetch observable.
        let redirected = target.replace("127.0.0.1", "localhost");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).unwrap();
            write!(socket, "HTTP/1.1 302 Found\r\nLocation: {redirected}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let cancel = CancelToken::new();
        let run = tool_web_fetch(
            &config,
            &json!({"url":format!("http://{address}")}),
            &cancel,
            false,
        );
        server.join().unwrap();
        assert!(matches!(
            run, ToolRun::Finished { output, is_error: true }
                if output.contains("fetch_skip") && !output.contains("Redirect landed unexpectedly")
        ));
        http_fetch(&config, "GET", &target, &[], None, false, &cancel).unwrap();
        thread.join().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn binary_pdf_bytes_are_not_presented_as_original_text() {
        let result = project_web_response(
            response("application/pdf", b"%PDF-1.7\nunreadable-stream"),
            Some("translation results"),
            20_000,
            &CancelToken::new(),
            false,
            &[],
        );
        assert!(
            matches!(result, ToolRun::Finished { is_error: true, output }
            if output.contains("No text was extracted") && !output.contains("unreadable-stream"))
        );
    }

    fn spawn_search_fixture(
        handle: impl Fn(&str, &str) -> (String, String) + Send + Sync + 'static,
        requests: usize,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = address.clone();
        let thread = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (content_type, body) = handle(path, &server);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (address, thread)
    }

    fn spawn_status_fixture(
        handle: impl Fn(&str, &str, &str) -> (u16, String, String) + Send + Sync + 'static,
        requests: usize,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = address.clone();
        let thread = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, content_type, body) = handle(path, &server, &request);
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (address, thread)
    }

    fn archive_config(base: &str, root: &std::path::Path) -> WebToolConfig {
        WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.to_path_buf(),
                owner: 7,
            }),
            wayback_endpoint: String::new(),
            ..WebToolConfig::default()
        }
    }

    fn archive_root(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "tofu-search-evidence-{}-{name}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn cached_page_is_revalidated_and_reused() {
        let (base, server) = spawn_status_fixture(
            |path, base, request| {
                if path.starts_with("/search") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else if request
                    .to_ascii_lowercase()
                    .contains("if-none-match: \"v1\"")
                {
                    (304, "text/plain".into(), String::new())
                } else {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                    )
                }
            },
            4,
        );
        let root = archive_root("revalidate");
        let config = archive_config(&base, &root);
        let first = tool_web_search(
            &config,
            None,
            &json!({
                "query": "controlling value",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        let second = tool_web_search(
            &config,
            None,
            &json!({
                // A new facet keeps the exact archive preflight from answering,
                // so this exercises the page revalidation path.
                "query": "controlling value documented",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output: first,
            is_error: false,
        } = first
        else {
            panic!("{first:?}");
        };
        let ToolRun::Finished {
            output: second,
            is_error: false,
        } = second
        else {
            panic!("{second:?}");
        };
        assert!(first.contains("Source: search"), "{first}");
        assert!(second.contains("Source: cache"), "{second}");
        assert!(
            second.contains("The controlling value is 42 units."),
            "{second}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    struct FixtureBrowser;

    impl BrowserPageReader for FixtureBrowser {
        fn read_page(
            &self,
            _owner: u64,
            _url: &str,
            _cancel: &CancelToken,
        ) -> Result<String, String> {
            Ok("The controlling value is 42 units.".into())
        }
    }

    #[test]
    fn wikidata_official_site_adds_primary_evidence() {
        let (base, server) = spawn_status_fixture(
            |path, base, _| {
                if path.starts_with("/search") {
                    (200, "application/json".into(), "{\"results\":[]}".into())
                } else if path.starts_with("/wikidata") {
                    (
                        200,
                        "application/json".into(),
                        "{\"search\":[{\"id\":\"Q42\",\"label\":\"FixtureDB\"}]}".into(),
                    )
                } else if path.starts_with("/entity/Q42.json") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"entities\":{{\"Q42\":{{\"claims\":{{\"P856\":[{{\"rank\":\"normal\",\"mainsnak\":{{\"datavalue\":{{\"value\":\"{base}/official/\"}}}}}}]}}}}}}}}"
                        ),
                    )
                } else if path == "/llms.txt" {
                    (
                        200,
                        "text/plain".into(),
                        format!(
                            "# FixtureDB\n- [Repeatable Read documentation]({base}/docs/fact)\n"
                        ),
                    )
                } else {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>FixtureDB isolation</h1><p>Repeatable Read prevents phantom reads in FixtureDB.</p></article></body></html>".into(),
                    )
                }
            },
            5,
        );
        let root = archive_root("wikidata");
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            wayback_endpoint: String::new(),
            wikidata_api: format!("{base}/wikidata"),
            wikidata_entity: format!("{base}/entity"),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({
                "query": "FixtureDB repeatable read phantom",
                "depth": "deep",
                "max_chars": 8000
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(
            output.contains("Source: official site (Wikidata Q42)"),
            "{output}"
        );
        assert!(
            output.contains("Repeatable Read prevents phantom reads in FixtureDB."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn eu_act_number_routes_to_the_official_eli_address() {
        let (base, server) = spawn_status_fixture(
            |path, _base, _| {
                if path.starts_with("/search") {
                    (200, "application/json".into(), "{\"results\":[]}".into())
                } else {
                    assert_eq!(path, "/eli/reg/2023/2854/oj/eng");
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Regulation (EU) 2023/2854</h1><p>Article 50: it applies from 12 September 2025 and Article 3(1) from 12 September 2026.</p></article></body></html>".into(),
                    )
                }
            },
            2,
        );
        let root = archive_root("eu-eli");
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            wayback_endpoint: String::new(),
            eurlex_eli_base: format!("{base}/eli"),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({
                "query": "Regulation (EU) 2023/2854 Article 50 application date 12 September 2025 2026",
                "depth": "deep",
                "max_chars": 8000
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(output.contains("Source: official ELI"), "{output}");
        assert!(output.contains("12 September 2025"), "{output}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paired_browser_recovers_a_blocked_source() {
        let (base, server) = spawn_status_fixture(
            |path, base, _| {
                if path.starts_with("/search") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else {
                    (403, "text/plain".into(), "blocked".into())
                }
            },
            2,
        );
        let root = archive_root("browser");
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            wayback_endpoint: String::new(),
            browser_reader: Some(std::sync::Arc::new(FixtureBrowser)),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({"query": "controlling value", "max_chars": 8000}),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(output.contains("Source: browser"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn web_fetch_uses_paired_browser_on_blocked_response() {
        let (base, server) = spawn_status_fixture(
            |path, _base, _| {
                assert_eq!(path, "/doc");
                (403, "text/plain".into(), "blocked".into())
            },
            1,
        );
        let root = archive_root("web-fetch-browser");
        let config = WebToolConfig {
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            wayback_endpoint: String::new(),
            browser_reader: Some(std::sync::Arc::new(FixtureBrowser)),
            ..WebToolConfig::default()
        };
        let fetch = tool_web_fetch(
            &config,
            &json!({"url": format!("{base}/doc"), "query": "controlling value"}),
            &CancelToken::new(),
            false,
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = fetch
        else {
            panic!("{fetch:?}");
        };
        assert!(output.contains("Source: browser"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wayback_snapshot_recovers_a_blocked_source() {
        let (base, server) = spawn_status_fixture(
            |path, base, _| {
                if path.starts_with("/search") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else if path.starts_with("/cdx") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "[[\"urlkey\",\"timestamp\",\"original\",\"mimetype\",\"statuscode\"],[\"k\",\"20250101000000\",\"{base}/doc\",\"text/html\",\"200\"]]"
                        ),
                    )
                } else if path == "/doc" {
                    (403, "text/plain".into(), "blocked".into())
                } else {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Archived official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                    )
                }
            },
            4,
        );
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            wayback_endpoint: String::new(),
            wayback_cdx_endpoint: format!("{base}/cdx"),
            wayback_web_base: format!("{base}/web"),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({"query": "controlling value", "max_chars": 8000}),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(output.contains("Source: Internet Archive"), "{output}");
        assert!(output.contains("Archived: 20250101000000"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
    }

    #[test]
    fn web_fetch_uses_the_revalidated_archive() {
        let (base, server) = spawn_status_fixture(
            |path, base, request| {
                if path.starts_with("/search") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else if request
                    .to_ascii_lowercase()
                    .contains("if-none-match: \"v1\"")
                {
                    (304, "text/plain".into(), String::new())
                } else {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                    )
                }
            },
            3,
        );
        let root = archive_root("web-fetch-cache");
        let config = archive_config(&base, &root);
        let search = tool_web_search(
            &config,
            None,
            &json!({"query": "controlling value", "max_chars": 8000}),
            &CancelToken::new(),
        );
        assert!(
            matches!(
                search,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "{search:?}"
        );
        let fetch = tool_web_fetch(
            &config,
            &json!({"url": format!("{base}/doc"), "query": "controlling value"}),
            &CancelToken::new(),
            false,
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = fetch
        else {
            panic!("{fetch:?}");
        };
        assert!(output.contains("Status: cached"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn web_fetch_keeps_batch_evidence_and_opens_only_valid_home_reviews() {
        use std::net::TcpListener;
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            changes::{PublicWebReview, PublicWebReviewReason},
            network::{
                public_page::{PublicPage, PublicPageReply},
                relay_socket::socket_address,
            },
            NodeId,
        };

        let root = archive_root("web-shared-review");
        std::fs::create_dir_all(&root).unwrap();
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let unavailable = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", unavailable.local_addr().unwrap());
        drop(unavailable);
        let cached = "https://assets.example/cached";
        let pending = "https://assets.example/pending";
        let other = "https://assets.example/other";
        let home = NodeId::parse("home").unwrap();
        let review = PublicWebReview::new(
            &PublicPage::parse(pending).unwrap(),
            &home,
            &home,
            PublicWebReviewReason::ShareMissing,
        );
        let expected = review.advice();
        let peer = thread::spawn(move || {
            for _ in 0..5 {
                let (mut socket, _) = relay.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut header = [0; 10];
                socket.read_exact(&mut header).unwrap();
                assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
                let mut url = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
                socket.read_exact(&mut url).unwrap();
                let reply = match std::str::from_utf8(&url).unwrap() {
                    address if address == cached => PublicWebRead::Response(PublicPageReply {
                        status: 200,
                        content_type: "text/plain".into(),
                        location: None,
                        truncated: false,
                        body_b64: base64::engine::general_purpose::STANDARD
                            .encode("Fresh shared text"),
                    }),
                    address if address == pending || address == other => {
                        PublicWebRead::ApprovalRequired {
                            review: review.clone(),
                        }
                    }
                    address => panic!("unexpected requested URL {address}"),
                };
                serde_json::to_writer(socket, &reply).unwrap();
            }
        });
        let config = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            proxy_url: Some(proxy),
            wayback_endpoint: String::new(),
            wayback_cdx_endpoint: String::new(),
            ..WebToolConfig::default()
        };
        EvidenceArchive::open(&config)
            .unwrap()
            .record(
                cached,
                cached,
                "Old title",
                "",
                "Old cached text",
                "fixture",
                "",
                "direct",
                "",
            )
            .unwrap();
        let cancel = CancelToken::new();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = tool_web_fetch(
            &config,
            &json!({"urls":[cached, pending, pending]}),
            &cancel,
            true,
        )
        else {
            panic!("the batch must retain its successful response");
        };
        let result: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(result["service_reviews"], json!([expected]));
        assert!(result["output"]
            .as_str()
            .unwrap()
            .contains("Fresh shared text"));
        assert!(!result["output"]
            .as_str()
            .unwrap()
            .contains("Old cached text"));
        for (url, can_review) in [(pending, false), (other, true)] {
            assert!(matches!(
                tool_web_fetch(&config, &json!({"url":url}), &cancel, can_review),
                ToolRun::Finished { output, is_error: true } if !output.contains("review_request"),
            ));
        }
        peer.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn named_http_read_exposes_only_the_requested_home_review() {
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::{
                socket_address, PUBLIC_STREAM_FRAME, PUBLIC_STREAM_REVIEW_STATUS,
            },
            workspace_execution::NamedServiceReview,
            NodeId, ServiceId,
        };

        let root = archive_root("named-http-review");
        std::fs::create_dir_all(&root).unwrap();
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let service = "tofu://service/fixtures";
        let id = ServiceId::parse("fixtures").unwrap();
        let review = NamedServiceReview::for_offer(
            id.clone(),
            NodeId::parse("home").unwrap(),
            "a".repeat(64),
        );
        let other =
            NamedServiceReview::for_offer(id, NodeId::parse("other").unwrap(), "a".repeat(64));
        let expected = review.advice();
        let peer = thread::spawn(move || {
            for reply in [&review, &review, &review, &other] {
                let (mut socket, _) = relay.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut header = [0; 10];
                socket.read_exact(&mut header).unwrap();
                assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
                let mut request =
                    vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(request[0], PUBLIC_STREAM_FRAME);
                assert_eq!(&request[1..], service.as_bytes());
                socket.write_all(&[PUBLIC_STREAM_REVIEW_STATUS]).unwrap();
                serde_json::to_writer(socket, reply).unwrap();
            }
        });
        let config = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            ..WebToolConfig::default()
        };
        EvidenceArchive::open(&config)
            .unwrap()
            .record(
                service,
                service,
                "Fixture title",
                "",
                "Former private response",
                "fixture",
                "",
                "shared",
                "",
            )
            .unwrap();
        let cancel = CancelToken::new();
        let ToolRun::Finished {
            output,
            is_error: true,
        } = tool_web_fetch(&config, &json!({"url":service}), &cancel, true)
        else {
            panic!("The read must wait for the owner");
        };
        let result: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(result["code"], "web_read_approval_required");
        assert_eq!(result["service_reviews"], json!([expected]));
        assert!(!output.contains("Former private response"));

        let mut staged = Vec::new();
        let Err(HttpFetchError::SharedRouteApproval { review, .. }) =
            download_to(&config, service, &mut staged, &cancel)
        else {
            panic!("The download must wait for the owner");
        };
        assert_eq!(review.advice(), expected);
        assert!(staged.is_empty());
        for can_review in [false, true] {
            let ToolRun::Finished {
                output,
                is_error: true,
            } = tool_web_fetch(&config, &json!({"url":service}), &cancel, can_review)
            else {
                panic!("A review is not a response");
            };
            assert!(!output.contains("review_request"));
        }
        peer.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archive_answers_when_search_returns_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, server) = spawn_status_fixture(
            move |path, base, _| {
                if path.starts_with("/search") {
                    let index = seen.fetch_add(1, Ordering::SeqCst);
                    if index == 0 {
                        (
                            200,
                            "application/json".into(),
                            format!(
                                "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                            ),
                        )
                    } else {
                        (200, "application/json".into(), "{\"results\":[]}".into())
                    }
                } else {
                    (
                        200,
                        "text/html".into(),
                        "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                    )
                }
            },
            2,
        );
        let root = archive_root("offline");
        let config = archive_config(&base, &root);
        let first = tool_web_search(
            &config,
            None,
            &json!({
                "query": "controlling value",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        assert!(
            matches!(
                first,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "{first:?}"
        );
        let second = tool_web_search(
            &config,
            None,
            &json!({
                "query": "controlling value",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "repeat query used the network"
        );
        let ToolRun::Finished {
            output,
            is_error: false,
        } = second
        else {
            panic!("{second:?}");
        };
        assert!(output.contains("Source: archive"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_cache_survives_an_unreadable_source() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&reads);
        let (base, server) = spawn_status_fixture(
            move |path, base, _| {
                if path.starts_with("/search") {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                        ),
                    )
                } else {
                    let index = seen.fetch_add(1, Ordering::SeqCst);
                    if index == 0 {
                        (
                            200,
                            "text/html".into(),
                            "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                        )
                    } else {
                        (403, "text/plain".into(), "blocked".into())
                    }
                }
            },
            4,
        );
        let root = archive_root("stale");
        let config = archive_config(&base, &root);
        let first = tool_web_search(
            &config,
            None,
            &json!({
                "query": "controlling value",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        assert!(
            matches!(
                first,
                ToolRun::Finished {
                    is_error: false,
                    ..
                }
            ),
            "{first:?}"
        );
        let second = tool_web_search(
            &config,
            None,
            &json!({
                // A new facet keeps the exact archive preflight from answering,
                // so this exercises the stale-cache fallback.
                "query": "controlling value documented",
                "max_chars": 8000,
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = second
        else {
            panic!("{second:?}");
        };
        assert!(
            output.contains("Source: cache (source unreadable)"),
            "{output}"
        );
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn standard_search_reads_results_and_returns_exact_evidence() {
        let (base, server) = spawn_search_fixture(
            |path, base| {
                if path.starts_with("/search") {
                    (
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"WCAG target size\",\"url\":\"{base}/doc\",\"snippet\":\"Target size is 24 by 24 CSS pixels.\"}}]}}"
                        ),
                    )
                } else {
                    (
                        "text/html".into(),
                        "<html><body><article><h1>WCAG target size</h1><p>The default target size is 24 by 24 CSS pixels.</p><p>Other unrelated material.</p></article></body></html>".into(),
                    )
                }
            },
            2,
        );
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({
                "query": "WCAG target size",
                "max_chars": 8_000,
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(output.contains("## Evidence dossier"), "{output}");
        let dossier = output.split("## Search receipt").next().unwrap();
        assert!(dossier.contains("24 by 24 CSS pixels"), "{output}");
        assert!(dossier.contains("Coverage:"), "{output}");
        assert!(output.contains("## Search receipt"), "{output}");
    }

    #[test]
    fn deep_search_follows_one_query_relevant_source_link() {
        let (base, server) = spawn_search_fixture(
            |path, base| {
                if path.starts_with("/search") {
                    (
                        "application/json".into(),
                        format!(
                            "{{\"results\":[{{\"title\":\"Official portal\",\"url\":\"{base}/portal\",\"snippet\":\"Official documentation.\"}}]}}"
                        ),
                    )
                } else if path == "/portal" {
                    (
                        "text/html".into(),
                        format!(
                            "<html><body><article><h1>Official portal</h1><p>This portal links to the controlling text.</p><p><a href=\"{base}/doc\">official target fact</a></p></article></body></html>"
                        ),
                    )
                } else {
                    (
                        "text/html".into(),
                        "<html><body><article><h1>Controlling text</h1><p>The official target fact is 42 units.</p></article></body></html>".into(),
                    )
                }
            },
            3,
        );
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({
                "query": "official target fact",
                "depth": "deep",
                "max_chars": 8_000,
            }),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(
            output.contains("The official target fact is 42 units."),
            "{output}"
        );
        assert!(output.contains(&format!("Via: {base}/portal")), "{output}");
    }

    #[test]
    fn scan_search_keeps_discovery_only() {
        let (base, server) = spawn_search_fixture(
            |path, base| {
                assert!(path.starts_with("/search"), "{path}");
                (
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"A result\",\"url\":\"{base}/doc\",\"snippet\":\"Discovery snippet.\"}}]}}"
                    ),
                )
            },
            1,
        );
        let config = WebToolConfig {
            search_endpoint: Some(format!("{base}/search")),
            allow_private_ips: true,
            timeout: Duration::from_secs(5),
            ..WebToolConfig::default()
        };
        let run = tool_web_search(
            &config,
            None,
            &json!({"query": "anything", "depth": "scan"}),
            &CancelToken::new(),
        );
        server.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(!output.contains("## Evidence dossier"), "{output}");
        assert!(output.contains("Discovery snippet."), "{output}");
    }

    #[test]
    fn fetch_outline_and_section_reads_are_addressable() {
        let body = b"Lead paragraph.\n\n# Alpha\n\nAlpha body.\n\n## Beta\n\nBeta body.\n\n# Gamma\n\nGamma body.";
        let outline = project_web_response(
            response("text/plain", body),
            None,
            4_000,
            &CancelToken::new(),
            true,
            &[],
        );
        let ToolRun::Finished {
            output,
            is_error: false,
        } = outline
        else {
            panic!("{outline:?}");
        };
        assert!(output.contains("Sections: 4"), "{output}");
        assert!(output.contains("[2] Alpha"), "{output}");
        assert!(output.contains("[3] Beta"), "{output}");
        assert!(output.contains("Use web_fetch with sections"), "{output}");

        let selected = project_web_response(
            response("text/plain", body),
            None,
            4_000,
            &CancelToken::new(),
            false,
            &[3],
        );
        let ToolRun::Finished {
            output,
            is_error: false,
        } = selected
        else {
            panic!("{selected:?}");
        };
        assert!(output.contains("Beta body."), "{output}");
        assert!(!output.contains("Alpha body."), "{output}");
        assert!(!output.contains("Gamma body."), "{output}");
    }

    #[test]
    fn focused_excerpts_disclose_that_original_passages_were_omitted() {
        let body = format!(
            "{}\n\nThe controlling evidence is Article 113 in the original journal.\n\n{}",
            "Unrelated publication details. ".repeat(100),
            "Additional unrelated text. ".repeat(100),
        );
        let result = project_web_response(
            response("text/plain", body.as_bytes()),
            Some("Article 113 original journal"),
            350,
            &CancelToken::new(),
            false,
            &[],
        );
        assert!(
            matches!(result, ToolRun::Finished { is_error: false, output }
            if output.contains("query-focused excerpts") && output.contains("Article 113"))
        );
    }
}

fn fetch_quality_rules(config: &WebToolConfig) -> Option<Vec<String>> {
    Some(
        config
            .fetch_quality_settings
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|source| tofu_search_native::json_lite::parse(&source).ok())
            .map(|settings| {
                tofu_search_native::host_search::saved_fetch_skip_domains(settings.get("search"))
            })
            .unwrap_or_default(),
    )
}

/// Built-in `web_fetch` / `fetch_url` handler. Supports single `url` or
/// concurrent batch `urls: [...]` without any worker-pool concurrency cap.
pub fn tool_web_fetch(
    config: &WebToolConfig,
    args: &Value,
    cancel: &CancelToken,
    exposes_reviews: bool,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let max_chars = args
        .get("max_chars")
        .or_else(|| args.get("maxChars"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(256, 200_000))
        .unwrap_or(config.max_output_chars);
    let query = args
        .get("query")
        .or_else(|| args.get("prompt"))
        .and_then(Value::as_str);
    let outline = args
        .get("outline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sections: Vec<usize> = args
        .get("sections")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .filter(|value| *value >= 1)
                .map(|value| value as usize)
                .collect()
        })
        .unwrap_or_default();
    let Some(fetch_quality_skip) = fetch_quality_rules(config) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "The owner's approved fetch-quality rules could not be verified.".into(),
        };
    };

    if let Some(urls) = args.get("urls").and_then(Value::as_array) {
        if urls.is_empty() {
            return ToolRun::Finished {
                output: "Error: urls must be a non-empty array".into(),
                is_error: true,
            };
        }
        let targets: Vec<String> = urls
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .or_else(|| v.get("url").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect();
        if targets.is_empty() {
            return ToolRun::Finished {
                output: "Error: urls contained no valid URL strings".into(),
                is_error: true,
            };
        }
        let per_budget = (max_chars / targets.len()).max(512);
        // All same-board reads in this batch share one fresh public response.
        let feeds: HashMap<_, _> = targets
            .iter()
            .filter_map(|target| AshbyPosting::from_url(target))
            .map(|posting| (posting.feed, PublicFeed::new()))
            .collect();
        let sections_ref = &sections;
        let results = thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|target| {
                    let feeds = &feeds;
                    let fetch_quality_skip = &fetch_quality_skip;
                    scope.spawn(move || {
                        let mut review = None;
                        let run = fetch_single_url(
                            config,
                            target,
                            WebPageRead {
                                query,
                                max_chars: per_budget,
                                fetch_quality_skip,
                                outline,
                                sections: sections_ref,
                            },
                            cancel,
                            Some(feeds),
                            &mut review,
                        );
                        (target.clone(), run, review)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            ToolRun::Finished {
                                output: "Error: fetch worker panicked".into(),
                                is_error: true,
                            },
                            None,
                        )
                    })
                })
                .collect::<Vec<_>>()
        });
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: true };
        }
        let mut sections = Vec::with_capacity(results.len());
        let mut all_err = true;
        let mut reviews = Vec::new();
        for (target, run, review) in results {
            reviews.extend(review.filter(|_| exposes_reviews));
            match run {
                ToolRun::Finished { output, is_error } => {
                    if !is_error {
                        all_err = false;
                    }
                    sections.push(format!("=== {target} ===\n{output}"));
                }
                ToolRun::RefusedBeforeEntry { reason } => {
                    sections.push(format!("=== {target} ===\nRefused: {reason}"));
                }
                ToolRun::Cancelled { .. } => {
                    return ToolRun::Cancelled { entered: true };
                }
                other => {
                    sections.push(format!("=== {target} ===\nError: {other:?}"));
                }
            }
        }
        return web_read_result(sections.join("\n\n"), all_err, reviews);
    }

    let Some(url) = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: web_fetch requires url or urls".into(),
            is_error: true,
        };
    };
    let mut review = None;
    let run = fetch_single_url(
        config,
        url,
        WebPageRead {
            query,
            max_chars,
            fetch_quality_skip: &fetch_quality_skip,
            outline,
            sections: &sections,
        },
        cancel,
        None,
        &mut review,
    );
    match run {
        ToolRun::Finished { output, is_error } if exposes_reviews => {
            web_read_result(output, is_error, review)
        }
        other => other,
    }
}

pub(super) fn web_read_result(
    output: String,
    is_error: bool,
    reviews: impl IntoIterator<Item = CommandServiceReview>,
) -> ToolRun {
    let reviews = reviews
        .into_iter()
        .map(|review| {
            let address = match &review {
                CommandServiceReview::PublicWeb(page) => page.target().to_owned(),
                CommandServiceReview::Named(service) => {
                    tofu_resource_fabric::network::http_service::address(service.service_id())
                }
            };
            (address, review)
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let output = if reviews.is_empty() {
        output
    } else {
        let code = if reviews
            .values()
            .any(|review| matches!(review, CommandServiceReview::Named(_)))
        {
            "web_read_approval_required"
        } else {
            "public_web_approval_required"
        };
        json!({
            "code": code,
            "state": "approval_required",
            "service_reviews": reviews.values().map(CommandServiceReview::advice).collect::<Vec<_>>(),
            "output": output,
        }).to_string()
    };
    ToolRun::Finished { output, is_error }
}

#[derive(Debug, Clone)]
struct SearchQuerySpec {
    query: String,
    freshness: Option<String>,
    vertical: Option<String>,
    depth: String,
    max_results: Option<usize>,
}

fn execute_single_search(
    config: &WebToolConfig,
    managed_search: Option<(&McpHostClient, u64)>,
    spec: &SearchQuerySpec,
    max_chars: usize,
    cancel: &CancelToken,
    deadline: Instant,
) -> ToolRun {
    let trimmed = spec.query.trim();
    if trimmed.is_empty() {
        return ToolRun::Finished {
            output: "Error: web_search query must be non-empty".into(),
            is_error: true,
        };
    }
    if trimmed.chars().count() > WEB_SEARCH_MAX_QUERY_CHARS {
        return ToolRun::Finished {
            output: format!(
                "Error: web_search query exceeds {WEB_SEARCH_MAX_QUERY_CHARS} characters"
            ),
            is_error: true,
        };
    }
    if spec.depth != "scan" {
        if let Some(output) = prior_evidence_output(
            config,
            trimmed,
            max_chars,
            spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS),
        ) {
            return ToolRun::Finished {
                output,
                is_error: false,
            };
        }
    }
    let Some(endpoint) = config
        .search_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if let Some((host, owner)) = managed_search {
            // The first search on a cold host can lose every engine to
            // connection setup and the discovery deadline while still having
            // warmed the clients. One retry is only made when the host
            // reported an error and produced no established or unverified
            // rows, so a genuine empty result is not searched twice.
            let mut attempt = 0;
            let result = loop {
                attempt += 1;
                let result = host.request(
                    "native_web_search",
                    json!({
                        "owner_user_id": owner,
                        "query": trimmed,
                        "freshness": spec.freshness.clone(),
                        "max_results": spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS),
                        "content_budget_chars": max_chars,
                    }),
                    Some(cancel),
                );
                let retry = attempt == 1
                    && !cancel.is_cancelled()
                    && Instant::now() < deadline
                    && result.as_ref().is_ok_and(|value| {
                        value["is_error"].as_bool() == Some(true)
                            && value["results"]
                                .as_array()
                                .is_none_or(|rows| rows.is_empty())
                            && value["unverified"]
                                .as_array()
                                .is_none_or(|rows| rows.is_empty())
                    });
                if !retry {
                    break result;
                }
            };
            if cancel.is_cancelled()
                || result
                    .as_ref()
                    .is_err_and(|error| error.kind == "cancelled")
            {
                return ToolRun::Cancelled { entered: true };
            }
            if let Ok(result) = result {
                if let (Some(output), Some(is_error)) =
                    (result["output"].as_str(), result["is_error"].as_bool())
                {
                    let limit = spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS);
                    let mut hits: Vec<SearchHit> = result["results"]
                        .as_array()
                        .map(|rows| rows.iter().filter_map(SearchHit::from_json).collect())
                        .unwrap_or_default();
                    hits.truncate(limit);
                    if hits.len() < limit {
                        let extra: Vec<SearchHit> = result["unverified"]
                            .as_array()
                            .map(|rows| {
                                rows.iter()
                                    .filter_map(SearchHit::from_unverified_json)
                                    .collect()
                            })
                            .unwrap_or_default();
                        hits.extend(extra.into_iter().take(limit - hits.len()));
                    }
                    if !is_error && spec.depth != "scan" {
                        if let Some(augmented) = augment_search(
                            config,
                            trimmed,
                            &hits,
                            output,
                            max_chars,
                            &spec.depth,
                            cancel,
                            deadline,
                        ) {
                            return ToolRun::Finished {
                                output: augmented,
                                is_error: false,
                            };
                        }
                    }
                    return ToolRun::Finished {
                        output: output.to_owned(),
                        is_error,
                    };
                }
            }
            return ToolRun::Finished {
                output: "Web search could not reach its managed search host. Coverage is unknown."
                    .into(),
                is_error: true,
            };
        }
        return ToolRun::Finished {
            output: "Error: web_search endpoint is not configured".into(),
            is_error: true,
        };
    };

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    let (method, target_url, body_bytes) = match config.search_provider {
        SearchProviderKind::Tavily => {
            headers.push(("Content-Type".into(), "application/json".into()));
            let mut payload = json!({
                "query": trimmed,
                "search_depth": if spec.depth == "deep" { "advanced" } else { "basic" },
            });
            if let Some(ref key) = config.search_api_key {
                payload["api_key"] = json!(key);
            }
            (
                "POST",
                endpoint.to_owned(),
                Some(serde_json::to_vec(&payload).unwrap_or_default()),
            )
        }
        SearchProviderKind::Brave => {
            if let Some(ref key) = config.search_api_key {
                headers.push(("X-Subscription-Token".into(), key.clone()));
            }
            let mut u = append_query_param(endpoint, "q", trimmed);
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "freshness", f);
            }
            ("GET", u, None)
        }
        SearchProviderKind::Searxng => {
            let mut u = append_query_param(endpoint, "q", trimmed);
            u = append_query_param(&u, "format", "json");
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "time_range", f);
            }
            ("GET", u, None)
        }
        SearchProviderKind::DuckDuckGo => {
            let mut u = append_query_param(endpoint, "q", trimmed);
            u = append_query_param(&u, "format", "json");
            ("GET", u, None)
        }
        SearchProviderKind::Gateway | SearchProviderKind::Auto => {
            if let Some(ref key) = config.search_api_key {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
            }
            let mut u = append_query_param(endpoint, "q", trimmed);
            if let Some(ref f) = spec.freshness {
                u = append_query_param(&u, "freshness", f);
            }
            if let Some(ref v) = spec.vertical {
                u = append_query_param(&u, "vertical", v);
            }
            ("GET", u, None)
        }
    };

    // Explicitly configured search endpoints may be local loopback gateways.
    let resp = match http_fetch(
        config,
        method,
        &target_url,
        &headers,
        body_bytes.as_deref(),
        true,
        cancel,
    ) {
        Ok(r) => r,
        Err(HttpFetchError::Refused(reason)) => return ToolRun::RefusedBeforeEntry { reason },
        Err(error @ HttpFetchError::FetchQuality { .. }) => {
            return ToolRun::Finished {
                output: error.to_string(),
                is_error: true,
            };
        }
        Err(HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
        Err(
            HttpFetchError::Network(msg)
            | HttpFetchError::SharedRouteApproval {
                direct_failure: msg,
                ..
            },
        ) => {
            return ToolRun::Finished {
                output: format!("Error executing web_search for {trimmed:?}: {msg}"),
                is_error: true,
            };
        }
    };
    if resp.status >= 400 {
        let preview = String::from_utf8_lossy(&resp.body);
        let (short, _) = truncate_chars(&preview, 500);
        return ToolRun::Finished {
            output: format!("Search provider HTTP {}: {}", resp.status, short),
            is_error: true,
        };
    }

    let body_text = String::from_utf8_lossy(&resp.body);

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }

    let limit = spec.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULTS);
    let mut candidates = parse_provider_candidates(
        &body_text,
        config.search_provider,
        trimmed,
        limit,
        spec.freshness.as_deref().unwrap_or(""),
        config.search_api_key.as_deref().unwrap_or(""),
    );
    if candidates.is_empty() {
        candidates = parse_search_results_json(&body_text, config.search_provider)
            .into_iter()
            .map(|r| SearchCandidate {
                title: r.title,
                snippet: r.snippet,
                url: r.url,
                source: r.source,
                ..Default::default()
            })
            .collect();
    }

    let ranked = if candidates.is_empty() {
        Vec::new()
    } else {
        let opts = FusePipelineOptions {
            max_results: limit,
            max_chars,
            ..FusePipelineOptions::default()
        };
        let mut rows = match fuse_and_rank_batches(
            trimmed,
            vec![("web".to_owned(), candidates.clone())],
            &opts,
        ) {
            Ok(out) => {
                if out.results.is_empty() {
                    out.unverified
                } else {
                    out.results
                }
            }
            Err(_) => candidates,
        };
        rows.truncate(limit);
        rows
    };

    let output = if ranked.is_empty() {
        format!("No results found for query: {trimmed}")
    } else {
        let fmt_opts = FormatOptions {
            max_total_content_chars: Some(max_chars),
            ..FormatOptions::default()
        };
        let formatted = format_search_for_tool_response(&ranked, None, trimmed, &fmt_opts);
        let (bounded, truncated) = truncate_chars(formatted.trim_end(), max_chars);
        if truncated {
            format!("{bounded}\n...[truncated]")
        } else {
            bounded
        }
    };

    if spec.depth != "scan" {
        let hits: Vec<SearchHit> = ranked
            .iter()
            .map(|row| SearchHit {
                title: row.title.clone(),
                url: row.url.clone(),
                published: if !row.published_date.is_empty() {
                    row.published_date.clone()
                } else {
                    row.publish_date.clone()
                },
                snippet: row.snippet.clone(),
                content: row.full_content.clone(),
                source: if row.source.trim().is_empty() || row.source.eq_ignore_ascii_case("web") {
                    "search".into()
                } else {
                    row.source.clone()
                },
                verified: false,
            })
            .collect();
        if let Some(augmented) = augment_search(
            config,
            trimmed,
            &hits,
            &output,
            max_chars,
            &spec.depth,
            cancel,
            deadline,
        ) {
            return ToolRun::Finished {
                output: augmented,
                is_error: false,
            };
        }
    }
    ToolRun::Finished {
        output,
        is_error: false,
    }
}

/// Built-in `web_search` handler. Supports single `query` or concurrent batch
/// `queries: [{query, freshness?, vertical?, depth?}]` with zero concurrency cap.
pub fn tool_web_search(
    config: &WebToolConfig,
    managed_search: Option<(&McpHostClient, u64)>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if !config.search_enabled {
        return ToolRun::RefusedBeforeEntry {
            reason: "Web search is disabled for this Turn.".into(),
        };
    }
    let deadline = Instant::now() + WEB_SEARCH_TOOL_BUDGET;
    let max_chars = args
        .get("max_chars")
        .or_else(|| args.get("maxChars"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(256, 200_000))
        .unwrap_or(config.max_output_chars);
    let default_freshness = args
        .get("freshness")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_vertical = args
        .get("vertical")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let default_depth = args
        .get("depth")
        .and_then(Value::as_str)
        .unwrap_or("standard")
        .to_owned();
    let default_max_results = args["max_results"]
        .as_u64()
        .map(|n| n.clamp(1, 20) as usize);

    if let Some(batch) = args.get("queries").and_then(Value::as_array) {
        if batch.is_empty() {
            return ToolRun::Finished {
                output: "Error: web_search queries must be a non-empty array".into(),
                is_error: true,
            };
        }
        let specs: Vec<SearchQuerySpec> = batch
            .iter()
            .map(|entry| {
                let query = entry
                    .get("query")
                    .and_then(Value::as_str)
                    .or_else(|| entry.as_str())
                    .unwrap_or("")
                    .to_owned();
                let freshness = entry
                    .get("freshness")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| default_freshness.clone());
                let vertical = entry
                    .get("vertical")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| default_vertical.clone());
                let depth = entry
                    .get("depth")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_depth.clone());
                SearchQuerySpec {
                    query,
                    freshness,
                    vertical,
                    depth,
                    max_results: entry["max_results"]
                        .as_u64()
                        .map(|n| n.clamp(1, 20) as usize)
                        .or(default_max_results),
                }
            })
            .collect();

        let per_budget = (max_chars / specs.len()).max(512);
        // Design Principle 3: launch every query in the batch concurrently on its
        // own OS thread with zero worker-pool / CPU / RAM concurrency caps.
        let results: Vec<(String, ToolRun)> = thread::scope(|scope| {
            let handles: Vec<_> = specs
                .iter()
                .map(|spec| {
                    scope.spawn(move || {
                        let run = execute_single_search(
                            config,
                            managed_search,
                            spec,
                            per_budget,
                            cancel,
                            deadline,
                        );
                        (spec.query.clone(), run)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            ToolRun::Finished {
                                output: "Error: search worker panicked".into(),
                                is_error: true,
                            },
                        )
                    })
                })
                .collect()
        });
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: true };
        }
        let mut sections = Vec::with_capacity(results.len());
        let mut all_err = true;
        for (q, run) in results {
            match run {
                ToolRun::Finished { output, is_error } => {
                    if !is_error {
                        all_err = false;
                    }
                    sections.push(format!("## Query: {q}\n{output}"));
                }
                ToolRun::RefusedBeforeEntry { reason } => {
                    sections.push(format!("## Query: {q}\nRefused: {reason}"));
                }
                ToolRun::Cancelled { .. } => {
                    return ToolRun::Cancelled { entered: true };
                }
                other => {
                    sections.push(format!("## Query: {q}\nError: {other:?}"));
                }
            }
        }
        return ToolRun::Finished {
            output: sections.join("\n\n"),
            is_error: all_err,
        };
    }

    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return ToolRun::Finished {
            output: "Error: web_search requires query or queries".into(),
            is_error: true,
        };
    };
    let spec = SearchQuerySpec {
        query: query.to_owned(),
        freshness: default_freshness,
        vertical: default_vertical,
        depth: default_depth,
        max_results: default_max_results,
    };
    let run = execute_single_search(config, managed_search, &spec, max_chars, cancel, deadline);
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    run
}

#[cfg(test)]
mod wave4_doc_extract_tests {
    use super::*;

    #[test]
    fn extracts_text_from_pdf_stream_and_ooxml_docx_zip() {
        // 1. Minimal PDF with `BT (Hello ToFu Studio PDF) Tj ET` stream
        let pdf = b"%PDF-1.4\n1 0 obj << /Length 34 >>\nstream\nBT (Hello ToFu Studio PDF) Tj ET\nendstream\nendobj\n%%EOF";
        let extracted = extract_pdf_text_bytes(pdf).expect("PDF text extracted");
        assert!(extracted.contains("Hello ToFu Studio PDF"));
        // Unreadable binary PDF must stay fail-closed (None).
        assert!(extract_pdf_text_bytes(b"%PDF-1.7\nunreadable-stream").is_none());

        // 2. Minimal uncompressed ZIP carrying `word/document.xml`
        let xml = b"<w:document><w:body><w:p><w:r><w:t>Hello ToFu DOCX</w:t></w:r></w:p></w:body></w:document>";
        let name = b"word/document.xml";
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method = store
        zip.extend_from_slice(&0u16.to_le_bytes()); // mod time
        zip.extend_from_slice(&0u16.to_le_bytes()); // mod date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&(xml.len() as u32).to_le_bytes()); // comp size
        zip.extend_from_slice(&(xml.len() as u32).to_le_bytes()); // uncomp size
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(name);
        zip.extend_from_slice(xml);

        let docx_text = extract_ooxml_text_bytes(&zip).expect("DOCX text extracted");
        assert_eq!(docx_text, "Hello ToFu DOCX");
    }
}
