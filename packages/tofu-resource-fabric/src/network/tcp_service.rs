//! TCP service identities and placement for explicitly shared byte streams.

use super::http_service::{address, parse_address};
use super::placement::{place_network_in_topology, NetworkPlacementRequest, PlacementPaths};
use super::public_page::MAX_TARGET_BYTES;
use super::{BridgeKind, DataClassification, NetworkServiceExport, NetworkTopology};
use crate::{discovery::NodeManifest, domain::Inventory, NodeId, ServiceId};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

pub const PROTOCOL: &str = "tcp";
pub const FEATURE: &str = "fabric_tcp_service";
pub const OPEN_COMMAND: &str = "resource_tcp_open";
pub const OPEN_PATH: &str = "/api/desktop/tcp-forward";
/// Which clients the owner approved to use a named TCP service. Older
/// reviews cover their original paired-node audience.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    #[default]
    PairedNodes,
    HomeCommands,
    HomeAndPairedNodes,
}

impl Audience {
    pub fn includes_home_commands(self) -> bool {
        matches!(self, Self::HomeCommands | Self::HomeAndPairedNodes)
    }

    pub fn includes_paired_nodes(self) -> bool {
        matches!(self, Self::PairedNodes | Self::HomeAndPairedNodes)
    }
}

/// Home command access must be explicit. An empty consumer set is the
/// paired-node audience used by existing TCP reviews.
pub fn allows_consumer(export: &NetworkServiceExport, consumer: &NodeId, home: &NodeId) -> bool {
    if consumer == home {
        export.allowed_consumers.contains(home)
    } else {
        export.allows_consumer(consumer)
    }
}

const TARGET_PREFIX: &str = "tcp-service:";

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TcpService {
    id: ServiceId,
    endpoint: String,
    host: String,
    port: u16,
    target: String,
}

impl TcpService {
    pub fn parse(id: &ServiceId, endpoint: &str) -> Option<Self> {
        parse_address(&address(id))?;
        let authority = endpoint.strip_prefix("tcp://")?;
        if authority.is_empty()
            || authority.bytes().any(|byte| {
                byte.is_ascii_whitespace() || byte.is_ascii_control() || b"/\\?#@%".contains(&byte)
            })
        {
            return None;
        }
        // Parse TCP addresses with the same DNS/IP normalization as HTTP.
        let parsed = Url::parse(&format!("http://{authority}")).ok()?;
        let port = authority
            .rsplit_once(':')?
            .1
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)?;
        let (host, canonical) = match parsed.host()? {
            Host::Domain(host) => (host.to_owned(), host.to_owned()),
            Host::Ipv4(ip) => (ip.to_string(), ip.to_string()),
            Host::Ipv6(ip) => (ip.to_string(), format!("[{ip}]")),
        };
        let endpoint = format!("tcp://{canonical}:{port}");
        let target = format!("{TARGET_PREFIX}{id}:{endpoint}");
        (target.len() <= MAX_TARGET_BYTES).then(|| Self {
            id: id.clone(),
            endpoint,
            host,
            port,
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
        &self.endpoint
    }
    pub fn target(&self) -> &str {
        &self.target
    }
    pub fn connect_address(&self) -> (&str, u16) {
        (&self.host, self.port)
    }

    pub fn from_export(export: &NetworkServiceExport) -> Option<Self> {
        (export.bridge_kind == BridgeKind::ServiceRelay
            && export.service_scope == FEATURE
            && export.protocol == PROTOCOL)
            .then(|| Self::from_target(&export.target))
            .flatten()
    }

    pub fn is_declared_by(&self, manifest: &NodeManifest, now: f64) -> bool {
        !manifest.is_expired(now)
            && manifest.network.as_ref().is_some_and(|network| {
                network.exported_services.iter().any(|offer| {
                    offer.service_id == self.id
                        && offer.bridge_kind == BridgeKind::ServiceRelay
                        && offer.target == self.target
                        && offer.protocol == PROTOCOL
                })
            })
    }
}

pub fn place_tcp_service<'a>(
    inventory: &'a Inventory,
    consumer: &NodeId,
    id: &ServiceId,
    now: f64,
) -> Option<(NodeId, TcpService, &'a NetworkServiceExport)> {
    let topology = NetworkTopology::build(inventory, now).ok()?;
    place_tcp_service_with_topology(inventory, &topology, consumer, id, now, |_| true)
}

pub fn place_tcp_service_with_topology<'a>(
    inventory: &'a Inventory,
    topology: &NetworkTopology,
    consumer: &NodeId,
    id: &ServiceId,
    now: f64,
    provider_supports_tcp: impl Fn(&NodeId) -> bool,
) -> Option<(NodeId, TcpService, &'a NetworkServiceExport)> {
    let request = NetworkPlacementRequest {
        task_id: None,
        task_scope: None,
        consumer_node_id: consumer.clone(),
        home_id: None,
        target: address(id),
        protocol: PROTOCOL.into(),
        configured_proxy_available: false,
        data_classification: DataClassification::Internal,
        requires_source_egress: true,
        preferred_provider_nodes: Vec::new(),
        excluded_provider_nodes: Default::default(),
    };
    let selected = place_network_in_topology(
        inventory,
        topology,
        &request,
        now,
        PlacementPaths::ApprovedRelay,
        |_| false,
        |export| export.target.as_str(),
        inventory.network_exports.iter().filter(|export| {
            export.data_policy.allowed_environments.is_empty()
                && TcpService::from_export(export).is_some_and(|service| {
                    service.id() == id
                        && provider_supports_tcp(&export.provider_node_id)
                        && inventory
                            .manifest(&export.provider_node_id)
                            .is_some_and(|manifest| service.is_declared_by(manifest, now))
                })
        }),
    )
    .ok()?;
    let export = inventory
        .network_exports
        .iter()
        .find(|export| selected.export_id.as_deref() == Some(export.id.as_str()))?;
    Some((
        selected.provider_node_id,
        TcpService::from_export(export)?,
        export,
    ))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    pub node_id: NodeId,
    pub service_id: ServiceId,
}

/// Single-use paired byte streams. Upload sends data toward the peer.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TunnelStreams {
    pub download: String,
    pub upload: String,
}

impl TunnelStreams {
    pub fn valid(&self) -> bool {
        crate::native_workspace::valid_transfer_id(&self.download)
            && crate::native_workspace::valid_transfer_id(&self.upload)
            && self.download != self.upload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_tcp_grant_has_the_same_audience_in_advice_and_execution() {
        let home = NodeId::parse("home").unwrap();
        let peer = NodeId::parse("peer").unwrap();
        let provider = NodeId::parse("provider").unwrap();
        let service =
            TcpService::parse(&ServiceId::parse("db").unwrap(), "tcp://localhost:5432").unwrap();
        for (audience, home_allowed, peer_allowed) in [
            (Audience::PairedNodes, false, true),
            (Audience::HomeCommands, true, false),
            (Audience::HomeAndPairedNodes, true, true),
        ] {
            let config = crate::changes::share_tcp_service(
                Default::default(),
                &service,
                &home,
                [provider.clone()],
                audience,
            )
            .unwrap();
            let exports: Vec<NetworkServiceExport> =
                crate::registered::config_list(&config, "network_exports").unwrap();
            for (consumer, allowed) in [(&home, home_allowed), (&peer, peer_allowed)] {
                assert_eq!(
                    exports.iter().any(|export| {
                        super::super::evaluate_export_permission(
                            export,
                            &home,
                            consumer,
                            None,
                            None,
                            &[],
                            0.0,
                        )
                        .0
                        .effective
                    }),
                    allowed
                );
            }
        }
    }

    #[test]
    fn only_an_exact_canonical_host_and_port_can_be_offered() {
        let id = ServiceId::parse("database").unwrap();
        for invalid in [
            "tcp://host",
            "tcp://host:0",
            "tcp://host:65536",
            "tcp://name@host:22",
            "tcp://host:22/",
            "tcp://host:22?q",
            "tcp://::1:22",
            "tcp://host:22\n",
            "tcp://host:22\\broken",
        ] {
            assert!(TcpService::parse(&id, invalid).is_none(), "{invalid}");
        }
        let service = TcpService::parse(&id, "tcp://[::1]:5432").unwrap();
        assert_eq!(service.connect_address(), ("::1", 5432));
        assert_eq!(TcpService::from_target(service.target()), Some(service));
        assert_eq!(
            TcpService::parse(&id, "tcp://Example.COM:80")
                .unwrap()
                .endpoint(),
            "tcp://example.com:80"
        );
    }
}
