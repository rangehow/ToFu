//! Resolve an owner-scoped workspace address against the live resource binding
//! and serve filesystem requests through the authorized transport.

use super::{build_inventory, load_config, now_millis, workspace_lease, NativeRoutes};
use super::workspace_remote_write::Binding;
use crate::routes::{desktop_workspace, devices::registered_resource_node_link};
use rustix::fs::FlockOperation;
use std::{io, path::Path};
use tofu_resource_fabric::{
    capability::{WORKSPACE_READ, WORKSPACE_WRITE},
    migration::{mutate_file, SshWorkspaceConnection},
    native_workspace::{NativeWorkspaceList, NativeWorkspaceRead, LIST, READ},
    registered::config_list,
    workspace::{parse_workspace_uri, resolve_workspace_uri_for, DistributedWorkspace},
    workspace_file::{FilePrefix, WorkspaceReadOperation, WorkspaceReadRequest},
    workspace_mutation::{FileMutation, MutationReceipt, WorkspaceMutationRequest},
    AccessKind,
};

impl NativeRoutes {
    pub(crate) async fn mutate_workspace(
        &self,
        owner: i64,
        request: WorkspaceMutationRequest,
    ) -> io::Result<String> {
        if owner <= 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (workspace, alias, relative) =
            parse_workspace_uri(&request.uri).map_err(io::Error::other)?;
        if relative.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A workspace file path is required.",
            ));
        }
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let workspaces: Vec<DistributedWorkspace> =
            config_list(&config, "workspaces").map_err(io::Error::other)?;
        if !workspaces.iter().any(|entry| {
            entry.id == workspace && entry.binding_for_alias(&alias).is_some()
        }) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The workspace binding is not registered.",
            ));
        }
        let data = self.data_dir();
        let leased_workspace = workspace.clone();
        let leased_alias = alias.clone();
        let lease = tokio::task::spawn_blocking(move || {
            workspace_lease::acquire(
                &data,
                owner as u64,
                &leased_workspace,
                &leased_alias,
                FlockOperation::NonBlockingLockShared,
            )
        })
        .await
        .map_err(io::Error::other)?
        .map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(error.kind(), "This workspace binding has a migration in progress.")
            } else {
                error
            }
        })?;
        // Resolve after taking the same lease as migration cutover.
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(io::Error::other)?;
        let now = now_millis() as f64 / 1000.0;
        let path = resolve_workspace_uri_for(
            &inventory,
            &request.uri,
            WORKSPACE_WRITE,
            now,
        )
        .map_err(io::Error::other)?;
        if matches!(&request.operation, FileMutation::Edit { .. }) {
            // Matching user-supplied anchors exposes facts about the file.
            resolve_workspace_uri_for(&inventory, &request.uri, WORKSPACE_READ, now)
                .map_err(io::Error::other)?;
        }
        if path.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The workspace binding is read-only."));
        }
        let (_, resource) = inventory.resource(&path.resource_id).ok_or_else(unavailable)?;
        let root = resource.workspace_root().ok_or_else(unavailable)?.root.path.clone();
        let uri = request.uri;
        if path.node_id == inventory.home.node_id
            && path.access.iter().any(|access| access.kind == AccessKind::Local)
        {
            let summary = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                mutate_file(Path::new(&root), &path.relative, request.operation)
            }).await.map_err(io::Error::other)??;
            return Ok(format!("{summary} to {uri}"));
        }

        let binding = Binding { owner, workspace: &workspace, alias: &alias };
        let receipt = binding.mutate(self, "", &inventory, path, root, request.operation).await;
        drop(lease);
        match receipt? {
            MutationReceipt::Applied { summary } => Ok(format!("{summary} to {uri}")),
            MutationReceipt::Refused { detail } => Err(io::Error::other(detail)),
            MutationReceipt::NotStarted => Err(io::Error::other("The remote write ended before it changed the file.")),
            MutationReceipt::Unknown => Err(io::Error::new(io::ErrorKind::ConnectionAborted,
                format!("The write to {uri} is unconfirmed. Read the file before retrying."))),
        }
    }

    pub(crate) async fn read_workspace(
        &self,
        owner: i64,
        tenant: &str,
        request: WorkspaceReadRequest,
    ) -> io::Result<FilePrefix> {
        if owner <= 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(io::Error::other)?;
        let path = resolve_workspace_uri_for(
            &inventory,
            request.uri(),
            request.capability(),
            now_millis() as f64 / 1000.0,
        )
        .map_err(io::Error::other)?;
        if path.node_id != inventory.home.node_id && matches!(&request, WorkspaceReadRequest::File(_)) {
            Binding { owner, workspace: &path.workspace_id, alias: &path.alias }
                .reconcile(self).await?;
        }
        let (node, resource) = inventory
            .resource(&path.resource_id)
            .ok_or_else(unavailable)?;
        let root = resource
            .workspace_root()
            .ok_or_else(unavailable)?
            .root
            .path
            .clone();
        let request = request.at(path.relative);
        let max_bytes = request.max_bytes();

        for access in path.access {
            match access.kind {
                AccessKind::Local if node.id == inventory.home.node_id => {
                    return tokio::task::spawn_blocking(move || {
                        request.read_from(Path::new(&root))
                    })
                    .await
                    .map_err(io::Error::other)?;
                }
                AccessKind::Native => {
                    let Some(link) =
                        registered_resource_node_link(self, owner, tenant, node.id.as_str())
                            .await
                            .map_err(|_| unavailable())?
                    else {
                        continue;
                    };
                    let operation = match &request {
                        WorkspaceReadOperation::File(_) => READ,
                        WorkspaceReadOperation::Directory(_) => LIST,
                    };
                    if !self
                        .desktop_commands
                        .workspace_operation_available(&link, operation)
                    {
                        continue;
                    }
                    let params = match request {
                        WorkspaceReadOperation::File(file) => {
                            serde_json::to_value(NativeWorkspaceRead {
                                root_id: path.resource_id,
                                root_path: root,
                                file,
                            })
                        }
                        WorkspaceReadOperation::Directory(directory) => {
                            serde_json::to_value(NativeWorkspaceList {
                                root_id: path.resource_id,
                                root_path: root,
                                directory,
                            })
                        }
                    }
                    .map_err(io::Error::other)?;
                    return self
                        .workspace_bridge
                        .read(self, &link, operation, params, max_bytes)
                        .await;
                }
                AccessKind::Ssh => {
                    let Some(ssh) = node
                        .find_access(&access.id)
                        .and_then(|path| path.ssh.clone())
                    else {
                        continue;
                    };
                    let reader =
                        tokio::task::spawn_blocking(move || SshWorkspaceConnection::prepare(&ssh))
                            .await
                            .map_err(io::Error::other)??;
                    let mut process =
                        tokio::process::Command::from(reader.command(Path::new(&root), &request)?);
                    let mut child = process.kill_on_drop(true).spawn()?;
                    let mut stdout = child.stdout.take().expect("piped SSH workspace output");
                    let prefix = desktop_workspace::read_file_prefix(&mut stdout, max_bytes).await;
                    if prefix
                        .as_ref()
                        .is_err_and(|error| error.kind() != io::ErrorKind::UnexpectedEof)
                    {
                        return prefix;
                    }
                    reader.check_status(child.wait().await?)?;
                    return prefix;
                }
                _ => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "The workspace has no available path for this operation. For a paired node, check its connection and tofu-node version.",
        ))
    }
}
