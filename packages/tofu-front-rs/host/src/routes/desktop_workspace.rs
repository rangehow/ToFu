//! Authenticated, ephemeral paired byte streams. The desktop command
//! authority offers workspace and public-web streams to the serving node.
use super::{
    devices::{CommandFailure, DesktopCommands},
    NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody, BoxError};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use std::{
    collections::HashMap,
    future::Future,
    io,
    os::unix::net::UnixStream as LocalStream,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tofu_resource_fabric::{
    migration::TreeVersion,
    native_workspace::{
        valid_transfer_id, NativeWorkspaceCommand, EXPORT, IMPORT, LIST, MUTATE, READ, UPLOAD_FILE,
        VERSION,
    },
    network::public_page::{WebRouteFailure, STREAM_COMMAND},
    workspace_file::{FilePrefix, PREFIX_HEADER_BYTES},
};
#[cfg(target_os = "linux")]
use tofu_resource_fabric::{
    native_workspace::{
        NativeWorkspaceMutation, NativeWorkspaceUpload, CANCEL_EXECUTION, SEAL_MUTATION,
    },
    workspace_execution::{WorkspaceExecCommand, WorkspaceExecResult},
    workspace_mutation::{FileMutation, MutationReceipt, MutationTicket},
};
mod tcp;
pub(in crate::routes) use tcp::TcpAdmission;

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Link {
    pub owner: i64,
    pub tenant: String,
    pub node: String,
    pub credential: String,
}

#[derive(Default)]
pub(crate) struct WorkspaceBridge {
    streams: Mutex<HashMap<String, StreamOffer>>,
    tcp: Mutex<HashMap<String, tcp::TunnelState>>,
}

struct StreamOffer {
    link: Link,
    method: Method,
    tier: &'static str,
    stream: LocalStream,
    tunnel: Option<tcp::TunnelHalf>,
}

struct Active<'a> {
    bridge: &'a WorkspaceBridge,
    id: String,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.bridge
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl WorkspaceBridge {
    /// An empty start permits another provider after a queue withdrawal or
    /// explicit DNS/TCP failure receipt. The first stream bytes commit the route.
    pub(in crate::routes) async fn open_web_read(
        self: &Arc<Self>,
        commands: Arc<DesktopCommands>,
        link: Link,
        feature: &str,
        target: &str,
        delegated: bool,
    ) -> io::Result<Option<BoxBody>> {
        let (reader, writer) = LocalStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut reader = BufReader::new(UnixStream::from_std(reader)?);
        let mut params = serde_json::json!({
            "target": feature, "method": "GET", "url": target,
        });
        if delegated {
            params["delegated"] = true.into();
        }
        let bridge = self.clone();
        let mut completion = StreamCompletion(crate::spawn_task(async move {
            bridge
                .offer(&commands, &link, STREAM_COMMAND, params, Some(writer))
                .await
        }));
        if reader.fill_buf().await?.is_empty() {
            let receipt = match (&mut completion.0).await.map_err(io::Error::other)? {
                Ok(receipt) => receipt,
                Err(error)
                    if error
                        .get_ref()
                        .and_then(|cause| cause.downcast_ref::<CommandFailure>())
                        == Some(&CommandFailure::Undelivered) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            };
            return match serde_json::from_value::<WebRouteFailure>(receipt) {
                Ok(WebRouteFailure::ConnectionUnavailable) => Ok(None),
                Err(_) => Err(io::Error::other(
                    "The paired node did not start the webpage stream.",
                )),
            };
        }
        Ok(Some(BodyExt::boxed(DesktopStreamBody {
            reader,
            completion: Some(completion),
            tunnel: None,
        })))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn execute(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        command: WorkspaceExecCommand,
    ) -> io::Result<WorkspaceExecResult> {
        let params = serde_json::to_value(command).map_err(io::Error::other)?;
        let reply = self
            .offer(
                &routes.desktop_commands,
                link,
                tofu_resource_fabric::native_workspace::EXECUTE,
                params,
                None,
            )
            .await?;
        serde_json::from_value(reply).map_err(io::Error::other)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn mutate(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        request: NativeWorkspaceMutation,
        operation: FileMutation,
    ) -> io::Result<MutationReceipt> {
        let (reader, writer) = LocalStream::pair()?;
        writer.set_nonblocking(true)?;
        let mut writer = UnixStream::from_std(writer)?;
        let params = serde_json::to_value(request).map_err(io::Error::other)?;
        let body = serde_json::to_vec(&operation).map_err(io::Error::other)?;
        let send = async {
            writer.write_all(&body).await?;
            writer.shutdown().await
        };
        let (receipt, _) = tokio::try_join!(
            self.offer(&routes.desktop_commands, link, MUTATE, params, Some(reader)),
            send
        )?;
        serde_json::from_value(receipt).map_err(io::Error::other)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn upload(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        request: NativeWorkspaceUpload,
        mut body: tokio::net::unix::OwnedReadHalf,
    ) -> io::Result<MutationReceipt> {
        let (reader, writer) = LocalStream::pair()?;
        writer.set_nonblocking(true)?;
        let mut writer = UnixStream::from_std(writer)?;
        let params = serde_json::to_value(request).map_err(io::Error::other)?;
        let send = async {
            let _ = tokio::io::copy(&mut body, &mut writer).await;
            let _ = writer.shutdown().await;
        };
        let (receipt, _) = tokio::join!(
            self.offer(
                &routes.desktop_commands,
                link,
                UPLOAD_FILE,
                params,
                Some(reader)
            ),
            send,
        );
        serde_json::from_value(receipt?).map_err(io::Error::other)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn stop_execution(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        ticket: &MutationTicket,
    ) -> io::Result<MutationReceipt> {
        let params = serde_json::to_value(ticket).map_err(io::Error::other)?;
        let result = self
            .offer(
                &routes.desktop_commands,
                link,
                CANCEL_EXECUTION,
                params,
                None,
            )
            .await?;
        serde_json::from_value(result).map_err(io::Error::other)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn seal_mutation(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        ticket: &MutationTicket,
    ) -> io::Result<MutationReceipt> {
        let params = serde_json::to_value(ticket).map_err(io::Error::other)?;
        let result = self
            .offer(&routes.desktop_commands, link, SEAL_MUTATION, params, None)
            .await?;
        serde_json::from_value(result).map_err(io::Error::other)
    }

    pub(crate) async fn call(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        command: &'static str,
        params: NativeWorkspaceCommand,
        stream: Option<LocalStream>,
    ) -> io::Result<Option<TreeVersion>> {
        let params = serde_json::to_value(params).map_err(io::Error::other)?;
        let result = self
            .offer(&routes.desktop_commands, link, command, params, stream)
            .await?;
        if command == VERSION && result["missing"] == true {
            return Ok(None);
        }
        serde_json::from_value(result["version"].clone())
            .map(Some)
            .map_err(|_| unavailable())
    }

    pub(crate) async fn read(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        operation: &'static str,
        params: Value,
        max_bytes: usize,
    ) -> io::Result<FilePrefix> {
        let (reader, writer) = LocalStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut reader = UnixStream::from_std(reader)?;
        let command = async {
            let receipt = self
                .offer(
                    &routes.desktop_commands,
                    link,
                    operation,
                    params,
                    Some(writer),
                )
                .await?;
            if receipt["read"] == true {
                Ok(())
            } else if let Some(detail) = receipt["file_error"].as_str() {
                Err(io::Error::other(detail.to_owned()))
            } else {
                Err(unavailable())
            }
        };
        let (_, prefix) = tokio::try_join!(command, read_file_prefix(&mut reader, max_bytes))?;
        Ok(prefix)
    }

    async fn offer(
        &self,
        commands: &DesktopCommands,
        link: &Link,
        command: &'static str,
        params: Value,
        stream: Option<LocalStream>,
    ) -> io::Result<Value> {
        let active = Active {
            bridge: self,
            id: stream_id()?,
        };
        if let Some(stream) = stream {
            let (method, tier) = match command {
                EXPORT | READ | LIST => (Method::PUT, "read"),
                IMPORT | MUTATE | UPLOAD_FILE => (Method::GET, "write"),
                STREAM_COMMAND => (Method::PUT, "egress"),
                _ => return Err(unavailable()),
            };
            self.streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    active.id.clone(),
                    StreamOffer {
                        link: link.clone(),
                        method,
                        tier,
                        stream,
                        tunnel: None,
                    },
                );
        }
        commands
            .workspace_command(link, command, active.id.clone(), params)
            .await
            .map_err(|error| io::Error::new(io::ErrorKind::NotConnected, error))
    }

    fn claim(&self, method: &Method, id: &str, principal: &AuthContext) -> Option<StreamOffer> {
        if !valid_transfer_id(id) || !principal.scopes.contains("agents:bridge") {
            return None;
        }
        let mut offers = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let offer = offers.get(id).filter(|offer| {
            principal.owner_user_id == Some(offer.link.owner)
                && super::tenant_id_str(Some(principal)) == offer.link.tenant
                && principal.key_id == offer.link.credential
                && offer.method == method
        })?;
        let _ = offer;
        offers.remove(id)
    }
}

pub(crate) async fn read_file_prefix(
    reader: &mut (impl AsyncRead + Unpin),
    max_bytes: usize,
) -> io::Result<FilePrefix> {
    let mut header = [0; PREFIX_HEADER_BYTES];
    reader.read_exact(&mut header).await?;
    let (total_bytes, size) = FilePrefix::decode_header(header, max_bytes)?;
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).await?;
    if reader.read(&mut [0]).await? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(FilePrefix { total_bytes, bytes })
}

pub(crate) async fn stream<B>(
    routes: &NativeRoutes,
    request: Request<B>,
    id: &str,
    principal: Option<&AuthContext>,
) -> Response<BoxBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin,
{
    let Some(principal) = principal else {
        return empty(StatusCode::UNAUTHORIZED);
    };
    let Some(mut offer) = routes
        .workspace_bridge
        .claim(request.method(), id, principal)
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    match super::devices::resource_node_link(routes, principal, &offer.link.node).await {
        Ok(Some((link, ceilings))) if link == offer.link && ceilings[offer.tier] == true => {}
        Ok(_) => return empty(StatusCode::NOT_FOUND),
        Err(_) => return empty(StatusCode::SERVICE_UNAVAILABLE),
    }
    let opened = offer
        .stream
        .set_nonblocking(true)
        .and_then(|()| UnixStream::from_std(offer.stream));
    let Ok(mut stream) = opened else {
        return empty(StatusCode::SERVICE_UNAVAILABLE);
    };
    let mut tunnel = offer.tunnel.take();
    if let Some(half) = &mut tunnel {
        half.attached();
    }
    if offer.method == Method::GET {
        return Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/octet-stream")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(BodyExt::boxed(DesktopStreamBody {
                reader: BufReader::new(stream),
                completion: None,
                tunnel,
            }))
            .expect("workspace stream response");
    }
    let mut body = request.into_body();
    let upload = async {
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                return StatusCode::BAD_REQUEST;
            };
            if let Ok(data) = frame.into_data() {
                if stream.write_all(&data).await.is_err() {
                    return StatusCode::CONFLICT;
                }
            }
        }
        match stream.shutdown().await {
            Ok(()) => StatusCode::NO_CONTENT,
            Err(_) => StatusCode::CONFLICT,
        }
    };
    let status = if let Some(half) = &mut tunnel {
        tokio::select! {
            status = upload => status,
            () = half.cancelled() => StatusCode::CONFLICT,
        }
    } else {
        upload.await
    };
    if status == StatusCode::NO_CONTENT {
        if let Some(half) = &mut tunnel {
            half.finish();
        }
    }
    empty(status)
}

fn stream_id() -> io::Result<String> {
    use ring::rand::SecureRandom;
    let mut nonce = [0; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| unavailable())?;
    Ok(hex::encode(nonce))
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "The paired workspace node could not complete the request.",
    )
}

fn empty(status: StatusCode) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(crate::full_body(Bytes::new()))
        .expect("workspace stream response")
}

fn tcp_stream_closed() -> BoxError {
    io::Error::new(io::ErrorKind::ConnectionAborted, "TCP service access ended").into()
}

struct StreamCompletion(tokio::task::JoinHandle<io::Result<Value>>);

impl Drop for StreamCompletion {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct DesktopStreamBody {
    reader: BufReader<UnixStream>,
    completion: Option<StreamCompletion>,
    tunnel: Option<tcp::TunnelHalf>,
}

impl hyper::body::Body for DesktopStreamBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        if self
            .tunnel
            .as_ref()
            .is_some_and(tcp::TunnelHalf::is_cancelled)
        {
            return Poll::Ready(Some(Err(tcp_stream_closed())));
        }
        let reader = Pin::new(&mut self.reader);
        match reader.poll_fill_buf(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(Ok([])) => {
                if let Some(half) = &mut self.tunnel {
                    if half.is_cancelled() {
                        return Poll::Ready(Some(Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "TCP service access ended",
                        )
                        .into())));
                    }
                    half.finish();
                }
                let Some(completion) = self.completion.as_mut() else {
                    return Poll::Ready(None);
                };
                let Poll::Ready(result) = Pin::new(&mut completion.0).poll(context) else {
                    return Poll::Pending;
                };
                self.completion = None;
                let result = result.map_err(io::Error::other).and_then(|outcome| {
                    let receipt = outcome?;
                    if receipt["complete"] == true {
                        Ok(())
                    } else {
                        Err(io::Error::other(
                            "The paired node did not finish the webpage stream.",
                        ))
                    }
                });
                Poll::Ready(result.err().map(|error| Err(error.into())))
            }
            Poll::Ready(Ok(content)) => {
                let bytes = Bytes::copy_from_slice(content);
                Pin::new(&mut self.reader).consume(bytes.len());
                Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes))))
            }
        }
    }
}
