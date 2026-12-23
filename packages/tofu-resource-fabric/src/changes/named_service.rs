//! Resolve advertised service identifiers to exact, reviewable endpoints.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_digest: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paired_nodes: bool,
}

/// An eligible canonical destination, independent of the provider serving it.
pub struct NamedServiceOffer {
    pub intent: ChangeIntent,
    pub digest: String,
}

impl NamedServiceOffer {
    pub fn endpoint(&self) -> &str {
        match &self.intent {
            ChangeIntent::ShareHttpService { endpoint, .. }
            | ChangeIntent::ShareTcpService { endpoint, .. } => endpoint,
            _ => "",
        }
    }
}

impl NamedServiceRequest {
    pub fn resolve<'a>(
        &self,
        manifests: impl IntoIterator<Item = &'a NodeManifest>,
        now: f64,
    ) -> Result<ChangeIntent, String> {
        self.resolve_with(manifests, now, |_, _| true)
    }

    pub fn resolve_with<'a>(
        &self,
        manifests: impl IntoIterator<Item = &'a NodeManifest>,
        now: f64,
        selectable: impl Fn(&NodeManifest, &crate::discovery::ExportedServiceDecl) -> bool,
    ) -> Result<ChangeIntent, String> {
        let offers = self.selectable_offers(manifests, now, selectable)?;
        let mut iter = offers.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) if self.offer_digest.is_some() => Err(
                "The service endpoint selected by placement is unavailable. Check placement again."
                    .into(),
            ),
            (None, _) => Err(format!(
                "No current paired node advertises service {} at the requested scope.",
                service_id(&self.service_id)?,
            )),
            (Some(only), None) => Ok(only.intent),
            (Some(first), Some(second)) => {
                let endpoints = std::iter::once(first)
                    .chain(std::iter::once(second))
                    .chain(iter)
                    .map(|offer| offer.endpoint().to_owned())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Service {} advertises several endpoints. Choose the exact endpoint for the review: {endpoints}",
                    service_id(&self.service_id)?,
                ))
            }
        }
    }

    pub fn selectable_offers<'a>(
        &self,
        manifests: impl IntoIterator<Item = &'a NodeManifest>,
        now: f64,
        selectable: impl Fn(&NodeManifest, &crate::discovery::ExportedServiceDecl) -> bool,
    ) -> Result<Vec<NamedServiceOffer>, String> {
        let id = service_id(&self.service_id)?;
        if self
            .offer
            .as_ref()
            .is_some_and(|offer| !matches!(offer.protocol.as_str(), "http" | "https" | "tcp"))
        {
            return Err("Choose an offered HTTP, HTTPS, or TCP protocol.".into());
        }
        if self.offer_digest.as_deref().is_some_and(|digest| {
            digest.len() != 64
                || !digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err("Use the offer digest from the command's placement review.".into());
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
        for manifest in manifests.into_iter().filter(|manifest| {
            !manifest.is_expired(now)
                && self
                    .offer
                    .as_ref()
                    .is_none_or(|offer| offer.node_id == manifest.node.id)
        }) {
            for declared in declared_offers(manifest).filter(|declared| {
                declared.service_id == id
                    && self
                        .offer
                        .as_ref()
                        .is_none_or(|offer| offer.protocol == declared.protocol)
            }) {
                let Some(offer) = parse_offer(declared) else {
                    continue;
                };
                if requested_endpoint
                    .as_ref()
                    .is_none_or(|requested| requested == &offer)
                    && self
                        .offer_digest
                        .as_ref()
                        .is_none_or(|digest| *digest == offer.digest())
                    && selectable(manifest, declared)
                {
                    destinations
                        .entry(offer.endpoint().to_owned())
                        .or_insert(offer);
                }
            }
        }
        Ok(destinations
            .into_iter()
            .map(|(endpoint, offer)| {
                let id = id.clone();
                let digest = offer.digest();
                let intent = match offer {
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
                };
                NamedServiceOffer { intent, digest }
            })
            .collect())
    }
}

/// Identify the canonical endpoint reviewed for a logical service, independent
/// of which authorized paired node can provide it.
pub fn named_service_offer_digest(intent: &ChangeIntent) -> Option<String> {
    let (id, endpoint) = match intent {
        ChangeIntent::ShareHttpService {
            service_id,
            endpoint,
            ..
        }
        | ChangeIntent::ShareTcpService {
            service_id,
            endpoint,
            ..
        } => (service_id, endpoint),
        _ => return None,
    };
    Some(ServiceOffer::parse(id, endpoint)?.digest())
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

    fn digest(&self) -> String {
        let target = match self {
            Self::Http(service) => service.target(),
            Self::Tcp(service) => service.target(),
        };
        format!("{:x}", Sha256::digest(target.as_bytes()))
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
            offer_digest: None,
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
        let ready = request
            .resolve_with([&first, &conflicting], 100.0, |_, offer| {
                offer.protocol == "http"
            })
            .unwrap();
        let mut pinned = request.clone();
        pinned.offer_digest = named_service_offer_digest(&ready);
        assert_eq!(
            pinned.resolve([&standby, &conflicting], 100.0).unwrap(),
            ready
        );
        assert!(pinned
            .resolve([&conflicting], 100.0)
            .unwrap_err()
            .contains("selected by placement"));
        assert!(pinned
            .resolve_with([&first, &conflicting], 100.0, |_, _| true)
            .is_ok());
        assert!(pinned
            .resolve_with([&first, &conflicting], 100.0, |_, offer| offer.protocol
                == "tcp")
            .is_err());
        pinned.offer_digest = Some("invalid".into());
        assert!(pinned
            .resolve([&first], 100.0)
            .unwrap_err()
            .contains("offer digest"));
        request.offer = Some(NamedServiceOfferSelector {
            node_id: conflicting.node.id.clone(),
            protocol: "tcp".into(),
        });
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
        same_node
            .network
            .as_mut()
            .unwrap()
            .exported_services
            .push(another_offer);
        assert!(request
            .resolve([&first, &same_node], 100.0)
            .unwrap_err()
            .contains("9001"));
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
