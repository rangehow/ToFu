//! Directed network reachability topology over the Home's nodes.
//!
//! Combines explicit `network_observations` and observations reported inside
//! node manifests into a single directed matrix, without owning any retry
//! timers or circuit breakers (`packages/tofu-core-utils/src` remains the transport
//! route-health owner).

use crate::domain::Inventory;
use crate::error::Result;
use crate::ids::NodeId;
use crate::network::reachability::{
    EvidenceSource, NetworkObservation, ReachabilityCell, ReachabilityMatrix,
    ReachabilityMatrixRow, ReachabilityState, ReachabilityTable,
};
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub struct NetworkTopology {
    table: ReachabilityTable,
    node_online: std::collections::BTreeMap<NodeId, bool>,
}

impl NetworkTopology {
    pub fn build(inventory: &Inventory, now: f64) -> Result<Self> {
        let mut node_online = std::collections::BTreeMap::new();
        for node in &inventory.nodes {
            node_online.insert(node.id.clone(), node.is_reachable());
        }
        let mut table = ReachabilityTable::new();
        for manifest in &inventory.manifests {
            if let Some(network) = &manifest.network {
                for observation in &network.reachability {
                    if observation.source_node_id == manifest.node.id {
                        table.ingest(observation.clone(), now)?;
                    }
                }
            }
        }
        for observation in &inventory.network_observations {
            table.ingest(observation.clone(), now)?;
        }
        Ok(Self { table, node_online })
    }

    pub fn is_node_online(&self, node_id: &NodeId) -> bool {
        self.node_online.get(node_id).copied().unwrap_or(false)
    }

    pub fn table(&self) -> &ReachabilityTable {
        &self.table
    }

    pub fn state(&self, source: &NodeId, target: &str, now: f64) -> ReachabilityState {
        self.table
            .state_at(source, target, now, self.is_node_online(source))
    }

    pub(super) fn provider_state(
        &self,
        source: &NodeId,
        declared_target: &str,
        requested_target: &str,
        now: f64,
    ) -> ReachabilityState {
        if declared_target != requested_target {
            let requested = self.state(source, requested_target, now);
            if requested.is_non_bypassable_denial() {
                return requested;
            }
        }
        self.state(source, declared_target, now)
    }

    pub fn observation(&self, source: &NodeId, target: &str) -> Option<&NetworkObservation> {
        self.table.get(source, target)
    }

    pub fn cells_for_node(&self, node_id: &NodeId, now: f64) -> Vec<ReachabilityCell> {
        let online = self.is_node_online(node_id);
        self.table
            .observations_for_node(node_id)
            .into_iter()
            .map(|obs| ReachabilityCell {
                target: obs.target.clone(),
                state: obs.effective_state(now, online),
                evidence_source: obs.evidence_source,
                observed_at: obs.observed_at,
                latency_ms: obs.latency_ms,
                http_status: obs.http_status,
                detail: obs.detail.clone(),
            })
            .collect()
    }

    pub fn matrix(&self, inventory: &Inventory, now: f64) -> ReachabilityMatrix {
        let mut targets: BTreeSet<String> = self.table.targets();
        for export in &inventory.network_exports {
            targets.insert(export.target.clone());
        }
        let target_list: Vec<String> = targets.into_iter().collect();
        let mut rows = Vec::with_capacity(inventory.nodes.len());
        for node in &inventory.nodes {
            let online = node.is_reachable();
            let mut cells = Vec::with_capacity(target_list.len());
            for target in &target_list {
                if let Some(obs) = self.table.get(&node.id, target) {
                    cells.push(ReachabilityCell {
                        target: target.clone(),
                        state: obs.effective_state(now, online),
                        evidence_source: obs.evidence_source,
                        observed_at: obs.observed_at,
                        latency_ms: obs.latency_ms,
                        http_status: obs.http_status,
                        detail: obs.detail.clone(),
                    });
                } else {
                    cells.push(ReachabilityCell {
                        target: target.clone(),
                        state: if online {
                            ReachabilityState::Unknown
                        } else {
                            ReachabilityState::Unavailable
                        },
                        evidence_source: EvidenceSource::Probe,
                        observed_at: 0.0,
                        latency_ms: None,
                        http_status: None,
                        detail: None,
                    });
                }
            }
            rows.push(ReachabilityMatrixRow {
                node_id: node.id.clone(),
                online,
                cells,
            });
        }
        ReachabilityMatrix {
            generated_at: now,
            targets: target_list,
            rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{AccessKind, Health};
    use crate::discovery::{
        DiscoverySource, DiscoveryState, InventoryMeta, ManifestNodeKind, NetworkFacts,
        NodeIdentityFacts, NodeManifest,
    };
    use crate::fixtures::{fixture_inventory, now};
    use crate::network::service_exports::{BridgeKind, DataPolicy, NetworkServiceExport};
    use std::collections::BTreeSet;

    fn obs(
        node: &str,
        target: &str,
        state: ReachabilityState,
        source: EvidenceSource,
        observed_at: f64,
        ttl_seconds: f64,
    ) -> NetworkObservation {
        NetworkObservation {
            source_node_id: NodeId::parse(node).unwrap(),
            target: target.into(),
            access_kind: AccessKind::Native,
            protocol: "https".into(),
            state,
            evidence_source: source,
            observed_at,
            ttl_seconds,
            revision: 1,
            http_status: None,
            latency_ms: Some(12.0),
            detail: None,
        }
    }

    #[test]
    fn topology_filters_spoofed_manifest_observations_and_tracks_staleness_and_offline_nodes() {
        let mut inventory = fixture_inventory();
        let backend = NodeId::parse("backend-server").unwrap();
        let frontend = NodeId::parse("frontend-server").unwrap();
        let home = NodeId::parse("home").unwrap();

        // Manifest on backend reports an observation for itself (kept) and a spoofed one for home (ignored!).
        inventory.manifests.push(NodeManifest {
            schema: "tofu.node-manifest/v1".into(),
            protocol: None,
            node: NodeIdentityFacts {
                id: backend.clone(),
                name: "Backend".into(),
                kind: ManifestNodeKind::Server,
                platform: "linux".into(),
                architecture: "x86_64".into(),
                boot_id: None,
                home_id: Some(home.clone()),
            },
            inventory: InventoryMeta {
                generation: 1,
                discovery_state: DiscoveryState::Complete,
                discovery_source: DiscoverySource::Native,
                collected_at: now(),
                ttl_seconds: 300.0,
            },
            compute: None,
            storage: None,
            runtime: None,
            network: Some(NetworkFacts {
                connection_kind: None,
                reachability: vec![
                    obs(
                        "backend-server",
                        "https://api.example.com",
                        ReachabilityState::Reachable,
                        EvidenceSource::Probe,
                        now(),
                        60.0,
                    ),
                    obs(
                        "home",
                        "https://spoofed.example.com",
                        ReachabilityState::Reachable,
                        EvidenceSource::Probe,
                        now(),
                        60.0,
                    ),
                ],
                exported_services: Vec::new(),
                gateway_refs: Vec::new(),
            }),
            models: Vec::new(),
            services: Vec::new(),
            interaction: None,
            dynamic_state: None,
            capabilities: BTreeSet::new(),
            policy: None,
        });

        // Take frontend-server offline.
        let fe_idx = inventory
            .nodes
            .iter()
            .position(|n| n.id == frontend)
            .unwrap();
        for a in &mut inventory.nodes[fe_idx].access {
            a.health = Health::Offline;
        }
        inventory.network_exports.push(NetworkServiceExport {
            id: "exp-1".into(),
            provider_node_id: backend.clone(),
            owner_home_id: Some(home.clone()),
            bridge_kind: BridgeKind::ServiceRelay,
            target: "https://export-only.example.com".into(),
            service_scope: "web".into(),
            protocol: "https".into(),
            home_allowed: true,
            node_exported: true,
            resource_allowed: true,
            allowed_consumers: BTreeSet::new(),
            allowed_task_scopes: BTreeSet::new(),
            max_hops: 1,
            data_policy: DataPolicy::default(),
            expires_at: None,
            revoked: false,
        });

        let topo = NetworkTopology::build(&inventory, now()).unwrap();
        assert!(topo.is_node_online(&backend));
        assert!(!topo.is_node_online(&frontend));
        assert_eq!(
            topo.state(&backend, "https://api.example.com", now()),
            ReachabilityState::Reachable
        );
        // Spoofed observation from backend's manifest claiming to be home must not be ingested.
        assert_eq!(
            topo.state(&home, "https://spoofed.example.com", now()),
            ReachabilityState::Unknown
        );
        // After TTL expires, effective state becomes Stale.
        assert_eq!(
            topo.state(&backend, "https://api.example.com", now() + 120.0),
            ReachabilityState::Stale
        );

        // Matrix includes both observed targets and export-only targets; offline nodes report Unavailable.
        let matrix = topo.matrix(&inventory, now());
        assert!(matrix
            .targets
            .contains(&"https://export-only.example.com".to_string()));
        let fe_row = matrix.rows.iter().find(|r| r.node_id == frontend).unwrap();
        assert!(!fe_row.online);
        assert!(fe_row
            .cells
            .iter()
            .all(|c| c.state == ReachabilityState::Unavailable));

        let be_cells = topo.cells_for_node(&backend, now());
        assert_eq!(be_cells.len(), 1);
        assert_eq!(be_cells[0].target, "https://api.example.com");
    }

    #[test]
    fn provider_state_preserves_non_bypassable_denial_on_requested_target() {
        let mut inventory = fixture_inventory();
        let backend = NodeId::parse("backend-server").unwrap();
        inventory.network_observations.push(obs(
            "backend-server",
            "https://gateway.internal",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
        ));
        inventory.network_observations.push(obs(
            "backend-server",
            "https://blocked.example.com",
            ReachabilityState::PolicyDenied,
            EvidenceSource::RealRequest,
            now(),
            300.0,
        ));
        let topo = NetworkTopology::build(&inventory, now()).unwrap();
        assert_eq!(
            topo.provider_state(
                &backend,
                "https://gateway.internal",
                "https://blocked.example.com",
                now(),
            ),
            ReachabilityState::PolicyDenied
        );
        assert_eq!(
            topo.provider_state(
                &backend,
                "https://gateway.internal",
                "https://allowed.example.com",
                now(),
            ),
            ReachabilityState::Reachable
        );
    }
}
