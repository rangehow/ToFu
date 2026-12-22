#![forbid(unsafe_code)]
//! Pure-Rust local proxy control-plane logic for `proxy_rotation` and `local_proxy`.
//!
//! Owns URL/host/external classification (via `url` + `ipnet`), controller URL
//! normalization & loopback enforcement, mihomo `/proc` argv/config extraction,
//! rule matching & selector validation, leaf candidate filtering, runtime config
//! listener injection + credential percent-encoding, and report/verdict formatting.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use url::Url;

pub type ProxyControlResult<T> = Result<T, String>;

const MAX_DETAIL_CHARS: usize = 300;

const GROUP_TYPES: &[&str] = &["Selector", "URLTest", "Fallback", "LoadBalance", "Relay"];
const IP_RULE_TYPES: &[&str] = &["GeoIP", "IPCIDR", "IPCIDR6", "SrcIPCIDR", "SrcGeoIP"];
const ROTATION_HANDLED_RULE_TYPES: &[&str] = &["Domain", "DomainSuffix", "DomainKeyword", "Match"];
const SIMPLE_RULE_TYPES: &[&str] = &[
    "Domain",
    "DomainSuffix",
    "DomainKeyword",
    "DomainRegex",
    "Match",
];
const DIRECT_OR_REJECT_PROXIES: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP"];
const EGRESS_GROUP_DIRECT: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "REJECT-TINYGIF"];
const EGRESS_GROUP_REJECT: &[&str] = &["REJECT", "REJECT-DROP", "REJECT-TINYGIF"];
const MIHOMO_BINARIES: &[&str] = &["mihomo", "clash-meta", "clash"];

/// Format a string matching Python's `repr(str)` for ASCII and Unicode text.
pub(crate) fn py_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' if !use_double => out.push_str("\\'"),
            '"' if use_double => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn value_as_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn value_is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn one_line(value: &str) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_DETAIL_CHARS).collect()
}

fn short_probe_error(value: &str) -> String {
    let text = one_line(value);
    if let Some(pos) = text.find("HTTP ") {
        text[pos..].to_string()
    } else {
        text
    }
}

// ── URL splitting & classification ────────────────────────────────────

struct SplitUrl {
    scheme: String,
    netloc: String,
    hostname: String,
    port: Option<u16>,
    path: String,
}

fn split_url_like_python(raw: &str) -> SplitUrl {
    let (scheme, after_scheme) = match raw.find("://") {
        Some(idx) => {
            let s = &raw[..idx];
            if !s.is_empty()
                && s.as_bytes()[0].is_ascii_alphabetic()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            {
                (s.to_ascii_lowercase(), &raw[idx + 3..])
            } else {
                (String::new(), raw)
            }
        }
        None => (String::new(), raw),
    };

    if scheme.is_empty() {
        // Check for scheme:path without authority (e.g. mailto:x)
        if let Some(colon) = raw.find(':') {
            let cand = &raw[..colon];
            if !cand.is_empty()
                && cand.as_bytes()[0].is_ascii_alphabetic()
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            {
                let rest = &raw[colon + 1..];
                let path = rest.split(['?', '#']).next().unwrap_or("");
                return SplitUrl {
                    scheme: cand.to_ascii_lowercase(),
                    netloc: String::new(),
                    hostname: String::new(),
                    port: None,
                    path: path.to_string(),
                };
            }
        }
        let path = raw.split(['?', '#']).next().unwrap_or("");
        return SplitUrl {
            scheme: String::new(),
            netloc: String::new(),
            hostname: String::new(),
            port: None,
            path: path.to_string(),
        };
    }

    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let netloc = &after_scheme[..auth_end];
    let remainder = &after_scheme[auth_end..];
    let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
    let path = &remainder[..path_end];

    let host_port = match netloc.rfind('@') {
        Some(at) => &netloc[at + 1..],
        None => netloc,
    };

    let (hostname, port) = if let Some(rest) = host_port.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let h = rest[..close].to_ascii_lowercase();
            let after_bracket = &rest[close + 1..];
            let p = after_bracket
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok());
            (h, p)
        } else {
            (host_port.to_ascii_lowercase(), None)
        }
    } else if let Some(colon) = host_port.rfind(':') {
        let maybe_port = &host_port[colon + 1..];
        if maybe_port.is_empty() {
            (host_port[..colon].to_ascii_lowercase(), None)
        } else if let Ok(p) = maybe_port.parse::<u16>() {
            (host_port[..colon].to_ascii_lowercase(), Some(p))
        } else {
            // Unbracketed IPv6 or invalid port
            (host_port.to_ascii_lowercase(), None)
        }
    } else {
        (host_port.to_ascii_lowercase(), None)
    };

    // Fallback check through `url::Url` to normalize IDNA/standard host cases if hostname empty
    let final_hostname = if hostname.is_empty() {
        Url::parse(raw)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_matches(&['[', ']'][..]).to_ascii_lowercase())
            })
            .unwrap_or_default()
    } else {
        hostname
    };

    SplitUrl {
        scheme,
        netloc: netloc.to_string(),
        hostname: final_hostname,
        port,
        path: path.to_string(),
    }
}

pub fn normalize_controller_url(value: &str, require_loopback: bool) -> ProxyControlResult<Value> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("empty mihomo external-controller address".to_string());
    }
    let mut text = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parts = split_url_like_python(&text);
    let mut host = parts.hostname.clone();
    if matches!(host.as_str(), "0.0.0.0" | "::" | "[::]") {
        let mut netloc = "127.0.0.1".to_string();
        if let Some(port) = parts.port {
            if port != 0 {
                netloc.push(':');
                netloc.push_str(&port.to_string());
            }
        }
        text = format!("{}://{}{}", parts.scheme, netloc, parts.path);
        host = "127.0.0.1".to_string();
    }
    let is_loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if require_loopback && !is_loopback {
        let shown = if host.is_empty() { value } else { &host };
        return Err(format!(
            "mihomo external-controller must be loopback; refusing {}",
            py_repr_str(shown)
        ));
    }
    let base_url = text.trim_end_matches('/').to_string();
    Ok(json!({
        "url": text,
        "base_url": base_url,
        "host": host,
        "is_loopback": is_loopback,
    }))
}

#[derive(Clone, Copy)]
struct V4Cidr {
    net: u32,
    mask: u32,
}

impl V4Cidr {
    const fn new(octets: [u8; 4], prefix: u8) -> Self {
        let ip = u32::from_be_bytes(octets);
        let mask = if prefix == 0 {
            0
        } else if prefix >= 32 {
            u32::MAX
        } else {
            u32::MAX << (32 - prefix)
        };
        Self {
            net: ip & mask,
            mask,
        }
    }

    fn contains(self, ip: &Ipv4Addr) -> bool {
        (u32::from(*ip) & self.mask) == self.net
    }
}

#[derive(Clone, Copy)]
struct V6Cidr {
    net: u128,
    mask: u128,
}

impl V6Cidr {
    const fn new(segments: [u16; 8], prefix: u8) -> Self {
        let ip = u128::from_be_bytes([
            (segments[0] >> 8) as u8,
            segments[0] as u8,
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
            (segments[3] >> 8) as u8,
            segments[3] as u8,
            (segments[4] >> 8) as u8,
            segments[4] as u8,
            (segments[5] >> 8) as u8,
            segments[5] as u8,
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ]);
        let mask = if prefix == 0 {
            0
        } else if prefix >= 128 {
            u128::MAX
        } else {
            u128::MAX << (128 - prefix)
        };
        Self {
            net: ip & mask,
            mask,
        }
    }

    fn contains(self, ip: &Ipv6Addr) -> bool {
        (u128::from(*ip) & self.mask) == self.net
    }
}

fn ipv4_non_external_nets() -> &'static [V4Cidr] {
    const NETS: &[V4Cidr] = &[
        V4Cidr::new([0, 0, 0, 0], 8),
        V4Cidr::new([10, 0, 0, 0], 8),
        V4Cidr::new([127, 0, 0, 0], 8),
        V4Cidr::new([169, 254, 0, 0], 16),
        V4Cidr::new([172, 16, 0, 0], 12),
        V4Cidr::new([192, 0, 0, 0], 29),
        V4Cidr::new([192, 0, 0, 170], 31),
        V4Cidr::new([192, 0, 2, 0], 24),
        V4Cidr::new([192, 168, 0, 0], 16),
        V4Cidr::new([198, 18, 0, 0], 15),
        V4Cidr::new([198, 51, 100, 0], 24),
        V4Cidr::new([203, 0, 113, 0], 24),
        V4Cidr::new([240, 0, 0, 0], 4),
        V4Cidr::new([255, 255, 255, 255], 32),
    ];
    NETS
}

fn ipv6_non_external_nets() -> &'static [V6Cidr] {
    const NETS: &[V6Cidr] = &[
        V6Cidr::new([0, 0, 0, 0, 0, 0, 0, 1], 128),
        V6Cidr::new([0, 0, 0, 0, 0, 0, 0, 0], 128),
        V6Cidr::new([0, 0, 0, 0, 0, 0xffff, 0, 0], 96),
        V6Cidr::new([0x0100, 0, 0, 0, 0, 0, 0, 0], 64),
        V6Cidr::new([0x2001, 0, 0, 0, 0, 0, 0, 0], 23),
        V6Cidr::new([0x2001, 2, 0, 0, 0, 0, 0, 0], 48),
        V6Cidr::new([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32),
        V6Cidr::new([0x2001, 0x0010, 0, 0, 0, 0, 0, 0], 28),
        V6Cidr::new([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7),
        V6Cidr::new([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),
    ];
    NETS
}

fn is_host_external(host: &str) -> bool {
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home")
    {
        return false;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => !ipv4_non_external_nets().iter().any(|net| net.contains(&v4)),
        Ok(IpAddr::V6(v6)) => !ipv6_non_external_nets().iter().any(|net| net.contains(&v6)),
        Err(_) => host.contains('.'),
    }
}

fn classify_egress_url(url: &str) -> Value {
    let parts = split_url_like_python(url);
    let mapped_scheme = match parts.scheme.as_str() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    };
    let host = parts.hostname.clone();
    let origin = if host.is_empty() {
        String::new()
    } else {
        let authority = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let port = match parts.port {
            Some(p) if p != 0 => p,
            _ => {
                if mapped_scheme == "https" {
                    443
                } else {
                    80
                }
            }
        };
        format!("{mapped_scheme}://{authority}:{port}")
    };

    let (http_url, http_url_error) = if matches!(mapped_scheme, "http" | "https") {
        let path = if parts.path.is_empty() {
            "/"
        } else {
            &parts.path
        };
        (
            Some(format!("{mapped_scheme}://{}{path}", parts.netloc)),
            None,
        )
    } else {
        (
            None,
            Some(format!(
                "{} is not an HTTP(S)/WebSocket target",
                py_repr_str(url)
            )),
        )
    };

    let is_external = is_host_external(&host);
    json!({
        "origin": origin,
        "host": host,
        "http_url": http_url,
        "http_url_error": http_url_error,
        "is_external": is_external,
    })
}

// ── /proc argv parsing & config extraction ────────────────────────────

fn parse_mihomo_argv(argv: &[String]) -> Option<String> {
    let mut directory = String::new();
    let mut config = String::new();
    let mut index = 0usize;
    while index < argv.len() {
        let arg = &argv[index];
        if (arg == "-d" || arg == "--directory") && index + 1 < argv.len() {
            directory = argv[index + 1].clone();
            index += 2;
            continue;
        }
        if (arg == "-f" || arg == "--config") && index + 1 < argv.len() {
            config = argv[index + 1].clone();
            index += 2;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--directory=") {
            directory = rest.to_string();
        } else if let Some(rest) = arg.strip_prefix("--config=") {
            config = rest.to_string();
        }
        index += 1;
    }
    if !config.is_empty() {
        if Path::new(&config).is_absolute() || directory.is_empty() {
            return Some(config);
        }
        return Some(
            Path::new(&directory)
                .join(&config)
                .to_string_lossy()
                .into_owned(),
        );
    }
    if !directory.is_empty() {
        return Some(
            Path::new(&directory)
                .join("config.yaml")
                .to_string_lossy()
                .into_owned(),
        );
    }
    None
}

fn discover_mihomo_configs() -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u64>() else {
            continue;
        };
        let cmdline_path = entry.path().join("cmdline");
        let Ok(mut file) = File::open(&cmdline_path) else {
            continue;
        };
        let mut buf = Vec::new();
        if file.by_ref().take(65_536).read_to_end(&mut buf).is_err() {
            continue;
        }
        let argv: Vec<String> = buf
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        if argv.is_empty() {
            continue;
        }
        let exe = Path::new(&argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !MIHOMO_BINARIES.contains(&exe) {
            continue;
        }
        if let Some(config_path) = parse_mihomo_argv(&argv[1..]) {
            found.push(json!({ "pid": pid, "config_path": config_path }));
        }
    }
    found
}

fn extract_controller_from_config(config: &Value) -> Value {
    let Some(obj) = config.as_object() else {
        return json!({ "found": false });
    };
    let external = value_as_str(obj.get("external-controller"));
    let external_trimmed = external.trim();
    if external_trimmed.is_empty() {
        return json!({ "found": false });
    }
    let Ok(norm) = normalize_controller_url(external_trimmed, false) else {
        return json!({ "found": false });
    };
    let is_loopback = norm
        .get("is_loopback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_loopback {
        return json!({ "found": false });
    }
    let base_url = norm
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let secret = value_as_str(obj.get("secret"));
    json!({
        "found": true,
        "base_url": base_url,
        "secret": secret,
    })
}

// ── Rule matching & proxy rotation logic ──────────────────────────────

fn rule_matches_host(rule: &Value, host: &str, allow_regex: bool) -> bool {
    let kind = value_as_str(rule.get("type"));
    let payload_raw = value_as_str(rule.get("payload"));
    let payload_trimmed = payload_raw.trim();
    match kind.as_str() {
        "Domain" => host == payload_trimmed.to_ascii_lowercase(),
        "DomainSuffix" => {
            let suffix = payload_trimmed.to_ascii_lowercase();
            !suffix.is_empty()
                && (host == suffix
                    || (host.len() > suffix.len()
                        && host.ends_with(&suffix)
                        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'))
        }
        "DomainKeyword" => {
            let kw = payload_trimmed.to_ascii_lowercase();
            !kw.is_empty() && host.contains(&kw)
        }
        "DomainRegex" if allow_regex => Regex::new(payload_trimmed)
            .map(|re| re.is_match(host))
            .unwrap_or(false),
        "Match" => true,
        _ => false,
    }
}

fn resolve_target_rule(target_url: &str, rules: &[Value]) -> Value {
    let host = split_url_like_python(target_url).hostname;
    if host.is_empty() {
        return json!({
            "ok": false,
            "error": format!("target has no host: {}", py_repr_str(target_url)),
        });
    }
    for rule in rules {
        let kind = value_as_str(rule.get("type"));
        if IP_RULE_TYPES.contains(&kind.as_str()) {
            return json!({
                "ok": false,
                "error": format!(
                    "target {} routing depends on an IP rule ({kind}); pass --group explicitly",
                    py_repr_str(&host)
                ),
            });
        }
        if !ROTATION_HANDLED_RULE_TYPES.contains(&kind.as_str()) {
            return json!({
                "ok": false,
                "error": format!(
                    "target {} routing depends on unsupported rule type {}; pass --group explicitly",
                    py_repr_str(&host),
                    py_repr_str(&kind)
                ),
            });
        }
        if !rule_matches_host(rule, &host, false) {
            continue;
        }
        let proxy = value_as_str(rule.get("proxy"));
        let upper = proxy.to_ascii_uppercase();
        if proxy.is_empty() || DIRECT_OR_REJECT_PROXIES.contains(&upper.as_str()) {
            let shown = if proxy.is_empty() { "no proxy" } else { &proxy };
            return json!({
                "ok": false,
                "error": format!(
                    "target {} is routed to {shown}; there is no selector node to rotate",
                    py_repr_str(&host)
                ),
            });
        }
        return json!({
            "ok": true,
            "host": host,
            "proxy": proxy,
        });
    }
    json!({
        "ok": false,
        "error": format!("no mihomo rule matches target host {}", py_repr_str(&host)),
    })
}

fn validate_selector_group(host: &str, proxy: &str, group_info: &Value) -> Value {
    let group_type = value_as_str(group_info.get("type"));
    if group_type != "Selector" {
        let shown_type = match group_info.get("type") {
            None | Some(Value::Null) => "None".to_string(),
            Some(_) => group_type,
        };
        return json!({
            "ok": false,
            "error": format!(
                "target {} is routed to {} ({shown_type}); only a Selector group can be pinned to a verified node",
                py_repr_str(host),
                py_repr_str(proxy)
            ),
        });
    }
    if !value_is_truthy(group_info.get("all")) {
        return json!({
            "ok": false,
            "error": format!("proxy group {} has no members", py_repr_str(proxy)),
        });
    }
    json!({ "ok": true })
}

fn filter_leaf_candidates(
    proxies: &Value,
    group_info: &Value,
    previous: Option<&str>,
) -> Vec<String> {
    let Some(members) = group_info.get("all").and_then(Value::as_array) else {
        return Vec::new();
    };
    let proxy_map = proxies.as_object();
    let mut out = Vec::new();
    for item in members {
        let Some(name) = item.as_str() else {
            continue;
        };
        if previous.is_some_and(|prev| prev == name) {
            continue;
        }
        let info = proxy_map.and_then(|m| m.get(name));
        let has_nested = info.is_some_and(|i| value_is_truthy(i.get("all")));
        let upper = name.to_ascii_uppercase();
        if has_nested || DIRECT_OR_REJECT_PROXIES.contains(&upper.as_str()) {
            continue;
        }
        let kind = info
            .map(|i| value_as_str(i.get("type")))
            .unwrap_or_default();
        if GROUP_TYPES.contains(&kind.as_str()) {
            continue;
        }
        out.push(name.to_string());
    }
    out
}

fn format_rotation_report(report: &Value) -> Value {
    let target_url = value_as_str(report.get("target_url"));
    let group = value_as_str(report.get("group"));
    let previous = value_as_str(report.get("previous"));
    let dry_run = report
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chosen = value_as_str(report.get("chosen"));
    let last_applied = value_as_str(report.get("last_applied"));
    let applied = report
        .get("applied")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verified = report
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rolled_back = report
        .get("rolled_back")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let skipped_reason = value_as_str(report.get("skipped_reason"));
    let failure = value_as_str(report.get("failure"));

    let ok = if !failure.is_empty() {
        false
    } else if applied {
        verified
    } else {
        !chosen.is_empty()
    };
    let would_apply = dry_run && !chosen.is_empty() && !applied && skipped_reason.is_empty();

    let latency_suffix = |probe: &Value| -> String {
        match probe.get("latency_ms").and_then(Value::as_f64) {
            Some(ms) if ms != 0.0 => format!(" ({} ms)", ms as i64),
            _ => String::new(),
        }
    };

    let summary = if skipped_reason == "current_healthy" {
        let latency = report
            .get("current_probe")
            .filter(|v| !v.is_null())
            .map(&latency_suffix)
            .unwrap_or_default();
        format!(
            "Proxy group {} already works for {target_url} via {}{latency}; no change.",
            py_repr_str(&group),
            py_repr_str(&previous)
        )
    } else if !failure.is_empty() {
        let mut lines = vec![format!(
            "Proxy rotation FAILED for {target_url} (group {}): {failure}.",
            py_repr_str(&group)
        )];
        if let Some(cp) = report.get("current_probe").filter(|v| v.is_object()) {
            let name = value_as_str(cp.get("node").or_else(|| cp.get("name")));
            let cp_ok = cp.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let detail_raw = value_as_str(cp.get("detail"));
            let detail = if detail_raw.is_empty() {
                String::new()
            } else {
                format!(" \u{2014} {detail_raw}")
            };
            lines.push(format!(
                "  current {}: {}{detail}",
                py_repr_str(&name),
                if cp_ok { "ok" } else { "failed" }
            ));
        }
        if let Some(probes) = report.get("probes").and_then(Value::as_array) {
            for probe in probes {
                let name = value_as_str(probe.get("node").or_else(|| probe.get("name")));
                let p_ok = probe.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let detail_raw = value_as_str(probe.get("detail"));
                let detail = if detail_raw.is_empty() {
                    String::new()
                } else {
                    format!(" \u{2014} {detail_raw}")
                };
                let latency = latency_suffix(probe);
                lines.push(format!(
                    "  tried {}: {}{latency}{detail}",
                    py_repr_str(&name),
                    if p_ok { "ok" } else { "failed" }
                ));
            }
        }
        if let Some(attempts) = report
            .get("verification_attempts")
            .and_then(Value::as_array)
        {
            for attempt in attempts {
                let node = value_as_str(attempt.get("node"));
                let a_ver = attempt
                    .get("verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let detail_raw = value_as_str(attempt.get("detail"));
                let detail = if detail_raw.is_empty() {
                    String::new()
                } else {
                    format!(" \u{2014} {detail_raw}")
                };
                lines.push(format!(
                    "  end-to-end {}: {}{detail}",
                    py_repr_str(&node),
                    if a_ver { "passed" } else { "failed" }
                ));
            }
        }
        if rolled_back {
            lines.push(format!("  rolled back to {}.", py_repr_str(&previous)));
        } else if !last_applied.is_empty() {
            lines.push(format!(
                "  current selection may still be {}.",
                py_repr_str(&last_applied)
            ));
        } else {
            lines.push(format!(
                "  current selection remains {}.",
                py_repr_str(&previous)
            ));
        }
        lines.join("\n")
    } else {
        let mut latency = String::new();
        if let Some(probes) = report.get("probes").and_then(Value::as_array) {
            if let Some(hit) = probes
                .iter()
                .find(|p| value_as_str(p.get("node").or_else(|| p.get("name"))) == chosen)
            {
                if let Some(ms) = hit.get("latency_ms").and_then(Value::as_f64) {
                    if ms != 0.0 {
                        latency = format!(" (node probe {} ms)", ms as i64);
                    }
                }
            }
        }
        if would_apply {
            format!(
                "Proxy rotation dry-run for {target_url}: current {} failed; would switch group {} to {}{latency}. No change made.",
                py_repr_str(&previous),
                py_repr_str(&group),
                py_repr_str(&chosen)
            )
        } else {
            format!(
                "Proxy rotation switched group {} from {} to {}{latency}; end-to-end verification passed.",
                py_repr_str(&group),
                py_repr_str(&previous),
                py_repr_str(&chosen)
            )
        }
    };

    let probe_to_dict = |probe: &Value| -> Value {
        json!({
            "node": value_as_str(probe.get("node").or_else(|| probe.get("name"))),
            "ok": probe.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "latency_ms": probe.get("latency_ms").cloned().unwrap_or(Value::Null),
            "detail": value_as_str(probe.get("detail")),
        })
    };
    let current_probe_dict = report
        .get("current_probe")
        .filter(|v| v.is_object())
        .map(&probe_to_dict)
        .unwrap_or(Value::Null);
    let probes_dicts: Vec<Value> = report
        .get("probes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(&probe_to_dict).collect())
        .unwrap_or_default();
    let as_dict = json!({
        "target_url": target_url,
        "group": group,
        "controller": value_as_str(report.get("controller")),
        "probe_url": value_as_str(report.get("probe_url")),
        "previous": previous,
        "current_probe": current_probe_dict,
        "dry_run": dry_run,
        "probes": probes_dicts,
        "verification_attempts": report.get("verification_attempts").cloned().unwrap_or_else(|| json!([])),
        "chosen": chosen,
        "last_applied": last_applied,
        "would_apply": would_apply,
        "applied": applied,
        "verified": verified,
        "rolled_back": rolled_back,
        "skipped_reason": skipped_reason,
        "failure": failure,
        "verification_detail": value_as_str(report.get("verification_detail")),
    });

    json!({
        "ok": ok,
        "would_apply": would_apply,
        "summary": summary,
        "as_dict": as_dict,
    })
}

// ── Local proxy (machine egress) logic ────────────────────────────────

fn egress_match_rules(rules: &[Value], proxies: &Value, host: &str) -> Value {
    let mut uncertain = false;
    let mut matched: Option<Value> = None;
    for (index, rule) in rules.iter().enumerate() {
        let kind = value_as_str(rule.get("type"));
        if !SIMPLE_RULE_TYPES.contains(&kind.as_str()) {
            uncertain = true;
            continue;
        }
        if !rule_matches_host(rule, host, true) {
            continue;
        }
        let rule_index = rule
            .get("index")
            .and_then(Value::as_i64)
            .unwrap_or(index as i64);
        matched = Some(json!({
            "index": rule_index,
            "type": kind,
            "payload": value_as_str(rule.get("payload")),
            "proxy": value_as_str(rule.get("proxy")),
            "uncertain": uncertain,
        }));
        break;
    }

    let mut fallback_group = String::new();
    for rule in rules.iter().rev() {
        if value_as_str(rule.get("type")) != "Match" {
            continue;
        }
        let proxy = value_as_str(rule.get("proxy"));
        let upper = proxy.to_ascii_uppercase();
        fallback_group = if EGRESS_GROUP_DIRECT.contains(&upper.as_str()) {
            String::new()
        } else {
            proxy
        };
        break;
    }

    let group = matched
        .as_ref()
        .map(|m| {
            let proxy = value_as_str(m.get("proxy"));
            let upper = proxy.to_ascii_uppercase();
            if upper == "DIRECT" || EGRESS_GROUP_REJECT.contains(&upper.as_str()) {
                String::new()
            } else {
                proxy
            }
        })
        .unwrap_or_default();

    let proxy_map = proxies.as_object();
    let group_obj = if !group.is_empty() {
        proxy_map
            .and_then(|m| m.get(&group))
            .and_then(Value::as_object)
    } else {
        None
    };
    let group_type = group_obj
        .map(|o| value_as_str(o.get("type")))
        .unwrap_or_default();

    let can_probe = |name: &str| -> bool {
        if name.is_empty() {
            return false;
        }
        let upper = name.to_ascii_uppercase();
        if EGRESS_GROUP_DIRECT.contains(&upper.as_str()) {
            return false;
        }
        proxy_map
            .and_then(|m| m.get(name))
            .and_then(Value::as_object)
            .is_some_and(|o| !o.is_empty())
    };

    let should_probe_group = can_probe(&group);
    let should_probe_fallback =
        !fallback_group.is_empty() && fallback_group != group && can_probe(&fallback_group);

    json!({
        "rule": matched,
        "group": group,
        "group_type": group_type,
        "fallback_group": fallback_group,
        "should_probe_group": should_probe_group,
        "should_probe_fallback": should_probe_fallback,
    })
}

fn format_probe_detail(verdict: &str, ok: bool, latency_ms: Option<f64>) -> String {
    let latency = match latency_ms {
        Some(ms) if ms != 0.0 => format!(" {} ms", ms as i64),
        _ => String::new(),
    };
    let head = if !verdict.is_empty() {
        verdict
    } else if ok {
        "ok"
    } else {
        "failed"
    };
    format!("{head}{latency}")
}

fn egress_evaluate_explanation(payload: &Value) -> Value {
    let rule = payload.get("rule").filter(|v| v.is_object());
    let rule_proxy_upper = rule
        .map(|r| value_as_str(r.get("proxy")).to_ascii_uppercase())
        .unwrap_or_default();
    let rule_direct = rule.is_some() && rule_proxy_upper == "DIRECT";
    let rule_reject = rule.is_some() && EGRESS_GROUP_REJECT.contains(&rule_proxy_upper.as_str());

    let direct_ok = payload
        .get("direct_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let direct_verdict = value_as_str(payload.get("direct_verdict"));
    let direct_latency_ms = payload.get("direct_latency_ms").and_then(Value::as_f64);
    let direct_detail = format_probe_detail(&direct_verdict, direct_ok, direct_latency_ms);

    let group = value_as_str(payload.get("group"));
    let group_probed = payload
        .get("group_probed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let group_ok = group_probed
        && payload
            .get("group_ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let group_probe_detail = value_as_str(payload.get("group_probe_detail"));
    let group_detail = if group.is_empty() {
        String::new()
    } else if group_ok {
        "ok".to_string()
    } else if group_probed {
        group_probe_detail
    } else {
        "unknown proxy".to_string()
    };

    let fallback_group = value_as_str(payload.get("fallback_group"));
    let fallback_probed = payload
        .get("fallback_probed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_ok = fallback_probed
        && payload
            .get("fallback_ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let fallback_probe_detail = value_as_str(payload.get("fallback_probe_detail"));
    let fallback_detail = if fallback_group.is_empty() || fallback_group == group {
        String::new()
    } else if fallback_ok {
        "ok".to_string()
    } else if fallback_probed {
        fallback_probe_detail
    } else {
        "not a group".to_string()
    };

    let verdict = if rule_reject {
        "rule_rejected"
    } else if group_ok {
        "proxy_ok"
    } else if rule_direct && !direct_ok {
        if fallback_ok {
            "rule_direct_dead"
        } else {
            "direct_dead"
        }
    } else if direct_ok && group.is_empty() {
        "direct_ok"
    } else if fallback_ok {
        "fallback_available"
    } else {
        "no_working_egress"
    };

    let head = if let Some(r) = rule {
        let index = r.get("index").and_then(Value::as_i64).unwrap_or(0);
        let rtype = value_as_str(r.get("type"));
        let rpayload = value_as_str(r.get("payload"));
        let rproxy = value_as_str(r.get("proxy"));
        let uncertain = r.get("uncertain").and_then(Value::as_bool).unwrap_or(false);
        let suffix = if uncertain {
            " (a prior rule type was not evaluated)"
        } else {
            ""
        };
        format!(
            "rule {index} {rtype} {} sends it to {}{suffix}",
            py_repr_str(&rpayload),
            py_repr_str(&rproxy)
        )
    } else {
        "no decidable proxy rule matches this host".to_string()
    };

    let mut parts = vec![
        head,
        format!(
            "direct: {}",
            if direct_detail.is_empty() {
                "not probed"
            } else {
                &direct_detail
            }
        ),
    ];
    if !group.is_empty() {
        parts.push(format!(
            "group {}: {}",
            py_repr_str(&group),
            if group_detail.is_empty() {
                "not probed"
            } else {
                &group_detail
            }
        ));
    }
    if !fallback_group.is_empty() && fallback_group != group {
        parts.push(format!(
            "group {}: {}",
            py_repr_str(&fallback_group),
            if fallback_detail.is_empty() {
                "not probed"
            } else {
                &fallback_detail
            }
        ));
    }
    let detail = parts.join("; ");
    let should_provision_listener =
        !direct_ok && !fallback_group.is_empty() && fallback_ok && !rule_reject;

    json!({
        "direct_detail": direct_detail,
        "group_ok": group_ok,
        "group_detail": group_detail,
        "fallback_ok": fallback_ok,
        "fallback_detail": fallback_detail,
        "verdict": verdict,
        "detail": detail,
        "should_provision_listener": should_provision_listener,
    })
}

fn egress_finalize_repair(payload: &Value) -> Value {
    let target_url = value_as_str(payload.get("target_url"));
    let controller = value_as_str(payload.get("controller"));
    let rule = payload
        .get("rule")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    let group = value_as_str(payload.get("group"));
    let fallback_group = value_as_str(payload.get("fallback_group"));
    let direct_ok = payload
        .get("direct_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let group_ok = payload
        .get("group_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_ok = payload
        .get("fallback_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let listener = payload
        .get("listener")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verified = payload
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explanation_verdict = value_as_str(payload.get("explanation_verdict"));

    let verdict = if verified {
        "repaired".to_string()
    } else if listener {
        "listener_unverified".to_string()
    } else {
        explanation_verdict
    };

    let mut parts = vec![format!("{target_url} via {controller}")];
    if let Some(r) = rule {
        let rtype = match r.get("type") {
            None | Some(Value::Null) => "None".to_string(),
            Some(v) => value_as_str(Some(v)),
        };
        let rpayload = match r.get("payload") {
            None | Some(Value::Null) => "None".to_string(),
            Some(v) => py_repr_str(&value_as_str(Some(v))),
        };
        let rproxy = match r.get("proxy") {
            None | Some(Value::Null) => "None".to_string(),
            Some(v) => py_repr_str(&value_as_str(Some(v))),
        };
        parts.push(format!("rule {rtype} {rpayload} -> {rproxy}"));
    }
    parts.push(format!("direct={}", if direct_ok { "ok" } else { "dead" }));
    parts.push(format!(
        "group {}={}",
        if group.is_empty() { "-" } else { &group },
        if group_ok { "ok" } else { "dead" }
    ));
    parts.push(format!(
        "fallback {}={}",
        if fallback_group.is_empty() {
            "-"
        } else {
            &fallback_group
        },
        if fallback_ok { "ok" } else { "dead" }
    ));
    if listener {
        parts.push(
            if verified {
                "listener provisioned"
            } else {
                "listener unverified"
            }
            .to_string(),
        );
    }

    json!({
        "verdict": verdict,
        "summary": parts.join("; "),
    })
}

fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn egress_transform_config(payload: &Value) -> ProxyControlResult<Value> {
    let config = payload
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| "config must be a mapping".to_string())?;
    let listener_name = payload
        .get("listener_name")
        .and_then(Value::as_str)
        .unwrap_or("tofu-egress");
    let listen_address = payload
        .get("listen_address")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    let listener_port = payload
        .get("listener_port")
        .and_then(Value::as_u64)
        .unwrap_or(17895);
    let default_url = payload
        .get("default_listener_url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("http://{listen_address}:{listener_port}"));

    let mut listener_url = default_url;
    if let Some(auth_list) = config.get("authentication").and_then(Value::as_array) {
        for entry in auth_list {
            if let Some(s) = entry.as_str() {
                if let Some((user, password)) = s.split_once(':') {
                    listener_url = format!(
                        "http://{}:{}@{listen_address}:{listener_port}",
                        percent_encode_component(user),
                        percent_encode_component(password)
                    );
                    break;
                }
            }
        }
    }

    let group = payload.get("group").and_then(Value::as_str).unwrap_or("");
    let updated_config = if group.is_empty() {
        Value::Null
    } else {
        let mut cloned = config.clone();
        let mut listeners: Vec<Value> = config
            .get("listeners")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        item.as_object().is_some_and(|m| {
                            m.get("name").and_then(Value::as_str) != Some(listener_name)
                        })
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        listeners.push(json!({
            "name": listener_name,
            "type": "mixed",
            "listen": listen_address,
            "port": listener_port,
            "proxy": group,
        }));
        cloned.insert("listeners".to_string(), Value::Array(listeners));
        Value::Object(cloned)
    };

    Ok(json!({
        "listener_url": listener_url,
        "updated_config": updated_config,
    }))
}

fn egress_extract_runtime_restore(payload: &Value) -> Value {
    let mut selections = Map::new();
    if let Some(proxies) = payload.get("proxies").and_then(Value::as_object) {
        for (name, info) in proxies {
            if let Some(obj) = info.as_object() {
                if value_as_str(obj.get("type")) == "Selector" && value_is_truthy(obj.get("now")) {
                    selections.insert(name.clone(), Value::String(value_as_str(obj.get("now"))));
                }
            }
        }
    }
    let mut patch_fields = Map::new();
    if let Some(runtime) = payload.get("runtime").and_then(Value::as_object) {
        if let Some(mode) = runtime.get("mode") {
            if value_is_truthy(Some(mode)) {
                patch_fields.insert("mode".to_string(), mode.clone());
            }
        }
        if let Some(log_level) = runtime.get("log-level") {
            if value_is_truthy(Some(log_level)) {
                patch_fields.insert("log-level".to_string(), log_level.clone());
            }
        }
    }
    json!({
        "selections": Value::Object(selections),
        "patch_fields": Value::Object(patch_fields),
    })
}

// ── RPC dispatch ──────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> ProxyControlResult<Option<Value>> {
    match op {
        "http_transport.normalize_controller_url" => {
            let value = value_as_str(payload.get("value"));
            let require_loopback = payload
                .get("require_loopback")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Some(normalize_controller_url(&value, require_loopback)?))
        }
        "http_transport.proxy_format_error" => {
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("one_line");
            let text = match kind {
                "short_probe_error" => short_probe_error(&value_as_str(payload.get("value"))),
                "verification_detail" => {
                    let verified = payload
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let verdict = value_as_str(payload.get("verdict"));
                    let status = payload.get("status").and_then(Value::as_i64).unwrap_or(0);
                    let latency = payload
                        .get("latency_ms")
                        .and_then(Value::as_f64)
                        .map(|ms| if ms != 0.0 { ms as i64 } else { 0 })
                        .unwrap_or(0);
                    let label = if !verdict.is_empty() {
                        verdict
                    } else if verified {
                        "ok".to_string()
                    } else {
                        "failed".to_string()
                    };
                    one_line(&format!(
                        "verdict={label} status={status} latency_ms={latency}"
                    ))
                }
                _ => one_line(&value_as_str(payload.get("value"))),
            };
            Ok(Some(json!({ "text": text })))
        }
        "http_transport.parse_mihomo_argv" => {
            let argv: Vec<String> = payload
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| value_as_str(Some(v))).collect())
                .unwrap_or_default();
            Ok(Some(json!({ "config_path": parse_mihomo_argv(&argv) })))
        }
        "http_transport.discover_mihomo_configs" => {
            Ok(Some(json!({ "configs": discover_mihomo_configs() })))
        }
        "http_transport.extract_controller_from_config" => {
            let config = payload.get("config").unwrap_or(&Value::Null);
            Ok(Some(extract_controller_from_config(config)))
        }
        "http_transport.resolve_target_rule" => {
            let target_url = value_as_str(payload.get("target_url"));
            let rules = payload
                .get("rules")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Some(resolve_target_rule(&target_url, rules)))
        }
        "http_transport.validate_selector_group" => {
            let host = value_as_str(payload.get("host"));
            let proxy = value_as_str(payload.get("proxy"));
            let group_info = payload.get("group_info").unwrap_or(&Value::Null);
            Ok(Some(validate_selector_group(&host, &proxy, group_info)))
        }
        "http_transport.filter_leaf_candidates" => {
            let proxies = payload.get("proxies").unwrap_or(&Value::Null);
            let group_info = payload.get("group_info").unwrap_or(&Value::Null);
            let previous = payload.get("previous").and_then(Value::as_str);
            Ok(Some(json!({
                "candidates": filter_leaf_candidates(proxies, group_info, previous),
            })))
        }
        "http_transport.rotation_report_format" => Ok(Some(format_rotation_report(payload))),
        "http_transport.egress_classify_url" => {
            let url = value_as_str(payload.get("url"));
            Ok(Some(classify_egress_url(&url)))
        }
        "http_transport.egress_match_rules" => {
            let host = value_as_str(payload.get("host"));
            let rules = payload
                .get("rules")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let proxies = payload.get("proxies").unwrap_or(&Value::Null);
            Ok(Some(egress_match_rules(rules, proxies, &host)))
        }
        "http_transport.egress_evaluate_explanation" => {
            Ok(Some(egress_evaluate_explanation(payload)))
        }
        "http_transport.egress_finalize_repair" => Ok(Some(egress_finalize_repair(payload))),
        "http_transport.egress_transform_config" => Ok(Some(egress_transform_config(payload)?)),
        "http_transport.egress_extract_runtime_restore" => {
            Ok(Some(egress_extract_runtime_restore(payload)))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_wildcard_and_rejects_non_loopback() {
        let ok = normalize_controller_url("0.0.0.0:19090", true).unwrap();
        assert_eq!(ok["url"], "http://127.0.0.1:19090");
        assert_eq!(ok["is_loopback"], true);

        let err = normalize_controller_url("http://203.0.113.9:9090", true).unwrap_err();
        assert!(err.contains("must be loopback"));
    }

    #[test]
    fn classifies_external_and_private_urls() {
        assert_eq!(
            classify_egress_url("https://example.com/a")["is_external"],
            true
        );
        assert_eq!(
            classify_egress_url("http://127.0.0.1:8080")["is_external"],
            false
        );
        assert_eq!(
            classify_egress_url("http://192.168.1.5/x")["is_external"],
            false
        );
        assert_eq!(
            classify_egress_url("http://10.0.0.1/x")["is_external"],
            false
        );
        assert_eq!(
            classify_egress_url("http://box.local/x")["is_external"],
            false
        );
        assert_eq!(
            classify_egress_url("wss://openws.work.weixin.qq.com/ws?k=1")["http_url"],
            "https://openws.work.weixin.qq.com/ws"
        );
        assert_eq!(
            classify_egress_url("https://example.com/a")["origin"],
            "https://example.com:443"
        );
    }

    #[test]
    fn resolves_rules_and_rejects_ip_or_unknown_rules() {
        let rules = vec![
            json!({"type": "DomainSuffix", "payload": "chatgpt.com", "proxy": "AI订阅"}),
            json!({"type": "Match", "payload": "", "proxy": "DIRECT"}),
        ];
        let res = resolve_target_rule("https://chatgpt.com/", &rules);
        assert_eq!(res["ok"], true);
        assert_eq!(res["proxy"], "AI订阅");

        let ip_rules = vec![json!({"type": "GeoIP", "payload": "CN", "proxy": "DIRECT"})];
        let res2 = resolve_target_rule("https://chatgpt.com/", &ip_rules);
        assert_eq!(res2["ok"], false);
        assert!(res2["error"].as_str().unwrap().contains("IP rule"));
    }

    #[test]
    fn injects_listener_and_encodes_auth() {
        let out = egress_transform_config(&json!({
            "config": {
                "mixed-port": 17890,
                "authentication": ["tofu:s3c:ret/x"],
                "listeners": [
                    {"name": "tofu-egress", "port": 17895, "proxy": "OLD"},
                    {"name": "keep-me", "port": 17896, "proxy": "OTHER"}
                ]
            },
            "group": "PROXY",
            "listener_name": "tofu-egress",
            "listen_address": "127.0.0.1",
            "listener_port": 17895,
            "default_listener_url": "http://127.0.0.1:17895"
        }))
        .unwrap();
        assert_eq!(
            out["listener_url"],
            "http://tofu:s3c%3Aret%2Fx@127.0.0.1:17895"
        );
        let listeners = out["updated_config"]["listeners"].as_array().unwrap();
        assert_eq!(listeners.len(), 2);
        assert_eq!(listeners[0]["name"], "keep-me");
        assert_eq!(listeners[1]["name"], "tofu-egress");
        assert_eq!(listeners[1]["proxy"], "PROXY");
    }
}
