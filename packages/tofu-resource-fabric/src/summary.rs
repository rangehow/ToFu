//! Compact resource-center projection for the UI and the Agent summary.
//!
//! This carries counts and locations only. It never includes credentials,
//! grants' secret material (there is none) or file contents. The devices page
//! renders it when the Home serves a fabric projection; an older Home serves
//! nothing and the page reports the source as absent.

use crate::access::AccessKind;
use crate::discovery::{ComputeFacts, DiscoveryState};
use crate::domain::{Inventory, NodeRole, ResourceKind};
use crate::network::{
    evaluate_export_permission, BridgeKind, NetworkTopology, ReachabilityCell, ReachabilityMatrix,
};
use crate::resource_graph::ResourceGraph;
use crate::service::Environment;
use crate::workspace::WorkspaceMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod discovered;
pub use discovered::{discovered_resources, DiscoveredResources};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCounts {
    pub nodes: usize,
    pub nodes_online: usize,
    pub resources: usize,
    pub model_services: usize,
    pub workspaces: usize,
    pub services: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_exports: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_entities: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_edges: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedResourceSummary {
    pub export_id: String,
    pub provider_node_id: crate::ids::NodeId,
    pub target: String,
    pub bridge_kind: BridgeKind,
    pub authorized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSummary {
    pub id: crate::ids::ResourceId,
    pub kind: ResourceKind,
    pub name: String,
    pub health: crate::access::Health,
    /// Capabilities the owner granted and are usable now.
    pub capabilities: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageCapacitySummary {
    pub disk_total_gib: f64,
    pub disk_free_gib: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSummary {
    pub id: crate::ids::NodeId,
    pub name: String,
    pub online: bool,
    pub roles: BTreeSet<NodeRole>,
    pub labels: BTreeSet<String>,
    pub access: Vec<AccessKind>,
    pub resources: Vec<ResourceSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<ComputeFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageCapacitySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reachability: Vec<ReachabilityCell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_resources: Vec<SharedResourceSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_state: Option<DiscoveryState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSummary {
    pub id: crate::ids::WorkspaceId,
    pub name: String,
    pub bindings: Vec<WorkspaceBindingSummary>,
    #[serde(
        default,
        skip_serializing_if = "crate::workspace::WorkspaceRequirements::is_empty"
    )]
    pub requirements: crate::workspace::WorkspaceRequirements,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBindingSummary {
    pub alias: String,
    pub node_id: crate::ids::NodeId,
    pub resource_id: crate::ids::ResourceId,
    pub mode: WorkspaceMode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uri: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSummary {
    pub id: crate::ids::ServiceId,
    pub node_id: crate::ids::NodeId,
    pub environment: Environment,
    pub health: crate::access::Health,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub dependencies: Vec<crate::ids::ServiceId>,
}

/// The resource-center payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCenter {
    pub counts: ResourceCounts,
    pub nodes: Vec<NodeSummary>,
    pub workspaces: Vec<WorkspaceSummary>,
    pub services: Vec<ServiceSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachability_matrix: Option<ReachabilityMatrix>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_exports: Vec<SharedResourceSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegated_public_web: Vec<crate::changes::DelegatedPublicWebGrant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_resources: Vec<crate::network::catalog::NetworkResource>,
    #[serde(default, skip_serializing_if = "DiscoveredResources::is_empty")]
    pub discovered: DiscoveredResources,
}

pub fn resource_center(inventory: &Inventory, now: f64) -> ResourceCenter {
    let graph = ResourceGraph::project(inventory, now).ok();
    resource_center_with_graph(inventory, Vec::new(), graph.as_ref(), now)
}

pub fn resource_center_with_graph(
    inventory: &Inventory,
    delegated_public_web: Vec<crate::changes::DelegatedPublicWebGrant>,
    graph: Option<&ResourceGraph>,
    now: f64,
) -> ResourceCenter {
    let topology = NetworkTopology::build(inventory, now).ok();
    let network_resources = crate::network::catalog::network_resources(
        inventory,
        &delegated_public_web,
        topology.as_ref(),
        now,
    );
    let mut resources = 0;
    let mut model_services = 0;
    let mut nodes = Vec::with_capacity(inventory.nodes.len());
    let has_v2 = !inventory.manifests.is_empty()
        || !inventory.network_observations.is_empty()
        || !inventory.network_exports.is_empty();

    let all_exports: Vec<SharedResourceSummary> = inventory
        .network_exports
        .iter()
        .filter(|exp| exp.belongs_to_home(&inventory.home.node_id))
        .map(|exp| {
            let (perm, _) = evaluate_export_permission(
                exp,
                &inventory.home.node_id,
                &inventory.home.node_id,
                None,
                None,
                &inventory.task_network_grants,
                now,
            );
            let provider_online = inventory
                .node(&exp.provider_node_id)
                .is_some_and(|n| n.is_reachable());
            SharedResourceSummary {
                export_id: exp.id.clone(),
                provider_node_id: exp.provider_node_id.clone(),
                target: exp.target.clone(),
                bridge_kind: exp.bridge_kind,
                authorized: provider_online
                    && perm.home_allowed
                    && perm.node_exported
                    && exp.resource_allowed,
            }
        })
        .collect();

    for node in &inventory.nodes {
        let mut rows = Vec::with_capacity(node.resources.len());
        for resource in &node.resources {
            resources += 1;
            if resource.kind == ResourceKind::ModelService {
                model_services += 1;
            }
            let usable = inventory.usable_capabilities(resource, now);
            rows.push(ResourceSummary {
                id: resource.id.clone(),
                kind: resource.kind,
                name: resource.name.clone(),
                health: resource.health,
                capabilities: usable
                    .iter()
                    .map(|capability| capability.to_string())
                    .collect(),
                root: resource
                    .workspace_root()
                    .map(|workspace| workspace.root.path.clone()),
                filesystem_id: resource
                    .workspace_root()
                    .map(|workspace| workspace.filesystem_id.clone()),
            });
        }
        let manifest = inventory.manifest(&node.id);
        let compute = manifest.and_then(|m| m.compute.clone());
        let storage = manifest
            .filter(|manifest| !manifest.is_expired(now))
            .and_then(|manifest| manifest.storage.as_ref())
            .and_then(|storage| {
                Some(StorageCapacitySummary {
                    disk_total_gib: storage.disk_total_gib?,
                    disk_free_gib: storage.disk_free_gib?,
                })
            });
        let runtimes = manifest
            .and_then(|m| m.runtime.as_ref())
            .map(|rt| {
                rt.toolchains
                    .iter()
                    .filter(|(_, fact)| fact.available)
                    .map(|(name, fact)| match &fact.version {
                        Some(v) => format!("{name} {v}"),
                        None => name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let reachability = topology
            .as_ref()
            .map(|t| t.cells_for_node(&node.id, now))
            .unwrap_or_default();
        let shared_resources: Vec<SharedResourceSummary> = all_exports
            .iter()
            .filter(|exp| exp.provider_node_id != node.id)
            .cloned()
            .collect();
        let discovery_state = manifest.map(|m| m.inventory.discovery_state);
        nodes.push(NodeSummary {
            id: node.id.clone(),
            name: node.name.clone(),
            online: node.is_reachable(),
            roles: node.roles.clone(),
            labels: node.labels.clone(),
            access: node.access.iter().map(|access| access.kind).collect(),
            resources: rows,
            compute,
            storage,
            runtimes,
            reachability,
            shared_resources,
            discovery_state,
        });
    }
    let workspaces = inventory
        .workspaces
        .iter()
        .map(|workspace| WorkspaceSummary {
            id: workspace.id.clone(),
            name: workspace.name.clone(),
            requirements: workspace.requirements.clone(),
            bindings: workspace
                .bindings
                .iter()
                .map(|binding| WorkspaceBindingSummary {
                    alias: binding.alias.clone(),
                    node_id: binding.node_id.clone(),
                    resource_id: binding.resource_id.clone(),
                    mode: binding.mode,
                    uri: crate::workspace::binding_uri(&workspace.id, binding),
                    primary: binding.primary,
                })
                .collect(),
        })
        .collect();
    let services = inventory
        .services
        .iter()
        .map(|service| ServiceSummary {
            id: service.id.clone(),
            node_id: service.node_id.clone(),
            environment: service.environment,
            health: service.health,
            revision: service.revision.clone(),
            dependencies: service.dependencies.clone(),
        })
        .collect();
    let reachability_matrix = if has_v2 {
        topology.as_ref().map(|t| t.matrix(inventory, now))
    } else {
        None
    };
    ResourceCenter {
        counts: ResourceCounts {
            nodes: inventory.nodes.len(),
            nodes_online: inventory
                .nodes
                .iter()
                .filter(|node| node.is_reachable())
                .count(),
            resources,
            model_services,
            workspaces: inventory.workspaces.len(),
            services: inventory.services.len(),
            network_exports: has_v2.then_some(all_exports.len()),
            graph_entities: has_v2.then(|| graph.as_ref().map(|g| g.entities.len()).unwrap_or(0)),
            graph_edges: has_v2.then(|| graph.as_ref().map(|g| g.edges.len()).unwrap_or(0)),
        },
        nodes,
        workspaces,
        services,
        reachability_matrix,
        network_exports: all_exports,
        delegated_public_web,
        network_resources,
        discovered: discovered_resources(inventory, now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fixture_inventory, now};

    #[test]
    fn the_resource_center_counts_reachability_and_resources() {
        let center = resource_center(&fixture_inventory(), now());
        assert_eq!(center.counts.nodes, 6);
        assert_eq!(center.counts.nodes_online, 6);
        assert_eq!(center.counts.model_services, 1);
        assert_eq!(center.counts.workspaces, 2);
        let backend = center
            .nodes
            .iter()
            .find(|node| node.id.as_str() == "backend-server")
            .unwrap();
        assert!(backend.access.contains(&AccessKind::Ssh));
        let backend_resource = backend
            .resources
            .iter()
            .find(|resource| resource.id.as_str() == "backend")
            .unwrap();
        assert!(!backend_resource
            .capabilities
            .contains(crate::capability::WORKSPACE_WRITE));
    }

    #[test]
    fn credentials_are_never_projected() {
        let center = resource_center(&fixture_inventory(), now());
        let encoded = serde_json::to_string(&center).unwrap();
        assert!(!encoded.contains("vault:model-server"));
        assert!(!encoded.contains("known_hosts"));
    }
}
