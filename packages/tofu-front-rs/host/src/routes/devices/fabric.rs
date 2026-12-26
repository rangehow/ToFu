//! Native Resource Fabric HTTP and desktop inventory boundary.
//!
//! The front host supplies owner-scoped records and transport evidence.
//! Resource validation, inventory construction and graph projection belong to
//! tofu-resource-fabric. A manifest never enables any operation by itself.

pub(super) mod changes_api;
mod public_page;
#[cfg(unix)]
pub(super) mod tcp;
pub(super) use public_page::peer_public_page;
#[cfg(target_os = "linux")]
mod placement;
#[cfg(target_os = "linux")]
mod workspace_file;
#[cfg(unix)]
mod workspace_lease;
#[cfg(target_os = "linux")]
mod workspace_remote_write;

use super::{
    ceiling_tiers, integrity_err, list_node_records, read_device_policy, read_node_row,
    BRIDGE_SCOPE, LIVENESS_WINDOW_S,
};
use crate::auth::AuthContext;
use crate::routes::{
    now_millis, parse_json_body, random_hex, require_owner_id, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use tofu_resource_fabric::{
    apply_delta, inventory, summary::resource_center_with_graph, Inventory, InventoryDelta,
    ManifestMergeOutcome, NodeId, NodeManifest, ResourceGraph,
};

use tofu_resource_fabric::discovery::DiscoveryState;

#[derive(Default)]
pub(in crate::routes) struct ResourcePresence {
    owners: Mutex<HashMap<i64, HashMap<String, ResourcePoll>>>,
}

struct ResourcePoll {
    credential_id: String,
    received_at_ms: i64,
}

impl ResourcePresence {
    pub(super) fn forget_credential(&self, owner: i64, credential_id: &str) {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(nodes) = owners.get_mut(&owner) {
            nodes.retain(|_, entry| entry.credential_id != credential_id);
            if nodes.is_empty() {
                owners.remove(&owner);
            }
        }
    }

    fn note(&self, owner: i64, node: &str, credential_id: &str, now_ms: i64) -> bool {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let nodes = owners.entry(owner).or_default();
        let was_online = Self::recent(nodes.get(node), credential_id, now_ms);
        nodes.insert(
            node.to_owned(),
            ResourcePoll {
                credential_id: credential_id.into(),
                received_at_ms: now_ms,
            },
        );
        !was_online
    }

    pub(in crate::routes) fn last_seen(
        &self,
        owner: i64,
        node: &str,
        credential_id: &str,
    ) -> Option<i64> {
        let owners = self
            .owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        owners
            .get(&owner)?
            .get(node)
            .filter(|record| record.credential_id == credential_id)
            .map(|record| record.received_at_ms)
    }

    fn recent(poll: Option<&ResourcePoll>, credential_id: &str, now_ms: i64) -> bool {
        poll.is_some_and(|poll| {
            poll.credential_id == credential_id
                && now_ms - poll.received_at_ms < LIVENESS_WINDOW_S * 1000
        })
    }
}

use tofu_resource_fabric::registered::{
    self, config_list, NativeObservation as ManifestObservation, SshObservation, CONFIG_NAMESPACE,
    NATIVE_MANIFEST_NAMESPACE as MANIFEST_NAMESPACE, OBSERVATION_PAGE_SIZE,
    SSH_OBSERVATION_NAMESPACE,
};
const CONFIG_FIELDS: &[&str] = &[
    "home_roots",
    "native_roots",
    "ssh_hosts",
    "service_nodes",
    "grants",
    "workspaces",
    "services",
    "network_exports",
    "task_network_grants",
    "ssh_manifests",
];

fn owner(principal: Option<&AuthContext>) -> Option<i64> {
    require_owner_id(principal.filter(|principal| principal.has_scope("admin")))
}

fn json_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

async fn load_config(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let record = routes
        .query(
            "record.get",
            json_map(
                json!({"namespace": CONFIG_NAMESPACE, "key": owner.to_string(), "user_id": owner}),
            ),
        )
        .await?;
    let (saved, rev) = if record.is_null() {
        (Map::new(), 0)
    } else {
        let config = record["value"]
            .as_object()
            .ok_or_else(|| integrity_err("Invalid resource configuration record"))?;
        let rev = record["version"]
            .as_i64()
            .filter(|version| *version > 0)
            .ok_or_else(|| integrity_err("Invalid resource configuration revision"))?;
        (config.clone(), rev)
    };
    let mut config = saved;
    for &field in CONFIG_FIELDS {
        config.entry(field.to_owned()).or_insert_with(|| json!([]));
    }
    Ok((config, rev))
}

async fn write_config(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let command_id = random_hex(16).map_err(integrity_err)?;
    write_config_command(
        routes,
        owner,
        config,
        expected_version,
        format!("resource-config:{command_id}"),
    )
    .await
}

async fn write_config_command(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
    expected_version: i64,
    command_id: String,
) -> Result<i64, RouteStorageError> {
    #[cfg(unix)]
    let exports = config_list(config, "network_exports").map_err(integrity_err)?;
    let receipt = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": CONFIG_NAMESPACE,
                "key": owner.to_string(), "user_id": owner,
                "value": config,
                "expected_version": expected_version,
            })),
            Some(command_id),
        )
        .await?;
    let rev = receipt["version"]
        .as_i64()
        .ok_or_else(|| integrity_err("Invalid resource configuration receipt"))?;
    #[cfg(unix)]
    routes
        .workspace_bridge
        .recheck_tcp_exports(owner, &exports, rev, now_millis() as f64 / 1000.0);
    routes.notify_devices_changed(owner);
    Ok(rev)
}

fn manifest_key(owner: i64, node: &str) -> String {
    format!("{owner}:{node}")
}

async fn read_observation(
    routes: &NativeRoutes,
    owner: i64,
    node: &str,
) -> Result<Option<(ManifestObservation, i64)>, RouteStorageError> {
    let record = routes.query(
        "record.get",
        json_map(json!({"namespace": MANIFEST_NAMESPACE, "key": manifest_key(owner, node), "user_id": owner})),
    ).await?;
    if record.is_null() {
        return Ok(None);
    }
    let version = record["version"]
        .as_i64()
        .ok_or_else(|| integrity_err("Invalid manifest observation revision"))?;
    let value = serde_json::from_value(record["value"].clone())
        .map_err(|_| integrity_err("Invalid manifest observation"))?;
    Ok(Some((value, version)))
}

/// Settle an observation only for the credential bound to the active node.
/// Returning true requests a full refresh on the next poll.
pub(in crate::routes) async fn observe_manifest(
    routes: &NativeRoutes,
    principal: &AuthContext,
    frame: &Map<String, Value>,
    command_poll: bool,
) -> Result<Option<bool>, RouteStorageError> {
    if !principal.scopes.contains(BRIDGE_SCOPE) {
        return Ok(None);
    }
    let Some(owner) = require_owner_id(Some(principal)) else {
        return Ok(None);
    };
    let Some(id) = frame.get("agent_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let supports_inventory = frame.contains_key("protocol_features");
    if NodeId::parse(id).is_err() || !(supports_inventory || command_poll) {
        return Ok(None);
    }
    let Some((node, _)) = read_node_row(routes, owner, id).await? else {
        return Ok(None);
    };
    if node["state"] != "active" || node["credentialId"].as_str() != Some(&principal.key_id) {
        return Ok(None);
    }
    if !supports_inventory {
        return Ok(Some(false));
    }
    let now = now_millis();
    if routes
        .resource_presence
        .note(owner, id, &principal.key_id, now)
    {
        routes.notify_devices_changed(owner);
    }
    let raw = read_observation(routes, owner, id).await?;
    let version = raw.as_ref().map_or(0, |(_, version)| *version);
    let previous = raw
        .map(|(observation, _)| observation)
        .filter(|observation| observation.credential_id == principal.key_id);
    let updated = if let Some(full) = frame.get("manifest") {
        let Ok(full) = serde_json::from_value::<NodeManifest>(full.clone()) else {
            return Ok(Some(true));
        };
        if full.node.id.as_str() != id
            || full.validate().is_err()
            || full.network.as_ref().is_some_and(|network| {
                network
                    .reachability
                    .iter()
                    .any(|obs| obs.source_node_id != full.node.id)
            })
        {
            return Ok(Some(true));
        }
        if previous.as_ref().is_some_and(|current| {
            full.inventory.collected_at < current.manifest.inventory.collected_at
                || (full.node.boot_id == current.manifest.node.boot_id
                    && full.inventory.generation < current.manifest.inventory.generation)
        }) {
            return Ok(Some(true));
        }
        full
    } else if let Some(delta) = frame.get("manifest_delta") {
        let Some(previous) = &previous else {
            return Ok(Some(true));
        };
        let Ok(delta) = serde_json::from_value::<InventoryDelta>(delta.clone()) else {
            return Ok(Some(true));
        };
        if delta
            .network_observations
            .iter()
            .any(|obs| obs.source_node_id != delta.node_id)
        {
            return Ok(Some(true));
        }
        match apply_delta(&previous.manifest, &delta, now as f64 / 1000.0) {
            Ok(ManifestMergeOutcome::Applied { manifest }) => *manifest,
            _ => return Ok(Some(true)),
        }
    } else {
        return Ok(Some(previous.is_none_or(|observation| {
            observation.manifest.is_expired(now as f64 / 1000.0)
        })));
    };
    let observation = ManifestObservation {
        credential_id: principal.key_id.clone(),
        received_at_ms: now,
        manifest: updated,
    };
    let command_id = random_hex(16).map_err(integrity_err)?;
    routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": MANIFEST_NAMESPACE, "key": manifest_key(owner, id), "user_id": owner,
                "expected_version": version, "value": observation,
            })),
            Some(format!("resource-manifest:{command_id}")),
        )
        .await?;
    routes.notify_devices_changed(owner);
    Ok(Some(false))
}

async fn verify_native_workspace(
    routes: &NativeRoutes,
    owner: i64,
    share: &tofu_resource_fabric::changes::NativeShare,
    path: &str,
    write: bool,
) -> Result<Result<(), String>, RouteStorageError> {
    const MISSING: &str = "The paired node no longer advertises this exact workspace share.";
    let id = share.node_id.as_str();
    let Some((node, _)) = read_node_row(routes, owner, id).await? else {
        return Ok(Err(MISSING.into()));
    };
    let Some((observed, _)) = read_observation(routes, owner, id).await? else {
        return Ok(Err(MISSING.into()));
    };
    let manifest = node["credentialId"]
        .as_str()
        .filter(|_| node["state"] == "active")
        .and_then(|credential| observed.manifest_for(id, credential));
    let Some(manifest) = manifest else {
        return Ok(Err(MISSING.into()));
    };
    let now = now_millis() as f64 / 1000.0;
    let Some(root) = registered::declared_workspace_roots(manifest, now)
        .iter()
        .find(|root| {
            root.id == share.root_id
                && root.path == path
                && root.filesystem_id == share.filesystem_id
        })
    else {
        return Ok(Err(MISSING.into()));
    };
    if write {
        let (policy, _) = read_device_policy(routes, owner).await?;
        if root.access != tofu_resource_fabric::discovery::RootAccess::ReadWrite
            || ceiling_tiers(&policy, id)["write"] != true
        {
            return Ok(Err(
                "The paired node and the Home must both allow writes to this workspace.".into(),
            ));
        }
    }
    Ok(Ok(()))
}

async fn read_ssh_observations(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
) -> Result<Vec<SshObservation>, RouteStorageError> {
    if config
        .get("ssh_hosts")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return Ok(Vec::new());
    }
    let mut after = String::new();
    let mut observations = Vec::new();
    loop {
        let page = routes
            .query("record.list", SshObservation::page_query(owner, &after))
            .await?;
        let rows = page
            .as_array()
            .ok_or_else(|| integrity_err("Invalid SSH observation page"))?;
        for row in rows {
            let observation = SshObservation::decode_row(owner, row).map_err(integrity_err)?;
            after = SshObservation::key(owner, &observation.manifest.node.id);
            observations.push(observation);
        }
        if rows.len() < OBSERVATION_PAGE_SIZE {
            return Ok(observations);
        }
    }
}

async fn build_inventory(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
) -> Result<Result<Inventory, String>, RouteStorageError> {
    build_inventory_with_egress(routes, owner, config, None).await
}

async fn build_inventory_with_egress(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
    egress: Option<&mut public_page::EgressEvidence>,
) -> Result<Result<Inventory, String>, RouteStorageError> {
    Ok(capture_inventory(routes, owner, config, egress)
        .await?
        .and_then(|observed| observed.project(config)))
}

/// Credential-bound evidence reused when a move provisionally registers a root.
#[derive(Clone)]
struct InventoryEvidence {
    now: f64,
    native_nodes: Vec<inventory::NativeNodeProjection>,
    native_manifests: Vec<NodeManifest>,
    ssh_observations: Vec<SshObservation>,
    delegated_exports: Vec<tofu_resource_fabric::network::NetworkServiceExport>,
}

impl InventoryEvidence {
    fn project(self, config: &Map<String, Value>) -> Result<Inventory, String> {
        let mut inventory = registered::project_with_ssh_observations(
            config,
            self.native_nodes,
            self.native_manifests,
            self.ssh_observations,
            self.now,
        )?;
        if !self.delegated_exports.is_empty() {
            inventory.network_exports.extend(self.delegated_exports);
            inventory.validate().map_err(|error| error.message)?;
        }
        Ok(inventory)
    }
}

async fn capture_inventory(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
    mut egress: Option<&mut public_page::EgressEvidence>,
) -> Result<Result<InventoryEvidence, String>, RouteStorageError> {
    let (records, policy, ssh_observations) = tokio::try_join!(
        list_node_records(routes, owner),
        read_device_policy(routes, owner),
        read_ssh_observations(routes, owner, config),
    )?;
    let policy = policy.0;
    let now_ms = now_millis();
    let now = now_ms as f64 / 1000.0;
    let delegated_public_web = match tofu_resource_fabric::changes::delegated_public_web(config) {
        Ok(grants) => grants,
        Err(message) => return Ok(Err(message)),
    };
    let delegated_public_web: Vec<_> = delegated_public_web
        .iter()
        .filter_map(|grant| {
            tofu_resource_fabric::network::public_page::PublicWebShare::from_target(&grant.target)
                .map(|share| (grant, share))
        })
        .collect();
    let home = NodeId::parse("home").map_err(|_| integrity_err("Invalid Home identity"))?;
    let mut delegated_exports = Vec::new();
    let mut native_nodes = Vec::new();
    let mut native_manifests = Vec::new();
    for node in records.iter().filter(|node| node["state"] == "active") {
        let Some(id) = node["nodeId"].as_str() else {
            continue;
        };
        let Ok(node_id) = NodeId::parse(id) else {
            continue;
        };
        let name = node["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let observation = read_observation(routes, owner, id)
            .await?
            .map(|(observation, _)| observation)
            .filter(|observation| {
                node["credentialId"].as_str() == Some(&observation.credential_id)
            });
        let online = node["credentialId"].as_str().is_some_and(|credential| {
            routes
                .resource_presence
                .last_seen(owner, id, credential)
                .is_some_and(|seen| now_ms - seen < LIVENESS_WINDOW_S * 1000)
        });
        let tiers = ceiling_tiers(&policy, id);
        let personal = node
            .get("tenantId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .is_empty();
        if let Some(egress) = egress.as_deref_mut().filter(|_| personal) {
            if let Some(credential) = node["credentialId"].as_str() {
                egress.record(
                    node_id.clone(),
                    credential,
                    tiers["egress"] == true,
                    observation.as_ref().map(|value| &value.manifest),
                );
            }
        }
        if online
            && observation.is_some()
            && !delegated_public_web.is_empty()
            && personal
            && tiers["egress"] == true
        {
            use super::dispatch::CommandBinding;
            use tofu_resource_fabric::network::public_page::DELEGATION_FEATURE;
            if let Some(credential) = node["credentialId"].as_str() {
                let binding = CommandBinding::new(owner, "", id, credential);
                if routes
                    .desktop_commands
                    .web_feature_available(&binding, DELEGATION_FEATURE)
                {
                    for (grant, share) in &delegated_public_web {
                        if routes
                            .desktop_commands
                            .public_web_scope_available(&binding, grant.provider_scope(share))
                        {
                            grant.project_provider(
                                share,
                                &home,
                                node_id.clone(),
                                &mut delegated_exports,
                            );
                        }
                    }
                }
            }
        }
        if let Some(mut obs) = observation {
            if obs.manifest.is_expired(now) {
                obs.manifest.inventory.discovery_state = DiscoveryState::Partial;
            }
            native_manifests.push(obs.manifest);
        }
        let tiers = tiers
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, allowed)| allowed.as_bool() == Some(true))
            .map(|(tier, _)| tier.clone())
            .collect();
        native_nodes.push(inventory::NativeNodeProjection {
            node_id,
            name: name.into(),
            online,
            tiers,
            // Manifest declarations are observational; durable roots/grants
            // alone can authorize file and command operations.
            labels: BTreeSet::new(),
            roots: Vec::new(),
            model_services: Vec::new(),
            compute: Vec::new(),
            read_write: false,
        });
    }
    Ok(Ok(InventoryEvidence {
        now,
        native_nodes,
        native_manifests,
        ssh_observations,
        delegated_exports,
    }))
}

impl NativeRoutes {
    pub(crate) async fn observe_resources(
        &self,
        owner: i64,
        request: tofu_resource_fabric::observations::ObservationRequest,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] sample_home: bool,
    ) -> tofu_resource_fabric::error::Result<Value> {
        use tofu_resource_fabric::error::{codes, FabricError};
        #[cfg(target_os = "linux")]
        use tofu_resource_fabric::observations::Dimension;

        let unavailable = || {
            FabricError::new(
                codes::NO_CANDIDATE,
                "The Home resource inventory is unavailable.",
            )
        };
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(|detail| unavailable().with_reason(detail))?;
        let selected = request.select(&inventory)?;
        #[cfg(target_os = "linux")]
        let local = if sample_home
            && selected.includes_node(&inventory.home.node_id)
            && [Dimension::Compute, Dimension::Storage, Dimension::Runtime]
                .into_iter()
                .any(|dimension| selected.wants(dimension))
        {
            Some(
                crate::routes::local_serve::observe_home_resources(&selected, &self.data_dir())
                    .await,
            )
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let local = None;
        selected.project(&inventory, now_millis() as f64 / 1000.0, local)
    }
}

fn snapshot(config: &Map<String, Value>, rev: i64, inventory: &Inventory) -> Result<Value, String> {
    let now = now_millis() as f64 / 1000.0;
    let graph = ResourceGraph::project(inventory, now).map_err(|error| error.message)?;
    let delegated = tofu_resource_fabric::changes::delegated_public_web(config)?;
    let center = resource_center_with_graph(inventory, delegated, Some(&graph), now);
    Ok(json!({
        "available": true, "rev": rev, "config": config, "change_drafts": true,
        "resource_center": center, "graph": graph,
    }))
}

/// Internal helper for the Unified Resource Hub aggregator: returns `(rev, ResourceCenter)`
/// using the exact same owner-scoped projection as `GET /api/v4/resources`.
pub(in crate::routes) async fn hub_resource_center(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Result<(i64, tofu_resource_fabric::ResourceCenter), String>, RouteStorageError> {
    let (config, rev) = load_config(routes, owner).await?;
    let inventory = match build_inventory(routes, owner, &config).await? {
        Ok(inv) => inv,
        Err(message) => return Ok(Err(message)),
    };
    let now = now_millis() as f64 / 1000.0;
    let graph = match ResourceGraph::project(&inventory, now) {
        Ok(graph) => graph,
        Err(error) => return Ok(Err(error.message)),
    };
    let delegated = match tofu_resource_fabric::changes::delegated_public_web(&config) {
        Ok(delegated) => delegated,
        Err(message) => return Ok(Err(message)),
    };
    let center = resource_center_with_graph(&inventory, delegated, Some(&graph), now);
    Ok(Ok((rev, center)))
}

pub(super) async fn get(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) =
        require_owner_id(principal.filter(|principal| principal.has_scope("capabilities")))
    else {
        return v4_unauthorized(method, path, request_id);
    };
    let (config, rev) = match load_config(routes, owner).await {
        Ok(result) => result,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let result = match build_inventory(routes, owner, &config).await {
        Ok(result) => result.and_then(|inventory| snapshot(&config, rev, &inventory)),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    match result {
        Ok(mut value) => {
            let can_manage = principal.is_some_and(|principal| principal.has_scope("admin"));
            value["can_manage"] = Value::Bool(can_manage);
            if path == "/api/v4/resources" || !can_manage {
                if let Some(obj) = value.as_object_mut() {
                    obj.remove("config");
                }
            }
            v4_conditional_read_response(method, headers, &value, request_id)
        }
        Err(message) => {
            v4_storage_problem(method, &integrity_err(message), path, request_id, false)
        }
    }
}

/// Read the same shared route decision as resource_query, without tool execution.
pub(super) async fn get_network_route(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal.filter(|p| p.has_scope("capabilities"))) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !tenant_id_str(principal).is_empty() {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "no_access_path",
            "Shared network route checks require a personal Home.",
            path,
            request_id,
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (routes, owner, query);
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "no_access_path",
            "Shared network route checks require a Linux Home.",
            path,
            request_id,
        )
    }
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::{error::codes, placement_advice::AdviceRequest};
        let invalid = || {
            v4_bad_request(
                method,
                "Provide one network address and an optional workspace.",
                path,
                request_id,
            )
        };
        let mut inputs = Map::new();
        for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            if !matches!(key.as_ref(), "network" | "workspace")
                || value.trim().is_empty()
                || inputs
                    .insert(key.into_owned(), json!(value.trim()))
                    .is_some()
            {
                return invalid();
            }
        }
        if !inputs.contains_key("network") {
            return invalid();
        }
        let Ok(request) = AdviceRequest::parse(&Value::Object(inputs)) else {
            return invalid();
        };
        match routes.advise_resource_placement(owner, request).await {
            Ok(mut result) => {
                let Some(route) = result.get_mut("network").and_then(Value::as_object_mut) else {
                    return v4_problem_with_code(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        codes::CONTRACT,
                        "The network placement decision is unavailable.",
                        path,
                        request_id,
                    );
                };
                if !principal.is_some_and(|p| p.has_scope("admin")) {
                    route.remove("review_request");
                    route.remove("offer_choices");
                }
                let body = json!({"evidence": "authorized_resource_placement", "network": route});
                crate::routes::v4_json_response_with_headers(
                    method,
                    StatusCode::OK,
                    &body,
                    request_id,
                    Some("no-store"),
                    &[],
                )
            }
            Err(error) => {
                let status = match error.code.as_str() {
                    codes::UNKNOWN_WORKSPACE | codes::UNKNOWN_ALIAS | codes::UNKNOWN_SERVICE => {
                        StatusCode::NOT_FOUND
                    }
                    codes::POLICY_DENIED | codes::AUTH_REQUIRED | codes::UNAUTHORIZED => {
                        StatusCode::FORBIDDEN
                    }
                    codes::NETWORK_UNAVAILABLE | codes::NO_ACCESS_PATH | codes::NODE_OFFLINE => {
                        StatusCode::CONFLICT
                    }
                    codes::NO_CANDIDATE | codes::CONTRACT => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::BAD_REQUEST,
                };
                v4_problem_with_code(
                    method,
                    status,
                    &error.code,
                    &error.message,
                    path,
                    request_id,
                )
            }
        }
    }
}

/// Check the saved dependencies against a proposed workspace destination.
pub(super) async fn workspace_move_preflight(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    input: Option<(&HeaderMap, &[u8])>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal.filter(|p| p.has_scope("capabilities"))) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !tenant_id_str(principal).is_empty() {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "no_access_path",
            "Workspace move checks require a personal Home.",
            path,
            request_id,
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (routes, owner, query, input);
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "no_access_path",
            "Workspace move checks require a Linux Home.",
            path,
            request_id,
        )
    }
    #[cfg(target_os = "linux")]
    {
        use tofu_resource_fabric::{
            error::codes, placement_advice::AdviceRequest, workspace::parse_workspace_uri,
        };
        let request = if let Some((headers, body)) = input {
            let payload = match parse_json_body(
                body,
                headers,
                true,
                true,
                Some(&["workspace_move", "runtimes", "services"]),
            ) {
                Ok(value) => value,
                Err(message) => return v4_bad_request(method, &message, path, request_id),
            };
            AdviceRequest::parse_workspace_move_recheck(&Value::Object(payload))
        } else {
            let invalid = || {
                v4_bad_request(
                    method,
                    "Provide one workspace binding address and optional destination.",
                    path,
                    request_id,
                )
            };
            let mut selector = Map::new();
            for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
                let value = match (key.as_ref(), value.trim()) {
                    ("workspace", uri)
                        if parse_workspace_uri(uri)
                            .is_ok_and(|(_, _, relative)| relative.is_empty()) =>
                    {
                        json!(uri)
                    }
                    ("destination_node", node) if !node.is_empty() => json!(node),
                    ("workspace_exec", "true") => json!(true),
                    ("workspace_exec", "false") => json!(false),
                    _ => return invalid(),
                };
                if selector.insert(key.into_owned(), value).is_some() {
                    return invalid();
                }
            }
            if !selector.contains_key("workspace") {
                return invalid();
            }
            AdviceRequest::parse(&json!({"workspace_move": selector}))
        };
        let request = match request {
            Ok(request) => request,
            Err(error) => return v4_bad_request(method, &error.message, path, request_id),
        };
        match routes.advise_resource_placement(owner, request).await {
            Ok(mut result) => {
                let Some(movement) = result
                    .get_mut("workspace_move")
                    .and_then(Value::as_object_mut)
                else {
                    return v4_problem_with_code(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        codes::CONTRACT,
                        "The workspace placement decision is unavailable.",
                        path,
                        request_id,
                    );
                };
                if !principal.is_some_and(|p| p.has_scope("admin")) {
                    movement.remove("review_request");
                    movement.remove("recheck");
                    if let Some(network) =
                        movement.get_mut("network").and_then(Value::as_object_mut)
                    {
                        network.remove("service_reviews");
                    }
                }
                crate::routes::v4_json_response_with_headers(
                    method,
                    StatusCode::OK,
                    &result,
                    request_id,
                    Some("no-store"),
                    &[],
                )
            }
            Err(error) => {
                let status = match error.code.as_str() {
                    codes::UNKNOWN_WORKSPACE
                    | codes::UNKNOWN_ALIAS
                    | codes::UNKNOWN_NODE
                    | codes::UNKNOWN_RESOURCE => StatusCode::NOT_FOUND,
                    codes::POLICY_DENIED | codes::AUTH_REQUIRED | codes::UNAUTHORIZED => {
                        StatusCode::FORBIDDEN
                    }
                    codes::NO_CANDIDATE | codes::NO_ACCESS_PATH | codes::NODE_OFFLINE => {
                        StatusCode::CONFLICT
                    }
                    codes::CONTRACT => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::BAD_REQUEST,
                };
                let detail = if error.reasons.is_empty() {
                    error.message
                } else {
                    format!("{} {}", error.message, error.reasons.join(" "))
                };
                v4_problem_with_code(method, status, &error.code, &detail, path, request_id)
            }
        }
    }
}

pub(super) async fn get_observations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    use tofu_resource_fabric::{error::codes, observations::ObservationRequest};

    let Some(owner) =
        require_owner_id(principal.filter(|principal| principal.has_scope("capabilities")))
    else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut pairs = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes());
    let request = match (pairs.next(), pairs.next()) {
        (Some((selector, value)), None) if !value.trim().is_empty() => match selector.as_ref() {
            "node" => Some(ObservationRequest::for_node(value.into_owned())),
            "workspace" => Some(ObservationRequest::for_workspace(value.into_owned())),
            _ => None,
        },
        _ => None,
    };
    let Some(request) = request else {
        return v4_bad_request(method, "Choose one node or workspace.", path, request_id);
    };
    match routes
        .observe_resources(owner, request, *method == Method::GET)
        .await
    {
        Ok(value) => crate::routes::v4_json_response_with_headers(
            method,
            StatusCode::OK,
            &value,
            request_id,
            Some("no-store"),
            &[],
        ),
        Err(error) => {
            let status = match error.code.as_str() {
                codes::UNKNOWN_NODE | codes::UNKNOWN_WORKSPACE | codes::UNKNOWN_ALIAS => {
                    StatusCode::NOT_FOUND
                }
                codes::NO_CANDIDATE | codes::CONTRACT => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_REQUEST,
            };
            v4_problem_with_code(
                method,
                status,
                &error.code,
                &error.message,
                path,
                request_id,
            )
        }
    }
}

pub(super) async fn put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = owner(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut allowed = CONFIG_FIELDS.to_vec();
    allowed.push("expected_version");
    let delegated_public_web = tofu_resource_fabric::changes::DELEGATED_PUBLIC_WEB_FIELD;
    allowed.push(delegated_public_web);
    let mut patch = match parse_json_body(body, headers, true, true, Some(&allowed)) {
        Ok(patch) => patch,
        Err(message) => return v4_bad_request(method, &message, path, request_id),
    };
    let expected = match patch.remove("expected_version") {
        Some(value) => match value.as_i64().filter(|version| *version >= 0) {
            Some(version) => Some(version),
            None => {
                return v4_bad_request(
                    method,
                    "expected_version must be a nonnegative integer",
                    path,
                    request_id,
                )
            }
        },
        None => None,
    };
    let (mut config, rev) = match load_config(routes, owner).await {
        Ok(result) => result,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if expected.is_some_and(|version| version != rev) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "fabric_config_conflict",
            "The resource configuration changed. Refresh it and review the change again.",
            path,
            request_id,
        );
    }
    #[cfg(target_os = "linux")]
    let previous = config.clone();
    // Old clients echo these observation fields with the configuration.
    // Preserve the authoritative values, including when a client omits them.
    patch.remove("ssh_manifests");
    patch.remove("task_network_grants");
    patch.remove(delegated_public_web);
    if let Some(next_hosts) = patch.get_mut("ssh_hosts").and_then(Value::as_array_mut) {
        for host in next_hosts {
            if host["ssh"]["known_hosts"] == "~/.ssh/known_hosts" {
                let trust_file = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .and_then(|path| {
                        path.join(".ssh/known_hosts")
                            .into_os_string()
                            .into_string()
                            .ok()
                    });
                let Some(trust_file) = trust_file else {
                    return v4_bad_request(
                        method,
                        "Provide an absolute path to the Home's SSH trust file.",
                        path,
                        request_id,
                    );
                };
                host["ssh"]["known_hosts"] = Value::String(trust_file);
            }
        }
    }
    if let Some(next_hosts) = patch.get("ssh_hosts") {
        let previous = config["ssh_hosts"].as_array().cloned().unwrap_or_default();
        let next = next_hosts.as_array().cloned().unwrap_or_default();
        if let Some(observations) = config
            .get_mut("ssh_manifests")
            .and_then(Value::as_array_mut)
        {
            observations.retain(|manifest| {
                previous
                    .iter()
                    .any(|host| host["node_id"] == manifest["node"]["id"] && next.contains(host))
            });
        }
    }
    config.extend(patch);
    let inventory = match build_inventory(routes, owner, &config).await {
        Ok(Ok(inventory)) => inventory,
        Ok(Err(message)) => return v4_bad_request(method, &message, path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let value = match snapshot(&config, rev + 1, &inventory) {
        Ok(value) => value,
        Err(message) => return v4_bad_request(method, &message, path, request_id),
    };
    #[cfg(target_os = "linux")]
    let _workspace_leases =
        match workspace_remote_write::guard_configuration_change(routes, owner, &previous, &config)
            .await
        {
            Ok(leases) => leases,
            Err(error) => {
                return v4_problem_with_code(
                    method,
                    if error.kind() == std::io::ErrorKind::WouldBlock {
                        StatusCode::CONFLICT
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    },
                    "resource_workspace_write_unsettled",
                    &error.to_string(),
                    path,
                    request_id,
                )
            }
        };
    match write_config(routes, owner, &config, rev).await {
        Ok(_) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

pub(super) async fn discover_ssh(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = owner(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (config, rev) = match load_config(routes, owner).await {
        Ok(result) => result,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let hosts: Vec<inventory::SshHostProjection> = match config_list(&config, "ssh_hosts") {
        Ok(hosts) => hosts,
        Err(message) => {
            return v4_storage_problem(method, &integrity_err(message), path, request_id, false)
        }
    };
    let Some(host) = hosts
        .into_iter()
        .find(|host| host.node_id.as_str() == node_id)
    else {
        return v4_not_found(method, "SSH node is not registered", path, request_id);
    };
    let probe = crate::spawn_blocking(move || {
        tofu_resource_fabric::adapters::ssh::discover_configured_host(host.clone())
            .map(|manifest| SshObservation::new(&host, manifest))
    })
    .await;
    let observation = match probe {
        Ok(Ok(manifest)) => manifest,
        Ok(Err(transport_err)) => {
            let (code, detail) = ssh_discovery_transport_problem(&transport_err);
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                code,
                detail,
                path,
                request_id,
            );
        }
        Err(_) => return v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "resource_probe_failed",
            "The SSH discovery did not complete. Check the registered host, pinned key and access.",
            path,
            request_id,
        ),
    };
    let key = SshObservation::key(owner, &observation.manifest.node.id);
    let query = json!({"namespace": SSH_OBSERVATION_NAMESPACE, "key": key, "user_id": owner});
    let record = match routes.query("record.get", json_map(query)).await {
        Ok(record) => record,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(expected_version) = record["version"]
        .as_i64()
        .or_else(|| record.is_null().then_some(0))
    else {
        return v4_storage_problem(
            method,
            &integrity_err("Invalid SSH observation revision"),
            path,
            request_id,
            false,
        );
    };
    let payload = json!({
        "namespace": SSH_OBSERVATION_NAMESPACE, "key": key, "user_id": owner,
        "value": observation, "expected_version": expected_version,
    });
    match routes.command("record.put", json_map(payload), None).await {
        Ok(_) => {
            routes.notify_devices_changed(owner);
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({"rev": rev, "manifest": observation.manifest}),
                request_id,
            )
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

fn ssh_discovery_transport_problem(
    err: &tofu_resource_fabric::adapters::TransportError,
) -> (&'static str, &'static str) {
    use tofu_resource_fabric::adapters::TransportError;
    match err {
        TransportError::ExecutedThenFailed { .. } => (
            "ssh_command_failed",
            "The SSH discovery command failed or returned no recognizable facts. Check the registered host, pinned key and access.",
        ),
        TransportError::Refused { .. } => (
            "ssh_discovery_refused",
            "The SSH discovery was refused before execution. Check the registered host configuration, pinned key and access.",
        ),
        TransportError::NotSent { .. } => (
            "ssh_connection_failed",
            "Could not reach the SSH host before running discovery. Check the registered host, network, pinned key and access.",
        ),
        TransportError::Unknown { .. } => (
            "ssh_discovery_timeout",
            "The SSH discovery did not return a reply (connection dropped or timed out). Check the registered host and network.",
        ),
        TransportError::VersionConflict { .. } => (
            "ssh_version_conflict",
            "Remote file version conflict during SSH discovery.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::ssh_discovery_transport_problem;
    use tofu_resource_fabric::adapters::TransportError;

    #[test]
    fn ssh_discovery_transport_problem_maps_every_variant_distinctly() {
        assert_eq!(
            ssh_discovery_transport_problem(&TransportError::ExecutedThenFailed {
                detail: "exit 127".into(),
            })
            .0,
            "ssh_command_failed"
        );
        assert_eq!(
            ssh_discovery_transport_problem(&TransportError::Refused {
                detail: "bad host".into(),
            })
            .0,
            "ssh_discovery_refused"
        );
        assert_eq!(
            ssh_discovery_transport_problem(&TransportError::NotSent {
                detail: "conn refused".into(),
                retryable: true,
            })
            .0,
            "ssh_connection_failed"
        );
        assert_eq!(
            ssh_discovery_transport_problem(&TransportError::Unknown {
                detail: "eof".into(),
            })
            .0,
            "ssh_discovery_timeout"
        );
        assert_eq!(
            ssh_discovery_transport_problem(&TransportError::VersionConflict {
                current_digest: None,
            })
            .0,
            "ssh_version_conflict"
        );
    }
}
