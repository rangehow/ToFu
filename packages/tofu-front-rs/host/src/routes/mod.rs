//! Native Rust HTTP domain router for `tofu-front-host` (Phase 1 + Phase 5
//! Strangler Highway).
//!
//! Responsibility: mount native Rust API v4 domain handlers directly inside
//! [`FrontHost`](crate::FrontHost) AFTER [`AuthGate`](crate::storage_auth::AuthGate)
//! and BEFORE [`FrontHost::proxy`], backed by the shared
//! [`StorageV2Client`](tofu_storage_client::StorageV2Client). Every Phase 5
//! domain cutover registers its module in [`dispatcher`](dispatcher) without
//! touching the transport, auth, or proxy layers.
//!
//! Entry points: [`ApiStoragePort`], [`NativeRoutes`], [`RouteStorageError`].
//!
//! Invariants:
//! - Fail-closed tenant isolation: every owner-scoped route takes its explicit
//!   `owner_user_id` from the validated [`AuthContext`] and returns `401` if
//!   absent or non-positive; no route ever falls back to a default user id.
//! - Exact wire parity with Python: `{data, meta}` success envelopes,
//!   conditional `ETag`/`If-None-Match` (`304 Not Modified`), `Cache-Control`,
//!   RFC 7807 `application/problem+json` error envelopes on projected v4 routes,
//!   and native `tofu.conversation-sync/v3` JSON envelopes on conversation-sync
//!   routes.
//! - Non-blocking async boundary: synchronous `StorageV2Client` RPCs run via
//!   `tokio::task::spawn_blocking`.

mod dispatcher;
mod envelopes;
mod liveness;
mod storage_port;
mod wire_helpers;

pub mod activity;
pub mod adapter;
pub mod agents;
pub mod artifacts;
pub mod attention;
pub mod audio;
pub mod auth_sources;
pub mod automations;
pub mod billing;
pub mod bootstrap;
pub mod browser;
pub mod capabilities;
pub mod channels;
pub mod client_support;
pub mod colab;
pub mod compat_llm;
pub mod config_surface;
pub mod conversations;
pub mod conversations_ext;
pub mod credentials;
pub mod daily_report;
pub mod database_panel;
pub(crate) mod deflate;
#[cfg(unix)]
pub(crate) mod desktop_workspace;
pub mod devices;
pub mod dispatch;
pub mod execution;
pub(crate) mod fernet;
pub mod folders;
pub mod gdrive;
pub(crate) mod http_client;
pub mod knowledge;
mod knowledge_batch_upload;
mod knowledge_reindex;
mod knowledge_source;
pub mod licensing;
mod lifecycle_restart;
pub mod llm_live;
pub mod local_serve;
pub mod logs;
pub mod mcp;
pub mod mcp_media_ext;
pub mod mcp_server;
pub mod media;
mod media_document_upload;
pub mod media_generations;
pub mod memory;
pub mod meta;
pub mod mobile;
pub mod model_catalog_sync;
pub mod model_intelligence;
pub mod model_routing;
pub mod motion;
pub(crate) mod multipart;
pub mod myday;
pub mod non_v4;
pub mod oauth;
pub mod oauth_accounts;
mod oauth_codex_store;
mod oauth_device;
pub mod oauth_ext;
mod oauth_flow;
pub(crate) mod oauth_live_quota;
pub mod oauth_local_tokens;
pub mod oauth_reachability;
pub mod orchestrations;
pub mod orchestrations_ext;
pub(crate) mod owner_auth;
pub mod pages;
pub mod paper;
pub mod paper_builds_ext;
pub mod paper_pipeline;
pub mod plan_quota_network;
pub mod pricing;
pub mod project_workspace;
pub mod projects;
pub mod proof;
pub mod providers;
pub mod providers_ext;
pub(crate) mod public_pages;
pub mod quiescence;
pub mod remote_access;
pub mod research;
pub mod research_ext;
pub mod resource_endpoint_probe;
pub mod resource_oci_runtime;
pub mod resources_hub;
mod response_surfaces;
mod review_fact_bindings;
pub mod router;
pub(crate) mod rsa2;
pub mod scheduler;
pub mod server_config;
pub mod site_packs;
pub mod skills;
pub mod slides;
pub mod swarm;
pub mod tasks;
mod trading;
pub mod trading_asset_search;
mod trading_cash;
mod trading_holdings;
mod trading_holdings_clear;
mod trading_holdings_write;
mod trading_market_coverage;
mod trading_nav_history;
mod trading_price_snapshots;
pub mod trading_provider_history;
mod trading_reconcile;
mod trading_replay_jobs;
mod trading_replays;
mod trading_sim_archive;
mod trading_strategy_archive;
mod trading_transactions;
pub mod translate;
pub mod translate_agents_ext;
pub mod turn_review;
pub mod update;
pub(crate) mod update_release;
pub mod uploads;
pub mod usage;
pub mod user_context;
pub mod users;
pub mod video_upload;
pub mod webhooks;
pub mod workspace_checkpoints;
pub mod workspace_terminal_ws;
pub mod workspace_workbench;

pub use storage_port::{ApiStoragePort, RouteStorageError};
use storage_port::{RouteStore, StorageV2ApiPort};

pub(crate) use dispatcher::{DirectResponseFuture, DispatchFuture, RouteRequest};
#[cfg(test)]
pub(crate) use envelopes::attach_error_cause;
pub(crate) use envelopes::{
    encode_v4_envelope_and_utf8_sha256, encode_v4_envelope_bytes, if_none_match_matches,
    json_bytes_response, native_error_response, native_storage_error_response, optional_bool,
    optional_int, optional_list_str, optional_str, parse_json_body, parse_upstream_json_lossy,
    raw_json_response, raw_json_response_sorted_nl, raw_json_response_with_headers,
    redirect_see_other, require_owner_id, require_principal, require_str, sort_json_value,
    sorted_json_sha256_hex, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_envelope_json, v4_forbidden, v4_internal_error, v4_json_response,
    v4_json_response_with_headers, v4_native_runtime_unavailable, v4_not_found,
    v4_payload_too_large, v4_problem, v4_problem_with_code, v4_problem_with_extensions,
    v4_problem_with_headers, v4_service_unavailable, v4_status_problem, v4_storage_problem,
    v4_unauthorized,
};
pub(crate) use wire_helpers::{
    attachment_content_disposition, civil_from_unix_secs, guess_mime_type, header_has_token,
    http_idempotency_command_id, is_personal_deployment, is_split_execution, is_strict_int,
    local_iso_now, local_now, local_utc_offset_seconds, normalize_project_path, now_millis,
    now_seconds, parse_query_pairs, percent_decode_path, percent_decode_segment,
    percent_encode_component, project_channel_key, query_param, random_hex,
    resolve_realpath_lexical, serve_conditional_file, sha1_hex, sha256_hex, unix_secs_from_civil,
    update_json_file_atomic, CivilDateTime, JsonFileError, QueryParams,
};
pub(in crate::routes) use wire_helpers::{read_json_file_bounded, FileMutexLease};

use crate::auth::AuthContext;
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::conversation_sse::ConversationWakeBroker;
use crate::push::hub::PushHub;
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tofu_storage_client::StorageV2Client;

type ScopedTaskNotifierMap = HashMap<(i64, String), Vec<Weak<tokio::sync::Notify>>>;

fn scoped_task_notifiers() -> &'static Mutex<ScopedTaskNotifierMap> {
    static MAP: OnceLock<Mutex<ScopedTaskNotifierMap>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register an active task SSE notifier under its `(owner_id, conv_id)` scope
/// (using `conv_id = ""` for unscoped/non-conversation tasks).
pub(in crate::routes) fn register_scoped_task_notifier(
    owner_id: i64,
    conv_id: &str,
    notifier: &Arc<tokio::sync::Notify>,
) {
    let mut map = scoped_task_notifiers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let entries = map.entry((owner_id, conv_id.to_owned())).or_default();
    entries.retain(|weak| weak.strong_count() > 0);
    if !entries
        .iter()
        .any(|weak| weak.as_ptr() == Arc::as_ptr(notifier))
    {
        entries.push(Arc::downgrade(notifier));
    }
}

/// Remove dead entries for `(owner_id, conv_id)` when a task stream closes.
pub(in crate::routes) fn prune_scoped_task_notifier(owner_id: i64, conv_id: &str) {
    let mut map = scoped_task_notifiers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let key = (owner_id, conv_id.to_owned());
    let remove_key = match map.get_mut(&key) {
        Some(entries) => {
            entries.retain(|weak| weak.strong_count() > 0);
            entries.is_empty()
        }
        None => false,
    };
    if remove_key {
        map.remove(&key);
    }
}

/// Wake only task streams whose `(owner_id, conv_id)` matches the committed
/// scopes (plus any unscoped `(owner_id, "")` streams for those owners).
/// Global invalidations (`None`) broadcast to all active task streams.
pub(crate) fn wake_task_streams_for_scopes(scopes: Option<&[(i64, String)]>) {
    let Some(scopes) = scopes else {
        tasks::wake_all_task_streams();
        return;
    };
    if scopes.is_empty() {
        return;
    }
    let to_wake: Vec<Arc<tokio::sync::Notify>> = {
        let mut map = scoped_task_notifiers()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut matched: Vec<Arc<tokio::sync::Notify>> = Vec::new();
        let mut seen_ptrs: HashSet<*const tokio::sync::Notify> = HashSet::new();
        let mut owners: HashSet<i64> = HashSet::new();
        let mut collect = |map: &mut ScopedTaskNotifierMap, key: &(i64, String)| {
            let remove_key = match map.get_mut(key) {
                Some(entries) => {
                    entries.retain(|weak| {
                        if let Some(strong) = weak.upgrade() {
                            if seen_ptrs.insert(Arc::as_ptr(&strong)) {
                                matched.push(strong);
                            }
                            true
                        } else {
                            false
                        }
                    });
                    entries.is_empty()
                }
                None => false,
            };
            if remove_key {
                map.remove(key);
            }
        };
        for scope in scopes {
            owners.insert(scope.0);
            collect(&mut map, scope);
        }
        for owner in owners {
            let unscoped = (owner, String::new());
            collect(&mut map, &unscoped);
        }
        matched
    };
    for notifier in to_wake {
        notifier.notify_waiters();
    }
}

/// Debug-only fence used by the contract-wiring gate. When enabled, the
/// dispatcher refuses any `/api/` path that is not in the generated operation
/// table, so a handler can no longer answer a path the contract never
/// published. Release builds compile this away and keep the production authz
/// gate as the registration authority.
#[cfg(debug_assertions)]
static REGISTRATION_GUARD: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
pub struct RegistrationGuard;

#[cfg(debug_assertions)]
impl Drop for RegistrationGuard {
    fn drop(&mut self) {
        REGISTRATION_GUARD.store(false, Ordering::SeqCst);
    }
}

/// Enable the debug registration fence for the current test scope.
#[cfg(debug_assertions)]
pub fn registration_guard() -> RegistrationGuard {
    REGISTRATION_GUARD.store(true, Ordering::SeqCst);
    RegistrationGuard
}

#[cfg(debug_assertions)]
fn registration_guard_enabled() -> bool {
    REGISTRATION_GUARD.load(Ordering::Relaxed)
}

/// Match against every published native operation, including WebSocket rules
/// that the HTTP-only authz matcher intentionally excludes.
#[cfg(debug_assertions)]
fn registered_native_route(method: &str, path: &str) -> bool {
    use tofu_api_contracts::generated_api_v1::{Transport, OPERATIONS};
    let method = if method.eq_ignore_ascii_case("HEAD") {
        "GET"
    } else {
        method
    };
    OPERATIONS.iter().any(|operation| {
        operation.method.eq_ignore_ascii_case(method)
            && (operation.rule == path || crate::authz::rule_matches(operation.rule, path))
            && matches!(operation.transport, Transport::Http | Transport::Websocket)
    })
}

const VERSION_FILE: &str = include_str!("../../../../../VERSION");

fn paper_build_instance() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    format!(
        "{}-{}-{}",
        std::process::id(),
        now_millis(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn storage_error_marks_unavailable(error: &RouteStorageError) -> bool {
    // A per-request deadline or admission-busy refusal proves the authority is
    // still answering; only transport/protocol availability failures fence it.
    matches!(
        error.code.as_str(),
        "database_unavailable" | "database_protocol_error"
    )
}

/// Native Rust HTTP domain router attached to [`FrontHost`](crate::FrontHost).
pub struct NativeRoutes {
    store: RouteStore,
    restart_supervisor_port: OnceLock<u16>,
    auth_mode_provider: Arc<dyn Fn() -> AuthModeState + Send + Sync>,
    server_build: String,
    data_dir_override: Option<PathBuf>,
    logs_dir_override: Option<PathBuf>,
    uploads_dir_override: Option<PathBuf>,
    project_root_override: Option<PathBuf>,
    last_desktop_poll_ms: AtomicU64,
    desktop_pairing_attempts: devices::pairing_redeem::Attempts,
    resource_presence: devices::ResourcePresence,
    #[cfg(unix)]
    pub(crate) workspace_bridge: Arc<desktop_workspace::WorkspaceBridge>,
    desktop_commands: Arc<devices::DesktopCommands>,
    trading_asset_search: Option<Arc<dyn trading_asset_search::TradingAssetSearchPort>>,
    trading_provider_history: Option<Arc<dyn trading_provider_history::TradingProviderHistoryPort>>,
    knowledge_enrichment_wake: Option<(i64, Arc<tokio::sync::Notify>)>,
    colab_transport: Option<Arc<dyn colab::ColabTransport>>,
    gdrive_transport: Option<Arc<dyn gdrive::GdriveTransport>>,
    cloud_drive_transport: Option<Arc<dyn resources_hub::CloudDriveTransport>>,
    remote_access_supervisor: Option<Arc<remote_access::RemoteAccessSupervisor>>,
    cloudflared_installer: Option<Arc<remote_access::CloudflaredInstaller>>,
    remote_access_installer: Option<Arc<remote_access::RemoteAccessInstaller>>,
    oauth_reachability: Option<Arc<dyn oauth_reachability::OAuthReachability>>,
    plan_quota_network: Option<Arc<dyn plan_quota_network::PlanQuotaNetwork>>,
    resource_endpoint_probe: Option<Arc<dyn resource_endpoint_probe::ResourceEndpointProbe>>,
    oauth_device: oauth_device::Flights,
    oauth_flows: oauth_flow::OAuthFlows,
    pub(crate) oauth_live_quota: oauth_live_quota::OAuthLiveQuotaCache,
    oauth_usage_cache: oauth_accounts::UsageCache,
    antigravity_installer: Option<Arc<oauth::AntigravityInstaller>>,
    opencode_installer: Option<Arc<oauth::OpencodeInstaller>>,
    ext_cli_probes: Arc<oauth::ExtCliProbeCache>,
    resource_oci_runtime: Option<Arc<dyn resource_oci_runtime::OciRuntime>>,
    myday_decompositions: myday::decomposition::Flights,
    push_hub: Option<Arc<PushHub>>,
    wake_broker: Option<Arc<ConversationWakeBroker>>,
    office_reports: router::OfficeReports,
    office_payroll_cache: router::OfficePayrollCache,
    pub(crate) browser_bridge: Option<Arc<dyn tofu_browser::bridge::BridgePort>>,
    motion_subtitle_tasks: Option<Arc<dyn motion::SubtitleTaskPort>>,
    presentation_page_html: Option<Arc<artifacts::PresentationPageHtml>>,
    slide_template_import: Option<Arc<slides::TemplateImport>>,
    slide_page_inventory: Option<Arc<slides::PageInventory>>,
    slide_page_html: Option<Arc<slides::PageHtml>>,
    slide_page_patch: Option<Arc<slides::PatchPage>>,
    orchestration_replay: orchestrations_ext::CompletedReplays,
    task_execution: Option<execution::SharedTaskExecutionPort>,
    /// The engine's live-attempt source for `GET /health/quiescence`. The front
    /// host does not own attempts, so without an attached source the route
    /// answers `unknown` — never the constant `quiet` it used to print.
    live_attempts: Option<quiescence::SharedLiveAttemptsProbe>,
    wechat_login_network: Option<Arc<dyn channels::wechat::WeChatNetwork>>,
    wechat_bridge_wake: Arc<tokio::sync::Notify>,
    channel_outbox_wake: Arc<tokio::sync::Notify>,
    qq_endpoints_override: Option<channels::qq_bridge::QQEndpoints>,
    feishu_endpoints_override: Option<channels::feishu_bridge::FeishuEndpoints>,
    telegram_endpoints_override: Option<channels::telegram_bridge::TelegramEndpoints>,
    #[cfg(test)]
    allow_loopback_webhook_for_test: bool,
    paper_build_instance: String,
    active_paper_builds: paper_builds_ext::ActivePaperBuilds,
    /// Wake hint for paper-build task settlement. The durable task record in
    /// `paper.build.task.v1` remains the source of truth; this only lets a
    /// caller wait for "something changed" instead of polling a fixed count.
    paper_build_settlements: Arc<tokio::sync::Notify>,
    dispatch_effects: Option<Arc<dyn crate::project_dispatch_service::DispatchEffectPort>>,
    license_store: OnceLock<Arc<crate::licensing::LicenseStore>>,
    /// Last exact storage outcome seen by a route, projected by `/api/health`
    /// without ever waiting on the authority. `storage_ready` is the lock-free
    /// fast path; the JSON carries the recovery timestamp and last cause.
    storage_health: Mutex<Value>,
    storage_ever_ready: AtomicBool,
    storage_ready: AtomicBool,
    /// Readiness gate broadcast. Startup consumers (channel supervisor,
    /// webhook hydration, server bootstrap) await `true`; transition-only sends
    /// keep waiters off the polling path.
    storage_ready_tx: tokio::sync::watch::Sender<bool>,
    /// Graceful-shutdown broadcast signaled when `FrontHost::serve` begins
    /// draining so long-lived task-event and supervision SSE streams close
    /// immediately instead of holding the HTTP drain open until timeout.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub(crate) mcp_server: mcp_server::McpServerState,
    pub(crate) route_health: SharedOwnerRouteHealth,
    pub(crate) supply_health: Arc<tofu_model_routing::resilience::SupplyHealthAuthority>,
    pub(crate) rate_limiter: Arc<crate::rate_limit::ApiKeyRateLimiter>,
    webhook_dispatcher_attached: OnceLock<()>,
    webhook_subscription_cache: crate::webhooks_engine::WebhookSubscriptionCache,
    media_generation_runtime: media_generations::MediaGenerationRuntime,
}

impl NativeRoutes {
    pub fn with_storage_client(client: Arc<StorageV2Client>) -> Arc<Self> {
        Self::with_store(Arc::new(StorageV2ApiPort { client }))
    }

    /// Hold application readiness behind the storage authority's readiness.
    ///
    /// Production compositions with a configured authority start here: until a
    /// successful authority probe marks storage ready, `/api/ready` reports an
    /// explicit `starting` state (HTTP 503) and startup hydration
    /// (`channel supervisor`, `webhook subscriptions`) waits on the gate
    /// instead of issuing doomed RPCs. Static-only/unconfigured compositions
    /// keep the default ready state and never call this.
    pub fn with_storage_readiness_gate(self: Arc<Self>) -> Arc<Self> {
        self.storage_ever_ready.store(false, Ordering::Release);
        self.storage_ready.store(false, Ordering::Release);
        if let Ok(mut value) = self.storage_health.lock() {
            *value = json!({
                "ready": false,
                "state": "starting",
                "unavailable_since": 0,
                "last_error": "",
                "degraded": false,
                "host": Value::Null,
            });
        }
        let _ = self.storage_ready_tx.send(false);
        self
    }

    /// Whether storage is currently known ready (lock-free fast path).
    pub fn storage_ready(&self) -> bool {
        self.storage_ready.load(Ordering::Acquire)
    }

    /// Signal graceful HTTP shutdown to all route-owned SSE streams.
    pub(crate) fn begin_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Subscribe to the host's graceful HTTP shutdown signal.
    pub(crate) fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Wait until a successful storage observation opens the readiness gate.
    /// Already-ready routes return immediately; wakeups are broadcast, never
    /// polled.
    pub async fn wait_for_storage_ready(&self) {
        let mut rx = self.storage_ready_tx.subscribe();
        loop {
            if self.storage_ready() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn with_store(store: Arc<dyn ApiStoragePort>) -> Arc<Self> {
        let server_build = VERSION_FILE.trim();
        let server_build = if server_build.is_empty() {
            "0.0.0-dev".to_owned()
        } else {
            server_build.to_owned()
        };
        Arc::new(Self {
            store: RouteStore(store),
            restart_supervisor_port: OnceLock::new(),
            auth_mode_provider: Arc::new(AuthMode::current_state),
            server_build,
            data_dir_override: None,
            logs_dir_override: None,
            uploads_dir_override: None,
            project_root_override: None,
            last_desktop_poll_ms: AtomicU64::new(0),
            resource_presence: devices::ResourcePresence::default(),
            desktop_pairing_attempts: devices::pairing_redeem::Attempts::default(),
            #[cfg(unix)]
            workspace_bridge: Default::default(),
            desktop_commands: Arc::new(devices::DesktopCommands::default()),
            trading_asset_search: None,
            trading_provider_history: None,
            knowledge_enrichment_wake: None,
            colab_transport: None,
            gdrive_transport: None,
            cloud_drive_transport: None,
            remote_access_supervisor: None,
            cloudflared_installer: None,
            remote_access_installer: None,
            oauth_reachability: None,
            plan_quota_network: None,
            resource_endpoint_probe: None,
            oauth_device: oauth_device::Flights::default(),
            oauth_flows: oauth_flow::OAuthFlows::default(),
            oauth_live_quota: oauth_live_quota::OAuthLiveQuotaCache::default(),
            oauth_usage_cache: oauth_accounts::UsageCache::default(),
            antigravity_installer: None,
            opencode_installer: None,
            ext_cli_probes: Arc::new(oauth::ExtCliProbeCache::default()),
            resource_oci_runtime: None,
            myday_decompositions: myday::decomposition::Flights::default(),
            push_hub: None,
            wake_broker: None,
            office_reports: router::OfficeReports::default(),
            office_payroll_cache: router::OfficePayrollCache::default(),
            browser_bridge: None,
            motion_subtitle_tasks: None,
            presentation_page_html: None,
            slide_template_import: None,
            slide_page_inventory: None,
            slide_page_html: None,
            slide_page_patch: None,
            orchestration_replay: orchestrations_ext::CompletedReplays::default(),
            task_execution: None,
            live_attempts: None,
            wechat_login_network: None,
            wechat_bridge_wake: Arc::new(tokio::sync::Notify::new()),
            channel_outbox_wake: Arc::new(tokio::sync::Notify::new()),
            qq_endpoints_override: None,
            feishu_endpoints_override: None,
            telegram_endpoints_override: None,
            #[cfg(test)]
            allow_loopback_webhook_for_test: false,
            paper_build_instance: paper_build_instance(),
            active_paper_builds: paper_builds_ext::ActivePaperBuilds::default(),
            paper_build_settlements: Arc::new(tokio::sync::Notify::new()),
            dispatch_effects: None,
            license_store: OnceLock::new(),
            storage_health: Mutex::new(json!({
                "ready": true,
                "state": "ready",
                "unavailable_since": 0,
                "last_error": "",
                "degraded": false,
                "host": Value::Null,
            })),
            storage_ever_ready: AtomicBool::new(true),
            storage_ready: AtomicBool::new(true),
            storage_ready_tx: tokio::sync::watch::channel(true).0,
            shutdown_tx: tokio::sync::watch::channel(false).0,
            mcp_server: mcp_server::McpServerState::default(),
            route_health: Arc::new(Mutex::new(OwnerRouteHealth::default())),
            supply_health: Arc::new(tofu_model_routing::resilience::SupplyHealthAuthority::new()),
            rate_limiter: Arc::new(crate::rate_limit::ApiKeyRateLimiter::new()),
            webhook_dispatcher_attached: OnceLock::new(),
            webhook_subscription_cache: crate::webhooks_engine::WebhookSubscriptionCache::default(),
            media_generation_runtime: media_generations::MediaGenerationRuntime::default(),
        })
    }

    /// Connect browser restarts to the managed worker's loopback supervisor.
    /// Attaching is idempotent and order-independent: the composition may
    /// already have shared the router (for example with the project-dispatch
    /// closure) before the supervisor port is known.
    pub fn with_restart_supervisor(self: Arc<Self>, port: u16) -> Arc<Self> {
        let _ = self.restart_supervisor_port.set(port);
        self
    }

    pub fn restart_supervisor_port(&self) -> Option<u16> {
        self.restart_supervisor_port.get().copied()
    }

    /// Attach the queue wake for the storage owner's native vision worker.
    pub fn with_knowledge_enrichment_wake(
        mut self: Arc<Self>,
        owner: i64,
        wake: Arc<tokio::sync::Notify>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("the vision queue wake attaches before NativeRoutes is shared")
            .knowledge_enrichment_wake = Some((owner, wake));
        self
    }

    fn knowledge_enrichment_wake(&self, owner: i64) -> Option<&tokio::sync::Notify> {
        self.knowledge_enrichment_wake
            .as_ref()
            .filter(|(selected, _)| *selected == owner)
            .map(|(_, wake)| wake.as_ref())
    }

    /// Attach the native `/api/push` hub so native write mutations broadcast
    /// `conv_changed` / `folders_changed` wake hints to live push sockets.
    pub fn with_push_hub(mut self: Arc<Self>, hub: Arc<PushHub>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("push hub attaches before NativeRoutes is shared")
            .push_hub = Some(hub);
        self
    }

    pub fn rate_limiter(&self) -> Arc<crate::rate_limit::ApiKeyRateLimiter> {
        Arc::clone(&self.rate_limiter)
    }

    /// Return an owner- and tenant-scoped `HealthTable` combining live
    /// in-process transient cooldowns with the owner's durable
    /// `SupplyHealthLedger` quota exhaustions (preserving exact
    /// `cooled_until_ms` reset horizons without truncating to a flat TTL).
    pub(super) async fn route_health_for_owner(
        &self,
        owner_user_id: i64,
        tenant_id: &str,
    ) -> tofu_model_routing::health::HealthTable {
        let now_ms = u64::try_from(now_millis()).unwrap_or(0);
        let now_s = (now_ms as f64) / 1000.0;
        let ledger = load_owner_supply_health(self, owner_user_id).await;
        self.route_health_for_owner_with_ledger(owner_user_id, tenant_id, &ledger, now_ms, now_s)
    }

    pub(super) fn route_health_for_owner_with_ledger(
        &self,
        owner_user_id: i64,
        tenant_id: &str,
        ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
        now_ms: u64,
        now_s: f64,
    ) -> tofu_model_routing::health::HealthTable {
        let mut table = self
            .route_health
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .snapshot_for_owner(tenant_id, owner_user_id, now_s);
        hydrate_health_table_from_ledger(&mut table, ledger, now_ms, now_s);
        if let Ok(owner_u64) = u64::try_from(owner_user_id) {
            if owner_u64 > 0 {
                self.supply_health
                    .merge_into_health_table(&mut table, tenant_id, owner_u64, 0, now_ms);
                // Also merge observations ingested with default empty tenant so
                // process-wide quota/reset events always reflect cleanly.
                if !tenant_id.trim().is_empty() {
                    self.supply_health
                        .merge_into_health_table(&mut table, "", owner_u64, 0, now_ms);
                }
            }
        }
        table
    }

    /// Ingest a [`SupplyObservation`] into the API host's unified
    /// [`SupplyHealthAuthority`] and forward it asynchronously to the resident
    /// `tofu-engine` via `supply_health_ingest` so both processes stay in lockstep.
    pub(crate) fn push_supply_health_observation(
        &self,
        owner_user_id: i64,
        tenant_id: &str,
        obs: tofu_model_routing::resilience::SupplyObservation,
    ) {
        let Ok(owner_u64) = u64::try_from(owner_user_id) else {
            return;
        };
        if owner_u64 == 0 {
            return;
        }
        self.supply_health
            .ingest_observation(tenant_id, owner_u64, obs.clone());
        if let Some(execution) = self.task_execution.clone() {
            if let Ok(obs_json) = serde_json::to_value(&obs) {
                let tenant = tenant_id.to_owned();
                crate::spawn_blocking(move || {
                    let _ = execution.ingest_supply_health(owner_user_id, &tenant, &obs_json);
                });
            }
        }
    }

    /// Synchronous cross-process ingestion used by operator reset endpoints so
    /// the HTTP response guarantees `tofu-engine` has already cleared memory.
    pub(crate) async fn ingest_supply_health_sync(
        &self,
        owner_user_id: i64,
        tenant_id: &str,
        obs: tofu_model_routing::resilience::SupplyObservation,
    ) {
        let Ok(owner_u64) = u64::try_from(owner_user_id) else {
            return;
        };
        if owner_u64 == 0 {
            return;
        }
        self.supply_health
            .ingest_observation(tenant_id, owner_u64, obs.clone());
        if !tenant_id.trim().is_empty() {
            self.supply_health
                .ingest_observation("", owner_u64, obs.clone());
        }
        if let Some(execution) = self.task_execution.clone() {
            if let Ok(obs_json) = serde_json::to_value(&obs) {
                let tenant = tenant_id.to_owned();
                let _ = crate::spawn_blocking(move || {
                    let _ = execution.ingest_supply_health(owner_user_id, &tenant, &obs_json);
                })
                .await;
            }
        }
    }

    /// Notify the resident `tofu-engine` (when attached) to atomically reload
    /// the verified persisted catalog/pricing overlay from `<config_dir>`.
    pub(crate) async fn notify_engine_catalog_overlay_reload(&self, owner_user_id: i64) {
        let Some(execution) = self.task_execution.clone() else {
            return;
        };
        let _ = crate::spawn_blocking(move || {
            let _ = execution.reload_catalog_overlay(owner_user_id);
        })
        .await;
    }

    /// Snapshot live [`ScopeHealthRecord`]s merged across `tofu-engine` (via
    /// `supply_health_snapshot`) and this API host's [`SupplyHealthAuthority`].
    pub(crate) async fn snapshot_live_supply_health(
        &self,
        owner_user_id: i64,
        tenant_id: &str,
        routing_revision: u64,
    ) -> Vec<tofu_model_routing::resilience::ScopeHealthRecord> {
        let Ok(owner_u64) = u64::try_from(owner_user_id) else {
            return Vec::new();
        };
        if owner_u64 == 0 {
            return Vec::new();
        }
        let now_ms = u64::try_from(now_millis()).unwrap_or(0);
        let local_scoped =
            self.supply_health
                .export_snapshot(tenant_id, owner_u64, routing_revision, now_ms);
        let local = if tenant_id.trim().is_empty() {
            local_scoped
        } else {
            let local_default =
                self.supply_health
                    .export_snapshot("", owner_u64, routing_revision, now_ms);
            tofu_model_routing::resilience::SupplyHealthAuthority::merge_snapshots(
                &local_scoped,
                &local_default,
            )
        };
        let Some(execution) = self.task_execution.clone() else {
            return local;
        };
        let tenant = tenant_id.to_owned();
        let remote_raw = crate::spawn_blocking(move || {
            execution.snapshot_supply_health(owner_user_id, &tenant, routing_revision)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let remote: Vec<tofu_model_routing::resilience::ScopeHealthRecord> = remote_raw
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect();
        tofu_model_routing::resilience::SupplyHealthAuthority::merge_snapshots(&remote, &local)
    }

    pub(super) fn record_route_failure(
        &self,
        tenant_id: &str,
        owner_user_id: i64,
        target: tofu_model_routing::health::HealthTarget,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now_s: f64,
    ) {
        self.route_health
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record_failure(
                tenant_id,
                owner_user_id,
                target,
                reason,
                cooldown_seconds,
                now_s,
            );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_route_success(
        &self,
        tenant_id: &str,
        owner_user_id: i64,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
    ) {
        self.route_health
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record_success(
                tenant_id,
                owner_user_id,
                provider_id,
                deployment_id,
                connection_id,
                credential_id,
                subscription_account_id,
            );
    }

    pub fn ensure_webhook_dispatcher(self: &Arc<Self>) {
        if let Some(hub) = &self.push_hub {
            self.ensure_webhook_dispatcher_with(hub);
        }
    }

    pub fn ensure_webhook_dispatcher_with(self: &Arc<Self>, hub: &Arc<PushHub>) {
        // Defer spawning when `FrontHost` is composed synchronously outside a
        // Tokio runtime (e.g. `tofu-server check` or sync test setup);
        // `FrontHost::serve_with_timeouts` attaches the dispatcher once the
        // runtime enters async serving.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.webhook_dispatcher_attached.set(()).is_ok() {
            crate::webhooks_engine::attach_webhook_dispatcher_for_routes(hub, self);
        }
    }

    pub(crate) fn webhook_cache(&self) -> &crate::webhooks_engine::WebhookSubscriptionCache {
        &self.webhook_subscription_cache
    }

    #[cfg(test)]
    pub(crate) fn with_test_webhook_loopback(mut self: Arc<Self>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("routes must be configured before sharing")
            .allow_loopback_webhook_for_test = true;
        self
    }

    pub(crate) fn test_webhook_loopback_allowed(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_loopback_webhook_for_test
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Attach the native conversation SSE wake broker so native conversation
    /// mutations immediately wake active `/api/v4/conversation-events` streams
    /// and durable commits wake active `/api/v4/tasks/{id}/stream` listeners.
    pub fn with_wake_broker(mut self: Arc<Self>, broker: Arc<ConversationWakeBroker>) -> Arc<Self> {
        broker.add_scope_listener(Arc::new(|scopes| {
            wake_task_streams_for_scopes(scopes);
            conversations::supervision::wake_all_watch_streams();
        }));
        Arc::get_mut(&mut self)
            .expect("wake broker attaches before NativeRoutes is shared")
            .wake_broker = Some(broker);
        self
    }

    /// Project Office report facts from the existing conversation commit watch.
    pub(crate) fn observe_office_reports(
        self: &Arc<Self>,
        sse: &Arc<crate::conversation_sse::ConversationSse>,
    ) {
        if self.push_hub.is_some() {
            self.office_reports.observe(self, sse);
        }
    }

    /// Attach the owner of subtitle submission, replay and abort.
    pub fn with_motion_subtitle_tasks(
        mut self: Arc<Self>,
        tasks: Arc<dyn motion::SubtitleTaskPort>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("routes must be configured before sharing")
            .motion_subtitle_tasks = Some(tasks);
        self
    }

    pub fn with_browser_bridge(
        mut self: Arc<Self>,
        bridge: Arc<dyn tofu_browser::bridge::BridgePort>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("browser bridge attaches before routes are shared")
            .browser_bridge = Some(bridge);
        self
    }

    pub fn with_presentation_page_html(
        mut self: Arc<Self>,
        render: Arc<artifacts::PresentationPageHtml>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("presentation renderer attaches before routes are shared")
            .presentation_page_html = Some(render);
        self
    }

    pub fn with_slide_template_import(
        mut self: Arc<Self>,
        import: Arc<slides::TemplateImport>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("slide template importer attaches before routes are shared")
            .slide_template_import = Some(import);
        self
    }

    pub fn with_slide_page_inventory(
        mut self: Arc<Self>,
        read: Arc<slides::PageInventory>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("slide page reader attaches before routes are shared")
            .slide_page_inventory = Some(read);
        self
    }

    pub fn with_slide_page_html(mut self: Arc<Self>, render: Arc<slides::PageHtml>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("slide page renderer attaches before routes are shared")
            .slide_page_html = Some(render);
        self
    }

    pub fn with_slide_page_patch(mut self: Arc<Self>, patch: Arc<slides::PatchPage>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("slide page writer attaches before routes are shared")
            .slide_page_patch = Some(patch);
        self
    }

    pub fn with_trading_provider_history(
        mut self: Arc<Self>,
        transport: Arc<dyn trading_provider_history::TradingProviderHistoryPort>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("trading provider history attaches before routes are shared")
            .trading_provider_history = Some(transport);
        self
    }

    pub fn with_trading_asset_search(
        mut self: Arc<Self>,
        transport: Arc<dyn trading_asset_search::TradingAssetSearchPort>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("trading asset search attaches before routes are shared")
            .trading_asset_search = Some(transport);
        self
    }

    pub fn with_colab_transport(
        mut self: Arc<Self>,
        transport: Arc<dyn colab::ColabTransport>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Colab transport attaches before routes are shared")
            .colab_transport = Some(transport);
        self
    }

    pub fn with_gdrive_transport(
        mut self: Arc<Self>,
        transport: Arc<dyn gdrive::GdriveTransport>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Google Drive transport attaches before routes are shared")
            .gdrive_transport = Some(transport);
        self
    }

    pub fn gdrive_transport(&self) -> Option<Arc<dyn gdrive::GdriveTransport>> {
        self.gdrive_transport.clone()
    }

    pub fn with_cloud_drive_transport(
        mut self: Arc<Self>,
        transport: Arc<dyn resources_hub::CloudDriveTransport>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Cloud drive transport attaches before routes are shared")
            .cloud_drive_transport = Some(transport);
        self
    }

    pub fn cloud_drive_transport(&self) -> Option<Arc<dyn resources_hub::CloudDriveTransport>> {
        self.cloud_drive_transport.clone()
    }

    pub fn with_remote_access_supervisor(
        mut self: Arc<Self>,
        supervisor: Arc<remote_access::RemoteAccessSupervisor>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Remote access supervisor attaches before routes are shared")
            .remote_access_supervisor = Some(supervisor);
        self
    }

    pub fn remote_access_supervisor(&self) -> Option<Arc<remote_access::RemoteAccessSupervisor>> {
        self.remote_access_supervisor.clone()
    }

    pub fn with_cloudflared_installer(
        mut self: Arc<Self>,
        installer: Arc<remote_access::CloudflaredInstaller>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Cloudflared installer attaches before routes are shared")
            .cloudflared_installer = Some(installer);
        self
    }

    pub fn cloudflared_installer(&self) -> Option<Arc<remote_access::CloudflaredInstaller>> {
        self.cloudflared_installer.clone()
    }

    pub fn with_remote_access_installer(
        mut self: Arc<Self>,
        installer: Arc<remote_access::RemoteAccessInstaller>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Remote access installer attaches before routes are shared")
            .remote_access_installer = Some(installer);
        self
    }

    pub fn remote_access_installer(&self) -> Option<Arc<remote_access::RemoteAccessInstaller>> {
        self.remote_access_installer.clone()
    }

    pub fn with_oauth_reachability(
        mut self: Arc<Self>,
        network: Arc<dyn oauth_reachability::OAuthReachability>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("native routes are configured before serving")
            .oauth_reachability = Some(network);
        self
    }

    pub fn with_plan_quota_network(
        mut self: Arc<Self>,
        transport: Arc<dyn plan_quota_network::PlanQuotaNetwork>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("plan quota network attaches before routes are shared")
            .plan_quota_network = Some(transport);
        self
    }

    pub fn with_resource_endpoint_probe(
        mut self: Arc<Self>,
        transport: Arc<dyn resource_endpoint_probe::ResourceEndpointProbe>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("resource probe attaches before routes are shared")
            .resource_endpoint_probe = Some(transport);
        self
    }

    pub fn with_antigravity_installer(
        mut self: Arc<Self>,
        installer: Arc<oauth::AntigravityInstaller>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Antigravity installer attaches before routes are shared")
            .antigravity_installer = Some(installer);
        self
    }

    pub fn with_opencode_installer(
        mut self: Arc<Self>,
        installer: Arc<oauth::OpencodeInstaller>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("OpenCode installer attaches before routes are shared")
            .opencode_installer = Some(installer);
        self
    }

    pub fn with_resource_oci_runtime(
        mut self: Arc<Self>,
        runtime: Arc<dyn resource_oci_runtime::OciRuntime>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("OCI runtime attaches before routes are shared")
            .resource_oci_runtime = Some(runtime);
        self
    }

    /// Attach the resident owner for authenticated task start and abort.
    pub fn with_task_execution(
        mut self: Arc<Self>,
        port: execution::SharedTaskExecutionPort,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("task execution port attaches before NativeRoutes is shared")
            .task_execution = Some(port);
        self
    }

    /// Attach the resident-execution owner's DAG effect port. Without it a
    /// committed transition still returns its effects, but the HTTP response
    /// reports `dispatch_effect_port_unavailable` instead of silently dropping
    /// worker spawns.
    pub fn with_dispatch_effects(
        mut self: Arc<Self>,
        port: Arc<dyn crate::project_dispatch_service::DispatchEffectPort>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("NativeRoutes is uniquely owned while composing")
            .dispatch_effects = Some(port);
        self
    }

    pub(crate) fn dispatch_effects(
        &self,
    ) -> Option<Arc<dyn crate::project_dispatch_service::DispatchEffectPort>> {
        self.dispatch_effects.clone()
    }

    pub(crate) fn task_execution(&self) -> Option<&execution::SharedTaskExecutionPort> {
        self.task_execution.as_ref()
    }

    /// Construct a lightweight detached `NativeRoutes` sharing the store,
    /// directories, push hub, wake broker, `TaskExecutionPort`, and route
    /// health for spawned background tasks.
    pub(crate) fn clone_for_background(
        &self,
        store: Arc<dyn ApiStoragePort>,
        data_dir: PathBuf,
        execution: Option<execution::SharedTaskExecutionPort>,
    ) -> Arc<Self> {
        let mut bg = Self::with_store(store)
            .with_data_dir(data_dir)
            .with_uploads_dir(self.uploads_dir());
        if let Some(hub) = self.push_hub.clone() {
            bg = bg.with_push_hub(hub);
        }
        if let Some(broker) = self.wake_broker.clone() {
            bg = bg.with_wake_broker(broker);
        }
        if let Some(port) = execution {
            bg = bg.with_task_execution(port);
        }
        // Route health is an owner-scoped circuit/cooldown state, not a
        // per-request scratch table: background work that observes a rejected
        // provider credential must be visible to later synchronous and
        // background requests (and vice versa). No other per-request state is
        // shared here.
        Arc::get_mut(&mut bg)
            .expect("background routes are uniquely owned before spawn")
            .route_health = Arc::clone(&self.route_health);
        bg
    }

    /// Attach the engine's live-attempt source for `GET /health/quiescence`.
    ///
    /// The source must observe the *engine* (its registry, or its resident
    /// command-control `health` reply); the front host itself does not own
    /// attempts and must not answer from its own bookkeeping. Detaching it —
    /// the default — makes the route say `unknown`, which is the truth for a
    /// front door that cannot see the engine.
    pub fn with_live_attempts(
        mut self: Arc<Self>,
        probe: quiescence::SharedLiveAttemptsProbe,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("the live-attempt probe attaches before NativeRoutes is shared")
            .live_attempts = Some(probe);
        self
    }

    pub(crate) fn live_attempts_probe(&self) -> Option<quiescence::SharedLiveAttemptsProbe> {
        self.live_attempts.clone()
    }

    /// Replace the 微信 login handshake's outbound transport. Production uses
    /// the shared HTTP client; deterministic tests inject a local reply source.
    pub fn with_wechat_login_network(
        mut self: Arc<Self>,
        network: Arc<dyn channels::wechat::WeChatNetwork>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("WeChat login network attaches before NativeRoutes is shared")
            .wechat_login_network = Some(network);
        self
    }

    pub(crate) fn wechat_network(&self) -> Arc<dyn channels::wechat::WeChatNetwork> {
        self.wechat_login_network
            .clone()
            .unwrap_or_else(channels::wechat::default_network)
    }

    /// Wake the resident 微信 message bridge / unified channel supervisor after
    /// an account change or a completed QR login. A notification is a hint: the
    /// supervisor re-reads durable accounts before it acts.
    pub(crate) fn wechat_bridge_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.wechat_bridge_wake)
    }

    /// Wake the unified channel supervisor (alias for `wechat_bridge_wake`).
    pub fn channel_supervisor_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.wechat_bridge_wake)
    }

    /// Wake the unified channel outbox drainer after a durable outbox item is
    /// queued or approved.
    pub fn channel_outbox_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.channel_outbox_wake)
    }

    /// Fire the channel outbox wake hint without exposing the Notify handle.
    pub fn notify_channel_outbox_wake(&self) {
        self.channel_outbox_wake.notify_one();
    }

    /// Override QQ Bot endpoints (used by deterministic loopback tests).
    pub fn with_qq_endpoints(
        mut self: Arc<Self>,
        endpoints: channels::qq_bridge::QQEndpoints,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("QQ endpoints attach before NativeRoutes is shared")
            .qq_endpoints_override = Some(endpoints);
        self
    }

    pub(crate) fn qq_endpoints_override(&self) -> Option<channels::qq_bridge::QQEndpoints> {
        self.qq_endpoints_override.clone()
    }

    /// Override Feishu endpoints (used by deterministic loopback tests).
    pub fn with_feishu_endpoints(
        mut self: Arc<Self>,
        endpoints: channels::feishu_bridge::FeishuEndpoints,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Feishu endpoints attach before NativeRoutes is shared")
            .feishu_endpoints_override = Some(endpoints);
        self
    }

    pub(crate) fn feishu_endpoints_override(
        &self,
    ) -> Option<channels::feishu_bridge::FeishuEndpoints> {
        self.feishu_endpoints_override.clone()
    }

    /// Override Telegram endpoints (used by deterministic loopback tests).
    pub fn with_telegram_endpoints(
        mut self: Arc<Self>,
        endpoints: channels::telegram_bridge::TelegramEndpoints,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("Telegram endpoints attach before NativeRoutes is shared")
            .telegram_endpoints_override = Some(endpoints);
        self
    }

    pub(crate) fn telegram_endpoints_override(
        &self,
    ) -> Option<channels::telegram_bridge::TelegramEndpoints> {
        self.telegram_endpoints_override.clone()
    }

    /// Wake hint fired when a durable paper-build task settles. The
    /// `paper.build.task.v1` record stays authoritative, so a waiter must
    /// re-read the status route after each wake; this only removes fixed-count
    /// polling from callers such as the resident integration tests.
    pub fn paper_build_settlements(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.paper_build_settlements)
    }

    /// Override the auth-mode state provider (used by deterministic tests).
    pub fn with_auth_mode_provider(
        mut self: Arc<Self>,
        provider: Arc<dyn Fn() -> AuthModeState + Send + Sync>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("auth mode provider attaches before NativeRoutes is shared")
            .auth_mode_provider = provider;
        self
    }

    /// Override the reported `serverBuild` string (used by deterministic tests).
    pub fn with_server_build(mut self: Arc<Self>, server_build: impl Into<String>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("server build attaches before NativeRoutes is shared")
            .server_build = server_build.into();
        self
    }

    /// Override the resolved `data/` directory (used by deterministic tests).
    pub fn with_data_dir(mut self: Arc<Self>, data_dir: impl Into<PathBuf>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("data dir attaches before NativeRoutes is shared")
            .data_dir_override = Some(data_dir.into());
        self
    }

    /// Attach a preconfigured commercial license store (used by deterministic tests).
    pub fn with_license_store(
        self: Arc<Self>,
        store: Arc<crate::licensing::LicenseStore>,
    ) -> Arc<Self> {
        let _ = self.license_store.set(store);
        self
    }

    pub(crate) fn license_store(&self) -> &Arc<crate::licensing::LicenseStore> {
        self.license_store
            .get_or_init(|| Arc::new(crate::licensing::LicenseStore::from_env(self.data_dir())))
    }

    /// Override the resolved `logs/` directory (used by deterministic tests).
    pub fn with_logs_dir(mut self: Arc<Self>, logs_dir: impl Into<PathBuf>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("logs dir attaches before NativeRoutes is shared")
            .logs_dir_override = Some(logs_dir.into());
        self
    }

    /// Override the resolved `uploads/` directory (used by deterministic tests).
    pub fn with_uploads_dir(mut self: Arc<Self>, uploads_dir: impl Into<PathBuf>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("uploads dir attaches before NativeRoutes is shared")
            .uploads_dir_override = Some(uploads_dir.into());
        self
    }

    /// Override the default project root for memory lookups (used by tests).
    pub fn with_project_root(mut self: Arc<Self>, root: impl Into<PathBuf>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("project root attaches before NativeRoutes is shared")
            .project_root_override = Some(root.into());
        self
    }

    pub(crate) fn auth_mode_state(&self) -> AuthModeState {
        (self.auth_mode_provider)()
    }

    pub(crate) fn server_build(&self) -> &str {
        &self.server_build
    }

    pub(crate) fn data_dir(&self) -> PathBuf {
        self.data_dir_override
            .clone()
            .unwrap_or_else(crate::auth_mode::data_dir)
    }

    pub(crate) fn has_data_dir_override(&self) -> bool {
        self.data_dir_override.is_some()
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        if let Some(dir) = self.logs_dir_override.clone() {
            return dir;
        }
        #[cfg(test)]
        if self.data_dir_override.is_none() {
            return std::env::temp_dir()
                .join(format!("tofu-front-host-test-logs-{}", std::process::id()));
        }
        let data = self.data_dir();
        data.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("logs")
    }

    pub(crate) fn uploads_dir(&self) -> PathBuf {
        self.uploads_dir_override.clone().unwrap_or_else(|| {
            let data = self.data_dir();
            data.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join("uploads")
        })
    }

    pub(crate) fn config_dir(&self) -> PathBuf {
        self.data_dir().join("config")
    }

    pub(crate) fn project_root(&self) -> PathBuf {
        self.project_root_override
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    pub(crate) fn store_arc(&self) -> Arc<dyn ApiStoragePort> {
        Arc::clone(&self.store.0)
    }

    pub(crate) fn push_hub(&self) -> Option<&Arc<PushHub>> {
        self.push_hub.as_ref()
    }

    pub(crate) fn media_generation_runtime(&self) -> &media_generations::MediaGenerationRuntime {
        &self.media_generation_runtime
    }

    pub(crate) fn browser_bridge(&self) -> Option<&Arc<dyn tofu_browser::bridge::BridgePort>> {
        self.browser_bridge.as_ref()
    }

    fn route_store(&self) -> &RouteStore {
        &self.store
    }

    pub(crate) async fn query(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let result = self.store.query(operation, payload).await;
        self.note_storage_health(&result);
        result
    }

    pub(crate) async fn query_many(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        let result = self.store.query_many(operation, payloads).await;
        self.note_storage_health(&result);
        result
    }

    pub(crate) async fn query_many_results(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Vec<Result<Value, RouteStorageError>> {
        let results = self.store.query_many_results(operation, payloads).await;
        for result in &results {
            self.note_storage_health(result);
        }
        results
    }

    /// Await any background durable Office Payroll day-projection writes so
    /// graceful shutdown and restart tests observe committed projections cleanly.
    pub async fn flush_office_payroll_persistence(&self) {
        self.office_payroll_cache.flush_pending().await;
    }

    pub(crate) async fn command(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let command_owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64);
        let command_tenant = payload
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let queue_owner = matches!(
            operation,
            "knowledge.settings.patch"
                | "knowledge.document.create"
                | "knowledge.document.replace"
                | "knowledge.document.patch"
                | "model_routing.commit"
        )
        .then_some(command_owner)
        .flatten();
        let invalidates_office = operation.starts_with("record.")
            || operation.starts_with("project.dispatch.")
            || operation.starts_with("worker_job.")
            || operation.starts_with("coordinator.")
            || operation.starts_with("turn.")
            || operation.starts_with("conversation.")
            || operation.starts_with("queue.");
        let result = self.store.command(operation, payload, command_id).await;
        self.note_storage_health(&result);
        let value = result?;
        if operation == "model_routing.commit" {
            if let Some(owner) = command_owner.filter(|&id| id > 0) {
                if let Some(rev) = value.get("revision").and_then(Value::as_u64) {
                    self.push_supply_health_observation(
                        owner,
                        &command_tenant,
                        tofu_model_routing::resilience::SupplyObservation::ConfigRevisionAdvanced {
                            new_revision: rev,
                            observed_at_ms: u64::try_from(now_millis()).unwrap_or(0),
                        },
                    );
                }
            }
        }
        if invalidates_office {
            self.office_reports.invalidate(command_owner);
        }
        if let Some(wake) = queue_owner.and_then(|owner| self.knowledge_enrichment_wake(owner)) {
            wake.notify_one();
        }
        Ok(value)
    }

    /// Last observed storage availability. `/api/health` reads this cached
    /// projection instead of issuing an authority RPC, so a slow or busy
    /// storage host can never hold the browser's liveness probe past its
    /// deadline. A successful route call clears the warning; an availability
    /// failure stamps its first observation time and cause.
    pub fn storage_health_snapshot(&self) -> Value {
        self.storage_health
            .lock()
            .map(|value| value.clone())
            .unwrap_or_else(|error| error.into_inner().clone())
    }

    /// One boot-time probe of the storage authority. Unlike a route call this
    /// gates on the authority's own `system.health` verdict: a reachable
    /// authority that reports `ready: false` keeps the readiness gate closed
    /// with `state: "starting"` instead of transiently opening it.
    pub async fn probe_storage_ready(&self) -> Result<bool, RouteStorageError> {
        let outcome = match self.store.query("system.health", Map::new()).await {
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "unknown_operation" | "unsupported_operation"
                ) =>
            {
                self.store
                    .query("system.schema_version", Map::new())
                    .await
                    .map(|_| true)
            }
            other => other.map(|value| value.get("ready").and_then(Value::as_bool).unwrap_or(true)),
        };
        match &outcome {
            Ok(true) => self.mark_storage_ready(),
            Ok(false) => self.mark_storage_not_ready("authority reported ready=false"),
            Err(error) if storage_error_marks_unavailable(error) => {
                self.mark_storage_unavailable(error)
            }
            Err(_) => {}
        }
        outcome
    }

    fn note_storage_health<T>(&self, result: &Result<T, RouteStorageError>) {
        match result {
            Ok(_) => self.mark_storage_ready(),
            Err(error) if storage_error_marks_unavailable(error) => {
                self.mark_storage_unavailable(error)
            }
            Err(_) => {}
        }
    }

    /// Publish that the storage authority is ready to serve. Also opens the
    /// storage readiness gate broadcast.
    pub fn mark_storage_ready(&self) {
        self.storage_ever_ready.store(true, Ordering::Release);
        if self.storage_ready.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut value) = self.storage_health.lock() {
            *value = json!({
                "ready": true,
                "state": "ready",
                "unavailable_since": 0,
                "last_error": "",
                "degraded": false,
                "host": Value::Null,
            });
        }
        let _ = self.storage_ready_tx.send(true);
    }

    fn mark_storage_unavailable(&self, error: &RouteStorageError) {
        let cause: String = format!("{}: {}", error.code, error.message)
            .chars()
            .take(300)
            .collect();
        self.mark_storage_not_ready(&cause);
    }

    fn mark_storage_not_ready(&self, cause: &str) {
        let was_ready = self.storage_ready.swap(false, Ordering::AcqRel);
        if was_ready {
            let _ = self.storage_ready_tx.send(false);
        }
        if let Ok(mut value) = self.storage_health.lock() {
            let ever_ready = self.storage_ever_ready.load(Ordering::Acquire);
            let since = if ever_ready {
                value
                    .get("unavailable_since")
                    .and_then(Value::as_f64)
                    .filter(|since| *since > 0.0)
                    .unwrap_or_else(now_seconds)
            } else {
                0.0
            };
            *value = json!({
                "ready": false,
                "state": if ever_ready { "unavailable" } else { "starting" },
                "unavailable_since": since,
                "last_error": cause,
                "degraded": false,
                "host": Value::Null,
            });
        }
    }

    /// Maximum request body bytes collected for a claimed mutation route.
    pub fn max_mutation_body_bytes(&self, method: &Method, path: &str) -> usize {
        dispatcher::max_mutation_body_bytes(method, path)
    }

    /// Whether `NativeRoutes` owns this non-GET/HEAD mutation path natively.
    ///
    /// Only claimed mutation paths have their JSON body collected by
    /// [`FrontHost::handle`](crate::FrontHost::handle); every other mutation
    /// keeps streaming untouched straight to [`FrontHost::proxy`].
    pub fn claims_mutation(&self, method: &Method, path: &str) -> bool {
        #[cfg(debug_assertions)]
        if registration_guard_enabled()
            && path.starts_with("/api/")
            && !registered_native_route(method.as_str(), path)
        {
            return false;
        }
        dispatcher::claims_mutation(method, path)
    }

    /// Dispatch a request to its owning native domain module.
    ///
    /// Returns `None` for any route still owned by the upstream Python
    /// application so [`FrontHost::handle`](crate::FrontHost::handle) proxies
    /// it transparently.
    pub async fn handle(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: Bytes,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Option<Response<BoxBody>> {
        self.handle_with_peer(
            method, path, query, headers, body, None, principal, request_id,
        )
        .await
    }

    pub async fn handle_with_peer(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: Bytes,
        peer_ip: Option<std::net::IpAddr>,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Option<Response<BoxBody>> {
        self.handle_with_peer_at(
            method,
            path,
            query,
            headers,
            body,
            peer_ip,
            principal,
            request_id,
            now_millis(),
        )
        .await
    }

    /// Dispatch with the timestamp captured before HTTP authentication and body reads.
    pub(crate) async fn handle_with_peer_at(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: Bytes,
        peer_ip: Option<std::net::IpAddr>,
        principal: Option<&AuthContext>,
        request_id: &str,
        request_started_at_ms: i64,
    ) -> Option<Response<BoxBody>> {
        #[cfg(debug_assertions)]
        if registration_guard_enabled()
            && path.starts_with("/api/")
            && !registered_native_route(method.as_str(), path)
        {
            return None;
        }
        let req = RouteRequest {
            method,
            path,
            query,
            headers,
            body: &body,
            peer_ip,
            principal,
            request_id,
            request_started_at_ms,
        };
        dispatcher::dispatch(self, &req).await
    }
}

/// Evict-only retention capacity for per-owner/tenant transient route-health
/// tables (reuses the existing `NativeRoutes::route_health` `1024` capacity).
const ROUTE_HEALTH_MAX_OWNERS: usize = 1024;
const ROUTE_HEALTH_MAX_ENTRIES: i64 = 1024;
/// Matches `tofu-core-rs`'s `bootstrap_turn.rs` `HealthTable` transient window.
/// Durable `SupplyHealthLedger` quota exhaustions are recorded via
/// `HealthTable::record_unavailable_until`, which preserves multi-day exact
/// reset timestamps without truncating to this TTL.
const ROUTE_HEALTH_TRANSIENT_TTL_SECONDS: f64 = 3600.0;

pub(super) type SharedOwnerRouteHealth = Arc<Mutex<OwnerRouteHealth>>;

/// Process-local, tenant- and owner-scoped transient route-health store.
///
/// Durable quota exhaustions remain authoritative in `SupplyHealthLedger` and
/// are overlaid onto a fresh clone at read time so resets take effect
/// immediately and multi-day resets survive process restarts.
#[derive(Debug, Default)]
pub(crate) struct OwnerRouteHealth {
    // LRU-ordered oldest-to-newest, keyed by `(tenant_id, owner_user_id)`.
    tables: Vec<((String, i64), tofu_model_routing::health::HealthTable)>,
}

impl OwnerRouteHealth {
    pub(super) fn snapshot_for_owner(
        &self,
        tenant_id: &str,
        owner_user_id: i64,
        now_s: f64,
    ) -> tofu_model_routing::health::HealthTable {
        if owner_user_id <= 0 {
            return new_route_health_table();
        }
        let tenant = tenant_id.trim();
        let Some((_, existing)) = self
            .tables
            .iter()
            .find(|((t, o), _)| *o == owner_user_id && t == tenant)
        else {
            return new_route_health_table();
        };
        let mut cloned = existing.clone();
        cloned.prune(now_s);
        cloned
    }

    pub(super) fn record_failure(
        &mut self,
        tenant_id: &str,
        owner_user_id: i64,
        target: tofu_model_routing::health::HealthTarget,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now_s: f64,
    ) {
        if owner_user_id <= 0 {
            return;
        }
        let tenant = tenant_id.trim();
        let mut table = if let Some(pos) = self
            .tables
            .iter()
            .position(|((t, o), _)| *o == owner_user_id && t == tenant)
        {
            self.tables.remove(pos).1
        } else {
            new_route_health_table()
        };
        table.record_failure(target, reason, cooldown_seconds, now_s);
        self.tables
            .push(((tenant.to_owned(), owner_user_id), table));
        if self.tables.len() > ROUTE_HEALTH_MAX_OWNERS {
            let drop_count = self.tables.len() - ROUTE_HEALTH_MAX_OWNERS;
            self.tables.drain(0..drop_count);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_success(
        &mut self,
        tenant_id: &str,
        owner_user_id: i64,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
    ) {
        if owner_user_id <= 0 {
            return;
        }
        let tenant = tenant_id.trim();
        let Some(pos) = self
            .tables
            .iter()
            .position(|((t, o), _)| *o == owner_user_id && t == tenant)
        else {
            return;
        };
        let (key, mut table) = self.tables.remove(pos);
        table.record_success(
            provider_id,
            deployment_id,
            connection_id,
            credential_id,
            subscription_account_id,
        );
        self.tables.push((key, table));
    }

    pub(super) fn clear_owner(&mut self, owner_user_id: i64) {
        self.tables.retain(|((_, o), _)| *o != owner_user_id);
    }

    #[cfg(test)]
    pub(crate) fn target_unavailable_for_owner(
        &self,
        tenant_id: &str,
        owner_user_id: i64,
        target: &tofu_model_routing::health::HealthTarget,
        now: f64,
    ) -> bool {
        let tenant = tenant_id.trim();
        self.tables
            .iter()
            .find(|((t, o), _)| *o == owner_user_id && t == tenant)
            .is_some_and(|(_, table)| table.target_unavailable(target, now))
    }
}

pub(super) fn new_route_health_table() -> tofu_model_routing::health::HealthTable {
    tofu_model_routing::health::HealthTable::new(
        ROUTE_HEALTH_MAX_ENTRIES,
        ROUTE_HEALTH_TRANSIENT_TTL_SECONDS,
    )
}

fn supply_health_query_payload(owner_user_id: i64) -> Option<Map<String, Value>> {
    let owner_u64 = u64::try_from(owner_user_id).ok().filter(|&id| id > 0)?;
    let ledger_key = tofu_resource_fabric::supply::SupplyHealthLedger::storage_key(owner_u64);
    Some(Map::from_iter([
        (
            "namespace".to_owned(),
            Value::String(tofu_resource_fabric::supply::SUPPLY_HEALTH_NAMESPACE.to_owned()),
        ),
        ("key".to_owned(), Value::String(ledger_key)),
        ("user_id".to_owned(), Value::from(owner_user_id)),
    ]))
}

fn decode_supply_health_row(
    row: Result<Value, RouteStorageError>,
) -> tofu_resource_fabric::supply::SupplyHealthLedger {
    row.ok()
        .filter(|value| !value.is_null())
        .and_then(|value| {
            serde_json::from_value::<tofu_resource_fabric::supply::SupplyHealthLedger>(
                value["value"].clone(),
            )
            .ok()
        })
        .unwrap_or_default()
}

/// Shared loader for one owner's durable [`SupplyHealthLedger`].
pub(super) async fn load_owner_supply_health(
    routes: &NativeRoutes,
    owner_user_id: i64,
) -> tofu_resource_fabric::supply::SupplyHealthLedger {
    let Some(payload) = supply_health_query_payload(owner_user_id) else {
        return tofu_resource_fabric::supply::SupplyHealthLedger::default();
    };
    decode_supply_health_row(routes.query("record.get", payload).await)
}

pub(in crate::routes) async fn load_owner_supply_health_from_store(
    store: &RouteStore,
    owner_user_id: i64,
) -> tofu_resource_fabric::supply::SupplyHealthLedger {
    let Some(payload) = supply_health_query_payload(owner_user_id) else {
        return tofu_resource_fabric::supply::SupplyHealthLedger::default();
    };
    decode_supply_health_row(store.query("record.get", payload).await)
}

/// Persist an upstream-declared quota exhaustion into the owner's durable
/// [`SupplyHealthLedger`] using bounded head-CAS (`record.put` with
/// `expected_version`), mirroring `tofu-core-rs`'s `resource_brief` helper.
///
/// Reuses [`crate::project_dispatch_service::MAX_HEAD_CAS_RETRIES`] and exits
/// without writing when `owner_user_id <= 0`, `supply_id` is empty, or the
/// existing ledger cannot be read.
pub(super) async fn persist_owner_supply_quota_exhausted(
    store: &Arc<dyn ApiStoragePort>,
    owner_user_id: i64,
    supply_id: &str,
    detail: &str,
    exact_reset_at_ms: Option<i64>,
    now_ms: i64,
) {
    let supply_id = supply_id.trim();
    if supply_id.is_empty() {
        return;
    }
    let Some(owner_u64) = u64::try_from(owner_user_id).ok().filter(|&id| id > 0) else {
        return;
    };
    let Some(get_payload) = supply_health_query_payload(owner_user_id) else {
        return;
    };
    let key = tofu_resource_fabric::supply::SupplyHealthLedger::storage_key(owner_u64);
    for _ in 0..crate::project_dispatch_service::MAX_HEAD_CAS_RETRIES {
        let Ok(row) =
            storage_port::port_query_async(store, "record.get", get_payload.clone()).await
        else {
            return;
        };
        let (mut ledger, expected_version) = if row.is_null() {
            (
                tofu_resource_fabric::supply::SupplyHealthLedger::default(),
                0_u64,
            )
        } else {
            let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
            let ledger =
                serde_json::from_value::<tofu_resource_fabric::supply::SupplyHealthLedger>(
                    row["value"].clone(),
                )
                .unwrap_or_default();
            (ledger, version)
        };
        ledger.record_quota_exhausted_until(supply_id, detail, exact_reset_at_ms, now_ms);
        let Ok(val) = serde_json::to_value(&ledger) else {
            return;
        };
        let digest_hex = sha256_hex(&serde_json::to_vec(&val).unwrap_or_default());
        let digest_prefix = &digest_hex[..12.min(digest_hex.len())];
        let nonce = random_hex(6).unwrap_or_else(|_| "0".to_owned());
        let cmd_id = format!(
            "supply-health-quota:{owner_u64}:{supply_id}:{now_ms}:v{expected_version}:{digest_prefix}:{nonce}"
        );
        let mut put_payload = Map::with_capacity(5);
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(tofu_resource_fabric::supply::SUPPLY_HEALTH_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), val);
        put_payload.insert("user_id".to_owned(), Value::from(owner_user_id));
        put_payload.insert("expected_version".to_owned(), Value::from(expected_version));
        match storage_port::port_command_async(store, "record.put", put_payload, Some(cmd_id)).await
        {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

/// Hydrate durable un-expired `SupplyHealthStatus::Exhausted` credential
/// entries into `health`, matching `tofu-core-rs`'s `bootstrap_turn.rs`
/// semantics (keeping multi-account `oauth_*` sibling accounts isolated and
/// preserving exact multi-day `cooled_until_ms` reset timestamps).
pub(super) fn hydrate_health_table_from_ledger(
    health: &mut tofu_model_routing::health::HealthTable,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
    now_ms: u64,
    now_s: f64,
) {
    for (supply_id, rec) in &ledger.entries {
        if rec.status != tofu_resource_fabric::supply::SupplyHealthStatus::Exhausted {
            continue;
        }
        let Some(until_ms) = rec
            .cooled_until_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .filter(|&ms| ms > now_ms)
        else {
            continue;
        };
        let Some((provider, cred_id, acct_id)) =
            tofu_resource_fabric::supply::SupplyHealthLedger::parse_credential_supply_id(supply_id)
        else {
            continue;
        };
        let is_multi_account_oauth = provider.starts_with("oauth_") && !acct_id.is_empty();
        let detail = rec.detail.as_deref().unwrap_or("");
        if tofu_model_routing::health::is_misclassified_transient_rate_limit_detail(detail) {
            continue;
        }
        let reason = if detail.is_empty() {
            "insufficient_quota"
        } else {
            detail
        };
        let until_s = (until_ms as f64) / 1000.0;
        if !cred_id.is_empty() && !is_multi_account_oauth {
            health.record_unavailable_until(
                tofu_model_routing::health::HealthTarget::new("credential", cred_id, ""),
                reason,
                until_s,
                now_s,
            );
        }
        if !acct_id.is_empty() && !provider.is_empty() {
            health.record_unavailable_until(
                tofu_model_routing::health::HealthTarget::new(
                    "subscription_account",
                    acct_id,
                    provider,
                ),
                reason,
                until_s,
                now_s,
            );
        }
    }
}

pub(in crate::routes) async fn route_health_for_owner_from_store(
    store: &RouteStore,
    transient: &Mutex<OwnerRouteHealth>,
    owner_user_id: i64,
    tenant_id: &str,
) -> tofu_model_routing::health::HealthTable {
    let now_ms = u64::try_from(now_millis()).unwrap_or(0);
    let now_s = (now_ms as f64) / 1000.0;
    let ledger = load_owner_supply_health_from_store(store, owner_user_id).await;
    let mut table = transient
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .snapshot_for_owner(tenant_id, owner_user_id, now_s);
    hydrate_health_table_from_ledger(&mut table, &ledger, now_ms, now_s);
    table
}

#[cfg(test)]
mod storage_health_tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedStorage {
        results: Mutex<VecDeque<Result<Value, RouteStorageError>>>,
    }

    impl ApiStoragePort for ScriptedStorage {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.results
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pop_front()
                .expect("scripted storage result")
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.query("command", &Map::new())
        }
    }

    fn unavailable() -> RouteStorageError {
        RouteStorageError::new(
            "database_unavailable",
            "storage.v2 authority is unavailable",
            true,
            Some(100),
            None,
        )
    }

    #[tokio::test]
    async fn health_projects_the_last_exact_storage_outcome_without_a_probe() {
        let store = Arc::new(ScriptedStorage {
            results: Mutex::new(VecDeque::from([
                Err(unavailable()),
                Ok(json!({"ok": true})),
            ])),
        });
        let routes = NativeRoutes::with_store(store);

        assert_eq!(routes.storage_health_snapshot()["ready"], true);
        routes.query("test.read", Map::new()).await.unwrap_err();
        let failed = routes.storage_health_snapshot();
        assert_eq!(failed["ready"], false);
        assert_eq!(failed["state"], "unavailable");
        assert!(failed["unavailable_since"].as_f64().unwrap_or(0.0) > 0.0);
        assert!(failed["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("storage.v2 authority is unavailable"));

        routes.query("test.read", Map::new()).await.unwrap();
        let recovered = routes.storage_health_snapshot();
        assert_eq!(recovered["ready"], true);
        assert_eq!(recovered["state"], "ready");
        assert_eq!(recovered["unavailable_since"], 0);
        assert_eq!(recovered["last_error"], "");
    }

    #[tokio::test]
    async fn storage_readiness_gate_reports_starting_until_ready_and_wakes_waiters() {
        use http::StatusCode;
        use http_body_util::BodyExt;

        let store = Arc::new(ScriptedStorage {
            results: Mutex::new(VecDeque::from([
                Ok(json!({"ready": false})),
                Ok(json!({"ready": true})),
            ])),
        });
        let routes = NativeRoutes::with_store(store).with_storage_readiness_gate();
        assert!(!routes.storage_ready());
        assert_eq!(routes.storage_health_snapshot()["ready"], false);
        assert_eq!(routes.storage_health_snapshot()["state"], "starting");

        let response = routes
            .handle(
                &Method::GET,
                "/api/ready",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                None,
                "storage-gate",
            )
            .await
            .expect("ready route");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let ready: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(ready["ready"], false);
        assert_eq!(ready["state"], "starting");
        assert_eq!(ready["storage"]["ready"], false);
        assert_eq!(ready["storage"]["state"], "starting");
        assert!(ready["pid"].as_i64().is_some());
        assert!(ready["message"]
            .as_str()
            .unwrap_or_default()
            .contains("storage authority is starting"));

        let waiter = {
            let routes = Arc::clone(&routes);
            tokio::spawn(async move {
                routes.wait_for_storage_ready().await;
                routes.storage_ready()
            })
        };
        // An authority that answers `ready: false` keeps the gate closed.
        assert!(!routes.probe_storage_ready().await.unwrap());
        assert!(!routes.storage_ready());
        assert_eq!(routes.storage_health_snapshot()["state"], "starting");
        assert!(!waiter.is_finished());

        // The ready verdict opens the gate and wakes waiters.
        assert!(routes.probe_storage_ready().await.unwrap());
        assert!(routes.storage_ready());
        assert_eq!(routes.storage_health_snapshot()["ready"], true);
        assert_eq!(routes.storage_health_snapshot()["state"], "ready");
        let woke = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter wakes on storage readiness")
            .expect("waiter task");
        assert!(woke);
    }

    #[tokio::test]
    async fn storage_unavailable_before_first_success_stays_an_explicit_starting_state() {
        let store = Arc::new(ScriptedStorage {
            results: Mutex::new(VecDeque::from([Err(unavailable())])),
        });
        let routes = NativeRoutes::with_store(store).with_storage_readiness_gate();
        assert!(routes.probe_storage_ready().await.is_err());
        let snapshot = routes.storage_health_snapshot();
        assert_eq!(snapshot["ready"], false);
        assert_eq!(
            snapshot["state"], "starting",
            "a boot wait must name itself starting, not a post-ready outage: {snapshot}"
        );
        assert_eq!(snapshot["unavailable_since"].as_f64(), Some(0.0));
        assert!(snapshot["last_error"]
            .as_str()
            .unwrap_or_default()
            .contains("storage.v2 authority is unavailable"));
    }

    #[tokio::test]
    async fn health_route_projects_the_cached_storage_state() {
        use http_body_util::BodyExt;

        let store = Arc::new(ScriptedStorage {
            results: Mutex::new(VecDeque::from([
                Err(unavailable()),
                Ok(json!({"ok": true})),
            ])),
        });
        let routes = NativeRoutes::with_store(store);
        let health = || {
            let routes = Arc::clone(&routes);
            async move {
                let response = routes
                    .handle(
                        &Method::GET,
                        "/api/health",
                        None,
                        &HeaderMap::new(),
                        Bytes::new(),
                        None,
                        "storage-health",
                    )
                    .await
                    .expect("health route");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        };

        let before = health().await;
        assert_eq!(before["storage"]["ready"], true);

        routes.query("test.read", Map::new()).await.unwrap_err();
        let failed = health().await;
        assert_eq!(failed["ok"], true);
        assert_eq!(failed["storage"]["ready"], false);
        assert!(
            failed["storage"]["unavailable_since"]
                .as_f64()
                .unwrap_or(0.0)
                > 0.0
        );

        routes.query("test.read", Map::new()).await.unwrap();
        let recovered = health().await;
        assert_eq!(recovered["storage"]["ready"], true);
    }

    #[tokio::test]
    async fn non_availability_storage_errors_do_not_flap_the_verdict() {
        let store = Arc::new(ScriptedStorage {
            results: Mutex::new(VecDeque::from([
                Err(RouteStorageError::new(
                    "database_not_found",
                    "missing",
                    false,
                    None,
                    None,
                )),
                Err(RouteStorageError::new(
                    "database_timeout",
                    "deadline_elapsed",
                    false,
                    None,
                    None,
                )),
                Err(RouteStorageError::new(
                    "database_busy",
                    "write flow control",
                    true,
                    Some(2),
                    None,
                )),
            ])),
        });
        let routes = NativeRoutes::with_store(store);
        for _ in 0..3 {
            routes.query("test.read", Map::new()).await.unwrap_err();
            let health = routes.storage_health_snapshot();
            assert_eq!(health["ready"], true);
            assert_eq!(health["state"], "ready");
            assert_eq!(health["unavailable_since"], 0);
        }
    }

    #[tokio::test]
    async fn scoped_task_wakes_only_notify_matching_conversation_and_global_none_wakes_all() {
        let conv_a = Arc::new(tokio::sync::Notify::new());
        let conv_b = Arc::new(tokio::sync::Notify::new());
        let unscoped = Arc::new(tokio::sync::Notify::new());
        let other_owner = Arc::new(tokio::sync::Notify::new());

        register_scoped_task_notifier(7001, "conv-a", &conv_a);
        register_scoped_task_notifier(7001, "conv-b", &conv_b);
        register_scoped_task_notifier(7001, "", &unscoped);
        register_scoped_task_notifier(7002, "conv-a", &other_owner);

        {
            let fut_a = conv_a.notified();
            let fut_b = conv_b.notified();
            let fut_unscoped = unscoped.notified();
            let fut_other = other_owner.notified();
            tokio::pin!(fut_a);
            tokio::pin!(fut_b);
            tokio::pin!(fut_unscoped);
            tokio::pin!(fut_other);
            fut_a.as_mut().enable();
            fut_b.as_mut().enable();
            fut_unscoped.as_mut().enable();
            fut_other.as_mut().enable();

            // Commit on (7001, "conv-a") wakes conv-a and owner 7001's unscoped task,
            // NOT conv-b and NOT owner 7002's conv-a.
            wake_task_streams_for_scopes(Some(&[(7001, "conv-a".to_owned())]));

            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut_a)
                    .await
                    .is_ok(),
                "matching (owner, conv_id) stream must wake"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut_unscoped)
                    .await
                    .is_ok(),
                "unscoped task for matching owner must wake"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut fut_b)
                    .await
                    .is_err(),
                "unrelated conversation stream must NOT wake"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut fut_other)
                    .await
                    .is_err(),
                "other owner's stream must NOT wake"
            );
        }

        drop(conv_a);
        drop(conv_b);
        drop(unscoped);
        drop(other_owner);
        prune_scoped_task_notifier(7001, "conv-a");
        prune_scoped_task_notifier(7001, "conv-b");
        prune_scoped_task_notifier(7001, "");
        prune_scoped_task_notifier(7002, "conv-a");
    }

    #[tokio::test]
    async fn owner_route_health_isolates_owners_tenants_and_hydrates_multiday_resets() {
        use std::collections::HashMap;
        use tofu_model_routing::health::HealthTarget;
        use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

        struct LedgerStore {
            records: Mutex<HashMap<(String, String), Value>>,
        }

        impl ApiStoragePort for LedgerStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.get" {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    if let Some(val) = self.records.lock().unwrap().get(&(ns.clone(), key.clone()))
                    {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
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
                Ok(json!({ "ok": true }))
            }
        }

        let now_ms = u64::try_from(now_millis()).unwrap_or(0);
        let now_s = (now_ms as f64) / 1000.0;
        let reset_ms = (now_ms as i64) + 5 * 86_400_000;
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openai", "cred_api", ""),
            "monthly quota exhausted",
            Some(reset_ms),
            now_ms as i64,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("oauth_codex", "shared_oauth", "acct_a"),
            "account quota exhausted",
            Some(reset_ms),
            now_ms as i64,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("local_cli:opencode", "cred_cli", ""),
            "cli quota exhausted",
            Some(reset_ms),
            now_ms as i64,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id(
                "sub_credit_antigravity",
                "cred_temp_spend_cap",
                "",
            ),
            "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.",
            Some(reset_ms),
            now_ms as i64,
        );

        let store = Arc::new(LedgerStore {
            records: Mutex::new(HashMap::from([(
                (
                    SUPPLY_HEALTH_NAMESPACE.to_owned(),
                    SupplyHealthLedger::storage_key(1),
                ),
                serde_json::to_value(&ledger).unwrap(),
            )])),
        });

        // Fresh NativeRoutes (simulating restart) hydrates durable multi-day resets for owner 1 only.
        let routes = NativeRoutes::with_store(store.clone());
        let target_api = HealthTarget::new("credential", "cred_api", "");
        let target_shared = HealthTarget::new("credential", "shared_oauth", "");
        let target_acct_a = HealthTarget::new("subscription_account", "acct_a", "oauth_codex");
        let target_acct_b = HealthTarget::new("subscription_account", "acct_b", "oauth_codex");
        let target_cli = HealthTarget::new("credential", "cred_cli", "");
        let target_transient = HealthTarget::new("deployment", "dep_x", "");

        let mut h_owner1 = routes.route_health_for_owner(1, "t1").await;
        // Survives well past the old flat 300s TTL and the 3600s transient window.
        assert!(
            h_owner1
                .candidate_state("openai", "", "", "cred_api", "", now_s + 301.0)
                .0
        );
        assert!(
            h_owner1
                .candidate_state("openai", "", "", "cred_api", "", now_s + 4.0 * 86_400.0)
                .0
        );
        assert!(!h_owner1.target_unavailable(&target_shared, now_s + 301.0));
        assert!(h_owner1.target_unavailable(&target_acct_a, now_s + 4.0 * 86_400.0));
        assert!(!h_owner1.target_unavailable(&target_acct_b, now_s + 301.0));
        assert!(h_owner1.target_unavailable(&target_cli, now_s + 4.0 * 86_400.0));
        let target_temp_spend_cap = HealthTarget::new("credential", "cred_temp_spend_cap", "");
        assert!(
            !h_owner1.target_unavailable(&target_temp_spend_cap, now_s),
            "stale misclassified temporary spend-cap rate-limit ledger row must not hydrate as unavailable"
        );
        // Recovers once the exact reset timestamp elapses.
        assert!(
            !h_owner1
                .candidate_state(
                    "openai",
                    "",
                    "",
                    "cred_api",
                    "",
                    now_s + 5.0 * 86_400.0 + 1.0,
                )
                .0
        );

        let h_owner2 = routes.route_health_for_owner(2, "t1").await;
        assert!(!h_owner2.target_unavailable(&target_api, now_s));

        // Transient failure isolation across owner and tenant boundaries.
        routes.record_route_failure("t1", 1, target_transient.clone(), "deployment", None, now_s);
        assert!(routes
            .route_health_for_owner(1, "t1")
            .await
            .target_unavailable(&target_transient, now_s));
        assert!(!routes
            .route_health_for_owner(2, "t1")
            .await
            .target_unavailable(&target_transient, now_s));
        assert!(!routes
            .route_health_for_owner(1, "t2")
            .await
            .target_unavailable(&target_transient, now_s));
        routes.record_route_success("t1", 1, "openai", "dep_x", "", "", "");
        assert!(!routes
            .route_health_for_owner(1, "t1")
            .await
            .target_unavailable(&target_transient, now_s));

        // Resetting durable ledger takes effect immediately with no stale TTL.
        ledger.reset(None, reset_ms);
        store.records.lock().unwrap().insert(
            (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(1),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        assert!(!routes
            .route_health_for_owner(1, "t1")
            .await
            .target_unavailable(&target_api, now_s));

        // Bounded evict-only retention evicts the oldest owner entry beyond capacity.
        let mut bounded = OwnerRouteHealth::default();
        for owner in 1..=(ROUTE_HEALTH_MAX_OWNERS as i64 + 1) {
            bounded.record_failure(
                "t1",
                owner,
                target_transient.clone(),
                "deployment",
                None,
                now_s,
            );
        }
        assert_eq!(bounded.tables.len(), ROUTE_HEALTH_MAX_OWNERS);
        assert!(!bounded.target_unavailable_for_owner("t1", 1, &target_transient, now_s));
        assert!(bounded.target_unavailable_for_owner(
            "t1",
            ROUTE_HEALTH_MAX_OWNERS as i64 + 1,
            &target_transient,
            now_s,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tofu_resource_fabric::supply::{
        SupplyHealthLedger, SupplyHealthStatus, SUPPLY_HEALTH_NAMESPACE,
    };

    #[test]
    fn parse_credential_supply_id_preserves_local_cli_vendor_and_account() {
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity:c1:"),
            Some(("local_cli:antigravity", "c1", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:"),
            Some(("openai", "c2", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:oauth_codex:shared:acct-1"),
            Some(("oauth_codex", "shared", "acct-1"))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("opencode:gpt-free"),
            None
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity"),
            None
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred::c1:"),
            None
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli::c1:"),
            None
        );
    }

    #[tokio::test]
    async fn persist_owner_supply_quota_exhausted_retries_cas_and_preserves_siblings() {
        struct ConflictOnceStore {
            record: Mutex<Option<(u64, Value)>>,
            fail_first_put: AtomicBool,
            fail_reads: AtomicBool,
            put_attempts: AtomicUsize,
            now_ms: i64,
        }

        impl ApiStoragePort for ConflictOnceStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if self.fail_reads.load(Ordering::SeqCst) {
                    return Err(RouteStorageError::new(
                        "database_unavailable",
                        "boom",
                        true,
                        None,
                        None,
                    ));
                }
                assert_eq!(operation, "record.get");
                assert_eq!(payload["namespace"], SUPPLY_HEALTH_NAMESPACE);
                assert_eq!(payload["user_id"], 7);
                if let Some((ver, val)) = self.record.lock().unwrap().clone() {
                    Ok(json!({
                        "namespace": SUPPLY_HEALTH_NAMESPACE,
                        "key": payload["key"],
                        "value": val,
                        "version": ver,
                    }))
                } else {
                    Ok(Value::Null)
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "record.put");
                assert!(command_id.is_some());
                self.put_attempts.fetch_add(1, Ordering::SeqCst);
                let mut guard = self.record.lock().unwrap();
                if self.fail_first_put.swap(false, Ordering::SeqCst) {
                    let mut concurrent = SupplyHealthLedger::default();
                    concurrent.record_quota_exhausted_until(
                        SupplyHealthLedger::credential_supply_id("other", "cred_other", ""),
                        "concurrent",
                        Some(self.now_ms + 120_000),
                        self.now_ms,
                    );
                    *guard = Some((1, serde_json::to_value(&concurrent).unwrap()));
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "stale version",
                        true,
                        None,
                        None,
                    ));
                }
                let current = guard.as_ref().map_or(0, |(v, _)| *v);
                assert_eq!(payload["expected_version"].as_u64(), Some(current));
                *guard = Some((current + 1, payload["value"].clone()));
                Ok(json!({ "ok": true, "version": current + 1 }))
            }
        }

        let now_ms = 1_800_000_000_000_i64;
        let raw_store = Arc::new(ConflictOnceStore {
            record: Mutex::new(None),
            fail_first_put: AtomicBool::new(true),
            fail_reads: AtomicBool::new(false),
            put_attempts: AtomicUsize::new(0),
            now_ms,
        });
        let store: Arc<dyn ApiStoragePort> = raw_store.clone();

        // Guard rails: invalid owner / empty supply_id do not issue writes.
        persist_owner_supply_quota_exhausted(&store, 0, "cred:a:b:", "x", None, now_ms).await;
        persist_owner_supply_quota_exhausted(&store, -1, "cred:a:b:", "x", None, now_ms).await;
        persist_owner_supply_quota_exhausted(&store, 7, "   ", "x", None, now_ms).await;
        assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 0);

        // First put conflicts with a concurrent writer; retry merges both entries.
        let target_id = SupplyHealthLedger::credential_supply_id("prov_a", "cred_a", "");
        persist_owner_supply_quota_exhausted(
            &store,
            7,
            &target_id,
            "insufficient_quota",
            None,
            now_ms,
        )
        .await;
        assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 2);
        let (ver, val) = raw_store.record.lock().unwrap().clone().unwrap();
        assert_eq!(ver, 2);
        let ledger: SupplyHealthLedger = serde_json::from_value(val).unwrap();
        assert_eq!(
            ledger.entries[&target_id].status,
            SupplyHealthStatus::Exhausted
        );
        assert!(ledger
            .entries
            .contains_key(&SupplyHealthLedger::credential_supply_id(
                "other",
                "cred_other",
                ""
            )));

        // Unreadable existing row must abort without overwriting.
        raw_store.fail_reads.store(true, Ordering::SeqCst);
        persist_owner_supply_quota_exhausted(&store, 7, "cred:c:d:", "x", None, now_ms).await;
        assert_eq!(raw_store.put_attempts.load(Ordering::SeqCst), 2);
    }
}
