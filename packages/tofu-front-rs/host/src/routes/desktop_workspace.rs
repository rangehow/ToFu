//! Authenticated, ephemeral native workspace streams. The desktop command
//! authority delivers the offer and returns a small verified tree receipt.
use super::{now_seconds, NativeRoutes};
use crate::{auth::AuthContext, BoxBody, BoxError};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    io,
    os::unix::net::UnixStream as LocalStream,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tofu_desktop::{
    state::{AgentRegistration, NewCommand},
    DesktopEngine,
};
use tofu_resource_fabric::{
    migration::TreeVersion,
    native_workspace::{valid_transfer_id, NativeWorkspaceCommand, EXPORT, IMPORT, VERSION},
};
use tokio::{
    io::{AsyncBufRead, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Notify,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Link {
    pub owner: i64,
    pub node: String,
    pub credential: String,
}

#[derive(Default)]
struct OwnerBridge {
    desktop: DesktopEngine,
    changed: Notify,
}

#[derive(Default)]
pub(crate) struct WorkspaceBridge {
    owners: Mutex<HashMap<i64, Arc<OwnerBridge>>>,
    streams: Mutex<HashMap<String, StreamOffer>>,
}

struct StreamOffer {
    link: Link,
    method: Method,
    stream: LocalStream,
}

struct Active<'a> {
    bridge: &'a WorkspaceBridge,
    owner: Arc<OwnerBridge>,
    id: String,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.bridge.streams.lock().unwrap().remove(&self.id);
        self.owner.desktop.retire_command(&self.id);
    }
}

impl WorkspaceBridge {
    fn owner(&self, owner: i64) -> Arc<OwnerBridge> {
        self.owners
            .lock()
            .unwrap()
            .entry(owner)
            .or_default()
            .clone()
    }

    pub(crate) fn poll(
        &self,
        link: &Link,
        frame: &Map<String, Value>,
        results: &[Value],
        ceilings: Value,
    ) -> Result<Value, tofu_desktop::DesktopError> {
        let owner = self.owner(link.owner);
        let owner_id = link.owner.to_string();
        let now = now_seconds();
        owner.desktop.register_agent(AgentRegistration {
            agent_id: &link.node,
            meta: frame,
            user_id: &owner_id,
            key_id: &link.credential,
            now,
            merged_manifest: Value::Null,
            resync_required: false,
        })?;
        owner
            .desktop
            .resolve_results(results, &link.node, &owner_id);
        let next = owner
            .desktop
            .take_pending_commands(&link.node, &owner_id, ceilings, now)?;
        owner.changed.notify_waiters();
        Ok(next)
    }

    pub(crate) async fn call(
        &self,
        link: &Link,
        command: &'static str,
        params: NativeWorkspaceCommand,
        stream: Option<LocalStream>,
    ) -> io::Result<Option<TreeVersion>> {
        let owner = self.owner(link.owner);
        let owner_id = link.owner.to_string();
        let mut nonce = [0; 16];
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| unavailable())?;
        let active = Active {
            bridge: self,
            owner: owner.clone(),
            id: hex::encode(nonce),
        };
        if let Some(stream) = stream {
            let method = match command {
                EXPORT => Method::PUT,
                IMPORT => Method::GET,
                _ => return Err(unavailable()),
            };
            self.streams.lock().unwrap().insert(
                active.id.clone(),
                StreamOffer {
                    link: link.clone(),
                    method,
                    stream,
                },
            );
        }
        let params = serde_json::to_value(params).map_err(io::Error::other)?;
        owner
            .desktop
            .enqueue_command(NewCommand {
                cmd_type: command.into(),
                params,
                target_agent_id: Some(link.node.clone()),
                user_id: owner_id,
                cmd_id: active.id.clone(),
                ttl: None,
                stream_limits: None,
                fire_and_forget: false,
                now: now_seconds(),
            })
            .map_err(|_| unavailable())?;

        let expiry = tokio::time::sleep(Duration::from_secs_f64(
            tofu_desktop::config::command_ttl_s(),
        ));
        tokio::pin!(expiry);
        loop {
            let changed = owner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let record = owner.desktop.command_snapshot(&active.id, false);
            if record.is_null() {
                return Err(unavailable());
            }
            if record["settled"] == true {
                if record["error"].is_string() {
                    return Err(unavailable());
                }
                let result = &record["result"];
                if command == VERSION && result["missing"] == true {
                    return Ok(None);
                }
                return serde_json::from_value(result["version"].clone())
                    .map(Some)
                    .map_err(|_| unavailable());
            }
            tokio::select! {
                _ = &mut expiry => return Err(unavailable()),
                _ = &mut changed => {}
            }
        }
    }

    fn claim(&self, method: &Method, id: &str, principal: &AuthContext) -> Option<StreamOffer> {
        if !valid_transfer_id(id) || !principal.scopes.contains("agents:bridge") {
            return None;
        }
        let mut offers = self.streams.lock().unwrap();
        let offer = offers.get(id).filter(|offer| {
            principal.owner_user_id == Some(offer.link.owner)
                && principal.key_id == offer.link.credential
                && &offer.method == method
        })?;
        let _ = offer;
        offers.remove(id)
    }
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
    let Some(offer) = routes
        .workspace_bridge
        .claim(request.method(), id, principal)
    else {
        return empty(StatusCode::NOT_FOUND);
    };
    match super::devices::resource_node_link(routes, principal, &offer.link.node).await {
        Ok(Some((link, ceilings)))
            if link == offer.link && (offer.method != Method::GET || ceilings["write"] == true) => {
        }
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
    if offer.method == Method::GET {
        return Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/octet-stream")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(BodyExt::boxed(WorkspaceBody(BufReader::new(stream))))
            .expect("workspace stream response");
    }
    let mut body = request.into_body();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return empty(StatusCode::BAD_REQUEST);
        };
        if let Ok(data) = frame.into_data() {
            if stream.write_all(&data).await.is_err() {
                return empty(StatusCode::CONFLICT);
            }
        }
    }
    match stream.shutdown().await {
        Ok(()) => empty(StatusCode::NO_CONTENT),
        Err(_) => empty(StatusCode::CONFLICT),
    }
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

struct WorkspaceBody(BufReader<UnixStream>);

impl hyper::body::Body for WorkspaceBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, BoxError>>> {
        let reader = Pin::new(&mut self.0);
        match reader.poll_fill_buf(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(Ok([])) => Poll::Ready(None),
            Poll::Ready(Ok(content)) => {
                let bytes = Bytes::copy_from_slice(content);
                Pin::new(&mut self.0).consume(bytes.len());
                Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes))))
            }
        }
    }
}
