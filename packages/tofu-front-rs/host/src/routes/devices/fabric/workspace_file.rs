//! Resolve an owner-scoped workspace address against the live resource binding
//! and serve filesystem requests through the authorized transport.

use super::workspace_remote_write::{Binding, MutationInput};
use super::{build_inventory, load_config, now_millis, workspace_lease, NativeRoutes};
use crate::routes::{desktop_workspace, devices::registered_resource_node_link};
use rustix::fs::FlockOperation;
use serde_json::{Map, Value};
use std::{
    collections::BTreeSet,
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
};
use tofu_resource_fabric::{
    capability::{WORKSPACE_EXEC, WORKSPACE_READ, WORKSPACE_WRITE},
    command_services::CommandServices,
    joint_placement::check_runtime_requirements,
    migration::{mutate_file, upload_file, SshWorkspaceConnection},
    native_workspace::{NativeWorkspaceList, NativeWorkspaceRead, EXECUTE, LIST, READ},
    network::relay_socket::{HomeWorkspaceCommand, WorkspaceDispatch},
    placement_advice::WorkspaceCandidates,
    registered::config_list,
    workspace::{
        logical_workspace_uri, parse_workspace_uri, resolve_workspace_uri_for,
        DistributedWorkspace, ResolvedPath, WorkspaceSelector,
    },
    workspace_execution::{WorkspaceExecReply, WorkspaceExecRequest, WorkspaceExecutionApproval},
    workspace_file::{FilePrefix, WorkspaceReadOperation, WorkspaceReadRequest},
    workspace_mutation::{
        FileMutation, MutationReceipt, WorkspaceMutationRequest, WorkspaceUploadRequest,
    },
    AccessKind, Inventory, WorkspaceId,
};

pub(super) enum WorkspaceCommandTarget {
    Local(ResolvedPath),
    Paired {
        path: ResolvedPath,
        link: desktop_workspace::Link,
    },
}

struct LeasedCommandWorkspace {
    workspace: WorkspaceId,
    alias: String,
    lease: OwnedFd,
    uri: String,
}

struct WorkspaceCommandInventory {
    config: Map<String, Value>,
    revision: i64,
    inventory: Inventory,
}

fn workspace_inventory_unavailable() -> io::Error {
    io::Error::other("The registered workspace inventory is unavailable.")
}

fn unentered_workspace_stop() -> WorkspaceDispatch {
    WorkspaceDispatch::Remote(WorkspaceExecReply::Stopped { entered: false })
}

enum CommandAdmission {
    Accepted(Box<PreparedWorkspaceCommand>),
    Review(WorkspaceExecReply),
}

struct PairedWorkspaceCommand {
    workspace: LeasedCommandWorkspace,
    path: ResolvedPath,
    root: String,
    link: desktop_workspace::Link,
    http: BTreeSet<tofu_resource_fabric::ServiceId>,
    inherited_services: Option<CommandServices>,
}

enum PreparedWorkspaceCommand {
    Local(HomeWorkspaceCommand),
    Paired(Box<PairedWorkspaceCommand>),
}

impl NativeRoutes {
    pub(super) async fn open_home_workspace(
        &self,
        inventory: &Inventory,
        path: &ResolvedPath,
    ) -> io::Result<OwnedFd> {
        let root = inventory
            .resource(&path.resource_id)
            .and_then(|(_, resource)| resource.workspace_root())
            .ok_or_else(|| io::Error::other("The registered workspace inventory is unavailable."))?
            .root
            .path
            .clone();
        let data = self.data_dir();
        let relative = path.relative.clone();
        tokio::task::spawn_blocking(move || {
            let root = Path::new(&root);
            let protected = data.canonicalize()?;
            if root.starts_with(&protected) || protected.starts_with(root) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "The workspace directory overlaps Home server storage.",
                ));
            }
            tofu_resource_fabric::migration::open_workspace_directory(root, &relative)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn lease_registered_workspace(
        &self,
        owner: i64,
        uri: String,
        selection: Option<&WorkspaceSelector>,
        file_required: bool,
    ) -> io::Result<(WorkspaceId, String, OwnedFd, String)> {
        if owner <= 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let explicit = selection
            .is_none()
            .then(|| parse_workspace_uri(&uri))
            .transpose()
            .map_err(io::Error::other)?;
        if file_required
            && explicit
                .as_ref()
                .is_some_and(|(_, _, relative)| relative.is_empty())
        {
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
            let (workspace, alias, relative) =
                selection.resolve(&workspaces).map_err(io::Error::other)?;
            let uri = logical_workspace_uri(&workspace, &alias, &relative);
            (workspace, alias, uri)
        } else {
            let (workspace, alias, _) = explicit.expect("parsed explicit workspace address");
            if !workspaces
                .iter()
                .any(|entry| entry.id == workspace && entry.binding_for_alias(&alias).is_some())
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "The workspace binding is not registered.",
                ));
            }
            (workspace, alias, uri)
        };
        let lease = self
            .lease_workspace_binding(owner, workspace.clone(), alias.clone())
            .await?;
        Ok((workspace, alias, lease, uri))
    }

    async fn lease_workspace_binding(
        &self,
        owner: i64,
        workspace: WorkspaceId,
        alias: String,
    ) -> io::Result<OwnedFd> {
        let data = self.data_dir();
        tokio::task::spawn_blocking(move || {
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
                io::Error::new(
                    error.kind(),
                    "This workspace binding has a migration in progress.",
                )
            } else {
                error
            }
        })
    }

    pub(super) async fn workspace_command_target(
        &self,
        owner: i64,
        inventory: &Inventory,
        uri: &str,
        now: f64,
        home_only: bool,
    ) -> io::Result<(WorkspaceCommandTarget, Option<WorkspaceExecutionApproval>)> {
        let (path, approval) = match resolve_workspace_uri_for(inventory, uri, WORKSPACE_EXEC, now)
        {
            Ok(path) => {
                resolve_workspace_uri_for(inventory, uri, WORKSPACE_WRITE, now)
                    .map_err(io::Error::other)?;
                (path, None)
            }
            Err(error) => {
                let writable = resolve_workspace_uri_for(inventory, uri, WORKSPACE_WRITE, now)
                    .map_err(|_| io::Error::other(error.clone()))?;
                let Some(approval) =
                    WorkspaceExecutionApproval::missing_grant(inventory, &writable, now)
                else {
                    return Err(io::Error::other(error));
                };
                (writable, Some(approval))
            }
        };
        if path.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The workspace binding is read-only.",
            ));
        }
        if path.node_id == inventory.home.node_id
            && path
                .access
                .iter()
                .any(|access| access.kind == AccessKind::Local)
        {
            return Ok((WorkspaceCommandTarget::Local(path), approval));
        }
        if home_only {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Custom environment and direct background execution require a Home workspace.",
            ));
        }
        let unavailable_node = || {
            io::Error::new(io::ErrorKind::NotConnected,
            "Run a registered workspace command on a paired Linux node with workspace execution enabled.")
        };
        if !path
            .access
            .iter()
            .any(|access| access.kind == AccessKind::Native)
        {
            return Err(unavailable_node());
        }
        let link = self
            .workspace_execution_link(owner, path.node_id.as_str())
            .await?;
        Ok((WorkspaceCommandTarget::Paired { path, link }, approval))
    }

    pub(super) async fn workspace_execution_link(
        &self,
        owner: i64,
        node: &str,
    ) -> io::Result<desktop_workspace::Link> {
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        let (policy, _) = super::super::read_device_policy(self, owner)
            .await
            .map_err(|_| unavailable())?;
        if super::super::ceiling_tiers(&policy, node)["exec"] != true {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Home does not allow execution on this node.",
            ));
        }
        registered_resource_node_link(self, owner, "", node).await
            .map_err(|_| unavailable())?
            .filter(|link| self.desktop_commands.workspace_operation_available(link, EXECUTE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected,
                "Run a registered workspace command on a paired Linux node with workspace execution enabled."))
    }

    pub(crate) async fn execute_workspace(
        &self,
        owner: i64,
        mut request: WorkspaceExecRequest,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<WorkspaceDispatch> {
        request.validate()?;
        if owner <= 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if let Some(candidates) = request.workspace_candidates.take() {
            return self
                .execute_workspace_alternatives(owner, request, candidates, stop)
                .await;
        }
        let selection = request.selection.take();
        let (workspace, alias, lease, uri) = self
            .lease_registered_workspace(
                owner,
                std::mem::take(&mut request.uri),
                selection.as_ref(),
                false,
            )
            .await?;
        let (config, revision) = load_config(self, owner)
            .await
            .map_err(|_| workspace_inventory_unavailable())?;
        let view = self
            .workspace_command_inventory(owner, config, revision)
            .await?;
        let leased = LeasedCommandWorkspace {
            workspace,
            alias,
            lease,
            uri,
        };
        let admission = self
            .prepare_workspace_command(owner, &view, &request, leased, false, selection.is_some())
            .await;
        if *stop.borrow() {
            return Ok(unentered_workspace_stop());
        }
        match admission? {
            CommandAdmission::Review(reply) => Ok(WorkspaceDispatch::Remote(reply)),
            CommandAdmission::Accepted(prepared) => {
                self.dispatch_workspace_command(owner, request, *prepared, false, stop)
                    .await
            }
        }
    }

    async fn workspace_command_inventory(
        &self,
        owner: i64,
        config: Map<String, Value>,
        revision: i64,
    ) -> io::Result<WorkspaceCommandInventory> {
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| workspace_inventory_unavailable())?
            .map_err(io::Error::other)?;
        Ok(WorkspaceCommandInventory {
            config,
            revision,
            inventory,
        })
    }

    async fn execute_workspace_alternatives(
        &self,
        owner: i64,
        request: WorkspaceExecRequest,
        candidates: WorkspaceCandidates,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<WorkspaceDispatch> {
        let (config, revision) = load_config(self, owner)
            .await
            .map_err(|_| workspace_inventory_unavailable())?;
        let mut view = self
            .workspace_command_inventory(owner, config, revision)
            .await?;
        let alternatives = candidates
            .resolve(&view.inventory, now_millis() as f64 / 1000.0)
            .map_err(io::Error::other)?;
        let mut reasons = alternatives.unresolved;
        let mut pending = None;
        for uri in alternatives.addresses {
            if *stop.borrow() {
                return Ok(unentered_workspace_stop());
            }
            let (workspace, alias, _) = parse_workspace_uri(&uri).map_err(io::Error::other)?;
            let lease = match self
                .lease_workspace_binding(owner, workspace.clone(), alias.clone())
                .await
            {
                Ok(lease) => lease,
                Err(error) => {
                    reasons.push(format!("{uri}: {error}"));
                    continue;
                }
            };
            // Check the reviewed configuration after acquiring the migration
            // lease. Rebuild the projection only if the authority changed it.
            let (config, revision) = load_config(self, owner)
                .await
                .map_err(|_| workspace_inventory_unavailable())?;
            if revision != view.revision {
                view = self
                    .workspace_command_inventory(owner, config, revision)
                    .await?;
            }
            let leased = LeasedCommandWorkspace {
                workspace,
                alias,
                lease,
                uri: uri.clone(),
            };
            let admission = self
                .prepare_workspace_command(owner, &view, &request, leased, true, true)
                .await;
            if *stop.borrow() {
                return Ok(unentered_workspace_stop());
            }
            match admission {
                Ok(CommandAdmission::Accepted(prepared)) => {
                    return self
                        .dispatch_workspace_command(owner, request, *prepared, true, stop)
                        .await;
                }
                Ok(CommandAdmission::Review(reply)) if alternatives.may_review => {
                    pending.get_or_insert(reply);
                }
                Ok(CommandAdmission::Review(_)) => {
                    reasons.push(format!("{uri}: owner approval is required"))
                }
                Err(error) => reasons.push(format!("{uri}: {error}")),
            }
        }
        if *stop.borrow() {
            return Ok(unentered_workspace_stop());
        }
        if let Some(reply) = pending {
            return Ok(WorkspaceDispatch::Remote(reply));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            tofu_resource_fabric::error::FabricError::new(
                tofu_resource_fabric::error::codes::NO_CANDIDATE,
                "No workspace candidate can currently run the command.",
            )
            .with_reasons(reasons),
        ))
    }

    async fn prepare_workspace_command(
        &self,
        owner: i64,
        view: &WorkspaceCommandInventory,
        request: &WorkspaceExecRequest,
        leased: LeasedCommandWorkspace,
        flexible: bool,
        check_tcp: bool,
    ) -> io::Result<CommandAdmission> {
        let WorkspaceCommandInventory {
            config, inventory, ..
        } = view;
        let now = now_millis() as f64 / 1000.0;
        let (target, approval) = self
            .workspace_command_target(owner, inventory, &leased.uri, now, request.home_only)
            .await?;
        let workspace = inventory
            .workspace(&leased.workspace)
            .ok_or_else(workspace_inventory_unavailable)?;
        let inherited = request.inherit.select(&workspace.requirements);
        let runtimes = if inherited.runtimes.is_empty() {
            &request.runtimes
        } else {
            &inherited.runtimes
        };
        let inherited_services = (!inherited.services.is_empty())
            .then(|| inherited.command_services())
            .transpose()
            .map_err(io::Error::other)?;
        let services = inherited_services.as_ref().unwrap_or(&request.services);
        let directory = match &target {
            WorkspaceCommandTarget::Local(path) => {
                Some(self.open_home_workspace(inventory, path).await?)
            }
            WorkspaceCommandTarget::Paired { .. } => None,
        };
        match (&target, &directory) {
            (WorkspaceCommandTarget::Local(_), Some(directory)) if flexible => {
                let directory_path = format!("/proc/self/fd/{}", directory.as_raw_fd());
                tofu_resource_fabric::toolchain_discovery::check_home(
                    runtimes,
                    Path::new(&directory_path),
                    request.home_runtime_path.as_deref(),
                )
                .map_err(io::Error::other)?;
            }
            (WorkspaceCommandTarget::Paired { path, .. }, _) => {
                check_runtime_requirements(inventory, &path.node_id, runtimes, now)
                    .map_err(io::Error::other)?;
            }
            _ => {}
        }
        let http = if matches!(&target, WorkspaceCommandTarget::Local(_))
            && !flexible
            && approval.is_none()
        {
            // The resident admits network services before starting a Home command.
            BTreeSet::new()
        } else {
            let network = self
                .workspace_command_network(
                    owner,
                    inventory,
                    config,
                    &target,
                    services,
                    flexible || check_tcp || approval.is_some() || inherited_services.is_some(),
                    None,
                )
                .await?;
            if approval.is_some() || !network.reviews.is_empty() {
                return Ok(CommandAdmission::Review(
                    WorkspaceExecReply::refused_for_reviews(approval, network.reviews),
                ));
            }
            network.http
        };
        let accepted = match target {
            WorkspaceCommandTarget::Local(_) => {
                let directory = directory.expect("a Home command already has an open directory");
                let command = HomeWorkspaceCommand::new(directory, leased.lease)
                    .with_inherited_requirements(inherited);
                PreparedWorkspaceCommand::Local(if flexible {
                    command.with_workspace_address(leased.uri)
                } else {
                    command
                })
            }
            WorkspaceCommandTarget::Paired { path, link } => {
                let root = inventory
                    .resource(&path.resource_id)
                    .and_then(|(_, resource)| resource.workspace_root())
                    .ok_or_else(workspace_inventory_unavailable)?
                    .root
                    .path
                    .clone();
                PreparedWorkspaceCommand::Paired(Box::new(PairedWorkspaceCommand {
                    workspace: leased,
                    path,
                    root,
                    link,
                    http,
                    inherited_services,
                }))
            }
        };
        Ok(CommandAdmission::Accepted(Box::new(accepted)))
    }

    async fn dispatch_workspace_command(
        &self,
        owner: i64,
        mut request: WorkspaceExecRequest,
        prepared: PreparedWorkspaceCommand,
        flexible: bool,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<WorkspaceDispatch> {
        if *stop.borrow() {
            return Ok(unentered_workspace_stop());
        }
        let (workspace, path, root, link, http, inherited_services) = match prepared {
            PreparedWorkspaceCommand::Local(command) => {
                return Ok(WorkspaceDispatch::Local(command))
            }
            PreparedWorkspaceCommand::Paired(paired) => {
                let PairedWorkspaceCommand {
                    workspace,
                    path,
                    root,
                    link,
                    http,
                    inherited_services,
                } = *paired;
                (workspace, path, root, link, http, inherited_services)
            }
        };
        let LeasedCommandWorkspace {
            workspace,
            alias,
            lease,
            uri,
        } = workspace;
        let selected = flexible.then(|| uri.clone());
        request.uri = uri;
        if let Some(services) = inherited_services {
            request.services = services;
        }
        request.services.resolve_http(&http)?;
        let node = path.node_id.clone();
        let binding = Binding {
            owner,
            workspace: &workspace,
            alias: &alias,
        };
        // Do not try another workspace after handing off the operation.
        let result = binding.execute(self, link, path, root, request, stop).await;
        drop(lease);
        let result = result?;
        let reply = match (result.receipt, result.output) {
            (MutationReceipt::Applied { .. } | MutationReceipt::CommandFinished { .. }, Some(output)) => {
                WorkspaceExecReply::Finished { node, output, workspace: selected }
            }
            (MutationReceipt::CommandFinished { cancelled: true }, None) => {
                WorkspaceExecReply::Stopped { entered: true }
            }
            (MutationReceipt::Refused { detail }, _) => WorkspaceExecReply::Refused { detail, approval: None, service_reviews: Vec::new() },
            (MutationReceipt::NotStarted, _) => WorkspaceExecReply::Stopped { entered: false },
            _ => WorkspaceExecReply::Unknown {
                detail: match selected {
                    Some(address) => format!("The command in {address} on {node} has no confirmed output. Inspect the workspace before retrying."),
                    None => format!("The command on {node} has no confirmed output. Inspect the workspace before retrying."),
                },
            },
        };
        Ok(WorkspaceDispatch::Remote(reply))
    }

    pub(crate) async fn mutate_workspace(
        &self,
        owner: i64,
        request: WorkspaceMutationRequest,
    ) -> io::Result<String> {
        self.apply_workspace_file(owner, request.uri, MutationInput::Text(request.operation))
            .await
    }

    pub(crate) async fn upload_workspace(
        &self,
        owner: i64,
        request: WorkspaceUploadRequest,
        body: tokio::net::unix::OwnedReadHalf,
    ) -> io::Result<String> {
        self.apply_workspace_file(
            owner,
            request.uri,
            MutationInput::Upload(request.file, body),
        )
        .await
    }

    async fn apply_workspace_file(
        &self,
        owner: i64,
        uri: String,
        input: MutationInput,
    ) -> io::Result<String> {
        let (workspace, alias, lease, uri) = self
            .lease_registered_workspace(owner, uri, None, true)
            .await?;
        let unavailable = || io::Error::other("The registered workspace inventory is unavailable.");
        // Resolve after taking the same lease as migration cutover.
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(io::Error::other)?;
        let now = now_millis() as f64 / 1000.0;
        let path = resolve_workspace_uri_for(&inventory, &uri, WORKSPACE_WRITE, now)
            .map_err(io::Error::other)?;
        if matches!(&input, MutationInput::Text(FileMutation::Edit { .. })) {
            // Matching user-supplied anchors exposes facts about the file.
            resolve_workspace_uri_for(&inventory, &uri, WORKSPACE_READ, now)
                .map_err(io::Error::other)?;
        }
        if path.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The workspace binding is read-only.",
            ));
        }
        let (_, resource) = inventory
            .resource(&path.resource_id)
            .ok_or_else(unavailable)?;
        let root = resource
            .workspace_root()
            .ok_or_else(unavailable)?
            .root
            .path
            .clone();
        if path.node_id == inventory.home.node_id
            && path
                .access
                .iter()
                .any(|access| access.kind == AccessKind::Local)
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
            })
            .await
            .map_err(io::Error::other)??;
            return Ok(format!("{summary} to {uri}"));
        }

        let binding = Binding {
            owner,
            workspace: &workspace,
            alias: &alias,
        };
        let receipt = binding
            .mutate(self, "", &inventory, path, root, input)
            .await;
        drop(lease);
        match receipt? {
            MutationReceipt::Applied { summary } => Ok(format!("{summary} to {uri}")),
            MutationReceipt::Refused { detail } => Err(io::Error::other(detail)),
            MutationReceipt::NotStarted => Err(io::Error::other(
                "The remote write ended before it changed the file.",
            )),
            MutationReceipt::Unknown
            | MutationReceipt::Busy
            | MutationReceipt::CommandRunning { .. }
            | MutationReceipt::CommandFinished { .. } => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("The write to {uri} is unconfirmed. Read the file before retrying."),
            )),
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
        if path.node_id != inventory.home.node_id
            && matches!(&request, WorkspaceReadRequest::File(_))
        {
            Binding {
                owner,
                workspace: &path.workspace_id,
                alias: &path.alias,
            }
            .reconcile(self)
            .await?;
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
