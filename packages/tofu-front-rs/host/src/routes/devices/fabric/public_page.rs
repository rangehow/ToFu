//! Runtime execution of an authorized Resource Fabric webpage export.

use super::{
    ceiling_tiers, inventory, list_node_records, load_config, now_millis, read_device_policy,
    read_node_row, read_observation, registered, NativeRoutes, NodeId, NodeManifest,
    RouteStorageError,
};
use crate::routes::devices::dispatch::CommandBinding;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use tofu_resource_fabric::changes;
use tofu_resource_fabric::network::{
    public_page::{place_public_page, PublicPage, PublicPageReply, SERVICE_SCOPE},
    service_exports::BridgeKind,
    NetworkServiceExport,
};

impl NativeRoutes {
    /// Execute a request from the authenticated Home runtime. Read the live
    /// grant, device ceiling, and credential-bound observation before dispatch.
    pub(crate) async fn read_shared_public_page(
        &self,
        owner: i64,
        tenant: &str,
        page: &PublicPage,
    ) -> Result<Option<PublicPageReply>, RouteStorageError> {
        if owner <= 0 {
            return Ok(None);
        }
        let (config, _) = load_config(self, owner).await?;
        let exports: Vec<NetworkServiceExport> =
            registered::config_list(&config, "network_exports").map_err(super::integrity_err)?;
        let exports: Vec<_> = exports
            .into_iter()
            .filter(|export| {
                export.bridge_kind == BridgeKind::ServiceRelay
                    && export.service_scope == SERVICE_SCOPE
                    && export.target == page.target()
                    && export.protocol == page.protocol()
            })
            .collect();
        if exports.is_empty() {
            return Ok(None);
        }
        let (policy, _) = read_device_policy(self, owner).await?;
        let providers: BTreeSet<_> = exports
            .iter()
            .map(|export| &export.provider_node_id)
            .collect();
        let mut bindings = BTreeMap::new();
        let mut native_nodes = Vec::new();
        let mut manifests = Vec::new();
        for node_id in providers {
            let id = node_id.as_str();
            let Some((node, _)) = read_node_row(self, owner, id).await? else {
                continue;
            };
            let Some((binding, manifest)) =
                live_provider(self, owner, tenant, id, &node, &policy).await?
            else {
                continue;
            };
            manifests.push(manifest);
            native_nodes.push(inventory::NativeNodeProjection {
                node_id: node_id.clone(),
                name: id.into(),
                online: true,
                labels: BTreeSet::new(),
                roots: Vec::new(),
                model_services: Vec::new(),
                compute: Vec::new(),
                tiers: BTreeSet::from(["egress".into()]),
                read_write: false,
            });
            bindings.insert(node_id.clone(), binding);
        }
        if bindings.is_empty() {
            return Ok(None);
        }
        let now = now_millis() as f64 / 1000.0;
        let network_config = Map::from_iter([("network_exports".into(), json!(exports))]);
        let inventory = registered::project(&network_config, native_nodes, manifests, now)
            .map_err(super::integrity_err)?;
        let Ok(decision) = place_public_page(
            &inventory,
            page,
            |provider| bindings.contains_key(provider),
            now,
        ) else {
            return Ok(None);
        };
        let Some(binding) = bindings.remove(&decision.provider_node_id) else {
            return Ok(None);
        };
        Ok(self.desktop_commands.read_public_page(binding, page).await)
    }
}

async fn live_provider(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    id: &str,
    node: &Map<String, Value>,
    policy: &Map<String, Value>,
) -> Result<Option<(CommandBinding, NodeManifest)>, RouteStorageError> {
    if node["state"] != "active"
        || node["nodeId"] != id
        || node
            .get("tenantId")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            != tenant
        || ceiling_tiers(policy, id)["egress"] != true
    {
        return Ok(None);
    }
    let Some(credential) = node["credentialId"].as_str() else {
        return Ok(None);
    };
    let binding = CommandBinding::new(owner, tenant, id, credential);
    if !routes.desktop_commands.public_page_available(&binding) {
        return Ok(None);
    }
    Ok(read_observation(routes, owner, id)
        .await?
        .filter(|(observation, _)| observation.credential_id == credential)
        .map(|(observation, _)| (binding, observation.manifest)))
}

/// Resolve available providers at confirmation. The approved URL is the only
/// input, and the resulting grants name the connected nodes that offered it.
pub(super) async fn approve_page(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: Map<String, Value>,
    endpoint: &str,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    if !cfg!(target_os = "linux") || !tenant.is_empty() {
        return Ok(Err(
            "Shared page reading requires a personal Home on Linux.".into(),
        ));
    }
    let page = match changes::parse_public_page(endpoint) {
        Ok(page) => page,
        Err(message) => return Ok(Err(message)),
    };
    let (records, (policy, _)) = tokio::try_join!(
        list_node_records(routes, owner),
        read_device_policy(routes, owner),
    )?;
    let mut providers = Vec::new();
    let now = now_millis() as f64 / 1000.0;
    for node in records {
        let Some(id) = node["nodeId"].as_str() else {
            continue;
        };
        let Some((_, manifest)) = live_provider(routes, owner, tenant, id, &node, &policy).await?
        else {
            continue;
        };
        if page.is_declared_by(&manifest, now)
            && manifest.network.as_ref().is_some_and(|network| {
                network.reachability.iter().any(|observation| {
                    observation.target == page.target()
                        && observation.protocol == page.protocol()
                        && observation.effective_state(now, true).is_usable()
                })
            })
        {
            providers.push(manifest.node.id);
        }
    }
    if providers.is_empty() {
        return Ok(Err(
            "No connected paired node currently shares this exact page with egress enabled.".into(),
        ));
    }
    let home = NodeId::parse("home").expect("stable Home identity");
    Ok(changes::share_public_page(config, &page, &home, providers))
}
