//! Resolve advertised service identifiers to exact, reviewable endpoints.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{validate_named_service_id, ChangeIntent};
use crate::{
    network::{
        http_service::{self, HttpService},
        tcp_service::{self, Audience, TcpService},
        BridgeKind,
    },
    NodeId, NodeManifest, ServiceId,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceOfferSelector {
    pub node_id: NodeId,
    pub protocol: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceRequest {
    pub service_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<NamedServiceOfferSelector>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paired_nodes: bool,
}

impl NamedServiceRequest {
    pub fn resolve<'a>(
        &self,
        manifests: impl IntoIterator<Item = &'a NodeManifest>,
        now: f64,
    ) -> Result<ChangeIntent, String> {
        let id = service_id(&self.service_id)?;
        if self.offer.as_ref().is_some_and(|offer| !matches!(offer.protocol.as_str(), "http" | "https" | "tcp")) {
            return Err("Choose an offered HTTP, HTTPS, or TCP protocol.".into());
        }
        let requested_endpoint = self
            .endpoint
            .as_deref()
            .map(|endpoint| {
                ServiceOffer::parse(&id, endpoint)
                    .ok_or("Use the exact advertised HTTP(S) or TCP endpoint.")
            })
            .transpose()?;

        let mut destinations = BTreeMap::new();
        for manifest in manifests
            .into_iter()
            .filter(|manifest| !manifest.is_expired(now)
                && self.offer.as_ref().is_none_or(|offer| offer.node_id == manifest.node.id))
        {
            for offer in declared_offers(manifest).filter(|declared| declared.service_id == id
                && self.offer.as_ref().is_none_or(|offer| offer.protocol == declared.protocol))
            {
                let Some(offer) = parse_offer(offer) else {
                    continue;
                };
                if requested_endpoint
                    .as_ref()
                    .is_none_or(|requested| requested == &offer)
                {
                    destinations
                        .entry(offer.endpoint().to_owned())
                        .or_insert(offer);
                }
            }
        }
        if destinations.len() > 1 {
            return Err(format!(
                "Service {id} advertises several endpoints. Choose the exact endpoint for the review: {}",
                destinations.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
            ));
        }
        let Some((endpoint, offer)) = destinations.into_iter().next() else {
            return Err(format!(
                "No current paired node advertises service {id} at the requested scope."
            ));
        };
        Ok(match offer {
            ServiceOffer::Http(_) => ChangeIntent::ShareHttpService {
                service_id: id,
                endpoint,
                paired_nodes: self.paired_nodes,
            },
            ServiceOffer::Tcp(_) => ChangeIntent::ShareTcpService {
                service_id: id,
                endpoint,
                audience: if self.paired_nodes {
                    Audience::HomeAndPairedNodes
                } else {
                    Audience::HomeCommands
                },
            },
        })
    }
}

pub(super) fn service_id(reference: &str) -> Result<ServiceId, String> {
    let name = reference.trim();
    let id = if name.starts_with(http_service::ADDRESS_PREFIX) {
        http_service::parse_address(name)
    } else {
        ServiceId::parse(name).ok()
    }
    .ok_or("Use an advertised service ID or tofu://service address.")?;
    validate_named_service_id(&id)?;
    Ok(id)
}

pub(super) fn declared_offers(
    manifest: &NodeManifest,
) -> impl Iterator<Item = &crate::discovery::ExportedServiceDecl> {
    manifest
        .network
        .iter()
        .flat_map(|network| &network.exported_services)
}

#[derive(PartialEq, Eq)]
pub(super) enum ServiceOffer {
    Http(HttpService),
    Tcp(TcpService),
}

impl ServiceOffer {
    pub(super) fn parse(id: &ServiceId, endpoint: &str) -> Option<Self> {
        let endpoint = endpoint.trim();
        HttpService::parse(id, endpoint)
            .map(Self::Http)
            .or_else(|| TcpService::parse(id, endpoint).map(Self::Tcp))
    }

    pub(super) fn endpoint(&self) -> &str {
        match self {
            Self::Http(service) => service.endpoint(),
            Self::Tcp(service) => service.endpoint(),
        }
    }
}

pub(super) fn parse_offer(offer: &crate::discovery::ExportedServiceDecl) -> Option<ServiceOffer> {
    if offer.bridge_kind != BridgeKind::ServiceRelay {
        return None;
    }
    if offer.protocol == tcp_service::PROTOCOL {
        let service = TcpService::from_target(&offer.target)?;
        return (service.id() == &offer.service_id).then_some(ServiceOffer::Tcp(service));
    }
    let service = HttpService::from_target(&offer.target)?;
    (service.id() == &offer.service_id && service.protocol() == offer.protocol)
        .then_some(ServiceOffer::Http(service))
}

/// Identify named offers without exposing their endpoints.
pub fn named_service_protocols(
    manifest: &NodeManifest,
) -> impl Iterator<Item = (&ServiceId, &str)> {
    declared_offers(manifest).filter_map(|declared| {
        parse_offer(declared).map(|_| (&declared.service_id, declared.protocol.as_str()))
    })
}

/// Project advertised destinations for explicit endpoint queries.
pub fn named_service_offers(
    manifest: &NodeManifest,
    include_tcp: bool,
) -> impl Iterator<Item = (&ServiceId, &str, String)> {
    declared_offers(manifest).filter_map(move |declared| {
        let offer = parse_offer(declared)?;
        if !include_tcp && matches!(offer, ServiceOffer::Tcp(_)) {
            return None;
        }
        Some((
            &declared.service_id,
            declared.protocol.as_str(),
            offer.endpoint().to_owned(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offer_manifest(node: &str, collected_at: f64, target: &str, protocol: &str) -> NodeManifest {
        serde_json::from_value(json!({
            "schema":"tofu.node-manifest/v1",
            "node":{"id":node,"name":node,"kind":"server","platform":"linux","architecture":"x86_64"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":collected_at,"ttl_seconds":30},
            "network":{"exported_services":[{"service_id":"catalog","target":target,"protocol":protocol,"bridge_kind":"service_relay"}]}
        }))
        .unwrap()
    }

    #[test]
    fn selecting_by_id_groups_equal_offers_and_requires_a_choice_for_distinct_destinations() {
        let http = "http-service:catalog:http://catalog.example/current";
        let tcp = "tcp-service:catalog:tcp://catalog.example:9000";
        let first = offer_manifest("first", 95.0, http, "http");
        let standby = offer_manifest("standby", 98.0, http, "http");
        let stale = offer_manifest("stale", 60.0, tcp, "tcp");
        let conflicting = offer_manifest("conflicting", 98.0, tcp, "tcp");
        let mut request = NamedServiceRequest {
            service_id: "tofu://service/catalog".into(),
            endpoint: None,
            offer: None,
            paired_nodes: false,
        };
        assert_eq!(
            request.resolve([&first, &standby, &stale], 100.0).unwrap(),
            ChangeIntent::ShareHttpService {
                service_id: ServiceId::parse("catalog").unwrap(),
                endpoint: "http://catalog.example/current".into(),
                paired_nodes: false,
            }
        );
        let ambiguity = request.resolve([&first, &conflicting], 100.0).unwrap_err();
        assert!(ambiguity.contains("http://catalog.example/current, tcp://catalog.example:9000"));
        request.offer = Some(NamedServiceOfferSelector { node_id: conflicting.node.id.clone(), protocol: "tcp".into() });
        assert_eq!(
            request.resolve([&first, &conflicting], 100.0).unwrap(),
            ChangeIntent::ShareTcpService {
                service_id: ServiceId::parse("catalog").unwrap(),
                endpoint: "tcp://catalog.example:9000".into(),
                audience: Audience::HomeCommands,
            }
        );
        assert!(request.resolve([&first, &stale], 100.0).is_err());
        let mut same_node = conflicting.clone();
        let mut another_offer = same_node.network.as_ref().unwrap().exported_services[0].clone();
        another_offer.target = "tcp-service:catalog:tcp://catalog.example:9001".into();
        same_node.network.as_mut().unwrap().exported_services.push(another_offer);
        assert!(request.resolve([&first, &same_node], 100.0).unwrap_err().contains("9001"));
        request.endpoint = Some("tcp://CATALOG.example:9000".into());
        request.paired_nodes = true;
        assert_eq!(
            request.resolve([&first, &conflicting], 100.0).unwrap(),
            ChangeIntent::ShareTcpService {
                service_id: ServiceId::parse("catalog").unwrap(),
                endpoint: "tcp://catalog.example:9000".into(),
                audience: Audience::HomeAndPairedNodes,
            }
        );
        assert!(request.resolve([&first, &stale], 100.0).is_err());
    }
}
