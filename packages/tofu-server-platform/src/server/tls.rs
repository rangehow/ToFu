#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_tls.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_bool, opt_str_or};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;
use std::str::FromStr;

pub fn plan_cert_paths(
    certfile: &str,
    keyfile: &str,
    certfile_exists: bool,
    keyfile_exists: bool,
    data_root: &str,
) -> RpcResult<Value> {
    if !certfile.is_empty() && !keyfile.is_empty() {
        if certfile_exists && keyfile_exists {
            return Ok(json!({
                "action": "use_provided",
                "cert_path": certfile,
                "key_path": keyfile,
            }));
        }
        let mut missing = Vec::new();
        if !certfile_exists {
            missing.push(certfile);
        }
        if !keyfile_exists {
            missing.push(keyfile);
        }
        return Err(RpcError::file_not_found(format!(
            "configured TLS file(s) not found: {}",
            missing.join(", ")
        )));
    }
    let cert_dir = Path::new(data_root).join("certs");
    let cert_path = cert_dir.join("tofu.pem");
    let key_path = cert_dir.join("tofu.key");
    Ok(json!({
        "action": "auto",
        "cert_dir": cert_dir.to_string_lossy(),
        "cert_path": cert_path.to_string_lossy(),
        "key_path": key_path.to_string_lossy(),
    }))
}

fn parse_ip_token(token: &str) -> Option<String> {
    if let Ok(ip) = IpAddr::from_str(token) {
        return Some(ip.to_string());
    }
    // Handle IPv6 with scope id (e.g. fe80::1%eth0), matching Python ipaddress.ip_address().
    if let Some((addr_part, scope)) = token.split_once('%') {
        if !scope.is_empty() {
            if let Ok(v6) = Ipv6Addr::from_str(addr_part) {
                return Some(format!("{v6}%{scope}"));
            }
        }
    }
    None
}

pub fn plan_sans(
    hostname: &str,
    fqdn: &str,
    bind_host: &str,
    extra_sans_csv: &str,
    local_addresses: &[String],
) -> Value {
    let mut san_tokens: Vec<String> = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
        hostname.to_string(),
        fqdn.to_string(),
    ];
    if !matches!(bind_host, "" | "0.0.0.0" | "::") {
        san_tokens.push(bind_host.to_string());
    }
    for part in extra_sans_csv.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            san_tokens.push(trimmed.to_string());
        }
    }
    for addr in local_addresses {
        if !addr.is_empty() {
            san_tokens.push(addr.clone());
        }
    }

    let mut sans: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for raw_token in &san_tokens {
        let token = raw_token.trim().trim_end_matches('.');
        if token.is_empty() || matches!(token, "0.0.0.0" | "::") {
            continue;
        }
        if let Some(canonical_ip) = parse_ip_token(token) {
            let identity = ("ip".to_string(), canonical_ip.clone());
            if seen.insert(identity) {
                sans.push(json!({"kind": "ip", "value": canonical_ip}));
            }
        } else {
            let identity = ("dns".to_string(), token.to_lowercase());
            if seen.insert(identity) {
                sans.push(json!({"kind": "dns", "value": token}));
            }
        }
    }

    let summary_csv = san_tokens
        .iter()
        .filter(|v| !v.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(",");

    json!({
        "sans": sans,
        "summary_csv": summary_csv,
        "subject_cn": format!("Tofu Server ({hostname})"),
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.tls.plan_cert_paths" => plan_cert_paths(
            opt_str_or(payload, "certfile", ""),
            opt_str_or(payload, "keyfile", ""),
            opt_bool(payload, "certfile_exists", false),
            opt_bool(payload, "keyfile_exists", false),
            opt_str_or(payload, "data_root", ""),
        ),
        "server.tls.plan_sans" => {
            let local_addresses: Vec<String> = payload
                .get("local_addresses")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(plan_sans(
                opt_str_or(payload, "hostname", "localhost"),
                opt_str_or(payload, "fqdn", "localhost"),
                opt_str_or(payload, "bind_host", ""),
                opt_str_or(payload, "extra_sans_csv", ""),
                &local_addresses,
            ))
        }
        _ => Err(RpcError::value_error(format!("unknown tls op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sans_exclude_wildcards_and_dedup_dns_case_insensitively() {
        let out = plan_sans(
            "myhost",
            "MYHOST.",
            "192.0.2.45",
            "tofu.test,192.0.2.44,0.0.0.0",
            &["::".to_string(), "127.0.0.1".to_string()],
        );
        let sans = out["sans"].as_array().unwrap();
        assert!(sans
            .iter()
            .any(|s| s["kind"] == "dns" && s["value"] == "tofu.test"));
        assert!(sans
            .iter()
            .any(|s| s["kind"] == "ip" && s["value"] == "192.0.2.45"));
        assert!(!sans
            .iter()
            .any(|s| s["value"] == "0.0.0.0" || s["value"] == "::"));
        assert_eq!(
            sans.iter()
                .filter(|s| s["value"].as_str().unwrap().eq_ignore_ascii_case("myhost"))
                .count(),
            1
        );
    }

    #[test]
    fn missing_configured_cert_raises_file_not_found() {
        let err = plan_cert_paths("/a.pem", "/a.key", false, true, "/data").unwrap_err();
        assert_eq!(err.error_type, "FileNotFoundError");
        assert!(err.message.contains("/a.pem"));
    }
}
