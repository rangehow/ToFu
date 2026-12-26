//! Distributed workspaces: one logical project over several machines.
//!
//! A workspace binds stable aliases (`backend/`, `frontend/`, `docs/`) to
//! workspace resources on nodes. Logical paths resolve through this namespace;
//! the underlying storage remains the authority on the node that owns it.
//! Nothing is mounted, synchronized or copied by this layer.

use crate::access::{support, AccessKind};
use crate::capability::{Capability, WORKSPACE_READ};
use crate::domain::{Inventory, Resource, ResourceKind};
use crate::error::{codes, FabricError, Result};
use crate::ids::{AccessId, NodeId, ResourceId, WorkspaceId};
use crate::path::normalize_relative;
use crate::policy::PlacementMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBinding {
    /// First logical-path component. Unique inside one workspace.
    pub alias: String,
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub mode: WorkspaceMode,
    /// Used for bare relative paths only when the workspace has one binding.
    #[serde(default)]
    pub primary: bool,
}

impl WorkspaceBinding {
    pub fn validate(&self) -> Result<()> {
        crate::ids::validate_alias(&self.alias)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRequirements {
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub runtimes: std::collections::BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub services: std::collections::BTreeMap<String, String>,
}

impl WorkspaceRequirements {
    pub fn is_empty(&self) -> bool {
        self.runtimes.is_empty() && self.services.is_empty()
    }

    pub fn command_services(&self) -> Result<crate::command_services::CommandServices> {
        crate::command_services::CommandServices::from_tool(Some(&serde_json::json!(self.services)))
            .map_err(|error| FabricError::invalid(error.to_string()))
    }

    pub fn validate(&self) -> Result<()> {
        for runtime in &self.runtimes {
            crate::ids::validate_alias(runtime).map_err(|_| {
                FabricError::invalid(format!(
                    "Use a runtime identifier such as git or cargo instead of {runtime:?}."
                ))
            })?;
        }
        self.command_services()?;
        Ok(())
    }

    pub fn schema() -> serde_json::Value {
        let contract: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/distributed_workspace_v1.schema.json"
        ))
        .expect("distributed workspace contract");
        contract["$defs"]["requirements"].clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistributedWorkspace {
    pub id: WorkspaceId,
    pub name: String,
    pub bindings: Vec<WorkspaceBinding>,
    #[serde(default)]
    pub default_policy: PlacementMode,
    #[serde(default, skip_serializing_if = "WorkspaceRequirements::is_empty")]
    pub requirements: WorkspaceRequirements,
}

impl DistributedWorkspace {
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("workspace {} name must be 1..=128 bytes", self.id),
            ));
        }
        self.requirements.validate()?;
        if self.bindings.is_empty() {
            return Err(FabricError::new(
                codes::INVALID,
                format!("workspace {} has no binding", self.id),
            ));
        }
        let mut aliases = std::collections::BTreeSet::new();
        let mut resources = std::collections::BTreeSet::new();
        let mut primaries = 0;
        for binding in &self.bindings {
            binding.validate()?;
            if !aliases.insert(binding.alias.clone()) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("workspace {} repeats alias {:?}", self.id, binding.alias),
                ));
            }
            if !resources.insert(binding.resource_id.clone()) {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!(
                        "workspace {} binds resource {} twice",
                        self.id, binding.resource_id
                    ),
                ));
            }
            if binding.primary {
                primaries += 1;
            }
        }
        if primaries > 1 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("workspace {} has more than one primary binding", self.id),
            ));
        }
        if self.bindings.len() > 1
            && primaries == 0
            && self.default_policy == PlacementMode::WorkspaceAffinity
        {
            // Multiple bindings without a primary are still resolvable by
            // alias; only a bare relative path is ambiguous. That is refused
            // at resolution time, not here.
        }
        Ok(())
    }

    pub fn binding_for_alias(&self, alias: &str) -> Option<&WorkspaceBinding> {
        self.bindings.iter().find(|binding| binding.alias == alias)
    }
}

/// One selected access path, with the caveat of a conditional capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRef {
    pub id: AccessId,
    pub kind: AccessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

/// A path resolved to one node resource, independent of any workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePath {
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub relative: String,
    pub absolute: String,
    pub filesystem_id: String,
    pub read_only: bool,
    pub access: Vec<AccessRef>,
}

impl ResourcePath {
    pub fn best_access(&self) -> &AccessRef {
        &self.access[0]
    }

    pub fn uri(&self) -> String {
        format!(
            "tofu://node/{}/workspace/{}/{}",
            self.node_id,
            self.resource_id,
            encode_path(&self.relative)
        )
    }
}

/// A logical path located at a binding, before capability/access checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedPath {
    pub workspace_id: WorkspaceId,
    pub alias: String,
    pub node: NodeId,
    pub resource: ResourceId,
    pub relative: String,
    pub absolute: String,
    pub filesystem_id: String,
    pub read_only: bool,
}

/// A logical path resolved inside a distributed workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedPath {
    pub workspace_id: WorkspaceId,
    pub alias: String,
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub relative: String,
    pub absolute: String,
    pub filesystem_id: String,
    pub read_only: bool,
    pub access: Vec<AccessRef>,
}

impl ResolvedPath {
    pub fn resource_path(&self) -> ResourcePath {
        ResourcePath {
            node_id: self.node_id.clone(),
            resource_id: self.resource_id.clone(),
            relative: self.relative.clone(),
            absolute: self.absolute.clone(),
            filesystem_id: self.filesystem_id.clone(),
            read_only: self.read_only,
            access: self.access.clone(),
        }
    }

    pub fn uri(&self) -> String {
        self.resource_path().uri()
    }
}

/// A logical workspace address survives a move of its backing resource.
pub const WORKSPACE_URI_PREFIX: &str = "tofu://workspace/";

pub fn binding_uri(workspace: &WorkspaceId, binding: &WorkspaceBinding) -> String {
    logical_workspace_uri(workspace, &binding.alias, "")
}

pub fn logical_workspace_uri(workspace: &WorkspaceId, alias: &str, relative: &str) -> String {
    format!(
        "{WORKSPACE_URI_PREFIX}{workspace}/{alias}/{}",
        encode_path(relative)
    )
}

/// A human workspace reference plus an optional path in its logical namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSelector {
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

pub(crate) fn workspace_by_reference<'a>(
    reference: &str,
    workspaces: &'a [DistributedWorkspace],
) -> Result<&'a DistributedWorkspace> {
    let reference = reference.trim();
    if reference.starts_with(WORKSPACE_URI_PREFIX) {
        let (id, alias, relative) = parse_workspace_uri(reference)?;
        if !relative.is_empty() {
            return Err(FabricError::invalid("Choose the workspace binding root."));
        }
        return workspaces
            .iter()
            .find(|workspace| workspace.id == id && workspace.binding_for_alias(&alias).is_some())
            .ok_or_else(|| {
                FabricError::new(
                    codes::UNKNOWN_ALIAS,
                    "Choose a registered workspace binding address.",
                )
            });
    }
    workspace_by_name_or_id(reference, workspaces)
}

fn workspace_by_name_or_id<'a>(
    reference: &str,
    workspaces: &'a [DistributedWorkspace],
) -> Result<&'a DistributedWorkspace> {
    if let Some(workspace) = workspaces
        .iter()
        .find(|workspace| workspace.id.as_str() == reference)
    {
        return Ok(workspace);
    }
    let folded = reference.to_lowercase();
    let mut matches = workspaces
        .iter()
        .filter(|workspace| workspace.name.to_lowercase() == folded);
    let workspace = matches.next().ok_or_else(|| {
        FabricError::new(codes::UNKNOWN_WORKSPACE, "Choose a registered workspace.")
    })?;
    if let Some(second) = matches.next() {
        return Err(FabricError::invalid(
            "Several workspaces have that name. Choose its ID or binding address.",
        )
        .with_reasons(
            [workspace, second]
                .into_iter()
                .chain(matches)
                .map(|workspace| workspace.id.to_string()),
        ));
    }
    Ok(workspace)
}

impl WorkspaceSelector {
    /// Select a stable binding without using or authorizing its physical path.
    pub fn resolve(
        &self,
        workspaces: &[DistributedWorkspace],
    ) -> Result<(WorkspaceId, String, String)> {
        Self::resolve_reference(&self.workspace, self.path.as_deref(), workspaces)
    }

    pub(crate) fn resolve_reference(
        reference: &str,
        path: Option<&str>,
        workspaces: &[DistributedWorkspace],
    ) -> Result<(WorkspaceId, String, String)> {
        let reference = reference.trim();
        if reference.starts_with(WORKSPACE_URI_PREFIX) {
            if path.is_some() {
                return Err(FabricError::invalid(
                    "Include the relative path in the workspace address.",
                ));
            }
            let target = parse_workspace_uri(reference)?;
            if !workspaces.iter().any(|workspace| {
                workspace.id == target.0 && workspace.binding_for_alias(&target.1).is_some()
            }) {
                return Err(FabricError::new(
                    codes::UNKNOWN_ALIAS,
                    "Choose a registered workspace binding address.",
                ));
            }
            return Ok(target);
        }
        let workspace = workspace_by_name_or_id(reference, workspaces)?;
        let path = path.unwrap_or_default();
        let binding_path = if path.is_empty() {
            workspace
                .bindings
                .iter()
                .find(|binding| binding.primary)
                .map_or(path, |binding| binding.alias.as_str())
        } else {
            path
        };
        let normalized = normalize_relative(binding_path)?;
        let (binding, relative) = select_binding(workspace, &normalized)?;
        Ok((workspace.id.clone(), binding.alias.clone(), relative))
    }
}

pub fn resolve_workspace_uri(inventory: &Inventory, uri: &str, now: f64) -> Result<ResolvedPath> {
    resolve_workspace_uri_for(inventory, uri, WORKSPACE_READ, now)
}

pub fn resolve_workspace_uri_for(
    inventory: &Inventory,
    uri: &str,
    capability: &str,
    now: f64,
) -> Result<ResolvedPath> {
    let (workspace_id, alias, relative) = parse_workspace_uri(uri)?;
    let workspace = inventory.workspace(&workspace_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_WORKSPACE,
            format!("workspace {workspace_id} is not registered"),
        )
    })?;
    let binding = workspace.binding_for_alias(&alias).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_ALIAS,
            format!("workspace {workspace_id} has no binding named {alias:?}"),
        )
    })?;
    let location = locate_binding(inventory, &workspace_id, binding, relative)?;
    resolve_location(inventory, location, capability, now)
}

pub fn parse_workspace_uri(uri: &str) -> Result<(WorkspaceId, String, String)> {
    let invalid = || {
        FabricError::new(
            codes::PATH_INVALID,
            "expected tofu://workspace/<workspace-id>/<alias>/<relative-path>",
        )
    };
    let tail = uri.strip_prefix(WORKSPACE_URI_PREFIX).ok_or_else(invalid)?;
    let mut parts = tail.split('/');
    let workspace_id = WorkspaceId::parse(decode_segment(parts.next().ok_or_else(invalid)?)?)?;
    let alias = decode_segment(parts.next().ok_or_else(invalid)?)?;
    crate::ids::validate_alias(&alias)?;
    let relative = decode_join(&parts.collect::<Vec<_>>())?;
    Ok((workspace_id, alias, relative))
}

/// Parse `tofu://node/<node>/workspace/<resource>/<relative>` or
/// `tofu://home/workspace/<resource>/<relative>`.
pub fn parse_uri(uri: &str) -> Result<(Option<NodeId>, ResourceId, String)> {
    let rest = uri.strip_prefix("tofu://").ok_or_else(|| {
        FabricError::new(codes::PATH_INVALID, "resource URI must start with tofu://")
    })?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["home", "workspace", resource, tail @ ..] => {
            let resource = ResourceId::parse(decode_segment(resource)?)?;
            let relative = decode_join(tail)?;
            Ok((None, resource, relative))
        }
        ["node", node, "workspace", resource, tail @ ..] => {
            let node = NodeId::parse(decode_segment(node)?)?;
            let resource = ResourceId::parse(decode_segment(resource)?)?;
            let relative = decode_join(tail)?;
            Ok((Some(node), resource, relative))
        }
        _ => Err(FabricError::new(
            codes::PATH_INVALID,
            "resource URI must be tofu://node/<node>/workspace/<resource>/<path> \
             or tofu://home/workspace/<resource>/<path>",
        )),
    }
}

fn decode_join(parts: &[&str]) -> Result<String> {
    let decoded: Vec<String> = parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| decode_segment(part))
        .collect::<Result<_>>()?;
    let joined = decoded.join("/");
    normalize_relative(&joined)
}

pub fn encode_path(relative: &str) -> String {
    if relative.is_empty() {
        return String::new();
    }
    relative
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn decode_segment(segment: &str) -> Result<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(FabricError::new(
                    codes::PATH_INVALID,
                    "resource URI has a truncated percent escape",
                ));
            }
            let high = hex(bytes[index + 1])?;
            let low = hex(bytes[index + 2])?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| FabricError::new(codes::PATH_INVALID, "resource URI is not valid UTF-8"))
}

fn hex(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(FabricError::new(
            codes::PATH_INVALID,
            "resource URI has an invalid percent escape",
        )),
    }
}

/// Resolve one logical path inside a workspace.
///
/// With several bindings the first path component must name an alias. With one
/// binding, a bare relative path is accepted. `..`, absolute paths and drive
/// prefixes are refused by `normalize_relative` before any lookup.
/// Locate a logical path at its binding without checking grants, health or
/// access. Placement uses this so it can report every reason a candidate was
/// refused instead of collapsing them into a single capability error.
pub fn locate(
    inventory: &Inventory,
    workspace_id: &WorkspaceId,
    logical_path: &str,
) -> Result<LocatedPath> {
    let workspace = inventory.workspace(workspace_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_WORKSPACE,
            format!("workspace {workspace_id} is not registered"),
        )
    })?;
    let normalized = normalize_relative(logical_path)?;
    let (binding, relative) = select_binding(workspace, &normalized)?;
    locate_binding(inventory, workspace_id, binding, relative)
}

fn locate_binding(
    inventory: &Inventory,
    workspace_id: &WorkspaceId,
    binding: &WorkspaceBinding,
    relative: String,
) -> Result<LocatedPath> {
    let (node, resource) = inventory.resource(&binding.resource_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            format!(
                "workspace binding {} names a missing resource",
                binding.alias
            ),
        )
    })?;
    if node.id != binding.node_id {
        return Err(FabricError::new(
            codes::INVALID,
            format!(
                "workspace binding {} says resource {} is on {} but it is on {}",
                binding.alias, binding.resource_id, binding.node_id, node.id
            ),
        ));
    }
    if resource.kind != ResourceKind::Workspace {
        return Err(FabricError::new(
            codes::INVALID,
            format!(
                "workspace binding {} does not name a workspace resource",
                binding.alias
            ),
        ));
    }
    let root = resource.workspace_root().ok_or_else(|| {
        FabricError::new(
            codes::INVALID,
            format!("workspace resource {} has no root", resource.id),
        )
    })?;
    Ok(LocatedPath {
        workspace_id: workspace_id.clone(),
        alias: binding.alias.clone(),
        node: node.id.clone(),
        resource: resource.id.clone(),
        relative: relative.clone(),
        absolute: root.root.join(&relative)?,
        filesystem_id: root.filesystem_id.clone(),
        read_only: root.read_only || binding.mode == WorkspaceMode::ReadOnly,
    })
}

pub fn resolve(
    inventory: &Inventory,
    workspace_id: &WorkspaceId,
    logical_path: &str,
    now: f64,
) -> Result<ResolvedPath> {
    let located = locate(inventory, workspace_id, logical_path)?;
    resolve_location(inventory, located, WORKSPACE_READ, now)
}

fn resolve_location(
    inventory: &Inventory,
    located: LocatedPath,
    capability: &str,
    now: f64,
) -> Result<ResolvedPath> {
    let (node, resource) = inventory.resource(&located.resource).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            format!("resource {} disappeared", located.resource),
        )
    })?;
    let relative = located.relative.clone();
    let caps = inventory.usable_capabilities_for_path(resource, &relative, now)?;
    if !caps.contains(&crate::capability::capability(capability)) {
        return Err(FabricError::new(
            codes::CAPABILITY_MISSING,
            format!(
                "resource {} does not grant {capability} for {}",
                resource.id,
                if relative.is_empty() { "/" } else { &relative }
            ),
        )
        .with_reasons(missing_reasons(
            inventory, resource, &relative, capability, now,
        )?));
    }
    let access = access_refs(node, capability)?;
    Ok(ResolvedPath {
        workspace_id: located.workspace_id,
        alias: located.alias,
        node_id: node.id.clone(),
        resource_id: resource.id.clone(),
        relative,
        absolute: located.absolute,
        filesystem_id: located.filesystem_id,
        read_only: located.read_only,
        access,
    })
}

fn select_binding<'a>(
    workspace: &'a DistributedWorkspace,
    normalized: &str,
) -> Result<(&'a WorkspaceBinding, String)> {
    let (first, rest) = match normalized.split_once('/') {
        Some((first, rest)) => (first, rest),
        None => (normalized, ""),
    };
    if let Some(binding) = workspace.binding_for_alias(first) {
        return Ok((binding, rest.to_string()));
    }
    if workspace.bindings.len() == 1 {
        return Ok((&workspace.bindings[0], normalized.to_string()));
    }
    Err(FabricError::new(
        codes::UNKNOWN_ALIAS,
        format!(
            "workspace {} has several bindings; prefix the path with one of: {}",
            workspace.id,
            workspace
                .bindings
                .iter()
                .map(|binding| format!("{}/", binding.alias))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ))
}

fn access_refs(node: &crate::domain::Node, capability: &str) -> Result<Vec<AccessRef>> {
    let required = crate::capability::capability(capability);
    let mut out = Vec::new();
    for path in node.usable_access() {
        let support = support(path.kind, &required);
        if support.is_possible() {
            out.push(AccessRef {
                id: path.id.clone(),
                kind: path.kind,
                caveat: support.caveat().map(str::to_string),
            });
        }
    }
    if out.is_empty() {
        return Err(FabricError::new(
            codes::NO_ACCESS_PATH,
            format!("node {} has no usable path for {capability}", node.id),
        ));
    }
    Ok(out)
}

fn missing_reasons(
    inventory: &Inventory,
    resource: &Resource,
    relative: &str,
    capability: &str,
    now: f64,
) -> Result<Vec<String>> {
    let required = crate::capability::capability(capability);
    let mut reasons = Vec::new();
    if !resource.available.contains(&required) {
        reasons.push("capability is not available now".to_string());
    }
    let granted = inventory.granted_capabilities_for_path(resource, relative, now)?;
    if !granted.contains(&required) {
        reasons.push(format!("the owner grant does not cover {capability} here"));
    }
    if let Some(node) = inventory.node(&resource.node_id) {
        if !node.access.iter().any(|path| path.is_usable()) {
            reasons.push(format!("node {} has no usable access path", node.id));
        }
    }
    Ok(reasons)
}

/// Resolve an absolute `tofu://` resource URI.
pub fn resolve_uri(inventory: &Inventory, uri: &str, now: f64) -> Result<ResourcePath> {
    let (node_hint, resource_id, relative) = parse_uri(uri)?;
    let (node, resource) = inventory.resource(&resource_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            format!("resource {resource_id} is not registered"),
        )
    })?;
    if let Some(node_hint) = node_hint {
        if node.id != node_hint {
            return Err(FabricError::new(
                codes::UNKNOWN_RESOURCE,
                format!("resource {resource_id} is not on node {node_hint}"),
            ));
        }
    } else if !node.is_home() {
        return Err(FabricError::new(
            codes::UNKNOWN_NODE,
            format!("tofu://home addresses the Home node, not {}", node.id),
        ));
    }
    if resource.kind != ResourceKind::Workspace {
        return Err(FabricError::new(
            codes::INVALID,
            format!("resource {resource_id} is not a workspace"),
        ));
    }
    let caps = inventory.usable_capabilities_for_path(resource, &relative, now)?;
    if !caps.contains(&crate::capability::capability(WORKSPACE_READ)) {
        return Err(FabricError::new(
            codes::CAPABILITY_MISSING,
            format!("resource {resource_id} cannot read {relative:?}"),
        ));
    }
    let root = resource.workspace_root().ok_or_else(|| {
        FabricError::new(
            codes::INVALID,
            format!("resource {resource_id} has no root"),
        )
    })?;
    Ok(ResourcePath {
        node_id: node.id.clone(),
        resource_id: resource.id.clone(),
        relative: relative.clone(),
        absolute: root.root.join(&relative)?,
        filesystem_id: root.filesystem_id.clone(),
        read_only: root.read_only,
        access: access_refs(node, WORKSPACE_READ)?,
    })
}

/// True when two paths name the same underlying file storage, even from
/// different nodes. A shared DolphinFS/NFS root is one authority, not a copy.
pub fn same_storage(left: &ResourcePath, right: &ResourcePath) -> bool {
    left.filesystem_id == right.filesystem_id && same_absolute(&left.absolute, &right.absolute)
}

pub fn same_absolute(left: &str, right: &str) -> bool {
    let normalize = |text: &str| text.replace('\\', "/").trim_end_matches('/').to_string();
    normalize(left) == normalize(right)
}

/// Refuse a mutation on a read-only binding.
pub fn require_writable(path: &ResolvedPath) -> Result<()> {
    if path.read_only {
        return Err(FabricError::new(
            codes::UNAUTHORIZED,
            format!(
                "workspace {} binding {} is read-only",
                path.workspace_id, path.alias
            ),
        ));
    }
    Ok(())
}

/// Select the access path that would carry `capability`, with its caveat.
pub fn capability_access(
    inventory: &Inventory,
    path: &ResolvedPath,
    capability: &Capability,
    now: f64,
) -> Result<AccessRef> {
    let (node, resource) = inventory.resource(&path.resource_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            format!("resource {} disappeared", path.resource_id),
        )
    })?;
    if path.read_only
        && matches!(
            capability.as_str(),
            crate::capability::WORKSPACE_WRITE
                | crate::capability::WORKSPACE_EXEC
                | crate::capability::WORKSPACE_TEST
        )
    {
        return Err(FabricError::new(
            codes::UNAUTHORIZED,
            format!(
                "workspace {} binding {} is read-only",
                path.workspace_id, path.alias
            ),
        ));
    }
    let caps = inventory.usable_capabilities_for_path(resource, &path.relative, now)?;
    if !caps.contains(capability) {
        let mut error = FabricError::new(
            codes::CAPABILITY_MISSING,
            format!(
                "resource {} cannot {} at {}",
                path.resource_id,
                capability,
                if path.relative.is_empty() {
                    "/"
                } else {
                    &path.relative
                }
            ),
        );
        for path_ref in &path.access {
            if let Some(caveat) = &path_ref.caveat {
                error = error.with_reason(format!("{}: {caveat}", path_ref.kind.as_str()));
            }
        }
        return Err(error);
    }
    for access in node.usable_access() {
        let support = support(access.kind, capability);
        if support.is_possible() {
            return Ok(AccessRef {
                id: access.id.clone(),
                kind: access.kind,
                caveat: support.caveat().map(str::to_string),
            });
        }
    }
    Err(FabricError::new(
        codes::NO_ACCESS_PATH,
        format!("node {} has no usable path for {capability}", node.id),
    ))
}

/// Check one capability against a resolved path's effective access and grants.
pub fn require_capability(
    inventory: &Inventory,
    path: &ResolvedPath,
    capability: &Capability,
    now: f64,
) -> Result<()> {
    capability_access(inventory, path, capability, now).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::{WORKSPACE_TEST, WORKSPACE_WRITE};
    use crate::test_support::{fixture_inventory, now};

    fn workspace_id() -> WorkspaceId {
        WorkspaceId::parse("myproject").unwrap()
    }

    #[test]
    fn resolves_aliases_to_the_owning_node() {
        let inventory = fixture_inventory();
        let path = resolve(&inventory, &workspace_id(), "backend/src/main.py", now()).unwrap();
        assert_eq!(path.node_id.as_str(), "backend-server");
        assert_eq!(path.resource_id.as_str(), "backend");
        assert_eq!(path.relative, "src/main.py");
        assert_eq!(path.absolute, "/srv/mirror/src/main.py");
        assert_eq!(path.access[0].kind, AccessKind::Ssh);
    }

    #[test]
    fn the_same_absolute_path_on_two_nodes_is_not_one_file() {
        let inventory = fixture_inventory();
        let backend = resolve(&inventory, &workspace_id(), "backend/shared.py", now()).unwrap();
        let mirror = resolve(&inventory, &workspace_id(), "mirror/shared.py", now()).unwrap();
        assert_eq!(backend.absolute, "/srv/mirror/shared.py");
        assert_eq!(mirror.absolute, "/srv/mirror/shared.py");
        assert_ne!(backend.filesystem_id, mirror.filesystem_id);
        assert!(!same_storage(
            &backend.resource_path(),
            &mirror.resource_path()
        ));
    }

    #[test]
    fn a_shared_filesystem_is_recognised_as_one_authority() {
        let inventory = fixture_inventory();
        let backend = resolve(&inventory, &workspace_id(), "backend/shared.py", now()).unwrap();
        let shared = resolve(&inventory, &workspace_id(), "shared/shared.py", now()).unwrap();
        assert!(same_storage(
            &backend.resource_path(),
            &shared.resource_path()
        ));
    }

    #[test]
    fn traversal_is_refused_before_lookup() {
        let inventory = fixture_inventory();
        let error = resolve(
            &inventory,
            &workspace_id(),
            "backend/../../etc/passwd",
            now(),
        )
        .unwrap_err();
        assert_eq!(error.code, codes::PATH_ESCAPE);
    }

    #[test]
    fn multi_binding_workspace_requires_an_alias() {
        let inventory = fixture_inventory();
        let error = resolve(&inventory, &workspace_id(), "README.md", now()).unwrap_err();
        assert_eq!(error.code, codes::UNKNOWN_ALIAS);
    }

    #[test]
    fn single_binding_workspace_accepts_a_bare_path() {
        let inventory = fixture_inventory();
        let docs = resolve(
            &inventory,
            &WorkspaceId::parse("docs").unwrap(),
            "README.md",
            now(),
        )
        .unwrap();
        assert_eq!(docs.node_id.as_str(), "home");
        assert_eq!(docs.relative, "README.md");
    }

    #[test]
    fn workspace_listing_uses_the_search_grant_at_the_requested_directory() {
        let mut inventory = fixture_inventory();
        let id = WorkspaceId::parse("docs").unwrap();
        let binding = &inventory.workspace(&id).unwrap().bindings[0];
        let uri = binding_uri(&id, binding);
        let resource = binding.resource_id.clone();
        let search = crate::capability::capability(crate::capability::WORKSPACE_SEARCH);
        let grant = inventory
            .grants
            .iter_mut()
            .find(|grant| grant.resource_id == resource && grant.capabilities.contains(&search))
            .unwrap();
        grant.capabilities.remove(&search);
        let mut inherited = grant.clone();
        inherited.id = crate::ids::GrantId::parse("docs-manual-search").unwrap();
        inherited.path_prefix = "manual".into();
        inherited.capabilities = std::collections::BTreeSet::from([search]);
        inventory.grants.push(inherited);
        let search = crate::capability::WORKSPACE_SEARCH;
        assert_eq!(
            resolve_workspace_uri_for(&inventory, &uri, search, now())
                .unwrap_err()
                .code,
            codes::CAPABILITY_MISSING,
        );
        let listing_dir =
            resolve_workspace_uri_for(&inventory, &format!("{uri}manual/"), search, now()).unwrap();
        assert_eq!(listing_dir.relative, "manual");
        assert!(resolve_workspace_uri(&inventory, &format!("{uri}index.md"), now()).is_ok());
    }

    #[test]
    fn logical_uri_requires_the_exact_alias_and_current_grant() {
        let mut inventory = fixture_inventory();
        let id = WorkspaceId::parse("docs").unwrap();
        let binding = &inventory.workspace(&id).unwrap().bindings[0];
        let base = binding_uri(&id, binding);
        let uri = format!("{base}Field%20notes.md");
        let resolved = resolve_workspace_uri(&inventory, &uri, now()).unwrap();
        assert_eq!(resolved.relative, "Field notes.md");
        assert_eq!(resolved.node_id.as_str(), "home");
        assert_eq!(
            resolve_workspace_uri(&inventory, "tofu://workspace/docs/typo/file", now())
                .unwrap_err()
                .code,
            codes::UNKNOWN_ALIAS,
        );
        assert_eq!(
            resolve_workspace_uri(&inventory, &format!("{base}%2e%2e/file"), now())
                .unwrap_err()
                .code,
            codes::PATH_ESCAPE,
        );
        inventory
            .grants
            .retain(|grant| grant.resource_id != resolved.resource_id);
        assert_eq!(
            resolve_workspace_uri(&inventory, &uri, now())
                .unwrap_err()
                .code,
            codes::CAPABILITY_MISSING,
        );
    }

    #[test]
    fn write_is_refused_when_the_grant_is_read_only() {
        let inventory = fixture_inventory();
        let path = resolve(&inventory, &workspace_id(), "backend/src/main.py", now()).unwrap();
        let error = require_capability(
            &inventory,
            &path,
            &crate::capability::capability(WORKSPACE_WRITE),
            now(),
        )
        .unwrap_err();
        assert_eq!(error.code, codes::CAPABILITY_MISSING);
    }

    #[test]
    fn ssh_execution_is_reported_as_conditional() {
        let inventory = fixture_inventory();
        let path = resolve(&inventory, &workspace_id(), "backend/src/main.py", now()).unwrap();
        let access = capability_access(
            &inventory,
            &path,
            &crate::capability::capability(WORKSPACE_TEST),
            now(),
        )
        .unwrap();
        assert!(access.caveat.is_some());
    }

    #[test]
    fn uri_round_trip_preserves_node_and_path() {
        let inventory = fixture_inventory();
        let path = resolve(&inventory, &workspace_id(), "frontend/src/a b.ts", now()).unwrap();
        let uri = path.uri();
        assert_eq!(
            uri,
            "tofu://node/frontend-server/workspace/frontend/src/a%20b.ts"
        );
        let resolved = resolve_uri(&inventory, &uri, now()).unwrap();
        assert_eq!(resolved.node_id.as_str(), "frontend-server");
        assert_eq!(resolved.relative, "src/a b.ts");
    }

    #[test]
    fn uri_cannot_name_a_foreign_node_for_a_resource() {
        let inventory = fixture_inventory();
        let error = resolve_uri(
            &inventory,
            "tofu://node/gpu-server/workspace/backend/x.py",
            now(),
        )
        .unwrap_err();
        assert_eq!(error.code, codes::UNKNOWN_RESOURCE);
    }

    #[test]
    fn read_only_binding_blocks_write_and_exec_even_when_resource_grants_them() {
        let mut inventory = fixture_inventory();
        // Grant WORKSPACE_WRITE and WORKSPACE_EXEC on `backend` resource, then set its
        // workspace binding to ReadOnly.
        let ws = inventory
            .workspaces
            .iter_mut()
            .find(|w| w.id == workspace_id())
            .unwrap();
        let binding = ws
            .bindings
            .iter_mut()
            .find(|b| b.alias == "backend")
            .unwrap();
        let res_id = binding.resource_id.clone();
        binding.mode = WorkspaceMode::ReadOnly;
        for grant in &mut inventory.grants {
            if grant.resource_id == res_id {
                grant
                    .capabilities
                    .insert(crate::capability::capability(WORKSPACE_WRITE));
                grant.capabilities.insert(crate::capability::capability(
                    crate::capability::WORKSPACE_EXEC,
                ));
            }
        }
        let path = resolve(&inventory, &workspace_id(), "backend/src/main.py", now()).unwrap();
        assert!(path.read_only);
        for forbidden in [
            WORKSPACE_WRITE,
            crate::capability::WORKSPACE_EXEC,
            WORKSPACE_TEST,
        ] {
            let err = capability_access(
                &inventory,
                &path,
                &crate::capability::capability(forbidden),
                now(),
            )
            .unwrap_err();
            assert_eq!(
                err.code,
                codes::UNAUTHORIZED,
                "expected UNAUTHORIZED for {forbidden} on ReadOnly binding"
            );
        }
        // Read remains allowed.
        assert!(capability_access(
            &inventory,
            &path,
            &crate::capability::capability(crate::capability::WORKSPACE_READ),
            now(),
        )
        .is_ok());
    }
}
