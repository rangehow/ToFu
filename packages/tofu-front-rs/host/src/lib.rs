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
use http::header::{
    HeaderName, HeaderValue, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_LENGTH,
    CONTENT_TYPE,
};
pub mod auth;
pub mod auth_mode;
pub mod authz;
pub mod credential;
pub mod proxy_identity;
pub mod storage_auth;
use crate::auth::AuthContext;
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
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tofu_front_push::PushFrontDoor;
use tokio::net::TcpListener;

/// Embedded SVG favicon matching `routes/common.py:FAVICON_SVG` byte-for-byte.
const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">
<defs><linearGradient id="t" x1="0" y1="0" x2=".5" y2="1"><stop offset="0%" stop-color="#fef8ec"/><stop offset="100%" stop-color="#fdf2d7"/></linearGradient>
<linearGradient id="f" x1="0" y1="0" x2=".2" y2="1"><stop offset="0%" stop-color="#fdf4dc"/><stop offset="100%" stop-color="#f5e8c8"/></linearGradient>
<linearGradient id="r" x1="0" y1="0" x2="1" y2=".7"><stop offset="0%" stop-color="#ecdcc0"/><stop offset="100%" stop-color="#dcc8a4"/></linearGradient></defs>
<path d="M15.3 4.6 L6.4 9.6 L16.3 16 L26.2 10.5Z" fill="url(#t)"/>
<path d="M6.4 9.6 L6.1 21.1 L17.2 27.2 L16.3 16Z" fill="url(#f)"/>
<path d="M16.3 16 L17.2 27.2 L25.9 22.3 L26.2 10.5Z" fill="url(#r)"/>
<path d="M15.3 4.6 L6.4 9.6 L6.1 21.1 L17.2 27.2 L25.9 22.3 L26.2 10.5Z" stroke="#1a1520" stroke-width=".6" stroke-linejoin="round" fill="none"/>
<rect x="7.8" y="14.2" width="2.6" height="3.3" rx=".3" fill="#1a1520"/><rect x="9.2" y="14.5" width=".9" height="1.2" rx=".2" fill="white" opacity=".9"/>
<rect x="13.1" y="16.5" width="2.6" height="3.8" rx=".3" fill="#1a1520"/><rect x="14.5" y="16.9" width=".9" height="1.3" rx=".2" fill="white" opacity=".9"/>
<path d="M10.1 20.1 Q12 21.6 13.9 20.1" stroke="#1a1520" stroke-width=".5" fill="none" stroke-linecap="round" opacity=".45"/>
<ellipse cx="8" cy="18.4" rx="1" ry=".7" fill="#ffaaa2" opacity=".5"/><ellipse cx="15" cy="21.3" rx="1.1" ry=".7" fill="#feaca5" opacity=".5"/>
</svg>"##;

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
        let mut principal: Option<AuthContext> = None;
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
                match auth
                    .authorize(
                        request.headers(),
                        request.method().as_str(),
                        path,
                        request.uri().query(),
                        peer,
                        &host,
                    )
                    .await
                {
                    GateDecision::Allow(context) => principal = context,
                    decision => return Ok(gate_response(decision)),
                }
            }
        }
        if matches!(request.method(), &Method::GET | &Method::HEAD) {
            let method = request.method();
            let path = request.uri().path();
            let query = request.uri().query();
            match path {
                "/healthz" => return Ok(self.health(method)),
                "/" | "/index.html" => {
                    if let Some(response) = self
                        .serve_optional_file(
                            method,
                            &self.index_file,
                            Some(HeaderValue::from_static("text/html; charset=utf-8")),
                            "no-store",
                            false,
                        )
                        .await
                    {
                        return Ok(response);
                    }
                }
                "/login" | "/login/" | "/signup" | "/signup/" => {
                    if let Some(response) = self
                        .serve_optional_file(
                            method,
                            &self.static_root.join("login.html"),
                            Some(HeaderValue::from_static("text/html; charset=utf-8")),
                            "no-store",
                            false,
                        )
                        .await
                    {
                        return Ok(response);
                    }
                }
                "/dashboard" | "/dashboard/" => {
                    if let Some(response) = self
                        .serve_optional_file(
                            method,
                            &self.static_root.join("dashboard.html"),
                            Some(HeaderValue::from_static("text/html; charset=utf-8")),
                            "no-store",
                            false,
                        )
                        .await
                    {
                        return Ok(response);
                    }
                }
                "/favicon.ico" | "/favicon.svg" => {
                    return Ok(self.favicon(method, path).await);
                }
                "/sw.js" => {
                    return Ok(self
                        .root_static_file(
                            method,
                            "sw.js",
                            HeaderValue::from_static("text/javascript; charset=utf-8"),
                            "no-cache",
                        )
                        .await);
                }
                "/manifest.json" => {
                    return Ok(self
                        .root_static_file(
                            method,
                            "manifest.json",
                            HeaderValue::from_static("application/json; charset=utf-8"),
                            "public, max-age=86400",
                        )
                        .await);
                }
                "/robots.txt" => {
                    return Ok(self
                        .root_static_file(
                            method,
                            "robots.txt",
                            HeaderValue::from_static("text/plain; charset=utf-8"),
                            "public, max-age=86400",
                        )
                        .await);
                }
                _ if path.starts_with("/static/") => {
                    return Ok(self.static_file(method, path, query).await);
                }
                _ => {}
            }
        }
        Ok(self.proxy(request, peer, principal.as_ref()).await)
    }

    fn health(&self, method: &Method) -> Response<BoxBody> {
        let value = serde_json::json!({"ok": true, "service": "tofu-front-host"});
        let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        let len = bytes.len();
        let body = if method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(bytes))
        };
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(len));
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }

    async fn favicon(&self, method: &Method, path: &str) -> Response<BoxBody> {
        let file = self.static_root.join(&path[1..]);
        if let Some(response) = self
            .serve_optional_file(
                method,
                &file,
                content_type(&file),
                "public, max-age=86400",
                false,
            )
            .await
        {
            return response;
        }
        static_bytes_response(
            method,
            Bytes::from_static(FAVICON_SVG.as_bytes()),
            Some(HeaderValue::from_static("image/svg+xml")),
            "public, max-age=86400",
            false,
        )
    }

    async fn root_static_file(
        &self,
        method: &Method,
        filename: &str,
        content_type_header: HeaderValue,
        cache_control: &'static str,
    ) -> Response<BoxBody> {
        let file = self.static_root.join(filename);
        self.serve_file(
            method,
            &file,
            Some(content_type_header),
            cache_control,
            false,
        )
        .await
    }

    async fn serve_optional_file(
        &self,
        method: &Method,
        file: &Path,
        content_type_header: Option<HeaderValue>,
        cache_control: &'static str,
        is_font: bool,
    ) -> Option<Response<BoxBody>> {
        let meta = tokio::fs::metadata(file).await.ok()?;
        if !meta.is_file() {
            return None;
        }
        if method == Method::HEAD {
            return Some(static_head_response(
                meta.len(),
                content_type_header,
                cache_control,
                is_font,
            ));
        }
        let bytes = tokio::fs::read(file).await.ok()?;
        Some(static_bytes_response(
            method,
            Bytes::from(bytes),
            content_type_header,
            cache_control,
            is_font,
        ))
    }

    async fn serve_file(
        &self,
        method: &Method,
        file: &Path,
        content_type_header: Option<HeaderValue>,
        cache_control: &'static str,
        is_font: bool,
    ) -> Response<BoxBody> {
        let meta = match tokio::fs::metadata(file).await {
            Ok(meta) => meta,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return static_error_response(method, StatusCode::NOT_FOUND, "not found");
            }
            Err(_) => {
                return static_error_response(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error",
                );
            }
        };
        if !meta.is_file() {
            return static_error_response(method, StatusCode::NOT_FOUND, "not found");
        }
        if method == Method::HEAD {
            return static_head_response(meta.len(), content_type_header, cache_control, is_font);
        }
        match tokio::fs::read(file).await {
            Ok(bytes) => static_bytes_response(
                method,
                Bytes::from(bytes),
                content_type_header,
                cache_control,
                is_font,
            ),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                static_error_response(method, StatusCode::NOT_FOUND, "not found")
            }
            Err(_) => static_error_response(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
        }
    }

    async fn static_file(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
    ) -> Response<BoxBody> {
        let decoded = match decode_static_subpath(&path["/static/".len()..]) {
            Some(decoded) => decoded,
            None => return static_error_response(method, StatusCode::NOT_FOUND, "not found"),
        };
        let relative = match safe_relative(&decoded) {
            Some(relative) => relative,
            None => return static_error_response(method, StatusCode::NOT_FOUND, "not found"),
        };
        let file = self.static_root.join(&relative);
        let normalized_path = format!("/static/{}", relative.to_string_lossy());
        let cache_control = static_cache_control(&normalized_path, query);
        let is_font = is_public_font(&file);
        self.serve_file(method, &file, content_type(&file), cache_control, is_font)
            .await
    }

    async fn proxy(
        &self,
        request: Request<Incoming>,
        peer: SocketAddr,
        principal: Option<&AuthContext>,
    ) -> Response<BoxBody> {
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
            let now = proxy_identity::now_seconds();
            for (name, value) in proxy_identity::signed_headers(secret, &peer.ip().to_string(), now)
            {
                upstream = upstream.header(name, value);
            }
            // Only forward signed principal claims for real, storage-validated
            // credentials. Synthetic open-mode grants continue to be governed
            // by the signed peer claim and Python's loopback/CSRF boundary.
            if let Some(context) = principal.filter(|context| !context.via_open_mode) {
                for (name, value) in proxy_identity::signed_principal_headers(secret, context, now)
                {
                    upstream = upstream.header(name, value);
                }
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
    let mut response = json_response(status, body);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn static_head_response(
    len: u64,
    content_type_header: Option<HeaderValue>,
    cache_control: &'static str,
    is_font: bool,
) -> Response<BoxBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    if let Some(content_type_header) = content_type_header {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type_header);
    }
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    if is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

fn static_bytes_response(
    method: &Method,
    bytes: Bytes,
    content_type_header: Option<HeaderValue>,
    cache_control: &'static str,
    is_font: bool,
) -> Response<BoxBody> {
    let len = bytes.len() as u64;
    if method == Method::HEAD {
        return static_head_response(len, content_type_header, cache_control, is_font);
    }
    let mut response = Response::new(full_body(bytes));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    if let Some(content_type_header) = content_type_header {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type_header);
    }
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    if is_font {
        response
            .headers_mut()
            .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    response
}

/// Static error responses MUST NEVER inherit immutable cache headers or be
/// retyped as JS/CSS (mirrors commit `f4fe7c6f` and `compat_middleware.py`).
fn static_error_response(method: &Method, status: StatusCode, message: &str) -> Response<BoxBody> {
    let len = message.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(message.to_owned()))
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Match `lib/http_transport/compat_middleware.py:add_static_cache_headers`
/// for 200 OK `/static/*` responses.
fn static_cache_control(path: &str, query: Option<&str>) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower == "/static/vite/manifest.json" {
        "no-store"
    } else if lower.starts_with("/static/vite/assets/") {
        "public, max-age=31536000, immutable"
    } else if lower.ends_with(".html") || lower.ends_with(".htm") {
        "no-store"
    } else if lower.contains("/vendor/") {
        "public, max-age=31536000, immutable"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".css") {
        if query.is_some_and(|value| value.contains("v=")) {
            "public, max-age=604800, immutable"
        } else {
            "public, max-age=300, must-revalidate"
        }
    } else {
        "public, max-age=86400"
    }
}

fn is_public_font(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("woff2")
                || ext.eq_ignore_ascii_case("woff")
                || ext.eq_ignore_ascii_case("ttf")
        })
}

/// Percent-decode a `/static/*` subpath while rejecting invalid escapes,
/// NUL bytes, and Windows-style backslashes before [`safe_relative`] runs.
fn decode_static_subpath(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[index + 1])?;
            let lo = hex_nibble(bytes[index + 2])?;
            decoded.push((hi << 4) | lo);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let text = String::from_utf8(decoded).ok()?;
    if text.contains('\0') || text.contains('\\') {
        return None;
    }
    Some(text)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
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
    fn percent_encoded_subpaths_reject_traversal_backslash_and_nul() {
        assert_eq!(
            decode_static_subpath("vite/assets/main-1234.js"),
            Some("vite/assets/main-1234.js".to_string())
        );
        assert_eq!(
            decode_static_subpath("hello%20world.txt"),
            Some("hello world.txt".to_string())
        );
        assert_eq!(
            decode_static_subpath("..%2f..%2fetc%2fpasswd")
                .as_deref()
                .and_then(safe_relative),
            None
        );
        assert_eq!(
            decode_static_subpath("%2e%2e/Cargo.toml")
                .as_deref()
                .and_then(safe_relative),
            None
        );
        assert_eq!(decode_static_subpath("a%5cb"), None);
        assert_eq!(decode_static_subpath("a%00b"), None);
        assert_eq!(decode_static_subpath("bad%ZZescape"), None);
    }

    #[test]
    fn static_cache_control_matches_compat_middleware_contract() {
        assert_eq!(
            static_cache_control("/static/vite/manifest.json", None),
            "no-store"
        );
        assert_eq!(
            static_cache_control("/static/vite/assets/main-1234abcd.js", None),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            static_cache_control("/static/vendor/katex/katex.min.css", None),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(static_cache_control("/static/login.html", None), "no-store");
        assert_eq!(
            static_cache_control("/static/app.js", Some("v=0.19.3")),
            "public, max-age=604800, immutable"
        );
        assert_eq!(
            static_cache_control("/static/app.js", None),
            "public, max-age=300, must-revalidate"
        );
        assert_eq!(
            static_cache_control("/static/icons/logo.png", None),
            "public, max-age=86400"
        );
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
