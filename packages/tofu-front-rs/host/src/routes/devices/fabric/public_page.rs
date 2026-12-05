//! Runtime execution of an authorized Resource Fabric webpage export.

use super::{
    ceiling_tiers, inventory, load_config, now_millis, read_device_policy, read_node_row,
    read_observation, registered, NativeRoutes, RouteStorageError,
};
use crate::routes::devices::dispatch::CommandBinding;
use serde_json::{json, Map};
use std::collections::{BTreeMap, BTreeSet};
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
            if ceiling_tiers(&policy, id)["egress"] != true {
                continue;
            }
            let Some((node, _)) = read_node_row(self, owner, id).await? else {
                continue;
            };
            let Some(credential) = node["credentialId"].as_str() else {
                continue;
            };
            if node["state"] != "active"
                || node["nodeId"] != id
                || node["tenantId"].as_str().unwrap_or_default() != tenant
            {
                continue;
            }
            let binding = CommandBinding::new(owner, tenant, id, credential);
            if !self.desktop_commands.public_page_available(&binding) {
                continue;
            }
            let Some((observation, _)) = read_observation(self, owner, id).await? else {
                continue;
            };
            if observation.credential_id != credential {
                continue;
            }
            manifests.push(observation.manifest);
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
