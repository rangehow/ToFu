//! Native HTTP/SSE/WS front door.
//!
//! Responsibility: bind the listener, answer health and static requests,
//! enforce the auth gate, serve the native `/api/v4` routes and conversation
//! SSE, and own the optional `/api/push` upgrade through [`crate::push`].
//! `packages/tofu-server` composes this host as the production entrypoint;
//! without a storage connection the storage routes fail closed rather than
//! inventing an upstream. Entry points: [`Config`], [`FrontHost`], [`serve`],
//! and the optional composition seam [`RequestGate`]. No tokio worker count is
//! sized here; the runtime is created by the caller.

use crate::routes::database_panel::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS,
};
pub mod auth;
pub mod auth_mode;
pub mod authz;
mod control_rpc;
pub mod conversation_sse;
pub mod cors;
pub mod credential;
pub mod desktop_domain;
/// What frontend the process is *serving*, projected into health/readiness.
pub mod frontend_bundle;
pub mod licensing;
pub mod llm_wire;
pub mod project_dispatch_service;
pub mod push;
pub mod rate_limit;
#[cfg(target_os = "linux")]
pub mod resource_egress;
pub mod routes;
pub mod static_http;
pub mod storage_auth;
pub mod webhooks_engine;

use crate::auth::AuthContext;
use crate::auth_mode::address_is_loopback;
use crate::conversation_sse::ConversationSse;
use crate::push::PushFrontDoor;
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
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use std::convert::Infallible;
use std::error::Error;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
/// Shared Windows verbatim-path (`\\?\`) normalization and component-wise
/// POSIX relative joins owned by `tofu_bytes_util::path_norm`.
pub use tofu_bytes_util::path_norm::{
    canonical_path as canonical_normalized_path, join_posix_rel, normalize_path,
};
use tokio::net::TcpListener;

const INDEX_TEMPLATE_MARKER: &[u8] = b"<!-- TOFU_APP_ASSETS -->";
/// Bounded JSON request body cap for claimed native mutation endpoints
/// (uploads and large streaming bodies use dedicated streaming paths).
pub(crate) const MAX_NATIVE_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
/// Bound one recorded HTTP error message (log record ceiling; not a tuning knob).
const REQUEST_ERROR_MESSAGE_MAX_CHARS: usize = 512;

/// One structured server-side record for an HTTP response with status >= 400.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestErrorRecord {
    pub request_id: String,
    pub method: String,
    /// Published route pattern (`/api/v4/conversations/<conv_id>`) when the
    /// request matched one; otherwise the request path.
    pub route: String,
    pub status: u16,
    pub error_code: String,
    pub error_kind: String,
    pub error_message: String,
    /// Queue-full drops coalesced into this accepted record (0 when none).
    pub dropped_since_last: u64,
}

/// Non-blocking sink for HTTP error records. Implementations must return
/// promptly; durable I/O belongs to a receiver, never the request thread.
pub trait RequestErrorLog: Send + Sync {
    fn record(&self, record: RequestErrorRecord);
}

/// Server-only error metadata attached to an error response so the log record
/// keeps the real cause even when the public body is static/redacted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResponseErrorMeta {
    pub code: String,
    pub kind: String,
    pub message: String,
}

/// Install the workspace-standard `ring` rustls crypto provider once per process
/// so `reqwest` (`rustls-no-provider`) and direct `rustls` callers share one TLS
/// crypto stack without compiling or linking `aws-lc-rs`/`aws-lc-sys`.
pub fn ensure_tls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Type-erased join handle returned by [`spawn_blocking`].
///
/// Erasing the return type `R` behind `Box<dyn Any + Send>` lets the entire
/// crate share a single `tokio::runtime::task::harness` monomorphization for
/// all 600+ `spawn_blocking` call sites instead of compiling ~200 separate
/// `Harness<BlockingTask<...>>` copies into one release CGU.
pub(crate) struct BlockingJoinHandle<R> {
    inner: tokio::task::JoinHandle<Box<dyn std::any::Any + Send>>,
    _marker: std::marker::PhantomData<fn() -> R>,
}

impl<R> Unpin for BlockingJoinHandle<R> {}

impl<R> BlockingJoinHandle<R> {
    pub(crate) fn abort(&self) {
        self.inner.abort();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }
}

impl<R: Send + 'static> std::future::Future for BlockingJoinHandle<R> {
    type Output = Result<R, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.inner).poll(cx).map(|res| {
            res.map(|boxed| {
                *boxed
                    .downcast::<R>()
                    .expect("spawn_blocking return type matches handle")
            })
        })
    }
}

#[inline(never)]
fn spawn_blocking_erased(
    f: Box<dyn FnOnce() -> Box<dyn std::any::Any + Send> + Send + 'static>,
) -> tokio::task::JoinHandle<Box<dyn std::any::Any + Send>> {
    tokio::task::spawn_blocking(f)
}

/// Type-erased `tokio::task::spawn_blocking` wrapper.
///
/// Boxing both the closure and its return value before crossing into
/// `tokio::task::spawn_blocking` collapses all blocking task harness
/// instantiations into one non-generic stub while each closure still compiles
/// in parallel inside its caller module's CGU.
#[inline]
pub(crate) fn spawn_blocking<F, R>(f: F) -> BlockingJoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    BlockingJoinHandle {
        inner: spawn_blocking_erased(Box::new(move || {
            Box::new(f()) as Box<dyn std::any::Any + Send>
        })),
        _marker: std::marker::PhantomData,
    }
}

/// Type-erased `tokio::spawn` wrapper for crate-internal background tasks.
///
/// Boxing the future collapses per-closure `tokio::runtime::task::harness`
/// instantiations (generated twice for `multi_thread` and `current_thread`
/// schedulers) into one stub per output type `R`, eliminating monolithic
/// release CGU bottlenecks and duplicate machine code.
#[inline]
pub(crate) fn spawn_task<Fut, R>(fut: Fut) -> tokio::task::JoinHandle<R>
where
    Fut: std::future::Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    #[inline(never)]
    fn inner<R: Send + 'static>(
        fut: std::pin::Pin<Box<dyn std::future::Future<Output = R> + Send + 'static>>,
    ) -> tokio::task::JoinHandle<R> {
        tokio::spawn(fut)
    }
    inner(Box::pin(fut))
}

/// Canonical process boot identifier shared across `/api/health`,
/// `/api/v4/conversations/:id/sync`, `/api/v4/conversation-events` heartbeats,
/// and router/restart diagnostics. Every surface inside one `tofu-server`
/// process MUST report the exact same ID; mismatched IDs between `/sync` and
/// `/conversation-events` cause clients to enter an infinite resync loop.
pub fn process_boot_id() -> &'static str {
    static BOOT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT_ID.get_or_init(|| {
        let mut bytes = [0u8; 16];
        if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_ok() {
            hex::encode(bytes)
        } else {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            format!("{:032x}", nanos ^ (u128::from(std::process::id()) << 64))
        }
    })
}

/// Read the active Vite main bundle basename (e.g. `main-<hash>.js`) from
/// `<static_root>/vite/manifest.json` using an exact `(mtime, size)` witness
/// cached behind a lock-free-read snapshot. Inside a Tokio runtime, refreshes
/// run asynchronously on `spawn_blocking` so `/api/push` WebSocket ping frames
/// never block Tokio worker threads on disk I/O.
fn build_id_provider_for_static_root(static_root: PathBuf) -> crate::push::socket::BuildIdProvider {
    #[derive(Default)]
    struct Cache {
        signature: Option<(std::time::SystemTime, u64)>,
        build_id: Option<String>,
    }

    fn read_manifest_if_changed(
        manifest_path: &Path,
        cache: &std::sync::RwLock<Cache>,
    ) -> Option<String> {
        let Some(meta) = std::fs::symlink_metadata(manifest_path)
            .ok()
            .filter(|m| m.file_type().is_file())
        else {
            let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
            guard.signature = None;
            guard.build_id = None;
            return None;
        };
        let sig = meta.modified().ok().map(|mtime| (mtime, meta.len()));
        {
            let guard = cache.read().unwrap_or_else(|e| e.into_inner());
            if sig.is_some() && sig == guard.signature {
                return guard.build_id.clone();
            }
        }
        let parsed =
            read_regular_nofollow_to_string_bounded(manifest_path, MAX_NATIVE_JSON_BODY_BYTES)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|root| {
                    root.get("frontend/src/main.ts")
                        .and_then(|entry| entry.get("file"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|file| file.rsplit('/').next())
                        .filter(|name| name.starts_with("main-") && name.ends_with(".js"))
                        .map(str::to_owned)
                });
        let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
        guard.signature = sig;
        guard.build_id = parsed.clone();
        parsed
    }

    let manifest_path = Arc::new(static_root.join("vite").join("manifest.json"));
    let cache = Arc::new(std::sync::RwLock::new(Cache::default()));
    let refresh_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Prime initial snapshot once at startup so the very first ping already
    // carries the current bundle ID.
    let _ = read_manifest_if_changed(&manifest_path, &cache);

    Arc::new(move || {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let snapshot = cache
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .build_id
                .clone();
            if !refresh_in_flight.swap(true, Ordering::AcqRel) {
                let path = Arc::clone(&manifest_path);
                let cache = Arc::clone(&cache);
                let flag = Arc::clone(&refresh_in_flight);
                handle.spawn_blocking(move || {
                    let _ = read_manifest_if_changed(&path, &cache);
                    flag.store(false, Ordering::Release);
                });
            }
            snapshot
        } else {
            read_manifest_if_changed(&manifest_path, &cache)
        }
    })
}

/// Canonical app-shell logo (`<link rel="icon">` on `/`) and SVG favicon
/// fallback. Direct document tabs (PDFs, images, assets) have no HTML
/// `<link rel="icon">`, so browsers request `/favicon.ico`; both favicon
/// routes resolve the same tightly-cropped artwork instead of a padded
/// 32x32 placeholder.
pub(crate) const EMBEDDED_FAVICON_SVG: &str =
    include_str!("../../../../static/icons/tofu-welcome.svg");

/// Multi-size ICO (16/32/48/256) favicon fallback served for `/favicon.ico`.
pub(crate) const EMBEDDED_FAVICON_ICO: &[u8] = include_bytes!("../../../../static/icons/tofu.ico");

/// Resolution order and fallback bytes for `/favicon.ico` and `/favicon.svg`.
pub(crate) struct FaviconAsset {
    pub(crate) content_type: &'static str,
    pub(crate) candidates: [&'static str; 2],
    pub(crate) embedded: &'static [u8],
}

pub(crate) fn favicon_asset(path: &str) -> FaviconAsset {
    if path.ends_with(".ico") {
        FaviconAsset {
            content_type: "image/x-icon",
            candidates: ["favicon.ico", "icons/tofu.ico"],
            embedded: EMBEDDED_FAVICON_ICO,
        }
    } else {
        FaviconAsset {
            content_type: "image/svg+xml; charset=utf-8",
            candidates: ["favicon.svg", "icons/tofu-welcome.svg"],
            embedded: EMBEDDED_FAVICON_SVG.as_bytes(),
        }
    }
}

pub type BoxError = Box<dyn Error + Send + Sync>;
pub type BoxBody = http_body_util::combinators::BoxBody<Bytes, BoxError>;

/// Composition-level refusal evaluated after authentication and before the
/// native domain router. A host that composes a capability owner (for example
/// the Rust-only `tofu-server` execution port) uses it to fail closed with a
/// typed error instead of returning an ambiguous `404`.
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
/// native route or SSE stream runs.
pub trait RequestGate: Send + Sync {
    fn refuse(&self, method: &Method, path: &str) -> Option<RequestRefusal>;
}

/// One front host's configuration. Every value is explicit; defaults are
/// documented here rather than read from unrelated process state.
#[derive(Clone, Debug)]
pub struct Config {
    /// Address the front host binds.
    pub listen: SocketAddr,
    /// Checkout `static/` directory served for `/static/*`.
    pub static_root: PathBuf,
    /// SPA entry document served for `/` and `/index.html`.
    pub index_file: PathBuf,
}

impl Config {
    /// Construct a front-host configuration bound to `listen` with default
    /// `static` and `index.html` asset paths.
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            static_root: PathBuf::from("static"),
            index_file: PathBuf::from("index.html"),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        let listen = std::env::var("TOFU_FRONT_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:15010".to_string())
            .parse()
            .map_err(|error| format!("TOFU_FRONT_LISTEN is not a socket address: {error}"))?;
        let static_root = std::env::var("TOFU_FRONT_STATIC")
            .unwrap_or_else(|_| "static".to_string())
            .into();
        let index_file = std::env::var("TOFU_FRONT_INDEX")
            .unwrap_or_else(|_| "index.html".to_string())
            .into();
        Ok(Self {
            listen,
            static_root,
            index_file,
        })
    }
}

pub struct FrontHost {
    static_root: PathBuf,
    index_file: PathBuf,
    push: Option<Arc<PushFrontDoor>>,
    auth: Option<Arc<AuthGate>>,
    conversation_sse: Option<Arc<ConversationSse>>,
    native_routes: Option<Arc<NativeRoutes>>,
    request_gate: Option<Arc<dyn RequestGate>>,
    cors_policy: Option<cors::CorsPolicy>,
    rate_limiter: Arc<rate_limit::ApiKeyRateLimiter>,
    request_error_log: Option<Arc<dyn RequestErrorLog>>,
}

impl FrontHost {
    pub fn new(config: Config) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self {
            static_root: config.static_root,
            index_file: config.index_file,
            push: None,
            auth: None,
            conversation_sse: None,
            native_routes: None,
            request_gate: None,
            cors_policy: cors::CorsPolicy::from_env(),
            rate_limiter: Arc::new(rate_limit::ApiKeyRateLimiter::new()),
            request_error_log: None,
        }))
    }

    /// Override the CORS allowlist policy explicitly (defaults to `TOFU_CORS_ORIGINS`).
    pub fn with_cors_policy(mut self: Arc<Self>, policy: Option<cors::CorsPolicy>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("CORS policy attaches before the host is shared")
            .cors_policy = policy;
        self
    }

    /// Attach the storage-backed auth gate.
    pub fn with_auth(mut self: Arc<Self>, gate: Arc<AuthGate>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("auth attaches before the host is shared")
            .auth = Some(gate);
        self
    }

    /// Attach the native storage-backed conversation SSE owner
    /// (`/api/v4/conversation-events` and `/api/v4/conversations/{id}/events`).
    pub fn with_conversation_sse(mut self: Arc<Self>, sse: Arc<ConversationSse>) -> Arc<Self> {
        let host =
            Arc::get_mut(&mut self).expect("conversation SSE attaches before the host is shared");
        if let Some(routes) = &host.native_routes {
            routes.observe_office_reports(&sse);
        }
        host.conversation_sse = Some(sse);
        self
    }

    /// Attach the native Rust HTTP domain router. Mounted after `AuthGate`
    /// whenever the shared storage client is attached; unmatched paths return
    /// a structured `404 Not Found`.
    pub fn with_native_routes(mut self: Arc<Self>, routes: Arc<NativeRoutes>) -> Arc<Self> {
        let host = Arc::get_mut(&mut self).expect("native routes attach before the host is shared");
        if let Some(sse) = &host.conversation_sse {
            routes.observe_office_reports(sse);
        }
        routes.ensure_webhook_dispatcher();
        host.rate_limiter = routes.rate_limiter();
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

    /// Attach the server-side HTTP error-record sink. Every response with
    /// status >= 400 is reported once from `finalize_response`.
    pub fn with_request_error_log(mut self: Arc<Self>, log: Arc<dyn RequestErrorLog>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("request error log attaches before the host is shared")
            .request_error_log = Some(log);
        self
    }

    /// Attach the error-record sink after composition while the host is unique.
    pub fn set_request_error_log(&mut self, log: Arc<dyn RequestErrorLog>) {
        self.request_error_log = Some(log);
    }

    /// Install an authenticated standalone socket on the shared wake hub.
    pub fn with_native_push(mut self: Arc<Self>, hub: Arc<crate::push::hub::PushHub>) -> Arc<Self> {
        let host = Arc::get_mut(&mut self).expect("push attaches before the host is shared");
        let build_id = build_id_provider_for_static_root(host.static_root.clone());
        if let Some(routes) = &host.native_routes {
            routes.ensure_webhook_dispatcher_with(&hub);
        }
        host.push = Some(Arc::new(
            PushFrontDoor::native(hub).with_build_id_provider(build_id),
        ));
        self
    }

    async fn handle_push(
        &self,
        push: &PushFrontDoor,
        request: Request<Incoming>,
        peer: SocketAddr,
        request_id: String,
    ) -> Response<BoxBody> {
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
                    let can_abort = principal.has_scope("chat") || principal.has_scope("tasks");
                    let abort = can_abort
                        .then(|| self.native_routes.as_ref().cloned())
                        .flatten()
                        .map(|routes| -> crate::push::socket::AbortTask {
                            Box::new(move |task_id| {
                                let routes = Arc::clone(&routes);
                                let task_id = task_id.to_owned();
                                if let Some(execution) = routes.task_execution().cloned() {
                                    crate::spawn_blocking(move || {
                                        let _ = execution.abort_task(owner_id, &task_id);
                                    });
                                } else {
                                    crate::spawn_task(async move {
                                        let now_ms = crate::routes::now_millis();
                                        let payload = serde_json::Map::from_iter([
                                            ("task_id".to_owned(), serde_json::json!(task_id)),
                                            ("user_id".to_owned(), serde_json::json!(owner_id)),
                                            ("now_ms".to_owned(), serde_json::json!(now_ms)),
                                            (
                                                "reason".to_owned(),
                                                serde_json::json!("ws_push_abort"),
                                            ),
                                        ]);
                                        let cid =
                                            format!("ws-push-abort:{owner_id}:{task_id}:{now_ms}");
                                        let _ = routes
                                            .command(
                                                "worker_job.request_cancel",
                                                payload,
                                                Some(cid),
                                            )
                                            .await;
                                    });
                                }
                            })
                        });
                    return push
                        .handle_native(
                            request,
                            owner_id,
                            request_id,
                            abort,
                            Arc::new(control_rpc::ControlRpc::default()),
                        )
                        .map(|body| body.map_err(BoxError::from).boxed());
                }
                StatusCode::UNAUTHORIZED
            }
            GateDecision::Forbidden { .. } | GateDecision::ForbiddenCrossSite => {
                StatusCode::FORBIDDEN
            }
            GateDecision::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::UNAUTHORIZED,
        };
        text_response(
            status,
            status
                .canonical_reason()
                .unwrap_or("Push handshake refused"),
        )
    }

    /// Access the shared hub for a configured `/api/push` socket.
    pub fn push_hub(&self) -> Option<Arc<crate::push::hub::PushHub>> {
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
        let request_id = resolve_request_id(request.headers(), request.uri().query());
        let request_method = request.method().clone();
        let request_path = request.uri().path().to_owned();
        let cors_match =
            cors::resolve_cors_match(self.cors_policy.as_ref(), &request_path, request.headers());
        let error_log = self.request_error_log.as_deref();
        let finalize_base = |resp: Response<BoxBody>| {
            finalize_response(
                resp,
                None,
                None,
                &request_id,
                &request_method,
                &request_path,
                error_log,
            )
        };
        if let Some(push) = &self.push {
            if PushFrontDoor::accepts(&request) {
                let resp = self
                    .handle_push(push, request, peer, request_id.clone())
                    .await;
                return Ok(finalize_response(
                    resp,
                    None,
                    cors_match.as_ref(),
                    &request_id,
                    &request_method,
                    &request_path,
                    error_log,
                ));
            }
        }
        if routes::workspace_terminal_ws::accepts(&request) {
            let resp = if let Some(auth) = &self.auth {
                routes::workspace_terminal_ws::handle_upgrade(
                    request,
                    peer,
                    Arc::clone(auth),
                    self.native_routes.clone(),
                )
                .await
            } else {
                text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Workspace terminal authentication unavailable",
                )
            };
            return Ok(finalize_response(
                resp,
                None,
                cors_match.as_ref(),
                &request_id,
                &request_method,
                &request_path,
                error_log,
            ));
        }
        if routes::browser::ws::accepts(&request) {
            let resp = if let Some(auth) = &self.auth {
                let bridge = self
                    .native_routes
                    .as_ref()
                    .and_then(|routes| routes.browser_bridge.clone());
                routes::browser::ws::handle_upgrade(request, Arc::clone(auth), bridge).await
            } else {
                text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Browser bridge authentication unavailable",
                )
            };
            return Ok(finalize_response(
                resp,
                None,
                cors_match.as_ref(),
                &request_id,
                &request_method,
                &request_path,
                error_log,
            ));
        }
        if routes::devices::ws::accepts(&request) {
            let resp = if let Some(auth) = &self.auth {
                routes::devices::ws::handle_upgrade(
                    request,
                    Arc::clone(auth),
                    self.native_routes.clone(),
                )
                .await
            } else {
                text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Desktop bridge authentication unavailable",
                )
            };
            return Ok(finalize_response(
                resp,
                None,
                cors_match.as_ref(),
                &request_id,
                &request_method,
                &request_path,
                error_log,
            ));
        }
        if let Some(resp) = cors::preflight_response(
            self.cors_policy.as_ref(),
            request.method(),
            request.uri().path(),
            request.headers(),
        ) {
            return Ok(finalize_base(resp));
        }
        let finalize = |resp: Response<BoxBody>, rl: Option<&rate_limit::RateLimitHeaders>| {
            finalize_response(
                resp,
                rl,
                cors_match.as_ref(),
                &request_id,
                &request_method,
                &request_path,
                error_log,
            )
        };
        if let Some(resp) = routes::pages::retired_api_major_response(
            request.method(),
            request.uri().path(),
            &request_id,
        ) {
            return Ok(finalize(resp, None));
        }
        let mut principal: Option<AuthContext> = None;
        let mut rate_headers: Option<rate_limit::RateLimitHeaders> = None;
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
                || path == "/mcp"
                || path.starts_with("/mcp/")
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
                let tunneled = auth.request_is_tunneled(request.headers(), &host);
                let auth_mode = auth.mode();
                let login_token = if is_private_index && loopback && !tunneled {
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
                            if login_token.is_none() {
                                if let Some(response) = routes::pages::browser_login_redirect(
                                    request.method(),
                                    request.headers(),
                                ) {
                                    return Ok(finalize(response, None));
                                }
                            }
                            return Ok(finalize(
                                routes::pages::private_index_unauthorized_response(
                                    request.method(),
                                    login_token.as_deref(),
                                    auth_mode,
                                    loopback,
                                ),
                                None,
                            ));
                        }
                        if is_private_index && matches!(request.method(), &Method::GET) {
                            if let Some(token) = routes::query_param(request.uri().query(), "token")
                            {
                                if !token.is_empty() {
                                    return Ok(finalize(
                                        session_cookie_redirect(request.uri(), &token),
                                        None,
                                    ));
                                }
                            }
                        }
                        if let Some(ref ctx) = context {
                            match self.rate_limiter.check_and_consume(ctx) {
                                rate_limit::RateLimitDecision::Allowed(h) => {
                                    rate_headers = Some(h);
                                }
                                rate_limit::RateLimitDecision::Exceeded { headers, reason } => {
                                    let resp = rate_limit::rate_limit_exceeded_response(
                                        path,
                                        &reason,
                                        &headers,
                                        &request_id,
                                    );
                                    return Ok(finalize(resp, None));
                                }
                            }
                        }
                        principal = context
                    }
                    GateDecision::Unauthorized | GateDecision::NotFound if is_private_index => {
                        if login_token.is_none() {
                            if let Some(response) = routes::pages::browser_login_redirect(
                                request.method(),
                                request.headers(),
                            ) {
                                return Ok(finalize(response, None));
                            }
                        }
                        return Ok(finalize(
                            routes::pages::private_index_unauthorized_response(
                                request.method(),
                                login_token.as_deref(),
                                auth_mode,
                                loopback,
                            ),
                            None,
                        ));
                    }
                    decision => {
                        return Ok(finalize(gate_response(decision, path, &request_id), None));
                    }
                }
            }
        }
        if let Some(gate) = &self.request_gate {
            if let Some(refusal) = gate.refuse(request.method(), request.uri().path()) {
                return Ok(finalize(
                    self.refusal_response(
                        request.method(),
                        request.uri().path(),
                        refusal,
                        &request_id,
                    ),
                    rate_headers.as_ref(),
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
                    return Ok(finalize(response, rate_headers.as_ref()));
                }
                if path == "/api/v4/conversations/watch-events" {
                    sse.ensure_watch_started();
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
                    return Ok(finalize(response, rate_headers.as_ref()));
                }
            }
        }
        if let Some(routes) = &self.native_routes {
            #[cfg(unix)]
            if let Some(id) = request
                .uri()
                .path()
                .strip_prefix(tofu_resource_fabric::native_workspace::STREAM_PREFIX)
                .map(str::to_owned)
            {
                let response =
                    routes::desktop_workspace::stream(routes, request, &id, principal.as_ref())
                        .await;
                return Ok(finalize(response, rate_headers.as_ref()));
            }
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
                return Ok(finalize(response, rate_headers.as_ref()));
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
                    return Ok(finalize(response, rate_headers.as_ref()));
                }
            } else if routes.claims_mutation(request.method(), request.uri().path()) {
                let (parts, incoming) = request.into_parts();
                let path = parts.uri.path().to_owned();
                let query = parts.uri.query().map(str::to_owned);
                let max_body = routes.max_mutation_body_bytes(&parts.method, &path);
                let body_bytes = match collect_bounded_body(incoming, max_body).await {
                    Ok(bytes) => bytes,
                    Err(BodyReadError::TooLarge) => {
                        return Ok(finalize(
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
                            rate_headers.as_ref(),
                        ));
                    }
                    Err(BodyReadError::Transport) => {
                        return Ok(finalize(
                            v4_problem_response(
                                StatusCode::BAD_REQUEST,
                                "bad_request",
                                "Bad request",
                                "Failed to read request body",
                                &path,
                                &request_id,
                            ),
                            rate_headers.as_ref(),
                        ));
                    }
                };
                if let Some(response) = routes
                    .handle_with_peer_at(
                        &parts.method,
                        &path,
                        query.as_deref(),
                        &parts.headers,
                        body_bytes,
                        Some(peer.ip()),
                        principal.as_ref(),
                        &request_id,
                        request_started_at_ms,
                    )
                    .await
                {
                    return Ok(finalize(response, rate_headers.as_ref()));
                }
                return Ok(finalize(
                    not_found_response(&parts.method, &path, &request_id),
                    rate_headers.as_ref(),
                ));
            }
        }
        if matches!(request.method(), &Method::GET | &Method::HEAD) {
            let method = request.method();
            let headers = request.headers();
            let path = request.uri().path();
            let query = request.uri().query();
            match path {
                "/healthz" => return Ok(finalize_base(self.health(method))),
                "/" | "/index.html" => {
                    if let Some(response) = self.serve_index_file(method, headers).await {
                        return Ok(finalize_base(response));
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
                                cache_control: "no-store",
                                is_font: false,
                                advertise_accept_ranges: false,
                                cache_representation: true,
                            },
                        )
                        .await
                    {
                        return Ok(finalize_base(response));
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
                                cache_representation: true,
                            },
                        )
                        .await
                    {
                        return Ok(finalize_base(response));
                    }
                }
                "/favicon.ico" | "/favicon.svg" => {
                    return Ok(finalize_base(self.favicon(method, headers, path).await));
                }
                "/apple-touch-icon.png" | "/apple-touch-icon-precomposed.png" => {
                    return Ok(finalize_base(self.apple_touch_icon(method, headers).await));
                }
                "/sw.js" => {
                    return Ok(finalize_base(
                        self.root_static_file(
                            method,
                            headers,
                            "sw.js",
                            HeaderValue::from_static("text/javascript; charset=utf-8"),
                            "no-cache",
                        )
                        .await,
                    ));
                }
                "/manifest.json" => {
                    return Ok(finalize_base(
                        self.root_static_file(
                            method,
                            headers,
                            "manifest.json",
                            HeaderValue::from_static("application/json"),
                            "public, max-age=86400",
                        )
                        .await,
                    ));
                }
                "/robots.txt" => {
                    return Ok(finalize_base(
                        self.root_static_file(
                            method,
                            headers,
                            "robots.txt",
                            HeaderValue::from_static("text/plain; charset=utf-8"),
                            "public, max-age=86400",
                        )
                        .await,
                    ));
                }
                _ if path.starts_with("/static/") => {
                    return Ok(finalize_base(
                        self.static_file(method, headers, path, query).await,
                    ));
                }
                _ => {}
            }
        }
        let req_method = request.method().clone();
        let req_path = request.uri().path().to_owned();
        Ok(finalize_base(not_found_response(
            &req_method,
            &req_path,
            &request_id,
        )))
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
        let index_file = self.index_file.clone();
        let sample = spawn_blocking(move || {
            read_regular_nofollow_bounded(&index_file, MAX_NATIVE_JSON_BODY_BYTES)
        })
        .await
        .ok()?
        .ok()?;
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
                cache_representation: true,
            },
        )
        .await
    }

    async fn favicon(&self, method: &Method, headers: &HeaderMap, path: &str) -> Response<BoxBody> {
        let asset = favicon_asset(path);
        for relative in asset.candidates {
            let file = self.static_root.join(relative);
            if let Some(response) = self
                .serve_optional_file(
                    method,
                    headers,
                    &file,
                    StaticOptions {
                        content_type: Some(HeaderValue::from_static(asset.content_type)),
                        cache_control: "public, max-age=86400",
                        is_font: false,
                        advertise_accept_ranges: false,
                        cache_representation: true,
                    },
                )
                .await
            {
                return response;
            }
        }
        static_http::serve_bytes(
            method,
            headers,
            Bytes::from_static(asset.embedded),
            StaticOptions {
                content_type: Some(HeaderValue::from_static(asset.content_type)),
                cache_control: "public, max-age=86400",
                is_font: false,
                advertise_accept_ranges: false,
                cache_representation: true,
            },
        )
    }

    async fn apple_touch_icon(&self, method: &Method, headers: &HeaderMap) -> Response<BoxBody> {
        let file = self.static_root.join("icons").join("pwa-192.png");
        if let Some(response) = self
            .serve_optional_file(
                method,
                headers,
                &file,
                StaticOptions {
                    content_type: Some(HeaderValue::from_static("image/png")),
                    cache_control: "public, max-age=86400",
                    is_font: false,
                    advertise_accept_ranges: false,
                    cache_representation: true,
                },
            )
            .await
        {
            return response;
        }
        static_http::serve_bytes(
            method,
            headers,
            Bytes::from_static(EMBEDDED_FAVICON_SVG.as_bytes()),
            StaticOptions {
                content_type: Some(HeaderValue::from_static("image/svg+xml; charset=utf-8")),
                cache_control: "public, max-age=86400",
                is_font: false,
                advertise_accept_ranges: false,
                cache_representation: true,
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
                cache_representation: true,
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
                cache_representation: true,
            },
        )
        .await
    }
}

/// Connection lifecycle timeouts enforced by [`serve_with_timeouts`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServeTimeouts {
    /// Maximum wait for the first byte on an accepted TCP connection before
    /// closing it (guards `auto::Builder`'s `ReadVersion` phase from stalling
    /// indefinitely on zero-byte connections).
    pub first_byte: Duration,
    /// Maximum wait for HTTP/1 request headers and idle keep-alive periods
    /// between requests on a connection.
    pub header_and_idle: Duration,
    /// Maximum time to wait for active connections to drain after shutdown is
    /// signaled.
    pub shutdown_drain: Duration,
}

impl Default for ServeTimeouts {
    fn default() -> Self {
        Self {
            first_byte: Duration::from_secs(30),
            header_and_idle: Duration::from_secs(60),
            shutdown_drain: Duration::from_secs(5),
        }
    }
}

/// Serve one bound listener until `shutdown` resolves.
pub async fn serve(
    listener: TcpListener,
    host: Arc<FrontHost>,
    shutdown: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), BoxError> {
    serve_with_timeouts(listener, host, shutdown, ServeTimeouts::default()).await
}

/// Serve one bound listener until `shutdown` resolves, enforcing explicit
/// connection lifecycle timeouts and graceful shutdown draining.
pub async fn serve_with_timeouts(
    listener: TcpListener,
    host: Arc<FrontHost>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    timeouts: ServeTimeouts,
) -> Result<(), BoxError> {
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    if let Some(routes) = &host.native_routes {
        if let Some(hub) = host.push_hub() {
            routes.ensure_webhook_dispatcher_with(&hub);
        } else {
            routes.ensure_webhook_dispatcher();
        }
    }
    crate::spawn_blocking(crate::routes::non_v4::warm_executable_digest);
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(timeouts.header_and_idle);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(20));
    let builder = Arc::new(builder);
    let graceful = GracefulShutdown::new();
    let (shutdown_watch_tx, shutdown_watch_rx) = tokio::sync::watch::channel(false);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => {
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                        }
                    }
                };

                let _ = stream.set_nodelay(true);
                let ka = socket2::TcpKeepalive::new()
                    .with_time(Duration::from_secs(60))
                    .with_interval(Duration::from_secs(15));
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let ka = ka.with_retries(4);
                let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&ka);

                let host = Arc::clone(&host);
                let builder = Arc::clone(&builder);
                let watcher = graceful.watcher();
                let mut stop_rx = shutdown_watch_rx.clone();

                crate::spawn_task(async move {
                    let mut first = [0u8; 1];
                    let ready = tokio::select! {
                        biased;
                        _ = stop_rx.changed() => false,
                        peeked = tokio::time::timeout(timeouts.first_byte, stream.peek(&mut first)) => {
                            matches!(peeked, Ok(Ok(n)) if n > 0)
                        }
                    };
                    if !ready {
                        return;
                    }
                    let service = service_fn(move |request| {
                        let host = Arc::clone(&host);
                        async move { host.handle(request, peer).await }
                    });
                    let conn = builder
                        .serve_connection_with_upgrades(TokioIo::new(stream), service)
                        .into_owned();
                    let _ = watcher.watch(conn).await;
                });
            }
        }
    }

    drop(listener);
    let _ = shutdown_watch_tx.send(true);
    if let Some(push) = &host.push {
        push.shutdown();
    }
    if let Some(sse) = &host.conversation_sse {
        // End every open conversation stream now, with its typed
        // `stream.closed` frame, so the graceful drain below is not held
        // open for its full timeout by page-lifetime SSE subscribers.
        sse.broker().close_all("server_shutdown");
    }
    if let Some(routes) = &host.native_routes {
        // End open task-event and supervision watch SSE streams promptly so
        // graceful shutdown completes in milliseconds instead of waiting for
        // `timeouts.shutdown_drain`.
        routes.begin_shutdown();
    }
    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(timeouts.shutdown_drain) => {}
    }
    Ok(())
}

fn rid_is_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Mirror `packages/tofu-core-utils/src`: accept a safe client `X-Request-ID`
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

fn finalize_response(
    resp: Response<BoxBody>,
    rl: Option<&rate_limit::RateLimitHeaders>,
    cors_match: Option<&cors::CorsMatch>,
    request_id: &str,
    method: &Method,
    path: &str,
    error_log: Option<&dyn RequestErrorLog>,
) -> Response<BoxBody> {
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        return resp;
    }
    let resp = rate_limit::apply_rate_limit_headers(resp, rl);
    let resp = cors::apply_cors_headers(resp, cors_match);
    let mut resp = with_request_id(resp, request_id);
    resp.headers_mut()
        .entry(X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    if resp.status().as_u16() >= 400 {
        if let Some(log) = error_log {
            let meta = resp.extensions_mut().remove::<ResponseErrorMeta>();
            log.record(request_error_record(
                resp.status(),
                request_id,
                method,
                path,
                meta,
            ));
        }
    }
    resp
}

fn status_error_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "permission_denied",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
        StatusCode::UPGRADE_REQUIRED => "upgrade_required",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        _ => "http_error",
    }
}

/// Build one server-side record for an HTTP error response. The real cause in
/// [`ResponseErrorMeta`] wins over the status fallback; secrets are redacted
/// through the shared browser-evidence rule and the message stays bounded.
fn request_error_record(
    status: StatusCode,
    request_id: &str,
    method: &Method,
    path: &str,
    meta: Option<ResponseErrorMeta>,
) -> RequestErrorRecord {
    let fallback_code = status_error_code(status);
    let fallback_kind = if status.is_client_error() {
        "client"
    } else {
        "server"
    };
    let fallback_message = status.canonical_reason().unwrap_or("HTTP error");
    let (error_code, error_kind, raw_message) = match meta {
        Some(meta) => (
            if meta.code.is_empty() {
                fallback_code.to_owned()
            } else {
                meta.code
            },
            if meta.kind.is_empty() {
                fallback_kind.to_owned()
            } else {
                meta.kind
            },
            if meta.message.is_empty() {
                fallback_message.to_owned()
            } else {
                meta.message
            },
        ),
        None => (
            fallback_code.to_owned(),
            fallback_kind.to_owned(),
            fallback_message.to_owned(),
        ),
    };
    let error_message = tofu_bytes_util::truncate_chars(
        &tofu_browser::network_evidence::redact_text(&raw_message),
        REQUEST_ERROR_MESSAGE_MAX_CHARS,
    );
    let route = crate::authz::operation_for(method.as_str(), path)
        .map(|operation| operation.rule.to_owned())
        .unwrap_or_else(|| path.to_owned());
    RequestErrorRecord {
        request_id: request_id.to_owned(),
        method: method.as_str().to_owned(),
        route,
        status: status.as_u16(),
        error_code,
        error_kind,
        error_message,
        dropped_since_last: 0,
    }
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
    // Emit exact `packages/tofu-front-rs/host/src/routes/envelopes.rs` field order so differential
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
    response.extensions_mut().insert(ResponseErrorMeta {
        code: code.to_owned(),
        kind: "http".to_owned(),
        message: detail.to_owned(),
    });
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
            GateDecision::MethodNotAllowed => {
                let mut response = v4_problem_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method_not_allowed",
                    "Method not allowed",
                    "This API v4 resource does not support the requested method.",
                    path,
                    request_id,
                );
                let allowed = crate::authz::allowed_methods_for_path(path);
                if !allowed.is_empty() {
                    if let Ok(value) = HeaderValue::from_str(&allowed.join(", ")) {
                        response.headers_mut().insert(http::header::ALLOW, value);
                    }
                }
                response
            }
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
            GateDecision::Allow(_) => v4_problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Authorization gate returned Allow to error responder.",
                path,
                request_id,
            ),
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
/// retyped as JS/CSS (mirrors commit `f4fe7c6f` and `compat_middleware`).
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

/// Match `packages/tofu-core-utils/src`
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
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full_body(Bytes::from(bytes)));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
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

fn not_found_response(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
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
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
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

pub use tofu_contracts::integration_execution::JOB_KIND as PROJECT_INTEGRATION_JOB_KIND;
pub use tofu_contracts::research_ideate::JOB_KIND as RESEARCH_IDEATE_JOB_KIND;
/// The Research review job kind advertised by the resident execution owner.
pub use tofu_contracts::research_review_dispatch::JOB_KIND as RESEARCH_REVIEW_JOB_KIND;
pub use tofu_contracts::research_survey_map::JOB_KIND as RESEARCH_SURVEY_MAP_JOB_KIND;
pub use tofu_contracts::research_survey_map::MAP_BATCH_JOB as RESEARCH_SURVEY_MAP_BATCH_JOB_KIND;
pub use tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB as RESEARCH_SURVEY_MULTI_SYNTHESIS_JOB_KIND;
pub use tofu_contracts::research_survey_map::REDUCE_GROUP_JOB as RESEARCH_SURVEY_REDUCE_GROUP_JOB_KIND;
pub use tofu_contracts::research_survey_map::REDUCE_JOB as RESEARCH_SURVEY_REDUCE_JOB_KIND;
pub use tofu_contracts::research_survey_map::SYNTHESIS_JOB as RESEARCH_SURVEY_SYNTHESIS_JOB_KIND;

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
    fn session_cookie_redirect_bad_request_sets_no_store() {
        let uri: Uri = "/?token=bad".parse().unwrap();
        let resp = session_cookie_redirect(&uri, "bad\r\nSet-Cookie: evil=1");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            resp.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert!(resp.headers().get(SET_COOKIE).is_none());
        assert!(resp.headers().get(LOCATION).is_none());
    }

    #[test]
    fn process_boot_id_is_shared_by_conversation_sse_and_health() {
        let canonical = process_boot_id();
        assert_eq!(canonical.len(), 32);
        assert_eq!(
            crate::conversation_sse::ConversationSseConfig::default().server_boot_id,
            canonical
        );
    }

    #[test]
    fn build_id_provider_reads_main_bundle_basename_from_vite_manifest() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu-build-id-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let vite_dir = tmp.join("vite");
        std::fs::create_dir_all(&vite_dir).unwrap();
        std::fs::write(
            vite_dir.join("manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/main-AbCd1234.js"}}"#,
        )
        .unwrap();
        let provider = build_id_provider_for_static_root(tmp.clone());
        assert_eq!(provider().as_deref(), Some("main-AbCd1234.js"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn text_response_sets_no_store_and_nosniff() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let resp = text_response(status, "denied");
            assert_eq!(resp.status(), status);
            assert_eq!(
                resp.headers().get(CONTENT_TYPE),
                Some(&HeaderValue::from_static("text/plain; charset=utf-8"))
            );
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
    }

    #[test]
    fn json_response_sets_no_store_and_nosniff() {
        for status in [StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE] {
            let resp = json_response(status, serde_json::json!({"ok": false}));
            assert_eq!(resp.status(), status);
            assert_eq!(
                resp.headers().get(CONTENT_TYPE),
                Some(&HeaderValue::from_static("application/json; charset=utf-8"))
            );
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
    }

    #[test]
    fn finalize_response_defaults_nosniff_preserves_existing_and_skips_101() {
        let ok = finalize_response(
            Response::new(full_body(Bytes::new())),
            None,
            None,
            "req-1",
            &Method::GET,
            "/healthz",
            None,
        );
        assert_eq!(
            ok.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert_eq!(
            ok.headers().get(&X_REQUEST_ID),
            Some(&HeaderValue::from_static("req-1"))
        );
        assert_eq!(ok.headers().get(CACHE_CONTROL), None);

        let mut custom = Response::new(full_body(Bytes::new()));
        custom
            .headers_mut()
            .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("custom"));
        let preserved =
            finalize_response(custom, None, None, "req-2", &Method::GET, "/healthz", None);
        assert_eq!(
            preserved.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("custom"))
        );

        let policy = cors::CorsPolicy::parse("https://example.com");
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("https://example.com"),
        );
        let cors_match = cors::resolve_cors_match(policy.as_ref(), "/api/push", &req_headers)
            .expect("published WebSocket route matches the allowed origin");
        let mut upgrade = Response::new(full_body(Bytes::new()));
        *upgrade.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        let upgraded = finalize_response(
            upgrade,
            None,
            Some(&cors_match),
            "req-101",
            &Method::GET,
            "/api/push",
            None,
        );
        assert_eq!(upgraded.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgraded.headers().get(X_CONTENT_TYPE_OPTIONS), None);
        assert!(upgraded.headers().is_empty());
    }

    #[derive(Default)]
    struct CapturingErrorLog {
        records: std::sync::Mutex<Vec<RequestErrorRecord>>,
    }

    impl CapturingErrorLog {
        fn take(&self) -> Vec<RequestErrorRecord> {
            std::mem::take(&mut *self.records.lock().unwrap())
        }
    }

    impl RequestErrorLog for CapturingErrorLog {
        fn record(&self, record: RequestErrorRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    fn finalize_for_test(
        log: &CapturingErrorLog,
        method: &Method,
        path: &str,
        resp: Response<BoxBody>,
    ) -> (Response<BoxBody>, Vec<RequestErrorRecord>) {
        let resp = finalize_response(resp, None, None, "rid-test", method, path, Some(log));
        let records = log.take();
        (resp, records)
    }

    #[test]
    fn finalize_response_emits_one_correlated_record_per_error_status() {
        let log = CapturingErrorLog::default();
        let method = Method::GET;
        let path = "/api/v4/conversations/conv-1/tail";
        let expected_route = "/api/v4/conversations/<conv_id>/tail";

        // 401
        let resp = gate_response(GateDecision::Unauthorized, path, "rid-test");
        let (resp, records) = finalize_for_test(&log, &method, path, resp);
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(records.len(), 1, "401 must emit exactly one record");
        assert_eq!(records[0].status, 401);
        assert_eq!(records[0].request_id, "rid-test");
        assert_eq!(
            resp.headers().get(&X_REQUEST_ID).unwrap().to_str().unwrap(),
            records[0].request_id
        );
        assert_eq!(records[0].method, "GET");
        assert_eq!(records[0].route, expected_route);
        assert_eq!(records[0].error_code, "permission");
        assert!(!records[0].error_message.is_empty());

        // 404
        let resp = not_found_response(&method, path, "rid-test");
        let (resp, records) = finalize_for_test(&log, &method, path, resp);
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(records.len(), 1, "404 must emit exactly one record");
        assert_eq!(records[0].status, 404);
        assert_eq!(records[0].route, expected_route);
        assert_eq!(records[0].error_code, "not_found");
        assert!(!records[0].error_message.is_empty());

        // 500 with a real cause that must not appear in the public body.
        let resp = crate::routes::attach_error_cause(
            crate::routes::v4_internal_error(&method, "Internal server error", path, "rid-test"),
            None,
            "io",
            "disk full while writing /secret/path",
        );
        let (resp, records) = finalize_for_test(&log, &method, path, resp);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(records.len(), 1, "500 must emit exactly one record");
        assert_eq!(records[0].status, 500);
        assert_eq!(records[0].error_code, "internal_error");
        assert_eq!(records[0].error_kind, "io");
        assert_eq!(
            records[0].error_message,
            "disk full while writing /secret/path"
        );
        assert_eq!(records[0].route, expected_route);

        // 200 must not emit a record.
        let ok = finalize_for_test(&log, &method, path, Response::new(full_body(Bytes::new())));
        assert_eq!(ok.0.status(), StatusCode::OK);
        assert!(ok.1.is_empty(), "200 must not emit a record");
    }

    #[test]
    fn finalize_response_keeps_static_storage_cause_and_redacts_secrets() {
        let log = CapturingErrorLog::default();
        let method = Method::GET;
        let path = "/api/v4/conversations/conv-1/tail";
        let error = crate::routes::RouteStorageError::new(
            "database_unavailable",
            "storage host disconnected Authorization: Bearer supersecret123",
            true,
            None,
            Some("conversation.tail".to_owned()),
        );
        let resp = crate::routes::v4_storage_problem(&method, &error, path, "rid-test", false);
        let (resp, records) = finalize_for_test(&log, &method, path, resp);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.error_code, "storage_unavailable");
        assert_eq!(record.error_kind, "storage");
        assert!(record.error_message.contains("database_unavailable"));
        assert!(record.error_message.contains("storage host disconnected"));
        assert!(
            !record.error_message.contains("supersecret123"),
            "secret leaked into record: {}",
            record.error_message
        );
        assert!(record.error_message.contains("[redacted]"));
    }

    #[tokio::test]
    async fn lib_manifest_and_index_reads_reject_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();

        // Valid manifest works; oversized manifest returns None.
        let valid_root = tmp.path().join("valid");
        std::fs::create_dir_all(valid_root.join("vite")).unwrap();
        let valid_manifest = valid_root.join("vite/manifest.json");
        std::fs::write(
            &valid_manifest,
            r#"{"frontend/src/main.ts":{"file":"assets/main-Good1234.js"}}"#,
        )
        .unwrap();
        let provider = build_id_provider_for_static_root(valid_root);
        assert_eq!(provider().as_deref(), Some("main-Good1234.js"));

        let big_root = tmp.path().join("big");
        std::fs::create_dir_all(big_root.join("vite")).unwrap();
        let prefix = r#"{"pad":""#;
        let suffix = r#"","frontend/src/main.ts":{"file":"assets/main-Huge1234.js"}}"#;
        let pad = "a".repeat(MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(
            big_root.join("vite/manifest.json"),
            format!("{prefix}{pad}{suffix}"),
        )
        .unwrap();
        assert_eq!(build_id_provider_for_static_root(big_root)(), None);

        #[cfg(unix)]
        {
            let link_root = tmp.path().join("link");
            std::fs::create_dir_all(link_root.join("vite")).unwrap();
            std::os::unix::fs::symlink(&valid_manifest, link_root.join("vite/manifest.json"))
                .unwrap();
            assert_eq!(build_id_provider_for_static_root(link_root)(), None);

            let fifo_root = tmp.path().join("fifo");
            std::fs::create_dir_all(fifo_root.join("vite")).unwrap();
            let fifo = fifo_root.join("vite/manifest.json");
            crate::test_fs_helpers::make_fifo(&fifo);
            let got = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "build_id_provider_for_static_root",
                move || build_id_provider_for_static_root(fifo_root)(),
            );
            assert_eq!(got, None);
        }

        // serve_index_file: pre-rendered small index returns 200; oversized, symlink, and FIFO return None.
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let ok_index = tmp.path().join("ok.html");
        std::fs::write(&ok_index, "<!doctype html><p>static</p>").unwrap();
        let host_ok = FrontHost::new(Config {
            listen: addr,
            static_root: tmp.path().to_path_buf(),
            index_file: ok_index.clone(),
        })
        .unwrap();
        let resp = host_ok
            .serve_index_file(&Method::GET, &HeaderMap::new())
            .await
            .expect("small pre-rendered index served");
        assert_eq!(resp.status(), StatusCode::OK);

        let big_index = tmp.path().join("big.html");
        let mut big_html = "<!doctype html>".to_owned();
        big_html.push_str(&" ".repeat(MAX_NATIVE_JSON_BODY_BYTES + 1 - big_html.len()));
        std::fs::write(&big_index, big_html).unwrap();
        let host_big = FrontHost::new(Config {
            listen: addr,
            static_root: tmp.path().to_path_buf(),
            index_file: big_index,
        })
        .unwrap();
        assert!(host_big
            .serve_index_file(&Method::GET, &HeaderMap::new())
            .await
            .is_none());

        #[cfg(unix)]
        {
            let link_index = tmp.path().join("link.html");
            std::os::unix::fs::symlink(&ok_index, &link_index).unwrap();
            let host_link = FrontHost::new(Config {
                listen: addr,
                static_root: tmp.path().to_path_buf(),
                index_file: link_index,
            })
            .unwrap();
            assert!(host_link
                .serve_index_file(&Method::GET, &HeaderMap::new())
                .await
                .is_none());

            let fifo_index = tmp.path().join("fifo.html");
            crate::test_fs_helpers::make_fifo(&fifo_index);
            let host_fifo = FrontHost::new(Config {
                listen: addr,
                static_root: tmp.path().to_path_buf(),
                index_file: fifo_index.clone(),
            })
            .unwrap();
            let res = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_index,
                false,
                "FrontHost::serve_index_file",
                host_fifo.serve_index_file(&Method::GET, &HeaderMap::new()),
            )
            .await;
            assert!(res.is_none());
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod test_fs_helpers {
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    pub(crate) fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    pub(crate) fn unblock_fifo(fifo: &Path, unblock_writer: bool) {
        let flag = if unblock_writer {
            rustix::fs::OFlags::RDONLY
        } else {
            rustix::fs::OFlags::WRONLY
        };
        let _ = rustix::fs::open(
            fifo,
            flag | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
    }

    pub(crate) fn run_sync_no_fifo_block<T, F>(
        fifo: &Path,
        unblock_writer: bool,
        label: &str,
        f: F,
    ) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                unblock_fifo(fifo, unblock_writer);
                let _ = rx.recv_timeout(Duration::from_secs(2));
                panic!("{label} blocked on FIFO");
            }
        }
    }

    pub(crate) async fn run_async_no_fifo_block<T, F>(
        fifo: &Path,
        unblock_writer: bool,
        label: &str,
        fut: F,
    ) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                unblock_fifo(fifo, unblock_writer);
                panic!("{label} blocked on FIFO");
            }
        }
    }
}
