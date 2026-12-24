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
                        authorized: false,
                        state: None,
                        caveat: None,
                    });
                }
            }
            if let Some(inter) = &manifest.interaction {
                if let Some(skydive) = &inter.skydive {
                    if skydive.supported {
                        let sid = format!("interaction:skydive:{}", manifest.node.id);
                        let mut tags = vec!["skydive".to_owned()];
                        for t in &skydive.transports {
                            tags.push(format!("transport:{t}"));
                        }
                        if skydive.burst {
                            tags.push("burst".into());
                        }
                        if skydive.stream {
                            tags.push("stream".into());
                        }
                        if skydive.ax_tree {
                            tags.push("ax_tree".into());
                        }
                        if skydive.esc_abort {
                            tags.push("esc_abort".into());
                        }
                        entity_map
                            .entry(sid.clone())
                            .or_insert_with(|| GraphEntity {
                                id: sid.clone(),
                                kind: EntityKind::Interaction,
                                label: format!("Skydive GUI ({})", manifest.node.id),
                                node_id: Some(manifest.node.id.clone()),
                                health: Some(if node_online {
                                    Health::Healthy
                                } else {
                                    Health::Offline
                                }),
                                tags,
                            });
                        push_edge(GraphEdge {
                            from: node_entity_id.clone(),
                            to: sid,
                            kind: EdgeKind::Provides,
                            authorized: false,
                            state: None,
                            caveat: None,
                        });
                    }
                }
                if inter.browser || inter.browser_cdp {
                    let bid = format!("interaction:browser:{}", manifest.node.id);
                    let mut tags = vec!["browser".to_owned()];
                    if inter.browser_cdp {
                        tags.push("browser_cdp".into());
                    }
                    entity_map
                        .entry(bid.clone())
                        .or_insert_with(|| GraphEntity {
                            id: bid.clone(),
                            kind: EntityKind::Interaction,
                            label: format!("Browser CDP ({})", manifest.node.id),
                            node_id: Some(manifest.node.id.clone()),
                            health: Some(if node_online {
                                Health::Healthy
                            } else {
                                Health::Offline
                            }),
                            tags,
                        });
                    push_edge(GraphEdge {
                        from: node_entity_id.clone(),
                        to: bid,
                        kind: EdgeKind::Provides,
                        authorized: false,
                        state: None,
                        caveat: None,
                    });
                }
            }
            if let Some(compute) = &manifest.compute {
                let mut kind_counts: BTreeMap<&str, usize> = BTreeMap::new();
                for acc in &compute.accelerators {
                    *kind_counts.entry(acc.kind.as_str()).or_insert(0) += 1;
                }
                let mut kind_seen: BTreeMap<&str, usize> = BTreeMap::new();
                for acc in &compute.accelerators {
                    let ordinal = *kind_seen.entry(acc.kind.as_str()).or_insert(0);
                    *kind_seen.entry(acc.kind.as_str()).or_insert(0) += 1;
                    let acc_id = if kind_counts.get(acc.kind.as_str()).copied().unwrap_or(0) > 1 {
                        format!("compute:{}:{}:{}", manifest.node.id, acc.kind, ordinal)
                    } else {
                        format!("compute:{}:{}", manifest.node.id, acc.kind)
                    };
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
                        authorized: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AccessKind;
    use crate::discovery::{
        AcceleratorFact, ComputeFacts, DiscoverySource, DiscoveryState, InventoryMeta,
        ManifestNodeKind, NodeIdentityFacts, NodeManifest, RuntimeFacts, ToolchainFact,
    };
    use crate::fixtures::{fixture_inventory, now};
    use crate::ids::{GrantId, ServiceId};
    use crate::network::reachability::{EvidenceSource, NetworkObservation, ReachabilityState};
    use crate::network::service_exports::{
        BridgeKind, DataPolicy, NetworkServiceExport, TaskNetworkGrant,
    };
    use crate::service::{Environment, ServiceEntry};

    #[test]
    fn resource_graph_projects_storage_runtimes_services_network_and_blocks_cross_home_exports() {
        let mut inv = fixture_inventory();
        let home = NodeId::parse("home").unwrap();
        let backend = NodeId::parse("backend-server").unwrap();

        inv.manifests.push(NodeManifest {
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
            compute: Some(ComputeFacts {
                cpu_cores: Some(16),
                memory_gib: Some(64.0),
                accelerators: vec![AcceleratorFact {
                    kind: "cuda".into(),
                    model: Some("RTX 4090".into()),
                    count: 1,
                    memory_gib_per_device: Some(24.0),
                }],
            }),
            storage: None,
            runtime: Some(RuntimeFacts {
                toolchains: BTreeMap::from([
                    (
                        "rust".into(),
                        ToolchainFact {
                            available: true,
                            version: Some("1.85".into()),
                        },
                    ),
                    (
                        "unavailable_tool".into(),
                        ToolchainFact {
                            available: false,
                            version: None,
                        },
                    ),
                ]),
                shells: vec!["sh".into()],
            }),
            network: None,
            models: Vec::new(),
            services: Vec::new(),
            interaction: None,
            dynamic_state: None,
            capabilities: BTreeSet::new(),
            policy: None,
        });

        inv.services.push(ServiceEntry {
            id: ServiceId::parse("api-svc").unwrap(),
            node_id: backend.clone(),
            workspace_id: inv.workspaces.first().map(|w| w.id.clone()),
            revision: None,
            endpoint_ref: Some("http://api.internal".into()),
            protocol: "http".into(),
            environment: Environment::Production,
            health: Health::Healthy,
            dependencies: vec![ServiceId::parse("db-svc").unwrap()],
        });

        inv.network_observations.push(NetworkObservation {
            source_node_id: backend.clone(),
            target: "https://crates.io".into(),
            access_kind: AccessKind::Native,
            protocol: "https".into(),
            state: ReachabilityState::Reachable,
            evidence_source: EvidenceSource::RealRequest,
            observed_at: now(),
            ttl_seconds: 300.0,
            revision: 1,
            http_status: Some(200),
            latency_ms: Some(15.0),
            detail: None,
        });

        // Own-home export is projected; foreign-home export is NEVER projected.
        inv.network_exports.push(NetworkServiceExport {
            id: "own-exp".into(),
            provider_node_id: backend.clone(),
            owner_home_id: Some(home.clone()),
            bridge_kind: BridgeKind::ServiceRelay,
            target: "https://own.example.com".into(),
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
        inv.network_exports.push(NetworkServiceExport {
            id: "foreign-exp".into(),
            provider_node_id: backend.clone(),
            owner_home_id: Some(NodeId::parse("other-home").unwrap()),
            bridge_kind: BridgeKind::ServiceRelay,
            target: "https://foreign.example.com".into(),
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

        // Active task grant projects a Task -> NetworkEndpoint UsesNetwork edge; settled grant is skipped.
        inv.task_network_grants.push(TaskNetworkGrant {
            id: GrantId::parse("tg-active").unwrap(),
            task_id: "task-1".into(),
            export_id: "own-exp".into(),
            consumer_node_id: home.clone(),
            provider_node_id: backend.clone(),
            target: "https://own.example.com".into(),
            bridge_kind: BridgeKind::ServiceRelay,
            granted_at: now(),
            expires_at: Some(now() + 60.0),
            revoked: false,
            settled: false,
            settled_reason: None,
            data_policy: DataPolicy::default(),
        });
        inv.task_network_grants.push(TaskNetworkGrant {
            id: GrantId::parse("tg-settled").unwrap(),
            task_id: "task-old".into(),
            export_id: "own-exp".into(),
            consumer_node_id: home,
            provider_node_id: backend,
            target: "https://own.example.com".into(),
            bridge_kind: BridgeKind::ServiceRelay,
            granted_at: now(),
            expires_at: Some(now() + 60.0),
            revoked: true,
            settled: true,
            settled_reason: Some("completed".into()),
            data_policy: DataPolicy::default(),
        });

        let graph = ResourceGraph::project(&inv, now()).unwrap();
        assert_eq!(graph.schema, RESOURCE_GRAPH_SCHEMA);

        // Shared storage fs-backend links both backend and shared workspaces via BackedBy.
        let backed_by_backend_fs: Vec<_> = graph
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::BackedBy && e.to == "storage:fs-backend")
            .collect();
        assert_eq!(backed_by_backend_fs.len(), 2);

        // Available runtime & accelerator projected; unavailable_tool omitted.
        assert!(graph
            .entities
            .iter()
            .any(|e| e.id == "runtime:backend-server:rust" && e.kind == EntityKind::Runtime));
        assert!(!graph
            .entities
            .iter()
            .any(|e| e.id == "runtime:backend-server:unavailable_tool"));
        assert!(graph
            .entities
            .iter()
            .any(|e| e.id == "compute:backend-server:cuda" && e.label == "RTX 4090"));

        // Service dependency edge projected.
        assert!(graph.edges.iter().any(|e| {
            e.from == "service:api-svc" && e.to == "service:db-svc" && e.kind == EdgeKind::DependsOn
        }));

        // Reaches query returns authorized reaching nodes.
        assert_eq!(
            graph.nodes_reaching("https://crates.io"),
            vec!["node:backend-server".to_string()]
        );

        // Own-home export projected, foreign-home export strictly omitted.
        assert!(graph
            .entities
            .iter()
            .any(|e| e.id == "network:https://own.example.com"));
        assert!(!graph
            .entities
            .iter()
            .any(|e| e.id == "network:https://foreign.example.com"));

        // Active task grant projected, settled task grant omitted.
        assert!(graph.entities.iter().any(|e| e.id == "task:task-1"));
        assert!(!graph.entities.iter().any(|e| e.id == "task:task-old"));
    }

    #[test]
    fn resource_graph_projects_skydive_and_browser_cdp_interaction_surfaces() {
        use crate::discovery::{DisplayFact, InteractionFacts, SkydiveFacts};

        let mut inv = fixture_inventory();
        let home = NodeId::parse("home").unwrap();
        let backend = NodeId::parse("backend-server").unwrap();

        inv.manifests.push(NodeManifest {
            schema: "tofu.node-manifest/v1".into(),
            protocol: None,
            node: NodeIdentityFacts {
                id: backend.clone(),
                name: "Skydive Node".into(),
                kind: ManifestNodeKind::Computer,
                platform: "linux".into(),
                architecture: "x86_64".into(),
                boot_id: None,
                home_id: Some(home),
            },
            inventory: InventoryMeta {
                generation: 2,
                discovery_state: DiscoveryState::Complete,
                discovery_source: DiscoverySource::Native,
                collected_at: now(),
                ttl_seconds: 300.0,
            },
            compute: None,
            storage: None,
            runtime: None,
            network: None,
            models: Vec::new(),
            services: Vec::new(),
            interaction: Some(InteractionFacts {
                browser: true,
                browser_cdp: true,
                desktop: true,
                terminal: true,
                gui: true,
                skydive: Some(SkydiveFacts {
                    supported: true,
                    protocol_version: Some(2),
                    transports: vec!["ws".into(), "http_poll".into()],
                    burst: true,
                    stream: true,
                    ax_tree: true,
                    overlay: true,
                    esc_abort: true,
                }),
                displays: vec![DisplayFact {
                    id: "primary".into(),
                    width: 1920,
                    height: 1080,
                    scale_factor: Some(1.0),
                    primary: Some(true),
                }],
            }),
            dynamic_state: None,
            capabilities: BTreeSet::from([
                crate::capability::Capability::parse("interaction.gui").unwrap(),
                crate::capability::Capability::parse("interaction.skydive").unwrap(),
                crate::capability::Capability::parse("browser.control").unwrap(),
            ]),
            policy: None,
        });

        let graph = ResourceGraph::project(&inv, now()).unwrap();
        let skydive = graph
            .entities
            .iter()
            .find(|e| e.id == "interaction:skydive:backend-server")
            .expect("expected projected skydive interaction surface");
        assert!(skydive.tags.contains(&"skydive".to_string()));
        assert!(skydive.tags.contains(&"burst".to_string()));
        assert!(skydive.tags.contains(&"stream".to_string()));
        assert!(skydive.tags.contains(&"ax_tree".to_string()));
        assert!(skydive.tags.contains(&"esc_abort".to_string()));

        let browser = graph
            .entities
            .iter()
            .find(|e| e.id == "interaction:browser:backend-server")
            .expect("expected projected remote browser CDP surface");
        assert!(browser.tags.contains(&"browser".to_string()));
        assert!(browser.tags.contains(&"browser_cdp".to_string()));
    }

    #[test]
    fn resource_graph_disambiguates_heterogeneous_same_kind_accelerators() {
        let mut inv = fixture_inventory();
        let home = NodeId::parse("home").unwrap();
        let backend = NodeId::parse("backend-server").unwrap();
        inv.manifests.push(NodeManifest {
            schema: "tofu.node-manifest/v1".into(),
            protocol: None,
            node: NodeIdentityFacts {
                id: backend.clone(),
                name: "Multi GPU".into(),
                kind: ManifestNodeKind::Server,
                platform: "linux".into(),
                architecture: "x86_64".into(),
                boot_id: None,
                home_id: Some(home),
            },
            inventory: InventoryMeta {
                generation: 1,
                discovery_state: DiscoveryState::Complete,
                discovery_source: DiscoverySource::Native,
                collected_at: now(),
                ttl_seconds: 300.0,
            },
            compute: Some(ComputeFacts {
                cpu_cores: Some(64),
                memory_gib: Some(256.0),
                accelerators: vec![
                    AcceleratorFact {
                        kind: "gpu".into(),
                        model: Some("NVIDIA A100".into()),
                        count: 2,
                        memory_gib_per_device: Some(80.0),
                    },
                    AcceleratorFact {
                        kind: "gpu".into(),
                        model: Some("NVIDIA L4".into()),
                        count: 1,
                        memory_gib_per_device: Some(24.0),
                    },
                ],
            }),
            storage: None,
            runtime: None,
            network: None,
            models: Vec::new(),
            services: Vec::new(),
            interaction: None,
            dynamic_state: None,
            capabilities: BTreeSet::new(),
            policy: None,
        });

        let graph = ResourceGraph::project(&inv, now()).unwrap();
        assert!(graph
            .entities
            .iter()
            .any(|e| e.id == "compute:backend-server:gpu:0" && e.label == "NVIDIA A100"));
        assert!(graph
            .entities
            .iter()
            .any(|e| e.id == "compute:backend-server:gpu:1" && e.label == "NVIDIA L4"));
    }
}
