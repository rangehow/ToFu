//! Constructs eligible routes from the Settings owner's current configuration.
//! Probe admission and transport consume these specifications separately.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;

use serde_json::Value;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use url::Url;

use crate::json_store::read_regular_nofollow_bounded;

use super::{host_matches_bypass, inject_proxy_credential, is_subscription_host, is_valid_pool_id};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteScope {
    Global,
    /// Explicitly scoped model and token requests use an applicable configured
    /// proxy when present. Host-inferred legacy requests remain adaptive.
    Subscription,
}

#[derive(Clone, Copy, Default)]
pub enum RequestRoute<'a> {
    #[default]
    Managed,
    Direct,
    Proxy(&'a str),
}

/// A failed policy read must remain distinguishable from an approved direct route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutePolicyError {
    SettingsUnavailable,
    InvalidSettings,
    InvalidDestination,
    InvalidProxy,
    CredentialUnavailable,
}

/// Concrete route identity and connect parameters for the transport.
/// The URL can contain proxy credentials and is deliberately omitted from Debug.
pub struct RouteSpec {
    pub id: String,
    pub priority: usize,
    pub pool_id: Option<String>,
    proxy_url: Option<Url>,
}

impl RouteSpec {
    pub fn proxy_url(&self) -> Option<&Url> {
        self.proxy_url.as_ref()
    }

    fn direct() -> Self {
        Self {
            id: "direct".into(),
            priority: 0,
            pool_id: None,
            proxy_url: None,
        }
    }
}

/// Original process values, before the Settings override. This is a snapshot
/// so a plan never combines incompatible settings and environment decisions.
#[derive(Clone, Default)]
pub struct ProxyEnvironment {
    http: Option<String>,
    https: Option<String>,
    all: Option<String>,
    no_proxy: Option<String>,
    bypass_domains: Option<String>,
}

impl ProxyEnvironment {
    pub fn capture() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Self {
        let cgi = lookup("REQUEST_METHOD").is_some();
        let mut read = |lower: &str, upper: Option<&str>| {
            lookup(lower)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| upper.and_then(&mut lookup))
                .filter(|s| !s.trim().is_empty())
        };
        Self {
            // CGI request headers must never become an outbound HTTP proxy.
            http: read("http_proxy", (!cgi).then_some("HTTP_PROXY")),
            https: read("https_proxy", Some("HTTPS_PROXY")),
            all: read("all_proxy", Some("ALL_PROXY")),
            no_proxy: read("no_proxy", Some("NO_PROXY")),
            bypass_domains: lookup("PROXY_BYPASS_DOMAINS"),
        }
    }

    /// Resolve the single ambient proxy URL for `destination`, respecting
    /// loopback isolation, `NO_PROXY`, and `PROXY_BYPASS_DOMAINS`.
    ///
    /// Returns `Ok(None)` when `destination` should connect directly.
    pub fn resolve_proxy(&self, destination: &Url) -> Result<Option<Url>, RoutePolicyError> {
        let scheme = match destination.scheme() {
            "https" | "wss" | "ssh" => "https",
            "http" | "ws" => "http",
            _ => return Err(RoutePolicyError::InvalidDestination),
        };
        let host = normalize_host(
            destination
                .host_str()
                .ok_or(RoutePolicyError::InvalidDestination)?,
        );
        if is_local(&host) {
            return Ok(None);
        }
        let port = destination.port_or_known_default();
        if self
            .no_proxy
            .as_ref()
            .is_some_and(|rules| matches_no_proxy(&host, port, rules))
        {
            return Ok(None);
        }
        if self.bypass_domains.as_ref().is_some_and(|raw| {
            let list: Vec<Value> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()))
                .collect();
            !list.is_empty() && host_matches_bypass(&host, &Value::Array(list))
        }) {
            return Ok(None);
        }
        let raw_proxy = if scheme == "http" {
            self.http.as_ref()
        } else {
            self.https.as_ref()
        }
        .or(self.all.as_ref());
        match raw_proxy {
            Some(proxy) => Ok(Some(parse_proxy(proxy)?)),
            None => Ok(None),
        }
    }
}

struct PoolEntry {
    id: String,
    scope: RouteScope,
    url: Url,
    credential: Option<String>,
}

pub struct NetworkRoutePolicy {
    environment: ProxyEnvironment,
    pool: Vec<PoolEntry>,
    bypass: Value,
    registered: HashSet<String>,
    http: Option<String>,
    https: Option<String>,
    topology_generation: u64,
}

impl NetworkRoutePolicy {
    /// Load the same atomic server_config.json rendered by the Settings route.
    /// A real empty settings object represents default policy. Missing or
    /// unreadable bytes are an error, never an implicit default policy.
    pub fn load(
        config_dir: &Path,
        environment: ProxyEnvironment,
        registered_direct_hosts: impl IntoIterator<Item = String>,
        topology_generation: u64,
    ) -> Result<Self, RoutePolicyError> {
        let settings = read_settings(config_dir)?;
        Self::from_settings(
            &settings,
            environment,
            registered_direct_hosts,
            topology_generation,
        )
    }

    pub(super) fn from_settings(
        settings: &Value,
        environment: ProxyEnvironment,
        registered_direct_hosts: impl IntoIterator<Item = String>,
        topology_generation: u64,
    ) -> Result<Self, RoutePolicyError> {
        let settings = settings
            .as_object()
            .ok_or(RoutePolicyError::InvalidSettings)?;

        let mut pool = Vec::new();
        let mut ids = HashSet::new();
        if let Some(raw_pool) = settings.get("proxy_pool") {
            for entry in raw_pool
                .as_array()
                .ok_or(RoutePolicyError::InvalidSettings)?
            {
                match entry.get("enabled") {
                    Some(Value::Bool(false)) => continue,
                    None | Some(Value::Bool(true)) => (),
                    _ => return Err(RoutePolicyError::InvalidSettings),
                }
                let id = entry["id"]
                    .as_str()
                    .filter(|id| is_valid_pool_id(id) && ids.insert(*id))
                    .ok_or(RoutePolicyError::InvalidSettings)?;
                let scope = match text(entry.get("scope"))? {
                    None | Some("subscription") => RouteScope::Subscription,
                    Some("global") => RouteScope::Global,
                    _ => return Err(RoutePolicyError::InvalidSettings),
                };
                let mut url =
                    parse_proxy(text(entry.get("url"))?.ok_or(RoutePolicyError::InvalidProxy)?)?;
                if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return Err(RoutePolicyError::InvalidProxy);
                }
                // Upgrade `socks5://` to `socks5h://` so DNS resolves on the
                // proxy side rather than leaking locally.
                if url.scheme() == "socks5" {
                    let upgraded = url.as_str().replacen("socks5://", "socks5h://", 1);
                    if let Ok(parsed_h) = Url::parse(&upgraded) {
                        url = parsed_h;
                    }
                }
                pool.push(PoolEntry {
                    id: id.into(),
                    scope,
                    url,
                    credential: text(entry.get("credential_vault"))?.map(str::to_owned),
                });
            }
        }
        let mut bypass = match settings.get("proxy_bypass_domains") {
            None => Vec::new(),
            Some(Value::Array(rules)) if rules.iter().all(Value::is_string) => rules.clone(),
            _ => return Err(RoutePolicyError::InvalidSettings),
        };
        bypass.extend(
            environment
                .bypass_domains
                .iter()
                .flat_map(|domains| domains.split(','))
                .map(|domain| Value::from(domain.trim())),
        );
        let legacy = settings
            .get("proxy_config")
            .filter(|value| !value.is_null())
            .map(|value| value.as_object().ok_or(RoutePolicyError::InvalidSettings))
            .transpose()?;
        let configured =
            |key| text(legacy.and_then(|config| config.get(key))).map(|url| url.map(str::to_owned));
        Ok(Self {
            pool,
            bypass: Value::Array(bypass),
            registered: registered_direct_hosts
                .into_iter()
                .map(|host| normalize_host(&host))
                .collect(),
            http: configured("http_proxy")?,
            https: configured("https_proxy")?,
            environment,
            topology_generation,
        })
    }

    /// The legacy route order feeds the existing origin health ranker.
    /// Secret resolution is owned by the vault binding of the calling process.
    pub fn specs(
        &self,
        destination: &Url,
        scope: Option<RouteScope>,
        request: RequestRoute<'_>,
        mut credential: impl FnMut(&str) -> Option<String>,
    ) -> Result<Vec<RouteSpec>, RoutePolicyError> {
        let scheme = match destination.scheme() {
            "https" | "wss" | "ssh" => "https",
            "http" | "ws" => "http",
            _ => return Err(RoutePolicyError::InvalidDestination),
        };
        let host = normalize_host(
            destination
                .host_str()
                .ok_or(RoutePolicyError::InvalidDestination)?,
        );
        match request {
            RequestRoute::Direct => return Ok(vec![RouteSpec::direct()]),
            RequestRoute::Proxy(proxy) => {
                return Ok(vec![RouteSpec {
                    id: "explicit".into(),
                    priority: 0,
                    pool_id: None,
                    proxy_url: Some(parse_proxy(proxy)?),
                }]);
            }
            RequestRoute::Managed => (),
        }
        let direct = RouteSpec::direct();
        if is_local(&host)
            || self.registered.contains(&host)
            || host_matches_bypass(&host, &self.bypass)
            || self.environment.no_proxy.as_ref().is_some_and(|rules| {
                matches_no_proxy(&host, destination.port_or_known_default(), rules)
            })
        {
            return Ok(vec![direct]);
        }

        let subscription = scope.map_or_else(
            || is_subscription_host(&host),
            |scope| scope == RouteScope::Subscription,
        );
        let allowed_scopes = if subscription {
            &[RouteScope::Subscription, RouteScope::Global][..]
        } else {
            &[RouteScope::Global][..]
        };
        // Constrain the eligible set *before* health admission. An earlier
        // direct probe, even for this same origin, cannot override a model's
        // proxy policy. No proxy configured still means direct.
        let mut routes = if scope == Some(RouteScope::Subscription) {
            Vec::new()
        } else {
            vec![direct]
        };
        let mut seen = HashSet::new();
        let mut credential_missing = false;
        for scope in allowed_scopes {
            for entry in self.pool.iter().filter(|entry| entry.scope == *scope) {
                let proxy = if let Some(name) = entry.credential.as_deref() {
                    let Some(resolved) = credential(name)
                        .and_then(|secret| inject_proxy_credential(entry.url.as_str(), &secret))
                    else {
                        credential_missing = true;
                        continue;
                    };
                    parse_proxy(&resolved)?
                } else {
                    entry.url.clone()
                };
                if seen.insert(proxy.clone()) {
                    routes.push(RouteSpec {
                        id: format!("pool:{}:g{}", entry.id, self.topology_generation),
                        priority: routes.len(),
                        pool_id: Some(entry.id.clone()),
                        proxy_url: Some(proxy),
                    });
                }
            }
        }

        let effective = if scheme == "http" {
            self.http.as_ref().or(self.environment.http.as_ref())
        } else {
            self.https.as_ref().or(self.environment.https.as_ref())
        };
        if let Some(effective) = effective.or(self.environment.all.as_ref()) {
            let proxy = parse_proxy(effective)?;
            if seen.insert(proxy.clone()) {
                routes.push(RouteSpec {
                    id: format!("env:g{}", self.topology_generation),
                    priority: routes.len(),
                    pool_id: None,
                    proxy_url: Some(proxy),
                });
            }
        }
        if credential_missing && seen.is_empty() {
            return Err(RoutePolicyError::CredentialUnavailable);
        }
        if routes.is_empty() {
            routes.push(RouteSpec::direct());
        }
        Ok(routes)
    }
}

pub(super) fn read_settings(config_dir: &Path) -> Result<Value, RoutePolicyError> {
    let bytes =
        read_regular_nofollow_bounded(&config_dir.join("server_config.json"), MAX_FRAME_BODY_BYTES)
            .map_err(|_| RoutePolicyError::SettingsUnavailable)?;
    serde_json::from_slice(&bytes).map_err(|_| RoutePolicyError::InvalidSettings)
}

fn text(value: Option<&Value>) -> Result<Option<&str>, RoutePolicyError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim()).filter(|value| !value.is_empty())),
        _ => Err(RoutePolicyError::InvalidSettings),
    }
}

fn parse_proxy(raw: &str) -> Result<Url, RoutePolicyError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(RoutePolicyError::InvalidProxy);
    }
    let url = if raw.contains("://") {
        Url::parse(raw)
    } else {
        Url::parse(&format!("http://{raw}"))
    }
    .map_err(|_| RoutePolicyError::InvalidProxy)?;
    if !matches!(
        url.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) || url.host_str().is_none()
    {
        return Err(RoutePolicyError::InvalidProxy);
    }
    Ok(url)
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_matches(&['[', ']'][..])
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_local(host: &str) -> bool {
    host == "localhost"
        || host == "0.0.0.0"
        || host.parse::<IpAddr>().is_ok_and(|ip| {
            tofu_contracts::net::is_loopback_or_mapped(ip)
                || match ip {
                    IpAddr::V4(v4) => v4.is_link_local(),
                    IpAddr::V6(v6) => v6.is_unicast_link_local(),
                }
        })
}

fn matches_no_proxy(host: &str, port: Option<u16>, rules: &str) -> bool {
    rules
        .split(',')
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
        .any(|rule| {
            if rule == "*" {
                return true;
            }
            if let Some((network, prefix)) = rule.split_once('/') {
                return matches_network(host, network, prefix);
            }
            let (name, rule_port) = split_bypass_host_port(rule);
            if rule_port.is_some() && rule_port != port {
                return false;
            }
            let name = normalize_host(name.trim_start_matches('.'));
            host == name
                || (host.parse::<IpAddr>().is_err()
                    && host
                        .strip_suffix(&name)
                        .is_some_and(|prefix| prefix.ends_with('.')))
        })
}

fn split_bypass_host_port(rule: &str) -> (&str, Option<u16>) {
    if rule.matches(':').count() != 1 && !rule.contains("]:") {
        return (rule, None);
    }
    match rule.rsplit_once(':') {
        Some((host, port)) => match port.parse() {
            Ok(port) => (host, Some(port)),
            Err(_) => (rule, None),
        },
        None => (rule, None),
    }
}

fn matches_network(host: &str, network: &str, prefix: &str) -> bool {
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };
    match (host.parse::<IpAddr>(), network.parse::<IpAddr>()) {
        (Ok(IpAddr::V4(ip)), Ok(IpAddr::V4(network))) if prefix <= 32 => {
            prefix == 0 || (u32::from(ip) >> (32 - prefix)) == (u32::from(network) >> (32 - prefix))
        }
        (Ok(IpAddr::V6(ip)), Ok(IpAddr::V6(network))) if prefix <= 128 => {
            prefix == 0
                || (u128::from(ip) >> (128 - prefix)) == (u128::from(network) >> (128 - prefix))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_local_and_resolve_proxy_handle_ipv4_mapped_loopback() {
        for local in [
            "localhost",
            "0.0.0.0",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:7f00:1",
            "169.254.1.1",
            "fe80::1",
        ] {
            assert!(is_local(local), "expected local: {local}");
        }
        for remote in ["::ffff:1.1.1.1", "::ffff:10.0.0.1", "::127.0.0.1"] {
            assert!(!is_local(remote), "expected non-local: {remote}");
        }

        let env = ProxyEnvironment {
            http: Some("http://127.0.0.1:7890".to_owned()),
            ..ProxyEnvironment::default()
        };
        assert_eq!(
            env.resolve_proxy(&Url::parse("http://[::ffff:127.0.0.1]:8080/health").unwrap())
                .unwrap(),
            None
        );
        assert!(env
            .resolve_proxy(&Url::parse("http://[::ffff:1.1.1.1]:8080/health").unwrap())
            .unwrap()
            .is_some());
    }

    #[test]
    fn read_settings_rejects_oversized_symlink_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("server_config.json");
        let mut oversized = b"{}".to_vec();
        oversized.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        std::fs::write(&cfg_path, &oversized).unwrap();
        assert_eq!(
            read_settings(dir.path()),
            Err(RoutePolicyError::SettingsUnavailable)
        );

        #[cfg(unix)]
        {
            let real = dir.path().join("real.json");
            std::fs::write(&real, "{}").unwrap();
            std::fs::remove_file(&cfg_path).unwrap();
            std::os::unix::fs::symlink(&real, &cfg_path).unwrap();
            assert_eq!(
                read_settings(dir.path()),
                Err(RoutePolicyError::SettingsUnavailable)
            );

            std::fs::remove_file(&cfg_path).unwrap();
            crate::json_store::test_make_fifo(&cfg_path);
            let dir_path = dir.path().to_path_buf();
            let result = crate::json_store::test_run_nonblocking(
                &cfg_path,
                "route_specs::read_settings",
                move || read_settings(&dir_path),
            );
            assert_eq!(result, Err(RoutePolicyError::SettingsUnavailable));
        }
    }
}
