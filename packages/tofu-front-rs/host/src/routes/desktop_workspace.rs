//! Authenticated, ephemeral native workspace streams. The desktop command
//! authority delivers the offer and returns a small verified tree receipt.
use super::NativeRoutes;
use crate::{auth::AuthContext, BoxBody, BoxError};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use std::{
    collections::HashMap,
    io,
    os::unix::net::UnixStream as LocalStream,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};
use tofu_resource_fabric::{
    migration::TreeVersion,
    native_workspace::{valid_transfer_id, NativeWorkspaceCommand, EXPORT, IMPORT, VERSION},
};
use tokio::{
    io::{AsyncBufRead, AsyncWriteExt, BufReader},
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
}

struct StreamOffer {
    link: Link,
    method: Method,
    stream: LocalStream,
}

struct Active<'a> {
    bridge: &'a WorkspaceBridge,
    id: String,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.bridge.streams.lock().unwrap().remove(&self.id);
    }
}

impl WorkspaceBridge {
    pub(crate) async fn call(
        &self,
        routes: &NativeRoutes,
        link: &Link,
        command: &'static str,
        params: NativeWorkspaceCommand,
        stream: Option<LocalStream>,
    ) -> io::Result<Option<TreeVersion>> {
        let mut nonce = [0; 16];
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| unavailable())?;
        let active = Active {
            bridge: self,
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
        let result = routes
            .desktop_commands
            .workspace_command(link, command, active.id.clone(), params)
            .await
            .ok_or_else(unavailable)?;
        if command == VERSION && result["missing"] == true {
            return Ok(None);
        }
        serde_json::from_value(result["version"].clone())
            .map(Some)
            .map_err(|_| unavailable())
    }

    fn claim(&self, method: &Method, id: &str, principal: &AuthContext) -> Option<StreamOffer> {
        if !valid_transfer_id(id) || !principal.scopes.contains("agents:bridge") {
            return None;
        }
        let mut offers = self.streams.lock().unwrap();
        let offer = offers.get(id).filter(|offer| {
            principal.owner_user_id == Some(offer.link.owner)
                && super::tenant_id_str(Some(principal)) == offer.link.tenant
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
