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

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};

use super::proxy_control;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const IO_TIMEOUT: Duration = Duration::from_secs(4);
const DELAY_TEST_TIMEOUT_MS: u64 = 2500;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ROTATION_CANDIDATES: usize = 6;
const DEFAULT_EGRESS_PORT: u64 = 17895;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerEndpoint {
    pub base_url: String,
    pub host: String,
    pub port: u16,
    pub secret: Option<String>,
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
        Ok(Self {
            base_url,
            host,
            port,
            secret: secret.filter(|s| !s.trim().is_empty()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("controller read failed: {e}"))?;
        if n == 0 {
            return Err("controller closed connection before headers".to_string());
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err("controller response exceeded size limit".to_string());
        }
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("malformed controller status line: {status_line}"))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().ok();
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let mut body = raw[header_end..].to_vec();
    if let Some(expected) = content_length {
        while body.len() < expected {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("controller body read failed: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err("controller body exceeded size limit".to_string());
            }
        }
        body.truncate(expected);
        Ok((status, body))
    } else if chunked {
        loop {
            if let Ok(decoded) = decode_chunked(&body) {
                return Ok((status, decoded));
            }
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("controller chunk read failed: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err("controller chunked body exceeded size limit".to_string());
            }
        }
        decode_chunked(&body).map(|b| (status, b))
    } else {
        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            body.extend_from_slice(&buf[..n]);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err("controller body exceeded size limit".to_string());
            }
        }
        Ok((status, body))
    }
}

fn decode_chunked(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    loop {
        let Some(crlf) = raw[idx..].windows(2).position(|w| w == b"\r\n") else {
            return Err("incomplete chunk header".to_string());
        };
        let size_str = std::str::from_utf8(&raw[idx..idx + crlf])
            .map_err(|_| "invalid chunk size".to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| format!("invalid chunk hex size {size_str:?}"))?;
        idx += crlf + 2;
        if size == 0 {
            return Ok(out);
        }
        if idx + size + 2 > raw.len() {
            return Err("incomplete chunk payload".to_string());
        }
        out.extend_from_slice(&raw[idx..idx + size]);
        idx += size + 2;
    }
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
        let mut req = format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: application/json\r\n",
            self.endpoint.host, self.endpoint.port
        );
        if let Some(secret) = &self.endpoint.secret {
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
        let path = format!(
            "/proxies/{}/delay?url={}&timeout={timeout_ms}",
            encode_path_segment(proxy_name),
            encode_query_value(test_url),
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

    pub fn put_configs_in_memory(&self, config_json: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(&json!({
            "payload": serde_json::to_string(config_json).unwrap_or_default()
        }))
        .map_err(|e| format!("encode put_configs failed: {e}"))?;
        let (status, _) = self.request("PUT", "/configs?force=true", Some(&body))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("PUT /configs?force=true returned HTTP {status}"))
        }
    }
}

/// Extract simple `external-controller:` and `secret:` scalar lines from a
/// Mihomo/Clash YAML config file without pulling a full YAML dependency.
fn parse_controller_from_yaml_text(yaml: &str) -> (Option<String>, Option<String>) {
    let mut controller = None;
    let mut secret = None;
    for line in yaml.lines() {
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

/// Discover a live loopback Mihomo / Clash Verge / sing-box REST controller.
pub fn discover_controller() -> Option<ControllerEndpoint> {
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
    if let Ok(Some(discovered)) =
        proxy_control::dispatch("http_transport.discover_mihomo_configs", &json!({}))
    {
        if let Some(paths) = discovered.get("configs").and_then(Value::as_array) {
            for p in paths.iter().filter_map(Value::as_str) {
                if let Ok(yaml) = std::fs::read_to_string(p) {
                    let (ctrl, secret) = parse_controller_from_yaml_text(&yaml);
                    if let Some(addr) = ctrl {
                        if let Ok(ep) = ControllerEndpoint::parse_loopback(&addr, secret) {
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
        }
    }

    // 3. Probe common Clash Verge / Mihomo / sing-box loopback controller ports.
    let secret = std::env::var("MIHOMO_SECRET")
        .or_else(|_| std::env::var("CLASH_SECRET"))
        .ok();
    for addr in ["127.0.0.1:9090", "127.0.0.1:9097", "127.0.0.1:9099"] {
        if let Ok(ep) = ControllerEndpoint::parse_loopback(addr, secret.clone()) {
            let client =
                LoopbackControllerClient::new(ep.clone()).with_timeout(Duration::from_millis(500));
            if client.get_version().is_ok() {
                return Some(ep);
            }
        }
    }
    None
}

/// Self-heal a failing external origin using a loopback Mihomo/Clash/sing-box
/// controller:
/// 1. If the target matches a `Selector` group with a dead/blackholed active
///    node, measure leaf delays, switch to the fastest alive node, verify via
///    `verify_target`, and roll back cleanly if verification fails.
/// 2. If the target matches a misrouted `DIRECT` rule, inject an in-memory
///    `tofu-egress` loopback mixed listener pointing at the healthiest proxy
///    group (zero disk mutation!) and restore every `Selector` selection.
pub fn heal_origin<F>(
    client: &LoopbackControllerClient,
    target_url: &str,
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

    let rule_match = match proxy_control::dispatch(
        "http_transport.resolve_target_rule",
        &json!({ "target_url": target_url, "rules": rules }),
    ) {
        Ok(Some(v)) => v,
        _ => {
            return HealOutcome::NoAction {
                reason: "failed resolving target rule".into(),
            };
        }
    };

    let host = rule_match["host"].as_str().unwrap_or("");
    let matched_proxy = rule_match["proxy"].as_str().unwrap_or("");
    let routed_direct = matched_proxy.eq_ignore_ascii_case("DIRECT")
        || (rule_match.get("ok").and_then(Value::as_bool) == Some(false)
            && rule_match["error"].as_str().is_some_and(|e| {
                e.contains("is routed to DIRECT")
                    || e.contains("is routed to 'DIRECT'")
                    || e.contains("is routed to \"DIRECT\"")
                    || e.contains("is routed to REJECT")
            }));

    // Case A: Misrouted DIRECT rule for a blocked external destination -> inject
    // in-memory `tofu-egress` listener without modifying config.yaml.
    if routed_direct {
        let best_group = select_best_egress_group(&proxies);
        let Some(group) = best_group else {
            return HealOutcome::NoAction {
                reason: "target routed DIRECT and no healthy proxy group found".into(),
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
        let restore_plan = proxy_control::dispatch(
            "http_transport.egress_extract_runtime_restore",
            &json!({ "proxies": proxies, "runtime": runtime_cfg }),
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
        let transformed = match proxy_control::egress_transform_config(&json!({
            "config": runtime_cfg,
            "group": group,
            "listener_name": "tofu-egress",
            "listen_address": "127.0.0.1",
            "listener_port": DEFAULT_EGRESS_PORT,
        })) {
            Ok(v) => v,
            Err(err) => {
                return HealOutcome::NoAction {
                    reason: format!("egress transform failed: {err}"),
                };
            }
        };
        let updated = &transformed["updated_config"];
        let listener_url = transformed["listener_url"]
            .as_str()
            .unwrap_or("http://127.0.0.1:17895")
            .to_owned();
        if let Err(err) = client.put_configs_in_memory(updated) {
            return HealOutcome::NoAction {
                reason: format!("in-memory listener injection failed: {err}"),
            };
        }
        // Restore every user Selector choice so reloading runtime config never
        // disturbs manual node selections.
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

    // Case B: Active proxy group is a Selector -> rotate dead leaf with
    // verification and automatic rollback.
    let group_info = proxies.get(matched_proxy).cloned().unwrap_or(Value::Null);
    let validation = proxy_control::dispatch(
        "http_transport.validate_selector_group",
        &json!({ "host": host, "proxy": matched_proxy, "group_info": group_info }),
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| json!({}));
    if validation.get("ok").and_then(Value::as_bool) != Some(true) {
        return HealOutcome::NoAction {
            reason: validation["reason"]
                .as_str()
                .unwrap_or("matched proxy is not a rotatable Selector")
                .to_owned(),
        };
    }

    let previous = group_info["now"].as_str().unwrap_or("").to_owned();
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
    if leaf_names.is_empty() {
        return HealOutcome::NoAction {
            reason: format!("selector '{matched_proxy}' has no alternative leaf nodes"),
        };
    }

    // Measure delay for candidates and rank alive nodes fastest-first.
    let mut measured: Vec<(String, u64)> = leaf_names
        .drain(..)
        .take(MAX_ROTATION_CANDIDATES * 2)
        .filter_map(|name| {
            let delay = client.probe_proxy_delay(&name, target_url, DELAY_TEST_TIMEOUT_MS)?;
            Some((name, delay))
        })
        .collect();
    measured.sort_by_key(|(_, delay)| *delay);

    let mut tried = 0usize;
    for (candidate, delay_ms) in measured.into_iter().take(MAX_ROTATION_CANDIDATES) {
        tried += 1;
        if client.select_proxy(matched_proxy, &candidate).is_err() {
            continue;
        }
        if verify_target(target_url) {
            return HealOutcome::NodeRotated {
                group: matched_proxy.to_owned(),
                previous,
                selected: candidate,
                delay_ms: Some(delay_ms),
            };
        }
    }

    // Every candidate failed end-to-end verification -> roll back cleanly!
    if !previous.is_empty() && tried > 0 {
        let _ = client.select_proxy(matched_proxy, &previous);
        return HealOutcome::RolledBack {
            group: matched_proxy.to_owned(),
            restored: previous,
            tried,
        };
    }
    HealOutcome::NoAction {
        reason: format!("no live candidate found in selector '{matched_proxy}'"),
    }
}

fn select_best_egress_group(proxies: &Value) -> Option<String> {
    let obj = proxies.as_object()?;
    // Prefer standard Selector/URLTest/Fallback groups that hold non-DIRECT leaves.
    for preferred in ["PROXY", "Proxy", "GLOBAL", "节点选择", "自动选择"] {
        if let Some(info) = obj.get(preferred).and_then(Value::as_object) {
            let ty = info.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(ty, "Selector" | "URLTest" | "Fallback") {
                return Some(preferred.to_owned());
            }
        }
    }
    obj.iter().find_map(|(name, info)| {
        let map = info.as_object()?;
        let ty = map.get("type").and_then(Value::as_str).unwrap_or("");
        let now = map.get("now").and_then(Value::as_str).unwrap_or("");
        (matches!(ty, "Selector" | "URLTest" | "Fallback")
            && !matches!(now, "" | "DIRECT" | "REJECT" | "REJECT-DROP"))
        .then(|| name.clone())
    })
}

/// Best-effort synchronous auto-heal helper suitable for registering as
/// `OutboundRouteService::set_exhaustion_hook`.
pub fn heal_discovered_controller_for_url(target_url: &str) -> HealOutcome {
    let Some(endpoint) = discover_controller() else {
        return HealOutcome::NoAction {
            reason: "no local Mihomo/Clash controller detected".into(),
        };
    };
    let client = LoopbackControllerClient::new(endpoint);
    // Trust delay-verified nodes when no external HTTP probe closure is supplied.
    heal_origin(&client, target_url, |_| true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    struct MockMihomoState {
        selected: String,
        rules: Value,
        configs_put: Vec<Value>,
        selections_log: Vec<(String, String)>,
        delays: std::collections::HashMap<String, Option<u64>>,
    }

    fn spawn_mock_mihomo(
        state: Arc<Mutex<MockMihomoState>>,
    ) -> (ControllerEndpoint, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(false).unwrap();
        let handle = thread::spawn(move || {
            for stream in listener.incoming().take(32) {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                let method = parts.first().copied().unwrap_or("GET");
                let path = parts.get(1).copied().unwrap_or("/");

                let (status, resp_body) = {
                    let mut st = state.lock().unwrap();
                    if method == "GET" && path == "/version" {
                        (200, json!({"version": "v1.19.0"}).to_string())
                    } else if method == "GET" && path == "/rules" {
                        (200, json!({"rules": st.rules}).to_string())
                    } else if method == "GET" && path == "/proxies" {
                        (
                            200,
                            json!({
                                "proxies": {
                                    "PROXY": {
                                        "type": "Selector",
                                        "now": st.selected,
                                        "all": ["dead-hk", "🇯🇵 东京-02", "us-west-03"]
                                    },
                                    "dead-hk": {"type": "Shadowsocks"},
                                    "🇯🇵 东京-02": {"type": "Trojan"},
                                    "us-west-03": {"type": "Vmess"},
                                    "DIRECT": {"type": "Direct"}
                                }
                            })
                            .to_string(),
                        )
                    } else if method == "GET" && path == "/configs" {
                        (
                            200,
                            json!({"mode": "rule", "mixed-port": 7890, "listeners": []})
                                .to_string(),
                        )
                    } else if method == "GET"
                        && path.starts_with("/proxies/")
                        && path.contains("/delay")
                    {
                        let encoded_name = path
                            .trim_start_matches("/proxies/")
                            .split("/delay")
                            .next()
                            .unwrap_or("");
                        let decoded = percent_encoding::percent_decode_str(encoded_name)
                            .decode_utf8_lossy()
                            .into_owned();
                        match st.delays.get(&decoded).copied().flatten() {
                            Some(ms) => (200, json!({"delay": ms}).to_string()),
                            None => (504, json!({"message": "timeout"}).to_string()),
                        }
                    } else if method == "PUT" && path.starts_with("/proxies/") {
                        let group = percent_encoding::percent_decode_str(
                            path.trim_start_matches("/proxies/"),
                        )
                        .decode_utf8_lossy()
                        .into_owned();
                        let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let name = req_json["name"].as_str().unwrap_or("").to_owned();
                        st.selected = name.clone();
                        st.selections_log.push((group, name));
                        (204, String::new())
                    } else if method == "PUT" && path.starts_with("/configs") {
                        let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        st.configs_put.push(req_json);
                        (204, String::new())
                    } else {
                        (404, json!({"error": "not found"}).to_string())
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let ep = ControllerEndpoint::parse_loopback(&format!("127.0.0.1:{port}"), None).unwrap();
        (ep, handle)
    }

    #[test]
    fn refuses_non_loopback_controller_url() {
        assert!(ControllerEndpoint::parse_loopback("http://192.168.1.5:9090", None).is_err());
        assert!(ControllerEndpoint::parse_loopback("http://evil.example:9090", None).is_err());
        assert!(ControllerEndpoint::parse_loopback("127.0.0.1:9090", None).is_ok());
    }

    #[test]
    fn rotates_dead_node_to_fastest_alive_unicode_node_and_rolls_back_on_probe_failure() {
        let mut delays = std::collections::HashMap::new();
        delays.insert("🇯🇵 东京-02".to_owned(), Some(68));
        delays.insert("us-west-03".to_owned(), Some(210));
        let state = Arc::new(Mutex::new(MockMihomoState {
            selected: "dead-hk".to_owned(),
            rules: json!([
                {"type": "DomainSuffix", "payload": "openai.com", "proxy": "PROXY"}
            ]),
            configs_put: Vec::new(),
            selections_log: Vec::new(),
            delays,
        }));
        let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
        let client = LoopbackControllerClient::new(ep);

        // 1. Failing end-to-end probe must roll back to `dead-hk`.
        let rolled = heal_origin(&client, "https://api.openai.com/v1/responses", |_| false);
        assert_eq!(
            rolled,
            HealOutcome::RolledBack {
                group: "PROXY".into(),
                restored: "dead-hk".into(),
                tried: 2,
            }
        );
        assert_eq!(state.lock().unwrap().selected, "dead-hk");

        // 2. Passing probe selects the fastest alive CJK/emoji node (`🇯🇵 东京-02`).
        let rotated = heal_origin(&client, "https://api.openai.com/v1/responses", |_| true);
        assert_eq!(
            rotated,
            HealOutcome::NodeRotated {
                group: "PROXY".into(),
                previous: "dead-hk".into(),
                selected: "🇯🇵 东京-02".into(),
                delay_ms: Some(68),
            }
        );
        assert_eq!(state.lock().unwrap().selected, "🇯🇵 东京-02");
    }

    #[test]
    fn injects_in_memory_tofu_egress_listener_when_rule_misroutes_direct() {
        let state = Arc::new(Mutex::new(MockMihomoState {
            selected: "🇯🇵 东京-02".to_owned(),
            rules: json!([
                {"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "DIRECT"}
            ]),
            configs_put: Vec::new(),
            selections_log: Vec::new(),
            delays: std::collections::HashMap::new(),
        }));
        let (ep, _handle) = spawn_mock_mihomo(Arc::clone(&state));
        let client = LoopbackControllerClient::new(ep);

        let outcome = heal_origin(&client, "https://chatgpt.com/backend-api", |_| true);
        assert_eq!(
            outcome,
            HealOutcome::EgressBypassInjected {
                group: "PROXY".into(),
                listener_url: "http://127.0.0.1:17895".into(),
            }
        );
        let st = state.lock().unwrap();
        assert_eq!(st.configs_put.len(), 1);
        let payload_str = st.configs_put[0]["payload"].as_str().unwrap();
        assert!(payload_str.contains("tofu-egress"));
        assert!(payload_str.contains("17895"));
        // Verify user Selector selection was restored after in-memory reload.
        assert!(st
            .selections_log
            .contains(&("PROXY".to_owned(), "🇯🇵 东京-02".to_owned())));
    }
}
