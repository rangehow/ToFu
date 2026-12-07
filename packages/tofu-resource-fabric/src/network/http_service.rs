//! Named HTTP reads bind a logical address to an exact node offer and Home grant.

use super::placement::{place_network_in_topology, NetworkPlacementRequest, PlacementPaths};
use super::public_page::MAX_TARGET_BYTES;
use super::{BridgeKind, DataClassification, NetworkServiceExport, NetworkTopology};
use crate::{discovery::NodeManifest, domain::Inventory, NodeId, ServiceId};
use std::collections::BTreeMap;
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
    let topology = NetworkTopology::build(inventory, now).ok()?;
    HttpServicePlacement::new(inventory, &topology, now).place_for(
        consumer,
        id,
        shared_export,
        |_| true,
    )
}

/// Named HTTP placement across one current provider inventory.
pub struct HttpServicePlacement<'a> {
    inventory: &'a Inventory,
    topology: &'a NetworkTopology,
    services: BTreeMap<ServiceId, Vec<(HttpService, &'a NetworkServiceExport)>>,
    now: f64,
}

impl<'a> HttpServicePlacement<'a> {
    pub fn new(inventory: &'a Inventory, topology: &'a NetworkTopology, now: f64) -> Self {
        let mut services: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for export in &inventory.network_exports {
            if let Some(service) = HttpService::from_export(export) {
                services
                    .entry(service.id().clone())
                    .or_default()
                    .push((service, export));
            }
        }
        Self {
            inventory,
            topology,
            services,
            now,
        }
    }

    pub fn place_for(
        &self,
        consumer: &NodeId,
        id: &ServiceId,
        shared_export: bool,
        provider_supports_http: impl Fn(&NodeId) -> bool,
    ) -> Option<(NodeId, HttpService)> {
        let services = self.services.get(id)?;
        let supported = || {
            services
                .iter()
                .filter(|(_, export)| provider_supports_http(&export.provider_node_id))
        };
        let (service, _) = supported().next()?;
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
            excluded_provider_nodes: if shared_export {
                Default::default()
            } else {
                [consumer.clone()].into()
            },
        };
        // The alias is the consumer address. The grant, declaration and
        // observation all bind the exact endpoint on the provider.
        let selected = place_network_in_topology(
            self.inventory,
            self.topology,
            &request,
            self.now,
            if shared_export {
                PlacementPaths::ApprovedRelay
            } else {
                PlacementPaths::Ordinary
            },
            |_| false,
            |export| export.target.as_str(),
            supported().filter_map(|(service, export)| {
                (export.data_policy.allowed_environments.is_empty()
                    && self
                        .inventory
                        .manifest(&export.provider_node_id)
                        .is_some_and(|manifest| service.is_declared_by(manifest, self.now)))
                .then_some(*export)
            }),
        )
        .ok()?;
        let (service, _) = services
            .iter()
            .find(|(_, export)| selected.export_id.as_deref() == Some(export.id.as_str()))?;
        Some((selected.provider_node_id, service.clone()))
    }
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
