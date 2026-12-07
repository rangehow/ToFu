//! Native HTTP/SSE/WS front door.
//!
//! Responsibility: bind the listener, answer health and static requests,
//! enforce the auth gate, serve the native `/api/v4` routes and conversation
//! SSE, and own the optional `/api/push` upgrade through `tofu-front-push`.
//! `packages/tofu-server` composes this host as the production entrypoint;
//! without a storage connection the storage routes fail closed rather than
//! inventing an upstream. Entry points: [`Config`], [`FrontHost`], [`serve`],
//! and the optional composition seam [`RequestGate`]. No tokio worker count is
//! sized here; the runtime is created by the caller.

use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, SET_COOKIE,
};
pub mod auth;
pub mod auth_mode;
pub mod authz;
pub mod conversation_sse;
mod control_rpc;
pub mod credential;
pub mod llm_wire;
pub mod project_dispatch_service;
pub mod proxy_identity;
pub mod routes;
#[cfg(target_os = "linux")]
pub mod resource_egress;
pub mod static_http;
pub mod storage_auth;

use crate::auth::AuthContext;
use crate::auth_mode::address_is_loopback;
use crate::conversation_sse::ConversationSse;
use crate::routes::NativeRoutes;
use crate::static_http::StaticOptions;
use crate::storage_auth::{AuthGate, GateDecision};
/// The one runtime data root (`.server.lock`, `config/auth.json`, native
/// storage connection). Exported by name so the composition binary does not
/// reimplement the path policy.
pub use auth_mode::data_dir;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tofu_front_push::PushFrontDoor;
use tokio::net::TcpListener;

const INDEX_TEMPLATE_MARKER: &[u8] = b"<!-- TOFU_APP_ASSETS -->";
/// Bounded JSON request body cap for claimed native mutation endpoints
/// (mirrors Quart's default bounded JSON boundary for small control payloads;
/// uploads and large streaming bodies stay proxied untouched).
pub(crate) const MAX_NATIVE_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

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

/// Composition-level refusal evaluated after authentication and before the
/// native domain router. A host that composes a capability owner (for example
/// the Rust-only `tofu-server` execution port) uses it to fail closed with a
/// typed error instead of letting a route fall through to the proxy or return
/// an ambiguous `404`. No gate is installed by default, so the host keeps its
/// Phase 1 proxy behavior.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestRefusal {
    /// HTTP status the refusal is rendered with.
    pub status: StatusCode,
    /// Stable machine code (`snake_case`), rendered in the problem document.
    pub code: String,
    /// Human title, rendered as the problem `title`.
    pub title: String,
    /// Human detail explaining which owner is missing.
    pub detail: String,
}

impl RequestRefusal {
    pub fn new(
        status: StatusCode,
        code: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            title: title.into(),
            detail: detail.into(),
        }
    }
}

/// One composition gate. Returning `Some` refuses the request before any
/// native route, SSE stream or proxy target runs.
pub trait RequestGate: Send + Sync {
    fn refuse(&self, method: &Method, path: &str) -> Option<RequestRefusal>;
}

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
        let raw_upstream = std::env::var("TOFU_FRONT_UPSTREAM")
            .unwrap_or_else(|_| "http://127.0.0.1:15000".to_string());
        let trimmed_upstream = raw_upstream.trim();
        let upstream = if trimmed_upstream.is_empty()
            || trimmed_upstream.eq_ignore_ascii_case("none")
            || trimmed_upstream.eq_ignore_ascii_case("standalone")
        {
            "http://127.0.0.1:1"
                .parse()
                .expect("static placeholder URI is valid")
        } else {
            trimmed_upstream
                .parse()
                .map_err(|error| format!("TOFU_FRONT_UPSTREAM is not an absolute URI: {error}"))?
        };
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
    conversation_sse: Option<Arc<ConversationSse>>,
    native_routes: Option<Arc<NativeRoutes>>,
    request_gate: Option<Arc<dyn RequestGate>>,
    standalone: bool,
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
            conversation_sse: None,
            native_routes: None,
            request_gate: None,
            standalone: false,
        }))
    }

    /// Enable standalone zero-upstream mode: unknown paths return structured
    /// `404 Not Found` (RFC 7807 on `/api/v4/*`) instead of proxying or `502`.
    pub fn with_standalone(mut self: Arc<Self>, standalone: bool) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("standalone mode attaches before the host is shared")
            .standalone = standalone;
        self
    }

    /// Attach the storage-backed auth gate. Without it the host keeps the
    /// legacy proxy-only behavior; the Phase 1 cutover requires the gate.
    pub fn with_auth(mut self: Arc<Self>, gate: Arc<AuthGate>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("auth attaches before the host is shared")
            .auth = Some(gate);
        self
    }

    /// Attach the native storage-backed conversation SSE owner
    /// (`/api/v4/conversation-events` and `/api/v4/conversations/{id}/events`).
    /// Without it those paths remain proxied to the Python application.
    pub fn with_conversation_sse(mut self: Arc<Self>, sse: Arc<ConversationSse>) -> Arc<Self> {
        let host = Arc::get_mut(&mut self)
            .expect("conversation SSE attaches before the host is shared");
        if let Some(routes) = &host.native_routes {
            routes.observe_office_reports(&sse);
        }
        host.conversation_sse = Some(sse);
        self
    }

    /// Attach the native Rust HTTP domain router (Phase 5 strangler highway).
    /// Mounted AFTER `AuthGate` and BEFORE `self.proxy()` whenever the shared
    /// storage client is attached; non-matching routes continue proxying to
    /// the upstream application.
    pub fn with_native_routes(mut self: Arc<Self>, routes: Arc<NativeRoutes>) -> Arc<Self> {
        let host = Arc::get_mut(&mut self)
            .expect("native routes attach before the host is shared");
        if let Some(sse) = &host.conversation_sse {
            routes.observe_office_reports(sse);
        }
        host.native_routes = Some(routes);
        self
    }

    /// Attach the composition-level capability gate. It runs after
    /// authentication and before conversation SSE and native routes; a refusal
    /// is rendered with the host's existing v4 problem / plain JSON / static
    /// error conventions.
    pub fn with_request_gate(mut self: Arc<Self>, gate: Arc<dyn RequestGate>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("request gate attaches before the host is shared")
            .request_gate = Some(gate);
        self
    }

    /// Install an authenticated standalone socket on the shared wake hub.
    pub fn with_native_push(
        mut self: Arc<Self>,
        hub: Arc<tofu_front_push::hub::PushHub>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("push attaches before the host is shared")
            .push = Some(Arc::new(PushFrontDoor::native(hub)));
        self
    }

    async fn handle_push(
        &self,
        push: &PushFrontDoor,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Response<BoxBody> {
        if !push.is_native() {
            return push
                .handle(request, peer)
                .await
                .map(|body| body.map_err(BoxError::from).boxed());
        }
        let Some(auth) = &self.auth else {
            return text_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Push authentication unavailable",
            );
        };
        let host = request
            .headers()
            .get(http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let decision = auth.authorize_push(request.headers(), peer, host).await;
        let status = match decision {
            GateDecision::Allow(Some(principal)) => {
                if let Some(owner_id) = principal.owner_user_id.filter(|owner| *owner > 0) {
                    let abort = self
                        .native_routes
                        .as_ref()
                        .and_then(|routes| routes.task_execution())
                        .cloned()
                        .map(|execution| -> tofu_front_push::socket::AbortTask {
                            Box::new(move |task_id| {
                                let _ = execution.abort_task(owner_id, task_id);
                            })
                        });
                    let request_id = resolve_request_id(request.headers(), request.uri().query());
                    return push
                        .handle_native(
                            request, owner_id, request_id, abort,
                            Arc::new(control_rpc::ControlRpc::default()),
                        )
                        .map(|body| body.map_err(BoxError::from).boxed());
                }
                StatusCode::UNAUTHORIZED
            }
            GateDecision::ForbiddenCrossSite => StatusCode::FORBIDDEN,
            GateDecision::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::UNAUTHORIZED,
        };
        text_response(
            status,
            status.canonical_reason().unwrap_or("Push handshake refused"),
        )
    }

    /// Access the shared hub for a configured `/api/push` socket.
    pub fn push_hub(&self) -> Option<Arc<tofu_front_push::hub::PushHub>> {
        self.push.as_ref().map(|door| Arc::clone(door.hub()))
    }

    /// Mint the first personal admin credential, if the owner has none.
    ///
    /// Returns the plaintext exactly once; the recovery copy is written by
    /// [`NativeRoutes::bootstrap_personal_admin_key`].
    pub async fn bootstrap_personal_admin_key(&self) -> Result<Option<String>, String> {
        match &self.native_routes {
            Some(routes) => routes.bootstrap_personal_admin_key().await,
            None => Ok(None),
        }
    }

    fn local_first_run_token(&self) -> Option<String> {
        self.native_routes
            .as_ref()
            .and_then(|routes| routes.local_first_run_token())
    }

    pub async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Result<Response<BoxBody>, Infallible> {
        let request_started_at_ms = routes::now_millis();
        if let Some(push) = &self.push {
            if PushFrontDoor::accepts(&request) {
                return Ok(self.handle_push(push, request, peer).await);
            }
        }
        let request_id = resolve_request_id(request.headers(), request.uri().query());
        if self.native_routes.is_some() || self.standalone {
            if let Some(resp) = routes::pages::retired_api_major_response(
                request.method(),
                request.uri().path(),
                &request_id,
            ) {
                return Ok(with_request_id(resp, &request_id));
            }
        }
        let mut principal: Option<AuthContext> = None;
        if let Some(auth) = &self.auth {
            let path = request.uri().path();
            // Match Python's `_API_PREFIXES`; an Upgrade header is not an
            // authentication bypass. `/api/push` is handled above by the push
            // door or by the upstream's own socket gate. Retired legacy majors
            // (`/api/v1`, `/api/v3`) bypass auth so pre-auth 426 gate answers
            // `api_version_upgrade_required` before authentication.
            let retired_legacy = path == "/api/v1"
                || path.starts_with("/api/v1/")
                || path == "/api/v3"
                || path.starts_with("/api/v3/");
            let is_private_index = self.native_routes.is_some()
                && matches!(request.method(), &Method::GET | &Method::HEAD)
                && matches!(path, "/" | "/index.html");
            let public_endpoint = matches!(
                path,
                "/api/openapi.json"
                    | "/api/openapi.yaml"
                    | "/api/docs"
                    | "/api/redoc"
                    | "/api/health"
                    | "/health/live"
                    | "/health/ready"
                    | "/health/startup"
                    | "/health/quiescence"
                    | "/favicon.svg"
                    | "/login"
                    | "/dashboard"
            );
            let gated = (path.starts_with("/api/")
                || path.starts_with("/v1/")
                || path == "/metrics"
                || is_private_index)
                && !public_endpoint;
            if gated && path != "/api/push" && !retired_legacy {
                let host = request
                    .headers()
                    .get(http::header::HOST)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let auth_path = if is_private_index { "/" } else { path };
                let loopback = address_is_loopback(peer);
                let auth_mode = auth.mode();
                let login_token = if is_private_index && loopback {
                    self.local_first_run_token()
                } else {
                    None
                };
                match auth
                    .authorize(
                        request.headers(),
                        request.method().as_str(),
                        auth_path,
                        request.uri().query(),
                        peer,
                        &host,
                    )
                    .await
                {
                    GateDecision::Allow(context) => {
                        if is_private_index && context.is_none() {
                            return Ok(with_request_id(
                                routes::pages::private_index_unauthorized_response(
                                    request.method(),
                                    login_token.as_deref(),
                                    auth_mode,
                                    loopback,
                                ),
                                &request_id,
                            ));
                        }
                        // Only exchange `?token=` into an HttpOnly session cookie on browser
                        // HTML shell navigations (`/` or `/index.html`); API and SSE clients
                        // passing `?token=` on `/api/*`, `/v1/*`, or `/metrics` expect a direct
                        // response rather than a 303 redirect.
                        if is_private_index && matches!(request.method(), &Method::GET) {
                            if let Some(token) = routes::query_param(request.uri().query(), "token")
                            {
                                if !token.is_empty() {
                                    return Ok(with_request_id(
                                        session_cookie_redirect(request.uri(), &token),
                                        &request_id,
                                    ));
                                }
                            }
                        }
                        principal = context
                    }
                    GateDecision::Unauthorized | GateDecision::NotFound if is_private_index => {
                        return Ok(with_request_id(
                            routes::pages::private_index_unauthorized_response(
                                request.method(),
                                login_token.as_deref(),
                                auth_mode,
                                loopback,
                            ),
                            &request_id,
                        ));
                    }
                    decision => {
                        return Ok(with_request_id(
                            gate_response(decision, path, &request_id),
                            &request_id,
                        ));
                    }
                }
            }
        }
        if let Some(gate) = &self.request_gate {
            if let Some(refusal) = gate.refuse(request.method(), request.uri().path()) {
                return Ok(with_request_id(
                    self.refusal_response(
                        request.method(),
                        request.uri().path(),
                        refusal,
                        &request_id,
                    ),
                    &request_id,
                ));
            }
        }
        if let Some(sse) = &self.conversation_sse {
            if request.method() == Method::GET {
                let path = request.uri().path();
                if path == "/api/v4/conversation-events" {
                    let response = sse
                        .handle_multiplexed(request.uri().query(), principal.as_ref(), &request_id)
                        .await;
                    return Ok(with_request_id(response, &request_id));
                }
                if let Some(conversation_id) = conversation_sse::match_single_events_path(path) {
                    let response = sse
                        .handle_single(
                            &conversation_id,
                            request.headers(),
                            request.uri().query(),
                            principal.as_ref(),
                            &request_id,
                        )
                        .await;
                    return Ok(with_request_id(response, &request_id));
                }
            }
        }
        if let Some(routes) = &self.native_routes {
            #[cfg(unix)]
            if let Some(id) = request.uri().path()
                .strip_prefix(tofu_resource_fabric::native_workspace::STREAM_PREFIX)
                .map(str::to_owned)
            {
                let response = routes::desktop_workspace::stream(
                    routes, request, &id, principal.as_ref(),
                ).await;
                return Ok(with_request_id(response, &request_id));
            }
            // True streaming video upload: stream chunks straight from `Incoming`
            // directly to disk with bounded memory — NEVER buffered via `collect_bounded_body`.
            if routes::video_upload::is_video_upload_path(request.method(), request.uri().path()) {
                let (parts, incoming) = request.into_parts();
                let path = parts.uri.path().to_owned();
                let response = routes::video_upload::handle_streaming_video_upload(
                    routes,
                    &parts.method,
                    &path,
                    &parts.headers,
                    incoming,
                    principal.as_ref(),
                    &request_id,
                )
                .await;
                return Ok(with_request_id(response, &request_id));
            }
            if matches!(request.method(), &Method::GET | &Method::HEAD) {
                if let Some(response) = routes
                    .handle_with_peer(
                        request.method(),
                        request.uri().path(),
                        request.uri().query(),
                        request.headers(),
                        Bytes::new(),
                        Some(peer.ip()),
                        principal.as_ref(),
                        &request_id,
                    )
                    .await
                {
                    return Ok(with_request_id(response, &request_id));
                }
            } else if routes.claims_mutation(request.method(), request.uri().path()) {
                let (parts, incoming) = request.into_parts();
                let path = parts.uri.path().to_owned();
                let query = parts.uri.query().map(str::to_owned);
                let max_body = routes.max_mutation_body_bytes(&parts.method, &path);
                let body_bytes = match collect_bounded_body(incoming, max_body).await {
                    Ok(bytes) => bytes,
                    Err(BodyReadError::TooLarge) => {
                        return Ok(with_request_id(
                            v4_problem_response(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                "payload_too_large",
                                "Payload too large",
                                &format!(
                                    "Payload too large (max {:.1} MB)",
                                    max_body as f64 / (1024.0 * 1024.0)
                                ),
                                &path,
                                &request_id,
                            ),
                            &request_id,
                        ));
                    }
                    Err(BodyReadError::Transport) => {
                        return Ok(with_request_id(
                            v4_problem_response(
                                StatusCode::BAD_REQUEST,
                                "bad_request",
                                "Bad request",
                                "Failed to read request body",
                                &path,
                                &request_id,
                            ),
                            &request_id,
                        ));
                    }
                };
                if let Some(response) = routes
                    .handle_with_peer_at(
                        &parts.method,
                        &path,
                        query.as_deref(),
                        &parts.headers,
                        body_bytes.clone(),
                        Some(peer.ip()),
                        principal.as_ref(),
                        &request_id,
                        request_started_at_ms,
                    )
                    .await
                {
                    return Ok(with_request_id(response, &request_id));
                }
                if self.standalone {
                    return Ok(with_request_id(
                        standalone_not_found_response(&parts.method, &path, &request_id),
                        &request_id,
                    ));
                }
                // Dynamic mutation fallthrough (e.g. live running task, project
                // router provisioning, or external witness verification): forward
                // the collected request body untouched to the retained Python host.
                let fallthrough_method = parts.method.clone();
                Self::record_proxied_liveness(routes, &fallthrough_method, &path);
                let response = self
                    .proxy_parts(parts, full_body(body_bytes), peer, principal.as_ref(), None)
                    .await;
                Self::record_proxied_liveness(routes, &fallthrough_method, &path);
                return Ok(response);
            }
        }
        if matches!(request.method(), &Method::GET | &Method::HEAD) {
            let method = request.method();
            let headers = request.headers();
            let path = request.uri().path();
            let query = request.uri().query();
            match path {
                "/healthz" => return Ok(with_request_id(self.health(method), &request_id)),
                "/" | "/index.html" => {
                    if let Some(response) = self.serve_index_file(method, headers).await {
                        return Ok(with_request_id(response, &request_id));
                    }
                }
                "/login" | "/login/" | "/signup" | "/signup/" => {
                    if let Some(response) = self
                        .serve_optional_file(
                            method,
                            headers,
                            &self.static_root.join("login.html"),
                            StaticOptions {
                                content_type: Some(HeaderValue::from_static(
                                    "text/html; charset=utf-8",
                                )),
                                cache_control: "public, max-age=43200",
                                is_font: false,
                                advertise_accept_ranges: false,
                            },
                        )
                        .await
                    {
                        return Ok(with_request_id(response, &request_id));
                    }
                }
                "/dashboard" | "/dashboard/" => {
                    if let Some(response) = self
                        .serve_optional_file(
                            method,
                            headers,
                            &self.static_root.join("dashboard.html"),
                            StaticOptions {
                                content_type: Some(HeaderValue::from_static(
                                    "text/html; charset=utf-8",
                                )),
                                cache_control: "public, max-age=43200",
                                is_font: false,
                                advertise_accept_ranges: false,
                            },
                        )
                        .await
                    {
                        return Ok(with_request_id(response, &request_id));
                    }
                }
                "/favicon.ico" | "/favicon.svg" => {
                    return Ok(with_request_id(
                        self.favicon(method, headers, path).await,
                        &request_id,
                    ));
                }
                "/sw.js" => {
                    return Ok(with_request_id(
                        self.root_static_file(
                            method,
                            headers,
                            "sw.js",
                            HeaderValue::from_static("text/javascript; charset=utf-8"),
                            "no-cache",
                        )
                        .await,
                        &request_id,
                    ));
                }
                "/manifest.json" => {
                    return Ok(with_request_id(
                        self.root_static_file(
                            method,
                            headers,
                            "manifest.json",
                            HeaderValue::from_static("application/json"),
                            "public, max-age=86400",
                        )
                        .await,
                        &request_id,
                    ));
                }
                "/robots.txt" => {
                    return Ok(with_request_id(
                        self.root_static_file(
                            method,
                            headers,
                            "robots.txt",
                            HeaderValue::from_static("text/plain; charset=utf-8"),
                            "public, max-age=86400",
                        )
                        .await,
                        &request_id,
                    ));
                }
                _ if path.starts_with("/static/") => {
                    return Ok(with_request_id(
                        self.static_file(method, headers, path, query).await,
                        &request_id,
                    ));
                }
                _ => {}
            }
        }
        let req_method = request.method().clone();
        let req_path = request.uri().path().to_owned();
        if self.standalone {
            return Ok(with_request_id(
                standalone_not_found_response(&req_method, &req_path, &request_id),
                &request_id,
            ));
        }
        if let Some(routes) = &self.native_routes {
            Self::record_proxied_liveness(routes, &req_method, &req_path);
        }
        let response = self.proxy(request, peer, principal.as_ref()).await;
        if let Some(routes) = &self.native_routes {
            Self::record_proxied_liveness(routes, &req_method, &req_path);
        }
        Ok(response)
    }

    fn record_proxied_liveness(routes: &NativeRoutes, method: &Method, req_path: &str) {
        if req_path.starts_with("/api/") || req_path.starts_with("/v1/") {
            routes.note_proxied_api_traffic();
        }
        if matches!(req_path, "/api/desktop/poll" | "/api/v4/desktop/poll") {
            routes.note_desktop_poll();
        } else if matches!(
            req_path,
            "/api/v4/mcp/connect"
                | "/api/v4/mcp/disconnect"
                | "/api/v4/mcp/catalog/install"
                | "/api/v4/mcp/catalog/uninstall"
                | "/api/v4/mcp/updates/apply"
        ) {
            routes.note_mcp_bridge_activity();
        } else if req_path == "/api/v4/daily-report/generate"
            || req_path == "/api/v4/daily-report"
            || req_path.starts_with("/api/v4/daily-report/backfill/")
        {
            routes.note_daily_report_generate();
        } else if req_path.starts_with("/api/v4/providers/")
            && req_path.ends_with("/probe-cells/start")
        {
            routes.note_probe_cells_start();
        } else if req_path == "/api/pdf/vlm-parse" && *method == Method::POST {
            routes.note_vlm_parse_start();
        } else if req_path == "/api/v4/oauth/accounts/commands" && *method == Method::POST {
            routes.note_oauth_accounts_command();
        } else if matches!(
            req_path,
            "/api/v4/database/backend" | "/api/v4/database/migration/cancel"
        ) && *method == Method::POST
        {
            routes.note_database_migration_mutation();
        } else if matches!(
            req_path,
            "/api/v4/paper/translate/start" | "/api/v4/agents/paper/translate"
        ) && *method == Method::POST
        {
            routes.note_paper_translate_start();
        } else if matches!(
            req_path,
            "/api/v4/paper/report/start" | "/api/v4/agents/paper/report"
        ) && *method == Method::POST
        {
            routes.note_paper_report_start();
        } else if req_path == "/api/v4/paper/podcast/start" && *method == Method::POST {
            routes.note_paper_podcast_start();
        } else if req_path == "/api/v4/paper/qa/start" && *method == Method::POST {
            routes.note_paper_qa_start();
        } else if matches!(
            req_path,
            "/api/v4/paper/recommend/start" | "/api/v4/paper/recommend"
        ) && *method == Method::POST
        {
            routes.note_paper_recommend_start();
        } else if req_path == "/api/v4/paper/deepen/start" && *method == Method::POST {
            routes.note_paper_deepen_start();
        } else if (req_path == "/api/v4/motion/videos"
            || req_path == "/api/v4/paper/video/start"
            || (req_path.starts_with("/api/v4/motion/videos/")
                && (req_path.ends_with("/regen")
                    || req_path.ends_with("/edit")
                    || req_path.ends_with("/revert")
                    || req_path.ends_with("/subtitle-style"))))
            && *method == Method::POST
        {
            routes.note_motion_start();
        } else if matches!(
            req_path,
            "/api/v4/orchestrations/run" | "/api/v4/orchestrations/tasks"
        ) && *method == Method::POST
        {
            routes.note_orch_run_start();
        }

        // Broad execution-activity latch: any proxied request that can spawn
        // an in-process task, chat turn, agent, swarm, background shell
        // command, or scheduled/timer execution activates fallthrough for
        // live task/activity/swarm/human-io routes.
        if *method == Method::POST
            && (req_path.starts_with("/api/v4/chat/")
                || req_path.starts_with("/api/v4/tasks/")
                || req_path == "/api/v4/agent/run"
                || req_path.starts_with("/api/v4/agents/")
                || req_path.starts_with("/api/v4/orchestrations/")
                || req_path.starts_with("/api/v4/scheduler/")
                || req_path.starts_with("/api/v4/timer/")
                || req_path.starts_with("/api/v4/research/")
                || req_path.starts_with("/api/v4/motion/")
                || req_path.starts_with("/api/v4/paper/")
                || req_path.starts_with("/api/v4/translate")
                || req_path.starts_with("/api/v4/project/coordination/")
                || req_path.starts_with("/api/v4/project/brain/checkers/run")
                || req_path.starts_with("/api/v4/conversations/")
                || req_path.starts_with("/api/v4/channels/outbox/")
                || req_path.starts_with("/v1/"))
        {
            routes.note_execution_activity();
        }
    }

    fn refusal_response(
        &self,
        method: &Method,
        path: &str,
        refusal: RequestRefusal,
        request_id: &str,
    ) -> Response<BoxBody> {
        if path == "/api/v4" || path.starts_with("/api/v4/") {
            return v4_problem_response(
                refusal.status,
                &refusal.code,
                &refusal.title,
                &refusal.detail,
                path,
                request_id,
            );
        }
        if path.starts_with("/api/") || path.starts_with("/v1/") {
            let payload = serde_json::json!({
                "error": refusal.title,
                "code": refusal.code,
                "detail": refusal.detail,
            });
            return routes::raw_json_response(method, refusal.status, &payload);
        }
        static_error_response(method, refusal.status, &refusal.title)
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

    async fn serve_index_file(
        &self,
        method: &Method,
        headers: &HeaderMap,
    ) -> Option<Response<BoxBody>> {
        // The checkout's `index.html` is a server-rendered shell carrying
        // `<!-- TOFU_APP_ASSETS -->` (Vite graph, boot config, pushOriginProof,
        // crash reporting headers, and auth gate). Only serve a pre-rendered
        // static file directly; otherwise proxy to the application shell owner.
        let sample = tokio::fs::read(&self.index_file).await.ok()?;
        if sample
            .windows(INDEX_TEMPLATE_MARKER.len())
            .any(|window| window == INDEX_TEMPLATE_MARKER)
        {
            return None;
        }
        self.serve_optional_file(
            method,
            headers,
            &self.index_file,
            StaticOptions {
                content_type: Some(HeaderValue::from_static("text/html; charset=utf-8")),
                cache_control: "no-store",
                is_font: false,
                advertise_accept_ranges: true,
            },
        )
        .await
    }

    async fn favicon(&self, method: &Method, headers: &HeaderMap, path: &str) -> Response<BoxBody> {
        let file = self.static_root.join(&path[1..]);
        if let Some(response) = self
            .serve_optional_file(
                method,
                headers,
                &file,
                StaticOptions {
                    content_type: content_type(&file),
                    cache_control: "public, max-age=86400",
                    is_font: false,
                    advertise_accept_ranges: false,
                },
            )
            .await
        {
            return response;
        }
        static_http::serve_bytes(
            method,
            headers,
            Bytes::from_static(FAVICON_SVG.as_bytes()),
            StaticOptions {
                content_type: Some(HeaderValue::from_static("image/svg+xml; charset=utf-8")),
                cache_control: "public, max-age=86400",
                is_font: false,
                advertise_accept_ranges: false,
            },
        )
    }

    async fn root_static_file(
        &self,
        method: &Method,
        headers: &HeaderMap,
        filename: &str,
        content_type_header: HeaderValue,
        cache_control: &'static str,
    ) -> Response<BoxBody> {
        let file = self.static_root.join(filename);
        self.serve_file(
            method,
            headers,
            &file,
            StaticOptions {
                content_type: Some(content_type_header),
                cache_control,
                is_font: false,
                advertise_accept_ranges: true,
            },
        )
        .await
    }

    async fn serve_optional_file(
        &self,
        method: &Method,
        headers: &HeaderMap,
        file: &Path,
        options: StaticOptions,
    ) -> Option<Response<BoxBody>> {
        static_http::serve_file_result(method, headers, file, options)
            .await
            .ok()
    }

    async fn serve_file(
        &self,
        method: &Method,
        headers: &HeaderMap,
        file: &Path,
        options: StaticOptions,
    ) -> Response<BoxBody> {
        match static_http::serve_file_result(method, headers, file, options).await {
            Ok(response) => response,
            Err(StatusCode::NOT_FOUND) => {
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
        headers: &HeaderMap,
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
        self.serve_file(
            method,
            headers,
            &file,
            StaticOptions {
                content_type: content_type(&file),
                cache_control,
                is_font,
                advertise_accept_ranges: true,
            },
        )
        .await
    }

    async fn proxy(
        &self,
        mut request: Request<Incoming>,
        peer: SocketAddr,
        principal: Option<&AuthContext>,
    ) -> Response<BoxBody> {
        let is_upgrade = request
            .headers()
            .get(http::header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
        let client_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut request));

        let (parts, body) = request.into_parts();
        let boxed = body.map_err(BoxError::from).boxed();
        self.proxy_parts(parts, boxed, peer, principal, client_upgrade)
            .await
    }

    async fn proxy_parts(
        &self,
        parts: http::request::Parts,
        body: BoxBody,
        peer: SocketAddr,
        principal: Option<&AuthContext>,
        client_upgrade: Option<hyper::upgrade::OnUpgrade>,
    ) -> Response<BoxBody> {
        let is_upgrade = client_upgrade.is_some();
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
            let preserve_upgrade = is_upgrade && matches!(name.as_str(), "connection" | "upgrade");
            if (preserve_upgrade || !hop_by_hop(name)) && !proxy_identity::is_claim_header(name) {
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
            Ok(mut upstream_response) => {
                if upstream_response.status() == StatusCode::SWITCHING_PROTOCOLS {
                    if let Some(client_upgrade) = client_upgrade {
                        let upstream_upgrade = hyper::upgrade::on(&mut upstream_response);
                        let mut response = Response::new(full_body(Bytes::new()));
                        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                        *response.version_mut() = upstream_response.version();
                        for (name, value) in upstream_response.headers().iter() {
                            let preserve_upgrade =
                                matches!(name.as_str(), "connection" | "upgrade");
                            if preserve_upgrade || !hop_by_hop(name) {
                                response.headers_mut().append(name, value.clone());
                            }
                        }
                        tokio::spawn(async move {
                            if let (Ok(client_io), Ok(upstream_io)) =
                                tokio::join!(client_upgrade, upstream_upgrade)
                            {
                                let mut client_io = TokioIo::new(client_io);
                                let mut upstream_io = TokioIo::new(upstream_io);
                                let _ =
                                    tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io)
                                        .await;
                            }
                        });
                        return response;
                    }
                }
                let (parts, body) = upstream_response.into_parts();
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
            _ = &mut shutdown => {
                if let Some(push) = &host.push {
                    push.shutdown();
                }
                return Ok(());
            }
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

fn rid_is_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Mirror `lib/log.py:resolve_inbound_rid`: accept a safe client `X-Request-ID`
/// header or `_rid` query value, else mint a 12-hex correlation token.
pub(crate) fn resolve_request_id(headers: &HeaderMap, query: Option<&str>) -> String {
    if let Some(header_val) = headers
        .get(&X_REQUEST_ID)
        .and_then(|value| value.to_str().ok())
    {
        if rid_is_safe(header_val) {
            return header_val.to_owned();
        }
    }
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "_rid" && rid_is_safe(&value) {
                return value.into_owned();
            }
        }
    }
    let seq = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    format!("{:012x}", mixed & 0xFFFF_FFFF_FFFF)
}

pub(crate) fn with_request_id(
    mut response: Response<BoxBody>,
    request_id: &str,
) -> Response<BoxBody> {
    if !response.headers().contains_key(&X_REQUEST_ID) {
        if let Ok(value) = HeaderValue::from_str(request_id) {
            response.headers_mut().insert(X_REQUEST_ID, value);
        }
    }
    response
}

pub(crate) fn v4_problem_response(
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    // Emit exact `lib/api_v4.py:problem_response` field order so differential
    // tests compare byte-for-byte with Python's RFC 7807 serializer.
    let problem_type = format!("urn:tofu:problem:{code}");
    let q = |value: &str| serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    let body = format!(
        "{{\"type\":{},\"title\":{},\"status\":{},\"detail\":{},\"instance\":{},\"code\":{},\"requestId\":{}}}",
        q(&problem_type),
        q(title),
        status.as_u16(),
        q(detail),
        q(instance),
        q(code),
        q(request_id),
    );
    let len = body.len();
    let mut response = Response::new(full_body(Bytes::from(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn gate_response(decision: GateDecision, path: &str, request_id: &str) -> Response<BoxBody> {
    if path == "/api/v4" || path.starts_with("/api/v4/") {
        return match decision {
            GateDecision::Unauthorized | GateDecision::ForbiddenCrossSite => v4_problem_response(
                StatusCode::UNAUTHORIZED,
                "permission",
                "Authentication required",
                "Authentication required. Send Authorization: Bearer tofu_live_\u{2026}",
                path,
                request_id,
            ),
            GateDecision::Forbidden { missing_scope } => v4_problem_response(
                StatusCode::FORBIDDEN,
                "permission_denied",
                "Permission denied",
                &format!("Missing required scope: {missing_scope}"),
                path,
                request_id,
            ),
            GateDecision::MethodNotAllowed => v4_problem_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Method not allowed",
                "This API v4 resource does not support the requested method.",
                path,
                request_id,
            ),
            GateDecision::NotFound => v4_problem_response(
                StatusCode::NOT_FOUND,
                "not_found",
                "Resource not found",
                "The requested API v4 resource does not exist.",
                path,
                request_id,
            ),
            GateDecision::Unavailable { .. } => v4_problem_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "Storage request failed",
                "The storage authority could not complete this request.",
                path,
                request_id,
            ),
            GateDecision::Allow(_) => unreachable!("Allow is handled before gate_response"),
        };
    }
    if matches!(decision, GateDecision::NotFound) && path.starts_with("/api/") {
        let body = serde_json::json!({
            "error": format!("Not Found: {path}"),
            "ok": false,
            "request_id": request_id,
        });
        let mut bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        let len = bytes.len();
        let mut response = Response::new(full_body(Bytes::from(bytes)));
        *response.status_mut() = StatusCode::NOT_FOUND;
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(len));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        return response;
    }
    let status = decision.status();
    let body = decision.body();
    let mut response = json_response(status, body);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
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

enum BodyReadError {
    TooLarge,
    Transport,
}

async fn collect_bounded_body(
    mut body: Incoming,
    max_bytes: usize,
) -> Result<Bytes, BodyReadError> {
    let mut buffer = Vec::new();
    while let Some(frame_result) = body.frame().await {
        let frame = frame_result.map_err(|_| BodyReadError::Transport)?;
        if let Ok(chunk) = frame.into_data() {
            if buffer.len().saturating_add(chunk.len()) > max_bytes {
                return Err(BodyReadError::TooLarge);
            }
            buffer.extend_from_slice(&chunk);
        }
    }
    Ok(Bytes::from(buffer))
}

pub(crate) fn full_body(bytes: Bytes) -> BoxBody {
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
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "html" | "htm" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "map" => "application/json",
        "wasm" => "application/wasm",
        _ => return None,
    };
    HeaderValue::from_static(value).into()
}

fn standalone_not_found_response(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    if path == "/api/v4" || path.starts_with("/api/v4/") {
        return v4_problem_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Not found",
            "The requested URL was not found on the server.",
            path,
            request_id,
        );
    }
    if path.starts_with("/api/") || path.starts_with("/v1/") {
        let payload = serde_json::json!({"error": "Not found"});
        let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
        let len = bytes.len();
        let body = if *method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(bytes))
        };
        let mut resp = Response::new(body);
        *resp.status_mut() = StatusCode::NOT_FOUND;
        resp.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(len));
        resp.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }
    static_error_response(method, StatusCode::NOT_FOUND, "Not Found")
}

fn session_cookie_redirect(uri: &Uri, token: &str) -> Response<BoxBody> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        if key != "token" {
            serializer.append_pair(&key, &value);
        }
    }
    let query = serializer.finish();
    let location = if query.is_empty() {
        uri.path().to_owned()
    } else {
        format!("{}?{}", uri.path(), query)
    };
    let cookie = format!("tofu_session={token}; Max-Age=2592000; HttpOnly; Path=/; SameSite=Lax");
    let (Ok(location), Ok(cookie)) = (
        HeaderValue::from_str(&location),
        HeaderValue::from_str(&cookie),
    ) else {
        let mut resp = Response::new(full_body(Bytes::new()));
        *resp.status_mut() = StatusCode::BAD_REQUEST;
        return resp;
    };
    let mut resp = Response::new(full_body(Bytes::new()));
    *resp.status_mut() = StatusCode::SEE_OTHER;
    resp.headers_mut().insert(LOCATION, location);
    resp.headers_mut().insert(SET_COOKIE, cookie);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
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
    fn query_token_login_sets_the_session_cookie_and_strips_the_token() {
        let uri: Uri = "/?token=tofu_admin_abc&tab=chat".parse().unwrap();
        let resp = session_cookie_redirect(&uri, "tofu_admin_abc");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get(LOCATION).unwrap().to_str().unwrap(),
            "/?tab=chat"
        );
        let cookie = resp.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(cookie.starts_with("tofu_session=tofu_admin_abc;"));
        assert!(cookie.contains("HttpOnly"));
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

/// The Research review job kind advertised by the resident execution owner.
pub use tofu_contracts::research_review_dispatch::JOB_KIND as RESEARCH_REVIEW_JOB_KIND;
pub use tofu_contracts::integration_execution::JOB_KIND as PROJECT_INTEGRATION_JOB_KIND;
pub use tofu_contracts::research_survey_map::JOB_KIND as RESEARCH_SURVEY_MAP_JOB_KIND;
pub use tofu_contracts::research_survey_map::MAP_BATCH_JOB as RESEARCH_SURVEY_MAP_BATCH_JOB_KIND;
pub use tofu_contracts::research_survey_map::REDUCE_JOB as RESEARCH_SURVEY_REDUCE_JOB_KIND;
pub use tofu_contracts::research_survey_map::REDUCE_GROUP_JOB as RESEARCH_SURVEY_REDUCE_GROUP_JOB_KIND;
pub use tofu_contracts::research_survey_map::SYNTHESIS_JOB as RESEARCH_SURVEY_SYNTHESIS_JOB_KIND;
pub use tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB as RESEARCH_SURVEY_MULTI_SYNTHESIS_JOB_KIND;
