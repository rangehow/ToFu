//! Async Rust HTTP fetcher, search provider adapters, vertical fetchers,
//! citation verifier, and end-to-end multi-engine `SearchRuntime`.
//!
//! Built on `tokio` + `reqwest` (rustls, HTTP/2, gzip/deflate/brotli) with
//! per-hop URL blocklist & SSRF enforcement, streaming byte budgets, TTL caching,
//! domain circuit breaking, and pure-Rust readability extraction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::{join_all, BoxFuture};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, LOCATION, USER_AGENT,
};
use reqwest::{Client, Method, Proxy};

use crate::citations::{self, Citation};
use crate::formatting::{
    self, evaluate_arxiv_response, evaluate_crossref_title_response, evaluate_doi_response,
    evaluate_s2_title_response, format_search_for_tool_response, summarize_verdicts,
    EngineErrorFact, FormatOptions, SearchDiagnostics, UnverifiedCandidate, VerificationSummary,
    VerificationVerdict,
};
use crate::free_references::{
    positive_site_hosts, publisher_navigation_rows, publisher_reference_seed,
    wikipedia_reference_language, wikipedia_reference_page, wikipedia_reference_rows, JournalIssue,
    CELLAR_SPARQL_URL,
};
use crate::fusion::{
    attach_similar_snippets, dedup_candidates_by_full_content, group_candidates_by_content,
    rank_candidates, CandidateAccumulator, SearchCandidate,
};
use crate::passages::select_relevant_passages;
use crate::providers_api::{build_provider_request, parse_provider_response};
use crate::public_job_boards::{ashby_board_scope, ashby_feed_url, rank_ashby_postings};
use crate::pyurl;
use crate::quality::{
    classify_relevance, is_established_evidence, partition_fetchable, unrelated_serp_evidence,
    RowFields,
};
use crate::query_plan::{
    bing_accept_language, bing_market_for_query, is_cjk_query, matches_site_constraints,
    plan_domain_subtypes, plan_query, site_scopes, SiteScope,
};
use crate::readability::{
    decode_html_bytes, extract_readable_document, parse_bing_html, parse_brave_html,
    parse_charset_from_ct, parse_ddg_html, parse_yahoo_japan_html, ContentQuality,
};
use crate::safety::{
    check_url_fetchable_async, is_text_asset_ct, looks_like_text_asset, normalize_code_hosting_url,
    DomainCircuitBreaker, SafetyPolicy,
};
use crate::structured;
use crate::vertical_parsers::{
    format_arxiv_paper_markdown, format_hf_papers_markdown, format_semantic_scholar_markdown,
    parse_arxiv_atom_entries, parse_crates_io_crate, parse_crossref_doi,
    parse_ddg_instant_answer_json, parse_gateway_json, parse_github_repo,
    parse_github_search_repos, parse_hf_papers, parse_ipinfo_json, parse_marginalia_json,
    parse_mwmbl_json, parse_npm_json, parse_nvd_cve_json, parse_pypi_json, parse_searxng_json,
    parse_semantic_scholar_response, parse_stackoverflow_search, EngineRow, ParsedVerticalRecord,
    SearxngParsed, VerticalItem,
};

pub const DEFAULT_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
pub const DEFAULT_API_UA: &str = "TofuSearch/0.12 (+https://github.com/tofu-search)";

const MAX_REDIRECTS: usize = 10;
const DEFAULT_CACHE_TTL_SECS: u64 = 600;
const DEFAULT_CACHE_MAX_ENTRIES: usize = 200;
const YAHOO_JAPAN_SEARCH_URL: &str = "https://search.yahoo.co.jp/search";
/// An engine that failed within this window runs as a probe: it is still
/// tried, but other engines do not wait for it once something has answered.
const ENGINE_PROBE_COOLDOWN: Duration = Duration::from_secs(120);
static ENGINE_HEALTH: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn engine_is_probe(name: &str) -> bool {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(name)
        .is_some_and(|failed_at| failed_at.elapsed() < ENGINE_PROBE_COOLDOWN)
}

fn record_engine_success(name: &str) {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(name);
}

fn record_engine_failure(name: &str) {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(name.to_string(), Instant::now());
}

fn defer_pending_engines(
    pending_probe: &HashMap<usize, bool>,
    names_by_id: &HashMap<usize, String>,
    deferred: &mut Vec<(String, &'static str)>,
) {
    for (index, probe) in pending_probe {
        if let Some(name) = names_by_id.get(index) {
            deferred.push((
                name.clone(),
                if *probe {
                    "recovery_pending"
                } else {
                    "wave_deadline"
                },
            ));
        }
    }
}

#[cfg(test)]
fn reset_engine_health() {
    if let Some(health) = ENGINE_HEALTH.get() {
        health
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

#[derive(Debug, Clone, Default)]
pub struct EndpointOverrides {
    pub bing_url: Option<String>,
    pub brave_url: Option<String>,
    pub ddg_html_url: Option<String>,
    pub ddg_api_url: Option<String>,
    pub marginalia_url: Option<String>,
    pub mwmbl_url: Option<String>,
    pub exa_mcp_url: Option<String>,
    pub arxiv_url: Option<String>,
    pub github_api_url: Option<String>,
    pub wikipedia_base_url: Option<String>,
    pub hn_algolia_url: Option<String>,
    pub pubmed_base_url: Option<String>,
    pub crossref_url: Option<String>,
    pub s2_url: Option<String>,
    pub openalex_url: Option<String>,
    pub pypi_url: Option<String>,
    pub npm_url: Option<String>,
    pub crates_url: Option<String>,
    pub nvd_url: Option<String>,
    pub ipinfo_url: Option<String>,
    pub hf_papers_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub timeout_secs: u64,
    pub search_deadline_secs: u64,
    pub max_bytes: usize,
    pub max_chars: usize,
    pub user_agent: String,
    pub proxy_url: Option<String>,
    pub allow_insecure_ssl: bool,
    pub custom_headers: Vec<(String, String)>,
    pub safety: SafetyPolicy,
    pub language: String,
    pub searxng_url: Option<String>,
    pub searxng_engines: Option<String>,
    pub marginalia_api_key: Option<String>,
    pub gateway_url: Option<String>,
    pub gateway_api_key: Option<String>,
    pub gateway_sources: Vec<String>,
    pub gateway_full_content: bool,
    pub tavily_api_key: Option<String>,
    pub brave_api_key: Option<String>,
    pub exa_api_key: Option<String>,
    pub serper_api_key: Option<String>,
    pub bocha_api_key: Option<String>,
    pub github_token: Option<String>,
    pub semantic_scholar_api_key: Option<String>,
    pub crossref_mailto: Option<String>,
    pub endpoints: EndpointOverrides,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 15,
            // Discovery is a bounded wave. The resident tool reads pages under
            // its own evidence budget, so waiting 45 s for a dead engine here
            // only delays the answer.
            search_deadline_secs: 5,
            max_bytes: 10 * 1024 * 1024,
            max_chars: 200_000,
            user_agent: DEFAULT_BROWSER_UA.to_string(),
            proxy_url: None,
            allow_insecure_ssl: false,
            custom_headers: Vec::new(),
            safety: SafetyPolicy::default(),
            language: String::new(),
            searxng_url: None,
            searxng_engines: None,
            marginalia_api_key: None,
            gateway_url: None,
            gateway_api_key: None,
            gateway_sources: Vec::new(),
            gateway_full_content: false,
            tavily_api_key: None,
            brave_api_key: None,
            exa_api_key: None,
            serper_api_key: None,
            bocha_api_key: None,
            github_token: None,
            semantic_scholar_api_key: None,
            crossref_mailto: None,
            endpoints: EndpointOverrides::default(),
        }
    }
}

impl RuntimeConfig {
    /// Populate unset optional provider keys/URLs from standard process environment variables.
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        let env_opt = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        cfg.proxy_url = env_opt("HTTPS_PROXY")
            .or_else(|| env_opt("https_proxy"))
            .or_else(|| env_opt("HTTP_PROXY"))
            .or_else(|| env_opt("http_proxy"))
            .or_else(|| env_opt("ALL_PROXY"))
            .or_else(|| env_opt("all_proxy"));
        cfg.searxng_url = env_opt("TOFU_SEARCH_SEARXNG_URL");
        cfg.searxng_engines = env_opt("TOFU_SEARCH_SEARXNG_ENGINES");
        cfg.marginalia_api_key = env_opt("TOFU_SEARCH_MARGINALIA_API_KEY");
        cfg.gateway_url = env_opt("TOFU_SEARCH_GATEWAY_URL");
        cfg.gateway_api_key = env_opt("TOFU_SEARCH_GATEWAY_API_KEY");
        if let Some(srcs) = env_opt("TOFU_SEARCH_GATEWAY_SOURCES") {
            cfg.gateway_sources = srcs
                .split(|c: char| c == ',' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
        }
        cfg.tavily_api_key = env_opt("TAVILY_API_KEY");
        cfg.brave_api_key = env_opt("BRAVE_API_KEY");
        cfg.exa_api_key = env_opt("EXA_API_KEY");
        cfg.serper_api_key = env_opt("SERPER_API_KEY");
        cfg.bocha_api_key = env_opt("BOCHA_API_KEY");
        cfg.github_token = env_opt("GITHUB_TOKEN").or_else(|| env_opt("GH_TOKEN"));
        cfg.semantic_scholar_api_key = env_opt("SEMANTIC_SCHOLAR_API_KEY");
        cfg.crossref_mailto = env_opt("CROSSREF_MAILTO");
        if let Some(v) = env_opt("TOFU_SEARCH_BLOCK_PRIVATE_ADDRESSES") {
            cfg.safety.block_private_addresses = !matches!(
                v.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            );
        }
        if let Some(v) = env_opt("TOFU_SEARCH_ALLOW_PRIVATE_HOSTS") {
            cfg.safety.allow_private_hosts = v
                .split(|c: char| c == ',' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
        }
        cfg
    }
}

#[derive(Debug, Clone)]
pub struct RawHttpResponse {
    pub status: u16,
    pub final_url: String,
    pub content_type: String,
    pub charset_hint: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub max_chars: usize,
    pub query: String,
    pub timeout_secs: Option<u64>,
    pub bypass_cache: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            max_chars: 200_000,
            query: String::new(),
            timeout_secs: None,
            bypass_cache: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchPageResult {
    pub ok: bool,
    pub url: String,
    pub final_url: String,
    pub status_code: Option<u16>,
    pub content_type: String,
    pub charset: String,
    pub title: String,
    pub publish_date: String,
    pub content: Option<String>,
    pub quality: Option<ContentQuality>,
    pub reason: String,
    pub detail: String,
    pub cached: bool,
}

#[derive(Clone)]
struct CacheEntry {
    inserted: Instant,
    result: FetchPageResult,
}

#[derive(Default)]
struct FetchCache {
    entries: HashMap<String, CacheEntry>,
    hits: u64,
    misses: u64,
}

impl FetchCache {
    fn get(&mut self, key: &str) -> Option<FetchPageResult> {
        let ttl = Duration::from_secs(DEFAULT_CACHE_TTL_SECS);
        if let Some(entry) = self.entries.get(key) {
            if entry.inserted.elapsed() <= ttl {
                self.hits += 1;
                let mut res = entry.result.clone();
                res.cached = true;
                return Some(res);
            }
            self.entries.remove(key);
        }
        self.misses += 1;
        None
    }

    fn insert(&mut self, key: String, result: FetchPageResult) {
        if self.entries.len() >= DEFAULT_CACHE_MAX_ENTRIES {
            // Evict oldest entry.
            if let Some(oldest_k) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.inserted)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_k);
            }
        }
        self.entries.insert(
            key,
            CacheEntry {
                inserted: Instant::now(),
                result,
            },
        );
    }

    fn stats(&self) -> (usize, u64, u64) {
        (self.entries.len(), self.hits, self.misses)
    }
}

/// Host-owned delivery of one fully prepared HTTP request. The transport
/// returns redirect responses for the search runtime to validate.
pub trait SearchHttpTransport: Send + Sync {
    fn send(
        &self,
        request: reqwest::Request,
    ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>>;
}

/// A loopback HTTP proxy is the local network authority: it resolves the
/// destination hostname inside the tunnel. Resolving it first on this host is
/// both redundant and wrong when the system resolver is poisoned (for example
/// `en.wikipedia.org` returns NXDOMAIN while the proxy reaches it). Remote
/// proxies keep the local preflight so a proxy cannot be used to reach a
/// private address chosen by the model.
fn loopback_proxy_resolves_dns(proxy_url: Option<&str>) -> bool {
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

/// Extract the JSON-RPC payload from the Exa MCP response. The endpoint may
/// answer as a JSON body or as a `text/event-stream` `data:` frame.
fn parse_exa_mcp_body(body: &str, max_results: usize) -> Result<Vec<EngineRow>, String> {
    let mut payload: Option<serde_json::Value> = None;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        if value.get("result").is_some() || value.get("error").is_some() {
            payload = Some(value);
            break;
        }
    }
    let payload = match payload {
        Some(value) => value,
        None => serde_json::from_str(body).map_err(|error| format!("Exa MCP JSON: {error}"))?,
    };
    if let Some(error) = payload.get("error") {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown error");
        return Err(format!("Exa MCP error: {message}"));
    }
    let result = payload
        .get("result")
        .ok_or_else(|| "Exa MCP result missing".to_string())?;
    if result
        .get("_meta")
        .and_then(|meta| meta.get("ai.exa/rateLimited"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Err("rate_limited".into());
    }
    if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
        let message = result
            .get("content")
            .and_then(serde_json::Value::as_array)
            .and_then(|parts| {
                parts.iter().find_map(|part| {
                    (part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                        .then(|| part.get("text").and_then(serde_json::Value::as_str))
                        .flatten()
                })
            })
            .unwrap_or("Exa MCP returned an error");
        return Err(message.to_string());
    }
    let text = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|parts| {
            parts.iter().find_map(|part| {
                (part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                    .then(|| part.get("text").and_then(serde_json::Value::as_str))
                    .flatten()
            })
        })
        .ok_or_else(|| "Exa MCP content missing".to_string())?;
    let rows = parse_exa_blocks(text, max_results);
    if rows.is_empty() {
        return Err("Exa MCP returned no rows".into());
    }
    Ok(rows)
}

fn parse_exa_blocks(text: &str, max_results: usize) -> Vec<EngineRow> {
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        if line.starts_with("Title: ") && !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for block in blocks {
        let title = block
            .lines()
            .find_map(|line| line.strip_prefix("Title: "))
            .unwrap_or("")
            .trim();
        let url = block
            .lines()
            .find_map(|line| line.strip_prefix("URL: "))
            .unwrap_or("")
            .trim();
        if title.is_empty() || !url.starts_with("http") || !seen.insert(url.to_string()) {
            continue;
        }
        let content = if let Some(pos) = block.find("\nText: ") {
            block[pos + "\nText: ".len()..].trim()
        } else if let Some(pos) = block.find("\nHighlights:\n") {
            block[pos + "\nHighlights:\n".len()..].trim()
        } else {
            ""
        };
        let content = content.trim_end_matches("\n---").trim().to_string();
        let published = block
            .lines()
            .find_map(|line| line.strip_prefix("Published: "))
            .unwrap_or("")
            .trim();
        rows.push(EngineRow {
            title: title.to_string(),
            snippet: content.replace('\n', " ").chars().take(240).collect(),
            url: url.to_string(),
            source: "Exa MCP".into(),
            full_content: content,
            published_date: if published == "N/A" {
                String::new()
            } else {
                published.to_string()
            },
            upstream_engines: vec!["Exa MCP".into()],
            engine_count: 1,
        });
        if rows.len() >= max_results {
            break;
        }
    }
    rows
}

pub struct SearchRuntime {
    pub config: RuntimeConfig,
    client: Client,
    transport: Option<Arc<dyn SearchHttpTransport>>,
    circuit: Arc<DomainCircuitBreaker>,
    cache: Arc<Mutex<FetchCache>>,
}

impl SearchRuntime {
    pub fn new(config: RuntimeConfig) -> Result<Self, String> {
        Self::build(config, None)
    }

    pub fn with_transport(
        config: RuntimeConfig,
        transport: Arc<dyn SearchHttpTransport>,
    ) -> Result<Self, String> {
        Self::build(config, Some(transport))
    }

    fn build(
        config: RuntimeConfig,
        transport: Option<Arc<dyn SearchHttpTransport>>,
    ) -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let uses_proxy = transport.is_some()
            || config
                .proxy_url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty());
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(config.timeout_secs.clamp(2, 15)))
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .danger_accept_invalid_certs(config.allow_insecure_ssl);
        if uses_proxy {
            // Legacy HTTP CONNECT proxies can stall HTTP/2 prefaces on certain
            // hosts (e.g. Wikipedia); use HTTP/1.1 only when proxied while
            // letting direct connections multiplex over HTTP/2.
            builder = builder.http1_only();
        }

        if transport.is_some() {
            builder = builder.no_proxy();
        } else if let Some(proxy_str) = config.proxy_url.as_deref().filter(|url| !url.is_empty()) {
            let upgraded = if proxy_str.starts_with("socks5://") {
                proxy_str.replacen("socks5://", "socks5h://", 1)
            } else {
                proxy_str.to_owned()
            };
            let proxy = Proxy::all(&upgraded).map_err(|e| format!("invalid proxy URL: {e}"))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|e| format!("failed to build reqwest client: {e}"))?;

        Ok(Self {
            config,
            client,
            transport,
            circuit: Arc::new(DomainCircuitBreaker::default()),
            cache: Arc::new(Mutex::new(FetchCache::default())),
        })
    }

    pub fn health_snapshot(&self) -> (usize, u64, u64, HashMap<String, u64>) {
        let (size, hits, misses) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).stats();
        let open = self.circuit.open_domains();
        (size, hits, misses, open)
    }

    /// Execute an HTTP request with per-hop URL blocklist & SSRF enforcement
    /// and streaming response byte-budget capping.
    #[allow(clippy::too_many_arguments)]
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

    #[allow(clippy::too_many_arguments)]
    async fn fetch_raw_body(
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

    #[allow(clippy::too_many_arguments)]
    async fn fetch_http_response(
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

    // ═══════════════════════════════════════════════════════
    //  Search Provider Adapters (BYOK, Gateway, SearXNG, Marginalia, Bing, Brave, DDG)
    // ═══════════════════════════════════════════════════════

    pub async fn search_byok_provider(
        &self,
        provider: &str,
        query: &str,
        max_results: usize,
        freshness: &str,
        full_content: bool,
        api_key: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let req = build_provider_request(
            provider,
            query,
            max_results,
            freshness,
            full_content,
            api_key,
        )?;
        let method = if req.method.eq_ignore_ascii_case("POST") {
            Method::POST
        } else {
            Method::GET
        };
        let body = if req.body_json.is_empty() {
            None
        } else {
            Some(req.body_json.as_str())
        };
        let resp = self
            .fetch_raw(
                method,
                &req.url,
                &req.headers,
                &req.params,
                body,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("{provider} HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        let parsed = parse_provider_response(provider, &text, max_results)?;
        Ok(parsed
            .into_iter()
            .map(|r| EngineRow {
                title: r.title,
                snippet: r.snippet,
                url: r.url,
                source: r.source,
                full_content: r.full_content,
                published_date: r.published_date,
                upstream_engines: Vec::new(),
                engine_count: 0,
            })
            .collect())
    }

    pub async fn search_gateway_source(
        &self,
        source_id: &str,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let url = self
            .config
            .gateway_url
            .as_deref()
            .ok_or_else(|| "gateway_url not configured".to_string())?;
        let key = self
            .config
            .gateway_api_key
            .as_deref()
            .ok_or_else(|| "gateway_api_key not configured".to_string())?;
        let tag = format!("API:{source_id}");
        let body = serde_json::json!({
            "query": query,
            "isFast": !self.config.gateway_full_content,
            "timeout": self.config.timeout_secs * 1000,
            "sources": [source_id],
            "topK": max_results.clamp(1, 50),
        })
        .to_string();
        let headers = vec![
            ("Authorization".into(), format!("Bearer {key}")),
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
        ];
        let resp = self
            .fetch_raw(Method::POST, url, &headers, &[], Some(&body), None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status != 200 {
            return Err(format!("gateway HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        match parse_gateway_json(
            &text,
            source_id,
            &tag,
            key,
            self.config.gateway_full_content,
            freshness,
            Some(&today),
        )? {
            None => Err("rate_limited".to_string()),
            Some(rows) => Ok(rows),
        }
    }

    pub async fn search_searxng(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        Ok(self
            .searxng_batch(query, max_results, freshness)
            .await?
            .rows)
    }

    async fn searxng_batch(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<SearxngParsed, String> {
        let base = self
            .config
            .searxng_url
            .as_deref()
            .ok_or_else(|| "searxng_url not configured".to_string())?;
        let endpoint = format!("{}/search", base.trim_end_matches('/'));
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("format".to_string(), "json".to_string()),
        ];
        if let Some(ref eng) = self.config.searxng_engines {
            if !eng.trim().is_empty() {
                params.push(("engines".to_string(), eng.trim().to_string()));
            }
        }
        if matches!(freshness, "day" | "week" | "month" | "year") {
            params.push(("time_range".to_string(), freshness.to_string()));
        }
        let headers = vec![("Accept".into(), "application/json".into())];
        let resp = self
            .fetch_raw(Method::GET, &endpoint, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("SearXNG HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        parse_searxng_json(&text, max_results)
    }

    pub async fn search_marginalia(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .marginalia_url
            .as_deref()
            .unwrap_or("https://api2.marginalia-search.com/search");
        let params = vec![
            ("query".to_string(), query.to_string()),
            ("count".to_string(), max_results.clamp(1, 20).to_string()),
        ];
        let api_key = self
            .config
            .marginalia_api_key
            .as_deref()
            .unwrap_or("public");
        let headers = vec![
            ("Accept".into(), "application/json".into()),
            ("API-Key".into(), api_key.to_string()),
            ("User-Agent".into(), DEFAULT_API_UA.to_string()),
        ];
        let resp = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Marginalia HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        parse_marginalia_json(&text, max_results)
    }

    async fn search_mwmbl(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .mwmbl_url
            .as_deref()
            .unwrap_or("https://api.mwmbl.org/api/v2/search/");
        let params = [("q".to_owned(), query.to_owned())];
        let headers = [("Accept".into(), "application/json".into())];
        let response = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        match response.status {
            200 => parse_mwmbl_json(&String::from_utf8_lossy(&response.body), max_results),
            429 => Err("rate_limited".into()),
            code => Err(format!("Mwmbl HTTP {code}")),
        }
    }

    async fn search_ashby_board(
        &self,
        board: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let url = ashby_feed_url(board).ok_or("Invalid public Ashby board")?;
        let response = self
            .fetch_raw(
                Method::GET,
                &url,
                &[("Accept".into(), "application/json".into())],
                &[],
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 || response.final_url != url {
            return Err(format!("Ashby public board HTTP {}", response.status));
        }
        rank_ashby_postings(
            &String::from_utf8_lossy(&response.body),
            board,
            query,
            limit,
        )
    }

    async fn search_yahoo_japan(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let response = self
            .fetch_raw(
                Method::GET,
                YAHOO_JAPAN_SEARCH_URL,
                &[
                    ("User-Agent".into(), DEFAULT_API_UA.into()),
                    ("Accept-Language".into(), "ja-JP,ja;q=0.9".into()),
                ],
                &[("p".into(), query.into())],
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status == 429 {
            return Err("rate_limited".into());
        }
        if response.status != 200 {
            return Err(format!("Yahoo Japan HTTP {}", response.status));
        }
        let (html, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        parse_yahoo_japan_html(&html, max_results)
    }

    pub async fn search_bing(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .bing_url
            .as_deref()
            .unwrap_or("https://www.bing.com/search");
        let (mkt, setlang) = bing_market_for_query(query, &self.config.language);
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("mkt".to_string(), mkt.to_string()),
            ("setlang".to_string(), setlang.to_string()),
        ];
        // Only request Bing's international index (`ensearch=1`) for non-CJK
        // queries routed through mainland IPs; sending `ensearch=1` on Chinese
        // queries degrades Chinese SERP recall and pushes results toward English.
        if mkt == "zh-CN" && !is_cjk_query(query) {
            params.push(("ensearch".to_string(), "1".to_string()));
        }
        match freshness {
            "day" => params.push(("filters".into(), "ex1:\"ez1\"".into())),
            "week" => params.push(("filters".into(), "ex1:\"ez2\"".into())),
            "month" => params.push(("filters".into(), "ex1:\"ez3\"".into())),
            _ => {}
        }
        let headers = vec![("Accept-Language".into(), bing_accept_language(mkt, setlang))];
        let resp = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Bing HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_bing_html(&html, max_results, "Bing"))
    }

    /// Free Chinese web search via Sogou (HTML SERP parser, no API key).
    pub async fn search_sogou(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let params = vec![("query".to_string(), query.to_string())];
        let headers = vec![(
            "Accept-Language".into(),
            "zh-CN,zh;q=0.9,en;q=0.5".to_string(),
        )];
        let resp = self
            .fetch_raw(
                Method::GET,
                "https://www.sogou.com/web",
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Sogou HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_generic_cjk_serp_html(
            &html,
            max_results,
            "Sogou",
            "sogou.com",
        ))
    }

    /// Free Chinese web search via Baidu (HTML SERP parser, no API key).
    pub async fn search_baidu(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let params = vec![
            ("wd".to_string(), query.to_string()),
            ("rn".to_string(), max_results.clamp(5, 20).to_string()),
        ];
        let headers = vec![(
            "Accept-Language".into(),
            "zh-CN,zh;q=0.9,en;q=0.5".to_string(),
        )];
        let resp = self
            .fetch_raw(
                Method::GET,
                "https://www.baidu.com/s",
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Baidu HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_generic_cjk_serp_html(
            &html,
            max_results,
            "Baidu",
            "baidu.com",
        ))
    }

    /// Keyless Exa MCP search. This is the fallback lane for the free stack:
    /// it returns result text without a separate page read, so a free wave
    /// that found no established source can still supply exact evidence. The
    /// free tier is rate-limited; callers must treat `rate_limited` as a
    /// normal unavailable result.
    pub async fn search_exa_mcp(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let limit = max_results.clamp(1, 20);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "web_search_exa",
                "arguments": {
                    "query": query,
                    "type": "auto",
                    "numResults": limit,
                }
            }
        })
        .to_string();
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            (
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("x-exa-source".into(), "tofu-search".into()),
        ];
        let base = self
            .config
            .endpoints
            .exa_mcp_url
            .as_deref()
            .unwrap_or("https://mcp.exa.ai/mcp");
        let url = format!("{base}?tools=web_search_exa");
        let response = self
            .fetch_raw(Method::POST, &url, &headers, &[], Some(&body), None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status == 429 {
            return Err("rate_limited".into());
        }
        if response.status >= 400 {
            return Err(format!("Exa MCP HTTP {}", response.status));
        }
        parse_exa_mcp_body(&String::from_utf8_lossy(&response.body), limit)
    }

    pub async fn search_brave(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .brave_url
            .as_deref()
            .unwrap_or("https://search.brave.com/search");
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("source".to_string(), "web".to_string()),
        ];
        match freshness {
            "day" => params.push(("tf".into(), "pd".into())),
            "week" => params.push(("tf".into(), "pw".into())),
            "month" => params.push(("tf".into(), "pm".into())),
            "year" => params.push(("tf".into(), "py".into())),
            _ => {}
        }
        let resp = self
            .fetch_raw(Method::GET, base, &[], &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Brave HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_brave_html(&html, max_results))
    }

    pub async fn search_ddg(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .ddg_html_url
            .as_deref()
            .unwrap_or("https://html.duckduckgo.com/html/");
        let mut params = vec![("q".to_string(), query.to_string())];
        match freshness {
            "day" => params.push(("df".into(), "d".into())),
            "week" => params.push(("df".into(), "w".into())),
            "month" => params.push(("df".into(), "m".into())),
            "year" => params.push(("df".into(), "y".into())),
            _ => {}
        }
        let resp = self
            .fetch_raw(Method::GET, base, &[], &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status == 200 {
            let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
            let rows = parse_ddg_html(&html, Some(max_results), "DuckDuckGo");
            if !rows.is_empty() {
                return Ok(rows);
            }
        }
        // Instant Answers use a topic lookup and do not enforce web constraints.
        if !freshness.is_empty() || !site_scopes(query).is_empty() {
            return match resp.status {
                200 | 204 => Ok(Vec::new()),
                429 => Err("rate_limited".into()),
                status => Err(format!("DuckDuckGo web search HTTP {status}")),
            };
        }
        // Fallback to DDG Instant Answer JSON API
        let api_url = self
            .config
            .endpoints
            .ddg_api_url
            .as_deref()
            .unwrap_or("https://api.duckduckgo.com/");
        let api_params = vec![
            ("q".into(), query.to_string()),
            ("format".into(), "json".into()),
            ("no_html".into(), "1".into()),
            ("skip_disambig".into(), "1".into()),
        ];
        let api_resp = self
            .fetch_raw(Method::GET, api_url, &[], &api_params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if api_resp.status >= 400 {
            return Err(format!("DDG HTTP {}", api_resp.status));
        }
        let text = String::from_utf8_lossy(&api_resp.body);
        parse_ddg_instant_answer_json(&text, query, max_results)
    }

    // ═══════════════════════════════════════════════════════
    //  Vertical HTTP Fetchers (arXiv, GitHub, Wikipedia, HN, PubMed, S2, OpenAlex, ...)
    // ═══════════════════════════════════════════════════════

    pub async fn fetch_vertical(
        &self,
        kind: &str,
        identifier: &str,
        params: &[(String, String)],
    ) -> Result<Option<ParsedVerticalRecord>, String> {
        let param = |k: &str| -> Option<&str> {
            params
                .iter()
                .find(|(pk, _)| pk == k)
                .map(|(_, v)| v.as_str())
        };
        let api_headers = vec![
            ("User-Agent".into(), DEFAULT_API_UA.to_string()),
            ("Accept".into(), "application/json".into()),
        ];

        match kind {
            "arxiv" => {
                let url = self
                    .config
                    .endpoints
                    .arxiv_url
                    .as_deref()
                    .unwrap_or("https://export.arxiv.org/api/query");
                let qp = vec![
                    ("id_list".into(), identifier.to_string()),
                    ("max_results".into(), "1".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let entries = parse_arxiv_atom_entries(&text)?;
                let Some(first) = entries.first() else {
                    return Ok(None);
                };
                let content = format_arxiv_paper_markdown(first, identifier);
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "arxiv".into(),
                    identifier: identifier.to_string(),
                    content,
                    source: "arXiv".into(),
                    items: vec![VerticalItem {
                        title: first.title.clone(),
                        snippet: first.summary.chars().take(240).collect(),
                        url: first.abs_url.clone(),
                        item_type: "arxiv".into(),
                        source: "arXiv".into(),
                        year: first.published.chars().take(4).collect(),
                        citations: 0,
                        arxiv_id: first.arxiv_id.clone(),
                        upvotes: 0,
                    }],
                }))
            }
            "github" => {
                let base = self
                    .config
                    .endpoints
                    .github_api_url
                    .as_deref()
                    .unwrap_or("https://api.github.com")
                    .trim_end_matches('/');
                let mut hdrs = api_headers;
                if let Some(ref tok) = self.config.github_token {
                    hdrs.push(("Authorization".into(), format!("Bearer {tok}")));
                }
                if param("registry") == Some("crates") {
                    let cbase = self
                        .config
                        .endpoints
                        .crates_url
                        .as_deref()
                        .unwrap_or("https://crates.io")
                        .trim_end_matches('/');
                    let url = format!("{cbase}/api/v1/crates/{identifier}");
                    let resp = self
                        .fetch_raw(Method::GET, &url, &hdrs, &[], None, None, false)
                        .await
                        .map_err(|(r, d)| format!("{r}: {d}"))?;
                    if resp.status >= 400 {
                        return Ok(None);
                    }
                    let text = String::from_utf8_lossy(&resp.body);
                    return Ok(Some(parse_crates_io_crate(&text, identifier)?));
                }
                if param("mode") == Some("search") || !identifier.contains('/') {
                    let url = format!("{base}/search/repositories");
                    let qp = vec![
                        ("q".into(), identifier.to_string()),
                        ("sort".into(), "stars".into()),
                        ("per_page".into(), "8".into()),
                    ];
                    let resp = self
                        .fetch_raw(Method::GET, &url, &hdrs, &qp, None, None, false)
                        .await
                        .map_err(|(r, d)| format!("{r}: {d}"))?;
                    if resp.status >= 400 {
                        return Ok(None);
                    }
                    let text = String::from_utf8_lossy(&resp.body);
                    let items = parse_github_search_repos(&text, 8)?;
                    if items.is_empty() {
                        return Ok(None);
                    }
                    let lines: Vec<String> = items
                        .iter()
                        .map(|it| format!("- **{}** — {}\n  {}", it.title, it.snippet, it.url))
                        .collect();
                    return Ok(Some(ParsedVerticalRecord {
                        domain: "code".into(),
                        kind: "github".into(),
                        identifier: identifier.to_string(),
                        content: format!(
                            "## GitHub Repositories: {identifier}\n\n{}",
                            lines.join("\n")
                        ),
                        source: "GitHub API".into(),
                        items,
                    }));
                }
                let url = format!("{base}/repos/{identifier}");
                let resp = self
                    .fetch_raw(Method::GET, &url, &hdrs, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_github_repo(&text, identifier, None)?))
            }
            "wikipedia" => {
                let lang = if is_cjk_query(identifier) { "zh" } else { "en" };
                let default_api = format!("https://{lang}.wikipedia.org/w/api.php");
                let api_url = self
                    .config
                    .endpoints
                    .wikipedia_base_url
                    .as_deref()
                    .unwrap_or(&default_api);
                let qp = vec![
                    ("action".into(), "query".into()),
                    ("list".into(), "search".into()),
                    ("srsearch".into(), identifier.to_string()),
                    ("srlimit".into(), "5".into()),
                    ("format".into(), "json".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, api_url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value =
                    serde_json::from_slice(&resp.body).map_err(|e| format!("wiki json: {e}"))?;
                let hits = val
                    .get("query")
                    .and_then(|q| q.get("search"))
                    .and_then(|s| s.as_array())
                    .cloned()
                    .unwrap_or_default();
                if hits.is_empty() {
                    return Ok(None);
                }
                let top_title = hits[0]
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let slug =
                    utf8_percent_encode(&top_title.replace(' ', "_"), NON_ALPHANUMERIC).to_string();
                let top_url = format!("https://{lang}.wikipedia.org/wiki/{slug}");
                let ext_qp = vec![
                    ("action".into(), "query".into()),
                    ("prop".into(), "extracts".into()),
                    ("exintro".into(), "1".into()),
                    ("explaintext".into(), "1".into()),
                    ("redirects".into(), "1".into()),
                    ("format".into(), "json".into()),
                    ("titles".into(), top_title.clone()),
                ];
                let mut parts = Vec::new();
                if let Ok(ext) = self
                    .fetch_raw(
                        Method::GET,
                        api_url,
                        &api_headers,
                        &ext_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                {
                    if ext.status == 200 {
                        let body = String::from_utf8_lossy(&ext.body);
                        if let Some(lead) = structured::format_wikipedia_extract(&body, &top_url) {
                            parts.push(lead.chars().take(3000).collect::<String>());
                        }
                    }
                }
                let mut items = Vec::new();
                for h in hits.iter().take(5) {
                    let title = h.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() {
                        continue;
                    }
                    let raw_snip = h.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
                    let snip = structured::html_fragment_to_text(raw_snip);
                    let enc =
                        utf8_percent_encode(&title.replace(' ', "_"), NON_ALPHANUMERIC).to_string();
                    items.push(VerticalItem {
                        title: title.to_string(),
                        snippet: snip.chars().take(240).collect(),
                        url: format!("https://{lang}.wikipedia.org/wiki/{enc}"),
                        item_type: "wikipedia".into(),
                        source: format!("Wikipedia ({lang})"),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: 0,
                    });
                }
                if parts.is_empty() {
                    parts.extend(
                        items
                            .iter()
                            .map(|it| format!("- **{}**: {}\n  {}", it.title, it.snippet, it.url)),
                    );
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "reference".into(),
                    kind: "wikipedia".into(),
                    identifier: identifier.to_string(),
                    content: parts.join("\n\n"),
                    source: format!("Wikipedia ({lang})"),
                    items,
                }))
            }
            "hackernews" | "hn" => {
                let url = self
                    .config
                    .endpoints
                    .hn_algolia_url
                    .as_deref()
                    .unwrap_or("https://hn.algolia.com/api/v1/search");
                let qp = vec![
                    ("query".into(), identifier.to_string()),
                    ("tags".into(), "story".into()),
                    ("hitsPerPage".into(), "8".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value =
                    serde_json::from_slice(&resp.body).map_err(|e| format!("hn json: {e}"))?;
                let hits = val
                    .get("hits")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if hits.is_empty() {
                    return Ok(None);
                }
                let mut items = Vec::new();
                let mut lines = vec![format!("## Hacker News: {identifier}"), String::new()];
                for h in hits.iter().take(8) {
                    let title = h.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() {
                        continue;
                    }
                    let obj_id = h.get("objectID").and_then(|v| v.as_str()).unwrap_or("");
                    let link = h
                        .get("url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| {
                            format!("https://news.ycombinator.com/item?id={obj_id}")
                        });
                    let pts = h.get("points").and_then(|v| v.as_i64()).unwrap_or(0);
                    let comments = h.get("num_comments").and_then(|v| v.as_i64()).unwrap_or(0);
                    let snippet = format!("{pts} points | {comments} comments");
                    lines.push(format!("- **{title}** ({snippet})\n  {link}"));
                    items.push(VerticalItem {
                        title: title.to_string(),
                        snippet,
                        url: link,
                        item_type: "hackernews".into(),
                        source: "Hacker News".into(),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: pts,
                    });
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "news".into(),
                    kind: "hackernews".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "Hacker News".into(),
                    items,
                }))
            }
            "pubmed" => {
                let base = self
                    .config
                    .endpoints
                    .pubmed_base_url
                    .as_deref()
                    .unwrap_or("https://eutils.ncbi.nlm.nih.gov/entrez/eutils")
                    .trim_end_matches('/');
                let esearch_url = format!("{base}/esearch.fcgi");
                let qp = vec![
                    ("db".into(), "pubmed".into()),
                    ("retmode".into(), "json".into()),
                    ("retmax".into(), "8".into()),
                    ("term".into(), identifier.to_string()),
                ];
                let resp = self
                    .fetch_raw(
                        Method::GET,
                        &esearch_url,
                        &api_headers,
                        &qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value = serde_json::from_slice(&resp.body)
                    .map_err(|e| format!("pubmed esearch json: {e}"))?;
                let ids: Vec<String> = val
                    .get("esearchresult")
                    .and_then(|r| r.get("idlist"))
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return Ok(None);
                }
                let esummary_url = format!("{base}/esummary.fcgi");
                let sum_qp = vec![
                    ("db".into(), "pubmed".into()),
                    ("retmode".into(), "json".into()),
                    ("id".into(), ids.join(",")),
                ];
                let sum_resp = self
                    .fetch_raw(
                        Method::GET,
                        &esummary_url,
                        &api_headers,
                        &sum_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if sum_resp.status >= 400 {
                    return Ok(None);
                }
                let sum_val: serde_json::Value = serde_json::from_slice(&sum_resp.body)
                    .map_err(|e| format!("pubmed esummary json: {e}"))?;
                let result_map = sum_val.get("result").and_then(|r| r.as_object());
                let mut items = Vec::new();
                let mut lines = vec![format!("## PubMed Articles: {identifier}"), String::new()];
                if let Some(rmap) = result_map {
                    for pmid in &ids {
                        let Some(doc) = rmap.get(pmid).and_then(|v| v.as_object()) else {
                            continue;
                        };
                        let title = doc
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if title.is_empty() {
                            continue;
                        }
                        let pubdate = doc
                            .get("pubdate")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let journal = doc
                            .get("fulljournalname")
                            .or_else(|| doc.get("source"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let url = format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/");
                        let snippet = format!("PMID:{pmid} | {journal} ({pubdate})");
                        lines.push(format!("- **{title}** — {snippet}\n  {url}"));
                        items.push(VerticalItem {
                            title: title.to_string(),
                            snippet,
                            url,
                            item_type: "pubmed".into(),
                            source: "PubMed".into(),
                            year: pubdate.chars().take(4).collect(),
                            citations: 0,
                            arxiv_id: String::new(),
                            upvotes: 0,
                        });
                    }
                }
                if items.is_empty() {
                    return Ok(None);
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "pubmed".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "PubMed".into(),
                    items,
                }))
            }
            "doi" => {
                let base = self
                    .config
                    .endpoints
                    .crossref_url
                    .as_deref()
                    .unwrap_or("https://api.crossref.org/works")
                    .trim_end_matches('/');
                let url = format!("{base}/{identifier}");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_crossref_doi(&text, identifier)?))
            }
            "pypi" => {
                let base = self
                    .config
                    .endpoints
                    .pypi_url
                    .as_deref()
                    .unwrap_or("https://pypi.org/pypi")
                    .trim_end_matches('/');
                let url = format!("{base}/{identifier}/json");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_pypi_json(&text, identifier)?))
            }
            "npm" => {
                let base = self
                    .config
                    .endpoints
                    .npm_url
                    .as_deref()
                    .unwrap_or("https://registry.npmjs.org")
                    .trim_end_matches('/');
                let url = format!("{base}/{identifier}");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_npm_json(&text, identifier)?))
            }
            "cve" => {
                let base = self
                    .config
                    .endpoints
                    .nvd_url
                    .as_deref()
                    .unwrap_or("https://services.nvd.nist.gov/rest/json/cves/2.0");
                let qp = vec![("cveId".into(), identifier.to_uppercase())];
                let resp = self
                    .fetch_raw(Method::GET, base, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                parse_nvd_cve_json(&text, identifier)
            }
            "ip" => {
                let base = self
                    .config
                    .endpoints
                    .ipinfo_url
                    .as_deref()
                    .unwrap_or("https://ipinfo.io")
                    .trim_end_matches('/');
                let url = format!("{base}/{identifier}/json");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_ipinfo_json(&text, identifier)?))
            }
            "hf_papers" => {
                let url = self
                    .config
                    .endpoints
                    .hf_papers_url
                    .as_deref()
                    .unwrap_or("https://huggingface.co/api/daily_papers");
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let papers = parse_hf_papers(&text, true, 12)?;
                if papers.is_empty() {
                    return Ok(None);
                }
                let md = format_hf_papers_markdown("Hugging Face Daily Papers", &papers);
                let items = papers
                    .into_iter()
                    .map(|p| VerticalItem {
                        title: p.title,
                        snippet: p.summary.chars().take(240).collect(),
                        url: p.url,
                        item_type: "hf_papers".into(),
                        source: "Hugging Face Papers".into(),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: p.id,
                        upvotes: p.upvotes,
                    })
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "hf_papers".into(),
                    identifier: identifier.to_string(),
                    content: md,
                    source: "Hugging Face Papers".into(),
                    items,
                }))
            }
            "semantic_scholar" => {
                let base = self
                    .config
                    .endpoints
                    .s2_url
                    .as_deref()
                    .unwrap_or("https://api.semanticscholar.org/graph/v1/paper/search");
                let mode = param("mode").unwrap_or("related");
                let mut hdrs = api_headers;
                if let Some(ref k) = self.config.semantic_scholar_api_key {
                    hdrs.push(("x-api-key".into(), k.clone()));
                }
                let qp = vec![
                    ("query".into(), identifier.to_string()),
                    ("limit".into(), "10".into()),
                    (
                        "fields".into(),
                        "title,year,citationCount,externalIds,url,abstract".into(),
                    ),
                ];
                let resp = self
                    .fetch_raw(Method::GET, base, &hdrs, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let papers = parse_semantic_scholar_response(&text, mode, 10)?;
                if papers.is_empty() {
                    return Ok(None);
                }
                let md = format_semantic_scholar_markdown(identifier, mode, &papers);
                let items = papers
                    .into_iter()
                    .map(|p| VerticalItem {
                        title: p.title,
                        snippet: p.snippet,
                        url: p.url,
                        item_type: "semantic_scholar".into(),
                        source: "Semantic Scholar".into(),
                        year: p.year,
                        citations: p.citations,
                        arxiv_id: p.arxiv_id,
                        upvotes: 0,
                    })
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "semantic_scholar".into(),
                    identifier: identifier.to_string(),
                    content: md,
                    source: "Semantic Scholar".into(),
                    items,
                }))
            }
            "news" => {
                let is_zh = is_cjk_query(identifier);
                let g_qp = if is_zh {
                    vec![
                        ("q".into(), identifier.to_string()),
                        ("hl".into(), "zh-CN".into()),
                        ("gl".into(), "CN".into()),
                        ("ceid".into(), "CN:zh-Hans".into()),
                    ]
                } else {
                    vec![
                        ("q".into(), identifier.to_string()),
                        ("hl".into(), "en-US".into()),
                        ("gl".into(), "US".into()),
                        ("ceid".into(), "US:en".into()),
                    ]
                };
                let hdrs = vec![
                    ("User-Agent".into(), DEFAULT_API_UA.to_string()),
                    (
                        "Accept".into(),
                        "application/rss+xml, application/xml, text/xml".into(),
                    ),
                ];
                let resp = self
                    .fetch_raw(
                        Method::GET,
                        "https://news.google.com/rss/search",
                        &hdrs,
                        &g_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let entries = structured::parse_rss_feed(&text, "Google News", 12);
                if entries.is_empty() {
                    return Ok(None);
                }
                let mut lines = vec![format!("## Latest News: \"{identifier}\""), String::new()];
                let mut items = Vec::new();
                for e in entries {
                    lines.push(format!("- **{}** — {}\n  {}", e.title, e.source, e.url));
                    items.push(VerticalItem {
                        title: e.title,
                        snippet: e.snippet,
                        url: e.url,
                        item_type: "news".into(),
                        source: e.source,
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: 0,
                    });
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "news".into(),
                    kind: "news".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "News RSS".into(),
                    items,
                }))
            }
            "stackoverflow" => {
                let url = "https://api.stackexchange.com/2.3/search/advanced";
                let qp = vec![
                    ("order".into(), "desc".into()),
                    ("sort".into(), "relevance".into()),
                    ("q".into(), identifier.to_string()),
                    ("site".into(), "stackoverflow".into()),
                    ("pagesize".into(), "8".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let items = parse_stackoverflow_search(&text, 8)?;
                if items.is_empty() {
                    return Ok(None);
                }
                let lines: Vec<String> = items
                    .iter()
                    .map(|it| format!("- **{}** — {}\n  {}", it.title, it.snippet, it.url))
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "code".into(),
                    kind: "stackoverflow".into(),
                    identifier: identifier.to_string(),
                    content: format!("## Stack Overflow: {identifier}\n\n{}", lines.join("\n")),
                    source: "Stack Overflow API".into(),
                    items,
                }))
            }
            _ => Ok(None),
        }
    }

    pub async fn search_vertical_domain(
        &self,
        domain: &str,
        query: &str,
    ) -> Option<ParsedVerticalRecord> {
        let plans = plan_domain_subtypes(domain, query);
        if plans.is_empty() {
            return None;
        }
        let futs = plans
            .iter()
            .map(|p| self.fetch_vertical(&p.kind, &p.identifier, &p.params));
        let results = join_all(futs).await;
        let mut combined_items = Vec::new();
        let mut content_parts = Vec::new();
        let mut sources = Vec::new();
        for rec in results.into_iter().flatten().flatten() {
            sources.push(rec.source.clone());
            if !rec.content.is_empty() {
                content_parts.push(format!("## {}\n\n{}", rec.source, rec.content));
            }
            combined_items.extend(rec.items);
        }
        if content_parts.is_empty() && combined_items.is_empty() {
            return None;
        }
        Some(ParsedVerticalRecord {
            domain: domain.to_string(),
            kind: domain.to_string(),
            identifier: query.to_string(),
            content: content_parts.join("\n\n"),
            source: sources.join(", "),
            items: combined_items,
        })
    }

    // ═══════════════════════════════════════════════════════
    //  Async Multi-Engine Web Search Orchestrator
    // ═══════════════════════════════════════════════════════

    /// Run one of the keyless structured APIs as a normal search engine. The
    /// vertical parsers already own endpoint formats and item normalization;
    /// this adapter only projects their items into the shared engine row.
    async fn search_vertical_engine(
        &self,
        kind: &str,
        source: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let Some(record) = self.fetch_vertical(kind, query, &[]).await? else {
            return Ok(Vec::new());
        };
        let content = record.content;
        Ok(record
            .items
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(index, item)| EngineRow {
                title: item.title,
                snippet: item.snippet,
                url: item.url,
                source: source.to_string(),
                full_content: if index == 0 {
                    content.clone()
                } else {
                    String::new()
                },
                published_date: item.year,
                upstream_engines: vec![source.to_string()],
                engine_count: 1,
            })
            .collect())
    }

    async fn search_engine(
        &self,
        name: &str,
        req: &SearchRequest,
        limit: usize,
    ) -> Result<(Vec<EngineRow>, Vec<String>), String> {
        let q = req.query.as_str();
        let freshness = req.freshness.as_str();
        let rows = match name {
            "Bing" => self.search_bing(q, limit, freshness).await,
            "Sogou" => self.search_sogou(q, limit).await,
            "Baidu" => self.search_baidu(q, limit).await,
            "Brave" => self.search_brave(q, limit, freshness).await,
            "DuckDuckGo" | "DDG" => self.search_ddg(q, limit, freshness).await,
            "Marginalia" => self.search_marginalia(q, limit).await,
            "Wikipedia" => {
                self.search_vertical_engine("wikipedia", "Wikipedia", q, limit)
                    .await
            }
            "HackerNews" => {
                self.search_vertical_engine("hackernews", "Hacker News", q, limit)
                    .await
            }
            "StackOverflow" => {
                self.search_vertical_engine("stackoverflow", "Stack Overflow", q, limit)
                    .await
            }
            "EU Official Journal" => {
                let Some(issue) = JournalIssue::from_query(&plan_query(q, &self.config.language))
                else {
                    return Ok((Vec::new(), Vec::new()));
                };
                let row = match self.search_journal_cellar(&issue).await {
                    Ok(row) => row,
                    Err(cellar) => self
                        .search_journal_html(&issue)
                        .await
                        .map_err(|html| format!("{cellar}; {html}"))?,
                };
                return Ok((vec![row], Vec::new()));
            }
            "Wikipedia references" => {
                return self.search_wikipedia_references(q, limit, freshness).await
            }
            "Ashby public board" => {
                let scopes = site_scopes(q);
                let boards: std::collections::BTreeSet<_> = scopes
                    .iter()
                    .filter(|scope| !scope.excluded)
                    .filter_map(|scope| ashby_board_scope(&scope.scope))
                    .collect();
                let results = join_all(
                    boards
                        .into_iter()
                        .map(|board| self.search_ashby_board(board, q, limit)),
                )
                .await;
                let mut rows = Vec::new();
                let mut failures = Vec::new();
                let mut completed_board = false;
                for result in results {
                    match result {
                        Ok(postings) => {
                            rows.extend(postings);
                            completed_board = true;
                        }
                        Err(error) => failures.push(error),
                    }
                }
                if !completed_board && !failures.is_empty() {
                    return Err(failures.join("; "));
                }
                let mut warnings = Vec::new();
                if !failures.is_empty() {
                    warnings.push("upstream_unavailable".into());
                }
                if !freshness.is_empty() {
                    warnings.push("freshness_unsupported".into());
                }
                return Ok((rows, warnings));
            }
            "Mwmbl" => {
                let rows = self.search_mwmbl(q, limit).await?;
                let warnings = if freshness.is_empty() {
                    Vec::new()
                } else {
                    vec!["freshness_unsupported".into()]
                };
                return Ok((rows, warnings));
            }
            "Yahoo Japan" => {
                let rows = self.search_yahoo_japan(q, limit).await?;
                let warnings = if freshness.is_empty() {
                    Vec::new()
                } else {
                    vec!["freshness_unsupported".into()]
                };
                return Ok((rows, warnings));
            }
            "SearXNG" => {
                let batch = self.searxng_batch(q, limit, freshness).await?;
                return Ok((batch.rows, batch.warnings));
            }
            other if other.starts_with("GATEWAY:") => {
                self.search_gateway_source(&other["GATEWAY:".len()..], q, limit, freshness)
                    .await
            }
            other if other.starts_with("API:") => {
                let provider = &other["API:".len()..];
                let key = match provider {
                    "tavily" => self.config.tavily_api_key.as_deref(),
                    "brave_api" => self.config.brave_api_key.as_deref(),
                    "exa" => self.config.exa_api_key.as_deref(),
                    "serper" => self.config.serper_api_key.as_deref(),
                    "bocha" => self.config.bocha_api_key.as_deref(),
                    _ => None,
                }
                .ok_or("not_configured")?;
                self.search_byok_provider(provider, q, limit, freshness, req.fetch_pages, key)
                    .await
            }
            _ => Err(format!("unknown engine: {name}")),
        }?;
        Ok((rows, Vec::new()))
    }

    async fn search_journal_cellar(&self, issue: &JournalIssue) -> Result<EngineRow, String> {
        let (identities, editions) = tokio::join!(
            self.fetch_cellar_query(issue.cellar_identity_query()),
            self.fetch_cellar_query(issue.cellar_editions_query()),
        );
        issue
            .cellar_row(&identities?, &editions.unwrap_or_default())
            .ok_or("Publications Office Cellar did not confirm the original edition".into())
    }

    async fn fetch_cellar_query(&self, query: String) -> Result<Vec<u8>, String> {
        let headers = [
            ("User-Agent".into(), DEFAULT_API_UA.into()),
            ("Accept".into(), "application/sparql-results+json".into()),
        ];
        let params = [
            ("query".into(), query),
            ("format".into(), "application/sparql-results+json".into()),
        ];
        let response = self
            .fetch_raw(
                Method::GET,
                CELLAR_SPARQL_URL,
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!(
                "Publications Office Cellar HTTP {}",
                response.status
            ));
        }
        Ok(response.body)
    }

    async fn search_journal_html(&self, issue: &JournalIssue) -> Result<EngineRow, String> {
        // The publisher's title and canonical URL are both in the head.
        // The complete legislation belongs to the subsequent page read.
        let response = self
            .fetch_raw_body(
                Method::GET,
                &issue.url(),
                &[],
                &[],
                None,
                None,
                false,
                Some(b"</head>"),
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("EUR-Lex original issue HTTP {}", response.status));
        }
        let (text, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        issue
            .canonical_row(&text, &response.final_url)
            .ok_or("EUR-Lex did not confirm the requested original edition".into())
    }

    async fn search_wikipedia_references(
        &self,
        query: &str,
        limit: usize,
        freshness: &str,
    ) -> Result<(Vec<EngineRow>, Vec<String>), String> {
        let plan = plan_query(query, &self.config.language);
        if positive_site_hosts(&plan.site_scopes).is_empty() || plan.subject.trim().is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let language = wikipedia_reference_language(&plan, &self.config.language);
        let base = format!("https://api.wikimedia.org/core/v1/wikipedia/{language}");
        let search_url = format!("{base}/search/page");
        let headers = [
            ("User-Agent".into(), DEFAULT_API_UA.into()),
            ("Accept".into(), "application/json".into()),
        ];
        let search = [("q".into(), plan.subject)];
        let response = self
            .fetch_raw(
                Method::GET,
                &search_url,
                &headers,
                &search,
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("Wikimedia search HTTP {}", response.status));
        }
        let Some(page) = wikipedia_reference_page(&response.body)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let url = page.render_url(&base)?;
        let headers = [("User-Agent".into(), DEFAULT_API_UA.into())];
        let response = self
            .fetch_raw(Method::GET, url.as_str(), &headers, &[], None, None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("Wikimedia article HTTP {}", response.status));
        }
        let (html, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        let mut rows =
            wikipedia_reference_rows(&html, page.id, &plan.site_scopes, language, query, limit);
        let mut warnings = if freshness.is_empty() {
            Vec::new()
        } else {
            vec!["freshness_unsupported".into()]
        };
        if !rows
            .iter()
            .any(|row| self.established_engine_row(row, query, &plan.site_scopes))
        {
            if let Some(seed) = publisher_reference_seed(&rows, query) {
                match self
                    .fetch_raw(Method::GET, seed, &[], &[], None, None, true)
                    .await
                {
                    Ok(source) if source.status == 200 && source.content_type.contains("html") => {
                        let (source_html, _) =
                            decode_html_bytes(&source.body, source.charset_hint.as_deref());
                        let related = publisher_navigation_rows(
                            &source_html,
                            &source.final_url,
                            &plan.site_scopes,
                            query,
                            limit,
                        );
                        rows.splice(..0, related);
                    }
                    _ => warnings.push("publisher_reference_unavailable".into()),
                }
            }
        }
        Ok((rows, warnings))
    }

    fn established_engine_row(&self, row: &EngineRow, query: &str, scopes: &[SiteScope]) -> bool {
        if !matches_site_constraints(&row.url, scopes)
            || crate::safety::url_is_blocked(&row.url, &self.config.safety.skip_domains)
        {
            return false;
        }
        let fields = RowFields {
            title: &row.title,
            snippet: &row.snippet,
            url: &row.url,
            full_content: &row.full_content,
            source: &row.source,
        };
        let evidence = classify_relevance(&fields, query);
        unrelated_serp_evidence(query, &[fields]).is_none()
            && is_established_evidence(
                &evidence.status,
                query,
                &row.full_content,
                evidence.cross_language,
            )
    }

    pub async fn web_search(&self, req: &SearchRequest) -> SearchResponse {
        self.web_search_with_progress(req, None).await
    }

    /// Search while emitting each engine's established rows as they arrive.
    /// A caller racing another content lane can merge rows that were already
    /// observed before the winner returned; it never has to wait for them.
    pub async fn web_search_with_progress(
        &self,
        req: &SearchRequest,
        progress: Option<tokio::sync::mpsc::UnboundedSender<Vec<EngineRow>>>,
    ) -> SearchResponse {
        let plan = plan_query(&req.query, &self.config.language);
        let max_results = req.max_results.clamp(1, 20);
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(self.config.search_deadline_secs.max(1));
        // The wave deadline is a soft cap: once an established row exists the
        // wave stops waiting. While nothing established has arrived, a slow
        // engine may still be the only usable source, so it gets the request
        // timeout instead of being cancelled with the wave.
        let hard_deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.timeout_secs.max(1));

        if plan.exceeds_max_chars {
            let diag = SearchDiagnostics {
                reason: "query_too_long".into(),
                reason_detail: format!(
                    "Query length exceeds {} chars.",
                    crate::query_plan::MAX_QUERY_CHARS
                ),
                ..Default::default()
            };
            let formatted = format_search_for_tool_response(
                &[],
                Some(&diag),
                &req.query,
                &FormatOptions {
                    max_total_content_chars: req.content_budget_chars,
                    fetch_tool_name: req.fetch_tool_name.clone(),
                    ..Default::default()
                },
            );
            return SearchResponse {
                results: Vec::new(),
                diagnostics: diag,
                formatted,
            };
        }

        // Determine engine list
        let mut engine_names: Vec<String> = if !req.engines.is_empty() {
            req.engines.clone()
        } else {
            let mut list = Vec::new();
            for (prov, key) in [
                ("tavily", &self.config.tavily_api_key),
                ("brave_api", &self.config.brave_api_key),
                ("exa", &self.config.exa_api_key),
                ("serper", &self.config.serper_api_key),
                ("bocha", &self.config.bocha_api_key),
            ] {
                if key.is_some() {
                    list.push(format!("API:{prov}"));
                }
            }
            if self.config.gateway_url.is_some() && self.config.gateway_api_key.is_some() {
                for src in &self.config.gateway_sources {
                    list.push(format!("GATEWAY:{src}"));
                }
            }
            if self.config.searxng_url.is_some() {
                list.push("SearXNG".into());
            }
            list.push("DuckDuckGo".into());
            list.push("Bing".into());
            if is_cjk_query(&req.query) {
                list.push("Sogou".into());
                list.push("Baidu".into());
            }
            list.push("Brave".into());
            list.push("Marginalia".into());
            list.push("Mwmbl".into());
            list.push("Wikipedia".into());
            let has_ashby_board = plan
                .site_scopes
                .iter()
                .any(|scope| !scope.excluded && ashby_board_scope(&scope.scope).is_some());
            if has_ashby_board {
                list.push("Ashby public board".into());
            } else if JournalIssue::from_query(&plan).is_some() {
                list.push("EU Official Journal".into());
            } else if !positive_site_hosts(&plan.site_scopes).is_empty() {
                list.push("Wikipedia references".into());
            }
            list
        };
        let mut selected = HashSet::new();
        engine_names.retain(|name| selected.insert(name.clone()));

        let run_engine = |name: String| async move {
            let outcome = tokio::time::timeout_at(
                hard_deadline,
                self.search_engine(&name, req, max_results * 2),
            )
            .await;
            (name, outcome)
        };

        let sole_publisher =
            req.engines.is_empty() && req.freshness.is_empty() && plan.site_scopes.len() == 1;
        let journal = sole_publisher
            .then(|| {
                engine_names
                    .iter()
                    .position(|name| name == "EU Official Journal")
            })
            .flatten()
            .map(|index| engine_names.remove(index));
        let (mut engine_outputs, mut deferred_engines) = if let Some(journal) = journal {
            let general = join_all(engine_names.into_iter().map(run_engine));
            let exact = run_engine(journal);
            tokio::pin!(exact, general);
            let outputs = tokio::select! {
                biased;
                result = &mut exact => {
                    if matches!(&result.1, Ok(Ok((rows, _))) if rows.iter().any(|row| {
                        self.established_engine_row(row, &req.query, &plan.site_scopes)
                    }))
                    {
                        vec![result]
                    } else {
                        let mut outputs = general.await;
                        outputs.push(result);
                        outputs
                    }
                }
                mut outputs = &mut general => {
                    outputs.push(exact.await);
                    outputs
                }
            };
            (outputs, Vec::new())
        } else {
            let mut pending = FuturesUnordered::new();
            let mut pending_probe: HashMap<usize, bool> = HashMap::new();
            let mut names_by_id: HashMap<usize, String> = HashMap::new();
            for (index, name) in engine_names.into_iter().enumerate() {
                pending_probe.insert(index, engine_is_probe(&name));
                names_by_id.insert(index, name.clone());
                let future = run_engine(name);
                pending.push(async move { (index, future.await) });
            }
            let mut outputs = Vec::new();
            let mut deferred_engines = Vec::new();
            let mut got_usable = false;
            loop {
                let wait_until = if got_usable { deadline } else { hard_deadline };
                let next = tokio::time::timeout_at(wait_until, pending.next()).await;
                let Some((index, (name, outcome))) = (match next {
                    Ok(next) => next,
                    Err(_) => {
                        defer_pending_engines(&pending_probe, &names_by_id, &mut deferred_engines);
                        break;
                    }
                }) else {
                    break;
                };
                pending_probe.remove(&index);
                names_by_id.remove(&index);
                match &outcome {
                    Ok(Ok((rows, _))) => {
                        record_engine_success(&name);
                        // A row that the relevance gate will not establish is
                        // not a reason to stop waiting for a real source.
                        got_usable |= rows.iter().any(|row| {
                            self.established_engine_row(row, &req.query, &plan.site_scopes)
                        });
                        if let Some(progress) = progress.as_ref() {
                            let established: Vec<EngineRow> = rows
                                .iter()
                                .filter(|row| {
                                    self.established_engine_row(row, &req.query, &plan.site_scopes)
                                })
                                .cloned()
                                .collect();
                            if !established.is_empty() {
                                let _ = progress.send(established);
                            }
                        }
                    }
                    Ok(Err(_)) => record_engine_failure(&name),
                    // The wave deadline is not evidence that the engine is
                    // unhealthy. Treating a slow engine as failed demotes it
                    // to a probe for two minutes, and deferred probes are
                    // dropped without ever running; one cold start then hides
                    // the engine from every following query. Only a real
                    // engine error records a failure.
                    Err(_) => {}
                }
                outputs.push((name, outcome));
                if got_usable && pending_probe.values().all(|probe| *probe) {
                    defer_pending_engines(&pending_probe, &names_by_id, &mut deferred_engines);
                    break;
                }
            }
            (outputs, deferred_engines)
        };

        // The self-hosted engines are the default. If none produced an
        // established row, use the keyless Exa MCP lane before accepting an
        // empty/weak result. Explicit engine selections stay exact.
        let has_established = engine_outputs.iter().any(|(_, outcome)| {
            matches!(
                outcome,
                Ok(Ok((rows, _)))
                    if rows.iter().any(|row| self.established_engine_row(
                        row,
                        &req.query,
                        &plan.site_scopes,
                    ))
            )
        });
        if !has_established && req.engines.is_empty() && tokio::time::Instant::now() < hard_deadline
        {
            let exa = tokio::time::timeout_at(
                hard_deadline,
                self.search_exa_mcp(&req.query, max_results),
            )
            .await;
            if let Ok(Ok(rows)) = exa {
                if !rows.is_empty() {
                    engine_outputs.push(("Exa MCP".into(), Ok(Ok((rows, Vec::new())))));
                    deferred_engines.clear();
                }
            }
        }

        let mut diag = SearchDiagnostics::default();
        diag.deadline_hit |= !deferred_engines.is_empty();
        for (name, reason) in deferred_engines {
            diag.engine_unavailable
                .entry(name)
                .or_insert_with(|| reason.to_string());
        }
        let mut acc = CandidateAccumulator::new(
            &req.query,
            plan.site_scopes.clone(),
            req.fetch_pages,
            self.config.max_chars,
        );

        for (ename, outcome) in engine_outputs {
            let Ok(outcome) = outcome else {
                diag.deadline_hit = true;
                diag.engine_error_facts
                    .insert(ename.clone(), EngineErrorFact::Timeout);
                diag.engine_errors
                    .insert(ename, "search deadline expired".into());
                continue;
            };
            match outcome {
                Ok((rows, warnings)) => {
                    if !warnings.is_empty() {
                        diag.engine_warnings.insert(ename.clone(), warnings);
                    }
                    if rows.is_empty() {
                        diag.engine_empty.push(ename);
                    } else {
                        let candidates: Vec<SearchCandidate> = rows
                            .into_iter()
                            .filter(|r| {
                                !crate::safety::url_is_blocked(
                                    &r.url,
                                    &self.config.safety.skip_domains,
                                )
                            })
                            .map(|r| SearchCandidate {
                                title: r.title,
                                snippet: r.snippet,
                                url: r.url,
                                source: r.source,
                                full_content: r.full_content,
                                published_date: r.published_date,
                                upstream_engines: r.upstream_engines,
                                engine_count: r.engine_count,
                                ..Default::default()
                            })
                            .collect();
                        let evidence: Vec<_> = candidates
                            .iter()
                            .map(|row| RowFields {
                                title: &row.title,
                                snippet: &row.snippet,
                                url: &row.url,
                                full_content: &row.full_content,
                                source: &row.source,
                            })
                            .collect();
                        if unrelated_serp_evidence(&req.query, &evidence).is_some() {
                            diag.engine_unavailable
                                .insert(ename, "unrelated_serp".into());
                            continue;
                        }
                        diag.engine_ok.push(ename.clone());
                        acc.add_batch(candidates, &ename);
                    }
                }
                Err(err) => {
                    if err == "not_configured" || err == "rate_limited" {
                        diag.engine_unavailable.insert(ename, err);
                    } else {
                        let fact = if err.contains("timeout") {
                            EngineErrorFact::Timeout
                        } else {
                            EngineErrorFact::Error
                        };
                        diag.engine_error_facts.insert(ename.clone(), fact);
                        diag.engine_errors.insert(ename, err);
                    }
                }
            }
        }
        diag.constraint_rejected = acc.constraint_rejected;

        // Pre-fetch gate + parallel page fetch
        let mut candidates = acc.unique_results;
        if req.fetch_pages && !candidates.is_empty() && tokio::time::Instant::now() < deadline {
            let pairs: Vec<(String, String)> = candidates
                .iter()
                .map(|c| (c.title.clone(), c.snippet.clone()))
                .collect();
            let (to_fetch_idx, _) = partition_fetchable(&req.query, &pairs, 2, 3);
            let fetch_limit = to_fetch_idx.into_iter().take(max_results + 2);
            let mut fetch_futs = Vec::new();
            for idx in fetch_limit {
                if !candidates[idx].full_content.is_empty() {
                    continue;
                }
                let url = candidates[idx].url.clone();
                let opts = FetchOptions {
                    max_chars: self.config.max_chars,
                    ..FetchOptions::default()
                };
                fetch_futs.push(async move {
                    let res = tokio::time::timeout_at(deadline, self.fetch_page(&url, &opts)).await;
                    (idx, res)
                });
            }
            for (idx, fres) in join_all(fetch_futs).await {
                let Ok(fres) = fres else {
                    diag.deadline_hit = true;
                    continue;
                };
                if let Some(content) = fres.content {
                    candidates[idx].full_content = content;
                    if candidates[idx].published_date.is_empty() && !fres.publish_date.is_empty() {
                        candidates[idx].published_date = fres.publish_date;
                    }
                    // Re-classify relevance with fetched body
                    let rf = crate::quality::RowFields {
                        title: &candidates[idx].title,
                        snippet: &candidates[idx].snippet,
                        url: &candidates[idx].url,
                        full_content: &candidates[idx].full_content,
                        source: &candidates[idx].source,
                    };
                    let mut ev = crate::quality::classify_relevance(&rf, &req.query);
                    ev.provider = candidates[idx].source.clone();
                    ev.query = req.query.clone();
                    candidates[idx].relevance = ev.status.clone();
                    candidates[idx].relevance_evidence = Some(ev);
                }
            }
        }

        // Group similar snippets, dedup full content, rank, split established vs unverified
        let groups = group_candidates_by_content(&candidates, 0.45);
        let reps: Vec<SearchCandidate> = groups
            .iter()
            .filter_map(|g| g.first().map(|&idx| candidates[idx].clone()))
            .collect();
        let deduped = dedup_candidates_by_full_content(reps, 0.78);
        let ranked = rank_candidates(&req.query, &deduped, max_results.max(deduped.len()), None)
            .unwrap_or(deduped);

        let mut established = Vec::new();
        let mut unverified = Vec::new();
        for c in ranked {
            let cross_lang = c
                .relevance_evidence
                .as_ref()
                .is_some_and(|e| e.cross_language);
            if is_established_evidence(&c.relevance, &req.query, &c.full_content, cross_lang) {
                established.push(c);
            } else {
                unverified.push(c);
            }
        }
        established.truncate(max_results);
        let excluded: Vec<String> = unverified.iter().map(|c| c.url.clone()).collect();
        attach_similar_snippets(
            &mut established,
            &candidates,
            &groups,
            max_results,
            &excluded,
        );

        diag.unverified_count = unverified.len();
        diag.unverified_candidates = unverified
            .iter()
            .take(max_results)
            .map(|c| UnverifiedCandidate {
                url: c.url.clone(),
                title: c.title.clone(),
                similar_snippets: c.similar_snippets.clone(),
                similar_snippets_omitted: c.similar_snippets_omitted,
            })
            .collect();
        if established.is_empty() {
            diag.reason = if (!diag.engine_errors.is_empty() || !diag.engine_unavailable.is_empty())
                && diag.engine_ok.is_empty()
                && diag.engine_empty.is_empty()
            {
                "network_error".into()
            } else if diag.unverified_count > 0 {
                "no_usable_evidence".into()
            } else {
                "empty".into()
            };
        }

        let formatted = format_search_for_tool_response(
            &established,
            Some(&diag),
            &req.query,
            &FormatOptions {
                max_total_content_chars: req.content_budget_chars,
                fetch_tool_name: req.fetch_tool_name.clone(),
                ..Default::default()
            },
        );

        SearchResponse {
            results: established,
            diagnostics: diag,
            formatted,
        }
    }

    // ═══════════════════════════════════════════════════════
    //  Async Citation Verifier
    // ═══════════════════════════════════════════════════════

    pub async fn verify_citation(&self, cit: &Citation) -> VerificationVerdict {
        let mut ua = "Mozilla/5.0 (compatible; TofuVerify/1.0)".to_string();
        if let Some(ref mail) = self.config.crossref_mailto {
            ua.push_str(&format!(" (mailto:{mail})"));
        }
        let hdrs = vec![
            ("User-Agent".into(), ua),
            ("Accept".into(), "application/json".into()),
        ];

        // Tier 1: DOI
        if !cit.doi.is_empty() {
            let base = self
                .config
                .endpoints
                .crossref_url
                .as_deref()
                .unwrap_or("https://api.crossref.org/works")
                .trim_end_matches('/');
            let url = format!("{base}/{}", cit.doi);
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    &url,
                    &hdrs,
                    &[],
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                return evaluate_doi_response(cit, resp.status, &body);
            }
            return VerificationVerdict {
                state: formatting::UNVERIFIABLE.into(),
                tier: Some(1),
                method: "doi".into(),
                citation: cit.clone(),
                reason: "CrossRef request failed".into(),
                doi: cit.doi.clone(),
                ..Default::default()
            };
        }

        // Tier 1: arXiv
        if !cit.arxiv_id.is_empty() {
            let url = self
                .config
                .endpoints
                .arxiv_url
                .as_deref()
                .unwrap_or("https://export.arxiv.org/api/query");
            let qp = vec![
                ("id_list".into(), cit.arxiv_id.clone()),
                ("max_results".into(), "1".into()),
            ];
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    url,
                    &hdrs,
                    &qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                return evaluate_arxiv_response(cit, resp.status, &body);
            }
            return VerificationVerdict {
                state: formatting::UNVERIFIABLE.into(),
                tier: Some(1),
                method: "arxiv".into(),
                citation: cit.clone(),
                reason: "arXiv request failed".into(),
                arxiv_id: cit.arxiv_id.clone(),
                ..Default::default()
            };
        }

        // Tier 2: Title lookup (CrossRef then Semantic Scholar)
        if !cit.title.is_empty() {
            let cr_url = self
                .config
                .endpoints
                .crossref_url
                .as_deref()
                .unwrap_or("https://api.crossref.org/works");
            let cr_qp = vec![
                ("query.title".into(), cit.title.clone()),
                ("rows".into(), "3".into()),
            ];
            let cr_verdict = match self
                .fetch_raw(
                    Method::GET,
                    cr_url,
                    &hdrs,
                    &cr_qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                Ok(resp) => {
                    let body = String::from_utf8_lossy(&resp.body);
                    evaluate_crossref_title_response(cit, resp.status, &body)
                }
                Err(_) => VerificationVerdict {
                    state: formatting::UNVERIFIABLE.into(),
                    tier: Some(2),
                    method: "title".into(),
                    citation: cit.clone(),
                    reason: "CrossRef title request failed".into(),
                    ..Default::default()
                },
            };
            if cr_verdict.state == formatting::VERIFIED {
                return cr_verdict;
            }
            let s2_url = self
                .config
                .endpoints
                .s2_url
                .as_deref()
                .unwrap_or("https://api.semanticscholar.org/graph/v1/paper/search");
            let mut s2_hdrs = hdrs;
            if let Some(ref key) = self.config.semantic_scholar_api_key {
                s2_hdrs.push(("x-api-key".into(), key.clone()));
            }
            let s2_qp = vec![
                ("query".into(), cit.title.clone()),
                ("limit".into(), "3".into()),
                ("fields".into(), "title,authors,year,externalIds".into()),
            ];
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    s2_url,
                    &s2_hdrs,
                    &s2_qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                if let Some(v) = evaluate_s2_title_response(cit, resp.status, &body) {
                    if v.state == formatting::VERIFIED {
                        return v;
                    }
                }
            }
            return cr_verdict;
        }

        VerificationVerdict {
            state: formatting::UNVERIFIABLE.into(),
            tier: None,
            method: "none".into(),
            citation: cit.clone(),
            reason: "No identifier or title available".into(),
            ..Default::default()
        }
    }

    pub async fn verify_bibliography(
        &self,
        text: &str,
        format: &str,
    ) -> (String, Vec<VerificationVerdict>, VerificationSummary) {
        let looks_like_bibtex = text.contains('@') && text.contains('{');
        let use_bibtex = format == "bibtex" || (format == "auto" && looks_like_bibtex);
        let cits = if use_bibtex {
            citations::parse_bibtex(text)
        } else {
            citations::parse_references(text)
        };
        let futs = cits.iter().map(|cit| self.verify_citation(cit));
        let verdicts = join_all(futs).await;
        let summary = summarize_verdicts(&verdicts);
        let parsed_format = if use_bibtex {
            "bibtex".to_string()
        } else {
            "references".to_string()
        };
        (parsed_format, verdicts, summary)
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub max_results: usize,
    pub freshness: String,
    pub fetch_pages: bool,
    pub content_budget_chars: Option<usize>,
    pub fetch_tool_name: String,
    pub engines: Vec<String>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            max_results: 6,
            freshness: String::new(),
            fetch_pages: true,
            content_budget_chars: Some(18_000),
            fetch_tool_name: "fetch_page".to_string(),
            engines: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub results: Vec<SearchCandidate>,
    pub diagnostics: SearchDiagnostics,
    pub formatted: String,
}

fn body_prefix_end(body: &[u8], previous_len: usize, marker: &[u8]) -> Option<usize> {
    // Only a partial marker at the end of the previous chunk needs rechecking.
    let search_from = previous_len.saturating_sub(marker.len() - 1);
    body[search_from..]
        .windows(marker.len())
        .position(|window| window.eq_ignore_ascii_case(marker))
        .map(|offset| search_from + offset + marker.len())
}

fn decoded_non_empty(bytes: &[u8]) -> bool {
    !bytes.is_empty()
}

/// Expose metadata for known vertical domains (mirrors `search/vertical/registry`).
pub fn list_vertical_domains() -> Vec<&'static str> {
    vec![
        "academic",
        "code",
        "news",
        "reference",
        "finance",
        "security",
        "network",
        "travel",
    ]
}

pub fn describe_vertical_domains_map() -> BTreeMap<&'static str, &'static str> {
    let mut m = BTreeMap::new();
    m.insert(
        "academic",
        "arXiv, DOI/CrossRef, PubMed, Semantic Scholar, OpenAlex, HF Papers",
    );
    m.insert(
        "code",
        "PyPI, npm, crates.io, GitHub repositories, Stack Overflow",
    );
    m.insert("news", "Google News RSS, Hacker News");
    m.insert("reference", "Wikipedia (EN/ZH)");
    m.insert("security", "NVD/NIST CVE");
    m.insert("network", "IP geolocation (ipinfo)");
    m
}

fn strip_html_tags_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract search result rows from Sogou/Baidu Chinese SERP HTML pages using
/// heading/anchor (`<h3>...<a href="...">title</a>...</h3>`) blocks plus
/// trailing snippet text, filtering out internal navigation links.
fn parse_generic_cjk_serp_html(
    html: &str,
    max_results: usize,
    source_name: &str,
    engine_host: &str,
) -> Vec<EngineRow> {
    let mut rows = Vec::new();
    let mut seen_urls = HashSet::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while rows.len() < max_results {
        let Some(h3_rel) = lower[cursor..].find("<h3") else {
            break;
        };
        let h3_start = cursor + h3_rel;
        let Some(h3_end_rel) = lower[h3_start..].find("</h3>") else {
            break;
        };
        let h3_end = h3_start + h3_end_rel + 5;
        let h3_block = &html[h3_start..h3_end];
        let h3_lower = &lower[h3_start..h3_end];
        cursor = h3_end;

        let Some(a_rel) = h3_lower.find("<a ") else {
            continue;
        };
        let a_slice = &h3_block[a_rel..];
        let a_lower = &h3_lower[a_rel..];
        let Some(href_pos) = a_lower.find("href=") else {
            continue;
        };
        let after_href = &a_slice[href_pos + 5..];
        let quote = after_href.as_bytes().first().copied().unwrap_or(b'"');
        let raw_url = if quote == b'"' || quote == b'\'' {
            let rest = &after_href[1..];
            let end = rest.find(quote as char).unwrap_or(rest.len());
            &rest[..end]
        } else {
            let end = after_href
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(after_href.len());
            &after_href[..end]
        };
        let url = raw_url.trim().replace("&amp;", "&");
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            continue;
        }
        // Skip internal engine chrome/settings links while allowing Sogou/Baidu
        // outbound redirectors (`/link?url=` on Baidu/Sogou carry real results).
        let is_internal_chrome = url.contains(&format!("{engine_host}/help"))
            || url.contains(&format!("{engine_host}/home"))
            || url.contains("javascript:");
        if is_internal_chrome || !seen_urls.insert(url.clone()) {
            continue;
        }
        let title = strip_html_tags_inline(h3_block);
        if title.chars().count() < 2 {
            continue;
        }
        // Extract a compact snippet from the next ~900 bytes following `</h3>`.
        let next_end = (h3_end + 900).min(html.len());
        let mut snippet_end = next_end;
        while snippet_end > h3_end && !html.is_char_boundary(snippet_end) {
            snippet_end -= 1;
        }
        let trailing = &html[h3_end..snippet_end];
        let cut = trailing
            .to_ascii_lowercase()
            .find("<h3")
            .unwrap_or(trailing.len());
        let snippet: String = strip_html_tags_inline(&trailing[..cut])
            .chars()
            .take(280)
            .collect();
        rows.push(EngineRow {
            title,
            url,
            snippet,
            source: source_name.to_string(),
            full_content: String::new(),
            published_date: String::new(),
            ..EngineRow::default()
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_exa_mcp_sse_results_and_rate_limit() {
        let body = r#"event: message
data: {"result":{"content":[{"type":"text","text":"Title: Understanding Success Criterion 2.5.8: Target Size (Minimum)\nURL: https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum\nPublished: N/A\nHighlights:\nThe size of the target is at least 24 by 24 CSS pixels.\n---\n"}]}}"#;
        let rows = parse_exa_mcp_body(body, 3).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, "Exa MCP");
        assert_eq!(
            rows[0].url,
            "https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum"
        );
        assert!(rows[0].full_content.contains("24 by 24 CSS pixels"));

        let limited = r#"{"result":{"_meta":{"ai.exa/rateLimited":true}}}"#;
        assert_eq!(parse_exa_mcp_body(limited, 3).unwrap_err(), "rate_limited");
    }

    #[tokio::test]
    async fn exa_mcp_search_parses_sse_rows_from_the_endpoint() {
        let base = spawn_mock_http(|request| {
            assert!(request.starts_with("POST /?tools=web_search_exa "), "{request}");
            let body = r#"event: message
data: {"result":{"content":[{"type":"text","text":"Title: Understanding Success Criterion 2.5.8\nURL: https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum\nPublished: N/A\nHighlights:\nThe size of the target is at least 24 by 24 CSS pixels.\n---\n"}]}}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        config.endpoints.exa_mcp_url = Some(base);
        let runtime = SearchRuntime::new(config).unwrap();
        let rows = runtime
            .search_exa_mcp("WCAG 2.5.8 target size", 3)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, "Exa MCP");
        assert!(rows[0].full_content.contains("24 by 24 CSS pixels"));
    }

    async fn spawn_mock_http(handler: impl Fn(String) -> String + Send + Sync + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let resp = h(req);
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    async fn spawn_delayed_http(
        delay: Duration,
        handler: impl Fn(String) -> String + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        tokio::time::sleep(delay).await;
                        let resp = h(req);
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn failed_engine_becomes_a_probe_and_does_not_hold_the_wave() {
        reset_engine_health();
        let brave = spawn_delayed_http(Duration::from_millis(800), |_| {
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".into()
        })
        .await;
        let searx = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Rust async","url":"https://docs.rs/tokio","content":"Rust async runtime guide"}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;

        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        config.searxng_url = Some(searx);
        config.endpoints.brave_url = Some(brave);
        config.search_deadline_secs = 5;
        let runtime = SearchRuntime::new(config).unwrap();
        let request = SearchRequest {
            query: "rust async runtime".into(),
            engines: vec!["Brave".into(), "SearXNG".into()],
            fetch_pages: false,
            ..SearchRequest::default()
        };

        let first_started = Instant::now();
        let first = runtime.web_search(&request).await;
        let first_elapsed = first_started.elapsed();
        assert!(
            first_elapsed >= Duration::from_millis(500),
            "{first_elapsed:?}"
        );
        assert!(!first.results.is_empty());

        let second_started = Instant::now();
        let second = runtime.web_search(&request).await;
        let second_elapsed = second_started.elapsed();
        assert!(
            second_elapsed < Duration::from_millis(600),
            "probe wave waited {second_elapsed:?}"
        );
        assert!(!second.results.is_empty());
        assert_eq!(
            second.diagnostics.engine_unavailable.get("Brave"),
            Some(&"recovery_pending".to_string())
        );
        reset_engine_health();
    }

    #[tokio::test]
    async fn a_wave_timeout_does_not_demote_the_engine_for_later_queries() {
        reset_engine_health();
        let brave = spawn_delayed_http(Duration::from_millis(1_500), |_| {
            let body = r#"<div data-pos="1"><a href="https://docs.rs/tokio-slow"><div class="search-snippet-title">Rust async runtime</div></a><div class="snippet-content">Rust async runtime guide</div></div>"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
        let searx = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Rust async","url":"https://docs.rs/tokio","content":"Rust async runtime guide"}]}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
        })
        .await;
        let request = SearchRequest {
            query: "rust async runtime".into(),
            engines: vec!["Brave".into(), "SearXNG".into()],
            fetch_pages: false,
            ..SearchRequest::default()
        };

        // The first wave expires while Brave is still in flight.
        let mut short = RuntimeConfig::default();
        short.safety.block_private_addresses = false;
        short.searxng_url = Some(searx.clone());
        short.endpoints.brave_url = Some(brave.clone());
        short.search_deadline_secs = 1;
        let first = SearchRuntime::new(short)
            .unwrap()
            .web_search(&request)
            .await;
        assert!(!first.results.is_empty());
        assert_eq!(
            first.diagnostics.engine_unavailable.get("Brave"),
            Some(&"wave_deadline".to_string()),
            "a wave cutoff is not an engine failure"
        );

        // A later query with enough room must still wait for the engine and
        // receive its rows; the timeout above is not a two-minute demotion.
        let mut long = RuntimeConfig::default();
        long.safety.block_private_addresses = false;
        long.searxng_url = Some(searx);
        long.endpoints.brave_url = Some(brave);
        long.search_deadline_secs = 3;
        let started = Instant::now();
        let second = SearchRuntime::new(long).unwrap().web_search(&request).await;
        assert!(started.elapsed() >= Duration::from_millis(1_200));
        assert!(
            second
                .diagnostics
                .engine_ok
                .iter()
                .any(|engine| engine == "Brave"),
            "slow engine did not run on the later query: {:?}",
            second.diagnostics
        );
        reset_engine_health();
    }

    #[tokio::test]
    async fn raw_fetch_deadline_covers_a_stalled_managed_route() {
        struct PendingRoute;
        impl SearchHttpTransport for PendingRoute {
            fn send(
                &self,
                _request: reqwest::Request,
            ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>> {
                Box::pin(std::future::pending())
            }
        }

        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        let runtime = SearchRuntime::with_transport(config, Arc::new(PendingRoute)).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.fetch_raw(
                Method::GET,
                "https://publisher.example/article",
                &[],
                &[],
                None,
                Some(Duration::from_millis(30)),
                true,
            ),
        )
        .await
        .expect("a pending route must honor the existing HTTP budget");
        assert!(matches!(result, Err((reason, _)) if reason == "timeout"));
    }

    #[tokio::test]
    async fn scoped_ddg_query_does_not_fall_back_to_topic_answers() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let server = spawn_mock_http(move |req| {
            if req.contains("rate-limit") {
                return "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n".into();
            }
            if req.starts_with("GET /instant?") {
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let body = "Empty";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        config.endpoints.ddg_html_url = Some(format!("{server}/search"));
        config.endpoints.ddg_api_url = Some(format!("{server}/instant"));
        let runtime = SearchRuntime::new(config).unwrap();
        assert!(runtime
            .search_ddg("observatory opening site:publisher.example", 6, "")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        let refused = runtime
            .search_ddg("rate-limit site:publisher.example", 6, "")
            .await;
        assert_eq!(refused.unwrap_err(), "rate_limited");
        let _ = runtime.search_ddg("observatory opening", 6, "").await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn can_complete_a_metadata_read_when_the_remaining_body_fails() {
        let head = "<html><head><title>Public record</title></HeAd>";
        let server = spawn_mock_http(move |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{head}",
                head.len() * 2
            )
        })
        .await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        let runtime = SearchRuntime::new(config).unwrap();
        let metadata = runtime
            .fetch_raw_body(
                Method::GET,
                &server,
                &[],
                &[],
                None,
                None,
                false,
                Some(b"</head>"),
            )
            .await
            .unwrap();
        assert_eq!(metadata.body, head.as_bytes());
        assert!(runtime
            .fetch_raw(Method::GET, &server, &[], &[], None, None, false)
            .await
            .is_err());
        assert_eq!(body_prefix_end(b"a</HeAd>body", 4, b"</head>"), Some(8));
    }

    #[tokio::test]
    async fn exact_official_record_finishes_before_unresponsive_general_engines() {
        struct JournalFixture {
            client: Client,
            endpoint: String,
        }

        impl SearchHttpTransport for JournalFixture {
            fn send(
                &self,
                request: reqwest::Request,
            ) -> BoxFuture<'_, Result<reqwest::Response, (String, String)>> {
                Box::pin(async move {
                    let path =
                        match request.url().host_str() {
                            Some("eur-lex.europa.eu") => "/eur-lex",
                            Some("publications.europa.eu") => {
                                if request.url().query_pairs().any(|(key, value)| {
                                    key == "query" && value.contains("?type ?item")
                                }) {
                                    "/editions"
                                } else {
                                    "/identities"
                                }
                            }
                            _ => return std::future::pending().await,
                        };
                    self.client
                        .get(format!("{}{path}", self.endpoint))
                        .send()
                        .await
                        .map_err(|err| ("fixture_error".into(), err.to_string()))
                })
            }
        }

        let html_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let html_calls = html_requests.clone();
        let endpoint = spawn_mock_http(move |request| {
            if request.starts_with("GET /eur-lex ") {
                html_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".into();
            }
            let body = if request.starts_with("GET /editions ") {
                r#"{"results":{"bindings":[{
                    "type":{"value":"xhtml"},
                    "item":{"value":"http://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"}
                }]}}"#
            } else {
                r#"{"results":{"bindings":[{
                    "work":{"value":"http://publications.europa.eu/resource/cellar/record"},
                    "eli":{"value":"http://publications.europa.eu/resource/eli/reg/2024/1689/oj"}
                }]}}"#
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        let runtime = SearchRuntime::with_transport(
            config,
            Arc::new(JournalFixture {
                client: {
                    let _ = rustls::crypto::ring::default_provider().install_default();
                    Client::builder().no_proxy().build().unwrap()
                },
                endpoint,
            }),
        )
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.web_search(&SearchRequest {
                query: "site:eur-lex.europa.eu 2024/1689 Article 113".into(),
                fetch_pages: false,
                ..Default::default()
            }),
        )
        .await
        .expect("exact record should settle without waiting for other engines");
        assert_eq!(result.results.len(), 1);
        assert_eq!(
            result.results[0].url,
            "https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng"
        );
        assert!(result
            .formatted
            .contains("https://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"));
        assert_eq!(html_requests.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn fetch_enforces_ssrf_and_extracts_html_and_redirects() {
        let base = spawn_mock_http(|req| {
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/redirect" {
                "HTTP/1.1 302 Found\r\nLocation: /article\r\nContent-Length: 0\r\n\r\n".into()
            } else if path == "/article" {
                let body = "<html><head><title>Async Rust</title><meta property=\"article:published_time\" content=\"2025-05-01\"></head><body><main><h1>Async Rust</h1><p>Tokio and reqwest provide a fast, memory-safe asynchronous HTTP runtime in pure Rust.</p></main></body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
            }
        })
        .await;

        // 1. Default safety policy blocks loopback (SSRF guard)
        let strict_rt = SearchRuntime::new(RuntimeConfig::default()).unwrap();
        let blocked = strict_rt
            .fetch_page(&format!("{base}/article"), &FetchOptions::default())
            .await;
        assert!(!blocked.ok);
        assert_eq!(blocked.reason, "ssrf_blocked");

        // 2. With private addresses allowed for local test server, follows redirect & extracts Markdown
        let mut cfg = RuntimeConfig::default();
        cfg.safety.block_private_addresses = false;
        let rt = SearchRuntime::new(cfg).unwrap();
        let res = rt
            .fetch_page(&format!("{base}/redirect"), &FetchOptions::default())
            .await;
        assert!(res.ok, "fetch failed: {:?}", res);
        assert_eq!(res.title, "Async Rust");
        assert_eq!(res.publish_date, "2025-05-01");
        assert!(res.final_url.ends_with("/article"));
        assert!(res
            .content
            .as_deref()
            .unwrap()
            .contains("memory-safe asynchronous HTTP runtime"));

        // 3. Second fetch hits TTL cache
        let cached = rt
            .fetch_page(&format!("{base}/redirect"), &FetchOptions::default())
            .await;
        assert!(cached.ok && cached.cached);
    }

    #[tokio::test]
    async fn keyless_wikipedia_engine_returns_shared_rows() {
        reset_engine_health();
        let base = spawn_mock_http(|req| {
            let line = req.lines().next().unwrap_or("");
            if line.contains("list=search") {
                let body = r#"{"query":{"search":[{"title":"Rust (programming language)","snippet":"Rust is a general-purpose programming language"}]}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"query":{"pages":{"1":{"extract":"Rust is a general-purpose programming language."}}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        })
        .await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        config.endpoints.wikipedia_base_url = Some(base);
        config.search_deadline_secs = 5;
        let runtime = SearchRuntime::new(config).unwrap();
        let result = runtime
            .web_search(&SearchRequest {
                query: "Rust programming language".into(),
                engines: vec!["Wikipedia".into()],
                fetch_pages: false,
                ..SearchRequest::default()
            })
            .await;
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].source, "Wikipedia");
        assert!(result.results[0].url.contains("wikipedia.org/wiki/Rust"));
        assert!(result.results[0].snippet.contains("general-purpose"));
        reset_engine_health();
    }

    #[tokio::test]
    async fn search_runtime_dispatches_mock_engines_and_verticals() {
        let base = spawn_mock_http(|req| {
            let line = req.lines().next().unwrap_or("");
            if line.contains("/search?") {
                let body = r#"{"results":[{"title":"Tokio Async","content":"Rust async runtime guide","url":"https://tokio.rs/guide","engines":["duckduckgo"]}],"unresponsive_engines":[["bing","timeout"]]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else if line.contains("/esearch.fcgi") {
                let body = r#"{"esearchresult":{"idlist":["12345678"]}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else if line.contains("/esummary.fcgi") {
                let body = r#"{"result":{"12345678":{"title":"CRISPR Advances","pubdate":"2025 Jan","fulljournalname":"Nature"}}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
            }
        })
        .await;

        let mut cfg = RuntimeConfig::default();
        cfg.safety.block_private_addresses = false;
        cfg.searxng_url = Some(base.clone());
        cfg.endpoints.pubmed_base_url = Some(base.clone());
        let rt = SearchRuntime::new(cfg).unwrap();

        let search_resp = rt
            .web_search(&SearchRequest {
                query: "tokio async runtime".into(),
                max_results: 3,
                fetch_pages: false,
                engines: vec!["SearXNG".into()],
                ..Default::default()
            })
            .await;
        assert_eq!(search_resp.results.len(), 1);
        assert_eq!(search_resp.results[0].url, "https://tokio.rs/guide");
        assert!(search_resp.formatted.contains("[1] Tokio Async"));
        assert_eq!(
            search_resp.diagnostics.engine_warnings["SearXNG"],
            ["upstream_unavailable"]
        );
        assert!(search_resp.formatted.contains("Partial engine coverage"));

        let pubmed = rt
            .fetch_vertical("pubmed", "CRISPR", &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pubmed.source, "PubMed");
        assert!(pubmed.content.contains("CRISPR Advances"));
    }

    #[tokio::test]
    async fn keeps_completed_evidence_when_an_engine_misses_the_search_deadline() {
        let fast = spawn_mock_http(|_| {
            let body = r#"{"results":[{"title":"Regional grid storage","content":"Regional grid storage capacity data","url":"https://grid.example/storage"}]}"#;
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        })
        .await;
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}/search", silent.local_addr().unwrap());
        let silent_engine = tokio::spawn(async move {
            let (mut socket, _) = silent.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            // Holding the connection open without headers leaves the client
            // waiting for its much longer per-request timeout.
            std::future::pending::<()>().await;
        });
        let mut config = RuntimeConfig {
            search_deadline_secs: 5,
            searxng_url: Some(fast),
            ..RuntimeConfig::default()
        };
        config.safety.block_private_addresses = false;
        config.endpoints.brave_url = Some(silent_url);
        let rt = SearchRuntime::new(config).unwrap();
        let search = SearchRequest {
            query: "regional grid storage".into(),
            engines: vec!["Brave".into(), "SearXNG".into()],
            fetch_pages: false,
            ..Default::default()
        };
        let result = tokio::time::timeout(Duration::from_secs(10), rt.web_search(&search)).await;
        silent_engine.abort();
        let result = result.expect("search exceeded its five-second deadline");
        assert_eq!(result.results[0].url, "https://grid.example/storage");
        assert_eq!(result.diagnostics.engine_ok, ["SearXNG"]);
        assert_eq!(
            result.diagnostics.engine_unavailable.get("Brave"),
            Some(&"wave_deadline".to_string())
        );
        assert!(!result.diagnostics.engine_error_facts.contains_key("Brave"));
        assert!(result.formatted.contains("PARTIAL"));
    }

    #[tokio::test]
    async fn mwmbl_keeps_source_constraints_and_discloses_unsupported_freshness() {
        let server = spawn_mock_http(|request| {
            assert!(request.starts_with("GET /search?q=urban+water+quality+site%3Autility.example "), "{request}");
            let body = r#"{"query":"urban water quality site:utility.example","number_of_results":2,"results":[{"url":"https://utility.example/report","title":"Urban water quality","content":"Urban water quality measurements","engine":"mwmbl"},{"url":"https://elsewhere.example/report","title":"Urban water quality","content":"Urban water quality measurements","engine":"mwmbl"}]}"#;
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
        let mut config = RuntimeConfig::default();
        config.safety.block_private_addresses = false;
        config.endpoints.mwmbl_url = Some(format!("{server}/search"));
        let runtime = SearchRuntime::new(config).unwrap();
        let result = runtime
            .web_search(&SearchRequest {
                query: "urban water quality site:utility.example".into(),
                freshness: "week".into(),
                engines: vec!["Mwmbl".into()],
                fetch_pages: false,
                ..SearchRequest::default()
            })
            .await;
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].source, "Mwmbl");
        assert_eq!(result.results[0].url, "https://utility.example/report");
        assert_eq!(result.diagnostics.constraint_rejected, 1);
        assert_eq!(
            result.diagnostics.engine_warnings["Mwmbl"],
            ["freshness_unsupported"]
        );
    }

    #[test]
    fn parses_cjk_serp_html_for_sogou_and_baidu() {
        let html = r#"<html><body>
            <div class="result"><h3><a href="https://example.cn/rust-guide">Rust 异步编程实战</a></h3>
            <p>深入探讨 Tokio 与无锁并发架构设计。</p></div>
            <div class="result"><h3><a href="https://www.baidu.com/help/privacy">帮助</a></h3></div>
            <div class="result"><h3><a href="https://example.cn/mihomo">Mihomo 分流规则指南</a></h3>
            <p>基于 loopback controller 的自动节点切换。</p></div>
        </body></html>"#;
        let rows = parse_generic_cjk_serp_html(html, 5, "Baidu", "baidu.com");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Rust 异步编程实战");
        assert_eq!(rows[0].url, "https://example.cn/rust-guide");
        assert!(rows[0].snippet.contains("Tokio"));
        assert_eq!(rows[1].source, "Baidu");
    }
}
