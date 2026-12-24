//! Owner-local resource access for the authenticated execution processes.

use crate::routes::NativeRoutes;
use http_body_util::BodyExt;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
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
    RejectedMutation(String),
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
        let limit = MAX_FRAME_BODY_BYTES;
        let mut bytes = Vec::new();
        AsyncReadExt::take(
            &mut *stream,
            u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1),
        )
        .read_to_end(&mut bytes)
        .await?;
        if bytes.len() > limit {
            return Ok(Request::RejectedMutation(format!(
                "Workspace mutation payload exceeds {limit} bytes; use WORKSPACE_UPLOAD_FRAME (workspace upload) for larger payloads."
            )));
        }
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
    let deadline = tokio::time::Instant::now() + ttl;
    let Ok(Ok(request)) = tokio::time::timeout_at(deadline, receive(&mut stream, owner)).await
    else {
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
        Request::RejectedMutation(message) => {
            if mutation_reply(
                &mut stream,
                Err(io::Error::new(io::ErrorKind::InvalidData, message)),
            )
            .await
            .is_ok()
                && stream.shutdown().await.is_ok()
            {
                // Half-close and discard the peer's unread request tail without
                // buffering (bounded by the existing receive deadline). On
                // Linux AF_UNIX, closing with unread receive-queue bytes raises
                // EPIPE for a still-writing `request_workspace_mutation` and
                // sets ECONNRESET on `receive_mutation`'s trailing read.
                let _ = tokio::time::timeout_at(
                    deadline,
                    tokio::io::copy(&mut stream, &mut tokio::io::sink()),
                )
                .await;
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use serde_json::{json, Map, Value};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_resource_fabric::network::relay_socket;
    use tofu_resource_fabric::workspace_mutation::FileMutation;

    struct WorkspaceTestStore {
        queries: Arc<AtomicUsize>,
        home_root: Option<PathBuf>,
    }

    impl ApiStoragePort for WorkspaceTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.queries.fetch_add(1, Ordering::SeqCst);
            if operation == "record.list" {
                return Ok(json!([]));
            }
            if operation == "record.get"
                && payload.get("namespace").and_then(Value::as_str)
                    == Some("resource_fabric_config")
            {
                if let Some(root) = &self.home_root {
                    return Ok(json!({
                        "version": 1,
                        "value": {
                            "home_roots": [{
                                "resource_id": "home-workspace",
                                "name": "Home",
                                "path": root,
                                "filesystem_id": "home-volume"
                            }],
                            "grants": [{
                                "id": "home-access",
                                "node_id": "home",
                                "resource_id": "home-workspace",
                                "capabilities": ["workspace.read", "workspace.search", "workspace.write"]
                            }],
                            "workspaces": [{
                                "id": "fixture-project",
                                "name": "Fixture",
                                "bindings": [{
                                    "alias": "files",
                                    "node_id": "home",
                                    "resource_id": "home-workspace",
                                    "mode": "read_write",
                                    "primary": true
                                }]
                            }]
                        }
                    }));
                }
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unsupported",
                "unused in test",
                false,
                None,
                None,
            ))
        }
    }

    fn mutation_request_of_json_len(target_len: usize) -> WorkspaceMutationRequest {
        let base = WorkspaceMutationRequest {
            uri: "tofu://workspace/fixture-project/files/note.txt".into(),
            operation: FileMutation::Write {
                content: String::new(),
                append: false,
                overwrite: true,
            },
        };
        let base_len = serde_json::to_vec(&base).unwrap().len();
        assert!(target_len >= base_len);
        let req = WorkspaceMutationRequest {
            uri: base.uri,
            operation: FileMutation::Write {
                content: "a".repeat(target_len - base_len),
                append: false,
                overwrite: true,
            },
        };
        assert_eq!(serde_json::to_vec(&req).unwrap().len(), target_len);
        req
    }

    #[tokio::test]
    async fn mutation_receive_caps_reads_at_limit_plus_one_and_accepts_exact_limit() {
        let owner = 7u64;

        // Exact MAX_FRAME_BODY_BYTES payload is accepted and parsed.
        let exact_body =
            serde_json::to_vec(&mutation_request_of_json_len(MAX_FRAME_BODY_BYTES)).unwrap();
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        let writer = tokio::spawn(async move {
            client.write_u64(owner).await.unwrap();
            client.write_u16(0).await.unwrap();
            client.write_all(&exact_body).await.unwrap();
            client.shutdown().await.unwrap();
        });
        let parsed = receive(&mut server, owner as i64).await.unwrap();
        writer.await.unwrap();
        assert!(matches!(
            parsed,
            Request::Mutation(ref req) if req.uri == "tofu://workspace/fixture-project/files/note.txt"
        ));

        // Payload exceeding MAX_FRAME_BODY_BYTES by 1024 bytes stops reading at cap + 1,
        // leaving the remaining 1023 bytes unread in the socket buffer.
        let excess = 1024usize;
        let oversized = vec![b'{'; MAX_FRAME_BODY_BYTES + excess];
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        let writer = tokio::spawn(async move {
            client.write_u64(owner).await.unwrap();
            client.write_u16(0).await.unwrap();
            let _ = client.write_all(&oversized).await;
            let _ = client.shutdown().await;
        });
        let rejected =
            tokio::time::timeout(Duration::from_secs(5), receive(&mut server, owner as i64))
                .await
                .expect("receive must not hang on oversized mutation")
                .expect("oversized mutation must return Ok rejection rather than Err");
        assert!(!matches!(rejected, Request::Mutation(_)));
        let mut leftover = Vec::new();
        server.read_to_end(&mut leftover).await.unwrap();
        writer.await.unwrap();
        assert_eq!(
            leftover.len(),
            excess - 1,
            "receive must not buffer past MAX_FRAME_BODY_BYTES + 1"
        );

        // Wrong owner fails with PermissionDenied before reading any payload byte.
        let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
        client.write_u64(owner + 1).await.unwrap();
        client.write_u16(0).await.unwrap();
        client.write_u8(b'z').await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), receive(&mut server, owner as i64))
            .await
            .expect("owner mismatch must fail without waiting for payload EOF")
            .err()
            .expect("owner mismatch must return Err");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(server.read_u8().await.unwrap(), b'z');
    }

    #[tokio::test]
    async fn mutation_handle_replies_status_one_on_oversized_and_accepts_valid() {
        // 1. Valid oversized JSON via relay_socket::request_workspace_mutation gets a clean
        //    status-byte-1 error reply (Ok(Err(...))) without invoking storage/mutation,
        //    both just past the cap (+1024 B) and past the Unix socket buffer (+512 KiB).
        let queries = Arc::new(AtomicUsize::new(0));
        let routes = NativeRoutes::with_store(Arc::new(WorkspaceTestStore {
            queries: Arc::clone(&queries),
            home_root: None,
        }));
        for excess in [1024usize, 512 * 1024] {
            let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            server.set_nonblocking(true).unwrap();
            let server = tokio::net::UnixStream::from_std(server).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let server_task = tokio::spawn(handle(server, 1, routes.clone()));
            let oversized_req = mutation_request_of_json_len(MAX_FRAME_BODY_BYTES + excess);
            let reply = tokio::task::spawn_blocking(move || {
                relay_socket::request_workspace_mutation(client, 1, &oversized_req)
            })
            .await
            .unwrap();
            server_task.await.unwrap();
            let message = reply
                .unwrap_or_else(|err| {
                    panic!("oversized mutation (+{excess}) must receive framed reply: {err:?}")
                })
                .expect_err("oversized mutation must return status byte 1 error");
            assert!(
                message.contains("WORKSPACE_UPLOAD_FRAME"),
                "rejection message should mention WORKSPACE_UPLOAD_FRAME, got: {message:?}"
            );
            assert_eq!(
                queries.load(Ordering::SeqCst),
                0,
                "oversized mutation must be refused before entering mutate_workspace"
            );
        }

        // 2. Unclosed oversized raw stream also gets status byte 1 immediately without EOF.
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let (mut reader, mut writer) = client.into_split();
        let server_task = tokio::spawn(handle(server, 1, routes));
        let raw_oversized = vec![b'{'; MAX_FRAME_BODY_BYTES + 1024];
        let write_task = tokio::spawn(async move {
            let _ = writer.write_u64(1).await;
            let _ = writer.write_u16(0).await;
            let _ = writer.write_all(&raw_oversized).await;
            // Keep write half open until reader finishes so reply cannot rely on EOF.
            writer
        });
        let (status, raw_msg) = tokio::time::timeout(Duration::from_secs(5), async {
            let status = reader
                .read_u8()
                .await
                .expect("unclosed oversized mutation must return status byte 1, not EOF");
            let mut msg = String::new();
            reader.read_to_string(&mut msg).await.unwrap();
            (status, msg)
        })
        .await
        .expect("handle must reply promptly once payload passes cap + 1");
        drop(write_task.await.unwrap());
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("handle must finish promptly after peer closes")
            .unwrap();
        assert_eq!(status, 1);
        assert!(
            raw_msg.contains("WORKSPACE_UPLOAD_FRAME"),
            "unexpected rejection reply: {raw_msg:?}"
        );
        assert_eq!(queries.load(Ordering::SeqCst), 0);

        // 3. Valid <= MAX_FRAME_BODY_BYTES mutation still succeeds end-to-end.
        let data_dir = tempfile::tempdir().unwrap();
        let home_root = tempfile::tempdir().unwrap();
        let ok_queries = Arc::new(AtomicUsize::new(0));
        let ok_routes = NativeRoutes::with_store(Arc::new(WorkspaceTestStore {
            queries: ok_queries,
            home_root: Some(home_root.path().to_path_buf()),
        }))
        .with_data_dir(data_dir.path());
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let server = tokio::net::UnixStream::from_std(server).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let server_task = tokio::spawn(handle(server, 1, ok_routes));
        let valid_req = WorkspaceMutationRequest {
            uri: "tofu://workspace/fixture-project/files/note.txt".into(),
            operation: FileMutation::Write {
                content: "hello".into(),
                append: false,
                overwrite: true,
            },
        };
        let ok_reply = tokio::task::spawn_blocking(move || {
            relay_socket::request_workspace_mutation(client, 1, &valid_req)
        })
        .await
        .unwrap()
        .expect("valid mutation must receive a framed reply");
        server_task.await.unwrap();
        assert!(ok_reply.is_ok(), "valid mutation failed: {ok_reply:?}");
        assert_eq!(
            std::fs::read_to_string(home_root.path().join("note.txt")).unwrap(),
            "hello"
        );
    }
}
