//! Node resource discovery, protocol negotiation and incremental manifest deltas
//! (`tofu.node-manifest/v1` and `tofu.node-manifest-delta/v1`).
//!
//! Separates:
//! 1. Static facts (hardware, OS, architecture)
//! 2. Runtime facts (installed toolchains, shells)
//! 3. Dynamic state (heartbeat load, active tasks)
//! 4. Resource declarations (roots, models, services)
//! 5. Authorization (NEVER present in a manifest; owned separately by Home grants)
//!
//! Older nodes that omit `protocol.features` are treated as unsupported/unknown
//! for newer features, never inferred as capable. Secrets and credentials are
//! rejected anywhere in a manifest.

use crate::capability::Capability;
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId, ServiceId, WorkspaceId};
use crate::network::reachability::{NetworkObservation, ReachabilityTable};
use crate::network::service_exports::BridgeKind;
use crate::service::Environment;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MANIFEST_TTL_SECONDS: f64 = 300.0;
pub const MANIFEST_SCHEMA: &str = "tofu.node-manifest/v1";
pub const MANIFEST_DELTA_SCHEMA: &str = "tofu.node-manifest-delta/v1";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolFeatures {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_manifest: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_delta: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_observation: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_binding: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_export: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_receipt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_transfer: Option<u32>,
}

impl ProtocolFeatures {
    pub fn supports(&self, feature: &str) -> bool {
        match feature {
            "resource_manifest" => self.resource_manifest.is_some_and(|v| v >= 1),
            "inventory_delta" => self.inventory_delta.is_some_and(|v| v >= 1),
            "network_observation" => self.network_observation.is_some_and(|v| v >= 1),
            "workspace_binding" => self.workspace_binding.is_some_and(|v| v >= 1),
            "service_export" => self.service_export.is_some_and(|v| v >= 1),
            "execution_receipt" => self.execution_receipt.is_some_and(|v| v >= 1),
            "workspace_transfer" => self.workspace_transfer.is_some_and(|v| v >= 1),
            _ => false,
        }
    }

    pub fn full_v1() -> Self {
        Self {
            resource_manifest: Some(1),
            inventory_delta: Some(1),
            network_observation: Some(1),
            workspace_binding: Some(1),
            service_export: Some(1),
            execution_receipt: Some(1),
            workspace_transfer: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolNegotiation {
    pub bridge_version: u32,
    #[serde(default)]
    pub features: ProtocolFeatures,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestNodeKind {
    Home,
    Computer,
    Server,
    SshHost,
    Service,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeIdentityFacts {
    pub id: NodeId,
    pub name: String,
    pub kind: ManifestNodeKind,
    pub platform: String,
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_id: Option<NodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryState {
    Complete,
    Partial,
    Basic,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    Local,
    Native,
    Ssh,
    Service,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryMeta {
    pub generation: u64,
    pub discovery_state: DiscoveryState,
    pub discovery_source: DiscoverySource,
    pub collected_at: f64,
    pub ttl_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceleratorFact {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gib_per_device: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accelerators: Vec<AcceleratorFact>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveredRoot {
    pub id: ResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: String,
    pub access: RootAccess,
    pub filesystem_id: String,
    #[serde(default)]
    pub git_workspace: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_types: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<DiscoveredRoot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolchainFact {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFacts {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toolchains: BTreeMap<String, ToolchainFact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shells: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportedServiceDecl {
    pub service_id: ServiceId,
    pub target: String,
    pub protocol: String,
    pub bridge_kind: BridgeKind,
    #[serde(default = "authorization_required")]
    pub authorization: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reachability: Vec<NetworkObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exported_services: Vec<ExportedServiceDecl>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_refs: Vec<String>,
}

fn authorization_required() -> String {
    "required".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredModel {
    pub resource_id: ResourceId,
    pub service_id: ServiceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(default = "authorization_required")]
    pub authorization: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredService {
    pub service_id: ServiceId,
    pub name: String,
    pub endpoint_ref: String,
    pub protocol: String,
    pub environment: Environment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<ServiceId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkydiveFacts {
    #[serde(default)]
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transports: Vec<String>,
    #[serde(default)]
    pub burst: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub ax_tree: bool,
    #[serde(default)]
    pub overlay: bool,
    #[serde(default)]
    pub esc_abort: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayFact {
    pub id: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionFacts {
    #[serde(default)]
    pub browser: bool,
    #[serde(default)]
    pub browser_cdp: bool,
    #[serde(default)]
    pub desktop: bool,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default)]
    pub gui: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skydive: Option<SkydiveFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<DisplayFact>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_load_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_available_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator_free_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tasks: Option<u64>,
    pub observed_at: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkExportPolicy {
    Disabled,
    DeclaredOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryScope {
    RegisteredResources,
    LocalSystem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryPolicy {
    pub network_export: NetworkExportPolicy,
    pub discovery_scope: DiscoveryScope,
}

impl Default for DiscoveryPolicy {
    fn default() -> Self {
        Self {
            network_export: NetworkExportPolicy::Disabled,
            discovery_scope: DiscoveryScope::RegisteredResources,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeManifest {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolNegotiation>,
    pub node: NodeIdentityFacts,
    pub inventory: InventoryMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<ComputeFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<DeclaredModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<DeclaredService>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction: Option<InteractionFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_state: Option<DynamicState>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub capabilities: BTreeSet<Capability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<DiscoveryPolicy>,
}

/// Token-prefixed provider secret markers that require a left token boundary
/// (so benign hostnames/paths like `disk-01`, `task-runner`, `desk-mac`,
/// `flask-app`, or `kiosk-1` do not false-positive on `sk-`).
const TOKEN_BOUNDED_SECRET_PREFIXES: &[&str] =
    &["sk-ant-", "sk-", "ghp_", "gho_", "github_pat_", "AIza"];

/// Case-sensitive PEM private-key header markers.
const PEM_SECRET_PATTERNS: &[&str] = &[
    "BEGIN PRIVATE KEY",
    "BEGIN RSA PRIVATE KEY",
    "BEGIN OPENSSH PRIVATE KEY",
    "BEGIN EC PRIVATE KEY",
];

/// Case-insensitive credential assignment/header markers requiring a left token boundary.
const CASE_INSENSITIVE_SECRET_MARKERS: &[(&str, &str)] = &[
    ("bearer ", "Bearer "),
    ("api_key=", "api_key="),
    ("apikey=", "apikey="),
    ("password=", "password="),
    ("secret=", "secret="),
];

fn has_left_token_boundary(bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = bytes[start - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-')
}

fn contains_token_bounded(text: &str, needle: &str) -> bool {
    let bytes = text.as_bytes();
    for (pos, _) in text.match_indices(needle) {
        if has_left_token_boundary(bytes, pos) {
            // For `sk-`, require at least one alphanumeric character immediately after the prefix
            // so lone punctuation/flags like `"sk-"` don't false-positive while all real keys do.
            if needle == "sk-" {
                let after = pos + needle.len();
                if bytes.get(after).is_some_and(u8::is_ascii_alphanumeric) {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

pub fn contains_secret_material(text: &str) -> Option<&'static str> {
    for pattern in PEM_SECRET_PATTERNS {
        if text.contains(pattern) {
            return Some(pattern);
        }
    }
    for pattern in TOKEN_BOUNDED_SECRET_PREFIXES {
        if contains_token_bounded(text, pattern) {
            return Some(pattern);
        }
    }
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    for &(needle, label) in CASE_INSENSITIVE_SECRET_MARKERS {
        for (pos, _) in lower.match_indices(needle) {
            if has_left_token_boundary(lower_bytes, pos) {
                return Some(label);
            }
        }
    }
    // Check URL userinfo `://user:pass@` across EVERY URL occurrence, bounding
    // each authority cleanly at path/quote/whitespace/delimiter boundaries so
    // neither later URLs are missed nor adjacent JSON email fields false-positive.
    for (pos, _) in text.match_indices("://") {
        let rest = &text[pos + 3..];
        let auth_end = rest
            .find(['/', '"', '\'', '\\', ' ', '?', '#', '\r', '\n'])
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some((userinfo, _)) = authority.rsplit_once('@') {
            if userinfo.contains(':') {
                return Some("url_credentials");
            }
        }
    }
    None
}

impl NodeManifest {
    pub fn validate(&self) -> Result<()> {
        if self.schema != MANIFEST_SCHEMA {
            return Err(FabricError::new(
                codes::CONTRACT,
                format!(
                    "manifest schema must be {MANIFEST_SCHEMA}, got {:?}",
                    self.schema
                ),
            ));
        }
        if self.node.name.is_empty() || self.node.name.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                "manifest node.name must be 1..=128 bytes",
            ));
        }
        if self.inventory.generation < 1 {
            return Err(FabricError::new(
                codes::INVALID,
                "manifest inventory.generation must be >= 1",
            ));
        }
        if !self.inventory.collected_at.is_finite() || self.inventory.collected_at < 0.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "manifest collected_at must be finite and non-negative",
            ));
        }
        if !self.inventory.ttl_seconds.is_finite() || self.inventory.ttl_seconds < 1.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "manifest ttl_seconds must be finite and >= 1",
            ));
        }
        for model in &self.models {
            if model.authorization != "required" {
                return Err(FabricError::new(
                    codes::UNAUTHORIZED,
                    format!(
                        "declared model {} must set authorization=\"required\"",
                        model.resource_id
                    ),
                ));
            }
        }
        if let Some(network) = &self.network {
            for obs in &network.reachability {
                obs.validate()?;
                if obs.source_node_id != self.node.id {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!(
                            "manifest for {} contains observation claiming source {}",
                            self.node.id, obs.source_node_id
                        ),
                    ));
                }
            }
        }
        // Secret-leakage guard: manifests must NEVER transport credentials or keys.
        let serialized = serde_json::to_string(self).unwrap_or_default();
        if let Some(marker) = contains_secret_material(&serialized) {
            return Err(FabricError::new(
                codes::SECRET_FORBIDDEN,
                format!(
                    "manifest for node {} contains forbidden secret material ({marker})",
                    self.node.id
                ),
            ));
        }
        Ok(())
    }

    pub fn is_expired(&self, now: f64) -> bool {
        if !now.is_finite()
            || !self.inventory.collected_at.is_finite()
            || !self.inventory.ttl_seconds.is_finite()
        {
            return true;
        }
        let expires_at = self.inventory.collected_at + self.inventory.ttl_seconds;
        !expires_at.is_finite() || now > expires_at
    }

    /// Check whether this node explicitly negotiated `feature`.
    /// Older nodes with no `protocol` block return `false`.
    pub fn supports_feature(&self, feature: &str) -> bool {
        self.protocol
            .as_ref()
            .is_some_and(|proto| proto.features.supports(feature))
    }

    pub fn has_toolchain(&self, name: &str) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|rt| rt.toolchains.get(name).is_some_and(|fact| fact.available))
    }

    pub fn has_gpu(&self) -> bool {
        self.compute.as_ref().is_some_and(|c| {
            c.accelerators
                .iter()
                .any(|acc| acc.kind.eq_ignore_ascii_case("gpu") && acc.count > 0)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryDelta {
    pub schema: String,
    pub node_id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    pub base_generation: u64,
    pub generation: u64,
    pub collected_at: f64,
    pub ttl_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_state: Option<DynamicState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_observations: Vec<NetworkObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<BTreeSet<Capability>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_roots: Vec<DiscoveredRoot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_root_ids: Vec<ResourceId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_models: Vec<DeclaredModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_model_ids: Vec<ResourceId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_services: Vec<DeclaredService>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_service_ids: Vec<ServiceId>,
}

impl InventoryDelta {
    pub fn validate(&self) -> Result<()> {
        if self.schema != MANIFEST_DELTA_SCHEMA {
            return Err(FabricError::new(
                codes::CONTRACT,
                format!("delta schema must be {MANIFEST_DELTA_SCHEMA}"),
            ));
        }
        if self.base_generation < 1 || self.generation <= self.base_generation {
            return Err(FabricError::new(
                codes::INVALID,
                "delta generation must be strictly greater than base_generation (>= 1)",
            ));
        }
        if !self.collected_at.is_finite() || self.collected_at < 0.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "delta collected_at must be finite and non-negative",
            ));
        }
        if !self.ttl_seconds.is_finite() || self.ttl_seconds < 1.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "delta ttl_seconds must be finite and >= 1",
            ));
        }
        for obs in &self.network_observations {
            obs.validate()?;
            if obs.source_node_id != self.node_id {
                return Err(FabricError::new(
                    codes::INVALID,
                    "delta network observation source_node_id mismatch",
                ));
            }
        }
        let serialized = serde_json::to_string(self).unwrap_or_default();
        if let Some(marker) = contains_secret_material(&serialized) {
            return Err(FabricError::new(
                codes::SECRET_FORBIDDEN,
                format!(
                    "delta for node {} contains forbidden secret ({marker})",
                    self.node_id
                ),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ManifestMergeOutcome {
    Applied { manifest: Box<NodeManifest> },
    ResyncRequired { reason: String },
}

/// Apply an incremental delta onto an existing manifest.
///
/// Generation gaps, boot_id changes, or older timestamps return
/// `ResyncRequired` so the Home requests a fresh full snapshot instead of
/// corrupting state or letting stale probes win.
pub fn apply_delta(
    current: &NodeManifest,
    delta: &InventoryDelta,
    now: f64,
) -> Result<ManifestMergeOutcome> {
    current.validate()?;
    delta.validate()?;
    if current.node.id != delta.node_id {
        return Err(FabricError::new(
            codes::INVALID,
            format!(
                "delta node_id {} does not match manifest {}",
                delta.node_id, current.node.id
            ),
        ));
    }
    if current.node.boot_id.is_some()
        && delta.boot_id.is_some()
        && current.node.boot_id != delta.boot_id
    {
        return Ok(ManifestMergeOutcome::ResyncRequired {
            reason: "node boot_id changed; full manifest snapshot required".into(),
        });
    }
    if delta.base_generation != current.inventory.generation {
        return Ok(ManifestMergeOutcome::ResyncRequired {
            reason: format!(
                "generation gap: current={} delta.base_generation={}",
                current.inventory.generation, delta.base_generation
            ),
        });
    }
    if delta.collected_at < current.inventory.collected_at {
        return Ok(ManifestMergeOutcome::ResyncRequired {
            reason: "delta collected_at predates current manifest".into(),
        });
    }

    let mut next = current.clone();
    next.inventory.generation = delta.generation;
    next.inventory.collected_at = delta.collected_at;
    next.inventory.ttl_seconds = delta.ttl_seconds;
    if let Some(dynamic) = &delta.dynamic_state {
        let should_update = next
            .dynamic_state
            .as_ref()
            .is_none_or(|prev| dynamic.observed_at >= prev.observed_at);
        if should_update {
            next.dynamic_state = Some(dynamic.clone());
        }
    }
    if let Some(runtime) = &delta.runtime {
        next.runtime = Some(runtime.clone());
    }
    if let Some(caps) = &delta.capabilities {
        next.capabilities = caps.clone();
    }
    if !delta.added_roots.is_empty() || !delta.removed_root_ids.is_empty() {
        let storage = next.storage.get_or_insert_with(StorageFacts::default);
        let removed: BTreeSet<&ResourceId> = delta.removed_root_ids.iter().collect();
        storage.roots.retain(|r| !removed.contains(&r.id));
        for added in &delta.added_roots {
            storage.roots.retain(|r| r.id != added.id);
            storage.roots.push(added.clone());
        }
    }
    if !delta.added_models.is_empty() || !delta.removed_model_ids.is_empty() {
        let removed: BTreeSet<&ResourceId> = delta.removed_model_ids.iter().collect();
        next.models.retain(|m| !removed.contains(&m.resource_id));
        for added in &delta.added_models {
            next.models.retain(|m| m.resource_id != added.resource_id);
            next.models.push(added.clone());
        }
    }
    if !delta.added_services.is_empty() || !delta.removed_service_ids.is_empty() {
        let removed: BTreeSet<&ServiceId> = delta.removed_service_ids.iter().collect();
        next.services.retain(|s| !removed.contains(&s.service_id));
        for added in &delta.added_services {
            next.services.retain(|s| s.service_id != added.service_id);
            next.services.push(added.clone());
        }
    }
    if !delta.network_observations.is_empty() {
        let network = next.network.get_or_insert_with(NetworkFacts::default);
        let mut table = ReachabilityTable::from_observations(&network.reachability, now)?;
        for obs in &delta.network_observations {
            table.ingest(obs.clone(), now)?;
        }
        network.reachability = table.all().into_iter().cloned().collect();
    }

    next.validate()?;
    Ok(ManifestMergeOutcome::Applied {
        manifest: Box::new(next),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_manifest() -> NodeManifest {
        NodeManifest {
            schema: MANIFEST_SCHEMA.into(),
            protocol: Some(ProtocolNegotiation {
                bridge_version: 3,
                features: ProtocolFeatures::full_v1(),
            }),
            node: NodeIdentityFacts {
                id: NodeId::parse("gpu-01").unwrap(),
                name: "GPU 01".into(),
                kind: ManifestNodeKind::Server,
                platform: "linux".into(),
                architecture: "x86_64".into(),
                boot_id: Some("boot-aaa".into()),
                home_id: Some(NodeId::parse("home").unwrap()),
            },
            inventory: InventoryMeta {
                generation: 1,
                discovery_state: DiscoveryState::Complete,
                discovery_source: DiscoverySource::Native,
                collected_at: 1000.0,
                ttl_seconds: 300.0,
            },
            compute: Some(ComputeFacts {
                cpu_cores: Some(32),
                memory_gib: Some(128.0),
                accelerators: vec![AcceleratorFact {
                    kind: "gpu".into(),
                    model: Some("A100".into()),
                    count: 2,
                    memory_gib_per_device: Some(80.0),
                }],
            }),
            storage: None,
            runtime: Some(RuntimeFacts {
                toolchains: BTreeMap::from([(
                    "python".into(),
                    ToolchainFact {
                        available: true,
                        version: Some("3.12".into()),
                    },
                )]),
                shells: vec!["sh".into()],
            }),
            network: None,
            models: Vec::new(),
            services: Vec::new(),
            interaction: None,
            dynamic_state: None,
            capabilities: BTreeSet::new(),
            policy: Some(DiscoveryPolicy::default()),
        }
    }

    #[test]
    fn secret_material_in_manifest_is_rejected() {
        let mut manifest = base_manifest();
        manifest.models.push(DeclaredModel {
            resource_id: ResourceId::parse("gpu-01.llm").unwrap(),
            service_id: ServiceId::parse("local-llm").unwrap(),
            name: Some("sk-live-secret-token-12345".into()),
            protocol: "openai".into(),
            endpoint_ref: Some("http://127.0.0.1:8000/v1".into()),
            models: vec!["qwen".into()],
            context_limit: Some(32768),
            authorization: "required".into(),
        });
        let err = manifest.validate().unwrap_err();
        assert_eq!(err.code, codes::SECRET_FORBIDDEN);
    }

    #[test]
    fn generation_gap_requests_resync() {
        let manifest = base_manifest();
        let delta = InventoryDelta {
            schema: MANIFEST_DELTA_SCHEMA.into(),
            node_id: manifest.node.id.clone(),
            boot_id: Some("boot-aaa".into()),
            base_generation: 3,
            generation: 4,
            collected_at: 1010.0,
            ttl_seconds: 300.0,
            dynamic_state: None,
            runtime: None,
            network_observations: Vec::new(),
            capabilities: None,
            added_roots: Vec::new(),
            removed_root_ids: Vec::new(),
            added_models: Vec::new(),
            removed_model_ids: Vec::new(),
            added_services: Vec::new(),
            removed_service_ids: Vec::new(),
        };
        assert!(matches!(
            apply_delta(&manifest, &delta, 1010.0).unwrap(),
            ManifestMergeOutcome::ResyncRequired { .. }
        ));
    }

    #[test]
    fn legacy_node_without_protocol_does_not_claim_new_features() {
        let mut manifest = base_manifest();
        manifest.protocol = None;
        assert!(!manifest.supports_feature("resource_manifest"));
        assert!(!manifest.supports_feature("service_export"));
    }

    #[test]
    fn secret_material_url_credentials_catches_later_urls_without_email_false_positives() {
        let benign = r#"{"endpoint":"http://127.0.0.1:8000","owner":"ops@example.com"}"#;
        assert_eq!(contains_secret_material(benign), None);

        let bypassed = r#"{"primary":"http://127.0.0.1:8000/v1","fallback":"https://user:pass@secret.host/api"}"#;
        assert_eq!(contains_secret_material(bypassed), Some("url_credentials"));

        let query_email = "https://host:8443/path?email=a@b.com";
        assert_eq!(contains_secret_material(query_email), None);

        // Benign hostnames/paths containing `sk-` substrings must NOT brick discovery.
        for benign in [
            r#"{"node":{"name":"disk-01"},"path":"/srv/task-runner/desk-mac"}"#,
            r#"{"service":"flask-api","host":"kiosk-1.local","note":"risk-free"}"#,
        ] {
            assert_eq!(
                contains_secret_material(benign),
                None,
                "false positive on benign manifest text: {benign}"
            );
        }

        // Real credentials and case-insensitive markers MUST still be caught.
        assert_eq!(
            contains_secret_material(r#"{"token":"sk-live-secret-12345"}"#),
            Some("sk-")
        );
        assert_eq!(
            contains_secret_material(r#"{"token":"sk-ant-api03-abcdef"}"#),
            Some("sk-ant-")
        );
        assert_eq!(
            contains_secret_material(r#"{"auth":"bearer eyJhbGciOi"}"#),
            Some("Bearer ")
        );
        assert_eq!(
            contains_secret_material(r#"{"url":"https://x.test?API_KEY=abc"}"#),
            Some("api_key=")
        );
        assert_eq!(
            contains_secret_material(r#"{"cfg":"PASSWORD=hunter2"}"#),
            Some("password=")
        );
    }

    #[test]
    fn delta_validates_finite_timestamps_and_expired_treats_non_finite_as_expired() {
        let mut manifest = base_manifest();
        assert!(!manifest.is_expired(1200.0));
        assert!(manifest.is_expired(f64::NAN));
        assert!(manifest.is_expired(f64::INFINITY));
        manifest.inventory.collected_at = f64::NAN;
        assert!(manifest.is_expired(1200.0));

        let make_delta = |collected_at: f64, ttl_seconds: f64| InventoryDelta {
            schema: MANIFEST_DELTA_SCHEMA.into(),
            node_id: manifest.node.id.clone(),
            boot_id: Some("boot-aaa".into()),
            base_generation: 1,
            generation: 2,
            collected_at,
            ttl_seconds,
            dynamic_state: None,
            runtime: None,
            network_observations: Vec::new(),
            capabilities: None,
            added_roots: Vec::new(),
            removed_root_ids: Vec::new(),
            added_models: Vec::new(),
            removed_model_ids: Vec::new(),
            added_services: Vec::new(),
            removed_service_ids: Vec::new(),
        };
        assert!(make_delta(f64::NAN, 60.0).validate().is_err());
        assert!(make_delta(f64::INFINITY, 60.0).validate().is_err());
        assert!(make_delta(-1.0, 60.0).validate().is_err());
        assert!(make_delta(1000.0, f64::NAN).validate().is_err());
        assert!(make_delta(1000.0, f64::INFINITY).validate().is_err());
        assert!(make_delta(1000.0, 0.5).validate().is_err());
        assert!(make_delta(1000.0, 60.0).validate().is_ok());
    }
}
