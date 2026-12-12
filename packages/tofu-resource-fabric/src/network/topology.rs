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
