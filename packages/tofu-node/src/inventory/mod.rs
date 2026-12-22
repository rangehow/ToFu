//! Node Resource Manifest assembly, protocol feature negotiation and delta tracking
//! (`contracts/node_manifest_v1.schema.json`).

pub mod hardware;
pub mod network;
pub mod resources;
pub mod runtime;

use crate::host_identity;
use crate::permissions::Permissions;
use crate::util::python_platform;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MANIFEST_TTL_SECONDS: f64 = 300.0;
const RUNTIME_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// Protocol features negotiated on every poll (`AgentRegistration.protocol_features`).
pub fn protocol_features() -> Value {
    let mut features = manifest_protocol_features();
    features["desktop_step"] = json!(2);
    features["desktop_ws"] = json!(1);
    features["desktop_burst"] = json!(1);
    features["desktop_stream"] = json!(1);
    features["desktop_ax_tree"] = json!(1);
    if crate::commands::browser::chromium_available() {
        features["node_browser_cdp"] = json!(1);
    }
    use tofu_resource_fabric::network::public_page::{FEATURE, SITE_FEATURE, STREAM_FEATURE};
    features[FEATURE] = json!(1);
    features[SITE_FEATURE] = json!(1);
    #[cfg(unix)]
    {
        features[STREAM_FEATURE] = json!(1);
        features[tofu_resource_fabric::network::http_service::FEATURE] = json!(1);
        features[tofu_resource_fabric::network::tcp_service::FEATURE] = json!(1);
    }
    #[cfg(not(unix))]
    let _ = STREAM_FEATURE;
    #[cfg(unix)]
    {
        features[tofu_resource_fabric::native_workspace::READ_FEATURE] = json!(1);
        features[tofu_resource_fabric::native_workspace::LIST_FEATURE] = json!(1);
        features[tofu_resource_fabric::native_workspace::MUTATION_FEATURE] = json!(1);
        features[tofu_resource_fabric::native_workspace::UPLOAD_FEATURE] = json!(1);
    }
    #[cfg(target_os = "linux")]
    {
        features[tofu_resource_fabric::native_workspace::EXEC_FEATURE] = json!(1);
        features[tofu_resource_fabric::native_workspace::EXEC_CANCEL_FEATURE] = json!(1);
        features[tofu_resource_fabric::native_workspace::EXEC_SERVICES_FEATURE] =
            json!(tofu_resource_fabric::native_workspace::EXEC_SERVICES_NAMED_HTTP_VERSION);
    }
    features
}

fn manifest_protocol_features() -> Value {
    let mut features = json!({
        "resource_manifest": 1,
        "inventory_delta": 1,
        "network_observation": 1,
        "workspace_binding": 1,
        "service_export": 1,
        "execution_receipt": 1,
    });
    #[cfg(unix)]
    {
        features[tofu_resource_fabric::native_workspace::FEATURE] = json!(1);
    }
    features
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn platform_family() -> &'static str {
    match python_platform() {
        "win32" => "windows",
        "darwin" => "macos",
        _ => "linux",
    }
}

/// Tracks full snapshot vs incremental delta emission across polls of one link.
pub struct InventoryTracker {
    generation: u64,
    sent_snapshot: bool,
    resync_needed: bool,
    last_runtime: Option<Value>,
    last_runtime_at: Option<Instant>,
    last_roots: Value,
    last_models: Value,
    last_services: Value,
    last_network_exports: Vec<Value>,
    last_capabilities: Value,
    compute_cache: Value,
}

pub struct PollFrameInput<'a> {
    pub agent_id: &'a str,
    pub boot_id: &'a str,
    pub permissions: &'a Permissions,
    pub share_roots: &'a [Value],
    pub route: &'a str,
    pub active_tasks: usize,
}

fn removed_resource_ids(previous: &Value, current: &Value, key: &str) -> Vec<Value> {
    let current: std::collections::HashSet<&str> = current
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.get(key).and_then(Value::as_str))
        .collect();
    previous
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.get(key).and_then(Value::as_str))
        .filter(|id| !current.contains(id))
        .map(|id| Value::String(id.into()))
        .collect()
}

impl InventoryTracker {
    pub fn new() -> Self {
        Self {
            generation: 0,
            sent_snapshot: false,
            resync_needed: true,
            last_runtime: None,
            last_runtime_at: None,
            last_roots: Value::Null,
            last_models: Value::Null,
            last_services: Value::Null,
            last_network_exports: Vec::new(),
            last_capabilities: Value::Null,
            compute_cache: hardware::compute_facts(),
        }
    }

    pub fn request_resync(&mut self) {
        self.resync_needed = true;
    }

    fn current_runtime(&mut self) -> Value {
        let stale = self
            .last_runtime_at
            .is_none_or(|t| t.elapsed() >= RUNTIME_REFRESH_INTERVAL);
        if stale || self.last_runtime.is_none() {
            let rt = runtime::runtime_facts();
            self.last_runtime = Some(rt.clone());
            self.last_runtime_at = Some(Instant::now());
            rt
        } else {
            self.last_runtime.clone().unwrap_or_else(|| json!({}))
        }
    }

    /// Populate poll frame fields (`protocol_features`, `dynamic_state`, and
    /// either `manifest`, `manifest_delta`, or neither when unchanged).
    pub fn attach_to_frame(&mut self, frame: &mut Map<String, Value>, input: &PollFrameInput<'_>) {
        let agent_id = input.agent_id;
        let boot_id = input.boot_id;
        let permissions = input.permissions;
        let share_roots = input.share_roots;
        let route = input.route;
        let active_tasks = input.active_tasks;
        let now = unix_now();
        frame.insert("protocol_features".into(), protocol_features());
        let dynamic = hardware::dynamic_state(active_tasks, now);
        frame.insert("dynamic_state".into(), dynamic.clone());
        frame.remove("manifest");
        frame.remove("manifest_delta");
        frame.remove("network_observations");

        let runtime = self.current_runtime();
        let storage = resources::storage_facts(agent_id, share_roots, permissions.allows("write"));
        let node_config = crate::config::load();
        let models = Value::Array(resources::declared_models(&node_config, agent_id));
        let services = Value::Array(resources::declared_services(&node_config));
        let caps = json!(resources::declared_capabilities(
            permissions,
            !models.as_array().is_some_and(Vec::is_empty)
        ));

        let network_exports = network::exported_services(&node_config);
        if !self.sent_snapshot || self.resync_needed || self.last_network_exports != network_exports
        {
            self.generation += 1;
            let network = json!({
                "connection_kind": route,
                "reachability": network::collect_observations(&node_config, agent_id, now, self.generation),
                "exported_services": network_exports,
                "gateway_refs": [],
            });
            let export_policy = if permissions.allows("egress") {
                "declared_only"
            } else {
                "disabled"
            };
            let manifest = json!({
                "schema": "tofu.node-manifest/v1",
                "protocol": {
                    "bridge_version": crate::contract::protocol_version(),
                    "features": manifest_protocol_features(),
                },
                "node": {
                    "id": agent_id,
                    "name": host_identity::hostname(),
                    "kind": "server",
                    "platform": platform_family(),
                    "architecture": std::env::consts::ARCH,
                    "boot_id": boot_id,
                },
                "inventory": {
                    "generation": self.generation,
                    "discovery_state": "complete",
                    "discovery_source": "native",
                    "collected_at": now,
                    "ttl_seconds": MANIFEST_TTL_SECONDS,
                },
                "compute": self.compute_cache,
                "storage": storage,
                "runtime": runtime,
                "network": network,
                "models": models,
                "services": services,
                "interaction": resources::interaction_facts(permissions),
                "dynamic_state": dynamic,
                "capabilities": caps,
                "policy": {
                    "network_export": export_policy,
                    "discovery_scope": "registered_resources",
                },
            });
            self.last_roots = storage;
            self.last_models = models;
            self.last_services = services;
            self.last_network_exports = network_exports;
            self.last_capabilities = caps;
            self.sent_snapshot = true;
            self.resync_needed = false;
            frame.insert("manifest".into(), manifest);
            return;
        }

        let changed = storage != self.last_roots
            || models != self.last_models
            || services != self.last_services
            || caps != self.last_capabilities;
        if changed {
            let base_gen = self.generation;
            self.generation += 1;
            let observations =
                network::collect_observations(&node_config, agent_id, now, self.generation);
            let mut delta = Map::new();
            delta.insert("schema".into(), json!("tofu.node-manifest-delta/v1"));
            delta.insert("node_id".into(), json!(agent_id));
            delta.insert("boot_id".into(), json!(boot_id));
            delta.insert("base_generation".into(), json!(base_gen));
            delta.insert("generation".into(), json!(self.generation));
            delta.insert("collected_at".into(), json!(now));
            delta.insert("ttl_seconds".into(), json!(MANIFEST_TTL_SECONDS));
            delta.insert("dynamic_state".into(), dynamic);
            delta.insert("runtime".into(), runtime);
            delta.insert("capabilities".into(), caps.clone());
            if !observations.is_empty() {
                delta.insert("network_observations".into(), Value::Array(observations));
            }
            let removed_roots =
                removed_resource_ids(&self.last_roots["roots"], &storage["roots"], "id");
            let removed_models = removed_resource_ids(&self.last_models, &models, "resource_id");
            let removed_services =
                removed_resource_ids(&self.last_services, &services, "service_id");
            if !removed_roots.is_empty() {
                delta.insert("removed_root_ids".into(), Value::Array(removed_roots));
            }
            if !removed_models.is_empty() {
                delta.insert("removed_model_ids".into(), Value::Array(removed_models));
            }
            if !removed_services.is_empty() {
                delta.insert("removed_service_ids".into(), Value::Array(removed_services));
            }
            if let Some(roots) = storage.get("roots").and_then(Value::as_array) {
                delta.insert("added_roots".into(), Value::Array(roots.clone()));
            }
            if let Some(m) = models.as_array() {
                delta.insert("added_models".into(), Value::Array(m.clone()));
            }
            if let Some(s) = services.as_array() {
                delta.insert("added_services".into(), Value::Array(s.clone()));
            }
            self.last_roots = storage;
            self.last_models = models;
            self.last_services = services;
            self.last_capabilities = caps;
            frame.insert("manifest_delta".into(), Value::Object(delta));
        }
    }
}

impl Default for InventoryTracker {
    fn default() -> Self {
        Self::new()
    }
}
