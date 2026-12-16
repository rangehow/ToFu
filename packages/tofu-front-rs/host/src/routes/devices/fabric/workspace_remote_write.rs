//! Record a remote file effect before dispatch. A binding cannot cut over
//! while the original provider could still enter its outstanding write.

use super::{load_config, workspace_lease, NativeRoutes};
use crate::routes::{desktop_workspace::Link, devices::registered_resource_node_link, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{io, os::fd::OwnedFd, path::Path, process::Command, time::Duration};
use tofu_resource_fabric::{
    access::SshAccess,
    inventory::SshHostProjection,
    migration::SshWorkspaceConnection,
    native_workspace::{NativeWorkspaceMutation, NativeWorkspaceUpload, MUTATE, UPLOAD_FILE},
    registered::config_list,
    workspace::{DistributedWorkspace, ResolvedPath},
    workspace_execution::{WorkspaceExecCommand, WorkspaceExecRequest, WorkspaceExecResult},
    workspace_mutation::{
        FileMutation, FileUpload, MutationReceipt, MutationTicket, RemoteMutation, RemoteUpload,
        WRITE_STREAM_NAMESPACE,
    },
    AccessKind, Inventory, NodeId, WorkspaceId,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
enum Provider {
    Native {
        node: NodeId,
        credential_id: String,
        tenant: String,
    },
    Ssh {
        node: NodeId,
        identity: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteStream {
    stream: String,
    sequence: u64,
    pending: Option<Provider>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_requested: bool,
}

impl WriteStream {
    fn ticket(&self) -> MutationTicket {
        MutationTicket {
            stream: self.stream.clone(),
            sequence: self.sequence,
        }
    }
}

pub(super) enum MutationInput {
    Text(FileMutation),
    Upload(FileUpload, tokio::net::unix::OwnedReadHalf),
}

impl MutationInput {
    fn native_command(&self) -> &'static str {
        match self {
            Self::Text(_) => MUTATE,
            Self::Upload(..) => UPLOAD_FILE,
        }
    }
}

pub(super) struct Binding<'a> {
    pub owner: i64,
    pub workspace: &'a WorkspaceId,
    pub alias: &'a str,
}

/// A direct registry edit can remove or retarget a binding without copying.
/// Use the same settlement gate as the reviewed migration.
pub(super) async fn guard_configuration_change(
    routes: &NativeRoutes,
    owner: i64,
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
) -> io::Result<Vec<OwnedFd>> {
    let placement_fields = ["workspaces", "home_roots", "native_roots", "ssh_hosts"];
    if placement_fields
        .iter()
        .all(|key| previous.get(*key) == next.get(*key))
    {
        return Ok(Vec::new());
    }
    let prior: Vec<DistributedWorkspace> =
        config_list(previous, "workspaces").map_err(io::Error::other)?;
    let next_bindings: Vec<DistributedWorkspace> =
        config_list(next, "workspaces").map_err(io::Error::other)?;
    let mut leases = Vec::new();
    for workspace in &prior {
        let next_workspace = next_bindings.iter().find(|entry| entry.id == workspace.id);
        for binding in &workspace.bindings {
            let same_binding = next_workspace
                .and_then(|entry| entry.binding_for_alias(&binding.alias))
                .is_some_and(|new| {
                    new.node_id == binding.node_id && new.resource_id == binding.resource_id
                });
            if same_binding && !provider_configuration_changed(previous, next, &binding.node_id) {
                continue;
            }
            let data = routes.data_dir();
            let id = workspace.id.clone();
            let alias = binding.alias.clone();
            let lease = crate::spawn_blocking(move || {
                workspace_lease::acquire(
                    &data,
                    owner as u64,
                    &id,
                    &alias,
                    rustix::fs::FlockOperation::NonBlockingLockExclusive,
                )
            })
            .await
            .map_err(io::Error::other)?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    io::Error::new(
                        error.kind(),
                        "A migration or a file change is still running on this workspace binding.",
                    )
                } else {
                    error
                }
            })?;
            Binding {
                owner,
                workspace: &workspace.id,
                alias: &binding.alias,
            }
            .reconcile(routes)
            .await?;
            leases.push(lease);
        }
    }
    Ok(leases)
}

fn provider_configuration_changed(
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
    node: &NodeId,
) -> bool {
    if node.as_str() == "home" {
        return previous.get("home_roots") != next.get("home_roots");
    }
    ["native_roots", "ssh_hosts"].iter().any(|key| {
        let matching = |config: &Map<String, Value>| -> Vec<Value> {
            config
                .get(*key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|row| row["node_id"] == node.as_str())
                .cloned()
                .collect()
        };
        matching(previous) != matching(next)
    })
}

impl Binding<'_> {
    fn key(&self) -> String {
        format!("{}:{}:{}", self.owner, self.workspace, self.alias)
    }

    async fn read(&self, routes: &NativeRoutes) -> io::Result<Option<(WriteStream, i64)>> {
        let mut query = Map::new();
        query.insert(
            "namespace".to_owned(),
            Value::String(WRITE_STREAM_NAMESPACE.to_owned()),
        );
        query.insert("key".to_owned(), Value::String(self.key()));
        query.insert("user_id".to_owned(), Value::from(self.owner));
        let row = routes
            .query("record.get", query)
            .await
            .map_err(storage_error)?;
        if row.is_null() {
            return Ok(None);
        }
        let stream: WriteStream =
            serde_json::from_value(row["value"].clone()).map_err(io::Error::other)?;
        stream.ticket().validate()?;
        let version = row["version"]
            .as_i64()
            .filter(|version| *version > 0)
            .ok_or_else(|| {
                io::Error::other("The workspace write record has no storage revision.")
            })?;
        Ok(Some((stream, version)))
    }

    async fn write(
        &self,
        routes: &NativeRoutes,
        stream: &WriteStream,
        expected: i64,
    ) -> io::Result<i64> {
        let mut request = Map::new();
        request.insert(
            "namespace".to_owned(),
            Value::String(WRITE_STREAM_NAMESPACE.to_owned()),
        );
        request.insert("key".to_owned(), Value::String(self.key()));
        request.insert("user_id".to_owned(), Value::from(self.owner));
        request.insert(
            "value".to_owned(),
            serde_json::to_value(stream).map_err(io::Error::other)?,
        );
        request.insert("expected_version".to_owned(), Value::from(expected));
        let receipt = routes
            .command("record.put", request, None)
            .await
            .map_err(storage_error)?;
        receipt["version"]
            .as_i64()
            .filter(|version| *version > expected)
            .ok_or_else(|| io::Error::other("The workspace write could not be recorded."))
    }

    async fn lock(&self, routes: &NativeRoutes) -> io::Result<OwnedFd> {
        let (data, owner, workspace, alias) = (
            routes.data_dir(),
            self.owner,
            self.workspace.clone(),
            self.alias.to_owned(),
        );
        crate::spawn_blocking(move || workspace_lease::acquire_remote_write(&data, owner as u64, &workspace, &alias))
            .await
            .map_err(io::Error::other)?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    io::Error::new(error.kind(), "A file change is still running in this workspace. Read the file after it settles.")
                } else {
                    error
                }
            })
    }

    pub(super) async fn reconcile(&self, routes: &NativeRoutes) -> io::Result<()> {
        if !self
            .read(routes)
            .await?
            .is_some_and(|(stream, _)| stream.pending.is_some())
        {
            return Ok(());
        }
        let _lock = self.lock(routes).await?;
        self.read_settled(routes).await?;
        Ok(())
    }

    /// The caller holds the write lease. The provider must prove that this
    /// ticket can no longer publish, even if it cannot prove the outcome.
    async fn read_settled(&self, routes: &NativeRoutes) -> io::Result<Option<(WriteStream, i64)>> {
        let Some((mut stream, mut version)) = self.read(routes).await? else {
            return Ok(None);
        };
        if let Some(provider) = stream.pending.as_ref() {
            let receipt = provider.seal(routes, self.owner, &stream.ticket(), stream.stop_requested).await.map_err(|_| {
                io::Error::new(io::ErrorKind::NotConnected, format!(
                    "A previous write is unconfirmed. Reconnect the original workspace provider {} to settle it.",
                    provider.node(),
                ))
            })?;
            if receipt.may_still_change_files() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "The previous workspace operation has not settled. The binding cannot change while it may still be running.",
                ));
            }
            stream.pending = None;
            stream.stop_requested = false;
            version = self.write(routes, &stream, version).await?;
        }
        Ok(Some((stream, version)))
    }

    pub(super) async fn mutate(
        &self,
        routes: &NativeRoutes,
        tenant: &str,
        inventory: &Inventory,
        path: ResolvedPath,
        root: String,
        operation: MutationInput,
    ) -> io::Result<MutationReceipt> {
        let _lock = self.lock(routes).await?;
        let previous = self.read_settled(routes).await?;
        let endpoint = Endpoint::select(
            routes,
            self.owner,
            tenant,
            inventory,
            &path,
            operation.native_command(),
        )
        .await?;
        let (stream, entered) = self
            .reserve(routes, previous, endpoint.provider(&path.node_id))
            .await?;
        let request = RemoteMutation {
            ticket: stream.ticket(),
            relative: path.relative,
        };
        let receipt = endpoint.mutate(routes, path.resource_id, root, request, operation).await
            .map_err(|_| io::Error::new(io::ErrorKind::ConnectionAborted, format!(
                "The write on {} is unconfirmed. Read the file at its logical address before retrying.", path.node_id,
            )))?;
        self.clear_if_settled(routes, stream, entered, &receipt)
            .await;
        Ok(receipt)
    }

    pub(super) async fn execute(
        &self,
        routes: &NativeRoutes,
        link: Link,
        path: ResolvedPath,
        root: String,
        request: WorkspaceExecRequest,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<WorkspaceExecResult> {
        let _lock = self.lock(routes).await?;
        let previous = self.read_settled(routes).await?;
        if *stop.borrow() {
            return Ok(WorkspaceExecResult {
                receipt: MutationReceipt::NotStarted,
                output: None,
            });
        }
        let provider = Provider::Native {
            node: path.node_id.clone(),
            credential_id: link.credential.clone(),
            tenant: link.tenant.clone(),
        };
        let (mut stream, mut entered) = self.reserve(routes, previous, provider).await?;
        let ticket = stream.ticket();
        let stop_receipts = routes.desktop_commands.workspace_operation_available(
            &link,
            tofu_resource_fabric::native_workspace::CANCEL_EXECUTION,
        );
        let command = WorkspaceExecCommand {
            root_id: path.resource_id,
            root_path: root,
            operation: RemoteMutation {
                ticket: ticket.clone(),
                relative: path.relative,
            },
            command: request.command,
            timeout_seconds: request.timeout_seconds,
            services: request.services,
            stop_receipts,
        };
        let run = routes.workspace_bridge.execute(routes, &link, command);
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result,
            changed = stop.changed() => {
                if changed.is_ok() {
                    stream.stop_requested = true;
                    if let Ok(version) = self.write(routes, &stream, entered).await {
                        entered = version;
                    }
                    let confirmed_stop = async {
                        let receipt = if stop_receipts {
                            routes.workspace_bridge.stop_execution(routes, &link, &ticket).await
                        } else {
                            routes.workspace_bridge.seal_mutation(routes, &link, &ticket).await
                        };
                        if let Ok(receipt @ (MutationReceipt::NotStarted | MutationReceipt::CommandFinished { cancelled: true })) = receipt {
                            return WorkspaceExecResult { receipt, output: None };
                        }
                        std::future::pending().await
                    };
                    let wait = async {
                        tokio::pin!(confirmed_stop);
                        tokio::select! {
                            result = &mut run => match result {
                                Ok(outcome) if !outcome.receipt.may_still_change_files() => outcome,
                                _ => confirmed_stop.await,
                            },
                            outcome = &mut confirmed_stop => outcome,
                        }
                    };
                    let ttl = std::time::Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
                    match tokio::time::timeout(ttl, wait).await {
                        Ok(result) => Ok(result),
                        _ => routes.workspace_bridge.seal_mutation(routes, &link, &ticket).await
                            .map(|receipt| WorkspaceExecResult { receipt, output: None }),
                    }
                } else {
                    run.await
                }
            }
        }.map_err(|_| io::Error::new(io::ErrorKind::ConnectionAborted, format!(
                "The command on {} has no confirmed result. Inspect {} before issuing another command.",
                path.node_id, request.uri,
            )))?;
        self.clear_if_settled(routes, stream, entered, &result.receipt)
            .await;
        Ok(result)
    }

    async fn reserve(
        &self,
        routes: &NativeRoutes,
        previous: Option<(WriteStream, i64)>,
        provider: Provider,
    ) -> io::Result<(WriteStream, i64)> {
        let (mut stream, version) = match previous {
            Some(previous) => previous,
            None => (
                WriteStream {
                    stream: random_hex(16).map_err(io::Error::other)?,
                    sequence: 0,
                    pending: None,
                    stop_requested: false,
                },
                0,
            ),
        };
        stream.sequence = stream
            .sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("The workspace write sequence is exhausted."))?;
        stream.pending = Some(provider);
        let entered = self.write(routes, &stream, version).await?;
        Ok((stream, entered))
    }

    async fn clear_if_settled(
        &self,
        routes: &NativeRoutes,
        mut stream: WriteStream,
        entered: i64,
        receipt: &MutationReceipt,
    ) {
        if receipt.may_still_change_files() {
            return;
        }
        // The provider has stopped this ticket. If clearing the Home record
        // loses its reply, the next operation can seal the same ticket again.
        stream.pending = None;
        stream.stop_requested = false;
        let _ = self.write(routes, &stream, entered).await;
    }
}

fn storage_error(_: crate::routes::RouteStorageError) -> io::Error {
    io::Error::other("The workspace write record is unavailable.")
}

impl Provider {
    fn node(&self) -> &NodeId {
        match self {
            Self::Native { node, .. } | Self::Ssh { node, .. } => node,
        }
    }

    async fn seal(
        &self,
        routes: &NativeRoutes,
        owner: i64,
        ticket: &MutationTicket,
        stop_requested: bool,
    ) -> io::Result<MutationReceipt> {
        match self {
            Self::Native {
                node,
                credential_id,
                tenant,
            } => {
                let link = registered_resource_node_link(routes, owner, tenant, node.as_str())
                    .await
                    .map_err(storage_error)?
                    .filter(|link| link.credential == *credential_id)
                    .ok_or(io::ErrorKind::NotConnected)?;
                if stop_requested
                    && routes.desktop_commands.workspace_operation_available(
                        &link,
                        tofu_resource_fabric::native_workspace::CANCEL_EXECUTION,
                    )
                {
                    return routes
                        .workspace_bridge
                        .stop_execution(routes, &link, ticket)
                        .await;
                }
                routes
                    .workspace_bridge
                    .seal_mutation(routes, &link, ticket)
                    .await
            }
            Self::Ssh { node, identity } => {
                let (config, _) = load_config(routes, owner).await.map_err(storage_error)?;
                let hosts: Vec<SshHostProjection> =
                    config_list(&config, "ssh_hosts").map_err(io::Error::other)?;
                let ssh = hosts
                    .into_iter()
                    .find(|host| host.node_id == *node && ssh_identity(&host.ssh) == *identity)
                    .ok_or(io::ErrorKind::NotConnected)?
                    .ssh;
                let connection = ssh_connection(ssh).await?;
                run_ssh(connection.seal_mutation_command(ticket)?, None::<&[u8]>).await
            }
        }
    }
}

enum Endpoint {
    Native(Link),
    Ssh {
        identity: String,
        connection: SshWorkspaceConnection,
    },
}

impl Endpoint {
    async fn select(
        routes: &NativeRoutes,
        owner: i64,
        tenant: &str,
        inventory: &Inventory,
        path: &ResolvedPath,
        command: &str,
    ) -> io::Result<Self> {
        let node = inventory
            .node(&path.node_id)
            .ok_or(io::ErrorKind::NotFound)?;
        for access in &path.access {
            match access.kind {
                AccessKind::Native => {
                    let link =
                        registered_resource_node_link(routes, owner, tenant, node.id.as_str())
                            .await
                            .map_err(storage_error)?;
                    if let Some(link) = link.filter(|link| {
                        routes
                            .desktop_commands
                            .workspace_operation_available(link, command)
                    }) {
                        return Ok(Self::Native(link));
                    }
                }
                AccessKind::Ssh => {
                    if let Some(ssh) = node
                        .find_access(&access.id)
                        .and_then(|entry| entry.ssh.clone())
                    {
                        let identity = ssh_identity(&ssh);
                        return Ok(Self::Ssh {
                            identity,
                            connection: ssh_connection(ssh).await?,
                        });
                    }
                }
                _ => {}
            }
        }
        Err(io::Error::new(io::ErrorKind::NotConnected, "This workspace has no available file write route. Check the node connection and tofu-node version."))
    }

    fn provider(&self, node: &NodeId) -> Provider {
        match self {
            Self::Native(link) => Provider::Native {
                node: node.clone(),
                credential_id: link.credential.clone(),
                tenant: link.tenant.clone(),
            },
            Self::Ssh { identity, .. } => Provider::Ssh {
                node: node.clone(),
                identity: identity.clone(),
            },
        }
    }

    async fn mutate(
        self,
        routes: &NativeRoutes,
        root_id: tofu_resource_fabric::ResourceId,
        root: String,
        request: RemoteMutation,
        operation: MutationInput,
    ) -> io::Result<MutationReceipt> {
        match (self, operation) {
            (Self::Native(link), MutationInput::Text(operation)) => {
                let command = NativeWorkspaceMutation {
                    root_id,
                    root_path: root,
                    mutation: request,
                };
                routes
                    .workspace_bridge
                    .mutate(routes, &link, command, operation)
                    .await
            }
            (Self::Native(link), MutationInput::Upload(file, body)) => {
                let command = NativeWorkspaceUpload {
                    root_id,
                    root_path: root,
                    upload: RemoteUpload {
                        mutation: request,
                        file,
                    },
                };
                routes
                    .workspace_bridge
                    .upload(routes, &link, command, body)
                    .await
            }
            (Self::Ssh { connection, .. }, MutationInput::Text(operation)) => {
                let body = serde_json::to_vec(&operation).map_err(io::Error::other)?;
                let command = connection.mutation_command(Path::new(&root), &request)?;
                run_ssh(command, Some(body.as_slice())).await
            }
            (Self::Ssh { connection, .. }, MutationInput::Upload(file, body)) => {
                let command = connection.upload_command(
                    Path::new(&root),
                    &RemoteUpload {
                        mutation: request,
                        file,
                    },
                )?;
                run_ssh(command, Some(body)).await
            }
        }
    }
}

fn ssh_identity(access: &SshAccess) -> String {
    let identity = json!([
        access.host,
        access.port,
        access.user,
        access.host_key_sha256
    ]);
    format!("{:x}", Sha256::digest(identity.to_string()))
}

async fn ssh_connection(access: SshAccess) -> io::Result<SshWorkspaceConnection> {
    crate::spawn_blocking(move || SshWorkspaceConnection::prepare(&access))
        .await
        .map_err(io::Error::other)?
}

async fn run_ssh(
    command: Command,
    body: Option<impl tokio::io::AsyncRead + Unpin>,
) -> io::Result<MutationReceipt> {
    let sending = body.is_some();
    let mut command = tokio::process::Command::from(command);
    let mut child = command.kill_on_drop(true).spawn()?;
    let stdout = child.stdout.take().expect("piped SSH workspace receipt");
    let mut stdin = child.stdin.take();
    let deadline = Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
    let exchange = async {
        let send = async {
            if let (Some(mut stdin), Some(body)) = (stdin.take(), body) {
                // The helper may refuse before reading. Keep its receipt
                // authoritative even if the upload pipe closes first.
                let mut body = BufReader::new(body);
                while let Ok(Ok(bytes)) = tokio::time::timeout(deadline, body.fill_buf()).await {
                    if bytes.is_empty()
                        || !matches!(
                            tokio::time::timeout(deadline, stdin.write_all(bytes)).await,
                            Ok(Ok(()))
                        )
                    {
                        break;
                    }
                    let sent = bytes.len();
                    body.consume(sent);
                }
                let _ = stdin.shutdown().await;
            }
        };
        let receive = async {
            let mut bytes = Vec::new();
            stdout
                .take(u64::from(u16::MAX) + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > usize::from(u16::MAX) {
                return Err(io::Error::other("The SSH workspace receipt is too large."));
            }
            let status = child.wait().await?;
            if status.success() {
                serde_json::from_slice(&bytes).map_err(io::Error::other)
            } else if sending && matches!(status.code(), Some(42 | 127)) {
                // The installed legacy helper refuses unrecognized verbs
                // before applying anything. 127 means the helper was absent.
                Ok(MutationReceipt::Refused {
                    detail: "The SSH workspace helper refused the request. Check that tofu-fabric supports workspace mutations.".into(),
                })
            } else {
                Err(io::ErrorKind::NotConnected.into())
            }
        };
        tokio::pin!(receive);
        tokio::select! {
            receipt = &mut receive => receipt,
            _ = send => tokio::time::timeout(deadline, receive).await
                .map_err(|_| io::ErrorKind::TimedOut)?,
        }
    };
    exchange.await
}
