//! Durable administrator-defined resource registrations, shared by the
//! HTTP projection and conversation tools.
use crate::{
    capability::{capability, WORKSPACE_WRITE},
    discovery::{DiscoveredRoot, RootAccess},
    inventory, native_workspace, Inventory, NodeId, NodeManifest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const CONFIG_NAMESPACE: &str = "resource_fabric_config";
pub const NATIVE_MANIFEST_NAMESPACE: &str = "desktop.resource_manifest.v1";
pub const SSH_OBSERVATION_NAMESPACE: &str = "resource_fabric.ssh_observation.v1";
pub const OBSERVATION_PAGE_SIZE: usize = 1000;

#[derive(Debug, Serialize, Deserialize)]
pub struct NativeObservation {
    pub credential_id: String,
    pub received_at_ms: i64,
    pub manifest: NodeManifest,
}

pub fn observation_page_query(namespace: &str, owner: i64, after_key: &str) -> Map<String, Value> {
    json!({
        "namespace": namespace,
        "user_id": owner,
        "prefix": format!("{owner}:"),
        "after_key": after_key,
        "limit": OBSERVATION_PAGE_SIZE,
    })
    .as_object()
    .expect("resource observation query")
    .clone()
}

impl NativeObservation {
    /// Retrieve evidence only for this node's current nonempty pairing credential.
    pub fn manifest_for(&self, node: &str, credential: &str) -> Option<&NodeManifest> {
        (!credential.is_empty()
            && self.credential_id == credential
            && self.manifest.node.id.as_str() == node)
            .then_some(&self.manifest)
    }
}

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
        observation_page_query(SSH_OBSERVATION_NAMESPACE, owner, after_key)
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRootRegistration {
    pub node_id: NodeId,
    pub root: inventory::RootProjection,
}

pub fn declared_workspace_roots(manifest: &NodeManifest, now: f64) -> &[DiscoveredRoot] {
    if manifest.is_expired(now) || !manifest.supports_feature(native_workspace::FEATURE) {
        return &[];
    }
    manifest
        .storage
        .as_ref()
        .map(|storage| storage.roots.as_slice())
        .unwrap_or_default()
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
    mut native_nodes: Vec<inventory::NativeNodeProjection>,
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
    let roots: Vec<NativeRootRegistration> = config_list(config, "native_roots")?;
    for registration in &roots {
        if registration.root.resource_id.is_none() {
            return Err(
                "A registered native root requires the node’s advertised resource ID.".into(),
            );
        }
        let node = if let Some(index) = native_nodes
            .iter()
            .position(|node| node.node_id == registration.node_id)
        {
            &mut native_nodes[index]
        } else {
            native_nodes.push(inventory::NativeNodeProjection {
                node_id: registration.node_id.clone(),
                name: registration.node_id.to_string(),
                online: false,
                labels: Default::default(),
                roots: Vec::new(),
                model_services: Vec::new(),
                compute: Vec::new(),
                tiers: Default::default(),
                read_write: false,
            });
            native_nodes.last_mut().expect("registered native node")
        };
        node.roots.push(registration.root.clone());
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
    let mut inventory = inventory::build(&projection).map_err(|error| error.message)?;
    for registration in &roots {
        let declared = inventory
            .manifest(&registration.node_id)
            .and_then(|manifest| {
                declared_workspace_roots(manifest, now)
                    .iter()
                    .find(|root| {
                        Some(&root.id) == registration.root.resource_id.as_ref()
                            && root.path == registration.root.path
                            && registration
                                .root
                                .filesystem_id
                                .as_ref()
                                .is_none_or(|id| id == &root.filesystem_id)
                    })
                    .map(|root| root.access)
            });
        if declared != Some(RootAccess::ReadWrite) {
            if let Some(resource) = inventory
                .nodes
                .iter_mut()
                .find(|node| node.id == registration.node_id)
                .and_then(|node| {
                    node.resources.iter_mut().find(|resource| {
                        Some(&resource.id) == registration.root.resource_id.as_ref()
                    })
                })
            {
                if declared.is_some() {
                    resource.available.remove(&capability(WORKSPACE_WRITE));
                } else {
                    resource.available.clear();
                }
            }
        }
    }
    Ok(inventory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::ssh::parse_discovery_output;

    #[test]
    fn observation_from_a_replaced_ssh_registration_cannot_reuse_legacy_evidence() {
        let manifest = parse_discovery_output(
            NodeId::parse("ssh-sample").unwrap(),
            "Storage",
            "os=linux\ncpu=4\n",
            1.0,
            300.0,
        )
        .unwrap();
        let mut config = json!({
            "ssh_hosts":[{
                "node_id":"ssh-sample", "name":"Storage", "online":false, "roots":[],
                "ssh":{"host":"example.test","user":"owner","known_hosts":"/old/trust","host_key_sha256":"SHA256:knownfingerprint"}
            }],
            "ssh_manifests":[manifest.clone()]
        });
        let mut host: inventory::SshHostProjection =
            serde_json::from_value(config["ssh_hosts"][0].clone()).unwrap();
        let observation = SshObservation::new(&host, manifest);
        let fresh = project_with_ssh_observations(
            config.as_object().unwrap(),
            vec![],
            vec![],
            vec![observation.clone()],
            2.0,
        )
        .unwrap();
        assert!(fresh.node(&host.node_id).unwrap().is_reachable());
        host.ssh.known_hosts = "/new/trust".into();
        config["ssh_hosts"][0] = json!(host);
        let replaced = project_with_ssh_observations(
            config.as_object().unwrap(),
            vec![],
            vec![],
            vec![observation],
            2.0,
        )
        .unwrap();
        assert!(!replaced.node(&host.node_id).unwrap().is_reachable());
        assert!(replaced.manifest(&host.node_id).is_none());
    }
}
