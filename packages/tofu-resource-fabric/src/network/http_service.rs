//! Named HTTP reads bind a logical address to an exact node offer and Home grant.

use super::placement::{place_network_with_exports, NetworkPlacementRequest, PlacementPaths};
use super::public_page::MAX_TARGET_BYTES;
use super::{BridgeKind, DataClassification, NetworkServiceExport};
use crate::{discovery::NodeManifest, domain::Inventory, NodeId, ServiceId};
use url::Url;

pub const FEATURE: &str = "fabric_http_service";
pub const ADDRESS_PREFIX: &str = "tofu://service/";
pub const PROTOCOL_MEDIA_TYPE: &str = "application/vnd.tofu.service-protocol+json";
const TARGET_PREFIX: &str = "http-service:";

/// Protocol selected from an active consumer's existing named-service grants.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardProtocol {
    Http,
    Tcp,
}

pub fn parse_address(raw: &str) -> Option<ServiceId> {
    let name = raw.strip_prefix(ADDRESS_PREFIX)?;
    crate::ids::validate_alias(name).ok()?;
    ServiceId::parse(name).ok()
}

pub fn address(id: &ServiceId) -> String {
    format!("{ADDRESS_PREFIX}{id}")
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HttpService {
    id: ServiceId,
    endpoint: Url,
    target: String,
}

impl HttpService {
    pub fn parse(id: &ServiceId, endpoint: &str) -> Option<Self> {
        parse_address(&address(id))?;
        let (_, authority) = endpoint.split_once("://")?;
        let authority = authority.split(['/', '?', '#']).next()?;
        if authority.is_empty()
            || authority.contains('@')
            || endpoint.contains('\\')
            || endpoint.bytes().any(|byte| byte.is_ascii_control())
        {
            return None;
        }
        let endpoint = Url::parse(endpoint).ok()?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return None;
        }
        let target = format!("{TARGET_PREFIX}{id}:{endpoint}");
        (target.len() <= MAX_TARGET_BYTES).then(|| Self {
            id: id.clone(),
            endpoint,
            target,
        })
    }

    pub fn from_target(target: &str) -> Option<Self> {
        let (id, endpoint) = target.strip_prefix(TARGET_PREFIX)?.split_once(':')?;
        let service = Self::parse(&ServiceId::parse(id).ok()?, endpoint)?;
        (service.target == target).then_some(service)
    }

    pub fn id(&self) -> &ServiceId {
        &self.id
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn protocol(&self) -> &str {
        self.endpoint.scheme()
    }

    pub fn from_export(export: &NetworkServiceExport) -> Option<Self> {
        let service = Self::from_target(&export.target)?;
        (export.bridge_kind == BridgeKind::ServiceRelay
            && export.service_scope == FEATURE
            && export.protocol == service.protocol())
        .then_some(service)
    }

    pub fn is_declared_by(&self, manifest: &NodeManifest, now: f64) -> bool {
        !manifest.is_expired(now)
            && manifest.network.as_ref().is_some_and(|network| {
                network.exported_services.iter().any(|offer| {
                    offer.service_id == self.id
                        && offer.bridge_kind == BridgeKind::ServiceRelay
                        && offer.target == self.target
                        && offer.protocol == self.protocol()
                })
            })
    }
}

pub fn place_http_service(
    inventory: &Inventory,
    consumer: &NodeId,
    id: &ServiceId,
    shared_export: bool,
    now: f64,
) -> Option<(NodeId, HttpService)> {
    let service = inventory
        .network_exports
        .iter()
        .filter_map(HttpService::from_export)
        .find(|service| service.id() == id)?;
    let request = NetworkPlacementRequest {
        task_id: None,
        task_scope: None,
        consumer_node_id: consumer.clone(),
        home_id: None,
        target: address(id),
        protocol: service.protocol().into(),
        configured_proxy_available: false,
        data_classification: DataClassification::Internal,
        requires_source_egress: false,
        preferred_provider_nodes: Vec::new(),
        excluded_provider_nodes: if shared_export { Default::default() } else { [consumer.clone()].into() },
    };
    // The exact endpoint remains in the grant and observation. The alias is
    // only the caller's address and never a destination to dial.
    let selected = place_network_with_exports(
        inventory,
        &request,
        now,
        if shared_export { PlacementPaths::ApprovedRelay } else { PlacementPaths::Ordinary },
        |_| false,
        |export| {
            export.data_policy.allowed_environments.is_empty()
                && HttpService::from_export(export).is_some_and(|service| {
                    service.id() == id
                        && inventory
                            .manifest(&export.provider_node_id)
                            .is_some_and(|manifest| service.is_declared_by(manifest, now))
                })
        },
    )
    .ok()?;
    let export = inventory
        .network_exports
        .iter()
        .find(|export| selected.export_id.as_deref() == Some(export.id.as_str()))?;
    Some((selected.provider_node_id, HttpService::from_export(export)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_address_is_exact_and_endpoint_is_bound_to_the_offer() {
        let id = parse_address("tofu://service/builds").unwrap();
        for invalid in [
            "tofu://service/..",
            "tofu://service/builds/latest",
            "tofu://service/builds?x",
            "tofu://service/builds%2F",
        ] {
            assert!(parse_address(invalid).is_none(), "{invalid}");
        }
        for invalid in [
            "http://u@localhost/",
            "http://localhost/?x",
            "http://localhost/#x",
            "ssh://localhost/",
        ] {
            assert!(HttpService::parse(&id, invalid).is_none(), "{invalid}");
        }
        let service = HttpService::parse(&id, "http://127.0.0.1:4321/artifact").unwrap();
        assert_eq!(HttpService::from_target(service.target()), Some(service));
    }
}
