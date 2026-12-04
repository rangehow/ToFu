//! Durable administrator-defined resource registrations, shared by the
//! HTTP projection and conversation tools.
use crate::{inventory, Inventory, NodeId, NodeManifest};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub const CONFIG_NAMESPACE: &str = "resource_fabric_config";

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
    let mut manifests: Vec<NodeManifest> = config_list(config, "ssh_manifests")?;
    let mut ssh_hosts: Vec<inventory::SshHostProjection> = config_list(config, "ssh_hosts")?;
    for host in &mut ssh_hosts {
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
