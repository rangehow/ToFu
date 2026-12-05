//! Resolve an owner-scoped workspace address against the live resource binding
//! and serve filesystem requests through the authorized transport.

use super::{build_inventory, load_config, now_millis, workspace_lease, NativeRoutes};
use super::workspace_remote_write::{Binding, MutationInput};
use crate::routes::{desktop_workspace, devices::registered_resource_node_link};
use rustix::fs::FlockOperation;
use std::{io, os::fd::OwnedFd, path::Path};
use tofu_resource_fabric::{
    capability::{WORKSPACE_EXEC, WORKSPACE_READ, WORKSPACE_WRITE},
    command_services::CommandServices,
    joint_placement::check_runtime_requirements,
    migration::{mutate_file, upload_file, SshWorkspaceConnection},
    network::relay_socket::{CommandNetworkRequest, HomeWorkspaceCommand, WorkspaceDispatch},
    native_workspace::{NativeWorkspaceList, NativeWorkspaceRead, EXECUTE, LIST, READ},
    registered::config_list,
    workspace::{logical_workspace_uri, parse_workspace_uri, resolve_workspace_uri_for, DistributedWorkspace, ResolvedPath, WorkspaceSelector},
    workspace_execution::{CommandServiceReviews, WorkspaceExecReply, WorkspaceExecRequest, WorkspaceExecutionApproval},
    workspace_file::{FilePrefix, WorkspaceReadOperation, WorkspaceReadRequest},
    workspace_mutation::{FileMutation, MutationReceipt, WorkspaceMutationRequest, WorkspaceUploadRequest},
    AccessKind, Inventory, WorkspaceId,
};

pub(super) enum WorkspaceCommandTarget {
    Local(ResolvedPath),
    Paired {
        path: ResolvedPath,
        link: desktop_workspace::Link,
        http: std::collections::BTreeSet<tofu_resource_fabric::ServiceId>,
    },
}

impl NativeRoutes {
    pub(super) async fn open_home_workspace(
        &self, inventory: &Inventory, path: &ResolvedPath,
    ) -> io::Result<OwnedFd> {
        let root = inventory.resource(&path.resource_id)
            .and_then(|(_, resource)| resource.workspace_root())
            .ok_or_else(|| io::Error::other("The registered workspace inventory is unavailable."))?
            .root.path.clone();
        let data = self.data_dir();
        let relative = path.relative.clone();
        tokio::task::spawn_blocking(move || {
            let root = Path::new(&root);
            let protected = data.canonicalize()?;
            if root.starts_with(&protected) || protected.starts_with(root) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                    "The workspace directory overlaps Home server storage."));
            }
            tofu_resource_fabric::migration::open_workspace_directory(root, &relative)
        }).await.map_err(io::Error::other)?
    }

    async fn lease_registered_workspace(
        &self, owner: i64, uri: String, selection: Option<&WorkspaceSelector>, file_required: bool,
    ) -> io::Result<(WorkspaceId, String, OwnedFd, String)> {
        if owner <= 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let explicit = selection.is_none().then(|| parse_workspace_uri(&uri)).transpose().map_err(io::Error::other)?;
        if file_required && explicit.as_ref().is_some_and(|(_, _, relative)| relative.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A workspace file path is required.",
            ));
        }
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let workspaces: Vec<DistributedWorkspace> =
            config_list(&config, "workspaces").map_err(io::Error::other)?;
        let (workspace, alias, uri) = if let Some(selection) = selection {
            let (workspace, alias, relative) = selection.resolve(&workspaces).map_err(io::Error::other)?;
            let uri = logical_workspace_uri(&workspace, &alias, &relative);
            (workspace, alias, uri)
        } else {
            let (workspace, alias, _) = explicit.expect("parsed explicit workspace address");
            if !workspaces.iter().any(|entry| {
                entry.id == workspace && entry.binding_for_alias(&alias).is_some()
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "The workspace binding is not registered.",
                ));
            }
            (workspace, alias, uri)
        };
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
        Ok((workspace, alias, lease, uri))
    }

    pub(super) async fn workspace_command_target(
        &self, owner: i64, inventory: &Inventory, config: &serde_json::Map<String, serde_json::Value>,
        uri: &str, services: &CommandServices, now: f64, home_only: bool,
    ) -> io::Result<(WorkspaceCommandTarget, Option<WorkspaceExecutionApproval>)> {
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (path, approval) = match resolve_workspace_uri_for(inventory, uri, WORKSPACE_EXEC, now) {
            Ok(path) => {
                resolve_workspace_uri_for(inventory, uri, WORKSPACE_WRITE, now)
                    .map_err(io::Error::other)?;
                (path, None)
            }
            Err(error) => {
                let writable = resolve_workspace_uri_for(inventory, uri, WORKSPACE_WRITE, now)
                    .map_err(|_| io::Error::other(error.clone()))?;
                let Some(approval) = WorkspaceExecutionApproval::missing_grant(inventory, &writable, now) else {
                    return Err(io::Error::other(error));
                };
                (writable, Some(approval))
            }
        };
        if path.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The workspace binding is read-only."));
        }
        if path.node_id == inventory.home.node_id
            && path.access.iter().any(|access| access.kind == AccessKind::Local)
        {
            return Ok((WorkspaceCommandTarget::Local(path), approval));
        }
        if home_only {
            return Err(io::Error::new(io::ErrorKind::Unsupported,
                "Custom environment and direct background execution require a Home workspace."));
        }
        let unavailable_node = || io::Error::new(io::ErrorKind::NotConnected,
            "Run a registered workspace command on a paired Linux node with workspace execution enabled.");
        if !path.access.iter().any(|access| access.kind == AccessKind::Native) {
            return Err(unavailable_node());
        }
        let node = path.node_id.clone();
        let (policy, _) = super::super::read_device_policy(self, owner).await.map_err(|_| unavailable())?;
        if super::super::ceiling_tiers(&policy, node.as_str())["exec"] != true {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Home does not allow execution on this node."));
        }
        let link = registered_resource_node_link(self, owner, "", node.as_str()).await
            .map_err(|_| unavailable())?
            .filter(|link| self.desktop_commands.workspace_operation_available(link, EXECUTE))
            .ok_or_else(unavailable_node)?;
        let http = super::public_page::resolve_command_http(config, &node, &services.service_ids())?;
        if !services.is_empty() {
            let has_web = services.web().next().is_some();
            let minimum = if !http.is_empty() {
                tofu_resource_fabric::native_workspace::EXEC_SERVICES_NAMED_HTTP_VERSION
            } else if has_web {
                tofu_resource_fabric::native_workspace::EXEC_SERVICES_WEB_VERSION
            } else {
                1
            };
            if !self.desktop_commands.workspace_command_services_available(&link, minimum) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    if !http.is_empty() { "Update the paired workspace node to use named HTTP services in commands." }
                    else if has_web { "The paired workspace node needs the command web service feature." }
                    else { "The paired workspace node needs the command TCP service feature." },
                ));
            }
        }
        Ok((WorkspaceCommandTarget::Paired { path, link, http }, approval))
    }

    pub(crate) async fn execute_workspace(
        &self, owner: i64, mut request: WorkspaceExecRequest,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<WorkspaceDispatch> {
        request.validate()?;
        let selection = request.selection.take();
        let (workspace, alias, lease, uri) = self
            .lease_registered_workspace(owner, request.uri, selection.as_ref(), false).await?;
        request.uri = uri;
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config).await
            .map_err(|_| unavailable())?.map_err(io::Error::other)?;
        let now = now_millis() as f64 / 1000.0;
        let (target, approval) = self.workspace_command_target(
            owner, &inventory, &config, &request.uri, &request.services, now,
            request.home_only,
        ).await?;
        let (path, link, http) = match target {
            WorkspaceCommandTarget::Local(path) => {
                let directory = self.open_home_workspace(&inventory, &path).await?;
                if *stop.borrow() {
                    return Ok(WorkspaceDispatch::Remote(WorkspaceExecReply::Stopped { entered: false }));
                }
                if let Some(approval) = approval {
                    let network = CommandNetworkRequest::from_services(&request.services);
                    let reviews = match self.admit_home_command_network(owner, &network).await {
                        Ok(_) => Vec::new(),
                        Err(error) => error.get_ref().and_then(|source| source.downcast_ref::<CommandServiceReviews>())
                            .map(|reviews| reviews.0.clone()).ok_or(error)?,
                    };
                    return Ok(WorkspaceDispatch::Remote(WorkspaceExecReply::refused_for_reviews(Some(approval), reviews)));
                }
                return Ok(WorkspaceDispatch::Local(HomeWorkspaceCommand::new(directory, lease)));
            }
            WorkspaceCommandTarget::Paired { path, link, http } => (path, link, http),
        };
        let node = path.node_id.clone();
        let consumer = Some((&node, link.credential.as_str()));
        let pages = request.services.web().map(|(_, page)| page.clone()).collect();
        request.services.resolve_http(&http)?;
        self.check_command_http(owner, consumer, http).await?;
        check_runtime_requirements(&inventory, &node, &request.runtimes, now).map_err(io::Error::other)?;
        let service_reviews = self.command_web_reviews(owner, consumer, pages, &config, Some(&inventory)).await?;
        let tcp = request.services.service_ids();
        if !tcp.is_empty() && (selection.is_some() || approval.is_some() || !service_reviews.is_empty()) {
            self.check_tcp_service_placement(owner, Some(&link), &node, &config, &tcp)
                .await.map_err(io::Error::other)?;
        }
        if *stop.borrow() {
            return Ok(WorkspaceDispatch::Remote(WorkspaceExecReply::Stopped { entered: false }));
        }
        if approval.is_some() || !service_reviews.is_empty() {
            return Ok(WorkspaceDispatch::Remote(WorkspaceExecReply::refused_for_reviews(approval, service_reviews)));
        }
        let (_, resource) = inventory.resource(&path.resource_id).ok_or_else(unavailable)?;
        let root = resource.workspace_root().ok_or_else(unavailable)?.root.path.clone();
        let binding = Binding { owner, workspace: &workspace, alias: &alias };
        let result = binding.execute(self, link, path, root, request, stop).await;
        drop(lease);
        let result = result?;
        let reply = match (result.receipt, result.output) {
            (MutationReceipt::Applied { .. } | MutationReceipt::CommandFinished { .. }, Some(output)) => {
                WorkspaceExecReply::Finished { node, output }
            }
            (MutationReceipt::CommandFinished { cancelled: true }, None) => {
                WorkspaceExecReply::Stopped { entered: true }
            }
            (MutationReceipt::Refused { detail }, _) => WorkspaceExecReply::Refused { detail, approval: None, service_reviews: Vec::new() },
            (MutationReceipt::NotStarted, _) => WorkspaceExecReply::Stopped { entered: false },
            _ => WorkspaceExecReply::Unknown {
                detail: format!("The command on {node} has no confirmed output. Inspect the workspace before retrying."),
            },
        };
        Ok(WorkspaceDispatch::Remote(reply))
    }

    pub(crate) async fn mutate_workspace(
        &self,
        owner: i64,
        request: WorkspaceMutationRequest,
    ) -> io::Result<String> {
        self.apply_workspace_file(owner, request.uri, MutationInput::Text(request.operation)).await
    }

    pub(crate) async fn upload_workspace(
        &self, owner: i64, request: WorkspaceUploadRequest, body: tokio::net::unix::OwnedReadHalf,
    ) -> io::Result<String> {
        self.apply_workspace_file(owner, request.uri, MutationInput::Upload(request.file, body)).await
    }

    async fn apply_workspace_file(
        &self, owner: i64, uri: String, input: MutationInput,
    ) -> io::Result<String> {
        let (workspace, alias, lease, uri) = self.lease_registered_workspace(owner, uri, None, true).await?;
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        // Resolve after taking the same lease as migration cutover.
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(io::Error::other)?;
        let now = now_millis() as f64 / 1000.0;
        let path = resolve_workspace_uri_for(
            &inventory,
            &uri,
            WORKSPACE_WRITE,
            now,
        )
        .map_err(io::Error::other)?;
        if matches!(&input, MutationInput::Text(FileMutation::Edit { .. })) {
            // Matching user-supplied anchors exposes facts about the file.
            resolve_workspace_uri_for(&inventory, &uri, WORKSPACE_READ, now)
                .map_err(io::Error::other)?;
        }
        if path.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The workspace binding is read-only."));
        }
        let (_, resource) = inventory.resource(&path.resource_id).ok_or_else(unavailable)?;
        let root = resource.workspace_root().ok_or_else(unavailable)?.root.path.clone();
        if path.node_id == inventory.home.node_id
            && path.access.iter().any(|access| access.kind == AccessKind::Local)
        {
            let runtime = tokio::runtime::Handle::current();
            let summary = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                let root = Path::new(&root);
                match input {
                    MutationInput::Text(operation) => mutate_file(root, &path.relative, operation),
                    MutationInput::Upload(file, body) => {
                        upload_file(root, &path.relative, file, BlockingUpload { body, runtime })
                    }
                }
            }).await.map_err(io::Error::other)??;
            return Ok(format!("{summary} to {uri}"));
        }

        let binding = Binding { owner, workspace: &workspace, alias: &alias };
        let receipt = binding.mutate(self, "", &inventory, path, root, input).await;
        drop(lease);
        match receipt? {
            MutationReceipt::Applied { summary } => Ok(format!("{summary} to {uri}")),
            MutationReceipt::Refused { detail } => Err(io::Error::other(detail)),
            MutationReceipt::NotStarted => Err(io::Error::other("The remote write ended before it changed the file.")),
            MutationReceipt::Unknown | MutationReceipt::Busy | MutationReceipt::CommandRunning { .. } | MutationReceipt::CommandFinished { .. } => Err(io::Error::new(io::ErrorKind::ConnectionAborted,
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


// The POSIX staging writer runs on a blocking thread. The socket remains on
// the Home runtime so its read can yield without buffering the whole file.
struct BlockingUpload {
    body: tokio::net::unix::OwnedReadHalf,
    runtime: tokio::runtime::Handle,
}

impl io::Read for BlockingUpload {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        use tokio::io::AsyncReadExt;
        self.runtime.block_on(self.body.read(buffer))
    }
}
