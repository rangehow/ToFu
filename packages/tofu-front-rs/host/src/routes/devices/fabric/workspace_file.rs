//! Resolve an owner-scoped workspace address against the live resource binding
//! and serve read-only filesystem requests through the authorized transport.

use super::{build_inventory, load_config, now_millis, NativeRoutes};
use crate::routes::{desktop_workspace, devices::registered_resource_node_link};
use std::{io, path::Path};
use tofu_resource_fabric::{
    migration::SshWorkspaceReader,
    native_workspace::{NativeWorkspaceList, NativeWorkspaceRead, LIST, READ},
    workspace::resolve_workspace_uri_for,
    workspace_file::{FilePrefix, WorkspaceReadOperation, WorkspaceReadRequest},
    AccessKind,
};

impl NativeRoutes {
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
