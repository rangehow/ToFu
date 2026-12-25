//! Async Rust HTTP fetcher, search provider adapters, vertical fetchers,
//! citation verifier, and end-to-end multi-engine `SearchRuntime`.
//!
//! Built on `tokio` + `reqwest` (rustls, HTTP/2, gzip/deflate/brotli) with
//! per-hop URL blocklist & SSRF enforcement, streaming byte budgets, TTL caching,
//! domain circuit breaking, and pure-Rust readability extraction.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Proxy};

use crate::safety::DomainCircuitBreaker;
use config::FetchCache;

#[derive(Debug)]
pub(super) struct SsrfBlockedError(pub(super) String);

impl std::fmt::Display for SsrfBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SsrfBlockedError {}

/// Connect-time validating DNS resolver installed on `SearchRuntime`'s `reqwest::Client`.
///
/// Validates EVERY resolved `SocketAddr` via `crate::safety::ip_is_blocked` at the exact
/// moment `reqwest`/`hyper` opens a connection, eliminating DNS-rebinding TOCTOU races
/// between preflight checks and TCP connect.
pub(super) struct SsrfValidatingResolver {
    allow_private_hosts: Vec<String>,
    proxy_host: Option<String>,
    inner: Option<Arc<dyn Resolve>>,
}

impl SsrfValidatingResolver {
    pub(super) fn new(allow_private_hosts: Vec<String>, proxy_host: Option<String>) -> Self {
        Self {
            allow_private_hosts,
            proxy_host,
            inner: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_inner(
        allow_private_hosts: Vec<String>,
        proxy_host: Option<String>,
        inner: Arc<dyn Resolve>,
    ) -> Self {
        Self {
            allow_private_hosts,
            proxy_host,
            inner: Some(inner),
        }
    }
}

impl Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private_hosts = self.allow_private_hosts.clone();
        let proxy_host = self.proxy_host.clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            let host = name.as_str().trim().trim_matches(['[', ']']).to_string();
            let host_nodot = host.trim_end_matches('.');
            if host_nodot.is_empty() {
                return Err(Box::new(SsrfBlockedError(
                    "Blocked by SSRF guard: empty hostname".into(),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let is_configured_proxy = proxy_host
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(host_nodot));

            let addrs: Vec<SocketAddr> = if let Some(resolver) = inner {
                resolver.resolve(name).await?.collect()
            } else {
                tokio::net::lookup_host((host_nodot, 0u16))
                    .await
                    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                    .collect()
            };

            if is_configured_proxy {
                return Ok(Box::new(addrs.into_iter()) as Addrs);
            }

            if addrs.is_empty() {
                return Err(Box::new(SsrfBlockedError(format!(
                    "Blocked by SSRF guard: DNS returned no addresses for '{host}'"
                )))
                    as Box<dyn std::error::Error + Send + Sync>);
            }

            let is_literal_ip = host_nodot.parse::<IpAddr>().is_ok();
            let allowlisted = !is_literal_ip
                && crate::safety::host_is_allowlisted(host_nodot, &allow_private_hosts);

            if !allowlisted {
                for addr in &addrs {
                    if crate::safety::ip_is_blocked(addr.ip()) {
                        return Err(Box::new(SsrfBlockedError(format!(
                            "Blocked by SSRF guard: host '{host}' resolved to private / loopback / reserved address"
                        ))) as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            }

            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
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
        Self::build(config, None, None)
    }

    pub fn with_transport(
        config: RuntimeConfig,
        transport: Arc<dyn SearchHttpTransport>,
    ) -> Result<Self, String> {
        Self::build(config, Some(transport), None)
    }

    #[cfg(test)]
    pub(super) fn with_dns_resolver(
        config: RuntimeConfig,
        inner_resolver: Arc<dyn Resolve>,
    ) -> Result<Self, String> {
        Self::build(config, None, Some(inner_resolver))
    }

    fn build(
        config: RuntimeConfig,
        transport: Option<Arc<dyn SearchHttpTransport>>,
        inner_resolver: Option<Arc<dyn Resolve>>,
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

        let mut proxy_host: Option<String> = None;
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
            proxy_host = reqwest::Url::parse(&upgraded).ok().and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_matches(['[', ']']).trim_end_matches('.').to_owned())
            });
            builder = builder.proxy(proxy);
        }

        if config.safety.block_private_addresses {
            let resolver = match inner_resolver {
                Some(inner) => SsrfValidatingResolver {
                    allow_private_hosts: config.safety.allow_private_hosts.clone(),
                    proxy_host,
                    inner: Some(inner),
                },
                None => SsrfValidatingResolver::new(
                    config.safety.allow_private_hosts.clone(),
                    proxy_host,
                ),
            };
            builder = builder.dns_resolver(Arc::new(resolver));
        } else if let Some(inner) = inner_resolver {
            builder = builder.dns_resolver(inner);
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
