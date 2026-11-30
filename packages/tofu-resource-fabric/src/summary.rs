//! Compact resource-center projection for the UI and the Agent summary.
//!
//! This carries counts and locations only. It never includes credentials,
//! grants' secret material (there is none) or file contents. The devices page
//! renders it when the Home serves a fabric projection; an older Home serves
//! nothing and the page reports the source as absent.

use crate::access::AccessKind;
use crate::domain::{Inventory, NodeRole, ResourceKind};
use crate::service::Environment;
use crate::workspace::WorkspaceMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCounts {
    pub nodes: usize,
    pub nodes_online: usize,
    pub resources: usize,
    pub model_services: usize,
    pub workspaces: usize,
    pub services: usize,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSummary {
    pub id: crate::ids::NodeId,
    pub name: String,
    pub online: bool,
    pub roles: BTreeSet<NodeRole>,
    pub labels: BTreeSet<String>,
    pub access: Vec<AccessKind>,
    pub resources: Vec<ResourceSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSummary {
    pub id: crate::ids::WorkspaceId,
    pub name: String,
    pub bindings: Vec<WorkspaceBindingSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBindingSummary {
    pub alias: String,
    pub node_id: crate::ids::NodeId,
    pub resource_id: crate::ids::ResourceId,
    pub mode: WorkspaceMode,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCenter {
    pub counts: ResourceCounts,
    pub nodes: Vec<NodeSummary>,
    pub workspaces: Vec<WorkspaceSummary>,
    pub services: Vec<ServiceSummary>,
}

pub fn resource_center(inventory: &Inventory, now: f64) -> ResourceCenter {
    let mut resources = 0;
    let mut model_services = 0;
    let mut nodes = Vec::with_capacity(inventory.nodes.len());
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
        nodes.push(NodeSummary {
            id: node.id.clone(),
            name: node.name.clone(),
            online: node.is_reachable(),
            roles: node.roles.clone(),
            labels: node.labels.clone(),
            access: node.access.iter().map(|access| access.kind).collect(),
            resources: rows,
        });
    }
    let workspaces = inventory
        .workspaces
        .iter()
        .map(|workspace| WorkspaceSummary {
            id: workspace.id.clone(),
            name: workspace.name.clone(),
            bindings: workspace
                .bindings
                .iter()
                .map(|binding| WorkspaceBindingSummary {
                    alias: binding.alias.clone(),
                    node_id: binding.node_id.clone(),
                    resource_id: binding.resource_id.clone(),
                    mode: binding.mode,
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
        },
        nodes,
        workspaces,
        services,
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
