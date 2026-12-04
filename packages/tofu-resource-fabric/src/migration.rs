//! Content versions and verified copy for workspace relocation.
//! The caller owns resource grants, its migration lease, and the binding CAS.

use serde::{Deserialize, Serialize};

/// A path-independent stamp of names, file bytes, permissions and link targets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeVersion {
    pub sha256: String,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub bytes: u64,
}

#[cfg(unix)]
mod local;

#[cfg(unix)]
pub use local::{copy_verified, tree_version};

use crate::{
    access::AccessKind,
    capability::{capability, WORKSPACE_WRITE},
    registered::config_list,
    workspace::{resolve_uri, DistributedWorkspace, WorkspaceBinding, WorkspaceMode},
    Inventory, NodeId, ResourceId, WorkspaceId,
};
use serde_json::{json, Map, Value};

/// Registered authority at one end of the move. Paths are captured in the
/// immutable approval and re-resolved against current grants before use.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceEndpoint {
    pub node: NodeId,
    pub resource: ResourceId,
    pub root: String,
    pub filesystem: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMove {
    pub workspace: WorkspaceId,
    pub before: WorkspaceBinding,
    pub after: WorkspaceBinding,
    pub source: WorkspaceEndpoint,
    pub target: WorkspaceEndpoint,
}

impl WorkspaceMove {
    pub fn plan(
        inventory: &Inventory,
        workspace: &WorkspaceId,
        alias: Option<&str>,
        resource: &ResourceId,
        copy: bool,
        now: f64,
    ) -> Result<Self, String> {
        let workspace = inventory
            .workspace(workspace)
            .ok_or("Select a registered workspace.")?;
        let before = match alias {
            Some(alias) => workspace.binding_for_alias(alias),
            None if workspace.bindings.len() == 1 => workspace.bindings.first(),
            None => None,
        }
        .ok_or("Choose the workspace binding to move.")?;
        if workspace
            .bindings
            .iter()
            .any(|binding| &binding.resource_id == resource)
        {
            return Err(
                "Choose a target resource that this workspace does not already bind.".into(),
            );
        }
        let source = endpoint(inventory, &before.resource_id, false, now)?;
        let target = endpoint(
            inventory,
            resource,
            copy || before.mode == WorkspaceMode::ReadWrite,
            now,
        )?;
        if source.node != before.node_id {
            return Err(
                "The source resource no longer matches the selected workspace binding.".into(),
            );
        }
        let after = WorkspaceBinding {
            node_id: target.node.clone(),
            resource_id: target.resource.clone(),
            ..before.clone()
        };
        Ok(Self {
            workspace: workspace.id.clone(),
            before: before.clone(),
            after,
            source,
            target,
        })
    }

    pub fn reverse(&self) -> Self {
        Self {
            workspace: self.workspace.clone(),
            before: self.after.clone(),
            after: self.before.clone(),
            source: self.target.clone(),
            target: self.source.clone(),
        }
    }

    pub fn revalidate(&self, inventory: &Inventory, copy: bool, now: f64) -> Result<(), String> {
        let current = Self::plan(
            inventory,
            &self.workspace,
            Some(&self.before.alias),
            &self.after.resource_id,
            copy,
            now,
        )?;
        if current != *self {
            return Err(
                "A workspace binding or its registered storage changed during the move.".into(),
            );
        }
        Ok(())
    }

    pub fn apply(&self, config: &mut Map<String, Value>) -> Result<(), String> {
        let mut workspaces: Vec<DistributedWorkspace> = config_list(config, "workspaces")?;
        let workspace = workspaces
            .iter_mut()
            .find(|workspace| workspace.id == self.workspace)
            .ok_or("The workspace registration changed.")?;
        let binding = workspace
            .bindings
            .iter_mut()
            .find(|binding| binding.alias == self.before.alias)
            .ok_or("The workspace binding changed.")?;
        if *binding != self.before {
            return Err("The workspace binding changed.".into());
        }
        *binding = self.after.clone();
        workspace.validate().map_err(|error| error.message)?;
        config.insert("workspaces".into(), json!(workspaces));
        Ok(())
    }
}

fn endpoint(
    inventory: &Inventory,
    id: &ResourceId,
    write: bool,
    now: f64,
) -> Result<WorkspaceEndpoint, String> {
    let (node, resource) = inventory
        .resource(id)
        .ok_or("Select a registered workspace resource.")?;
    let path = resolve_uri(
        inventory,
        &format!("tofu://node/{}/workspace/{id}/", node.id),
        now,
    )
    .map_err(|error| error.message)?;
    if !path
        .access
        .iter()
        .any(|access| access.kind == AccessKind::Local)
    {
        return Err("This move requires both registered directories to be mounted on Home.".into());
    }
    if write {
        let granted = inventory
            .usable_capabilities_for_path(resource, "", now)
            .map_err(|error| error.message)?;
        if path.read_only || !granted.contains(&capability(WORKSPACE_WRITE)) {
            return Err("The destination requires a current write grant at its root.".into());
        }
    }
    Ok(WorkspaceEndpoint {
        node: path.node_id,
        resource: path.resource_id,
        root: path.absolute,
        filesystem: path.filesystem_id,
    })
}
