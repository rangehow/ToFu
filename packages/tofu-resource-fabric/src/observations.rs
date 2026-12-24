//! Owner-facing observations from the Resource Fabric inventory. This view
//! selects evidence without opening a route or granting access.

use crate::{
    changes::select_paired_node,
    discovery::{ComputeFacts, DiscoverySource, DiscoveryState, ToolchainFact},
    domain::{Inventory, Node},
    error::{codes, FabricError, Result},
    network::{
        http_service::{self, HttpService},
        public_page::{public_web_shares, PublicPage, PublicWebScope},
        reachability::{EvidenceSource, NetworkObservation, ReachabilityState},
        tcp_service::TcpService,
        NetworkTopology,
    },
    workspace::{logical_workspace_uri, WorkspaceSelector},
    NodeId, ServiceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    Compute,
    Storage,
    Runtime,
    Network,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dimensions: BTreeSet<Dimension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_target: Option<String>,
}

pub fn schema() -> Value {
    json!({
        "type":"object","additionalProperties":false,
        "description":"Read Home and paired-node resource observations. Reports freshness and liveness without probing remote nodes or using their resources.",
        "properties":{
            "node":{"type":"string","description":"Exact registered node ID or unambiguous name. Omit to list all nodes."},
            "workspace":{"type":"string","description":"Registered workspace name, ID, or binding address. Inspect its current binding node instead of selecting a node directly."},
            "dimensions":{"type":"array","items":{"type":"string","enum":["compute","storage","runtime","network"]},"description":"Return the requested kinds of evidence. Omit for all four."},
            "network_target":{"type":"string","description":"Optional public HTTP(S) URL or tofu://service address. Includes exact matching network reports where recorded. Does not check permission to use a route."}
        }
    })
}

pub struct ObservationSelection<'a> {
    nodes: Vec<&'a Node>,
    workspace_address: Option<String>,
    dimensions: BTreeSet<Dimension>,
    network_target: Option<NetworkTarget>,
}

impl ObservationRequest {
    pub fn for_node(node: String) -> Self {
        Self {
            node: Some(node),
            ..Self::default()
        }
    }

    pub fn for_workspace(workspace: String) -> Self {
        Self {
            workspace: Some(workspace),
            ..Self::default()
        }
    }

    pub fn select(self, inventory: &Inventory) -> Result<ObservationSelection<'_>> {
        if self.node.is_some() && self.workspace.is_some() {
            return Err(FabricError::invalid("Choose a node or a workspace."));
        }
        let (nodes, workspace_address) = if let Some(reference) = self.workspace {
            let (id, alias, relative) =
                WorkspaceSelector::resolve_reference(&reference, None, &inventory.workspaces)?;
            let node = inventory
                .workspace(&id)
                .and_then(|workspace| workspace.binding_for_alias(&alias))
                .and_then(|binding| inventory.node(&binding.node_id))
                .ok_or_else(|| {
                    FabricError::new(
                        codes::UNKNOWN_NODE,
                        "The workspace binding node is unavailable.",
                    )
                })?;
            (
                vec![node],
                Some(logical_workspace_uri(&id, &alias, &relative)),
            )
        } else if let Some(reference) = self.node {
            let (id, _) = select_paired_node(
                &reference,
                inventory
                    .nodes
                    .iter()
                    .map(|node| (node.id.as_str(), node.name.as_str())),
            )
            .map_err(|error| {
                if error.code == codes::UNKNOWN_NODE {
                    FabricError::new(codes::UNKNOWN_NODE, "Choose a registered node.")
                } else {
                    error
                }
            })?;
            (
                inventory
                    .nodes
                    .iter()
                    .filter(|node| node.id.as_str() == id)
                    .collect(),
                None,
            )
        } else {
            (inventory.nodes.iter().collect(), None)
        };
        let network_target = self
            .network_target
            .as_deref()
            .map(NetworkTarget::parse)
            .transpose()?;
        if network_target.is_some()
            && !self.dimensions.is_empty()
            && !self.dimensions.contains(&Dimension::Network)
        {
            return Err(FabricError::invalid(
                "Include the network dimension to inspect a network target.",
            ));
        }
        Ok(ObservationSelection {
            nodes,
            workspace_address,
            dimensions: self.dimensions,
            network_target,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageScope {
    NodeReport,
    HomeDataVolume,
}

#[derive(Serialize)]
pub struct StorageObservation {
    pub scope: StorageScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_total_gib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_free_gib: Option<f64>,
}

pub struct LocalObservation {
    pub observed_at: f64,
    pub compute: Option<ComputeFacts>,
    pub memory_source: Option<&'static str>,
    pub storage: Option<StorageObservation>,
    pub runtimes: Option<BTreeMap<String, ToolchainFact>>,
}

#[derive(Serialize)]
struct ObservationSource {
    source: DiscoverySource,
    observed_at: f64,
    stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_state: Option<DiscoveryState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_source: Option<&'static str>,
}

#[derive(Serialize)]
struct ObservedNode<'a> {
    node_id: &'a NodeId,
    name: &'a str,
    online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<ObservationSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compute: Option<ComputeFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<StorageObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtimes: Option<BTreeMap<String, ToolchainFact>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<ObservedNetwork>,
}

impl ObservationSelection<'_> {
    pub fn includes_node(&self, node: &NodeId) -> bool {
        self.nodes.iter().any(|candidate| &candidate.id == node)
    }

    pub fn wants(&self, dimension: Dimension) -> bool {
        self.dimensions.is_empty() || self.dimensions.contains(&dimension)
    }

    pub fn project(
        &self,
        inventory: &Inventory,
        now: f64,
        mut local: Option<LocalObservation>,
    ) -> Result<Value> {
        let topology = self
            .wants(Dimension::Network)
            .then(|| NetworkTopology::build(inventory, now))
            .transpose()?;
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .map(|node| {
                let manifest = inventory.manifest(&node.id);
                let (report, compute, storage, runtimes) = if node.id == inventory.home.node_id {
                    match local.take() {
                        Some(observed) => (
                            Some(ObservationSource {
                                source: DiscoverySource::Local,
                                observed_at: observed.observed_at,
                                stale: false,
                                discovery_state: None,
                                memory_source: observed.memory_source,
                            }),
                            observed.compute,
                            observed.storage,
                            observed.runtimes,
                        ),
                        None => (None, None, None, None),
                    }
                } else {
                    let report = manifest.map(|manifest| ObservationSource {
                        source: manifest.inventory.discovery_source,
                        observed_at: manifest.inventory.collected_at,
                        stale: manifest.is_expired(now),
                        discovery_state: Some(manifest.inventory.discovery_state),
                        memory_source: None,
                    });
                    let compute = manifest
                        .filter(|_| self.wants(Dimension::Compute))
                        .and_then(|manifest| manifest.compute.clone());
                    let storage = manifest
                        .filter(|_| self.wants(Dimension::Storage))
                        .and_then(|manifest| manifest.storage.as_ref())
                        .filter(|storage| {
                            storage.disk_free_gib.is_some() || storage.disk_total_gib.is_some()
                        })
                        .map(|storage| StorageObservation {
                            scope: StorageScope::NodeReport,
                            disk_total_gib: storage.disk_total_gib,
                            disk_free_gib: storage.disk_free_gib,
                        });
                    let runtimes = manifest
                        .filter(|_| self.wants(Dimension::Runtime))
                        .and_then(|manifest| manifest.runtime.as_ref())
                        .map(|runtime| runtime.toolchains.clone());
                    (report, compute, storage, runtimes)
                };
                let network = topology.as_ref().map(|topology| {
                    self.observe_network(topology, &node.id, node.is_reachable(), now)
                });
                ObservedNode {
                    node_id: &node.id,
                    name: &node.name,
                    online: node.is_reachable(),
                    report,
                    compute,
                    storage,
                    runtimes,
                    network,
                }
            })
            .collect();
        let mut result = json!({"evidence":"resource_observations","nodes":nodes});
        if let Some(address) = &self.workspace_address {
            result["workspace"] = json!(address);
        }
        if let Some(target) = &self.network_target {
            result["network_target"] = json!(target.address());
        }
        Ok(result)
    }

    fn observe_network(
        &self,
        topology: &NetworkTopology,
        node: &NodeId,
        online: bool,
        now: f64,
    ) -> ObservedNetwork {
        let mut states = BTreeMap::new();
        let mut matching = Vec::new();
        for observation in topology.table().observations_for_node(node) {
            let state = observation.effective_state(now, online);
            if let Some(target) = &self.network_target {
                let Some(scope) = target.match_scope(observation) else {
                    continue;
                };
                matching.push(NetworkMatch {
                    scope,
                    state,
                    evidence_source: observation.evidence_source,
                    observed_at: observation.observed_at,
                    latency_ms: observation.latency_ms,
                });
            } else {
                *states.entry(state).or_insert(0) += 1;
            }
        }
        ObservedNetwork { states, matching }
    }
}

enum NetworkTarget {
    Public(PublicPage),
    Named(ServiceId),
}

impl NetworkTarget {
    fn parse(value: &str) -> Result<Self> {
        http_service::parse_address(value).map(Self::Named)
            .or_else(|| PublicPage::parse(value).map(Self::Public))
            .ok_or_else(|| FabricError::invalid("Use a public HTTP(S) URL or a tofu://service address for network observations."))
    }

    fn address(&self) -> String {
        match self {
            Self::Public(page) => page.target().to_owned(),
            Self::Named(id) => http_service::address(id),
        }
    }

    fn match_scope(&self, observation: &NetworkObservation) -> Option<&'static str> {
        match self {
            Self::Public(page) => public_web_shares(page)
                .find(|share| {
                    share.target() == observation.target
                        && share.page().protocol() == observation.protocol
                })
                .map(|share| match share.scope() {
                    PublicWebScope::Page => "page",
                    PublicWebScope::Site => "site",
                }),
            Self::Named(id) if observation.protocol == "tcp" => {
                TcpService::from_target(&observation.target)
                    .filter(|service| service.id() == id)
                    .map(|_| "tcp")
            }
            Self::Named(id) => HttpService::from_target(&observation.target)
                .filter(|service| service.id() == id && service.protocol() == observation.protocol)
                .map(|_| "http"),
        }
    }
}

#[derive(Serialize)]
struct ObservedNetwork {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    states: BTreeMap<ReachabilityState, usize>,
    matching: Vec<NetworkMatch>,
}

#[derive(Serialize)]
struct NetworkMatch {
    scope: &'static str,
    state: ReachabilityState,
    evidence_source: EvidenceSource,
    observed_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inventory::NativeNodeProjection, registered};

    #[test]
    fn projects_freshness_scoped_dimensions_and_logical_network_targets() {
        let node = NativeNodeProjection {
            node_id: NodeId::parse("build").unwrap(),
            name: "Build node".into(),
            online: true,
            labels: Default::default(),
            roots: Vec::new(),
            model_services: Vec::new(),
            compute: Vec::new(),
            tiers: Default::default(),
            read_write: false,
        };
        let manifest = serde_json::from_value(json!({
            "schema":"tofu.node-manifest/v1",
            "node":{"id":"build","name":"Build node","kind":"server","platform":"linux","architecture":"x86_64"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":8,"ttl_seconds":10},
            "compute":{"cpu_cores":8,"accelerators":[{"kind":"gpu","model":"Fixture GPU","count":2}]},
            "storage":{"disk_total_gib":200,"disk_free_gib":70,"roots":[
                {"id":"private-root","path":"/private/reports","access":"read_only","filesystem_id":"disk"}
            ]},
            "runtime":{"toolchains":{"cargo":{"available":true,"version":"1.89.0"}}}
        })).unwrap();
        let mut inventory =
            registered::project(&serde_json::Map::new(), vec![node], vec![manifest], 20.0).unwrap();
        inventory.network_observations = [
            ("tcp-service:reports:tcp://private.test:1234", "tcp", "reachable", 18),
            ("https://example.test/page", "https", "degraded", 19),
            ("public-site:https://example.test/", "https", "reachable", 7),
        ].into_iter().map(|(target, protocol, state, time)| serde_json::from_value(json!({
            "source_node_id":"build","target":target,"access_kind":"native","protocol":protocol,
            "state":state,"evidence_source":"probe","observed_at":time,"ttl_seconds":10,"detail":"internal probe detail",
        })).unwrap()).collect();

        let inspect = |input| {
            serde_json::from_value::<ObservationRequest>(input)
                .unwrap()
                .select(&inventory)
                .unwrap()
                .project(&inventory, 20.0, None)
                .unwrap()
        };
        let selected = inspect(json!({
            "node":"Build Node","dimensions":["compute","network"],"network_target":"tofu://service/reports",
        }));
        let row = &selected["nodes"][0];
        assert_eq!(row["node_id"], "build");
        assert_eq!(row["online"], true);
        assert_eq!(row["report"]["stale"], true);
        assert_eq!(row["report"]["observed_at"], 8.0);
        assert_eq!(row["compute"]["accelerators"][0]["count"], 2);
        assert!(row.get("storage").is_none() && row.get("runtimes").is_none());
        assert_eq!(
            row["network"]["matching"],
            json!([
                {"scope":"tcp","state":"reachable","evidence_source":"probe","observed_at":18.0}
            ])
        );
        assert!(!selected.to_string().contains("private.test"));
        assert!(!selected.to_string().contains("internal probe detail"));

        let page = inspect(json!({"node":"build","network_target":"https://example.test/page"}));
        let row = &page["nodes"][0];
        let matching = row["network"]["matching"].as_array().unwrap();
        assert_eq!(matching.len(), 2);
        assert!(matching
            .iter()
            .any(|item| item["scope"] == "page" && item["state"] == "degraded"));
        assert!(matching
            .iter()
            .any(|item| item["scope"] == "site" && item["state"] == "stale"));
        assert_eq!(row["storage"]["disk_free_gib"], 70.0);
        assert_eq!(row["runtimes"]["cargo"]["version"], "1.89.0");
        assert!(!page.to_string().contains("/private/reports"));
    }
}
