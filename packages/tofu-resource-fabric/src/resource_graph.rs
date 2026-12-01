//! Unified Resource Graph (`tofu.resource-graph/v1`).
//!
//! Ephemeral projection over existing owners: nodes, workspaces, storage,
//! compute, runtimes, models, services, interaction surfaces, network endpoints
//! and active task bindings. Never replaces NodeRegistry, ModelRouting or
//! TaskEngine, and never projects cross-Home transitive edges.

use crate::access::Health;
use crate::domain::{Inventory, ResourceKind};
use crate::error::Result;
use crate::ids::NodeId;
use crate::network::service_exports::evaluate_export_permission;
use crate::network::topology::NetworkTopology;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const RESOURCE_GRAPH_SCHEMA: &str = "tofu.resource-graph/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Node,
    Project,
    Workspace,
    Model,
    Service,
    NetworkEndpoint,
    Storage,
    Runtime,
    Compute,
    Interaction,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Hosts,
    Provides,
    Exports,
    Reaches,
    DependsOn,
    ExecutesOn,
    InfersOn,
    ReadsFrom,
    UsesNetwork,
    BackedBy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphEntity {
    pub id: String,
    pub kind: EntityKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    pub authorized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceGraph {
    pub schema: String,
    pub home_id: NodeId,
    pub generated_at: f64,
    pub entities: Vec<GraphEntity>,
    pub edges: Vec<GraphEdge>,
}

impl ResourceGraph {
    /// Project a unified Resource Graph from the normalized Inventory snapshot.
    pub fn project(inventory: &Inventory, now: f64) -> Result<Self> {
        let topology = NetworkTopology::build(inventory, now)?;
        let mut entity_map: BTreeMap<String, GraphEntity> = BTreeMap::new();
        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut seen_edges: BTreeSet<(String, String, EdgeKind, bool, Option<String>)> =
            BTreeSet::new();

        let mut push_edge = |edge: GraphEdge| {
            let key = (
                edge.from.clone(),
                edge.to.clone(),
                edge.kind,
                edge.authorized,
                edge.state.clone(),
            );
            if seen_edges.insert(key) {
                edges.push(edge);
            }
        };

        // 1. Nodes and their resources (workspace/storage, models, compute, services, browser).
        for node in &inventory.nodes {
            let node_entity_id = format!("node:{}", node.id);
            entity_map.insert(
                node_entity_id.clone(),
                GraphEntity {
                    id: node_entity_id.clone(),
                    kind: EntityKind::Node,
                    label: node.name.clone(),
                    node_id: Some(node.id.clone()),
                    health: Some(node.health()),
                    tags: node.labels.iter().cloned().collect(),
                },
            );

            for resource in &node.resources {
                let usable = inventory.usable_capabilities(resource, now);
                let authorized = !usable.is_empty();
                let (entity_id, kind, edge_kind) = match resource.kind {
                    ResourceKind::Workspace => (
                        format!("workspace_root:{}", resource.id),
                        EntityKind::Workspace,
                        EdgeKind::Hosts,
                    ),
                    ResourceKind::ModelService => (
                        format!("model:{}", resource.id),
                        EntityKind::Model,
                        EdgeKind::Exports,
                    ),
                    ResourceKind::Compute => (
                        format!("compute:{}", resource.id),
                        EntityKind::Compute,
                        EdgeKind::Provides,
                    ),
                    ResourceKind::Service => (
                        format!("service_res:{}", resource.id),
                        EntityKind::Service,
                        EdgeKind::Provides,
                    ),
                    ResourceKind::Browser | ResourceKind::Terminal => (
                        format!("interaction:{}", resource.id),
                        EntityKind::Interaction,
                        EdgeKind::Provides,
                    ),
                };
                entity_map
                    .entry(entity_id.clone())
                    .or_insert_with(|| GraphEntity {
                        id: entity_id.clone(),
                        kind,
                        label: resource.name.clone(),
                        node_id: Some(node.id.clone()),
                        health: Some(resource.health),
                        tags: usable.iter().map(|c| c.to_string()).collect(),
                    });
                push_edge(GraphEdge {
                    from: node_entity_id.clone(),
                    to: entity_id.clone(),
                    kind: edge_kind,
                    authorized,
                    state: Some(format!("{:?}", resource.health).to_lowercase()),
                    caveat: None,
                });

                // Shared storage identity (`filesystem_id`) links bindings sharing DolphinFS/NFS.
                if let Some(root) = &resource.workspace {
                    let storage_id = format!("storage:{}", root.filesystem_id);
                    entity_map
                        .entry(storage_id.clone())
                        .or_insert_with(|| GraphEntity {
                            id: storage_id.clone(),
                            kind: EntityKind::Storage,
                            label: root.filesystem_id.clone(),
                            node_id: None,
                            health: None,
                            tags: Vec::new(),
                        });
                    push_edge(GraphEdge {
                        from: entity_id.clone(),
                        to: storage_id,
                        kind: EdgeKind::BackedBy,
                        authorized,
                        state: None,
                        caveat: None,
                    });
                }
            }
        }

        // 2. Discovered manifests (compute/runtime/interaction/declared models).
        for manifest in &inventory.manifests {
            let node_entity_id = format!("node:{}", manifest.node.id);
            if !entity_map.contains_key(&node_entity_id) {
                continue;
            }
            let node_online = topology.is_node_online(&manifest.node.id);
            if let Some(rt) = &manifest.runtime {
                for (name, fact) in &rt.toolchains {
                    if !fact.available {
                        continue;
                    }
                    let rt_id = format!("runtime:{}:{}", manifest.node.id, name);
                    let label = match &fact.version {
                        Some(v) => format!("{name} {v}"),
                        None => name.clone(),
                    };
                    entity_map
                        .entry(rt_id.clone())
                        .or_insert_with(|| GraphEntity {
                            id: rt_id.clone(),
                            kind: EntityKind::Runtime,
                            label,
                            node_id: Some(manifest.node.id.clone()),
                            health: Some(if node_online {
                                Health::Healthy
                            } else {
                                Health::Offline
                            }),
                            tags: vec![name.clone()],
                        });
                    push_edge(GraphEdge {
                        from: node_entity_id.clone(),
                        to: rt_id,
                        kind: EdgeKind::Provides,
                        authorized: node_online,
                        state: None,
                        caveat: None,
                    });
                }
            }
            if let Some(compute) = &manifest.compute {
                for acc in &compute.accelerators {
                    let acc_id = format!("compute:{}:{}", manifest.node.id, acc.kind);
                    let label = acc
                        .model
                        .clone()
                        .unwrap_or_else(|| format!("{} x{}", acc.kind, acc.count));
                    entity_map
                        .entry(acc_id.clone())
                        .or_insert_with(|| GraphEntity {
                            id: acc_id.clone(),
                            kind: EntityKind::Compute,
                            label,
                            node_id: Some(manifest.node.id.clone()),
                            health: Some(if node_online {
                                Health::Healthy
                            } else {
                                Health::Offline
                            }),
                            tags: vec![acc.kind.clone()],
                        });
                    push_edge(GraphEdge {
                        from: node_entity_id.clone(),
                        to: acc_id,
                        kind: EdgeKind::Provides,
                        authorized: node_online,
                        state: None,
                        caveat: None,
                    });
                }
            }
        }

        // 3. Distributed workspaces (Project -> Workspace roots).
        for ws in &inventory.workspaces {
            let project_id = format!("project:{}", ws.id);
            entity_map
                .entry(project_id.clone())
                .or_insert_with(|| GraphEntity {
                    id: project_id.clone(),
                    kind: EntityKind::Project,
                    label: ws.name.clone(),
                    node_id: None,
                    health: None,
                    tags: Vec::new(),
                });
            for binding in &ws.bindings {
                let target = format!("workspace_root:{}", binding.resource_id);
                let authorized = inventory
                    .resource(&binding.resource_id)
                    .is_some_and(|(_, r)| !inventory.usable_capabilities(r, now).is_empty());
                push_edge(GraphEdge {
                    from: project_id.clone(),
                    to: target,
                    kind: EdgeKind::Hosts,
                    authorized,
                    state: Some(binding.alias.clone()),
                    caveat: None,
                });
            }
        }

        // 4. Services and their dependencies.
        for service in &inventory.services {
            let svc_id = format!("service:{}", service.id);
            entity_map
                .entry(svc_id.clone())
                .or_insert_with(|| GraphEntity {
                    id: svc_id.clone(),
                    kind: EntityKind::Service,
                    label: service.id.to_string(),
                    node_id: Some(service.node_id.clone()),
                    health: Some(service.health),
                    tags: vec![format!("{:?}", service.environment).to_lowercase()],
                });
            push_edge(GraphEdge {
                from: format!("node:{}", service.node_id),
                to: svc_id.clone(),
                kind: EdgeKind::Hosts,
                authorized: service.health.is_usable(),
                state: Some(format!("{:?}", service.health).to_lowercase()),
                caveat: None,
            });
            if let Some(ws_id) = &service.workspace_id {
                push_edge(GraphEdge {
                    from: format!("project:{ws_id}"),
                    to: svc_id.clone(),
                    kind: EdgeKind::DependsOn,
                    authorized: true,
                    state: None,
                    caveat: None,
                });
            }
            for dep in &service.dependencies {
                push_edge(GraphEdge {
                    from: svc_id.clone(),
                    to: format!("service:{dep}"),
                    kind: EdgeKind::DependsOn,
                    authorized: true,
                    state: None,
                    caveat: None,
                });
            }
        }

        // 5. Directed network reachability edges (Node -> NetworkEndpoint).
        for obs in topology.table().all() {
            let node_entity_id = format!("node:{}", obs.source_node_id);
            if !entity_map.contains_key(&node_entity_id) {
                continue;
            }
            let endpoint_id = format!("network:{}", obs.target);
            entity_map
                .entry(endpoint_id.clone())
                .or_insert_with(|| GraphEntity {
                    id: endpoint_id.clone(),
                    kind: EntityKind::NetworkEndpoint,
                    label: obs.target.clone(),
                    node_id: None,
                    health: None,
                    tags: vec![obs.protocol.clone()],
                });
            let online = topology.is_node_online(&obs.source_node_id);
            let effective_state = obs.effective_state(now, online);
            push_edge(GraphEdge {
                from: node_entity_id,
                to: endpoint_id,
                kind: EdgeKind::Reaches,
                authorized: effective_state.is_usable(),
                state: Some(effective_state.as_str().into()),
                caveat: obs.detail.clone(),
            });
        }

        // 6. Authorized single-hop network exports (strictly within this Home!).
        for export in &inventory.network_exports {
            if !export.belongs_to_home(&inventory.home.node_id) {
                continue;
            }
            let node_entity_id = format!("node:{}", export.provider_node_id);
            if !entity_map.contains_key(&node_entity_id) {
                continue;
            }
            let endpoint_id = format!("network:{}", export.target);
            entity_map
                .entry(endpoint_id.clone())
                .or_insert_with(|| GraphEntity {
                    id: endpoint_id.clone(),
                    kind: EntityKind::NetworkEndpoint,
                    label: export.target.clone(),
                    node_id: None,
                    health: None,
                    tags: vec![export.protocol.clone()],
                });
            let (perm, _) = evaluate_export_permission(
                export,
                &inventory.home.node_id,
                &inventory.home.node_id,
                None,
                None,
                &inventory.task_network_grants,
                now,
            );
            let provider_online = topology.is_node_online(&export.provider_node_id);
            push_edge(GraphEdge {
                from: node_entity_id,
                to: endpoint_id,
                kind: EdgeKind::Exports,
                authorized: provider_online
                    && perm.home_allowed
                    && perm.node_exported
                    && export.resource_allowed,
                state: Some(format!("{:?}", export.bridge_kind).to_lowercase()),
                caveat: None,
            });
        }

        // 7. Active task-scoped network grants.
        for grant in &inventory.task_network_grants {
            if !grant.is_active(now) {
                continue;
            }
            let task_entity_id = format!("task:{}", grant.task_id);
            entity_map
                .entry(task_entity_id.clone())
                .or_insert_with(|| GraphEntity {
                    id: task_entity_id.clone(),
                    kind: EntityKind::Task,
                    label: grant.task_id.clone(),
                    node_id: Some(grant.consumer_node_id.clone()),
                    health: None,
                    tags: Vec::new(),
                });
            push_edge(GraphEdge {
                from: task_entity_id,
                to: format!("network:{}", grant.target),
                kind: EdgeKind::UsesNetwork,
                authorized: true,
                state: Some(format!("via:{}", grant.provider_node_id)),
                caveat: None,
            });
        }

        Ok(Self {
            schema: RESOURCE_GRAPH_SCHEMA.into(),
            home_id: inventory.home.node_id.clone(),
            generated_at: now,
            entities: entity_map.into_values().collect(),
            edges,
        })
    }

    pub fn nodes_reaching(&self, target: &str) -> Vec<String> {
        let target_id = format!("network:{target}");
        self.edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Reaches && e.to == target_id && e.authorized)
            .map(|e| e.from.clone())
            .collect()
    }
}
