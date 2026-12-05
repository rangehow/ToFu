//! Identifies one publicly routable page and selects a registered, authorized
//! one-hop provider for credential-free reads when Home cannot connect.

use super::placement::{
    place_network_with_exports, NetworkPlacementDecision, NetworkPlacementRequest,
};
use super::service_exports::{BridgeKind, DataClassification};
use crate::discovery::NodeManifest;
use crate::domain::Inventory;
use crate::error::Result;
use crate::ids::NodeId;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use url::{Host, Url};

pub const FEATURE: &str = "fabric_public_page";
pub const SERVICE_SCOPE: &str = "public_web_read";
pub const MAX_TARGET_BYTES: usize = 512;
/// Existing Desktop buffered-result envelope, including JSON and base64.
pub const MAX_REPLY_BYTES: usize = 500_000;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PublicPage(Url);

impl PublicPage {
    pub fn parse(raw: &str) -> Option<Self> {
        let (scheme, remainder) = raw.split_once("://")?;
        let authority = remainder.split(['/', '?', '#']).next()?;
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || authority.is_empty()
            || authority.contains('@')
            || raw.bytes().any(|byte| byte.is_ascii_control())
        {
            return None;
        }
        let url = Url::parse(raw).ok()?;
        if url.as_str().len() > MAX_TARGET_BYTES {
            return None;
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || raw.contains('\\')
        {
            return None;
        }
        let public = match url.host()? {
            Host::Domain(host) => !is_forbidden_hostname(host),
            Host::Ipv4(ip) => !is_forbidden_ip(ip.into()),
            Host::Ipv6(ip) => !is_forbidden_ip(ip.into()),
        };
        public.then_some(Self(url))
    }

    pub fn target(&self) -> &str {
        self.0.as_str()
    }

    pub fn protocol(&self) -> &str {
        self.0.scheme()
    }

    pub fn is_declared_by(&self, manifest: &NodeManifest, now: f64) -> bool {
        !manifest.is_expired(now)
            && manifest.network.as_ref().is_some_and(|network| {
                network.exported_services.iter().any(|declaration| {
                    declaration.bridge_kind == BridgeKind::ServiceRelay
                        && declaration.target == self.target()
                        && declaration.protocol == self.protocol()
                })
            })
    }
}

/// Match the existing web reader's public address policy on both ends.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
            let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || is_cgnat
                || is_benchmark
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(mapped));
            }
            let first_segment = v6.segments()[0];
            let is_unique_local = (first_segment & 0xfe00) == 0xfc00;
            let is_link_local = (first_segment & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
        }
    }
}

pub fn is_forbidden_hostname(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "metadata.google.internal"
        || host == "metadata"
}

/// The caller checks the current paired connection and its credential binding.
/// Placement also requires the provider's own matching manifest declaration.
pub fn place_public_page(
    inventory: &Inventory,
    page: &PublicPage,
    provider_is_connected: impl Fn(&NodeId) -> bool,
    now: f64,
) -> Result<NetworkPlacementDecision> {
    let consumer = &inventory.home.node_id;
    let request = NetworkPlacementRequest {
        task_id: None,
        task_scope: None,
        consumer_node_id: consumer.clone(),
        home_id: None,
        target: page.target().into(),
        protocol: page.protocol().into(),
        configured_proxy_available: false,
        data_classification: DataClassification::Public,
        requires_source_egress: false,
        preferred_provider_nodes: Vec::new(),
        // The caller has already attempted the ordinary network path.
        excluded_provider_nodes: [consumer.clone()].into(),
    };
    place_network_with_exports(inventory, &request, now, |export| {
        export.service_scope == SERVICE_SCOPE
            && export.bridge_kind == BridgeKind::ServiceRelay
            && export.data_policy.allowed_environments.is_empty()
            && provider_is_connected(&export.provider_node_id)
            && inventory
                .manifest(&export.provider_node_id)
                .is_some_and(|manifest| page.is_declared_by(manifest, now))
    })
}

/// The paired node returns only fields needed to extract a page. The relay
/// never forwards browser cookies, authentication headers, or request bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicPageReply {
    pub status: u16,
    pub content_type: String,
    pub location: Option<String>,
    pub body_b64: String,
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_preserves_the_exact_public_page() {
        let page = PublicPage::parse("https://A.Example:443/article").unwrap();
        assert_eq!(page.target(), "https://a.example/article");
        for url in [
            "https://a.example/article?q=private",
            "https://a.example/article#fragment",
            "https://user:pass@a.example/article",
            "http://localhost./",
            "http://[::ffff:169.254.169.254]/",
            "http://127.1/",
            "http://metadata.google.internal/",
            "file:///article",
        ] {
            assert!(PublicPage::parse(url).is_none(), "{url}");
        }
    }
}
