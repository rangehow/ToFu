//! Owner-local resource access for the authenticated execution processes.

use crate::routes::NativeRoutes;
use http_body_util::BodyExt;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tofu_resource_fabric::network::http_service;
use tofu_resource_fabric::network::public_page::{PublicPage, PublicWebRead, MAX_TARGET_BYTES};
use tofu_resource_fabric::network::relay_socket::{
    socket_address, DesktopStepReply, DesktopStepRequest, WorkspaceDispatch, COMMAND_NETWORK_FRAME,
    COMMAND_WEB_CHECK_FRAME, DESKTOP_STEP_FRAME, HOME_COMMAND_TCP_FRAME, PLACEMENT_FRAME,
    PUBLIC_STREAM_FRAME, PUBLIC_STREAM_REVIEW_STATUS, RESOURCE_OBSERVATION_FRAME,
    WORKSPACE_EXEC_FRAME, WORKSPACE_EXEC_STOP, WORKSPACE_UPLOAD_FRAME,
};
use tofu_resource_fabric::observations::ObservationRequest;
use tofu_resource_fabric::placement_advice::AdviceRequest;
use tofu_resource_fabric::workspace_execution::{WorkspaceExecReply, WorkspaceExecRequest};
use tofu_resource_fabric::workspace_file::WorkspaceReadRequest;
use tofu_resource_fabric::workspace_mutation::{WorkspaceMutationRequest, WorkspaceUploadRequest};
mod command_tcp;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::{JoinHandle, JoinSet};

pub struct Listener(JoinHandle<()>);

impl Listener {
    pub fn bind(
        data_dir: &Path,
        owner: u64,
        routes: Arc<NativeRoutes>,
        permits_process: impl Fn(u32) -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let owner = i64::try_from(owner).map_err(|_| io::ErrorKind::InvalidInput)?;
        let listener = UnixListener::bind_addr(&socket_address(data_dir)?)?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        Ok(Self(crate::spawn_task(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    incoming = listener.accept() => {
                        let Ok((stream, _)) = incoming else { break };
                        if stream.peer_cred().is_ok_and(|peer| {
                            peer.uid() == rustix::process::geteuid().as_raw()
                                && peer.pid().and_then(|pid| u32::try_from(pid).ok()).is_some_and(&permits_process)
                        }) {
                            active.spawn(handle(stream, owner, Arc::clone(&routes)));
                        }
                    }
                    _ = active.join_next(), if !active.is_empty() => {}
                }
            }
        })))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Request {
    PublicPage(PublicPage),
    PublicStream(PublicPage),
    HttpService(tofu_resource_fabric::ServiceId),
    CommandTcp(Vec<tofu_resource_fabric::ServiceId>),
    CommandNetwork(tofu_resource_fabric::network::relay_socket::CommandNetworkRequest),
    CommandWebCheck(Vec<PublicPage>),
    Workspace(WorkspaceReadRequest),
    Mutation(WorkspaceMutationRequest),
    Upload(WorkspaceUploadRequest),
    Execute(WorkspaceExecRequest),
    Placement(Box<AdviceRequest>),
    Observations(ObservationRequest),
    DesktopStep(DesktopStepRequest),
}

async fn receive(stream: &mut tokio::net::UnixStream, owner: i64) -> io::Result<Request> {
    let requested_owner = stream.read_u64().await?;
    let size = usize::from(stream.read_u16().await?);
    if requested_owner != owner as u64 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if size == 0 {
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        return serde_json::from_slice(&bytes)
            .map(Request::Mutation)
            .map_err(io::Error::other);
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    if bytes.first() == Some(&PUBLIC_STREAM_FRAME) {
        let url = std::str::from_utf8(&bytes[1..]).map_err(io::Error::other)?;
        return PublicPage::parse(url)
            .map(Request::PublicStream)
            .or_else(|| http_service::parse_address(url).map(Request::HttpService))
            .ok_or_else(|| io::ErrorKind::InvalidInput.into());
    }
    if bytes.first() == Some(&HOME_COMMAND_TCP_FRAME) {
        let ids: Vec<_> = serde_json::from_slice(&bytes[1..]).map_err(io::Error::other)?;
        tofu_resource_fabric::network::relay_socket::validate_command_tcp_ids(&ids)?;
        return Ok(Request::CommandTcp(ids));
    }
    if bytes.first() == Some(&COMMAND_WEB_CHECK_FRAME) {
        let pages: Vec<String> = serde_json::from_slice(&bytes[1..]).map_err(io::Error::other)?;
        let pages = pages
            .iter()
            .map(|page| PublicPage::parse(page).ok_or(io::ErrorKind::InvalidInput))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Request::CommandWebCheck(pages));
    }
    if bytes.first() == Some(&COMMAND_NETWORK_FRAME) {
        let services: tofu_resource_fabric::network::relay_socket::CommandNetworkRequest =
            serde_json::from_slice(&bytes[1..]).map_err(io::Error::other)?;
        services.validate()?;
        return Ok(Request::CommandNetwork(services));
    }
    if bytes.first() == Some(&WORKSPACE_UPLOAD_FRAME) {
        return serde_json::from_slice(&bytes[1..])
            .map(Request::Upload)
            .map_err(io::Error::other);
    }
    if bytes.first() == Some(&PLACEMENT_FRAME) {
        return serde_json::from_slice(&bytes[1..])
            .map(Box::new)
            .map(Request::Placement)
            .map_err(io::Error::other);
    }
    if bytes.first() == Some(&RESOURCE_OBSERVATION_FRAME) {
        return serde_json::from_slice(&bytes[1..])
            .map(Request::Observations)
            .map_err(io::Error::other);
    }
    if bytes.first() == Some(&DESKTOP_STEP_FRAME) {
        return serde_json::from_slice(&bytes[1..])
            .map(Request::DesktopStep)
            .map_err(|_| io::ErrorKind::InvalidInput.into());
    }
    if bytes.first() == Some(&WORKSPACE_EXEC_FRAME) {
        return serde_json::from_slice(&bytes[1..])
            .map(Request::Execute)
            .map_err(io::Error::other);
    }
    if bytes.first() == Some(&b'{') {
        let request: WorkspaceReadRequest =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        request.validate()?;
        return Ok(Request::Workspace(request));
    }
    if size > MAX_TARGET_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    PublicPage::parse(text)
        .map(Request::PublicPage)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

async fn handle(mut stream: tokio::net::UnixStream, owner: i64, routes: Arc<NativeRoutes>) {
    let ttl = Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
    let Ok(Ok(request)) = tokio::time::timeout(ttl, receive(&mut stream, owner)).await else {
        return;
    };
    // The currently authenticated execution authority is a personal Home.
    // Tenant-bound pairings need a trusted tenant on this process port.
    match request {
        Request::DesktopStep(request) => {
            // Dropping dispatch retires an unclaimed command immediately.
            // After pickup, cancellation cannot prove an input was undone.
            let reply = tokio::select! {
                biased;
                _ = stream.read_u8() => return,
                result = tokio::time::timeout(ttl, routes.desktop_step(owner, request)) =>
                    result.unwrap_or(DesktopStepReply::Unknown),
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = stream.write_all(&bytes).await;
            }
        }
        Request::PublicPage(page) => {
            let reply = tokio::select! {
                reply = routes.read_shared_public_page(owner, &page) => reply.unwrap_or(PublicWebRead::Unavailable),
                _ = stream.read_u8() => return,
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = stream.write_all(&bytes).await;
            }
        }
        Request::PublicStream(page) => {
            send_web_stream(stream, routes.open_shared_public_page(owner, &page)).await;
        }
        Request::HttpService(id) => {
            send_web_stream(stream, routes.open_shared_http_service(owner, &id)).await;
        }
        Request::CommandTcp(ids) => {
            command_tcp::serve(stream, owner, routes, command_tcp::Bindings::LegacyTcp(ids)).await;
        }
        Request::CommandNetwork(services) => {
            command_tcp::serve(
                stream,
                owner,
                routes,
                command_tcp::Bindings::Network(services),
            )
            .await;
        }
        Request::CommandWebCheck(pages) => {
            let result = tokio::select! {
                result = routes.check_command_web(owner, None, pages) => result,
                _ = stream.read_u8() => return,
            };
            match result {
                Ok(()) => {
                    let _ = stream.write_u8(0).await;
                }
                Err(error) if stream.write_u8(1).await.is_ok() => {
                    let _ = stream.write_all(error.to_string().as_bytes()).await;
                }
                Err(_) => {}
            }
        }
        Request::Workspace(request) => {
            let read = routes.read_workspace(owner, "", request);
            let reply = tokio::select! {
                reply = tokio::time::timeout(ttl, read) => {
                    reply.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
                }
                _ = stream.read_u8() => return,
            };
            let _ = match reply {
                Ok(prefix) => {
                    async {
                        stream.write_u8(0).await?;
                        stream.write_all(&prefix.header()).await?;
                        stream.write_all(&prefix.bytes).await
                    }
                    .await
                }
                Err(error) => {
                    async {
                        stream.write_u8(1).await?;
                        stream.write_all(error.to_string().as_bytes()).await
                    }
                    .await
                }
            };
        }
        Request::Mutation(request) => {
            // Once admitted, keep the binding lease through the commit even
            // if the caller disconnects while waiting for the result.
            let result = routes.mutate_workspace(owner, request).await;
            let _ = mutation_reply(&mut stream, result).await;
        }
        Request::Upload(request) => {
            let (incoming, mut outgoing) = stream.into_split();
            let result = routes.upload_workspace(owner, request, incoming).await;
            let _ = mutation_reply(&mut outgoing, result).await;
        }
        Request::Placement(request) => {
            send_resource_read(
                stream,
                ttl,
                "Home placement advice timed out.",
                routes.advise_resource_placement(owner, *request),
            )
            .await;
        }
        Request::Observations(request) => {
            send_resource_read(
                stream,
                ttl,
                "Home resource observation timed out.",
                routes.observe_resources(owner, request, true),
            )
            .await;
        }
        Request::Execute(request) => {
            let (stop, signal) = tokio::sync::watch::channel(false);
            let run = routes.execute_workspace(owner, request, signal);
            tokio::pin!(run);
            let result = tokio::select! {
                result = &mut run => result,
                input = stream.read_u8() => {
                    if matches!(input, Ok(byte) if byte != WORKSPACE_EXEC_STOP) {
                        // Close the invalid control stream, then settle the operation.
                        let _ = stream.shutdown().await;
                    }
                    stop.send_replace(true);
                    run.await
                }
            };
            let reply = match result {
                Ok(WorkspaceDispatch::Local(command)) => match command.reply_payload() {
                    Ok(payload) => {
                        let sent = stream
                            .async_io(tokio::io::Interest::WRITABLE, || command.send(&stream))
                            .await;
                        if sent.is_ok() {
                            let _ = stream.write_all(&payload).await;
                        }
                        return;
                    }
                    Err(error) => WorkspaceExecReply::Refused {
                        detail: error.to_string(),
                        approval: None,
                        service_reviews: Vec::new(),
                    },
                },
                Ok(WorkspaceDispatch::Remote(reply)) => reply,
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {
                    WorkspaceExecReply::Unknown {
                        detail: error.to_string(),
                    }
                }
                Err(error) => WorkspaceExecReply::Refused {
                    detail: error.to_string(),
                    approval: None,
                    service_reviews: Vec::new(),
                },
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = stream.write_all(&bytes).await;
            }
        }
    }
}

async fn send_resource_read(
    mut stream: tokio::net::UnixStream,
    ttl: Duration,
    timeout_message: &str,
    request: impl std::future::Future<Output = tofu_resource_fabric::error::Result<serde_json::Value>>,
) {
    let reply = tokio::select! {
        result = tokio::time::timeout(ttl, Box::pin(request)) => result.unwrap_or_else(|_| {
            Err(tofu_resource_fabric::error::FabricError::new(
                tofu_resource_fabric::error::codes::NO_CANDIDATE, timeout_message,
            ))
        }),
        _ = stream.read_u8() => return,
    };
    if let Ok(bytes) = serde_json::to_vec(&reply) {
        let _ = stream.write_all(&bytes).await;
    }
}

async fn send_web_stream<R: serde::Serialize>(
    stream: tokio::net::UnixStream,
    open: impl std::future::Future<Output = io::Result<PublicWebRead<crate::BoxBody, R>>>,
) {
    let (mut incoming, mut outgoing) = stream.into_split();
    let send = async {
        let mut body = match open.await? {
            PublicWebRead::Unavailable => return outgoing.write_u8(0).await,
            PublicWebRead::Response(body) => body,
            PublicWebRead::ApprovalRequired { review } => {
                let encoded = serde_json::to_vec(&review).map_err(io::Error::other)?;
                outgoing.write_u8(PUBLIC_STREAM_REVIEW_STATUS).await?;
                return outgoing.write_all(&encoded).await;
            }
        };
        outgoing.write_u8(1).await?;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(io::Error::other)?;
            if let Ok(bytes) = frame.into_data() {
                if !bytes.is_empty() {
                    let length = u32::try_from(bytes.len()).map_err(io::Error::other)?;
                    outgoing.write_u32(length).await?;
                    outgoing.write_all(&bytes).await?;
                }
            }
        }
        outgoing.write_u32(0).await
    };
    tokio::select! {
        _ = send => {},
        _ = incoming.read_u8() => {},
    }
}

async fn mutation_reply(
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    result: io::Result<String>,
) -> io::Result<()> {
    let (status, message) = match result {
        Ok(receipt) => (0, receipt),
        Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => (2, error.to_string()),
        Err(error) => (1, error.to_string()),
    };
    output.write_u8(status).await?;
    output.write_all(message.as_bytes()).await
}
