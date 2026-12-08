//! Projection of the existing registries into one normalized inventory.
//!
//! This is the boundary the design calls `inventory.py`: a *projection*, not a
//! second registry. Native nodes come from the desktop node registry, SSH hosts
//! from the owner's explicit host registrations, model services from model
//! routing, and the Home's own roots from the local project configuration. The
//! builder never persists anything and never grants a capability a node merely
//! reported: grants are a separate input.
//!
//! A host may appear in several sources; nodes are merged by `node_id`, so a
//! machine with both a native node and an SSH registration is one node with two
//! access paths.

use crate::access::{AccessKind, AccessPath, Health, ServiceAccess, SshAccess};
use crate::capability::{
    Capability, COMPUTE_GPU, MODEL_INVOKE, MODEL_SERVE, SERVICE_INVOKE, WORKSPACE_ADVERTISE,
    WORKSPACE_EXEC, WORKSPACE_GUI, WORKSPACE_READ, WORKSPACE_SEARCH, WORKSPACE_STREAM,
    WORKSPACE_TEST, WORKSPACE_TRACE, WORKSPACE_WRITE,
};
use crate::domain::{
    ComputeResource, DefaultAccess, Grant, HomeRecord, Inventory, ModelService, Node, NodePolicy,
    NodeRole, Resource, ResourceKind, ServiceBinding, WorkspaceRoot, WorkspaceScope,
    MAX_FILESYSTEM_ID_BYTES,
};
use crate::error::{codes, FabricError, Result};
use crate::ids::{AccessId, GrantId, NodeId, ResourceId, ServiceId};
use crate::path::RootPath;
use crate::service::ServiceEntry;
use crate::workspace::DistributedWorkspace;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootProjection {
    /// Supplied by the integration glue when a root name is not a valid
    /// resource identity (share-root names may contain spaces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    pub name: String,
    pub path: String,
    /// Common value across nodes that mount the same storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_id: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    /// Extra capabilities beyond the adapter defaults.
    #[serde(default)]
    pub capabilities: BTreeSet<Capability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelServiceProjection {
    pub service_id: ServiceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    pub name: String,
    pub endpoint_ref: String,
    #[serde(default)]
    pub protocols: BTreeSet<String>,
    #[serde(default)]
    pub models: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    /// The Home can reach the endpoint directly.
    #[serde(default)]
    pub direct: bool,
    pub health: Health,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    pub name: String,
    #[serde(default)]
    pub accelerators: BTreeSet<String>,
    #[serde(default)]
    pub labels: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeNodeProjection {
    pub node_id: NodeId,
    pub name: String,
    pub online: bool,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    #[serde(default)]
    pub roots: Vec<RootProjection>,
    #[serde(default)]
    pub model_services: Vec<ModelServiceProjection>,
    #[serde(default)]
    pub compute: Vec<ComputeProjection>,
    /// Declared desktop tiers: read, write, exec, gui. Missing means read only.
    #[serde(default)]
    pub tiers: BTreeSet<String>,
    #[serde(default)]
    pub read_write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshHostProjection {
    pub node_id: NodeId,
    pub name: String,
    pub online: bool,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    pub ssh: SshAccess,
    #[serde(default)]
    pub roots: Vec<RootProjection>,
    #[serde(default)]
    pub read_write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceResourceProjection {
    pub service_id: ServiceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    pub name: String,
    pub endpoint_ref: String,
    pub protocol: String,
    pub health: Health,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceNodeProjection {
    pub node_id: NodeId,
    pub name: String,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    pub health: Health,
    #[serde(default)]
    pub model_services: Vec<ModelServiceProjection>,
    #[serde(default)]
    pub services: Vec<ServiceResourceProjection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeProjection {
    pub node_id: NodeId,
    pub name: String,
    #[serde(default)]
    pub labels: BTreeSet<String>,
    #[serde(default)]
    pub roots: Vec<RootProjection>,
    #[serde(default)]
    pub model_services: Vec<ModelServiceProjection>,
    /// The owner's own machine: grant the declared capabilities of its roots.
    /// Remote nodes are never granted this way.
    #[serde(default)]
    pub grant_roots: bool,
}

/// One JSON object the Python boundary can build from the existing read
/// models and hand to `tofu-fabric build-inventory`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryProjection {
    pub home: HomeProjection,
    #[serde(default)]
    pub native_nodes: Vec<NativeNodeProjection>,
    #[serde(default)]
    pub ssh_hosts: Vec<SshHostProjection>,
    #[serde(default)]
    pub service_nodes: Vec<ServiceNodeProjection>,
    #[serde(default)]
    pub grants: Vec<Grant>,
    #[serde(default)]
    pub workspaces: Vec<DistributedWorkspace>,
    #[serde(default)]
    pub services: Vec<ServiceEntry>,
    #[serde(default)]
    pub manifests: Vec<crate::discovery::NodeManifest>,
    #[serde(default)]
    pub network_observations: Vec<crate::network::NetworkObservation>,
    #[serde(default)]
    pub network_exports: Vec<crate::network::NetworkServiceExport>,
    #[serde(default)]
    pub task_network_grants: Vec<crate::network::TaskNetworkGrant>,
}

fn cap(name: &str) -> Capability {
    crate::capability::capability(name)
}

fn default_filesystem(node: &NodeId, path: &str) -> String {
    let identity = format!("{node}:{path}");
    if identity.len() <= MAX_FILESYSTEM_ID_BYTES {
        return identity;
    }
    format!("path-sha256:{:x}", Sha256::digest(identity.as_bytes()))
}

pub(crate) fn resource_id_for(
    node: &NodeId,
    name: &str,
    explicit: Option<&ResourceId>,
) -> Result<ResourceId> {
    match explicit {
        Some(id) => Ok(id.clone()),
        None => ResourceId::parse(format!("{node}.{name}")),
    }
}

fn root_capabilities(root: &RootProjection, defaults: &[&str]) -> Result<BTreeSet<Capability>> {
    let mut out = BTreeSet::new();
    for name in defaults {
        out.insert(cap(name));
    }
    out.extend(root.capabilities.iter().cloned());
    if root.read_only {
        out.remove(&cap(WORKSPACE_WRITE));
    }
    Ok(out)
}

fn workspace_resource(
    node: &NodeId,
    root: &RootProjection,
    declared: BTreeSet<Capability>,
    online: bool,
    health: Health,
) -> Result<Resource> {
    let resource_id = resource_id_for(node, &root.name, root.resource_id.as_ref())?;
    let workspace_root = WorkspaceRoot {
        root: RootPath::parse(root.path.clone())?,
        filesystem_id: root
            .filesystem_id
            .clone()
            .unwrap_or_else(|| default_filesystem(node, &root.path)),
        read_only: root.read_only,
    };
    workspace_root.validate()?;
    let available = if online {
        declared.clone()
    } else {
        BTreeSet::new()
    };
    Ok(Resource {
        id: resource_id,
        node_id: node.clone(),
        kind: ResourceKind::Workspace,
        name: root.name.clone(),
        declared,
        available,
        health,
        workspace: Some(workspace_root),
        model_service: None,
        compute: None,
        service: None,
        browser: None,
    })
}

fn model_resource(node: &NodeId, service: &ModelServiceProjection) -> Result<Resource> {
    let resource_id = resource_id_for(node, &service.name, service.resource_id.as_ref())?;
    let model = ModelService {
        service_id: service.service_id.clone(),
        endpoint_ref: service.endpoint_ref.clone(),
        protocols: service.protocols.clone(),
        models: service.models.clone(),
        credential_ref: service.credential_ref.clone(),
    };
    model.validate()?;
    let declared = BTreeSet::from([cap(MODEL_SERVE), cap(MODEL_INVOKE)]);
    let available = if service.health.is_usable() {
        declared.clone()
    } else {
        BTreeSet::new()
    };
    Ok(Resource {
        id: resource_id,
        node_id: node.clone(),
        kind: ResourceKind::ModelService,
        name: service.name.clone(),
        declared,
        available,
        health: service.health,
        workspace: None,
        model_service: Some(model),
        compute: None,
        service: None,
        browser: None,
    })
}

pub struct InventoryBuilder {
    home: HomeRecord,
    nodes: BTreeMap<NodeId, Node>,
    grants: Vec<Grant>,
    workspaces: Vec<DistributedWorkspace>,
    services: Vec<ServiceEntry>,
    manifests: Vec<crate::discovery::NodeManifest>,
    network_observations: Vec<crate::network::NetworkObservation>,
    network_exports: Vec<crate::network::NetworkServiceExport>,
    task_network_grants: Vec<crate::network::TaskNetworkGrant>,
}

impl InventoryBuilder {
    pub fn new(home_node_id: NodeId, home_name: impl Into<String>) -> Self {
        Self {
            home: HomeRecord {
                node_id: home_node_id,
                name: home_name.into(),
            },
            nodes: BTreeMap::new(),
            grants: Vec::new(),
            workspaces: Vec::new(),
            services: Vec::new(),
            manifests: Vec::new(),
            network_observations: Vec::new(),
            network_exports: Vec::new(),
            task_network_grants: Vec::new(),
        }
    }

    fn ensure_node(
        &mut self,
        id: &NodeId,
        name: &str,
        role: NodeRole,
        policy: NodePolicy,
    ) -> Result<&mut Node> {
        if !self.nodes.contains_key(id) {
            self.nodes.insert(
                id.clone(),
                Node {
                    id: id.clone(),
                    name: name.to_string(),
                    labels: BTreeSet::new(),
                    roles: BTreeSet::from([role]),
                    access: Vec::new(),
                    resources: Vec::new(),
                    policy,
                },
            );
        }
        let node = self.nodes.get_mut(id).expect("inserted above");
        if node.name != name && !name.is_empty() {
            // The first source wins the display name; a later projection is
            // not allowed to rename a node silently.
        }
        node.roles.insert(role);
        Ok(node)
    }

    fn add_access(node: &mut Node, path: AccessPath) -> Result<()> {
        if node.access.iter().any(|existing| existing.id == path.id) {
            return Err(FabricError::new(
                codes::DUPLICATE,
                format!("node {} repeats access path {}", node.id, path.id),
            ));
        }
        node.access.push(path);
        Ok(())
    }

    fn add_resource(node: &mut Node, resource: Resource) -> Result<()> {
        if let Some(existing) = node
            .resources
            .iter_mut()
            .find(|existing| existing.id == resource.id)
        {
            let same_workspace = match (&existing.workspace, &resource.workspace) {
                (Some(left), Some(right)) => {
                    left.filesystem_id == right.filesystem_id && left.root == right.root
                }
                (None, None) => true,
                _ => false,
            };
            if existing.kind != resource.kind || !same_workspace {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!(
                        "resource {} is declared twice with different bindings",
                        resource.id
                    ),
                ));
            }
            existing.declared.extend(resource.declared);
            existing.available.extend(resource.available);
            existing.health = if existing.health.is_usable() {
                existing.health
            } else {
                resource.health
            };
            return Ok(());
        }
        node.resources.push(resource);
        Ok(())
    }

    fn native_defaults(
        tiers: &BTreeSet<String>,
        online: bool,
        read_write: bool,
    ) -> BTreeSet<Capability> {
        let mut caps = BTreeSet::from([
            cap(WORKSPACE_READ),
            cap(WORKSPACE_SEARCH),
            cap(WORKSPACE_STREAM),
            cap(WORKSPACE_TRACE),
        ]);
        if online {
            caps.insert(cap(WORKSPACE_ADVERTISE));
        }
        if tiers.contains("write") || read_write {
            caps.insert(cap(WORKSPACE_WRITE));
        }
        if tiers.contains("exec") {
            caps.insert(cap(WORKSPACE_EXEC));
            caps.insert(cap(WORKSPACE_TEST));
        }
        if tiers.contains("gui") {
            caps.insert(cap(WORKSPACE_GUI));
        }
        caps
    }

    fn ssh_defaults(read_write: bool) -> BTreeSet<Capability> {
        let mut caps = BTreeSet::from([cap(WORKSPACE_READ), cap(WORKSPACE_SEARCH)]);
        if read_write {
            caps.insert(cap(WORKSPACE_WRITE));
        }
        caps
    }

    pub fn home(&mut self, home: &HomeProjection) -> Result<&mut Self> {
        let policy = NodePolicy {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: DefaultAccess::ReadWrite,
        };
        let health = Health::Healthy;
        let node = self.ensure_node(&home.node_id, &home.name, NodeRole::Home, policy.clone())?;
        node.roles
            .extend([NodeRole::Control, NodeRole::Execution, NodeRole::Storage]);
        node.labels.extend(home.labels.iter().cloned());
        Self::add_access(
            node,
            AccessPath {
                id: AccessId::parse(format!("{}-local", home.node_id))?,
                kind: AccessKind::Local,
                enabled: true,
                authorized: true,
                health,
                ssh: None,
                service: None,
            },
        )?;
        let mut auto_grants = Vec::new();
        for root in &home.roots {
            let declared = root_capabilities(
                root,
                &[
                    WORKSPACE_READ,
                    WORKSPACE_SEARCH,
                    WORKSPACE_WRITE,
                    WORKSPACE_EXEC,
                    WORKSPACE_TEST,
                    WORKSPACE_STREAM,
                    WORKSPACE_TRACE,
                    WORKSPACE_GUI,
                    WORKSPACE_ADVERTISE,
                ],
            )?;
            let resource = workspace_resource(&home.node_id, root, declared.clone(), true, health)?;
            if home.grant_roots {
                auto_grants.push((resource.id.clone(), declared));
            }
            Self::add_resource(node, resource)?;
        }
        for service in &home.model_services {
            let resource = model_resource(&home.node_id, service)?;
            Self::add_resource(node, resource)?;
        }
        for (resource_id, capabilities) in auto_grants {
            self.grants.push(Grant {
                id: GrantId::parse(format!("home-{resource_id}"))?,
                node_id: home.node_id.clone(),
                resource_id,
                capabilities,
                path_prefix: String::new(),
                expires_at: None,
                revoked: false,
            });
        }
        Ok(self)
    }

    pub fn native(&mut self, native: &NativeNodeProjection) -> Result<&mut Self> {
        let policy = NodePolicy {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: if native.read_write {
                DefaultAccess::ReadWrite
            } else {
                DefaultAccess::ReadOnly
            },
        };
        let health = if native.online {
            Health::Healthy
        } else {
            Health::Offline
        };
        let node = self.ensure_node(&native.node_id, &native.name, NodeRole::Execution, policy)?;
        node.roles.extend([NodeRole::Storage]);
        if !native.model_services.is_empty() {
            node.roles.insert(NodeRole::Model);
        }
        node.labels.extend(native.labels.iter().cloned());
        Self::add_access(
            node,
            AccessPath {
                id: AccessId::parse(format!("{}-native", native.node_id))?,
                kind: AccessKind::Native,
                enabled: true,
                authorized: true,
                health,
                ssh: None,
                service: None,
            },
        )?;
        let defaults = Self::native_defaults(&native.tiers, native.online, native.read_write);
        for root in &native.roots {
            let mut declared = root_capabilities(root, &[])?;
            declared.extend(defaults.iter().cloned());
            if root.read_only {
                declared.remove(&cap(WORKSPACE_WRITE));
            }
            let resource =
                workspace_resource(&native.node_id, root, declared, native.online, health)?;
            Self::add_resource(node, resource)?;
        }
        for service in &native.model_services {
            let resource = model_resource(&native.node_id, service)?;
            Self::add_resource(node, resource)?;
            if service.direct {
                Self::add_access(
                    node,
                    AccessPath {
                        id: AccessId::parse(format!(
                            "{}-service-{}",
                            native.node_id, service.service_id
                        ))?,
                        kind: AccessKind::Service,
                        enabled: true,
                        authorized: true,
                        health: service.health,
                        ssh: None,
                        service: Some(ServiceAccess {
                            endpoint_ref: service.endpoint_ref.clone(),
                            protocol: service
                                .protocols
                                .iter()
                                .next()
                                .cloned()
                                .unwrap_or_else(|| "openai".into()),
                        }),
                    },
                )?;
            }
        }
        for compute in &native.compute {
            let resource_id =
                resource_id_for(&native.node_id, &compute.name, compute.resource_id.as_ref())?;
            let declared = BTreeSet::from([cap(COMPUTE_GPU)]);
            let available = if native.online {
                declared.clone()
            } else {
                BTreeSet::new()
            };
            Self::add_resource(
                node,
                Resource {
                    id: resource_id,
                    node_id: native.node_id.clone(),
                    kind: ResourceKind::Compute,
                    name: compute.name.clone(),
                    declared,
                    available,
                    health,
                    workspace: None,
                    model_service: None,
                    compute: Some(ComputeResource {
                        accelerators: compute.accelerators.clone(),
                        labels: compute.labels.clone(),
                    }),
                    service: None,
                    browser: None,
                },
            )?;
        }
        Ok(self)
    }

    pub fn ssh(&mut self, host: &SshHostProjection) -> Result<&mut Self> {
        host.ssh.validate()?;
        let policy = NodePolicy {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: if host.read_write {
                DefaultAccess::ReadWrite
            } else {
                DefaultAccess::ReadOnly
            },
        };
        let health = if host.online {
            Health::Healthy
        } else {
            Health::Offline
        };
        let node = self.ensure_node(&host.node_id, &host.name, NodeRole::Execution, policy)?;
        node.roles.insert(NodeRole::Storage);
        node.labels.extend(host.labels.iter().cloned());
        Self::add_access(
            node,
            AccessPath {
                id: AccessId::parse(format!("{}-ssh", host.node_id))?,
                kind: AccessKind::Ssh,
                enabled: true,
                authorized: true,
                health,
                ssh: Some(host.ssh.clone()),
                service: None,
            },
        )?;
        let defaults = Self::ssh_defaults(host.read_write);
        for root in &host.roots {
            let mut declared = root_capabilities(root, &[])?;
            declared.extend(defaults.iter().cloned());
            if root.read_only {
                declared.remove(&cap(WORKSPACE_WRITE));
            }
            let resource = workspace_resource(&host.node_id, root, declared, host.online, health)?;
            Self::add_resource(node, resource)?;
        }
        Ok(self)
    }

    pub fn service_node(&mut self, service_node: &ServiceNodeProjection) -> Result<&mut Self> {
        let policy = NodePolicy::default();
        let node = self.ensure_node(
            &service_node.node_id,
            &service_node.name,
            NodeRole::Service,
            policy,
        )?;
        node.labels.extend(service_node.labels.iter().cloned());
        if !service_node.model_services.is_empty() {
            node.roles.insert(NodeRole::Model);
        }
        Self::add_access(
            node,
            AccessPath {
                id: AccessId::parse(format!("{}-service", service_node.node_id))?,
                kind: AccessKind::Service,
                enabled: true,
                authorized: true,
                health: service_node.health,
                ssh: None,
                service: Some(ServiceAccess {
                    endpoint_ref: service_node
                        .model_services
                        .first()
                        .map(|service| service.endpoint_ref.clone())
                        .or_else(|| {
                            service_node
                                .services
                                .first()
                                .map(|service| service.endpoint_ref.clone())
                        })
                        .unwrap_or_else(|| format!("node:{}", service_node.node_id)),
                    protocol: service_node
                        .services
                        .first()
                        .map(|service| service.protocol.clone())
                        .unwrap_or_else(|| "openai".into()),
                }),
            },
        )?;
        for service in &service_node.model_services {
            let resource = model_resource(&service_node.node_id, service)?;
            Self::add_resource(node, resource)?;
        }
        for service in &service_node.services {
            let resource_id = resource_id_for(
                &service_node.node_id,
                &service.name,
                service.resource_id.as_ref(),
            )?;
            let declared = BTreeSet::from([cap(SERVICE_INVOKE)]);
            let available = if service.health.is_usable() {
                declared.clone()
            } else {
                BTreeSet::new()
            };
            Self::add_resource(
                node,
                Resource {
                    id: resource_id,
                    node_id: service_node.node_id.clone(),
                    kind: ResourceKind::Service,
                    name: service.name.clone(),
                    declared,
                    available,
                    health: service.health,
                    workspace: None,
                    model_service: None,
                    compute: None,
                    service: Some(ServiceBinding {
                        service_id: service.service_id.clone(),
                    }),
                    browser: None,
                },
            )?;
        }
        Ok(self)
    }

    pub fn grants(mut self, grants: Vec<Grant>) -> Self {
        self.grants.extend(grants);
        self
    }

    pub fn workspaces(mut self, workspaces: Vec<DistributedWorkspace>) -> Self {
        self.workspaces.extend(workspaces);
        self
    }

    pub fn services(mut self, services: Vec<ServiceEntry>) -> Self {
        self.services.extend(services);
        self
    }

    pub fn manifests(mut self, manifests: Vec<crate::discovery::NodeManifest>) -> Self {
        self.manifests.extend(manifests);
        self
    }

    pub fn network_observations(
        mut self,
        observations: Vec<crate::network::NetworkObservation>,
    ) -> Self {
        self.network_observations.extend(observations);
        self
    }

    pub fn network_exports(mut self, exports: Vec<crate::network::NetworkServiceExport>) -> Self {
        self.network_exports.extend(exports);
        self
    }

    pub fn task_network_grants(mut self, grants: Vec<crate::network::TaskNetworkGrant>) -> Self {
        self.task_network_grants.extend(grants);
        self
    }

    pub fn build(self) -> Result<Inventory> {
        let inventory = Inventory {
            home: self.home,
            nodes: self.nodes.into_values().collect(),
            grants: self.grants,
            workspaces: self.workspaces,
            services: self.services,
            manifests: self.manifests,
            network_observations: self.network_observations,
            network_exports: self.network_exports,
            task_network_grants: self.task_network_grants,
        };
        inventory.validate()?;
        Ok(inventory)
    }
}

/// Build one inventory from a projection.
pub fn build(projection: &InventoryProjection) -> Result<Inventory> {
    let mut builder = InventoryBuilder::new(
        projection.home.node_id.clone(),
        projection.home.name.clone(),
    );
    builder.home(&projection.home)?;
    for native in &projection.native_nodes {
        builder.native(native)?;
    }
    for host in &projection.ssh_hosts {
        builder.ssh(host)?;
    }
    for service_node in &projection.service_nodes {
        builder.service_node(service_node)?;
    }
    builder
        .grants(projection.grants.clone())
        .workspaces(projection.workspaces.clone())
        .services(projection.services.clone())
        .manifests(projection.manifests.clone())
        .network_observations(projection.network_observations.clone())
        .network_exports(projection.network_exports.clone())
        .task_network_grants(projection.task_network_grants.clone())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Health;
    use crate::capability::capability;

    fn root(name: &str, path: &str) -> RootProjection {
        RootProjection {
            resource_id: None,
            name: name.into(),
            path: path.into(),
            filesystem_id: None,
            read_only: false,
            capabilities: BTreeSet::new(),
        }
    }

    fn ssh_access() -> SshAccess {
        SshAccess {
            host: "backend.example.com".into(),
            port: 22,
            user: "dev".into(),
            known_hosts: "/home/owner/.ssh/known_hosts".into(),
            identity: None,
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            connect_timeout_s: 15,
            proxy_jump: None,
            control_persist_s: None,
        }
    }

    fn projection() -> InventoryProjection {
        InventoryProjection {
            home: HomeProjection {
                node_id: NodeId::parse("home").unwrap(),
                name: "ToFu Home".into(),
                labels: BTreeSet::new(),
                roots: vec![root("docs", "/srv/docs")],
                model_services: Vec::new(),
                grant_roots: true,
            },
            native_nodes: vec![NativeNodeProjection {
                node_id: NodeId::parse("gpu-server-01").unwrap(),
                name: "GPU server".into(),
                online: true,
                labels: BTreeSet::from(["gpu".to_string(), "linux".to_string()]),
                roots: vec![root("inference", "/srv/inference")],
                model_services: vec![ModelServiceProjection {
                    service_id: ServiceId::parse("local-llm").unwrap(),
                    resource_id: None,
                    name: "local-llm".into(),
                    endpoint_ref: "http://127.0.0.1:8080/v1".into(),
                    protocols: BTreeSet::from(["openai".to_string()]),
                    models: BTreeSet::from(["qwen".to_string()]),
                    credential_ref: None,
                    direct: true,
                    health: Health::Healthy,
                }],
                compute: vec![ComputeProjection {
                    resource_id: None,
                    name: "gpu".into(),
                    accelerators: BTreeSet::from(["cuda".to_string()]),
                    labels: BTreeSet::new(),
                }],
                tiers: BTreeSet::from([
                    "read".to_string(),
                    "write".to_string(),
                    "exec".to_string(),
                ]),
                read_write: true,
            }],
            ssh_hosts: vec![SshHostProjection {
                node_id: NodeId::parse("backend-server").unwrap(),
                name: "Backend".into(),
                online: true,
                labels: BTreeSet::new(),
                ssh: ssh_access(),
                roots: vec![root("backend", "/projects/backend")],
                read_write: true,
            }],
            service_nodes: Vec::new(),
            grants: Vec::new(),
            workspaces: Vec::new(),
            services: Vec::new(),
            manifests: Vec::new(),
            network_observations: Vec::new(),
            network_exports: Vec::new(),
            task_network_grants: Vec::new(),
        }
    }

    #[test]
    fn an_ssh_only_host_becomes_a_node_without_a_model_service() {
        let inventory = build(&projection()).unwrap();
        let node = inventory
            .node(&NodeId::parse("backend-server").unwrap())
            .unwrap();
        assert!(node.supports_kind(AccessKind::Ssh));
        assert!(!node.supports_kind(AccessKind::Native));
        assert_eq!(node.resources.len(), 1);
        assert!(node.resources[0].model_service().is_none());
    }

    #[test]
    fn a_native_node_can_offer_files_models_and_compute_independently() {
        let inventory = build(&projection()).unwrap();
        let node = inventory
            .node(&NodeId::parse("gpu-server-01").unwrap())
            .unwrap();
        let kinds: BTreeSet<ResourceKind> = node
            .resources
            .iter()
            .map(|resource| resource.kind)
            .collect();
        assert!(kinds.contains(&ResourceKind::Workspace));
        assert!(kinds.contains(&ResourceKind::ModelService));
        assert!(kinds.contains(&ResourceKind::Compute));
    }

    #[test]
    fn registration_alone_grants_nothing_on_a_remote_node() {
        let inventory = build(&projection()).unwrap();
        let (_, backend) = inventory
            .resource(&ResourceId::parse("backend-server.backend").unwrap())
            .unwrap();
        assert!(inventory.effective_capabilities(backend, 0.0).is_empty());
    }

    #[test]
    fn an_explicit_grant_makes_capabilities_usable() {
        let mut projection = projection();
        let resource_id = ResourceId::parse("backend-server.backend").unwrap();
        projection.grants.push(Grant {
            id: GrantId::parse("owner-backend").unwrap(),
            node_id: NodeId::parse("backend-server").unwrap(),
            resource_id,
            capabilities: BTreeSet::from([capability(WORKSPACE_READ), capability(WORKSPACE_WRITE)]),
            path_prefix: String::new(),
            expires_at: None,
            revoked: false,
        });
        let inventory = build(&projection).unwrap();
        let (_, backend) = inventory
            .resource(&ResourceId::parse("backend-server.backend").unwrap())
            .unwrap();
        let caps = inventory.usable_capabilities(backend, 0.0);
        assert!(caps.contains(&capability(WORKSPACE_READ)));
        assert!(caps.contains(&capability(WORKSPACE_WRITE)));
    }

    #[test]
    fn the_home_roots_are_granted_only_when_the_owner_asks() {
        let mut without_grant = projection();
        without_grant.home.grant_roots = false;
        let inventory = build(&without_grant).unwrap();
        let (_, docs) = inventory
            .resource(&ResourceId::parse("home.docs").unwrap())
            .unwrap();
        assert!(inventory.effective_capabilities(docs, 0.0).is_empty());

        let granted = build(&projection()).unwrap();
        let (_, docs) = granted
            .resource(&ResourceId::parse("home.docs").unwrap())
            .unwrap();
        assert!(granted
            .effective_capabilities(docs, 0.0)
            .contains(&capability(WORKSPACE_WRITE)));
    }

    #[test]
    fn one_host_with_native_and_ssh_is_one_node_with_two_paths() {
        let mut projection = projection();
        projection.ssh_hosts.push(SshHostProjection {
            node_id: NodeId::parse("gpu-server-01").unwrap(),
            name: "GPU server".into(),
            online: true,
            labels: BTreeSet::new(),
            ssh: ssh_access(),
            roots: vec![root("inference", "/srv/inference")],
            read_write: false,
        });
        let inventory = build(&projection).unwrap();
        let node = inventory
            .node(&NodeId::parse("gpu-server-01").unwrap())
            .unwrap();
        assert!(node.supports_kind(AccessKind::Native));
        assert!(node.supports_kind(AccessKind::Ssh));
        assert_eq!(
            node.resources
                .iter()
                .filter(|resource| resource.kind == ResourceKind::Workspace)
                .count(),
            1,
            "the same root must not become two copies"
        );
    }

    #[test]
    fn implicit_filesystem_ids_support_deep_roots_without_merging_nodes() {
        let path = format!("/srv/{}workspace", "nested/".repeat(24));
        let mut projection = projection();
        projection.home.roots.push(root("deep", &path));
        projection.native_nodes[0].roots.push(root("deep", &path));
        let inventory = build(&projection).unwrap();
        let rebuilt = build(&projection).unwrap();
        let workspace = |inventory: &Inventory, resource: &str| {
            inventory
                .resource(&ResourceId::parse(resource).unwrap())
                .unwrap()
                .1
                .workspace_root()
                .unwrap()
                .clone()
        };
        let home = workspace(&inventory, "home.deep");
        let paired = workspace(&inventory, "gpu-server-01.deep");
        assert_eq!(home.root.path, path);
        assert_eq!(home, workspace(&rebuilt, "home.deep"));
        assert_ne!(home.filesystem_id, paired.filesystem_id);
        assert_eq!(
            workspace(&inventory, "home.docs").filesystem_id,
            "home:/srv/docs"
        );
    }

    #[test]
    fn a_shared_filesystem_id_survives_the_projection() {
        let mut projection = projection();
        projection.native_nodes[0].roots[0].filesystem_id = Some("dolphinfs-team".into());
        projection.home.roots.push(RootProjection {
            resource_id: Some(ResourceId::parse("home.mirror").unwrap()),
            name: "mirror".into(),
            path: "/srv/dolphin/inference".into(),
            filesystem_id: Some("dolphinfs-team".into()),
            read_only: false,
            capabilities: BTreeSet::new(),
        });
        let inventory = build(&projection).unwrap();
        let (_, gpu) = inventory
            .resource(&ResourceId::parse("gpu-server-01.inference").unwrap())
            .unwrap();
        let (_, mirror) = inventory
            .resource(&ResourceId::parse("home.mirror").unwrap())
            .unwrap();
        assert_eq!(
            gpu.workspace_root().unwrap().filesystem_id,
            mirror.workspace_root().unwrap().filesystem_id
        );
    }
}
