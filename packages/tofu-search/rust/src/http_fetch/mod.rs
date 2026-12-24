//! Async Rust HTTP fetcher, search provider adapters, vertical fetchers,
//! citation verifier, and end-to-end multi-engine `SearchRuntime`.
//!
//! Built on `tokio` + `reqwest` (rustls, HTTP/2, gzip/deflate/brotli) with
//! per-hop URL blocklist & SSRF enforcement, streaming byte budgets, TTL caching,
//! domain circuit breaking, and pure-Rust readability extraction.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Proxy};

use crate::safety::DomainCircuitBreaker;
use config::FetchCache;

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
            let proxy = Proxy::all(&upgraded)
                .map_err(|e| format!("invalid proxy URL: {}", e.without_url()))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|e| format!("failed to build reqwest client: {}", e.without_url()))?;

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

mod citations_verify;
mod config;
mod engine_adapters;
mod engine_parsers;
mod orchestrator;
mod page_fetch;
#[cfg(test)]
mod tests;
mod verticals;

pub use config::{
    EndpointOverrides, FetchOptions, FetchPageResult, RawHttpResponse, RuntimeConfig,
    SearchHttpTransport, SearchRequest, SearchResponse, DEFAULT_API_UA, DEFAULT_BROWSER_UA,
};

#[cfg(test)]
mod proxy_error_redaction_tests {
    use super::*;

    #[test]
    fn invalid_proxy_error_omits_url_credentials() {
        for bad in [
            "http://proxyuser:PROXYSECRET@[::1:8080",
            "http://proxyuser:PROXYSECRET@proxy.example:99999",
            "socks5://proxyuser:PROXYSECRET@proxy.example:99999",
        ] {
            let cfg = RuntimeConfig {
                proxy_url: Some(bad.to_owned()),
                ..RuntimeConfig::default()
            };
            let err = match SearchRuntime::new(cfg) {
                Ok(_) => panic!("expected invalid proxy error for {bad}"),
                Err(err) => err,
            };
            assert!(
                !err.contains("PROXYSECRET") && !err.contains("proxyuser"),
                "error leaked proxy credentials for {bad}: {err}"
            );
        }
    }
}
