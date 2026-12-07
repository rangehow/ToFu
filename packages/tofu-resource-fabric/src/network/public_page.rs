//! Binds public HTTP reads to exact-page or same-origin grants and selects a
//! registered, authorized one-hop provider when Home cannot connect.

use super::placement::{
    place_network_in_topology, NetworkPlacementDecision, NetworkPlacementRequest, PlacementPaths,
};
use super::service_exports::{BridgeKind, DataClassification, NetworkServiceExport};
use super::topology::NetworkTopology;
use crate::discovery::NodeManifest;
use crate::domain::Inventory;
use crate::error::{codes, FabricError, Result};
use crate::ids::NodeId;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::IpAddr};
use url::{Host, Url};

pub const FEATURE: &str = "fabric_public_page";
pub const SERVICE_SCOPE: &str = "public_web_read";
pub const SITE_FEATURE: &str = "fabric_public_site";
pub const STREAM_FEATURE: &str = "fabric_public_stream";
pub const STREAM_COMMAND: &str = "resource_public_page_stream";
pub const DELEGATION_FEATURE: &str = "fabric_public_web_delegation";
pub const PROBE_COMMAND: &str = "resource_public_web_probe";
pub const STREAM_MEDIA_TYPE: &str = "application/vnd.tofu.public-page-stream";
const SITE_SERVICE_SCOPE: &str = "public_site_read";
const PAGE_FROM_SITE: &str = "public_web_read_from_site";
const DELEGATED_PAGE_FROM_SITE: &str = "delegated_public_web_read_from_site";
const SITE_TARGET_PREFIX: &str = "public-site:";
pub const MAX_TARGET_BYTES: usize = 512;
/// Head limit shared by the local HTTP reader and the node HTTP transport.
pub const MAX_HEADER_LINE: usize = 65536;
/// Existing Desktop buffered-result envelope, including JSON and base64.
pub const MAX_REPLY_BYTES: usize = 500_000;
/// Existing paired public page request deadline, also used for local reads.
pub const PAGE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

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

    pub fn path(&self) -> &str {
        self.0.path()
    }

    pub fn origin(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    /// An origin-form HTTP target on this page's exact origin.
    pub fn on_same_origin(&self, path: &str) -> Option<Self> {
        if !path.starts_with('/')
            || path.starts_with("//")
            || !path.is_ascii()
            || path.bytes().any(|byte| byte.is_ascii_whitespace())
        {
            return None;
        }
        Self::parse(&format!("{}{path}", self.origin()))
    }

    /// Rebase a safe redirect onto this origin's local listener. A different
    /// origin requires a separate route decision.
    pub fn same_origin_redirect_path(&self, location: &str) -> Option<String> {
        if location.bytes().any(|byte| byte.is_ascii_control()) || location.contains('\\') {
            return None;
        }
        let destination = Self::parse(self.0.join(location).ok()?.as_str())?;
        (destination.0.origin() == self.0.origin() && !destination.path().starts_with("//"))
            .then(|| destination.path().to_owned())
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicWebScope {
    Page,
    Site,
}

impl PublicWebScope {
    pub fn feature(self) -> &'static str {
        match self {
            Self::Page => FEATURE,
            Self::Site => SITE_FEATURE,
        }
    }

    pub fn service_scope(self) -> &'static str {
        match self {
            Self::Page => SERVICE_SCOPE,
            Self::Site => SITE_SERVICE_SCOPE,
        }
    }

    pub fn delegated_service_scope(self) -> &'static str {
        match self {
            Self::Page => "delegated_public_web_read",
            Self::Site => "delegated_public_site_read",
        }
    }
}

pub(crate) fn page_from_site_service_scope(delegated: bool) -> &'static str {
    if delegated {
        DELEGATED_PAGE_FROM_SITE
    } else {
        PAGE_FROM_SITE
    }
}

/// The declared target is also the observation key. A site probes its root
/// under a distinct key so evidence or consent for the root page stays exact.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PublicWebShare {
    scope: PublicWebScope,
    probe_page: PublicPage,
    target: String,
}

impl PublicWebShare {
    pub fn for_request(mut page: PublicPage, scope: PublicWebScope) -> Option<Self> {
        let target = match scope {
            PublicWebScope::Page => page.target().to_owned(),
            PublicWebScope::Site => {
                page.0.set_path("/");
                format!("{SITE_TARGET_PREFIX}{}", page.target())
            }
        };
        (target.len() <= MAX_TARGET_BYTES).then_some(Self {
            scope,
            probe_page: page,
            target,
        })
    }

    pub fn parse(endpoint: &str, scope: PublicWebScope) -> Option<Self> {
        Self::for_request(PublicPage::parse(endpoint)?, scope)
    }

    pub fn from_target(target: &str) -> Option<Self> {
        let share = match target.strip_prefix(SITE_TARGET_PREFIX) {
            Some(origin) => Self::parse(origin, PublicWebScope::Site)?,
            None => Self::parse(target, PublicWebScope::Page)?,
        };
        (share.target == target).then_some(share)
    }

    pub fn scope(&self) -> PublicWebScope {
        self.scope
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn page(&self) -> &PublicPage {
        &self.probe_page
    }

    pub fn matches_export(&self, export: &NetworkServiceExport) -> bool {
        export.bridge_kind == BridgeKind::ServiceRelay
            && (export.service_scope == self.scope.service_scope()
                || self.delegates_export(export)
                || self.uses_site_provider(export))
            && export.target == self.target
            && export.protocol == self.probe_page.protocol()
    }

    pub fn delegates_export(&self, export: &NetworkServiceExport) -> bool {
        export.service_scope == self.scope.delegated_service_scope()
            || (self.scope == PublicWebScope::Page
                && export.service_scope == DELEGATED_PAGE_FROM_SITE)
    }

    pub(crate) fn uses_site_provider(&self, export: &NetworkServiceExport) -> bool {
        self.scope == PublicWebScope::Page
            && matches!(
                export.service_scope.as_str(),
                PAGE_FROM_SITE | DELEGATED_PAGE_FROM_SITE
            )
    }

    pub fn is_declared_by(&self, manifest: &NodeManifest, now: f64) -> bool {
        !manifest.is_expired(now)
            && manifest.network.as_ref().is_some_and(|network| {
                network.exported_services.iter().any(|declaration| {
                    declaration.bridge_kind == BridgeKind::ServiceRelay
                        && declaration.target == self.target
                        && declaration.protocol == self.probe_page.protocol()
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

pub fn public_web_shares(page: &PublicPage) -> impl Iterator<Item = PublicWebShare> + '_ {
    [PublicWebScope::Page, PublicWebScope::Site]
        .into_iter()
        .filter_map(|scope| PublicWebShare::for_request(page.clone(), scope))
}

/// The caller checks the current paired connection and its credential binding.
pub fn place_public_page(
    inventory: &Inventory,
    page: &PublicPage,
    provider_supports_scope: impl Fn(&NodeId, PublicWebScope) -> bool,
    now: f64,
) -> Result<(NetworkPlacementDecision, PublicWebScope)> {
    place_public_page_for(
        inventory,
        &inventory.home.node_id,
        page,
        |node, scope, delegated| !delegated && provider_supports_scope(node, scope),
        false,
        now,
    )
    .map(|(decision, scope, _)| (decision, scope))
}

pub fn place_public_page_for(
    inventory: &Inventory,
    consumer: &NodeId,
    page: &PublicPage,
    provider_supports_scope: impl Fn(&NodeId, PublicWebScope, bool) -> bool,
    shared_export: bool,
    now: f64,
) -> Result<(NetworkPlacementDecision, PublicWebScope, bool)> {
    PublicWebPlacement::new(inventory, now)?.place_for(
        consumer,
        page,
        provider_supports_scope,
        shared_export,
    )
}

/// An observed provider view shared by the public pages in one admission.
pub struct PublicWebPlacement<'a> {
    inventory: &'a Inventory,
    topology: NetworkTopology,
    exports_by_target: BTreeMap<&'a str, Vec<&'a NetworkServiceExport>>,
    now: f64,
}

impl<'a> PublicWebPlacement<'a> {
    pub fn new(inventory: &'a Inventory, now: f64) -> Result<Self> {
        let mut exports_by_target: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for export in &inventory.network_exports {
            exports_by_target
                .entry(export.target.as_str())
                .or_default()
                .push(export);
        }
        Ok(Self {
            inventory,
            topology: NetworkTopology::build(inventory, now)?,
            exports_by_target,
            now,
        })
    }

    pub fn topology(&self) -> &NetworkTopology {
        &self.topology
    }

    pub fn place_for(
        &self,
        consumer: &NodeId,
        page: &PublicPage,
        provider_supports_scope: impl Fn(&NodeId, PublicWebScope, bool) -> bool,
        shared_export: bool,
    ) -> Result<(NetworkPlacementDecision, PublicWebScope, bool)> {
        let inventory = self.inventory;
        let now = self.now;
        let (paths, excluded_provider_nodes) = if shared_export {
            (PlacementPaths::ApprovedRelay, Default::default())
        } else {
            (PlacementPaths::Ordinary, [consumer.clone()].into())
        };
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
            excluded_provider_nodes,
        };
        let shares: Vec<_> = public_web_shares(page).collect();
        let site = shares
            .iter()
            .find(|share| share.scope() == PublicWebScope::Site);
        let provider_share = |export: &NetworkServiceExport| {
            let share = shares.iter().find(|share| share.matches_export(export))?;
            let provider = if share.uses_site_provider(export) {
                site?
            } else {
                share
            };
            Some((provider, share.delegates_export(export)))
        };
        let scoped_exports = || {
            shares.iter().flat_map(|share| {
                self.exports_by_target
                    .get(share.target())
                    .into_iter()
                    .flatten()
                    .copied()
            })
        };
        let eligible_exports = scoped_exports().filter(|export| {
            export.data_policy.allowed_environments.is_empty()
                && provider_share(export).is_some_and(|(share, delegated)| {
                    provider_supports_scope(&export.provider_node_id, share.scope(), delegated)
                        && (delegated
                            || inventory
                                .manifest(&export.provider_node_id)
                                .is_some_and(|manifest| share.is_declared_by(manifest, now)))
                })
        });
        let decision = place_network_in_topology(
            inventory,
            &self.topology,
            &request,
            now,
            paths,
            |export| provider_share(export).is_some_and(|(_, delegated)| delegated),
            |export| {
                provider_share(export).map_or(export.target.as_str(), |(share, _)| share.target())
            },
            eligible_exports,
        )?;
        let (scope, delegated) = scoped_exports()
            .find_map(|export| {
                (decision.export_id.as_deref() == Some(export.id.as_str()))
                    .then(|| provider_share(export))
                    .flatten()
                    .map(|(share, delegated)| (share.scope(), delegated))
            })
            .ok_or_else(|| {
                FabricError::new(codes::INVALID, "web placement requires an approved export")
            })?;
        Ok((decision, scope, delegated))
    }
}

pub const PEER_PAGE_PATH: &str = "/api/desktop/public-page";

/// The HTTP metadata preceding the raw body on a paired byte stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicPageHead {
    pub status: u16,
    pub content_type: String,
    pub location: Option<String>,
    pub content_length: Option<u64>,
}

impl PublicPageHead {
    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        use std::io;
        let json = serde_json::to_vec(self).map_err(io::Error::other)?;
        let len = u16::try_from(json.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut frame = Vec::with_capacity(2 + json.len());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&json);
        Ok(frame)
    }

    pub fn read(mut reader: impl std::io::Read) -> std::io::Result<Self> {
        use std::io;
        let mut len = [0; 2];
        reader.read_exact(&mut len)?;
        let mut bytes = vec![0; u16::from_be_bytes(len).into()];
        reader.read_exact(&mut bytes)?;
        let head: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !(200..600).contains(&head.status) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(head)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerPageRequest {
    pub node_id: NodeId,
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_export: bool,
}

pub fn copy_page_body(
    head: &PublicPageHead,
    body: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    use std::io;
    let received = io::copy(body, output).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("The webpage stream did not finish: {error}"),
        )
    })?;
    if !matches!(head.status, 204 | 304)
        && head
            .content_length
            .is_some_and(|expected| expected != received)
    {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "The webpage stream ended before confirming the complete body.",
        ));
    }
    Ok(())
}

/// A serving node can authorize trying another route only after DNS or TCP
/// connection failure. A received HTTP response always settles placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "failure", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebRouteFailure {
    ConnectionUnavailable,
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

/// The private Home read result. Remote nodes return only page or stream
/// receipts and cannot supply an approval request.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum PublicWebRead<T, R = crate::changes::PublicWebReview> {
    Response(T),
    ApprovalRequired { review: R },
    Unavailable,
}

impl<T, R> PublicWebRead<T, R> {
    pub fn map_review<U>(self, map: impl FnOnce(R) -> U) -> PublicWebRead<T, U> {
        match self {
            Self::Response(response) => PublicWebRead::Response(response),
            Self::ApprovalRequired { review } => PublicWebRead::ApprovalRequired {
                review: map(review),
            },
            Self::Unavailable => PublicWebRead::Unavailable,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn response(self) -> Option<T> {
        match self {
            Self::Response(value) => Some(value),
            _ => None,
        }
    }
}

impl<T, R> From<Option<T>> for PublicWebRead<T, R> {
    fn from(value: Option<T>) -> Self {
        value.map(Self::Response).unwrap_or(Self::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_identity_is_the_canonical_origin_and_never_the_root_page() {
        let site =
            PublicWebShare::parse("https://A.Example:443/article", PublicWebScope::Site).unwrap();
        assert_eq!(site.page().target(), "https://a.example/");
        assert_eq!(PublicWebShare::from_target(site.target()).unwrap(), site);
        assert_ne!(
            PublicWebShare::parse(site.page().target(), PublicWebScope::Page)
                .unwrap()
                .target(),
            site.target()
        );
        assert!(PublicWebShare::from_target("public-site:https://a.example/article").is_none());

        for address in ["https://a.example/other", "https://a.example:443/"] {
            assert_eq!(
                PublicWebShare::parse(address, PublicWebScope::Site),
                Some(site.clone())
            );
        }
        for address in [
            "http://a.example/",
            "https://a.example:8443/",
            "https://sub.a.example/",
        ] {
            assert_ne!(
                PublicWebShare::parse(address, PublicWebScope::Site),
                Some(site.clone())
            );
        }
    }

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

impl PublicPageReply {
    /// Adapt a legacy reply only when it contains the complete response.
    pub fn into_complete_body(self) -> std::io::Result<Option<(PublicPageHead, Vec<u8>)>> {
        use base64::Engine;
        if self.truncated {
            return Ok(None);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(self.body_b64)
            .map_err(std::io::Error::other)?;
        Ok(Some((
            PublicPageHead {
                status: self.status,
                content_type: self.content_type,
                location: self.location,
                content_length: Some(bytes.len() as u64),
            },
            bytes,
        )))
    }
}
