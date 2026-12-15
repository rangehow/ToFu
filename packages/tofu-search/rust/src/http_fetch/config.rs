use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;

use crate::formatting::SearchDiagnostics;
use crate::fusion::SearchCandidate;
use crate::readability::ContentQuality;
use crate::safety::SafetyPolicy;

pub const DEFAULT_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
pub const DEFAULT_API_UA: &str = "TofuSearch/0.12 (+https://github.com/tofu-search)";

pub(super) const MAX_REDIRECTS: usize = 10;
pub(super) const DEFAULT_CACHE_TTL_SECS: u64 = 600;
pub(super) const DEFAULT_CACHE_MAX_ENTRIES: usize = 200;
pub(super) const YAHOO_JAPAN_SEARCH_URL: &str = "https://search.yahoo.co.jp/search";
/// An engine that failed within this window runs as a probe: it is still
/// tried, but other engines do not wait for it once something has answered.
pub(super) const ENGINE_PROBE_COOLDOWN: Duration = Duration::from_secs(120);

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
pub(super) struct CacheEntry {
    pub(super) inserted: Instant,
    pub(super) result: FetchPageResult,
}

#[derive(Default)]
pub(super) struct FetchCache {
    pub(super) entries: HashMap<String, CacheEntry>,
    pub(super) hits: u64,
    pub(super) misses: u64,
}

impl FetchCache {
    pub(super) fn get(&mut self, key: &str) -> Option<FetchPageResult> {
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

    pub(super) fn insert(&mut self, key: String, result: FetchPageResult) {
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

    pub(super) fn stats(&self) -> (usize, u64, u64) {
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
