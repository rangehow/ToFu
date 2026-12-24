//! Review and extend an existing Home-approved service to one paired node.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::named_service::{service_id, ServiceOffer};
use crate::{
    command_services::CommandServices,
    network::{http_service, tcp_service, NetworkServiceExport},
    registered::config_list,
    NodeId, ServiceId,
};

const STALE: &str =
    "The named service grant changed. Check its placement again before preparing an approval.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceAccessRequest {
    pub service_id: String,
    pub consumer: NodeId,
    pub grant: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceAccess {
    pub request: NamedServiceAccessRequest,
    service_id: ServiceId,
    endpoint: String,
    protocol: String,
    providers: BTreeSet<NodeId>,
    export_ids: BTreeSet<String>,
}

impl NamedServiceAccessRequest {
    pub fn resolve(
        self,
        config: &Map<String, Value>,
        now: f64,
    ) -> Result<NamedServiceAccess, String> {
        let id = service_id(&self.service_id)?;
        NodeId::parse(self.consumer.as_str()).map_err(|error| error.message)?;
        let home = NodeId::parse("home").expect("stable Home identity");
        let exports = config_list(config, "network_exports")?;
        let plan = NamedServiceAccess::from_exports(&exports, &id, &home, &self.consumer, now)?
            .ok_or(STALE)?;
        if plan.request != self {
            return Err(STALE.into());
        }
        Ok(plan)
    }
}

impl NamedServiceAccess {
    /// Only extend a current Home command grant on an unambiguous destination.
    /// Other policy failures remain ordinary refusals.
    pub fn from_exports(
        exports: &[NetworkServiceExport],
        id: &ServiceId,
        home: &NodeId,
        consumer: &NodeId,
        now: f64,
    ) -> Result<Option<Self>, String> {
        if consumer == home {
            return Ok(None);
        }
        let ids = BTreeSet::from([id.clone()]);
        let (http, tcp) =
            CommandServices::approved_named_protocols(&ids, exports, home, consumer, now)
                .map_err(|error| error.to_string())?;
        if !http.is_empty() || !tcp.is_empty() {
            return Ok(None);
        }

        let mut current = Vec::new();
        let mut endpoint: Option<String> = None;
        for export in exports.iter().filter(|export| export.is_active(now)) {
            let offer = http_service::HttpService::from_export(export)
                .filter(|service| service.id() == id)
                .map(ServiceOffer::Http)
                .or_else(|| {
                    tcp_service::TcpService::from_export(export)
                        .filter(|service| service.id() == id)
                        .map(ServiceOffer::Tcp)
                });
            let Some(offer) = offer else { continue };
            if endpoint
                .as_ref()
                .is_some_and(|existing| existing != offer.endpoint())
            {
                return Ok(None);
            }
            endpoint.get_or_insert_with(|| offer.endpoint().to_owned());
            current.push(export);
        }
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        current.sort_by(|left, right| left.id.cmp(&right.id));
        if current.windows(2).any(|pair| pair[0].id == pair[1].id) {
            return Err("Named service export IDs must be unique.".into());
        }
        let mut export_ids = BTreeSet::new();
        let mut providers = BTreeSet::new();
        let mut protocol = None;
        for export in &current {
            let (http, tcp) = CommandServices::approved_named_protocols(
                &ids,
                std::slice::from_ref(*export),
                home,
                home,
                now,
            )
            .map_err(|error| error.to_string())?;
            if http.is_empty() && tcp.is_empty() {
                continue;
            }
            export_ids.insert(export.id.clone());
            providers.insert(export.provider_node_id.clone());
            protocol = Some(export.protocol.clone());
        }
        let Some(protocol) = protocol else {
            return Ok(None);
        };
        let digest = serde_json::to_vec(&(id, home, consumer, current))
            .map_err(|error| error.to_string())?;
        let grant = format!("{:x}", Sha256::digest(digest));
        Ok(Some(Self {
            request: NamedServiceAccessRequest {
                service_id: http_service::address(id),
                consumer: consumer.clone(),
                grant,
            },
            service_id: id.clone(),
            endpoint,
            protocol,
            providers,
            export_ids,
        }))
    }

    pub fn service_id(&self) -> &ServiceId {
        &self.service_id
    }
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    pub fn providers(&self) -> &BTreeSet<NodeId> {
        &self.providers
    }

    pub fn preview(&self) -> Value {
        json!({
            "address": http_service::address(&self.service_id),
            "intent": {
                "operation": "extend_named_service_access",
                "service_id": self.service_id,
                "consumer": self.request.consumer,
                "endpoint": self.endpoint,
                "providers": self.providers,
            }
        })
    }

    pub fn apply(
        &self,
        mut config: Map<String, Value>,
        now: f64,
    ) -> Result<Map<String, Value>, String> {
        if self.request.clone().resolve(&config, now)? != *self {
            return Err(STALE.into());
        }
        let mut exports: Vec<NetworkServiceExport> = config_list(&config, "network_exports")?;
        for export in &mut exports {
            if self.export_ids.contains(&export.id) {
                export
                    .allowed_consumers
                    .insert(self.request.consumer.clone());
            }
        }
        config.insert("network_exports".into(), json!(exports));
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::share_tcp_service;
    use tcp_service::{Audience, TcpService};

    #[test]
    fn extends_one_recipient_and_rejects_a_changed_grant() {
        let id = ServiceId::parse("reports").unwrap();
        let home = NodeId::parse("home").unwrap();
        let provider = NodeId::parse("provider").unwrap();
        let consumer = NodeId::parse("tcp-consumer").unwrap();
        let service = TcpService::parse(&id, "tcp://reports.internal:1234").unwrap();
        let config = share_tcp_service(
            Map::new(),
            &service,
            &home,
            [provider.clone()],
            Audience::HomeCommands,
        )
        .unwrap();
        let original: Vec<NetworkServiceExport> = config_list(&config, "network_exports").unwrap();
        let plan = NamedServiceAccess::from_exports(&original, &id, &home, &consumer, 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(plan.providers(), &[provider].into());
        assert!(!serde_json::to_string(&plan.request)
            .unwrap()
            .contains(service.endpoint()));
        assert_eq!(plan.preview()["intent"]["endpoint"], service.endpoint());
        let added = plan.apply(config.clone(), 1.0).unwrap();
        let mut actual: Vec<NetworkServiceExport> = config_list(&added, "network_exports").unwrap();
        assert_eq!(actual.len(), original.len());
        assert_eq!(
            actual[0].allowed_consumers,
            [home.clone(), consumer.clone()].into()
        );
        assert_eq!(
            added["network_exports"].to_string().len()
                - config["network_exports"].to_string().len(),
            15
        );
        actual[0].allowed_consumers.remove(&consumer);
        assert_eq!(actual, original);

        let mut changed = config.clone();
        changed["network_exports"][0]["expires_at"] = json!(50.0);
        assert!(plan.request.clone().resolve(&changed, 1.0).is_err());
        assert!(plan.apply(changed, 1.0).is_err());
        let mut blocked = original.clone();
        blocked[0].home_allowed = false;
        assert!(
            NamedServiceAccess::from_exports(&blocked, &id, &home, &consumer, 1.0)
                .unwrap()
                .is_none()
        );
        let mut token = plan.request;
        token.consumer = NodeId::parse("other").unwrap();
        assert!(token.resolve(&config, 1.0).is_err());
    }
}
