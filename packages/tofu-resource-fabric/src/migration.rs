//! Content versions and verified copy for workspace relocation.
//! The caller owns resource grants, its migration lease, and the binding CAS.

use serde::{Deserialize, Serialize};

pub mod selection;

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
pub use local::{
    copy_verified, export_tree, import_tree, list_directory, mutate_file, open_workspace_directory,
    read_file_prefix, transport_tree_version, tree_version, upload_file, workspace_regular_file,
    FileAccess, FileCreationConflict, FileDurabilityError, FileQuoteMatch, FileTextSnapshot,
    ScopedFilesystem,
};

#[cfg(unix)]
mod transfer;
#[cfg(unix)]
pub use transfer::{
    endpoint_version, run_workspace_transport, stream_workspace_from, stream_workspace_to,
    transfer_verified, SshWorkspaceConnection, WORKSPACE_TRANSPORT,
};

use crate::{
    access::{AccessKind, SshAccess},
    capability::{capability, WORKSPACE_WRITE},
    ids::AccessId,
    registered::config_list,
    workspace::{resolve_uri, DistributedWorkspace, WorkspaceBinding, WorkspaceMode},
    Inventory, NodeId, ResourceId, WorkspaceId,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// Registered authority at one end of the move. Paths are captured in the
/// immutable approval and re-resolved against current grants before use.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceEndpoint {
    pub node: NodeId,
    pub resource: ResourceId,
    pub root: String,
    pub filesystem: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh: Option<SshEndpoint>,
    #[serde(default, skip_serializing_if = "is_false")]
    native: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshEndpoint {
    access_id: AccessId,
    settings_sha256: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl WorkspaceEndpoint {
    pub fn is_home_path(&self) -> bool {
        self.ssh.is_none() && !self.native
    }

    pub fn uses_native_bridge(&self) -> bool {
        self.native
    }

    pub fn ssh_access<'a>(
        &self,
        inventory: &'a Inventory,
    ) -> Result<Option<&'a SshAccess>, String> {
        let Some(pinned) = &self.ssh else {
            return Ok(None);
        };
        inventory
            .node(&self.node)
            .and_then(|node| {
                node.usable_access()
                    .into_iter()
                    .find(|path| path.id == pinned.access_id)
            })
            .and_then(|path| path.ssh.as_ref())
            .filter(|access| ssh_settings_version(access) == pinned.settings_sha256)
            .map(Some)
            .ok_or_else(|| {
                "The registered SSH connection changed during the workspace move.".into()
            })
    }
}

fn ssh_settings_version(access: &SshAccess) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(access).expect("serializable SSH settings"))
    )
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
        if source.node == target.node || source.filesystem == target.filesystem {
            let source_root = std::path::Path::new(&source.root);
            let target_root = std::path::Path::new(&target.root);
            if source_root.starts_with(target_root) || target_root.starts_with(source_root) {
                return Err("The source and target workspace paths overlap.".into());
            }
        }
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
        self.project_binding(&mut workspaces)?;
        config.insert("workspaces".into(), json!(workspaces));
        Ok(())
    }

    /// Apply the same binding check to an ephemeral inventory or a durable change.
    pub fn project_binding(&self, workspaces: &mut [DistributedWorkspace]) -> Result<(), String> {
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
        workspace.validate().map_err(|error| error.message)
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
    let local = path
        .access
        .iter()
        .any(|access| access.kind == AccessKind::Local);
    let native = !local
        && path
            .access
            .iter()
            .any(|access| access.kind == AccessKind::Native)
        && inventory.manifest(&node.id).is_some_and(|manifest| {
            !manifest.is_expired(now) && manifest.supports_feature(crate::native_workspace::FEATURE)
        });
    let ssh = if local || native {
        None
    } else {
        let route = path
            .access
            .iter()
            .find(|access| access.kind == AccessKind::Ssh)
            .and_then(|access| {
                node.usable_access()
                    .into_iter()
                    .find(|path| path.id == access.id)
            })
            .ok_or(
                "Choose a mounted, native, or registered SSH workspace with file transport available.",
            )?;
        let settings = route
            .ssh
            .as_ref()
            .ok_or("The SSH connection is unavailable.")?;
        Some(SshEndpoint {
            access_id: route.id.clone(),
            settings_sha256: ssh_settings_version(settings),
        })
    };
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
        ssh,
        native,
    })
}
