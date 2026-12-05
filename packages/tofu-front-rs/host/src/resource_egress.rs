//! Owner-local resource access for the authenticated execution processes.

use crate::routes::NativeRoutes;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tofu_resource_fabric::network::public_page::{PublicPage, MAX_TARGET_BYTES};
use tofu_resource_fabric::network::relay_socket::socket_address;
use tofu_resource_fabric::workspace_file::{WorkspaceFileRequest, HARD_READ_MAX_BYTES};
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
        Ok(Self(tokio::spawn(async move {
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
    WorkspaceFile(WorkspaceFileRequest),
}

async fn receive(stream: &mut tokio::net::UnixStream, owner: i64) -> io::Result<Request> {
    let requested_owner = stream.read_u64().await?;
    let size = usize::from(stream.read_u16().await?);
    if requested_owner != owner as u64 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    if bytes.first() == Some(&b'{') {
        let request: WorkspaceFileRequest =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !(1..=HARD_READ_MAX_BYTES).contains(&request.max_bytes) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        return Ok(Request::WorkspaceFile(request));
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
    let ttl = Duration::from_secs_f64(tofu_desktop::config::command_ttl_s());
    let Ok(Ok(request)) = tokio::time::timeout(ttl, receive(&mut stream, owner)).await else {
        return;
    };
    // The currently authenticated execution authority is a personal Home.
    // Tenant-bound pairings need a trusted tenant on this process port.
    match request {
        Request::PublicPage(page) => {
            let reply = tokio::select! {
                reply = routes.read_shared_public_page(owner, "", &page) => reply.ok().flatten(),
                _ = stream.read_u8() => return,
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = stream.write_all(&bytes).await;
            }
        }
        Request::WorkspaceFile(request) => {
            let read = routes.read_workspace_file(owner, "", request);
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
    }
}
