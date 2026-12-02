//! Egress proxy IP/hostname validation, DoH parsing, HTTP/CONNECT framing, and launch planning (`rootless_vm/egress_proxy.py`).

use std::collections::HashSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

const QUOTE_EMPTY_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
use serde_json::{json, Value};
use url::{Host, Url};

use crate::error::{OpsError, OpsResult};

use super::common::{expand_user, map_io_err, opt_i64, opt_str, opt_u32, req_str};

const FORBIDDEN_SUFFIXES: &[&str] = &[".localhost", ".local", ".internal", ".home", ".lan"];

pub fn is_global_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let u = u32::from_be_bytes(o);
    // 0.0.0.0/8
    if o[0] == 0 {
        return false;
    }
    // 10.0.0.0/8
    if o[0] == 10 {
        return false;
    }
    // 100.64.0.0/10 (shared address space)
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return false;
    }
    // 127.0.0.0/8 (loopback)
    if o[0] == 127 {
        return false;
    }
    // 169.254.0.0/16 (link-local)
    if o[0] == 169 && o[1] == 254 {
        return false;
    }
    // 172.16.0.0/12
    if o[0] == 172 && (o[1] & 0xf0) == 16 {
        return false;
    }
    // 192.0.0.0/24 (except 192.0.0.9 and 192.0.0.10 per Python 3.12 IANA registry)
    if o[0] == 192 && o[1] == 0 && o[2] == 0 && o[3] != 9 && o[3] != 10 {
        return false;
    }
    // 192.0.2.0/24 (TEST-NET-1)
    if o[0] == 192 && o[1] == 0 && o[2] == 2 {
        return false;
    }
    // 192.168.0.0/16
    if o[0] == 192 && o[1] == 168 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if o[0] == 198 && o[1] == 51 && o[2] == 100 {
        return false;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if o[0] == 203 && o[1] == 0 && o[2] == 113 {
        return false;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved/broadcast)
    if (u & 0xe000_0000) == 0xe000_0000 {
        return false;
    }
    true
}

pub fn is_global_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Multicast ff00::/8
    if (s[0] & 0xff00) == 0xff00 {
        return false;
    }
    // ::/128 (unspecified) and ::1/128 (loopback)
    if ip.is_unspecified() || ip.is_loopback() {
        return false;
    }
    // ::ffff:0:0/96 (IPv4-mapped)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0xffff {
        return false;
    }
    // 64:ff9b:1::/48 (local-use NAT64)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return false;
    }
    // 100::/64 (discard-only)
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    // 2001::/23 (IETF protocol assignments; exceptions match Python 3.12 ipaddress)
    if s[0] == 0x2001 && (s[1] & 0xfe00) == 0 {
        let is_exception = (s[1] == 1
            && s[2] == 0
            && s[3] == 0
            && s[4] == 0
            && s[5] == 0
            && s[6] == 0
            && (s[7] == 1 || s[7] == 2))
            || s[1] == 3
            || (s[1] == 4 && s[2] == 0x0112)
            || (s[1] & 0xfff0) == 0x0020
            || (s[1] & 0xfff0) == 0x0030;
        if !is_exception {
            return false;
        }
    }
    // 2001:db8::/32 (documentation)
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false;
    }
    // 2002::/16 (6to4)
    if s[0] == 0x2002 {
        return false;
    }
    // fc00::/7 (unique local)
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 (link-local)
    if (s[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    true
}

pub fn parse_ip_strip_zone(value: &str) -> Option<IpAddr> {
    let bare = value.split('%').next().unwrap_or(value);
    bare.parse::<IpAddr>().ok()
}

pub fn is_global_address_inner(value: &str) -> bool {
    match parse_ip_strip_zone(value) {
        Some(IpAddr::V4(v4)) => is_global_v4(v4),
        Some(IpAddr::V6(v6)) => is_global_v6(v6),
        None => false,
    }
}

pub fn is_ip_literal_inner(host: &str) -> bool {
    parse_ip_strip_zone(host).is_some()
}

pub fn validated_hostname_inner(host: &str) -> OpsResult<String> {
    if host.is_empty() || host.contains('\0') {
        return Err(OpsError::value_error("invalid destination host"));
    }
    let ascii_host = match parse_ip_strip_zone(host) {
        Some(IpAddr::V6(_)) => {
            return Err(OpsError::permission_error(
                "destination hostname is local or unqualified",
            ));
        }
        Some(IpAddr::V4(v4)) => v4.to_string(),
        None => match Host::parse(host) {
            Ok(Host::Domain(d)) => d,
            Ok(Host::Ipv4(v4)) => v4.to_string(),
            Ok(Host::Ipv6(_)) => {
                return Err(OpsError::permission_error(
                    "destination hostname is local or unqualified",
                ));
            }
            Err(_) => return Err(OpsError::value_error("invalid destination hostname")),
        },
    };
    let lowered = ascii_host.trim_end_matches('.').to_ascii_lowercase();
    if !lowered.contains('.')
        || lowered == "localhost"
        || FORBIDDEN_SUFFIXES.iter().any(|s| lowered.ends_with(s))
    {
        return Err(OpsError::permission_error(
            "destination hostname is local or unqualified",
        ));
    }
    Ok(lowered)
}

fn format_reply_bytes(status: i64, reason: &str) -> Vec<u8> {
    let body = format!("rootless-vm proxy: {reason}\n");
    format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Connection: close\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\r\n\
         {body}",
        body.len()
    )
    .into_bytes()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_authority(value: &str, default_port: Option<u16>) -> OpsResult<(String, u16)> {
    let fake_url = format!("http://{value}");
    let parsed =
        Url::parse(&fake_url).map_err(|_| OpsError::value_error("destination port is invalid"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || value.contains('@') {
        return Err(OpsError::value_error(
            "userinfo is not valid in a CONNECT authority",
        ));
    }
    let Some(host_val) = parsed.host() else {
        return Err(OpsError::value_error("destination host is missing"));
    };
    let host = match host_val {
        Host::Ipv6(v6) => v6.to_string(),
        Host::Ipv4(v4) => v4.to_string(),
        Host::Domain(d) => d.to_string(),
    };
    if host.is_empty() {
        return Err(OpsError::value_error("destination host is missing"));
    }
    // Check explicit port in authority: note Url::port() returns None for default port 80 of http://!
    // Extract explicit port directly from value after host so `:80` is preserved accurately.
    let explicit_port: Option<u16> = if let Some(rest) = value.strip_prefix('[') {
        let close = rest
            .find(']')
            .ok_or_else(|| OpsError::value_error("destination host is missing"))?;
        let after = &rest[close + 1..];
        if after.is_empty() {
            None
        } else if let Some(pstr) = after.strip_prefix(':') {
            let p: u16 = pstr
                .parse()
                .map_err(|_| OpsError::value_error("destination port is invalid"))?;
            Some(p)
        } else {
            return Err(OpsError::value_error("destination port is invalid"));
        }
    } else if let Some((_, pstr)) = value.rsplit_once(':') {
        let p: u16 = pstr
            .parse()
            .map_err(|_| OpsError::value_error("destination port is invalid"))?;
        Some(p)
    } else {
        None
    };
    let port = explicit_port
        .or(default_port)
        .ok_or_else(|| OpsError::value_error("destination port is required"))?;
    Ok((host, port))
}

pub fn op_egress_is_global_address(payload: &Value) -> OpsResult<Value> {
    let val = req_str(payload, "value")?;
    Ok(Value::Bool(is_global_address_inner(val)))
}

pub fn op_egress_is_ip_literal(payload: &Value) -> OpsResult<Value> {
    let host = req_str(payload, "host")?;
    Ok(Value::Bool(is_ip_literal_inner(host)))
}

pub fn op_egress_validated_hostname(payload: &Value) -> OpsResult<Value> {
    let host = req_str(payload, "host")?;
    Ok(Value::String(validated_hostname_inner(host)?))
}

pub fn op_egress_doh_plan(payload: &Value) -> OpsResult<Value> {
    let host = req_str(payload, "host")?;
    if let Some(ip) = parse_ip_strip_zone(host) {
        let canonical = ip.to_string();
        if !is_global_address_inner(&canonical) {
            return Err(OpsError::permission_error(
                "destination is not a public address",
            ));
        }
        return Ok(json!({
            "kind": "literal",
            "ip": canonical,
            "is_v6": ip.is_ipv6(),
        }));
    }
    let ascii_host = validated_hostname_inner(host)?;
    let encoded: String = utf8_percent_encode(&ascii_host, QUOTE_EMPTY_SAFE).to_string();
    let urls = vec![
        format!("https://cloudflare-dns.com/dns-query?name={encoded}&type=A"),
        format!("https://cloudflare-dns.com/dns-query?name={encoded}&type=AAAA"),
    ];
    Ok(json!({
        "kind": "query",
        "hostname": ascii_host,
        "urls": urls,
    }))
}

pub fn op_egress_parse_doh(payload: &Value) -> OpsResult<Value> {
    let responses = payload
        .get("responses")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::os_error("public DNS-over-HTTPS resolution failed"))?;
    let mut addresses: Vec<String> = Vec::new();
    for resp in responses {
        let Some(obj) = resp.as_object() else {
            continue;
        };
        if obj.get("Status").and_then(Value::as_i64) != Some(0) {
            continue;
        }
        if let Some(answers) = obj.get("Answer").and_then(Value::as_array) {
            for answer in answers {
                let Some(aobj) = answer.as_object() else {
                    continue;
                };
                let rtype = aobj.get("type").and_then(Value::as_i64).unwrap_or(-1);
                if matches!(rtype, 1 | 28) {
                    if let Some(data) = aobj.get("data").and_then(Value::as_str) {
                        addresses.push(data.to_string());
                    }
                }
            }
        }
    }
    if addresses.is_empty() {
        return Err(OpsError::os_error(
            "public DNS-over-HTTPS resolution failed",
        ));
    }
    if addresses.iter().any(|addr| !is_global_address_inner(addr)) {
        return Err(OpsError::permission_error(
            "destination resolves to a non-public address",
        ));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for addr in addresses {
        if !seen.insert(addr.clone()) {
            continue;
        }
        let parsed = addr
            .parse::<IpAddr>()
            .map_err(|_| OpsError::os_error("public DNS-over-HTTPS resolution failed"))?;
        out.push(json!({
            "ip": addr,
            "is_v6": parsed.is_ipv6(),
        }));
    }
    Ok(json!({ "addresses": out }))
}

pub fn op_egress_upstream_connect_plan(payload: &Value) -> OpsResult<Value> {
    let upstream_proxy = req_str(payload, "upstream_proxy")?;
    let address = req_str(payload, "address")?;
    let port =
        opt_i64(payload, "port").ok_or_else(|| OpsError::value_error("missing integer 'port'"))?;
    let parsed = Url::parse(upstream_proxy)
        .map_err(|_| OpsError::value_error("configured upstream proxy must be an http URL"))?;
    if !parsed.scheme().eq_ignore_ascii_case("http") {
        return Err(OpsError::value_error(
            "configured upstream proxy must be an http URL",
        ));
    }
    let Some(host_val) = parsed.host() else {
        return Err(OpsError::value_error(
            "configured upstream proxy must be an http URL",
        ));
    };
    let proxy_host = match host_val {
        Host::Ipv6(v6) => v6.to_string(),
        Host::Ipv4(v4) => v4.to_string(),
        Host::Domain(d) => d.to_string(),
    };
    let proxy_port = parsed.port().unwrap_or(80);
    let authority = if address.contains(':') {
        format!("[{address}]:{port}")
    } else {
        format!("{address}:{port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    let has_userinfo = !parsed.username().is_empty()
        || parsed.password().is_some()
        || upstream_proxy
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .contains('@');
    if has_userinfo {
        let user = percent_decode_str(parsed.username()).decode_utf8_lossy();
        let pass = percent_decode_str(parsed.password().unwrap_or("")).decode_utf8_lossy();
        let creds = format!("{user}:{pass}");
        req.push_str("Proxy-Authorization: Basic ");
        req.push_str(&B64.encode(creds.as_bytes()));
        req.push_str("\r\n");
    }
    req.push_str("Connection: keep-alive\r\n\r\n");
    Ok(json!({
        "proxy_host": proxy_host,
        "proxy_port": proxy_port,
        "request_b64": B64.encode(req.as_bytes()),
    }))
}

pub fn op_egress_upstream_check_response(payload: &Value) -> OpsResult<Value> {
    let head_b64 = req_str(payload, "head_b64")?;
    let extra_len = opt_i64(payload, "extra_len").unwrap_or(0);
    let head = B64.decode(head_b64).map_err(|_| {
        OpsError::os_error("configured upstream proxy refused the public destination")
    })?;
    let first_line = head.split(|&b| b == b'\r').next().unwrap_or(&[]);
    let parts: Vec<&[u8]> = first_line.splitn(3, |&b| b == b' ').collect();
    if parts.len() < 2 || parts[1] != b"200" || extra_len > 0 {
        return Err(OpsError::os_error(
            "configured upstream proxy refused the public destination",
        ));
    }
    Ok(json!({ "ok": true }))
}

pub fn op_egress_parse_client_request(payload: &Value) -> OpsResult<Value> {
    let head_b64 = req_str(payload, "head_b64")?;
    let token = req_str(payload, "token")?;
    let head = B64
        .decode(head_b64)
        .map_err(|_| OpsError::value_error("malformed proxy request line"))?;

    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    while start <= head.len() {
        if let Some(pos) = head[start..].windows(2).position(|w| w == b"\r\n") {
            lines.push(&head[start..start + pos]);
            start += pos + 2;
        } else {
            lines.push(&head[start..]);
            break;
        }
    }
    if lines.is_empty() {
        return Err(OpsError::value_error("malformed proxy request line"));
    }
    let req_parts: Vec<&[u8]> = lines[0].splitn(3, |&b| b == b' ').collect();
    if req_parts.len() != 3 {
        return Err(OpsError::value_error("malformed proxy request line"));
    }
    let (method_raw, target_raw, version) = (req_parts[0], req_parts[1], req_parts[2]);
    if !method_raw.is_ascii() || !target_raw.is_ascii() {
        return Err(OpsError::value_error("non-ASCII proxy request line"));
    }
    let method = std::str::from_utf8(method_raw)
        .unwrap()
        .to_ascii_uppercase();
    let target_text = std::str::from_utf8(target_raw).unwrap();
    if version != b"HTTP/1.0" && version != b"HTTP/1.1" {
        return Err(OpsError::value_error("unsupported HTTP version"));
    }

    let mut parsed_headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for line in &lines[1..] {
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return Err(OpsError::value_error("malformed proxy request header"));
        };
        let name = trim_ascii_ws(&line[..colon]);
        if name.is_empty() {
            return Err(OpsError::value_error("malformed proxy request header"));
        }
        let val = trim_ascii_ws(&line[colon + 1..]);
        parsed_headers.push((name.to_vec(), val.to_vec()));
    }

    let expected_auth = format!(
        "Basic {}",
        B64.encode(format!("rootless:{token}").as_bytes())
    );
    let supplied = parsed_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"proxy-authorization"))
        .map(|(_, v)| v.as_slice())
        .unwrap_or(b"");
    if !constant_time_eq(supplied, expected_auth.as_bytes()) {
        return Ok(json!({
            "auth_ok": false,
            "reply_b64": B64.encode(format_reply_bytes(407, "Proxy Authentication Required")),
        }));
    }

    if method == "CONNECT" {
        let (host, port) = parse_authority(target_text, None)?;
        if port != 443 {
            return Err(OpsError::permission_error(
                "CONNECT destination port is not allowed",
            ));
        }
        return Ok(json!({
            "auth_ok": true,
            "mode": "connect",
            "host": host,
            "port": port,
        }));
    }

    let parsed = Url::parse(target_text)
        .map_err(|_| OpsError::value_error("plain proxy requests must use an absolute http URL"))?;
    if !parsed.scheme().eq_ignore_ascii_case("http") {
        return Err(OpsError::value_error(
            "plain proxy requests must use an absolute http URL",
        ));
    }
    let Some(host_val) = parsed.host() else {
        return Err(OpsError::value_error(
            "plain proxy requests must use an absolute http URL",
        ));
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || target_text
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .contains('@')
    {
        return Err(OpsError::value_error(
            "destination URLs must not contain userinfo",
        ));
    }
    let port = parsed.port().unwrap_or(80);
    if port != 80 {
        return Err(OpsError::permission_error(
            "HTTP destination port is not allowed",
        ));
    }
    let host = match host_val {
        Host::Ipv6(v6) => v6.to_string(),
        Host::Ipv4(v4) => v4.to_string(),
        Host::Domain(d) => d.to_string(),
    };
    let mut path = parsed.path().to_string();
    if path.is_empty() {
        path = "/".to_string();
    }
    if let Some(q) = parsed.query() {
        if !q.is_empty() {
            path.push('?');
            path.push_str(q);
        }
    }
    let mut req: Vec<u8> = Vec::new();
    req.extend_from_slice(method_raw);
    req.push(b' ');
    req.extend_from_slice(path.as_bytes());
    req.push(b' ');
    req.extend_from_slice(version);
    req.extend_from_slice(b"\r\n");
    let mut first = true;
    for (name, val) in &parsed_headers {
        let lower: Vec<u8> = name.iter().map(u8::to_ascii_lowercase).collect();
        if lower.starts_with(b"proxy-") || lower == b"connection" {
            continue;
        }
        if !first {
            req.extend_from_slice(b"\r\n");
        }
        first = false;
        req.extend_from_slice(name);
        req.extend_from_slice(b": ");
        req.extend_from_slice(val);
    }
    req.extend_from_slice(b"\r\nConnection: close\r\n\r\n");

    Ok(json!({
        "auth_ok": true,
        "mode": "http",
        "host": host,
        "port": port,
        "forwarded_head_b64": B64.encode(&req),
    }))
}

fn trim_ascii_ws(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &s[start..end]
}

pub fn op_egress_format_reply(payload: &Value) -> OpsResult<Value> {
    let status = opt_i64(payload, "status").unwrap_or(502);
    let reason = opt_str(payload, "reason").unwrap_or("Bad Gateway");
    Ok(json!({ "reply_b64": B64.encode(format_reply_bytes(status, reason)) }))
}

pub fn op_egress_proxy_init_plan(payload: &Value) -> OpsResult<Value> {
    let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(0);
    if max_bytes < 1024 * 1024 {
        return Err(OpsError::value_error(
            "egress max_bytes must be at least 1 MiB",
        ));
    }
    let global_connections = opt_i64(payload, "global_connections").unwrap_or(0);
    if !(1..=128).contains(&global_connections) {
        return Err(OpsError::value_error(
            "global_connections must be between 1 and 128",
        ));
    }
    let uid =
        opt_u32(payload, "uid").ok_or_else(|| OpsError::value_error("missing integer 'uid'"))?;
    let home = opt_str(payload, "home");
    let sock_expanded = expand_user(req_str(payload, "socket_path")?, home);
    let sock_parent_raw = sock_expanded
        .parent()
        .ok_or_else(|| OpsError::value_error("socket_path has no parent"))?;
    let parent = fs::canonicalize(sock_parent_raw).map_err(|e| map_io_err(e, sock_parent_raw))?;
    let parent_meta = fs::metadata(&parent).map_err(|e| map_io_err(e, &parent))?;
    if (parent_meta.mode() & 0o077) != 0 {
        return Err(OpsError::permission_error(
            "egress socket parent must be private",
        ));
    }
    let gate_dir_out = match opt_str(payload, "gate_dir") {
        Some(g) => {
            let ge = expand_user(g, home);
            let gp_raw = ge
                .parent()
                .ok_or_else(|| OpsError::value_error("gate_dir has no parent"))?;
            let gp = fs::canonicalize(gp_raw).map_err(|e| map_io_err(e, gp_raw))?;
            let ginfo = fs::metadata(&gp).map_err(|e| map_io_err(e, &gp))?;
            if ginfo.uid() != uid || (ginfo.mode() & 0o077) != 0 {
                return Err(OpsError::permission_error(
                    "egress gate parent must be private and owned",
                ));
            }
            let gname = ge
                .file_name()
                .ok_or_else(|| OpsError::value_error("gate_dir has no filename"))?;
            Some(gp.join(gname).to_string_lossy().into_owned())
        }
        None => None,
    };
    let sock_name = sock_expanded
        .file_name()
        .ok_or_else(|| OpsError::value_error("socket_path has no filename"))?;
    let socket_path = parent.join(sock_name);
    if socket_path.exists()
        || fs::symlink_metadata(&socket_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(OpsError::file_exists(format!(
            "egress socket path already exists: {}",
            socket_path.display()
        )));
    }
    Ok(json!({
        "parent": parent.to_string_lossy(),
        "socket_path": socket_path.to_string_lossy(),
        "gate_dir": gate_dir_out,
    }))
}

pub fn op_egress_proxy_start_plan(payload: &Value) -> OpsResult<Value> {
    let python = req_str(payload, "python_executable")?;
    let script = req_str(payload, "script_path")?;
    let listen_fd = opt_i64(payload, "listen_fd")
        .ok_or_else(|| OpsError::value_error("missing integer 'listen_fd'"))?;
    let socket_path = Path::new(req_str(payload, "socket_path")?);
    let gate_dir = opt_str(payload, "gate_dir");

    let mut command: Vec<String> = Vec::new();
    let prlimit = Path::new("/usr/bin/prlimit");
    if prlimit.is_file() {
        let as_bytes: i64 = 1024 * 1024 * 1024;
        let fsize_bytes: i64 = 8 * 1024 * 1024;
        command.extend([
            "/usr/bin/prlimit".into(),
            "--core=0:0".into(),
            "--nofile=1024:1024".into(),
            format!("--as={as_bytes}:{as_bytes}"),
            format!("--fsize={fsize_bytes}:{fsize_bytes}"),
            "--".into(),
        ]);
    }
    command.extend([
        python.into(),
        script.into(),
        "--listen-fd".into(),
        listen_fd.to_string(),
    ]);

    let sock_parent = socket_path.parent().unwrap_or_else(|| Path::new("/"));
    let sock_parent_name = sock_parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("run");
    let log_parent = gate_dir
        .and_then(|g| Path::new(g).parent())
        .unwrap_or(sock_parent);
    let log_path = log_parent.join(format!("{sock_parent_name}-egress.stderr.log"));

    let config_line = serde_json::to_string(&json!({
        "token": req_str(payload, "token")?,
        "max_bytes": opt_i64(payload, "max_bytes").unwrap_or(4 * 1024 * 1024 * 1024),
        "upstream_proxy": payload.get("upstream_proxy").cloned().unwrap_or(Value::Null),
        "gate_dir": gate_dir,
        "global_connections": opt_i64(payload, "global_connections").unwrap_or(16),
        "rust_cli": opt_str(payload, "rust_cli"),
    }))
    .unwrap()
        + "\n";

    Ok(json!({
        "argv": command,
        "log_path": log_path.to_string_lossy(),
        "config_line": config_line,
    }))
}
