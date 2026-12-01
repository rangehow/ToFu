//! tofu-front-host: Phase 1 front-door host foundation.
//!
//! Responsibility: bind one listener, answer a local health probe, serve files
//! from the checkout's `static/` tree, and stream every other request to the
//! retained Python application. The proxy preserves method, path, query,
//! headers and streaming request/response bodies, so SSE and large uploads do
//! not need buffering. When `TOFU_PUSH_SECRET` is configured, an HTML5
//! WebSocket upgrade on `/api/push` is served by `tofu-front-push` and its
//! Python bridge; otherwise that path is proxied with every other route.
//!
//! This crate is a foundation, not a selected production front door. Auth,
//! identity, conversation SSE ownership and the WS `/api/push` multiplex stay
//! with their current Python owners until their parity gates pass. Entry
//! points: [`Config`], [`FrontHost`], [`serve`]. No tokio worker count is
//! sized here; the runtime is created by the caller.

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
pub mod auth;
pub mod auth_mode;
pub mod authz;
pub mod credential;
pub mod proxy_identity;
pub mod storage_auth;
use crate::storage_auth::{AuthGate, GateDecision};
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::convert::Infallible;
use std::error::Error;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tofu_front_push::PushFrontDoor;
use tokio::net::TcpListener;

pub type BoxError = Box<dyn Error + Send + Sync>;
pub type BoxBody = http_body_util::combinators::BoxBody<Bytes, BoxError>;

/// One front host's configuration. Every value is explicit; defaults are
/// documented here rather than read from unrelated process state.
#[derive(Clone, Debug)]
pub struct Config {
    /// Address the front host binds.
    pub listen: SocketAddr,
    /// Origin of the retained Python application.
    pub upstream: Uri,
    /// Checkout `static/` directory served for `/static/*`.
    pub static_root: PathBuf,
    /// SPA entry document served for `/` and `/index.html`.
    pub index_file: PathBuf,
    /// Secret shared with the Python `/api/push` bridge. When set, the host
    /// owns `/api/push` sockets through `tofu-front-push`.
    pub push_secret: Option<String>,
    /// Python origin that carries `/api/push/front-door-bridge`; defaults to
    /// `upstream` when the secret is configured.
    pub push_bridge: Option<String>,
    /// Shared secret for the signed client-peer claim; when set, the host
    /// signs the real peer for every proxied request.
    pub proxy_secret: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let listen = std::env::var("TOFU_FRONT_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:15010".to_string())
            .parse()
            .map_err(|error| format!("TOFU_FRONT_LISTEN is not a socket address: {error}"))?;
        let upstream = std::env::var("TOFU_FRONT_UPSTREAM")
            .unwrap_or_else(|_| "http://127.0.0.1:15000".to_string())
            .parse()
            .map_err(|error| format!("TOFU_FRONT_UPSTREAM is not an absolute URI: {error}"))?;
        let static_root = std::env::var("TOFU_FRONT_STATIC")
            .unwrap_or_else(|_| "static".to_string())
            .into();
        let index_file = std::env::var("TOFU_FRONT_INDEX")
            .unwrap_or_else(|_| "index.html".to_string())
            .into();
        let push_secret = std::env::var("TOFU_PUSH_SECRET")
            .ok()
            .filter(|value| !value.is_empty());
        let push_bridge = std::env::var("TOFU_PUSH_BRIDGE")
            .ok()
            .filter(|value| !value.is_empty());
        let proxy_secret = std::env::var("TOFU_FRONT_PROXY_SECRET")
            .ok()
            .filter(|value| !value.is_empty());
        Ok(Self {
            listen,
            upstream,
            static_root,
            index_file,
            push_secret,
            push_bridge,
            proxy_secret,
        })
    }
}

pub struct FrontHost {
    upstream: Uri,
    static_root: PathBuf,
    index_file: PathBuf,
    client: Client<HttpConnector, BoxBody>,
    push: Option<Arc<PushFrontDoor>>,
    proxy_secret: Option<String>,
    auth: Option<Arc<AuthGate>>,
}

impl FrontHost {
    pub fn new(config: Config) -> Result<Arc<Self>, String> {
        if config.upstream.scheme_str() != Some("http") {
            return Err(
                "TOFU_FRONT_UPSTREAM must use http:// for the loopback application".to_string(),
            );
        }
        if config.upstream.authority().is_none() {
            return Err("TOFU_FRONT_UPSTREAM must name an authority".to_string());
        }
        let push = config.push_secret.as_deref().map(|secret| {
            let bridge = config
                .push_bridge
                .clone()
                .unwrap_or_else(|| config.upstream.to_string());
            Arc::new(PushFrontDoor::new(&bridge, secret))
        });
        Ok(Arc::new(Self {
            upstream: config.upstream,
            static_root: config.static_root,
            index_file: config.index_file,
            client: Client::builder(TokioExecutor::new()).build_http(),
            push,
            proxy_secret: config.proxy_secret,
            auth: None,
        }))
    }

    /// Attach the storage-backed auth gate. Without it the host keeps the
    /// legacy proxy-only behavior; the Phase 1 cutover requires the gate.
    pub fn with_auth(mut self: Arc<Self>, gate: Arc<AuthGate>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("auth attaches before the host is shared")
            .auth = Some(gate);
        self
    }

    pub async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Result<Response<BoxBody>, Infallible> {
        if let Some(push) = &self.push {
            if PushFrontDoor::accepts(&request) {
                let response = push.handle(request, peer).await;
                return Ok(response.map(|body| body.map_err(BoxError::from).boxed()));
            }
        }
        if let Some(auth) = &self.auth {
            let path = request.uri().path();
            // Match Python's `_API_PREFIXES`; an Upgrade header is not an
            // authentication bypass. `/api/push` is handled above by the push
            // door or by the upstream's own socket gate.
            let gated = path.starts_with("/api/") || path.starts_with("/v1/") || path == "/metrics";
            if gated && path != "/api/push" {
                let host = request
                    .headers()
                    .get(http::header::HOST)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let decision = auth
                    .authorize(
                        request.headers(),
                        request.method().as_str(),
                        path,
                        request.uri().query(),
                        peer,
                        &host,
                    )
                    .await;
                if decision != GateDecision::Allow {
                    return Ok(gate_response(decision));
                }
            }
        }
        if request.method() == Method::GET && matches!(request.uri().path(), "/" | "/index.html") {
            if let Some(response) = self.index().await {
                return Ok(response);
            }
        }
        let response = match (request.method(), request.uri().path()) {
            (&Method::GET, "/healthz") => self.health(),
            (&Method::GET, path) if path.starts_with("/static/") => self.static_file(path).await,
            _ => self.proxy(request, peer).await,
        };
        Ok(response)
    }

    fn health(&self) -> Response<BoxBody> {
        json_response(
            StatusCode::OK,
            serde_json::json!({"ok": true, "service": "tofu-front-host"}),
        )
    }

    async fn index(&self) -> Option<Response<BoxBody>> {
        let bytes = tokio::fs::read(&self.index_file).await.ok()?;
        let mut response = Response::new(full_body(Bytes::from(bytes)));
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        Some(response)
    }

    async fn static_file(&self, path: &str) -> Response<BoxBody> {
        let relative = match safe_relative(&path["/static/".len()..]) {
            Some(relative) => relative,
            None => return text_response(StatusCode::NOT_FOUND, "not found"),
        };
        let file = self.static_root.join(relative);
        match tokio::fs::read(&file).await {
            Ok(bytes) => {
                let mut response = Response::new(full_body(Bytes::from(bytes)));
                if let Some(content_type) = content_type(&file) {
                    response.headers_mut().insert(CONTENT_TYPE, content_type);
                }
                response
            }
            Err(_) => text_response(StatusCode::NOT_FOUND, "not found"),
        }
    }

    async fn proxy(&self, request: Request<Incoming>, peer: SocketAddr) -> Response<BoxBody> {
        let (parts, body) = request.into_parts();
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("/");
        let mut target = Uri::builder()
            .scheme(self.upstream.scheme_str().unwrap_or("http"))
            .authority(
                self.upstream
                    .authority()
                    .expect("validated authority")
                    .clone(),
            )
            .path_and_query(path_and_query)
            .build()
            .expect("path and query from a parsed request are valid");
        // A client can send an absolute-form target; keep only origin-form.
        if target.path().is_empty() {
            target = self.upstream.clone();
        }
        let mut upstream = Request::builder().method(parts.method).uri(target);
        for (name, value) in parts.headers.iter() {
            if !hop_by_hop(name) && !proxy_identity::is_claim_header(name) {
                upstream = upstream.header(name, value);
            }
        }
        if let Some(secret) = &self.proxy_secret {
            for (name, value) in proxy_identity::signed_headers(
                secret,
                &peer.ip().to_string(),
                proxy_identity::now_seconds(),
            ) {
                upstream = upstream.header(name, value);
            }
        }
        let body = body.map_err(BoxError::from).boxed();
        let upstream = match upstream.body(body) {
            Ok(request) => request,
            Err(error) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("cannot build upstream request: {error}"),
                )
            }
        };
        match self.client.request(upstream).await {
            Ok(response) => {
                let (parts, body) = response.into_parts();
                let mut response = Response::new(body.map_err(BoxError::from).boxed());
                *response.status_mut() = parts.status;
                *response.version_mut() = parts.version;
                for (name, value) in parts.headers.iter() {
                    if !hop_by_hop(name) {
                        response.headers_mut().append(name, value.clone());
                    }
                }
                response
            }
            Err(error) => text_response(
                StatusCode::BAD_GATEWAY,
                &format!("upstream unavailable: {error}"),
            ),
        }
    }
}

/// Serve one bound listener until `shutdown` resolves.
pub async fn serve(
    listener: TcpListener,
    host: Arc<FrontHost>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), BoxError> {
    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let host = Arc::clone(&host);
                        async move { host.handle(request, peer).await }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    }
}

fn gate_response(decision: GateDecision) -> Response<BoxBody> {
    let status = decision.status();
    let body = decision.body();
    json_response(status, body)
}

fn safe_relative(path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => return None,
        }
    }
    Some(relative)
}

fn hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
    )
}

fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes)
        .map_err(|never| -> BoxError { match never {} })
        .boxed()
}

fn text_response(status: StatusCode, message: &str) -> Response<BoxBody> {
    let mut response = Response::new(full_body(Bytes::from(message.to_owned())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full_body(Bytes::from(bytes)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn content_type(path: &Path) -> Option<HeaderValue> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let value = match extension.as_str() {
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "map" => "application/json; charset=utf-8",
        "wasm" => "application/wasm",
        _ => return None,
    };
    HeaderValue::from_static(value).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_paths_cannot_escape_the_root() {
        assert_eq!(safe_relative("a/b.js"), Some(PathBuf::from("a/b.js")));
        assert_eq!(safe_relative("../etc/passwd"), None);
        assert_eq!(safe_relative("a/../../b"), None);
        assert_eq!(safe_relative("/etc/passwd"), None);
        assert_eq!(safe_relative(""), None);
    }

    #[test]
    fn hop_by_hop_headers_are_not_forwarded() {
        for name in ["connection", "transfer-encoding", "upgrade", "host"] {
            assert!(hop_by_hop(&HeaderName::from_static(name)), "{name}");
        }
        for name in ["authorization", "cookie", "accept", "content-type"] {
            assert!(!hop_by_hop(&HeaderName::from_static(name)), "{name}");
        }
    }
}
