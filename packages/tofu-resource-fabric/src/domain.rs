//! The resource model: Node, Resource, Capability, AccessPath, Grant.
//!
//! A node is an execution environment that offers one or more authorized
//! resources; it is not "the machine where a client happens to be installed".
//! The same host may expose a native node, an SSH path and a model service at
//! once. Resources are the unit of placement and permission; grants are
//! explicit owner decisions and are never derived from what a node reports.

use crate::access::{support, AccessKind, AccessPath, Health};
use crate::capability::{Capability, MODEL_INVOKE, MODEL_SERVE, SERVICE_INVOKE};
use crate::error::{codes, FabricError, Result};
use crate::ids::{GrantId, NodeId, ResourceId, ServiceId};
use crate::path::{component_prefix_covers, normalize_relative, RootPath};
use crate::service::ServiceEntry;
use crate::workspace::DistributedWorkspace;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRole {
    /// The Home: conversation, task and permission authority.
    Home,
    /// Runs Agent decisions and tools.
    Control,
    /// Provides files, terminals and project toolchains.
    Execution,
    /// Provides model inference.
    Model,
    /// Provides a network service without host filesystem access.
    Service,
    /// Stores durable files.
    Storage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceScope {
    /// Only roots the owner registered for this node.
    RegisteredRoots,
    /// The node may advertise any path; grants still bound what is usable.
    AnyPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodePolicy {
    pub workspace_scope: WorkspaceScope,
    pub default_access: DefaultAccess,
}

impl Default for NodePolicy {
    fn default() -> Self {
        Self {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: DefaultAccess::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Workspace,
    ModelService,
    Compute,
    Service,
    Browser,
    Terminal,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::ModelService => "model_service",
            Self::Compute => "compute",
            Self::Service => "service",
            Self::Browser => "browser",
            Self::Terminal => "terminal",
        }
    }

    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Workspace => 0,
            Self::ModelService => 1,
            Self::Compute => 2,
            Self::Service => 3,
            Self::Browser => 4,
            Self::Terminal => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRoot {
    pub root: RootPath,
    /// Identity of the underlying storage. Two nodes sharing one DolphinFS/NFS
    /// mount use the same value and are not independent copies.
    pub filesystem_id: String,
    #[serde(default)]
    pub read_only: bool,
}

pub(crate) const MAX_FILESYSTEM_ID_BYTES: usize = 128;

impl WorkspaceRoot {
    pub fn validate(&self) -> Result<()> {
        if self.filesystem_id.is_empty() || self.filesystem_id.len() > MAX_FILESYSTEM_ID_BYTES {
            return Err(FabricError::new(
                codes::INVALID,
                "filesystem_id must be 1..=128 bytes",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelService {
    pub service_id: ServiceId,
    /// Registered endpoint or endpoint reference; never a credential.
    pub endpoint_ref: String,
    #[serde(default)]
    pub protocols: BTreeSet<String>,
    #[serde(default)]
    pub models: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
}

impl ModelService {
    pub fn validate(&self) -> Result<()> {
        if self.endpoint_ref.is_empty() || self.endpoint_ref.len() > 2048 {
            return Err(FabricError::new(
                codes::INVALID,
                "model service endpoint_ref must be 1..=2048 bytes",
            ));
        }
        for value in self.protocols.iter().chain(self.models.iter()) {
            if value.is_empty() || value.len() > 256 || value.bytes().any(|b| b == 0 || b < 0x20) {
                return Err(FabricError::new(
                    codes::INVALID,
                    "model service protocol/model names must be 1..=256 printable bytes",
                ));
            }
        }
        if let Some(reference) = &self.credential_ref {
            if reference.is_empty() || reference.len() > 256 {
                return Err(FabricError::new(
                    codes::INVALID,
                    "credential_ref must be 1..=256 bytes",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeResource {
    #[serde(default)]
    pub accelerators: BTreeSet<String>,
    #[serde(default)]
    pub labels: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceBinding {
    pub service_id: ServiceId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserResource {
    pub browser_id: String,
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
}

/// A concrete resource on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub id: ResourceId,
    pub node_id: NodeId,
    pub kind: ResourceKind,
    pub name: String,
    /// What the node reports it can do.
    #[serde(default)]
    pub declared: BTreeSet<Capability>,
    /// What is actually available now (offline nodes advertise nothing).
    #[serde(default)]
    pub available: BTreeSet<Capability>,
    pub health: Health,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceRoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_service: Option<ModelService>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<ComputeResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserResource>,
}

impl Resource {
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("resource {} name must be 1..=128 bytes", self.id),
            ));
        }
        let blocks = [
            self.workspace.is_some(),
            self.model_service.is_some(),
            self.compute.is_some(),
            self.service.is_some(),
            self.browser.is_some(),
        ];
        let expected = match self.kind {
            ResourceKind::Workspace => [true, false, false, false, false],
            ResourceKind::ModelService => [false, true, false, false, false],
            ResourceKind::Compute => [false, false, true, false, false],
            ResourceKind::Service => [false, false, false, true, false],
            ResourceKind::Browser => [false, false, false, false, true],
            ResourceKind::Terminal => [false, false, false, false, false],
        };
        if blocks != expected {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "resource {} of kind {} has the wrong resource block",
                    self.id,
                    self.kind.as_str()
                ),
            ));
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate()?;
            if !self
                .declared
                .iter()
                .any(|capability| capability.as_str().starts_with("workspace."))
            {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!(
                        "workspace resource {} declares no workspace capability",
                        self.id
                    ),
                ));
            }
            if !self.declared.contains(&crate::capability::capability(
                crate::capability::WORKSPACE_READ,
            )) {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("workspace resource {} must declare workspace.read", self.id),
                ));
            }
            if workspace.read_only
                && self.declared.contains(&crate::capability::capability(
                    crate::capability::WORKSPACE_WRITE,
                ))
            {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("read-only workspace {} declares workspace.write", self.id),
                ));
            }
        }
        if let Some(model) = &self.model_service {
            model.validate()?;
            if !self
                .declared
                .contains(&crate::capability::capability(MODEL_SERVE))
                && !self
                    .declared
                    .contains(&crate::capability::capability(MODEL_INVOKE))
            {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("model service {} declares no model capability", self.id),
                ));
            }
        }
        if self.service.is_some()
            && !self
                .declared
                .contains(&crate::capability::capability(SERVICE_INVOKE))
            && !self
                .declared
                .contains(&crate::capability::capability(MODEL_INVOKE))
        {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "service resource {} declares no service capability",
                    self.id
                ),
            ));
        }
        Ok(())
    }

    pub fn is_workspace(&self) -> bool {
        self.kind == ResourceKind::Workspace
    }

    pub fn workspace_root(&self) -> Option<&WorkspaceRoot> {
        self.workspace.as_ref()
    }

    pub fn is_read_only(&self) -> bool {
        self.workspace
            .as_ref()
            .is_some_and(|workspace| workspace.read_only)
    }

    pub fn model_service(&self) -> Option<&ModelService> {
        self.model_service.as_ref()
    }
}

/// A node: one execution environment offering resources through access paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: NodeId,
    pub name: String,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    #[serde(default)]
    pub roles: BTreeSet<NodeRole>,
    pub access: Vec<AccessPath>,
    #[serde(default)]
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub policy: NodePolicy,
}

impl Node {
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("node {} name must be 1..=128 bytes", self.id),
            ));
        }
        if self.access.is_empty() {
            return Err(FabricError::new(
                codes::INVALID,
                format!("node {} has no access path", self.id),
            ));
        }
        let mut kinds = BTreeSet::new();
        let mut access_ids = BTreeSet::new();
        for path in &self.access {
            path.validate()?;
            if !access_ids.insert(path.id.clone()) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("node {} repeats access path {}", self.id, path.id),
                ));
            }
            kinds.insert(path.kind);
        }
        for resource in &self.resources {
            if resource.node_id != self.id {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!(
                        "resource {} names node {}, not its owner {}",
                        resource.id, resource.node_id, self.id
                    ),
                ));
            }
            resource.validate()?;
        }
        if !self.roles.is_empty() && self.is_home() && !kinds.contains(&AccessKind::Local) {
            return Err(FabricError::new(
                codes::INVALID,
                format!("Home node {} must have a local access path", self.id),
            ));
        }
        Ok(())
    }

    pub fn is_home(&self) -> bool {
        self.roles.contains(&NodeRole::Home)
    }

    pub fn is_reachable(&self) -> bool {
        self.access.iter().any(AccessPath::is_usable)
    }

    pub fn usable_access(&self) -> Vec<&AccessPath> {
        let mut paths: Vec<&AccessPath> = self.access.iter().filter(|p| p.is_usable()).collect();
        paths.sort_by_key(|path| (path.kind.preference(), path.id.as_str().to_string()));
        paths
    }

    pub fn find_access(&self, id: &crate::ids::AccessId) -> Option<&AccessPath> {
        self.access.iter().find(|path| &path.id == id)
    }

    pub fn supports_kind(&self, kind: AccessKind) -> bool {
        self.access.iter().any(|path| path.kind == kind)
    }

    pub fn health(&self) -> Health {
        if self
            .access
            .iter()
            .any(|path| path.health == Health::Healthy && path.is_usable())
        {
            Health::Healthy
        } else if self
            .access
            .iter()
            .any(|path| path.health == Health::Degraded && path.is_usable())
        {
            Health::Degraded
        } else if self.access.is_empty() {
            Health::Unknown
        } else {
            Health::Offline
        }
    }

    /// Capabilities reachable through at least one usable access path, before
    /// owner grants are applied.
    pub fn access_capabilities(&self) -> BTreeSet<Capability> {
        let mut out = BTreeSet::new();
        for path in self.access.iter().filter(|path| path.is_usable()) {
            for capability in crate::capability::KNOWN
                .iter()
                .map(|name| crate::capability::capability(name))
            {
                if support(path.kind, &capability).is_possible() {
                    out.insert(capability);
                }
            }
        }
        out
    }
}

/// An explicit owner grant. Grants are independent of what a node reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: GrantId,
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub capabilities: BTreeSet<Capability>,
    /// Workspace-relative directory prefix; empty means the whole resource.
    #[serde(default)]
    pub path_prefix: String,
    /// Absolute expiry in seconds since the Unix epoch; absent means no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub revoked: bool,
}

impl Grant {
    pub fn validate(&self) -> Result<()> {
        normalize_relative(&self.path_prefix)?;
        if let Some(expires_at) = self.expires_at {
            if !expires_at.is_finite() || expires_at < 0.0 {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("grant {} has an invalid expiry", self.id),
                ));
            }
        }
        if self.capabilities.is_empty() {
            return Err(FabricError::new(
                codes::INVALID,
                format!("grant {} grants no capability", self.id),
            ));
        }
        Ok(())
    }

    pub fn active(&self, now: f64) -> bool {
        !self.revoked && self.expires_at.is_none_or(|expiry| expiry > now)
    }

    pub fn covers(&self, relative: &str) -> Result<bool> {
        component_prefix_covers(&self.path_prefix, relative)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeRecord {
    pub node_id: NodeId,
    pub name: String,
}

/// A normalized, ephemeral snapshot of the Home's resources.
///
/// This is a projection, not a second registry: the builder in `inventory`
/// consumes the existing node/model-service/SSH read models, and nothing here
/// is persisted. Durable identity stays with the owning registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub home: HomeRecord,
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub grants: Vec<Grant>,
    #[serde(default)]
    pub workspaces: Vec<DistributedWorkspace>,
    #[serde(default)]
    pub services: Vec<ServiceEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifests: Vec<crate::discovery::NodeManifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_observations: Vec<crate::network::NetworkObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_exports: Vec<crate::network::NetworkServiceExport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_network_grants: Vec<crate::network::TaskNetworkGrant>,
}

impl Inventory {
    pub fn validate(&self) -> Result<()> {
        if self.nodes.is_empty() {
            return Err(FabricError::new(codes::INVALID, "inventory has no nodes"));
        }
        let mut nodes: BTreeMap<&NodeId, &Node> = BTreeMap::new();
        for node in &self.nodes {
            node.validate()?;
            if nodes.insert(&node.id, node).is_some() {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate node {}", node.id),
                ));
            }
        }
        let home = nodes.get(&self.home.node_id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_NODE,
                format!("Home node {} is not in the inventory", self.home.node_id),
            )
        })?;
        if !home.is_home() {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "node {} is named Home but lacks the home role",
                    self.home.node_id
                ),
            ));
        }
        if !home.supports_kind(AccessKind::Local) {
            return Err(FabricError::new(
                codes::INVALID,
                "the Home node must expose its local access path",
            ));
        }

        let mut resources: BTreeMap<&ResourceId, (&NodeId, &Resource)> = BTreeMap::new();
        for node in &self.nodes {
            for resource in &node.resources {
                if let Some((owner, _)) = resources.insert(&resource.id, (&node.id, resource)) {
                    return Err(FabricError::new(
                        codes::DUPLICATE,
                        format!(
                            "resource {} is declared by both {} and {}",
                            resource.id, owner, node.id
                        ),
                    ));
                }
            }
        }

        let mut grant_ids = BTreeSet::new();
        for grant in &self.grants {
            grant.validate()?;
            if !grant_ids.insert(&grant.id) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate grant {}", grant.id),
                ));
            }
            let Some((node_id, resource)) = resources.get(&grant.resource_id) else {
                return Err(FabricError::new(
                    codes::UNKNOWN_RESOURCE,
                    format!(
                        "grant {} names unknown resource {}",
                        grant.id, grant.resource_id
                    ),
                ));
            };
            if *node_id != &grant.node_id {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!(
                        "grant {} names node {} but resource {} lives on {}",
                        grant.id, grant.node_id, grant.resource_id, node_id
                    ),
                ));
            }
            if !grant.path_prefix.is_empty() && !resource.is_workspace() {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!(
                        "grant {} scopes a non-workspace resource {} by path",
                        grant.id, grant.resource_id
                    ),
                ));
            }
        }

        let mut workspace_ids = BTreeSet::new();
        for workspace in &self.workspaces {
            workspace.validate()?;
            if !workspace_ids.insert(&workspace.id) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate workspace {}", workspace.id),
                ));
            }
            for binding in &workspace.bindings {
                let Some((node_id, resource)) = resources.get(&binding.resource_id) else {
                    return Err(FabricError::new(
                        codes::UNKNOWN_RESOURCE,
                        format!(
                            "workspace {} binds unknown resource {}",
                            workspace.id, binding.resource_id
                        ),
                    ));
                };
                if *node_id != &binding.node_id {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!(
                            "workspace {} says resource {} is on {} but it is on {}",
                            workspace.id, binding.resource_id, binding.node_id, node_id
                        ),
                    ));
                }
                if !resource.is_workspace() {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!(
                            "workspace {} binds non-workspace resource {}",
                            workspace.id, binding.resource_id
                        ),
                    ));
                }
                if binding.mode == crate::workspace::WorkspaceMode::ReadWrite
                    && resource.is_read_only()
                {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!(
                            "workspace {} requests write access to read-only resource {}",
                            workspace.id, binding.resource_id
                        ),
                    ));
                }
            }
        }

        for service in &self.services {
            if !nodes.contains_key(&service.node_id) {
                return Err(FabricError::new(
                    codes::UNKNOWN_NODE,
                    format!(
                        "service {} names unknown node {}",
                        service.id, service.node_id
                    ),
                ));
            }
            if let Some(workspace_id) = &service.workspace_id {
                if !workspace_ids.contains(workspace_id) {
                    return Err(FabricError::new(
                        codes::UNKNOWN_WORKSPACE,
                        format!(
                            "service {} names unknown workspace {}",
                            service.id, workspace_id
                        ),
                    ));
                }
            }
        }

        crate::service::validate_services(&self.services)?;

        let mut manifest_nodes = BTreeSet::new();
        for manifest in &self.manifests {
            manifest.validate()?;
            if !manifest_nodes.insert(&manifest.node.id) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate manifest for node {}", manifest.node.id),
                ));
            }
        }
        for obs in &self.network_observations {
            obs.validate()?;
        }
        let mut export_ids = BTreeSet::new();
        for export in &self.network_exports {
            export.validate()?;
            if !export_ids.insert(&export.id) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate network export {}", export.id),
                ));
            }
        }
        let mut task_grant_ids = BTreeSet::new();
        for grant in &self.task_network_grants {
            grant.validate()?;
            if !task_grant_ids.insert(&grant.id) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate task network grant {}", grant.id),
                ));
            }
        }
        Ok(())
    }

    pub fn manifest(&self, id: &NodeId) -> Option<&crate::discovery::NodeManifest> {
        self.manifests.iter().find(|m| &m.node.id == id)
    }

    pub fn node(&self, id: &NodeId) -> Option<&Node> {
        self.nodes.iter().find(|node| &node.id == id)
    }

    pub fn resource(&self, id: &ResourceId) -> Option<(&Node, &Resource)> {
        for node in &self.nodes {
            if let Some(resource) = node.resources.iter().find(|resource| &resource.id == id) {
                return Some((node, resource));
            }
        }
        None
    }

    pub fn workspace(&self, id: &crate::ids::WorkspaceId) -> Option<&DistributedWorkspace> {
        self.workspaces.iter().find(|workspace| &workspace.id == id)
    }

    pub fn service(&self, id: &ServiceId) -> Option<&ServiceEntry> {
        self.services.iter().find(|service| &service.id == id)
    }

    /// Union of active **whole-resource** grants. A path-scoped grant is
    /// deliberately excluded: treating it as resource-wide would leak the
    /// capability outside its prefix. Revoking every grant empties this set
    /// regardless of how many access paths remain.
    pub fn granted_capabilities(&self, resource_id: &ResourceId, now: f64) -> BTreeSet<Capability> {
        let mut out = BTreeSet::new();
        for grant in &self.grants {
            if &grant.resource_id == resource_id
                && grant.active(now)
                && grant.path_prefix.is_empty()
            {
                out.extend(grant.capabilities.iter().cloned());
            }
        }
        out
    }

    pub fn granted_capabilities_for_path(
        &self,
        resource: &Resource,
        relative: &str,
        now: f64,
    ) -> Result<BTreeSet<Capability>> {
        let mut out = BTreeSet::new();
        for grant in &self.grants {
            if grant.resource_id == resource.id && grant.active(now) && grant.covers(relative)? {
                out.extend(grant.capabilities.iter().cloned());
            }
        }
        Ok(out)
    }

    /// `declared ∩ granted ∩ available`, before access-path feasibility.
    pub fn effective_capabilities(&self, resource: &Resource, now: f64) -> BTreeSet<Capability> {
        let granted = self.granted_capabilities(&resource.id, now);
        resource
            .declared
            .intersection(&granted)
            .filter(|capability| resource.available.contains(*capability))
            .cloned()
            .collect()
    }

    /// The capabilities the Agent can actually use right now: the effective
    /// set further intersected with every usable access path's matrix.
    pub fn usable_capabilities(&self, resource: &Resource, now: f64) -> BTreeSet<Capability> {
        let effective = self.effective_capabilities(resource, now);
        let node = self.node(&resource.node_id);
        let Some(node) = node else {
            return BTreeSet::new();
        };
        let mut out = BTreeSet::new();
        for capability in effective {
            if node
                .access
                .iter()
                .filter(|path| path.is_usable())
                .any(|path| support(path.kind, &capability).is_possible())
            {
                out.insert(capability);
            }
        }
        out
    }

    pub fn usable_capabilities_for_path(
        &self,
        resource: &Resource,
        relative: &str,
        now: f64,
    ) -> Result<BTreeSet<Capability>> {
        let declared = &resource.declared;
        let available = &resource.available;
        let granted = self.granted_capabilities_for_path(resource, relative, now)?;
        let effective: BTreeSet<Capability> = declared
            .intersection(&granted)
            .filter(|capability| available.contains(*capability))
            .cloned()
            .collect();
        let node = self.node(&resource.node_id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_NODE,
                format!("resource {} has no node", resource.id),
            )
        })?;
        let mut out = BTreeSet::new();
        for capability in effective {
            if node
                .access
                .iter()
                .filter(|path| path.is_usable())
                .any(|path| support(path.kind, &capability).is_possible())
            {
                out.insert(capability);
            }
        }
        Ok(out)
    }

    /// Resources with the given kind on reachable nodes.
    pub fn resources_of_kind(&self, kind: ResourceKind) -> Vec<(&Node, &Resource)> {
        let mut out = Vec::new();
        for node in &self.nodes {
            for resource in &node.resources {
                if resource.kind == kind {
                    out.push((node, resource));
                }
            }
        }
        out
    }

    /// Build deterministic `BTreeMap` indices over nodes, resources, grants,
    /// and workspaces so capability checks and placement queries avoid O(N+G)
    /// linear scans per candidate.
    pub fn index(&self) -> InventoryIndex<'_> {
        InventoryIndex::new(self)
    }

    /// All resources reachable through a registered access path.
    pub fn reachable_resources(&self) -> Vec<(&Node, &Resource)> {
        let mut out = Vec::new();
        for node in &self.nodes {
            if !node.is_reachable() {
                continue;
            }
            for resource in &node.resources {
                out.push((node, resource));
            }
        }
        out
    }
}

/// Deterministic borrowed index over an [`Inventory`] giving O(log N) node,
/// resource, workspace, and per-resource grant lookups.
pub struct InventoryIndex<'a> {
    inventory: &'a Inventory,
    nodes_by_id: BTreeMap<&'a NodeId, usize>,
    resources_by_id: BTreeMap<&'a ResourceId, (usize, usize)>,
    resources_by_kind: [Vec<(usize, usize)>; 6],
    grants_by_resource: BTreeMap<&'a ResourceId, Vec<usize>>,
    workspaces_by_id: BTreeMap<&'a crate::ids::WorkspaceId, usize>,
}

impl<'a> InventoryIndex<'a> {
    pub fn new(inventory: &'a Inventory) -> Self {
        let mut nodes_by_id = BTreeMap::new();
        let mut resources_by_id = BTreeMap::new();
        let mut resources_by_kind: [Vec<(usize, usize)>; 6] = Default::default();
        for (node_idx, node) in inventory.nodes.iter().enumerate() {
            nodes_by_id.entry(&node.id).or_insert(node_idx);
            for (res_idx, resource) in node.resources.iter().enumerate() {
                resources_by_id
                    .entry(&resource.id)
                    .or_insert((node_idx, res_idx));
                resources_by_kind[resource.kind.index()].push((node_idx, res_idx));
            }
        }
        let mut grants_by_resource: BTreeMap<&'a ResourceId, Vec<usize>> = BTreeMap::new();
        for (grant_idx, grant) in inventory.grants.iter().enumerate() {
            grants_by_resource
                .entry(&grant.resource_id)
                .or_default()
                .push(grant_idx);
        }
        let mut workspaces_by_id = BTreeMap::new();
        for (ws_idx, ws) in inventory.workspaces.iter().enumerate() {
            workspaces_by_id.entry(&ws.id).or_insert(ws_idx);
        }
        Self {
            inventory,
            nodes_by_id,
            resources_by_id,
            resources_by_kind,
            grants_by_resource,
            workspaces_by_id,
        }
    }

    pub fn inventory(&self) -> &'a Inventory {
        self.inventory
    }

    pub fn node(&self, id: &NodeId) -> Option<&'a Node> {
        self.nodes_by_id
            .get(id)
            .map(|&idx| &self.inventory.nodes[idx])
    }

    pub fn resource(&self, id: &ResourceId) -> Option<(&'a Node, &'a Resource)> {
        self.resources_by_id.get(id).map(|&(node_idx, res_idx)| {
            let node = &self.inventory.nodes[node_idx];
            (node, &node.resources[res_idx])
        })
    }

    pub fn workspace(&self, id: &crate::ids::WorkspaceId) -> Option<&'a DistributedWorkspace> {
        self.workspaces_by_id
            .get(id)
            .map(|&idx| &self.inventory.workspaces[idx])
    }

    pub(crate) fn resources_of_kind(
        &self,
        kind: ResourceKind,
    ) -> impl Iterator<Item = (&'a Node, &'a Resource)> + '_ {
        self.resources_by_kind[kind.index()]
            .iter()
            .map(|&(node_idx, res_idx)| {
                let node = &self.inventory.nodes[node_idx];
                (node, &node.resources[res_idx])
            })
    }

    pub fn granted_capabilities(&self, resource_id: &ResourceId, now: f64) -> BTreeSet<Capability> {
        let mut out = BTreeSet::new();
        if let Some(indices) = self.grants_by_resource.get(resource_id) {
            for &idx in indices {
                let grant = &self.inventory.grants[idx];
                if grant.active(now) && grant.path_prefix.is_empty() {
                    out.extend(grant.capabilities.iter().cloned());
                }
            }
        }
        out
    }

    pub fn granted_capabilities_for_path(
        &self,
        resource: &Resource,
        relative: &str,
        now: f64,
    ) -> Result<BTreeSet<Capability>> {
        let mut out = BTreeSet::new();
        if let Some(indices) = self.grants_by_resource.get(&resource.id) {
            for &idx in indices {
                let grant = &self.inventory.grants[idx];
                if grant.active(now) && grant.covers(relative)? {
                    out.extend(grant.capabilities.iter().cloned());
                }
            }
        }
        Ok(out)
    }

    pub fn usable_capabilities_on_node(
        &self,
        node: &Node,
        resource: &Resource,
        now: f64,
    ) -> BTreeSet<Capability> {
        let granted = self.granted_capabilities(&resource.id, now);
        let mut out = BTreeSet::new();
        for capability in resource.declared.intersection(&granted) {
            if resource.available.contains(capability)
                && node
                    .access
                    .iter()
                    .filter(|path| path.is_usable())
                    .any(|path| support(path.kind, capability).is_possible())
            {
                out.insert(capability.clone());
            }
        }
        out
    }

    pub fn usable_capabilities(&self, resource: &Resource, now: f64) -> BTreeSet<Capability> {
        let Some(node) = self.node(&resource.node_id) else {
            return BTreeSet::new();
        };
        self.usable_capabilities_on_node(node, resource, now)
    }

    pub fn usable_capabilities_for_path_on_node(
        &self,
        node: &Node,
        resource: &Resource,
        relative: &str,
        now: f64,
    ) -> Result<BTreeSet<Capability>> {
        let granted = self.granted_capabilities_for_path(resource, relative, now)?;
        let mut out = BTreeSet::new();
        for capability in resource.declared.intersection(&granted) {
            if resource.available.contains(capability)
                && node
                    .access
                    .iter()
                    .filter(|path| path.is_usable())
                    .any(|path| support(path.kind, capability).is_possible())
            {
                out.insert(capability.clone());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::WORKSPACE_READ;
    use crate::test_support::{fixture_inventory, now};

    #[test]
    fn effective_capabilities_are_the_three_way_intersection() {
        let inventory = fixture_inventory();
        let (_, backend) = inventory
            .resource(&ResourceId::parse("backend").unwrap())
            .unwrap();
        let caps = inventory.effective_capabilities(backend, now());
        assert!(caps.contains(&crate::capability::capability(
            crate::capability::WORKSPACE_READ
        )));
        assert!(!caps.contains(&crate::capability::capability(
            crate::capability::WORKSPACE_WRITE
        )));
    }

    #[test]
    fn access_matrix_removes_gui_from_an_ssh_only_resource() {
        let inventory = fixture_inventory();
        let (_, backend) = inventory
            .resource(&ResourceId::parse("backend").unwrap())
            .unwrap();
        let usable = inventory.usable_capabilities(backend, now());
        assert!(!usable.contains(&crate::capability::capability(
            crate::capability::WORKSPACE_GUI
        )));
        assert!(usable.contains(&crate::capability::capability(
            crate::capability::WORKSPACE_READ
        )));
    }

    #[test]
    fn a_path_scoped_grant_never_becomes_resource_wide() {
        let mut inventory = fixture_inventory();
        for grant in &mut inventory.grants {
            if grant.resource_id.as_str() == "backend" {
                grant.revoked = true;
            }
        }
        inventory.grants.push(Grant {
            id: GrantId::parse("grant-backend-src").unwrap(),
            node_id: NodeId::parse("backend-server").unwrap(),
            resource_id: ResourceId::parse("backend").unwrap(),
            capabilities: BTreeSet::from([crate::capability::capability(WORKSPACE_READ)]),
            path_prefix: "src".into(),
            expires_at: None,
            revoked: false,
        });
        let (_, backend) = inventory
            .resource(&ResourceId::parse("backend").unwrap())
            .unwrap();
        assert!(inventory.effective_capabilities(backend, now()).is_empty());
        assert!(!inventory
            .usable_capabilities(backend, now())
            .contains(&crate::capability::capability(WORKSPACE_READ)));
        assert!(inventory
            .usable_capabilities_for_path(backend, "src/main.py", now())
            .unwrap()
            .contains(&crate::capability::capability(WORKSPACE_READ)));
        assert!(inventory
            .usable_capabilities_for_path(backend, "tests/main.py", now())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn validation_refuses_write_access_to_a_read_only_resource() {
        let mut inventory = fixture_inventory();
        let resource = inventory.nodes[3].resources[0].workspace.as_mut().unwrap();
        resource.read_only = true;
        inventory.workspaces[0].bindings[2].mode = crate::workspace::WorkspaceMode::ReadWrite;
        let error = inventory.validate().unwrap_err();
        assert_eq!(error.code, codes::INVALID);
        assert!(error.message.contains("read-only"));
    }

    #[test]
    fn validation_refuses_a_service_on_an_unknown_node() {
        let mut inventory = fixture_inventory();
        inventory.services.push(crate::service::ServiceEntry {
            id: ServiceId::parse("ghost").unwrap(),
            node_id: NodeId::parse("ghost").unwrap(),
            workspace_id: None,
            endpoint_ref: None,
            protocol: "http".into(),
            environment: crate::service::Environment::Test,
            revision: None,
            health: crate::access::Health::Healthy,
            dependencies: Vec::new(),
        });
        let error = inventory.validate().unwrap_err();
        assert_eq!(error.code, codes::UNKNOWN_NODE);
    }

    #[test]
    fn validation_refuses_a_workspace_bound_to_a_foreign_node() {
        let mut inventory = fixture_inventory();
        inventory.workspaces[0].bindings[0].node_id = NodeId::parse("ghost").unwrap();
        let error = inventory.validate().unwrap_err();
        assert_eq!(error.code, codes::INVALID);
    }
}
