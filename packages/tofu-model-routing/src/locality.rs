//! Pure serving-locality classification, ported from
//! `packages/tofu-model-routing/src` and `packages/tofu-core-utils/src`.

use std::net::IpAddr;

use ipnet::IpNet;
use url::Url;

fn extract_host(base_url: &str) -> Option<String> {
    if base_url.is_empty() {
        return None;
    }
    let parsed = Url::parse(base_url).ok()?;
    let host = parsed.host_str()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn ip_is_private_loopback_or_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
            // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_private_loopback_or_link_local(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

pub fn is_local_endpoint(base_url: &str, local_cidrs: &[String]) -> bool {
    let Some(host) = extract_host(base_url) else {
        return false;
    };
    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".intranet")
    {
        return true;
    }
    let Ok(ip) = host.parse::<IpAddr>() else {
        return false;
    };
    if ip_is_private_loopback_or_link_local(ip) {
        return true;
    }
    for cidr in local_cidrs {
        if let Ok(net) = cidr.trim().parse::<IpNet>() {
            if net.contains(&ip) {
                return true;
            }
        }
    }
    false
}

pub fn is_raw_ip_host(base_url: &str) -> bool {
    let Some(host) = extract_host(base_url) else {
        return false;
    };
    host.parse::<IpAddr>().is_ok()
}

pub fn is_local_inference(
    protocol: &str,
    credential_kind: &str,
    brand: &str,
    base_url: &str,
    local_cidrs: &[String],
) -> bool {
    if matches!(protocol, "local" | "local_serve")
        || credential_kind == "local_identity"
        || brand == "local"
    {
        return true;
    }
    if !brand.is_empty() || matches!(credential_kind, "oauth" | "subscription") {
        return false;
    }
    !base_url.is_empty() && is_local_endpoint(base_url, local_cidrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_local_and_cloud_endpoints() {
        assert!(is_local_inference(
            "local",
            "api_key",
            "openai",
            "https://api.openai.com",
            &[]
        ));
        assert!(is_local_inference(
            "openai",
            "local_identity",
            "",
            "https://example.com",
            &[]
        ));
        assert!(!is_local_inference(
            "openai",
            "api_key",
            "openai",
            "http://127.0.0.1:8080",
            &[]
        ));
        assert!(!is_local_inference(
            "openai",
            "oauth",
            "",
            "http://127.0.0.1:8080",
            &[]
        ));
        assert!(is_local_inference(
            "openai",
            "api_key",
            "",
            "http://127.0.0.1:8080/v1",
            &[]
        ));
        assert!(is_local_inference(
            "local_serve",
            "api_key",
            "",
            "https://example.com",
            &[]
        ));
        assert!(is_local_inference(
            "openai",
            "api_key",
            "",
            "http://192.168.1.10:8080/v1",
            &[]
        ));
        // Public raw IPs must NOT be treated as local inference unless explicitly in local_cidrs.
        assert!(!is_local_inference(
            "openai",
            "api_key",
            "",
            "http://33.1.2.3:8080/v1",
            &[]
        ));
        assert!(is_local_inference(
            "openai",
            "api_key",
            "",
            "http://33.1.2.3:8080/v1",
            &["33.1.2.0/24".to_owned()]
        ));
        assert!(!is_local_inference(
            "openai",
            "api_key",
            "",
            "https://api.example.com/v1",
            &[]
        ));
    }
}
