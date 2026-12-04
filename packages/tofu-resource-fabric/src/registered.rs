//! Durable administrator-defined resource registrations, shared by the
//! HTTP projection and conversation tools.
use crate::{inventory, Inventory, NodeId, NodeManifest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const CONFIG_NAMESPACE: &str = "resource_fabric_config";
pub const SSH_OBSERVATION_NAMESPACE: &str = "resource_fabric.ssh_observation.v1";
pub const OBSERVATION_PAGE_SIZE: usize = 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshObservation {
    registration: String,
    pub manifest: NodeManifest,
}

impl SshObservation {
    pub fn new(host: &inventory::SshHostProjection, manifest: NodeManifest) -> Self {
        Self {
            registration: ssh_registration(host),
            manifest,
        }
    }

    pub fn key(owner: i64, node: &NodeId) -> String {
        format!("{owner}:{node}")
    }

    pub fn page_query(owner: i64, after_key: &str) -> Map<String, Value> {
        json!({
            "namespace": SSH_OBSERVATION_NAMESPACE,
            "user_id": owner,
            "prefix": format!("{owner}:"),
            "after_key": after_key,
            "limit": OBSERVATION_PAGE_SIZE,
        })
        .as_object()
        .expect("SSH observation query")
        .clone()
    }

    pub fn decode_row(owner: i64, row: &Value) -> Result<Self, String> {
        let record: Self = serde_json::from_value(row["value"].clone())
            .map_err(|_| "A registered SSH observation could not be read.")?;
        if row["key"] != Self::key(owner, &record.manifest.node.id) {
            return Err("A registered SSH observation does not match its owner and node.".into());
        }
        Ok(record)
    }
}

fn ssh_registration(host: &inventory::SshHostProjection) -> String {
    let facts = json!([host.node_id, host.ssh, host.roots]);
    format!("{:x}", Sha256::digest(facts.to_string()))
}

pub fn config_list<T: serde::de::DeserializeOwned>(
    config: &Map<String, Value>,
    key: &str,
) -> Result<Vec<T>, String> {
    serde_json::from_value(config.get(key).cloned().unwrap_or_else(|| json!([])))
        .map_err(|_| format!("Invalid resource configuration field {key}"))
}

/// Add the Home's registered resources and observations to the live node projection.
pub fn project(
    config: &Map<String, Value>,
    native_nodes: Vec<inventory::NativeNodeProjection>,
    native_manifests: Vec<NodeManifest>,
    now: f64,
) -> Result<Inventory, String> {
    project_with_ssh_observations(config, native_nodes, native_manifests, Vec::new(), now)
}

pub fn project_with_ssh_observations(
    config: &Map<String, Value>,
    native_nodes: Vec<inventory::NativeNodeProjection>,
    native_manifests: Vec<NodeManifest>,
    ssh_observations: Vec<SshObservation>,
    now: f64,
) -> Result<Inventory, String> {
    let mut manifests: Vec<NodeManifest> = config_list(config, "ssh_manifests")?;
    let mut ssh_hosts: Vec<inventory::SshHostProjection> = config_list(config, "ssh_hosts")?;
    let mut fresh = std::collections::BTreeMap::new();
    for observation in ssh_observations {
        fresh.insert(observation.manifest.node.id.clone(), observation);
    }
    manifests.retain(|manifest| !fresh.contains_key(&manifest.node.id));
    for host in &mut ssh_hosts {
        if let Some(observation) = fresh.remove(&host.node_id) {
            if observation.registration == ssh_registration(host) {
                manifests.push(observation.manifest);
            }
        }
        host.online = manifests
            .iter()
            .any(|manifest| manifest.node.id == host.node_id && !manifest.is_expired(now));
    }
    manifests.extend(native_manifests);
    let network_observations = manifests
        .iter()
        .filter(|manifest| !manifest.is_expired(now))
        .filter_map(|manifest| manifest.network.as_ref())
        .flat_map(|network| network.reachability.iter().cloned())
        .collect();
    let projection = inventory::InventoryProjection {
        home: inventory::HomeProjection {
            node_id: NodeId::parse("home").expect("stable Home identity"),
            name: "Tofu Home".into(),
            labels: BTreeSet::new(),
            roots: config_list(config, "home_roots")?,
            model_services: Vec::new(),
            grant_roots: false,
        },
        native_nodes,
        ssh_hosts,
        service_nodes: config_list(config, "service_nodes")?,
        grants: config_list(config, "grants")?,
        workspaces: config_list(config, "workspaces")?,
        services: config_list(config, "services")?,
        manifests,
        network_observations,
        network_exports: config_list(config, "network_exports")?,
        task_network_grants: config_list(config, "task_network_grants")?,
    };
    inventory::build(&projection).map_err(|error| error.message)
}
