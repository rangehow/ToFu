#![forbid(unsafe_code)]
//! Pure-Rust loopback Mihomo / Clash Verge / sing-box controller self-healer.
//!
//! Strictly enforces loopback-only controller endpoints (never talks to remote
//! hosts) and NEVER mutates the user's `config.yaml` on disk:
//! - Dead-node failover: queries `/rules` + `/proxies`, measures candidate leaf
//!   delays via `/proxies/{name}/delay`, switches the owning `Selector` group
//!   via `PUT /proxies/{group}`, verifies end-to-end reachability, and
//!   automatically rolls back to the original node if verification fails.
//! - Misrouted `DIRECT` rule recovery: injects an in-memory `tofu-egress`
//!   loopback mixed listener bound to the best healthy proxy group via
//!   `PUT /configs?force=true` and restores every user `Selector` choice.

use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

use crate::json_store::read_regular_nofollow_to_string_bounded;

use super::proxy_control;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const IO_TIMEOUT: Duration = Duration::from_secs(4);
const DELAY_TEST_TIMEOUT_MS: u64 = 2500;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_EGRESS_PORT: u16 = 17895;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectorMutationPolicy {
    /// Automatic background healing default: NEVER mutate host-wide Mihomo
    /// `Selector` groups (`PUT /proxies/{group}`). Only idempotently ensure
    /// ToFu's scoped loopback `tofu-egress` listener for misrouted `DIRECT`
    /// rules without disturbing other applications on the host.
    ReadOnlySelector,
    /// Explicit controller-bound rotation (probes current node first, excludes
    /// download-only/free/info nodes, verifies via caller predicate, rolls back
    /// on failure).
    AllowSelectorRotation,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ControllerEndpoint {
    pub base_url: String,
    pub host: String,
    pub port: u16,
    pub secret: Option<String>,
    pub config_path: Option<String>,
    pub egress_port: u16,
}

impl std::fmt::Debug for ControllerEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerEndpoint")
            .field("base_url", &self.base_url)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("config_path", &self.config_path)
            .field("egress_port", &self.egress_port)
            .finish()
    }
}

impl ControllerEndpoint {
    /// Parse and strictly verify a loopback-only Mihomo/Clash controller URL.
    pub fn parse_loopback(raw: &str, secret: Option<String>) -> Result<Self, String> {
        let normalized = proxy_control::normalize_controller_url(raw, true)?;
        let base_url = normalized["base_url"]
            .as_str()
            .ok_or_else(|| "missing normalized controller base_url".to_string())?
            .to_owned();
        let parsed =
            url::Url::parse(&base_url).map_err(|e| format!("invalid controller url: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| "controller url missing host".to_string())?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = parsed.port_or_known_default().unwrap_or(9090);
        let clean_secret = match secret.filter(|s| !s.trim().is_empty()) {
            Some(s) if s.contains(['\r', '\n', '\0']) => {
                return Err("controller secret contains illegal control characters".to_string());
            }
            other => other,
        };
        Ok(Self {
            base_url,
            host,
            port,
            secret: clean_secret,
            config_path: None,
            egress_port: DEFAULT_EGRESS_PORT,
        })
    }

    pub fn with_config_path(mut self, path: impl Into<String>) -> Self {
        let path = path.into();
        self.config_path = (!path.trim().is_empty()).then_some(path);
        self
    }

    pub fn with_egress_port(mut self, port: u16) -> Self {
        self.egress_port = port;
        self
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum HealOutcome {
    /// Switched a Selector group to a verified live node.
    NodeRotated {
        group: String,
        previous: String,
        selected: String,
        delay_ms: Option<u64>,
    },
    /// Injected an in-memory `tofu-egress` loopback listener to bypass a bad `DIRECT` rule.
    EgressBypassInjected { group: String, listener_url: String },
    /// Every candidate failed end-to-end verification; original node restored.
    RolledBack {
        group: String,
        restored: String,
        tried: usize,
    },
    /// No local controller or actionable rule/selector was available.
    NoAction { reason: String },
}

impl std::fmt::Debug for HealOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NodeRotated {
                group,
                previous,
                selected,
                delay_ms,
            } => f
                .debug_struct("NodeRotated")
                .field("group", group)
                .field("previous", previous)
                .field("selected", selected)
                .field("delay_ms", delay_ms)
                .finish(),
            Self::EgressBypassInjected {
                group,
                listener_url,
            } => {
                let safe_url = tofu_bytes_util::redact::redact_url_credentials(
                    listener_url,
                    "[REDACTED]",
                    false,
                );
                f.debug_struct("EgressBypassInjected")
                    .field("group", group)
                    .field("listener_url", &safe_url)
                    .finish()
            }
            Self::RolledBack {
                group,
                restored,
                tried,
            } => f
                .debug_struct("RolledBack")
                .field("group", group)
                .field("restored", restored)
                .field("tried", tried)
                .finish(),
            Self::NoAction { reason } => {
                f.debug_struct("NoAction").field("reason", reason).finish()
            }
        }
    }
}

fn encode_path_segment(segment: &str) -> String {
    const PATH_SAFE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    utf8_percent_encode(segment, PATH_SAFE).to_string()
}

fn encode_query_value(value: &str) -> String {
    encode_path_segment(value)
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), String> {
    let mut reader = std::io::BufReader::new(stream);
    let head = tofu_bytes_util::http1::read_http1_response_head(
        &mut reader,
        tofu_bytes_util::http1::MAX_HTTP1_HEADER_BYTES.min(MAX_RESPONSE_BYTES),
    )
    .map_err(|e| format!("controller response head failed: {e}"))?;
    let body_reader = tofu_bytes_util::http1::Http1BodyReader::from_head(reader, &head);
    let body = tofu_bytes_util::http1::read_http1_body_bounded(
        body_reader,
        Some(MAX_RESPONSE_BYTES),
        false,
    )
    .map_err(|e| format!("controller response body failed: {e}"))?;
    Ok((head.status, body))
}

pub struct LoopbackControllerClient {
    endpoint: ControllerEndpoint,
    timeout: Duration,
}

impl LoopbackControllerClient {
    pub fn new(endpoint: ControllerEndpoint) -> Self {
        Self {
            endpoint,
            timeout: IO_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn endpoint(&self) -> &ControllerEndpoint {
        &self.endpoint
    }

    fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Value), String> {
        let addr_str = if self.endpoint.host.contains(':') {
            format!("[{}]:{}", self.endpoint.host, self.endpoint.port)
        } else {
            format!("{}:{}", self.endpoint.host, self.endpoint.port)
        };
        let sock: SocketAddr = addr_str
            .to_socket_addrs()
            .map_err(|e| format!("resolve controller failed: {e}"))?
            .find(|a| a.ip().is_loopback())
            .ok_or_else(|| "refusing non-loopback controller address".to_string())?;
        let mut stream = TcpStream::connect_timeout(&sock, CONNECT_TIMEOUT)
            .map_err(|e| format!("controller connect failed: {e}"))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let payload = body.unwrap_or(&[]);
        let host_header = if self.endpoint.host.contains(':') {
            format!("[{}]:{}", self.endpoint.host, self.endpoint.port)
        } else {
            format!("{}:{}", self.endpoint.host, self.endpoint.port)
        };
        let mut req = format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(secret) = &self.endpoint.secret {
            if secret.contains(['\r', '\n', '\0']) {
                return Err("refusing controller secret with control characters".to_string());
            }
            req.push_str(&format!("Authorization: Bearer {secret}\r\n"));
        }
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("controller write header failed: {e}"))?;
        if !payload.is_empty() {
            stream
                .write_all(payload)
                .map_err(|e| format!("controller write body failed: {e}"))?;
        }
        let _ = stream.flush();

        let (status, raw_body) = read_http_response(&mut stream)?;
        if raw_body.is_empty() {
            return Ok((status, Value::Null));
        }
        let parsed = serde_json::from_slice(&raw_body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw_body).into_owned()));
        Ok((status, parsed))
    }

    pub fn get_version(&self) -> Result<Value, String> {
        let (status, val) = self.request("GET", "/version", None)?;
        if (200..300).contains(&status) {
            Ok(val)
        } else {
            Err(format!("GET /version returned HTTP {status}"))
        }
    }

    pub fn get_rules(&self) -> Result<Vec<Value>, String> {
        let (status, val) = self.request("GET", "/rules", None)?;
        if !(200..300).contains(&status) {
            return Err(format!("GET /rules returned HTTP {status}"));
        }
        Ok(val
            .get("rules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn get_proxies(&self) -> Result<Value, String> {
        let (status, val) = self.request("GET", "/proxies", None)?;
        if !(200..300).contains(&status) {
            return Err(format!("GET /proxies returned HTTP {status}"));
        }
        Ok(val.get("proxies").cloned().unwrap_or(val))
    }

    pub fn get_configs(&self) -> Result<Value, String> {
        let (status, val) = self.request("GET", "/configs", None)?;
        if !(200..300).contains(&status) {
            return Err(format!("GET /configs returned HTTP {status}"));
        }
        Ok(val)
    }

    pub fn probe_proxy_delay(
        &self,
        proxy_name: &str,
        test_url: &str,
        timeout_ms: u64,
    ) -> Option<u64> {
        let probe_url = origin_probe_url(test_url)?;
        let path = format!(
            "/proxies/{}/delay?url={}&timeout={timeout_ms}",
            encode_path_segment(proxy_name),
            encode_query_value(&probe_url),
        );
        let (status, val) = self.request("GET", &path, None).ok()?;
        if !(200..300).contains(&status) {
            return None;
        }
        val.get("delay")
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0)
    }

    pub fn select_proxy(&self, group: &str, node: &str) -> Result<(), String> {
        let path = format!("/proxies/{}", encode_path_segment(group));
        let body = serde_json::to_vec(&json!({ "name": node }))
            .map_err(|e| format!("encode select_proxy failed: {e}"))?;
        let (status, _) = self.request("PUT", &path, Some(&body))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("PUT {path} returned HTTP {status}"))
        }
    }

    pub fn patch_configs(&self, patch: &Value) -> Result<(), String> {
        let body =
            serde_json::to_vec(patch).map_err(|e| format!("encode patch_configs failed: {e}"))?;
        let (status, _) = self.request("PATCH", "/configs", Some(&body))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("PATCH /configs returned HTTP {status}"))
        }
    }

    pub fn put_configs_yaml_in_memory(&self, yaml_payload: &str) -> Result<(), String> {
        let body = serde_json::to_vec(&json!({ "payload": yaml_payload }))
            .map_err(|e| format!("encode put_configs failed: {e}"))?;
        let (status, _) = self.request("PUT", "/configs?force=true", Some(&body))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("PUT /configs?force=true returned HTTP {status}"))
        }
    }

    pub fn put_configs_in_memory(&self, config_json: &Value) -> Result<(), String> {
        let payload = serde_json::to_string(config_json)
            .map_err(|e| format!("serialize mihomo config failed: {e}"))?;
        self.put_configs_yaml_in_memory(&payload)
    }
}

/// Reduce a delay-probe target URL to `scheme://host[:port]/` for `http` and
/// `https` only, stripping userinfo, path, query, and fragment so controller
/// `/delay` probes never leak credentials or request paths.
pub fn origin_probe_url(test_url: &str) -> Option<String> {
    let parsed = url::Url::parse(test_url.trim()).ok()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let host = parsed.host_str().filter(|h| !h.is_empty())?;
    Some(match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}/"),
        None => format!("{scheme}://{host}/"),
    })
}

/// Extract top-level `external-controller:` and `secret:` scalar lines from a
/// Mihomo/Clash YAML config file without confusing indented nested `proxies:`
/// entries for root controller settings.
fn parse_controller_from_yaml_text(yaml: &str) -> (Option<String>, Option<String>) {
    let mut controller = None;
    let mut secret = None;
    for line in yaml.lines() {
        // Require zero leading indentation so nested `secret:` fields inside
        // `proxies:` or `listeners:` never clobber the top-level controller secret.
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("external-controller:") {
            let val = rest
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['\'', '"']);
            if !val.is_empty() {
                controller = Some(val.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("secret:") {
            let val = rest
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['\'', '"']);
            if !val.is_empty() {
                secret = Some(val.to_owned());
            }
        }
    }
    (controller, secret)
}

/// Extract config file paths from `http_transport.discover_mihomo_configs` output.
/// Accepts both the canonical object shape (`{"pid": ..., "config_path": "..."}`)
/// and plain string entries.
fn extract_discovered_config_paths(discovered: &Value) -> Vec<String> {
    let Some(entries) = discovered.get("configs").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry
            .as_str()
            .or_else(|| entry.get("config_path").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = path {
            if !out.iter().any(|existing| existing == p) {
                out.push(p.to_owned());
            }
        }
    }
    out
}

fn endpoints_from_discovered_configs(discovered: &Value) -> Vec<ControllerEndpoint> {
    let mut out = Vec::new();
    for config_path in extract_discovered_config_paths(discovered) {
        if let Ok(yaml) =
            read_regular_nofollow_to_string_bounded(Path::new(&config_path), MAX_FRAME_BODY_BYTES)
        {
            let (ctrl, secret) = parse_controller_from_yaml_text(&yaml);
            if let Some(addr) = ctrl {
                if let Ok(ep) = ControllerEndpoint::parse_loopback(&addr, secret) {
                    out.push(ep.with_config_path(config_path));
                }
            }
        }
    }
    out
}

fn discover_endpoints_from_proc_configs() -> Vec<ControllerEndpoint> {
    let Ok(Some(discovered)) =
        proxy_control::dispatch("http_transport.discover_mihomo_configs", &json!({}))
    else {
        return Vec::new();
    };
    endpoints_from_discovered_configs(&discovered)
}

/// Discover a live loopback Mihomo / Clash Verge / sing-box REST controller.
pub fn discover_controller() -> Option<ControllerEndpoint> {
    let proc_endpoints = discover_endpoints_from_proc_configs();
    let attach_proc_metadata = |mut ep: ControllerEndpoint| -> ControllerEndpoint {
        if let Some(matched) = proc_endpoints
            .iter()
            .find(|cand| cand.host == ep.host && cand.port == ep.port)
        {
            if ep.secret.is_none() {
                ep.secret = matched.secret.clone();
            }
            if ep.config_path.is_none() {
                ep.config_path = matched.config_path.clone();
            }
        }
        ep
    };

    // 1. Explicit env override.
    for key in [
        "MIHOMO_CONTROLLER",
        "CLASH_CONTROLLER",
        "TOFU_MIHOMO_CONTROLLER",
    ] {
        if let Ok(raw) = std::env::var(key) {
            if !raw.trim().is_empty() {
                let secret = std::env::var("MIHOMO_SECRET")
                    .or_else(|_| std::env::var("CLASH_SECRET"))
                    .ok();
                if let Ok(ep) = ControllerEndpoint::parse_loopback(&raw, secret) {
                    let ep = attach_proc_metadata(ep);
                    if LoopbackControllerClient::new(ep.clone())
                        .get_version()
                        .is_ok()
                    {
                        return Some(ep);
                    }
                }
            }
        }
    }

    // 2. Discover running Mihomo/Clash config paths via `/proc`.
    for ep in &proc_endpoints {
        if LoopbackControllerClient::new(ep.clone())
            .get_version()
            .is_ok()
        {
            return Some(ep.clone());
        }
    }

    // 3. Probe common Clash Verge / Mihomo / sing-box loopback controller ports.
    let secret = std::env::var("MIHOMO_SECRET")
        .or_else(|_| std::env::var("CLASH_SECRET"))
        .ok();
    for addr in [
        "127.0.0.1:9090",
        "127.0.0.1:9097",
        "127.0.0.1:9099",
        "127.0.0.1:19090",
    ] {
        if let Ok(ep) = ControllerEndpoint::parse_loopback(addr, secret.clone()) {
            let ep = attach_proc_metadata(ep);
            let client =
                LoopbackControllerClient::new(ep.clone()).with_timeout(Duration::from_millis(500));
            if client.get_version().is_ok() {
                return Some(ep);
            }
        }
    }
    None
}

fn is_direct_or_reject(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_uppercase().as_str(),
        "" | "DIRECT" | "REJECT" | "REJECT-DROP" | "REJECT-TINYGIF"
    )
}

/// Follow `proxies[cur]["now"]` transitively (up to 8 hops, cycle-safe) to find
/// the effective leaf proxy behind nested Selector/URLTest/Fallback groups.
fn resolve_proxy_chain(proxies: &Value, start: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let trimmed = start.trim();
    if trimmed.is_empty() {
        return chain;
    }
    let mut current = trimmed.to_owned();
    chain.push(current.clone());
    let Some(proxy_map) = proxies.as_object() else {
        return chain;
    };
    for _ in 0..8 {
        let Some(next) = proxy_map
            .get(&current)
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("now"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            break;
        };
        if chain.iter().any(|seen| seen == next) {
            break;
        }
        current = next.to_owned();
        chain.push(current.clone());
    }
    chain
}

fn resolves_to_direct_or_reject(proxies: &Value, proxy_name: &str) -> bool {
    if is_direct_or_reject(proxy_name) {
        return true;
    }
    let chain = resolve_proxy_chain(proxies, proxy_name);
    chain.last().is_none_or(|leaf| is_direct_or_reject(leaf))
}

fn config_has_full_routing_table(cfg: &Value) -> bool {
    cfg.as_object().is_some_and(|obj| {
        obj.contains_key("proxies")
            || obj.contains_key("proxy-groups")
            || obj.contains_key("proxy-providers")
            || obj.contains_key("rules")
    })
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return trimmed[1..trimmed.len() - 1].replace("''", "'");
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(parsed) = serde_json::from_str::<String>(trimmed) {
            return parsed;
        }
        return trimmed[1..trimmed.len() - 1].to_owned();
    }
    trimmed.split('#').next().unwrap_or("").trim().to_owned()
}

fn is_top_level_yaml_mapping_key(line: &str) -> bool {
    if line.is_empty()
        || line.starts_with('#')
        || line.starts_with('-')
        || line.starts_with([' ', '\t'])
    {
        return false;
    }
    line.contains(':')
}

/// Extract top-level `authentication:` entries from a Mihomo/Clash YAML file
/// (supporting indented `- ...`, zero-indent `- ...`, and inline `[...]` lists).
fn parse_authentication_from_yaml_text(yaml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_auth = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if !in_auth {
            if is_top_level_yaml_mapping_key(line) {
                if let Some(rest) = line.strip_prefix("authentication:") {
                    let val = rest.trim();
                    if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                        for part in inner.split(',') {
                            let item = unquote_yaml_scalar(part);
                            if !item.is_empty() {
                                out.push(item);
                            }
                        }
                        break;
                    }
                    in_auth = true;
                }
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_top_level_yaml_mapping_key(line) {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let item = unquote_yaml_scalar(rest);
            if !item.is_empty() {
                out.push(item);
            }
        }
    }
    out
}

/// Inject or replace a named mixed listener inside a verbatim Mihomo YAML
/// config string without disturbing anchors, comments, proxies, or rules.
fn inject_listener_into_yaml_text(
    yaml: &str,
    listener_name: &str,
    listen_address: &str,
    listener_port: u64,
    group: &str,
) -> String {
    let name_lit =
        serde_json::to_string(listener_name).unwrap_or_else(|_| "\"tofu-egress\"".into());
    let listen_lit =
        serde_json::to_string(listen_address).unwrap_or_else(|_| "\"127.0.0.1\"".into());
    let group_lit = serde_json::to_string(group).unwrap_or_else(|_| "\"PROXY\"".into());
    let format_entry = |indent: &str| {
        format!(
            "{indent}- name: {name_lit}\n\
             {indent}  type: mixed\n\
             {indent}  listen: {listen_lit}\n\
             {indent}  port: {listener_port}\n\
             {indent}  proxy: {group_lit}"
        )
    };

    let lines: Vec<&str> = yaml.lines().collect();
    let listeners_idx = lines
        .iter()
        .position(|line| is_top_level_yaml_mapping_key(line) && line.starts_with("listeners:"));

    let Some(start) = listeners_idx else {
        let mut out = yaml.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("\nlisteners:\n");
        out.push_str(&format_entry("  "));
        out.push('\n');
        return out;
    };

    // Find end of the top-level `listeners:` section.
    let mut end = start + 1;
    while end < lines.len() {
        if is_top_level_yaml_mapping_key(lines[end]) {
            break;
        }
        end += 1;
    }

    let header_rest = lines[start].strip_prefix("listeners:").unwrap_or("").trim();

    let mut out_lines: Vec<String> = lines[..start].iter().map(|s| (*s).to_owned()).collect();
    out_lines.push("listeners:".to_owned());

    // Preserve any existing block-style listener items other than `listener_name`.
    let mut item_indent = "  ";
    if header_rest.is_empty() || header_rest == "[]" || header_rest == "null" || header_rest == "~"
    {
        let mut items: Vec<Vec<&str>> = Vec::new();
        let mut current: Option<Vec<&str>> = None;
        for &line in &lines[start + 1..end] {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                if let Some(ref mut cur) = current {
                    cur.push(line);
                }
                continue;
            }
            let leading_ws = line.len() - line.trim_start_matches(' ').len();
            let starts_item = trimmed == "-" || trimmed.starts_with("- ");
            let is_top_list_item = starts_item
                && match current.as_ref().and_then(|c| c.first()) {
                    Some(first) => leading_ws <= first.len() - first.trim_start_matches(' ').len(),
                    None => true,
                };
            if is_top_list_item {
                if let Some(prev) = current.take() {
                    items.push(prev);
                }
                item_indent = &line[..leading_ws];
                current = Some(vec![line]);
            } else if let Some(ref mut cur) = current {
                cur.push(line);
            }
        }
        if let Some(last) = current {
            items.push(last);
        }
        for item in items {
            let is_same_name = item.iter().any(|l| {
                let t = l.trim().trim_start_matches('-').trim();
                t.strip_prefix("name:")
                    .is_some_and(|v| unquote_yaml_scalar(v) == listener_name)
            });
            if !is_same_name {
                for l in item {
                    out_lines.push(l.to_owned());
                }
            }
        }
    }

    out_lines.push(format_entry(item_indent));
    for &line in &lines[end..] {
        out_lines.push(line.to_owned());
    }
    let mut out = out_lines.join("\n");
    out.push('\n');
    out
}

enum ReloadPayload {
    Yaml { yaml: String, listener_url: String },
    Json { config: Value, listener_url: String },
}

fn build_egress_listener_url(
    endpoint: &ControllerEndpoint,
    runtime_cfg: &Value,
    group: &str,
) -> String {
    let mut auth = endpoint
        .config_path
        .as_deref()
        .and_then(|p| {
            read_regular_nofollow_to_string_bounded(Path::new(p), MAX_FRAME_BODY_BYTES).ok()
        })
        .map(|raw| parse_authentication_from_yaml_text(&raw))
        .unwrap_or_default();
    if auth.is_empty() {
        if let Some(arr) = runtime_cfg.get("authentication").and_then(Value::as_array) {
            auth = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
    }
    let egress_port = u64::from(endpoint.egress_port);
    let fallback = format!("http://127.0.0.1:{egress_port}");
    proxy_control::egress_transform_config(&json!({
        "config": { "authentication": auth },
        "group": group,
        "listener_name": "tofu-egress",
        "listen_address": "127.0.0.1",
        "listener_port": egress_port,
        "default_listener_url": fallback,
    }))
    .ok()
    .and_then(|v| v["listener_url"].as_str().map(str::to_owned))
    .unwrap_or(fallback)
}

fn is_egress_listener_active(egress_port: u16, runtime_cfg: &Value) -> bool {
    if egress_port == 0 {
        return false;
    }
    runtime_cfg
        .get("listeners")
        .and_then(Value::as_array)
        .is_some_and(|listeners| {
            listeners.iter().any(|entry| {
                entry.get("name").and_then(Value::as_str) == Some("tofu-egress")
                    && entry.get("port").and_then(Value::as_u64) == Some(u64::from(egress_port))
            })
        })
}

fn build_egress_reload_payload(
    endpoint: &ControllerEndpoint,
    runtime_cfg: &Value,
    group: &str,
) -> Result<ReloadPayload, String> {
    let egress_port = u64::from(endpoint.egress_port);
    let default_url = format!("http://127.0.0.1:{egress_port}");
    if let Some(ref config_path) = endpoint.config_path {
        let raw_yaml =
            read_regular_nofollow_to_string_bounded(Path::new(config_path), MAX_FRAME_BODY_BYTES)
                .map_err(|e| format!("failed reading mihomo config {config_path}: {e}"))?;
        let mut auth = parse_authentication_from_yaml_text(&raw_yaml);
        if auth.is_empty() {
            if let Some(arr) = runtime_cfg.get("authentication").and_then(Value::as_array) {
                auth = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        let url_meta = proxy_control::egress_transform_config(&json!({
            "config": { "authentication": auth },
            "group": group,
            "listener_name": "tofu-egress",
            "listen_address": "127.0.0.1",
            "listener_port": egress_port,
            "default_listener_url": default_url,
        }))?;
        let listener_url = url_meta["listener_url"]
            .as_str()
            .unwrap_or(&default_url)
            .to_owned();
        let yaml = inject_listener_into_yaml_text(
            &raw_yaml,
            "tofu-egress",
            "127.0.0.1",
            egress_port,
            group,
        );
        return Ok(ReloadPayload::Yaml { yaml, listener_url });
    }
    if config_has_full_routing_table(runtime_cfg) {
        let transformed = proxy_control::egress_transform_config(&json!({
            "config": runtime_cfg,
            "group": group,
            "listener_name": "tofu-egress",
            "listen_address": "127.0.0.1",
            "listener_port": egress_port,
            "default_listener_url": default_url,
        }))?;
        let listener_url = transformed["listener_url"]
            .as_str()
            .unwrap_or(&default_url)
            .to_owned();
        return Ok(ReloadPayload::Json {
            config: transformed["updated_config"].clone(),
            listener_url,
        });
    }
    Err("mihomo config_path unavailable; refusing partial runtime config reload".to_owned())
}

/// Safe background auto-healer that NEVER mutates host-wide Mihomo `Selector`
/// groups (`PUT /proxies/{group}`). It only idempotently ensures ToFu's scoped
/// loopback `tofu-egress` listener for misrouted `DIRECT` rules, reusing an
/// already-listening `tofu-egress` without reloading Mihomo.
pub fn heal_origin_readonly_selector(
    client: &LoopbackControllerClient,
    target_url: &str,
) -> HealOutcome {
    heal_origin_inner(
        client,
        target_url,
        false,
        SelectorMutationPolicy::ReadOnlySelector,
        |_| true,
    )
}

/// Self-heal a failing external origin using a loopback Mihomo/Clash/sing-box
/// controller with explicit policy control.
pub fn heal_origin_with_policy<F>(
    client: &LoopbackControllerClient,
    target_url: &str,
    policy: SelectorMutationPolicy,
    verify_target: F,
) -> HealOutcome
where
    F: FnMut(&str) -> bool,
{
    heal_origin_inner(client, target_url, false, policy, verify_target)
}

/// Explicit controller-bound self-heal for a failing external origin:
/// 1. If the target matches a `Selector` group, probes the current active node
///    first (never moving a healthy node), filters out download-only/free/info
///    nodes, concurrently measures candidate delays, switches to the fastest
///    alive node, verifies via `verify_target`, and rolls back cleanly on
///    verification failure.
/// 2. If the target matches a misrouted `DIRECT` rule (either directly or
///    transitively through a selector such as `🇨🇳 国内网站 -> DIRECT`), reuses an
///    already-listening `tofu-egress` loopback mixed listener or injects it once
///    in memory from the full YAML config (zero disk mutation) and restores
///    every `Selector` selection and runtime mode.
pub fn heal_origin<F>(
    client: &LoopbackControllerClient,
    target_url: &str,
    verify_target: F,
) -> HealOutcome
where
    F: FnMut(&str) -> bool,
{
    heal_origin_inner(
        client,
        target_url,
        false,
        SelectorMutationPolicy::AllowSelectorRotation,
        verify_target,
    )
}

/// Explicit controller-bound rotation away from a geo-blocked proxy node (e.g.
/// Google Gemini API returning `400 FAILED_PRECONDITION: User location is not
/// supported for the API use.` or OpenAI returning `403
/// unsupported_country_region_territory` from a Hong Kong exit node), excluding
/// geo-blocked regions and special-purpose/download/free/info nodes.
pub fn heal_geo_blocked_origin<F>(
    client: &LoopbackControllerClient,
    target_url: &str,
    verify_target: F,
) -> HealOutcome
where
    F: FnMut(&str) -> bool,
{
    heal_origin_inner(
        client,
        target_url,
        true,
        SelectorMutationPolicy::AllowSelectorRotation,
        verify_target,
    )
}

fn is_unsuitable_rotation_node_label(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.contains("下载专用")
        || name.contains("下载")
        || name.contains("免费")
        || name.contains("剩余流量")
        || name.contains("套餐到期")
        || name.contains("距离下次重置")
        || name.contains("到期")
        || name.contains("官网")
        || name.contains("网址")
        || name.contains("群组")
        || name.contains("公告")
        || name.contains("重置")
        || name.contains("倍率")
        || lower.contains("download")
        || lower.contains("x0.01")
        || lower.contains("0.01x")
        || lower.contains("x0.1")
        || lower.contains("0.1x")
        || lower.contains("traffic")
        || lower.contains("expire")
        || lower.contains("notice")
        || lower.contains("subscription")
}

fn is_commonly_geo_blocked_node_label(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if name.contains("香港")
        || name.contains("🇭🇰")
        || name.contains("澳门")
        || name.contains("澳門")
        || name.contains("🇲🇴")
        || name.contains("俄罗斯")
        || name.contains("俄羅斯")
        || name.contains("🇷🇺")
        || name.contains("中国")
        || name.contains("中國")
        || name.contains("🇨🇳")
        || lower.contains("hong kong")
        || lower.contains("hongkong")
        || lower.contains("macau")
        || lower.contains("macao")
        || lower.contains("russia")
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "hk" | "hkg" | "mo" | "cn" | "ru"))
}

fn heal_origin_inner<F>(
    client: &LoopbackControllerClient,
    target_url: &str,
    avoid_geo_blocked_regions: bool,
    policy: SelectorMutationPolicy,
    mut verify_target: F,
) -> HealOutcome
where
    F: FnMut(&str) -> bool,
{
    let rules = match client.get_rules() {
        Ok(r) => r,
        Err(err) => {
            return HealOutcome::NoAction {
                reason: format!("controller rules unavailable: {err}"),
            };
        }
    };
    let proxies = match client.get_proxies() {
        Ok(p) => p,
        Err(err) => {
            return HealOutcome::NoAction {
                reason: format!("controller proxies unavailable: {err}"),
            };
        }
    };

    let host = url::Url::parse(target_url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        })
        .unwrap_or_default();
    if host.is_empty() {
        return HealOutcome::NoAction {
            reason: "target URL has no host".into(),
        };
    }

    // Prefer `egress_match_rules` so real Mihomo rule lists containing IPCIDR /
    // DstPort / GeoIP / RuleSet entries still match domain rules accurately and
    // surface the trailing `Match` rule's `fallback_group`.
    let egress_match = proxy_control::dispatch(
        "http_transport.egress_match_rules",
        &json!({ "rules": rules, "proxies": proxies, "host": host }),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| json!({}));

    let mut matched_proxy = egress_match
        .pointer("/rule/proxy")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let fallback_group = egress_match
        .get("fallback_group")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if matched_proxy.is_empty() {
        if let Ok(Some(rule_match)) = proxy_control::dispatch(
            "http_transport.resolve_target_rule",
            &json!({ "target_url": target_url, "rules": rules }),
        ) {
            if let Some(p) = rule_match.get("proxy").and_then(Value::as_str) {
                matched_proxy = p.to_owned();
            } else if rule_match.get("ok").and_then(Value::as_bool) == Some(false)
                && rule_match["error"].as_str().is_some_and(|e| {
                    e.contains("is routed to DIRECT")
                        || e.contains("is routed to 'DIRECT'")
                        || e.contains("is routed to \"DIRECT\"")
                        || e.contains("is routed to REJECT")
                })
            {
                matched_proxy = "DIRECT".to_owned();
            }
        }
    }

    let routed_direct = is_direct_or_reject(&matched_proxy)
        || resolves_to_direct_or_reject(&proxies, &matched_proxy);

    // Case A: Misrouted DIRECT/REJECT rule (directly or via a selector chain
    // such as `🇨🇳 国内网站 -> DIRECT`) -> reuse an already-listening `tofu-egress`
    // loopback listener without reloading Mihomo, or inject it once in memory
    // from the full YAML config without touching config.yaml on disk.
    if routed_direct {
        let Some(group) = select_best_egress_group(client, &proxies, &fallback_group, target_url)
        else {
            return HealOutcome::NoAction {
                reason: "target routed DIRECT and no healthy non-DIRECT proxy group found".into(),
            };
        };
        let runtime_cfg = match client.get_configs() {
            Ok(cfg) => cfg,
            Err(err) => {
                return HealOutcome::NoAction {
                    reason: format!("failed reading runtime config: {err}"),
                };
            }
        };
        if is_egress_listener_active(client.endpoint().egress_port, &runtime_cfg) {
            let listener_url = build_egress_listener_url(client.endpoint(), &runtime_cfg, &group);
            return HealOutcome::EgressBypassInjected {
                group,
                listener_url,
            };
        }
        let reload_payload =
            match build_egress_reload_payload(client.endpoint(), &runtime_cfg, &group) {
                Ok(p) => p,
                Err(reason) => {
                    return HealOutcome::NoAction { reason };
                }
            };
        let restore_plan = proxy_control::dispatch(
            "http_transport.egress_extract_runtime_restore",
            &json!({ "proxies": proxies, "runtime": runtime_cfg }),
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
        let (put_res, listener_url) = match reload_payload {
            ReloadPayload::Yaml { yaml, listener_url } => {
                (client.put_configs_yaml_in_memory(&yaml), listener_url)
            }
            ReloadPayload::Json {
                config,
                listener_url,
            } => (client.put_configs_in_memory(&config), listener_url),
        };
        if let Err(err) = put_res {
            return HealOutcome::NoAction {
                reason: format!("in-memory listener injection failed: {err}"),
            };
        }
        // Restore runtime mode/log-level and every user Selector choice so
        // reloading runtime config never disturbs manual selections.
        if let Some(patch_fields) = restore_plan
            .get("patch_fields")
            .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
        {
            let _ = client.patch_configs(patch_fields);
        }
        if let Some(selections) = restore_plan["selections"].as_object() {
            for (sel_group, chosen) in selections {
                if let Some(node) = chosen.as_str() {
                    let _ = client.select_proxy(sel_group, node);
                }
            }
        }
        return HealOutcome::EgressBypassInjected {
            group,
            listener_url,
        };
    }

    // Case B: Active proxy group is a Selector. Background hooks default to
    // `ReadOnlySelector` so Tofu never mutates the user's host-wide proxy
    // choice behind their back (per docs/NETWORK.md).
    if policy == SelectorMutationPolicy::ReadOnlySelector {
        return HealOutcome::NoAction {
            reason: format!(
                "selector '{matched_proxy}' rotation disabled under read-only selector policy"
            ),
        };
    }

    // Explicit Selector rotation: follow nested Selectors to the group that
    // owns the leaf nodes.
    let mut target_group = matched_proxy.clone();
    let chain = resolve_proxy_chain(&proxies, &matched_proxy);
    for candidate_group in &chain {
        let info = proxies.get(candidate_group).cloned().unwrap_or(Value::Null);
        let validation = proxy_control::dispatch(
            "http_transport.validate_selector_group",
            &json!({ "host": host, "proxy": candidate_group, "group_info": info }),
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
        if validation.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let prev = info["now"].as_str().unwrap_or("");
        let cands = proxy_control::dispatch(
            "http_transport.filter_leaf_candidates",
            &json!({ "proxies": proxies, "group_info": info, "previous": prev }),
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
        if cands["candidates"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty())
        {
            target_group = candidate_group.clone();
            break;
        }
    }

    let group_info = proxies.get(&target_group).cloned().unwrap_or(Value::Null);
    let validation = proxy_control::dispatch(
        "http_transport.validate_selector_group",
        &json!({ "host": host, "proxy": target_group, "group_info": group_info }),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| json!({}));
    if validation.get("ok").and_then(Value::as_bool) != Some(true) {
        return HealOutcome::NoAction {
            reason: validation["reason"]
                .as_str()
                .or_else(|| validation["error"].as_str())
                .unwrap_or("matched proxy is not a rotatable Selector")
                .to_owned(),
        };
    }

    let previous = group_info["now"].as_str().unwrap_or("").to_owned();
    // Per docs/NETWORK.md: probe the current selection first on dead-node
    // failover so a healthy node is never moved away on a transient error.
    if !avoid_geo_blocked_regions && !previous.is_empty() {
        if let Some(current_delay) =
            client.probe_proxy_delay(&previous, target_url, DELAY_TEST_TIMEOUT_MS)
        {
            return HealOutcome::NoAction {
                reason: format!(
                    "current node '{previous}' in selector '{target_group}' is healthy ({current_delay}ms)"
                ),
            };
        }
    }

    let candidates_val = proxy_control::dispatch(
        "http_transport.filter_leaf_candidates",
        &json!({
            "proxies": proxies,
            "group_info": group_info,
            "previous": previous,
        }),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| json!({}));

    let mut leaf_names: Vec<String> = candidates_val["candidates"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    leaf_names.retain(|name| !is_unsuitable_rotation_node_label(name));
    if avoid_geo_blocked_regions {
        leaf_names.retain(|name| !is_commonly_geo_blocked_node_label(name));
    }
    if leaf_names.is_empty() {
        return HealOutcome::NoAction {
            reason: format!("selector '{target_group}' has no alternative leaf nodes"),
        };
    }

    // Measure delay concurrently for ALL eligible candidates (no arbitrary
    // prefix truncation cap) and rank alive nodes fastest-first.
    let mut measured: Vec<(String, u64)> = std::thread::scope(|scope| {
        let handles: Vec<_> = leaf_names
            .into_iter()
            .map(|name| {
                scope.spawn(move || {
                    let delay =
                        client.probe_proxy_delay(&name, target_url, DELAY_TEST_TIMEOUT_MS)?;
                    Some((name, delay))
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    measured.sort_by_key(|(_, delay)| *delay);

    let mut tried = 0usize;
    for (candidate, delay_ms) in measured {
        tried += 1;
        if client.select_proxy(&target_group, &candidate).is_err() {
            continue;
        }
        if verify_target(target_url) {
            if avoid_geo_blocked_regions {
                if let Ok(runtime_cfg) = client.get_configs() {
                    let mixed_port = runtime_cfg
                        .get("mixed-port")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let http_port = runtime_cfg.get("port").and_then(Value::as_u64).unwrap_or(0);
                    let socks_port = runtime_cfg
                        .get("socks-port")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    // When the live controller owns no default proxy port (e.g. an
                    // orphaned Mihomo instance holds the env proxy port while this
                    // controller owns `external-controller` + `tofu-egress`), return
                    // this controller's authenticated `tofu-egress` listener URL so
                    // the caller immediately routes through the newly rotated node.
                    if mixed_port == 0 && http_port == 0 && socks_port == 0 {
                        if is_egress_listener_active(client.endpoint().egress_port, &runtime_cfg) {
                            let existing_listener_url = build_egress_listener_url(
                                client.endpoint(),
                                &runtime_cfg,
                                &target_group,
                            );
                            return HealOutcome::EgressBypassInjected {
                                group: target_group,
                                listener_url: existing_listener_url,
                            };
                        }
                        if let Ok(reload_payload) = build_egress_reload_payload(
                            client.endpoint(),
                            &runtime_cfg,
                            &target_group,
                        ) {
                            let restore_plan = proxy_control::dispatch(
                                "http_transport.egress_extract_runtime_restore",
                                &json!({ "proxies": proxies, "runtime": runtime_cfg }),
                            )
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| json!({}));
                            let (put_res, listener_url) = match reload_payload {
                                ReloadPayload::Yaml { yaml, listener_url } => {
                                    (client.put_configs_yaml_in_memory(&yaml), listener_url)
                                }
                                ReloadPayload::Json {
                                    config,
                                    listener_url,
                                } => (client.put_configs_in_memory(&config), listener_url),
                            };
                            if put_res.is_ok() {
                                if let Some(patch_fields) = restore_plan
                                    .get("patch_fields")
                                    .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                {
                                    let _ = client.patch_configs(patch_fields);
                                }
                                if let Some(selections) = restore_plan["selections"].as_object() {
                                    for (sel_group, chosen) in selections {
                                        if let Some(node) = chosen.as_str() {
                                            let _ = client.select_proxy(sel_group, node);
                                        }
                                    }
                                }
                                // Keep our newly selected non-geo-blocked node active.
                                let _ = client.select_proxy(&target_group, &candidate);
                                return HealOutcome::EgressBypassInjected {
                                    group: target_group,
                                    listener_url,
                                };
                            }
                        }
                    }
                }
            }
            return HealOutcome::NodeRotated {
                group: target_group,
                previous,
                selected: candidate,
                delay_ms: Some(delay_ms),
            };
        }
    }

    // Every candidate failed end-to-end verification -> roll back cleanly!
    if !previous.is_empty() && tried > 0 {
        let _ = client.select_proxy(&target_group, &previous);
        return HealOutcome::RolledBack {
            group: target_group,
            restored: previous,
            tried,
        };
    }
    HealOutcome::NoAction {
        reason: format!("no live candidate found in selector '{target_group}'"),
    }
}

fn select_best_egress_group(
    client: &LoopbackControllerClient,
    proxies: &Value,
    fallback_group: &str,
    target_url: &str,
) -> Option<String> {
    let obj = proxies.as_object()?;
    let is_usable_group = |name: &str| -> bool {
        let Some(info) = obj.get(name).and_then(Value::as_object) else {
            return false;
        };
        let ty = info.get("type").and_then(Value::as_str).unwrap_or("");
        matches!(ty, "Selector" | "URLTest" | "Fallback" | "LoadBalance")
            && !resolves_to_direct_or_reject(proxies, name)
    };

    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |name: &str| {
        if is_usable_group(name) && !candidates.iter().any(|existing| existing == name) {
            candidates.push(name.to_owned());
        }
    };

    // 1. Prefer the Match rule's fallback group when it resolves through a real proxy.
    if !fallback_group.is_empty() {
        push_unique(fallback_group);
    }

    // 2. Standard proxy selector/auto groups (strictly excluding any resolving to DIRECT/REJECT).
    for preferred in [
        "PROXY",
        "Proxy",
        "节点选择",
        "🔰 选择节点",
        "自动选择",
        "漏网之鱼",
        "🐟 漏网之鱼",
        "GLOBAL",
    ] {
        push_unique(preferred);
    }

    // 3. Any remaining non-DIRECT proxy groups in deterministic order.
    let mut others: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|name| is_usable_group(name))
        .collect();
    others.sort_unstable();
    for name in others {
        push_unique(name);
    }

    // Probe candidate groups via controller delay check so we prefer a verified
    // working proxy group (falling back to priority order if the controller does
    // not support delay probing for groups).
    for candidate in &candidates {
        if client
            .probe_proxy_delay(candidate, target_url, DELAY_TEST_TIMEOUT_MS)
            .is_some()
        {
            return Some(candidate.clone());
        }
    }
    candidates.into_iter().next()
}

/// Best-effort synchronous auto-heal helper suitable for registering as
/// `OutboundRouteService::set_exhaustion_hook`.
///
/// Strictly enforces `SelectorMutationPolicy::ReadOnlySelector`: it idempotently
/// ensures ToFu's scoped `tofu-egress` listener for misrouted `DIRECT` rules,
/// and NEVER mutates the host user's Mihomo `Selector` groups behind their back.
pub fn heal_discovered_controller_for_url(target_url: &str) -> HealOutcome {
    let Some(endpoint) = discover_controller() else {
        return HealOutcome::NoAction {
            reason: "no local Mihomo/Clash controller detected".into(),
        };
    };
    let client = LoopbackControllerClient::new(endpoint);
    heal_origin_readonly_selector(&client, target_url)
}

/// Best-effort synchronous geo-block auto-heal helper.
///
/// Strictly enforces `SelectorMutationPolicy::ReadOnlySelector`: background
/// provider calls never hijack host-wide Mihomo `Selector` groups.
pub fn heal_geo_blocked_controller_for_url(target_url: &str) -> HealOutcome {
    let Some(endpoint) = discover_controller() else {
        return HealOutcome::NoAction {
            reason: "no local Mihomo/Clash controller detected".into(),
        };
    };
    let client = LoopbackControllerClient::new(endpoint);
    heal_origin_readonly_selector(&client, target_url)
}

#[cfg(test)]
#[path = "mihomo_healer_tests.rs"]
mod tests;
