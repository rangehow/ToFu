//! Resolve an owner-scoped workspace address against the live resource binding
//! and serve filesystem requests through the authorized transport.

use super::{build_inventory, load_config, now_millis, workspace_lease, NativeRoutes};
use crate::routes::{desktop_workspace, devices::registered_resource_node_link};
use rustix::fs::FlockOperation;
use std::{io, path::Path};
use tofu_resource_fabric::{
    capability::{WORKSPACE_READ, WORKSPACE_WRITE},
    migration::{mutate_file, SshWorkspaceReader},
    native_workspace::{NativeWorkspaceList, NativeWorkspaceRead, LIST, READ},
    registered::config_list,
    workspace::{parse_workspace_uri, resolve_workspace_uri_for, DistributedWorkspace},
    workspace_file::{FilePrefix, WorkspaceReadOperation, WorkspaceReadRequest},
    workspace_mutation::{FileMutation, WorkspaceMutationRequest},
    AccessKind,
};

impl NativeRoutes {
    pub(crate) async fn mutate_home_workspace(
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
        let lease = tokio::task::spawn_blocking(move || {
            workspace_lease::acquire(
                &data,
                owner as u64,
                &workspace,
                &alias,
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
        if path.node_id != inventory.home.node_id
            || !path.access.iter().any(|access| access.kind == AccessKind::Local)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "File modifications at a logical address currently require a Home-backed workspace.",
            ));
        }
        let (_, resource) = inventory.resource(&path.resource_id).ok_or_else(unavailable)?;
        let root = resource.workspace_root().ok_or_else(unavailable)?.root.path.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let receipt = mutate_file(Path::new(&root), &path.relative, request.operation)?;
            Ok(format!("{receipt} to {}", request.uri))
        })
        .await
        .map_err(io::Error::other)?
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
                        tokio::task::spawn_blocking(move || SshWorkspaceReader::prepare(&ssh))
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
