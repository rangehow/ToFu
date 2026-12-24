//! Reviewed replacement of the provider of an existing named service.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::named_service::{declared_offers, parse_offer, service_id, ServiceOffer};
use crate::{
    network::{http_service, tcp_service, NetworkServiceExport},
    registered::{config_list, NativeObservation},
    NodeId, NodeManifest, ServiceId,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceMoveRequest {
    pub service_id: String,
    pub destination_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceMove {
    pub request: NamedServiceMoveRequest,
    service_id: ServiceId,
    provider: NodeId,
    provider_name: String,
    credential: String,
    endpoint: String,
    source: BTreeSet<(NodeId, String)>,
}

impl NamedServiceMoveRequest {
    pub fn resolve(
        self,
        config: &Map<String, Value>,
        (node, name, credential): (&str, &str, &str),
        observation: Option<&NativeObservation>,
        now: f64,
    ) -> Result<NamedServiceMove, String> {
        let id = service_id(&self.service_id)?;
        let provider = NodeId::parse(node).map_err(|error| error.message)?;
        let manifest = observation
            .and_then(|evidence| evidence.manifest_for(node, credential))
            .filter(|manifest| !manifest.is_expired(now))
            .ok_or("The destination has no current service declaration.")?;
        let existing: Vec<NetworkServiceExport> = config_list(config, "network_exports")?;
        let active = active_offers(&existing, &id, now).collect::<Vec<_>>();
        if active.is_empty() {
            return Err("Share the named service before moving it.".into());
        }
        let requested = self
            .endpoint
            .as_deref()
            .map(|endpoint| {
                ServiceOffer::parse(&id, endpoint)
                    .ok_or("Use an exact advertised HTTP(S) or TCP endpoint.")
            })
            .transpose()?;
        let old_transport = &active[0].1;
        if requested.is_none()
            && active
                .iter()
                .any(|(_, offer)| !same_transport(offer, old_transport))
        {
            return Err("This service ID has HTTP and TCP access. Specify the exact destination endpoint to move one.".into());
        }
        let transport = requested.as_ref().unwrap_or(old_transport);
        let destinations: BTreeSet<_> = declared_offers(manifest)
            .filter(|offer| offer.service_id == id)
            .filter_map(parse_offer)
            .filter(|offer| {
                same_transport(offer, transport)
                    && requested
                        .as_ref()
                        .is_none_or(|requested| requested == offer)
            })
            .map(|offer| offer.endpoint().to_owned())
            .collect();
        if destinations.len() > 1 {
            return Err(format!(
                "Choose the destination endpoint: {}",
                destinations.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        let endpoint = destinations
            .into_iter()
            .next()
            .ok_or("The destination does not advertise this service and transport.")?;
        let source: BTreeSet<_> = active
            .iter()
            .filter(|(_, offer)| same_transport(offer, transport))
            .map(|(export, offer)| (export.provider_node_id.clone(), offer.endpoint().to_owned()))
            .collect();
        if source.is_empty() {
            return Err("Share this service and transport before moving it.".into());
        }
        Ok(NamedServiceMove {
            request: self,
            service_id: id,
            provider,
            provider_name: name.into(),
            credential: credential.into(),
            endpoint,
            source,
        })
    }
}

impl NamedServiceMove {
    pub fn provider(&self) -> &NodeId {
        &self.provider
    }

    pub fn preview(&self) -> Value {
        json!({
            "address": http_service::address(&self.service_id),
            "intent": {
                "operation": "move_named_service", "service_id": self.service_id,
                "sources": self.source, "destination": self.provider_name, "destination_node": self.provider,
                "endpoint": self.endpoint
            }
        })
    }

    pub fn destination(&self) -> Result<(String, String), String> {
        let offer = self.offer()?;
        Ok(match offer {
            ServiceOffer::Http(service) => (service.target().into(), service.protocol().into()),
            ServiceOffer::Tcp(service) => (service.target().into(), tcp_service::PROTOCOL.into()),
        })
    }

    pub fn matches_provider(
        &self,
        node: &str,
        credential: &str,
        manifest: &NodeManifest,
        now: f64,
    ) -> bool {
        if self.provider.as_str() != node
            || self.provider != manifest.node.id
            || self.credential != credential
        {
            return false;
        }
        match self.offer() {
            Ok(ServiceOffer::Http(service)) => service.is_declared_by(manifest, now),
            Ok(ServiceOffer::Tcp(service)) => service.is_declared_by(manifest, now),
            Err(_) => false,
        }
    }

    pub fn apply(
        &self,
        mut config: Map<String, Value>,
        now: f64,
    ) -> Result<Map<String, Value>, String> {
        let mut exports: Vec<NetworkServiceExport> = config_list(&config, "network_exports")?;
        let offer = self.offer()?;
        let (target, protocol) = self.destination()?;
        let mut found = false;
        for export in &mut exports {
            let Some(previous) = active_offer(export, &self.service_id, now) else {
                continue;
            };
            if !same_transport(&offer, &previous) {
                continue;
            }
            found = true;
            if export.provider_node_id != self.provider || export.target != target {
                export.id = super::id_for(
                    "service-move",
                    &format!("{}\0{}\0{}", export.id, self.provider, target),
                );
                export.provider_node_id = self.provider.clone();
                export.target.clone_from(&target);
                export.protocol.clone_from(&protocol);
            }
        }
        if !found {
            return Err("No approved access remains for this service.".into());
        }
        config.insert("network_exports".into(), json!(exports));
        Ok(config)
    }

    fn offer(&self) -> Result<ServiceOffer, String> {
        ServiceOffer::parse(&self.service_id, &self.endpoint)
            .ok_or_else(|| "Invalid reviewed service endpoint.".into())
    }
}

fn active_offers<'a>(
    exports: &'a [NetworkServiceExport],
    id: &'a ServiceId,
    now: f64,
) -> impl Iterator<Item = (&'a NetworkServiceExport, ServiceOffer)> {
    exports
        .iter()
        .filter_map(move |export| active_offer(export, id, now).map(|offer| (export, offer)))
}

fn active_offer(export: &NetworkServiceExport, id: &ServiceId, now: f64) -> Option<ServiceOffer> {
    if export
        .owner_home_id
        .as_ref()
        .is_some_and(|home| home.as_str() != "home")
        || !export.is_active(now)
        || !export.home_allowed
        || !export.node_exported
        || !export.resource_allowed
    {
        return None;
    }
    if let Some(http) =
        http_service::HttpService::from_export(export).filter(|http| http.id() == id)
    {
        Some(ServiceOffer::Http(http))
    } else {
        tcp_service::TcpService::from_export(export)
            .filter(|tcp| tcp.id() == id)
            .map(ServiceOffer::Tcp)
    }
}

fn same_transport(left: &ServiceOffer, right: &ServiceOffer) -> bool {
    std::mem::discriminant(left) == std::mem::discriminant(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutover_pins_the_destination_and_preserves_every_existing_grant() {
        let service_id = ServiceId::parse("reports").unwrap();
        let old_provider = NodeId::parse("old").unwrap();
        let dest_provider = NodeId::parse("dest").unwrap();
        let home = NodeId::parse("home").unwrap();
        let old = tcp_service::TcpService::parse(&service_id, "tcp://127.0.0.1:8080").unwrap();
        let dest = tcp_service::TcpService::parse(&service_id, "tcp://127.0.0.1:8081").unwrap();
        let config = super::super::share_tcp_service(
            Map::new(),
            &old,
            &home,
            [old_provider],
            tcp_service::Audience::HomeAndPairedNodes,
        )
        .unwrap();
        let mut exports: Vec<NetworkServiceExport> =
            config_list(&config, "network_exports").unwrap();
        exports[0]
            .allowed_consumers
            .insert(NodeId::parse("reader").unwrap());
        exports[0].allowed_task_scopes.insert("reports".into());
        exports[0].expires_at = Some(205.0);
        let mut expired = exports[1].clone();
        expired.id = "expired".into();
        expired.expires_at = Some(90.0);
        exports.push(expired);
        let config = Map::from_iter([("network_exports".into(), json!(exports))]);
        let observation: NativeObservation = serde_json::from_value(json!({
            "credential_id":"pair-dest","received_at_ms":95_000,
            "manifest":{
                "schema":"tofu.node-manifest/v1",
                "node":{"id":"dest","name":"Destination agent","kind":"server","platform":"linux","architecture":"x86_64"},
                "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":95,"ttl_seconds":30},
                "network":{"exported_services":[{"service_id":"reports","target":dest.target(),"protocol":"tcp","bridge_kind":"service_relay"}]}
            }
        })).unwrap();
        let request = NamedServiceMoveRequest {
            service_id: "tofu://service/reports".into(),
            destination_node: "Destination".into(),
            endpoint: None,
        };
        assert!(request
            .clone()
            .resolve(
                &config,
                ("dest", "Destination", "rotated"),
                Some(&observation),
                100.0
            )
            .is_err());
        let plan = request
            .resolve(
                &config,
                ("dest", "Destination", "pair-dest"),
                Some(&observation),
                100.0,
            )
            .unwrap();
        let view = plan.preview();
        assert_eq!(view["address"], "tofu://service/reports");
        assert_eq!(view["intent"]["sources"], json!([["old", old.endpoint()]]));
        assert_eq!(view["intent"]["endpoint"], dest.endpoint());
        assert!(!view.to_string().contains("pair-dest"));
        assert!(plan.matches_provider("dest", "pair-dest", &observation.manifest, 100.0));
        assert!(!plan.matches_provider("dest", "rotated", &observation.manifest, 100.0));
        assert!(!plan.matches_provider("dest", "pair-dest", &observation.manifest, 200.0));
        let moved: Vec<NetworkServiceExport> =
            config_list(&plan.apply(config, 100.0).unwrap(), "network_exports").unwrap();
        let mut expected = exports.clone();
        for (entry, updated) in expected[..2].iter_mut().zip(&moved) {
            assert_ne!(entry.id, updated.id);
            entry.id.clone_from(&updated.id);
            entry.provider_node_id = dest_provider.clone();
            entry.target = dest.target().into();
        }
        assert_eq!(moved, expected);
        assert_eq!(serde_json::to_vec(&plan).unwrap().len(), 256);
    }
}
