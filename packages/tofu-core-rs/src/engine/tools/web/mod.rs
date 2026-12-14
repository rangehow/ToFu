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

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
pub use tofu_resource_fabric::network::public_page::is_forbidden_ip;

use super::browser::BrowserPageReader;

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
pub(super) const WEB_SEARCH_TOOL_BUDGET: Duration = Duration::from_millis(9_500);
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

mod extract;
mod fetch_tool;
mod http_fetch;
mod http_wire;
mod search_tool;
#[cfg(test)]
mod tests_archive_and_recovery;
#[cfg(test)]
mod tests_search_and_extract;

pub use extract::extract_html_fallback;
pub(super) use extract::{readable_page, truncate_chars};
pub use fetch_tool::tool_web_fetch;
pub(super) use fetch_tool::web_read_result;
pub(super) use http_fetch::download_to;
pub use http_fetch::http_fetch;
pub use http_wire::{HttpFetchError, HttpResponse};
pub use search_tool::tool_web_search;
