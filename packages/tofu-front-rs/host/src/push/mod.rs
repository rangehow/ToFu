//! WebSocket multiplexing for `/api/push`: subscription routing, lanes,
//! keepalive and release codes. The host authenticates owners and passes them
//! to `PushFrontDoor::handle_native`.
//!
//! Modules:
//! - [`hub`]: subscription routing (`PushHub`).
//! - [`client`]: one socket's lanes and backlog (`PushClient`).
//! - [`socket`]: handshake and the sender/receiver halves.
//! - [`rpc`]: the control-RPC lane boundary.
//! - [`command_output`]: demand-driven out-of-band command output hub.
//! - [`commit_batch`]: viewed-conversation-prioritized snapshot coalescing queue.
//!
//! Caller contract: a host integrating [`PushFrontDoor`] routes a request to
//! [`PushFrontDoor::handle_native`] when [`PushFrontDoor::accepts`] holds and
//! calls [`PushFrontDoor::shutdown`] when its shutdown trigger fires, before
//! waiting for connections. Runs on the caller's tokio runtime; it spawns
//! one task per socket and sizes no pool.

pub mod client;
pub mod command_output;
pub mod commit_batch;
pub mod hub;
pub mod rpc;
pub mod socket;

use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Empty};
pub use hub::PushEventEnvelope;
use hub::PushHub;
use hyper::body::Incoming;
use hyper::header::{
    HeaderValue, CACHE_CONTROL, CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_PROTOCOL, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rpc::RpcLane;
use socket::{
    serve_socket, websocket_config, AbortTask, Admitted, BuildIdProvider, PushTiming, PUSH_PATH,
};
use std::sync::Arc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::WebSocketStream;

pub type PushBody = BoxBody<Bytes, hyper::Error>;

pub struct PushFrontDoor {
    hub: Arc<PushHub>,
    timing: PushTiming,
    queue_capacity: usize,
    build_id_provider: Option<BuildIdProvider>,
}

fn header_has_token(
    request: &Request<Incoming>,
    name: hyper::header::HeaderName,
    token: &str,
) -> bool {
    request
        .headers()
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

fn empty(status: StatusCode) -> Response<PushBody> {
    let mut response = Response::new(
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        let headers = response.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    }
    response
}

impl PushFrontDoor {
    /// Serve authenticated sockets backed by the existing in-process hub.
    pub fn native(hub: Arc<PushHub>) -> Self {
        Self {
            hub,
            timing: PushTiming::default(),
            queue_capacity: client::resolve_event_queue_capacity(
                std::env::var("TOFU_PUSH_EVENT_QUEUE_CAPACITY")
                    .ok()
                    .as_deref(),
            ),
            build_id_provider: None,
        }
    }

    /// Attach a provider returning the currently served frontend main bundle
    /// filename (e.g. `main-<hash>.js`) so `pong` frames notify open tabs of
    /// newly published bundles.
    pub fn with_build_id_provider(mut self, provider: BuildIdProvider) -> Self {
        self.build_id_provider = Some(provider);
        self
    }

    /// Test seam for the keepalive and receive-idle windows.
    pub fn with_timing(mut self, timing: PushTiming) -> Self {
        self.timing = timing;
        self
    }

    pub fn with_queue_capacity(mut self, capacity: usize) -> Self {
        self.queue_capacity = capacity;
        self
    }

    pub fn hub(&self) -> &Arc<PushHub> {
        &self.hub
    }

    /// A WebSocket handshake for `/api/push`. Anything else (including
    /// `/api/push/debug/presence`) stays with the HTTP router.
    pub fn accepts(request: &Request<Incoming>) -> bool {
        request.uri().path() == PUSH_PATH
            && request.method() == Method::GET
            && header_has_token(request, UPGRADE, "websocket")
            && header_has_token(request, CONNECTION, "upgrade")
            && request.headers().contains_key("sec-websocket-key")
            && request
                .headers()
                .get("sec-websocket-version")
                .is_some_and(|version| version == "13")
    }

    /// The host supplies a validated owner and its permitted task-abort port.
    pub fn handle_native(
        &self,
        request: Request<Incoming>,
        owner: i64,
        request_id: String,
        abort_task: Option<AbortTask>,
        rpc: Arc<dyn RpcLane>,
    ) -> Response<PushBody> {
        if owner <= 0 {
            return empty(StatusCode::UNAUTHORIZED);
        }
        let subprotocol = request
            .headers()
            .get_all(SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|value| value.trim() == "tofu.push.v1")
            .then(|| "tofu.push.v1".to_owned());
        let client = Arc::new(client::PushClient::new(
            owner.to_string(),
            request_id,
            self.queue_capacity,
        ));
        let Ok(id) = self
            .hub
            .register(Arc::clone(&client), self.hub.generation())
        else {
            return empty(StatusCode::SERVICE_UNAVAILABLE);
        };
        self.upgrade(
            request,
            Admitted {
                id,
                client,
                abort_task,
                build_id: self.build_id_provider.clone(),
                subprotocol,
            },
            rpc,
        )
    }

    fn upgrade(
        &self,
        mut request: Request<Incoming>,
        admitted: Admitted,
        rpc: Arc<dyn RpcLane>,
    ) -> Response<PushBody> {
        let key = request
            .headers()
            .get("sec-websocket-key")
            .map(|key| derive_accept_key(key.as_bytes()))
            .unwrap_or_default();
        let mut response = empty(StatusCode::SWITCHING_PROTOCOLS);
        let headers = response.headers_mut();
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        if let Ok(accept) = HeaderValue::from_str(&key) {
            headers.insert(SEC_WEBSOCKET_ACCEPT, accept);
        }
        if let Some(selected) = admitted
            .subprotocol
            .as_deref()
            .and_then(|value| HeaderValue::from_str(value).ok())
        {
            headers.insert(SEC_WEBSOCKET_PROTOCOL, selected);
        }
        let upgrade = hyper::upgrade::on(&mut request);
        let hub = Arc::clone(&self.hub);
        let timing = self.timing;
        crate::spawn_task(async move {
            match upgrade.await {
                Ok(upgraded) => {
                    let socket = WebSocketStream::from_raw_socket(
                        TokioIo::new(upgraded),
                        Role::Server,
                        Some(websocket_config()),
                    )
                    .await;
                    serve_socket(socket, admitted, hub, rpc, timing).await;
                }
                Err(_) => {
                    // The client vanished during the upgrade: release the
                    // registration exactly as a closed socket would.
                    admitted.client.disconnect();
                    let _ = hub.unregister(admitted.id);
                }
            }
        });
        response
    }

    /// Shutdown fence: refuse new sockets and release every open one with
    /// 1001 so the front door's connection drain is not held by push.
    pub fn shutdown(&self) -> usize {
        self.hub.close_for_shutdown()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sets_no_store_and_nosniff_except_switching_protocols() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let resp = empty(status);
            assert_eq!(resp.status(), status);
            assert_eq!(
                resp.headers().get(CACHE_CONTROL),
                Some(&HeaderValue::from_static("no-store")),
                "status {status}"
            );
            assert_eq!(
                resp.headers().get(X_CONTENT_TYPE_OPTIONS),
                Some(&HeaderValue::from_static("nosniff")),
                "status {status}"
            );
        }

        let upgrade = empty(StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgrade.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgrade.headers().get(CACHE_CONTROL), None);
        assert_eq!(upgrade.headers().get(X_CONTENT_TYPE_OPTIONS), None);
    }
}
