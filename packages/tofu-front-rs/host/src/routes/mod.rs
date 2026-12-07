//! Native Rust HTTP domain router for `tofu-front-host` (Phase 1 + Phase 5
//! Strangler Highway).
//!
//! Responsibility: mount native Rust API v4 domain handlers directly inside
//! [`FrontHost`](crate::FrontHost) AFTER [`AuthGate`](crate::storage_auth::AuthGate)
//! and BEFORE [`FrontHost::proxy`], backed by the shared
//! [`StorageV2Client`](tofu_storage_client::StorageV2Client). Every Phase 5
//! domain cutover registers its module in [`NativeRoutes::handle`] without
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

pub mod activity;
pub mod adapter;
pub mod agents;
pub mod artifacts;
pub mod audio;
pub mod auth_sources;
pub mod automations;
pub mod billing;
pub mod browser;
pub mod capabilities;
pub mod channels;
pub mod client_support;
pub mod colab;
pub mod resource_endpoint_probe;
pub mod resource_oci_runtime;
mod response_surfaces;
pub mod compat_llm;
pub mod config_surface;
pub mod conversations;
pub mod conversations_ext;
pub mod credentials;
pub mod daily_report;
pub mod database_panel;
pub(crate) mod deflate;
pub mod devices;
#[cfg(unix)]
pub(crate) mod desktop_workspace;
pub mod dispatch;
pub mod execution;
pub(crate) mod fernet;
pub mod folders;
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
pub mod media;
mod media_document_upload;
pub mod memory;
pub mod meta;
pub mod mobile;
pub mod model_intelligence;
pub mod model_routing;
pub mod motion;
pub(crate) mod multipart;
pub mod myday;
pub mod non_v4;
pub mod oauth;
pub mod oauth_accounts;
pub mod oauth_reachability;
pub mod plan_quota_network;
mod oauth_codex_store;
mod oauth_device;
pub mod oauth_ext;
pub mod optimizer;
pub mod orchestrations;
pub mod orchestrations_ext;
pub mod pages;
pub mod paper;
pub mod paper_builds_ext;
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
mod trading_replay_jobs;
mod trading_replays;
mod trading_sim_archive;
mod trading_strategy_archive;
mod trading_transactions;
pub mod paper_pipeline;
pub mod pricing;
pub mod project_workspace;
pub mod projects;
pub mod proof;
pub mod providers;
pub mod providers_ext;
pub mod research;
pub mod research_ext;
pub mod router;
pub(crate) mod rsa2;
pub mod scheduler;
pub mod server_config;
pub mod site_packs;
pub mod skills;
pub mod slides;
pub mod swarm;
pub mod tasks;
pub mod translate;
pub mod translate_agents_ext;
mod review_fact_bindings;
pub mod turn_review;
pub mod update;
pub mod uploads;
pub mod usage;
pub mod user_context;
pub mod users;
pub mod video_upload;
pub mod webhooks;

use crate::auth::AuthContext;
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::conversation_sse::ConversationWakeBroker;
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    RETRY_AFTER,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_front_push::hub::PushHub;
use tofu_storage_client::{StorageError, StorageV2Client};

const VERSION_FILE: &str = include_str!("../../../../../VERSION");
const SQL_FRAME_TOO_LARGE_MESSAGE: &str = "response frame exceeds maximum size";

/// Typed storage failure surfaced by [`ApiStoragePort`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteStorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub operation_id: Option<String>,
}

impl RouteStorageError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        retry_after_ms: Option<u64>,
        operation_id: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            retry_after_ms,
            operation_id,
        }
    }

    pub fn from_storage_error(error: StorageError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            retry_after_ms: error.retry_after_ms,
            operation_id: (!error.operation_id.is_empty()).then_some(error.operation_id),
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:http_status_for_storage_error`.
    pub fn http_status(&self) -> StatusCode {
        match self.code.as_str() {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_unsupported" => StatusCode::UNPROCESSABLE_ENTITY,
            "storage_payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "database_conflict"
            | "conversation_authority_conflict"
            | "turn_projection_stale"
            | "turn_in_progress"
            | "turn_parent_invalid"
            | "turn_lane_advanced"
            | "turn_superseded_by_human"
            | "turn_later_turns_unacknowledged"
            | "turn_later_turns_changed" => StatusCode::CONFLICT,
            "database_busy" | "database_unavailable" | "database_timeout" => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:is_resource_bound_refusal`.
    pub fn is_resource_bound_refusal(&self) -> bool {
        self.code == "database_resource_exhausted"
            || (self.code == "database_unavailable"
                && self.message == "database_resource_exhausted")
            || (self.code == "database_protocol_error"
                && self.message.contains(SQL_FRAME_TOO_LARGE_MESSAGE))
    }
}

/// Storage port backing native HTTP domain routes. Production uses
/// [`StorageV2ApiPort`] over the host's shared `StorageV2Client`; tests inject
/// deterministic in-memory stores.
pub trait ApiStoragePort: Send + Sync {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        None
    }

    fn bound_tenant_id(&self) -> Option<u64> {
        None
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        None
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError>;

    fn query_many(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        payloads
            .iter()
            .map(|payload| self.query(operation, payload))
            .collect()
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError>;
}

struct StorageV2ApiPort {
    client: Arc<StorageV2Client>,
}

impl ApiStoragePort for StorageV2ApiPort {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        (self.client.backend() == tofu_storage_client::StorageBackend::Sqlite)
            .then(|| self.client.owner_id())
    }

    fn bound_tenant_id(&self) -> Option<u64> {
        self.client.tenant_id()
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        if self.client.backend() == tofu_storage_client::StorageBackend::TofuDb {
            self.client.tenant_id()
        } else {
            None
        }
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .query(operation, Some(payload), None, None)
            .map_err(RouteStorageError::from_storage_error)
    }

    fn query_many(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        let requests: Vec<_> = payloads
            .into_iter()
            .map(|payload| (operation.to_owned(), Some(payload)))
            .collect();
        self.client
            .query_many(&requests, None)
            .into_iter()
            .map(|result| result.map_err(RouteStorageError::from_storage_error))
            .collect()
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .command(operation, Some(payload), command_id, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

const DESKTOP_POLL_LIVENESS_WINDOW_MS: u64 = 30_000;
const MCP_ACTIVITY_LIVENESS_WINDOW_MS: u64 = 300_000;
const PROBE_CELLS_START_WINDOW_MS: u64 = 300_000;
const OAUTH_FLOW_LIVENESS_WINDOW_MS: u64 = 1_800_000;
const PAPER_TASK_LIVENESS_WINDOW_MS: u64 = 3_600_000;
const PAPER_RECOMMEND_LIVENESS_WINDOW_MS: u64 = 600_000;

/// Native Rust HTTP domain router attached to [`FrontHost`](crate::FrontHost).
fn paper_build_instance() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    format!(
        "{}-{}-{}",
        std::process::id(),
        now_millis(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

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
    oauth_reachability: Option<Arc<dyn oauth_reachability::OAuthReachability>>,
    plan_quota_network: Option<Arc<dyn plan_quota_network::PlanQuotaNetwork>>,
    resource_endpoint_probe: Option<Arc<dyn resource_endpoint_probe::ResourceEndpointProbe>>,
    oauth_device: oauth_device::Flights,
    antigravity_installer: Option<Arc<oauth::AntigravityInstaller>>,
    resource_oci_runtime: Option<Arc<dyn resource_oci_runtime::OciRuntime>>,
    last_mcp_activity_ms: AtomicU64,
    last_daily_report_generate_ms: AtomicU64,
    myday_decompositions: myday::decomposition::Flights,
    last_probe_cells_start_ms: AtomicU64,
    last_vlm_parse_start_ms: AtomicU64,
    last_oauth_accounts_cmd_ms: AtomicU64,
    last_db_migration_mutation_ms: AtomicU64,
    last_paper_translate_start_ms: AtomicU64,
    last_paper_report_start_ms: AtomicU64,
    last_paper_podcast_start_ms: AtomicU64,
    last_paper_qa_start_ms: AtomicU64,
    last_paper_recommend_start_ms: AtomicU64,
    last_paper_deepen_start_ms: AtomicU64,
    last_motion_start_ms: AtomicU64,
    last_orch_run_start_ms: AtomicU64,
    last_execution_activity_ms: AtomicU64,
    last_proxied_api_traffic_ms: AtomicU64,
    push_hub: Option<Arc<PushHub>>,
    wake_broker: Option<Arc<ConversationWakeBroker>>,
    office_reports: router::OfficeReports,
    browser_bridge: Option<Arc<dyn tofu_browser::bridge::BridgePort>>,
    motion_subtitle_tasks: Option<Arc<dyn motion::SubtitleTaskPort>>,
    presentation_page_html: Option<Arc<artifacts::PresentationPageHtml>>,
    slide_template_import: Option<Arc<slides::TemplateImport>>,
    slide_page_inventory: Option<Arc<slides::PageInventory>>,
    slide_page_html: Option<Arc<slides::PageHtml>>,
    slide_page_patch: Option<Arc<slides::PatchPage>>,
    orchestration_replay: orchestrations_ext::CompletedReplays,
    task_execution: Option<execution::SharedTaskExecutionPort>,
    wechat_login_network: Option<Arc<dyn channels::wechat::WeChatNetwork>>,
    paper_build_instance: String,
    active_paper_builds: paper_builds_ext::ActivePaperBuilds,
    /// Wake hint for paper-build task settlement. The durable task record in
    /// `paper.build.task.v1` remains the source of truth; this only lets a
    /// caller wait for "something changed" instead of polling a fixed count.
    paper_build_settlements: Arc<tokio::sync::Notify>,
    dispatch_effects: Option<Arc<dyn crate::project_dispatch_service::DispatchEffectPort>>,
    license_store: OnceLock<Arc<tofu_licensing::LicenseStore>>,
}

#[derive(Clone)]
struct RouteStore(Arc<dyn ApiStoragePort>);

impl RouteStore {
    fn bound_tenant_id(&self) -> Option<u64> {
        self.0.bound_tenant_id()
    }

    fn bound_sqlite_owner(&self) -> Option<u64> {
        self.0.bound_sqlite_owner()
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        self.0.bound_tofudb_tenant()
    }

    async fn query(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || store.query(operation, &payload))
            .await
            .map_err(|error| {
                RouteStorageError::new(
                    "database_unavailable",
                    format!("storage worker task failed: {error}"),
                    true,
                    Some(100),
                    None,
                )
            })?
    }

    async fn command(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            store.command(operation, &payload, command_id.as_deref())
        })
        .await
        .map_err(|error| {
            RouteStorageError::new(
                "database_unavailable",
                format!("storage worker task failed: {error}"),
                true,
                Some(100),
                None,
            )
        })?
    }
}

impl NativeRoutes {
    pub fn with_storage_client(client: Arc<StorageV2Client>) -> Arc<Self> {
        Self::with_store(Arc::new(StorageV2ApiPort { client }))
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
            oauth_reachability: None,
            plan_quota_network: None,
            resource_endpoint_probe: None,
            oauth_device: oauth_device::Flights::default(),
            antigravity_installer: None,
            resource_oci_runtime: None,
            last_mcp_activity_ms: AtomicU64::new(0),
            last_daily_report_generate_ms: AtomicU64::new(0),
            myday_decompositions: myday::decomposition::Flights::default(),
            last_probe_cells_start_ms: AtomicU64::new(0),
            last_vlm_parse_start_ms: AtomicU64::new(0),
            last_oauth_accounts_cmd_ms: AtomicU64::new(0),
            last_db_migration_mutation_ms: AtomicU64::new(0),
            last_paper_translate_start_ms: AtomicU64::new(0),
            last_paper_report_start_ms: AtomicU64::new(0),
            last_paper_podcast_start_ms: AtomicU64::new(0),
            last_paper_qa_start_ms: AtomicU64::new(0),
            last_paper_recommend_start_ms: AtomicU64::new(0),
            last_paper_deepen_start_ms: AtomicU64::new(0),
            last_motion_start_ms: AtomicU64::new(0),
            last_orch_run_start_ms: AtomicU64::new(0),
            last_execution_activity_ms: AtomicU64::new(0),
            last_proxied_api_traffic_ms: AtomicU64::new(0),
            push_hub: None,
            wake_broker: None,
            office_reports: router::OfficeReports::default(),
            browser_bridge: None,
            motion_subtitle_tasks: None,
            presentation_page_html: None,
            slide_template_import: None,
            slide_page_inventory: None,
            slide_page_html: None,
            slide_page_patch: None,
            orchestration_replay: orchestrations_ext::CompletedReplays::default(),
            task_execution: None,
            wechat_login_network: None,
            paper_build_instance: paper_build_instance(),
            active_paper_builds: paper_builds_ext::ActivePaperBuilds::default(),
            paper_build_settlements: Arc::new(tokio::sync::Notify::new()),
            dispatch_effects: None,
            license_store: OnceLock::new(),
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
        mut self: Arc<Self>, owner: i64, wake: Arc<tokio::sync::Notify>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("the vision queue wake attaches before NativeRoutes is shared")
            .knowledge_enrichment_wake = Some((owner, wake));
        self
    }

    fn knowledge_enrichment_wake(&self, owner: i64) -> Option<&tokio::sync::Notify> {
        self.knowledge_enrichment_wake.as_ref()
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

    /// Attach the native conversation SSE wake broker so native conversation
    /// mutations immediately wake active `/api/v4/conversation-events` streams.
    pub fn with_wake_broker(mut self: Arc<Self>, broker: Arc<ConversationWakeBroker>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("wake broker attaches before NativeRoutes is shared")
            .wake_broker = Some(broker);
        self
    }

    /// Project Office report facts from the existing conversation commit watch.
    pub(crate) fn observe_office_reports(self: &Arc<Self>, sse: &Arc<crate::conversation_sse::ConversationSse>) {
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

    pub fn with_browser_bridge(mut self: Arc<Self>, bridge: Arc<dyn tofu_browser::bridge::BridgePort>) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("browser bridge attaches before routes are shared").browser_bridge = Some(bridge);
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

    pub fn with_colab_transport(mut self: Arc<Self>, transport: Arc<dyn colab::ColabTransport>) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("Colab transport attaches before routes are shared")
            .colab_transport = Some(transport);
        self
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
        store: Arc<tofu_licensing::LicenseStore>,
    ) -> Arc<Self> {
        let _ = self.license_store.set(store);
        self
    }

    pub(crate) fn license_store(&self) -> &Arc<tofu_licensing::LicenseStore> {
        self.license_store
            .get_or_init(|| Arc::new(tofu_licensing::LicenseStore::from_env(self.data_dir())))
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
        self.logs_dir_override.clone().unwrap_or_else(|| {
            let data = self.data_dir();
            data.parent().unwrap_or_else(|| Path::new(".")).join("logs")
        })
    }

    pub(crate) fn uploads_dir(&self) -> PathBuf {
        self.uploads_dir_override.clone().unwrap_or_else(|| {
            let data = self.data_dir();
            data.parent()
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

    /// Record that a desktop bridge long-poll (`POST /api/desktop/poll`) was
    /// proxied to Python, activating the live-presence proxy window for
    /// `/devices/permissions`, `/desktop/nodes`, and `/desktop/devices`.
    pub fn note_desktop_poll(&self) {
        self.last_desktop_poll_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_desktop_poll(&self) -> bool {
        let last = self.last_desktop_poll_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= DESKTOP_POLL_LIVENESS_WINDOW_MS
    }

    pub fn note_mcp_bridge_activity(&self) {
        self.last_mcp_activity_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_mcp_activity(&self) -> bool {
        let last = self.last_mcp_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= MCP_ACTIVITY_LIVENESS_WINDOW_MS
    }

    pub fn note_daily_report_generate(&self) {
        self.last_daily_report_generate_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub fn note_probe_cells_start(&self) {
        self.last_probe_cells_start_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_probe_cells_start(&self) -> bool {
        let last = self.last_probe_cells_start_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= PROBE_CELLS_START_WINDOW_MS
    }

    pub(crate) fn has_ever_seen_desktop_poll(&self) -> bool {
        self.last_desktop_poll_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_vlm_parse_start(&self) {
        self.last_vlm_parse_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub fn note_oauth_accounts_command(&self) {
        self.last_oauth_accounts_cmd_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_oauth_accounts_command(&self) -> bool {
        let last = self.last_oauth_accounts_cmd_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        (now_millis().max(0) as u64).saturating_sub(last) <= OAUTH_FLOW_LIVENESS_WINDOW_MS
    }

    pub fn note_database_migration_mutation(&self) {
        self.last_db_migration_mutation_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_database_migration_mutation(&self) -> bool {
        self.last_db_migration_mutation_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_paper_translate_start(&self) {
        self.last_paper_translate_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_translate_start(&self) -> bool {
        let last = self.last_paper_translate_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_report_start(&self) {
        self.last_paper_report_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_report_start(&self) -> bool {
        let last = self.last_paper_report_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_podcast_start(&self) {
        self.last_paper_podcast_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_podcast_start(&self) -> bool {
        let last = self.last_paper_podcast_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_qa_start(&self) {
        self.last_paper_qa_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_qa_start(&self) -> bool {
        let last = self.last_paper_qa_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_recommend_start(&self) {
        self.last_paper_recommend_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_recommend_start(&self) -> bool {
        let last = self.last_paper_recommend_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last)
                <= PAPER_RECOMMEND_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_deepen_start(&self) {
        self.last_paper_deepen_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_deepen_start(&self) -> bool {
        let last = self.last_paper_deepen_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_motion_start(&self) {
        self.last_motion_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_motion_start(&self) -> bool {
        let last = self.last_motion_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_orch_run_start(&self) {
        self.last_orch_run_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_orch_run_start(&self) -> bool {
        let last = self.last_orch_run_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_execution_activity(&self) {
        self.last_execution_activity_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_execution_activity(&self) -> bool {
        self.last_execution_activity_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_proxied_api_traffic(&self) {
        self.last_proxied_api_traffic_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_proxied_api_traffic(&self) -> bool {
        self.last_proxied_api_traffic_ms.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn notify_devices_changed(&self, owner_user_id: i64) {
        if let Some(hub) = &self.push_hub {
            let rev = now_millis();
            let text = format!(
                "{{\"type\":\"devices.changed\",\"userId\":{owner_user_id},\"rev\":{rev},\"channel\":\"notify\",\"taskId\":\"__devices__\"}}"
            );
            hub.deliver(
                "notify",
                "__devices__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    pub(crate) fn notify_model_routing_changed(&self, owner_user_id: i64) {
        if let Some(hub) = &self.push_hub {
            let rev = now_millis();
            let text = format!(
                "{{\"type\":\"model_routing.changed\",\"userId\":{owner_user_id},\"rev\":{rev},\"channel\":\"notify\",\"taskId\":\"__model_routing__\"}}"
            );
            hub.deliver(
                "notify",
                "__model_routing__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    /// Best-effort push wake + SSE wake after a committed conversation mutation
    /// (mirrors `lib/conversations/change_notifications.py:notify_conv_changed`).
    pub(crate) fn notify_conv_changed(
        &self,
        owner_user_id: i64,
        conv_id: &str,
        rev: Option<i64>,
        deleted: bool,
    ) {
        if let Some(broker) = &self.wake_broker {
            broker.wake(owner_user_id, conv_id, None);
        }
        if let Some(hub) = &self.push_hub {
            let kind = if deleted {
                "conv_deleted"
            } else {
                "conv_changed"
            };
            if let (Ok(kind_json), Ok(conv_json)) =
                (serde_json::to_string(kind), serde_json::to_string(conv_id))
            {
                let text = match rev {
                    Some(r) => format!(
                        "{{\"type\":{kind_json},\"convId\":{conv_json},\"userId\":{owner_user_id},\"rev\":{r},\"channel\":\"notify\",\"taskId\":{conv_json}}}"
                    ),
                    None => format!(
                        "{{\"type\":{kind_json},\"convId\":{conv_json},\"userId\":{owner_user_id},\"channel\":\"notify\",\"taskId\":{conv_json}}}"
                    ),
                };
                hub.deliver(
                    "notify",
                    conv_id,
                    &owner_user_id.to_string(),
                    None,
                    Arc::from(text),
                );
            }
        }
    }

    /// Best-effort push wake on the `"project"` channel
    /// (mirrors `lib/conversations/project_identity.py:project_channel_key` + `push_event`).
    pub(crate) fn notify_project_push(
        &self,
        owner_user_id: i64,
        project_key: &str,
        payload: &Value,
    ) {
        let Some(hub) = &self.push_hub else {
            return;
        };
        let task_key = project_channel_key(project_key);
        if task_key.is_empty() {
            return;
        }
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        obj.entry("channel".to_owned())
            .or_insert_with(|| Value::String("project".to_owned()));
        obj.entry("taskId".to_owned())
            .or_insert_with(|| Value::String(task_key.clone()));
        let Ok(text) = serde_json::to_string(&Value::Object(obj)) else {
            return;
        };
        hub.deliver(
            "project",
            &task_key,
            &owner_user_id.to_string(),
            None,
            Arc::from(text),
        );
    }

    /// Best-effort push wake after a committed folder mutation
    /// (mirrors `routes/api_v1/folders.py:_notify_folders_changed`).
    pub(crate) fn notify_folders_changed(
        &self,
        owner_user_id: i64,
        deleted_folder_id: Option<&str>,
    ) {
        if let Some(hub) = &self.push_hub {
            let text = match deleted_folder_id {
                Some(fid) => {
                    let Ok(fid_json) = serde_json::to_string(fid) else {
                        return;
                    };
                    format!(
                        "{{\"type\":\"folders_changed\",\"userId\":{owner_user_id},\"deletedFolderId\":{fid_json},\"channel\":\"notify\",\"taskId\":\"__folders__\"}}"
                    )
                }
                None => format!(
                    "{{\"type\":\"folders_changed\",\"userId\":{owner_user_id},\"channel\":\"notify\",\"taskId\":\"__folders__\"}}"
                ),
            };
            hub.deliver(
                "notify",
                "__folders__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    pub(crate) fn store_arc(&self) -> Arc<dyn ApiStoragePort> {
        Arc::clone(&self.store.0)
    }

    pub(crate) fn push_hub(&self) -> Option<&Arc<PushHub>> {
        self.push_hub.as_ref()
    }

    fn route_store(&self) -> &RouteStore {
        &self.store
    }

    pub(crate) async fn query(
        &self, operation: &'static str, payload: Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.store.query(operation, payload).await
    }

    pub(crate) async fn query_many(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        let store = Arc::clone(&self.store.0);
        tokio::task::spawn_blocking(move || store.query_many(operation, payloads))
            .await
            .map_err(|error| {
                RouteStorageError::new(
                    "database_unavailable",
                    format!("storage worker task failed: {error}"),
                    true,
                    Some(100),
                    None,
                )
            })?
    }

    pub(crate) async fn command(
        &self, operation: &'static str, payload: Map<String, Value>, command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let queue_owner = matches!(operation,
            "knowledge.settings.patch" | "knowledge.document.create" | "knowledge.document.replace"
                | "knowledge.document.patch" | "model_routing.commit"
        ).then(|| payload.get("user_id").or_else(|| payload.get("owner_user_id")))
            .flatten().and_then(Value::as_i64);
        let result = self.store.command(operation, payload, command_id).await?;
        if let Some(wake) = queue_owner.and_then(|owner| self.knowledge_enrichment_wake(owner)) {
            wake.notify_one();
        }
        Ok(result)
    }

    /// Maximum request body bytes collected for a claimed mutation route.
    /// Multipart uploads have a 32 MiB ceiling. Bridge polls include their
    /// protocol payload budgets in addition to ordinary JSON framing.
    pub fn max_mutation_body_bytes(&self, method: &Method, path: &str) -> usize {
        if *method == Method::POST && path == "/api/browser/poll" {
            return tofu_browser::bridge::MAX_POLL_BODY_BYTES;
        }
        if *method == Method::POST && path == "/api/desktop/poll" {
            return crate::MAX_NATIVE_JSON_BODY_BYTES
                + tofu_desktop::config::poll_output_byte_budget();
        }
        if (*method == Method::POST
            && matches!(
                path,
                "/api/v4/media/attachments"
                    | "/api/v4/media/attachments/archive"
                    | "/api/v4/knowledge/documents"
                    | "/api/v4/skills/install"
                    | "/api/v4/slides/import-template"
                    | "/api/v4/project/upload"
                    | "/api/v4/project/upload-archive"
                    | "/api/v4/audio/transcribe"
                    | "/api/paper/upload"
                    | "/api/images/upload"
                    | "/api/pdf/parse"
                    | "/api/pdf/vlm-parse"
                    | "/api/doc/parse"
                    | "/api/translate/pptx"
            ))
            || (*method == Method::PUT
                && path.starts_with("/api/browser/file-transfers/")
                && path.contains("/chunks/"))
        {
            32 * 1024 * 1024
        } else {
            crate::MAX_NATIVE_JSON_BODY_BYTES
        }
    }

    /// Whether `NativeRoutes` owns this non-GET/HEAD mutation path natively.
    ///
    /// Only claimed mutation paths have their JSON body collected by
    /// [`FrontHost::handle`](crate::FrontHost::handle); every other mutation
    /// keeps streaming untouched straight to [`FrontHost::proxy`].
    pub fn claims_mutation(&self, method: &Method, path: &str) -> bool {
        meta::claims_mutation(method, path)
            || users::claims_mutation(method, path)
            || credentials::claims_mutation(method, path)
            || folders::claims_mutation(method, path)
            || trading_replay_jobs::claims_mutation(method, path)
            || trading_price_snapshots::claims_mutation(method, path)
            || trading_cash::claims_mutation(method, path)
            || trading_holdings_clear::claims_mutation(method, path)
            || trading_holdings_write::claims_mutation(method, path)
            || memory::claims_mutation(method, path)
            || scheduler::claims_mutation(method, path)
            || conversations::claims_mutation(method, path)
            || conversations_ext::claims_mutation(method, path)
            || tasks::claims_mutation(method, path)
            || project_workspace::claims_mutation(method, path)
            || projects::claims_mutation(method, path)
            || swarm::claims_mutation(method, path)
            || knowledge::claims_mutation(method, path)
            || billing::claims_mutation(method, path)
            || pricing::claims_mutation(method, path)
            || licensing::claims_mutation(method, path)
            || colab::claims_mutation(method, path)
            || devices::claims_mutation(method, path)
            || channels::claims_mutation(method, path)
            || automations::claims_mutation(method, path)
            || orchestrations::claims_mutation(method, path)
            || orchestrations_ext::claims_mutation(method, path)
            || router::claims_mutation(method, path)
            || artifacts::claims_mutation(method, path)
            || paper::claims_mutation(method, path)
            || paper_builds_ext::claims_mutation(method, path)
            || paper_pipeline::claims_mutation(method, path)
            || myday::claims_mutation(method, path)
            || optimizer::claims_mutation(method, path)
            || daily_report::claims_mutation(method, path)
            || webhooks::claims_mutation(method, path)
            || browser::claims_mutation(method, path)
            || oauth::claims_mutation(method, path)
            || oauth_ext::claims_mutation(method, path)
            || slides::claims_mutation(method, path)
            || motion::claims_mutation(method, path)
            || media::claims_mutation(method, path)
            || video_upload::is_video_upload_path(method, path)
            || audio::claims_mutation(method, path)
            || llm_live::claims_mutation(method, path)
            || mobile::claims_mutation(method, path)
            || config_surface::claims_mutation(method, path)
            || server_config::claims_mutation(method, path)
            || database_panel::claims_mutation(method, path)
            || logs::claims_mutation(method, path)
            || skills::claims_mutation(method, path)
            || capabilities::claims_mutation(method, path)
            || site_packs::claims_mutation(method, path)
            || auth_sources::claims_mutation(method, path)
            || mcp::claims_mutation(method, path)
            || mcp_media_ext::claims_mutation(method, path)
            || client_support::claims_mutation(method, path)
            || turn_review::claims_mutation(method, path)
            || proof::claims_mutation(method, path)
            || providers::claims_mutation(method, path)
            || providers_ext::claims_mutation(method, path)
            || research_ext::claims_mutation(method, path)
            || agents::claims_mutation(method, path)
            || translate_agents_ext::claims_mutation(method, path)
            || user_context::claims_mutation(method, path)
            || model_intelligence::claims_mutation(method, path)
            || update::claims_mutation(method, path)
            || dispatch::claims_mutation(method, path)
            || adapter::claims_mutation(method, path)
            || uploads::claims_mutation(method, path)
            || compat_llm::claims_mutation(method, path)
            || non_v4::claims_mutation(method, path)
    }

    /// Dispatch a request to the first matching native domain module.
    ///
    /// Returns `None` for any route still owned by the upstream Python
    /// application so [`FrontHost::handle`](crate::FrontHost::handle) proxies
    /// it transparently.
    #[allow(clippy::too_many_arguments)]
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

    #[allow(clippy::too_many_arguments)]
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
            method, path, query, headers, body, peer_ip, principal, request_id, now_millis(),
        )
        .await
    }

    /// Dispatch with the timestamp captured before HTTP authentication and body reads.
    #[allow(clippy::too_many_arguments)]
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
        // Durable roles expose the orchestration ID. Ephemeral role aliases
        // retain the same owner-only scope as their orchestration entry.
        let tenant_labeled = principal.is_some_and(|auth| auth.tenant_id.is_some());
        if orchestrations_ext::task_alias_id(path).is_some_and(|task| {
            orchestrations_ext::hides_text_role_task_alias(&task, tenant_labeled)
                || (tenant_labeled && tofu_contracts::headless_client_sqlite::is_task_id(&task))
        }) {
            return Some(v4_not_found(method, "Task not found", path, request_id));
        }
        if let Some(response) = pages::handle(self, method, path, headers, request_id).await {
            return Some(response);
        }
        if let Some(response) =
            meta::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = users::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            credentials::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            folders::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = memory::handle(
            self, method, path, query, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = user_context::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            scheduler::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            model_routing::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = conversations::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = conversations_ext::handle(
            self, method, path, query, headers, &body, principal, request_id, request_started_at_ms,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = tasks::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = project_workspace::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = projects::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            swarm::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = knowledge::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = billing::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = licensing::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = colab::handle(self, method, path, query, principal, request_id).await {
            return Some(response);
        }
        if let Some(response) = devices::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = channels::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = automations::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            orchestrations_ext::poll_completed(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = orchestrations::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            orchestrations_ext::handle(self, method, path, headers, &body, principal, request_id)
                .await
        {
            return Some(response);
        }
        if let Some(response) = router::handle(
            self, method, path, query, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = artifacts::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_cash::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_holdings_clear::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_holdings_write::handle(self, method, path, query, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_holdings::handle(self, method, path, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_transactions::handle(self, method, path, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_asset_search::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_market_coverage::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_provider_history::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_nav_history::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_replay_jobs::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_price_snapshots::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_strategy_archive::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_sim_archive::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            trading_replays::handle(self, method, path, query, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = paper::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            paper_builds_ext::handle(self, method, path, headers, &body, principal, request_id)
                .await
        {
            return Some(response);
        }
        if let Some(response) =
            myday::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = optimizer::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            daily_report::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            webhooks::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = browser::handle(
            self, method, path, query, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            oauth::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = oauth_ext::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            slides::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = motion::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = media::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = mobile::handle(
            self, method, path, query, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = config_surface::handle(
            self, method, path, query, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = server_config::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = database_panel::handle(
            self, method, path, headers, &body, peer_ip, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            research::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            research_ext::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = logs::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) = skills::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            capabilities::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            uploads::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            translate::handle(self, method, path, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            translate_agents_ext::handle(self, method, path, headers, &body, principal, request_id)
                .await
        {
            return Some(response);
        }
        if let Some(response) = adapter::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            providers::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            providers_ext::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            site_packs::handle(self, method, path, headers, &body, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            auth_sources::handle(self, method, path, query, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = mcp::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            mcp_media_ext::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            client_support::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            turn_review::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            proof::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = agents::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            oauth_accounts::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            usage::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            activity::handle(self, method, path, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            local_serve::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            model_intelligence::handle(self, method, path, headers, &body, principal, request_id)
                .await
        {
            return Some(response);
        }
        if let Some(response) =
            dispatch::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            pricing::handle(self, method, path, headers, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            llm_live::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if video_upload::is_video_upload_path(method, path) {
            return Some(
                video_upload::handle_buffered_video_upload(
                    self, method, path, headers, &body, principal, request_id,
                )
                .await,
            );
        }
        if let Some(response) =
            audio::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) =
            paper_pipeline::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if let Some(response) = update::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        if let Some(response) =
            compat_llm::handle(self, method, path, headers, &body, principal, request_id).await
        {
            return Some(response);
        }
        if *method == Method::POST && path == "/api/desktop/pair" {
            return Some(devices::pairing_redeem::handle(
                self, method, headers, &body, peer_ip, request_id,
            ).await);
        }
        if let Some(response) = non_v4::handle(
            self, method, path, query, headers, &body, principal, request_id,
        )
        .await
        {
            return Some(response);
        }
        None
    }
}

pub(crate) fn is_split_execution() -> bool {
    std::env::var("TOFU_PROCESS_ROLE")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("api"))
}

pub(crate) fn is_personal_deployment() -> bool {
    let mode = std::env::var("TOFU_DEPLOYMENT_MODE").unwrap_or_default();
    let trimmed = mode.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("personal")
}

// ── Shared wire & protocol helpers ────────────────────────────────────

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Cryptographically secure random lowercase hex string (`2 * byte_len` chars)
/// sourced directly from the OS CSPRNG (`/dev/urandom`).
pub(crate) fn random_hex(byte_len: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; byte_len];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|error| format!("CSPRNG unavailable: {error}"))?;
    file.read_exact(&mut bytes)
        .map_err(|error| format!("CSPRNG read failed: {error}"))?;
    Ok(hex::encode(bytes))
}

pub(crate) fn sha256_hex(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    hex::encode(hasher.finalize())
}

/// Pure safe-Rust FIPS 180-4 SHA-1 hex digest (lowercase 40 hex chars).
/// Used for `project_channel_key` (`sha1(normalized_path)[:16]`), matching
/// `lib/conversations/project_identity.py` with zero extra Cargo crates.
pub(crate) fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (idx, word) in w.iter_mut().take(16).enumerate() {
            let off = idx * 4;
            *word =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

/// Mirror `lib/conversations/project_identity.py:project_channel_key`.
pub(crate) fn project_channel_key(project_path: &str) -> String {
    let normalized = normalize_project_path(project_path);
    if normalized.is_empty() {
        return String::new();
    }
    sha1_hex(normalized.as_bytes())[..16].to_owned()
}

/// Percent-encode a string matching Python `urllib.parse.quote(s, safe="")`.
pub(crate) fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Guess MIME type from filename extension (matching Python `mimetypes.guess_type`
/// for common document/media/archive types served by native file routes).
pub(crate) fn guess_mime_type(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "txt" | "log" | "md" | "markdown" | "rst" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" | "jsonl" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "apk" => "application/vnd.android.package-archive",
        "exe" => "application/vnd.microsoft.portable-executable",
        "msi" => "application/x-msi",
        "dmg" => "application/x-apple-diskimage",
        "deb" => "application/vnd.debian.binary-package",
        "rpm" => "application/x-rpm",
        "appimage" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// Serve a local file via `static_http::serve_file_result` with conditional
/// ETag/Last-Modified (`304`) and Range (`206`/`416`) support, attaching extra
/// response headers and returning RFC 7807 `404`/`500` on failure.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_conditional_file(
    method: &Method,
    request_headers: &HeaderMap,
    file: &Path,
    content_type: &str,
    cache_control: &'static str,
    extra_headers: &[(HeaderName, HeaderValue)],
    not_found_detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let ct = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let options = crate::static_http::StaticOptions {
        content_type: Some(ct),
        cache_control,
        is_font: false,
        advertise_accept_ranges: true,
    };
    match crate::static_http::serve_file_result(method, request_headers, file, options).await {
        Ok(mut response) => {
            for (name, value) in extra_headers {
                response.headers_mut().insert(name.clone(), value.clone());
            }
            response
        }
        Err(StatusCode::NOT_FOUND) => v4_not_found(method, not_found_detail, instance, request_id),
        Err(_) => v4_internal_error(method, "Internal server error", instance, request_id),
    }
}

/// Format an HTTP `Content-Disposition: attachment; filename="..."` header
/// sanitized against CR/LF/quote injection.
pub(crate) fn attachment_content_disposition(download_name: &str) -> HeaderValue {
    let safe: String = download_name
        .chars()
        .filter(|&c| {
            c >= ' ' && c != '\x7f' && c != '"' && c != '\\' && c != '/' && c != '\r' && c != '\n'
        })
        .collect();
    let name = if safe.is_empty() {
        "download"
    } else {
        safe.as_str()
    };
    HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// Extract explicit `owner_user_id` from the validated principal.
/// Never falls back to personal user id `1`.
pub(crate) fn require_owner_id(principal: Option<&AuthContext>) -> Option<i64> {
    principal
        .and_then(|context| context.owner_user_id)
        .filter(|owner| *owner > 0)
}

pub(crate) fn tenant_id_str(principal: Option<&AuthContext>) -> String {
    principal
        .and_then(|context| context.tenant_id.as_deref())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

pub(crate) fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key == name {
            return Some(value.into_owned());
        }
    }
    None
}

pub(crate) fn parse_query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    let Some(query) = query else {
        return Vec::new();
    };
    if query.is_empty() {
        return Vec::new();
    }
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

pub(crate) fn is_strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(num) => num.as_i64(),
        _ => None,
    }
}

/// Mirror `lib/conversations/project_identity.py:normalize_project_path`:
/// strip trailing `/` and `\`.
pub(crate) fn normalize_project_path(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).to_owned()
}

/// Resolve symlinks on the longest existing ancestor and append remaining
/// components lexically, matching Python `os.path.realpath` even when leaf
/// directories do not exist yet.
pub(crate) fn resolve_realpath_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut result = canon_parent;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cursor = parent;
    }
    normalized
}

/// Percent-decode a multi-segment path capture (e.g. Flask `<path:thread_key>`),
/// allowing `/` while rejecting empty strings, NUL bytes, and invalid UTF-8.
pub(crate) fn percent_decode_path(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[index + 1])?;
            let lo = hex_nibble(bytes[index + 2])?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

/// Derive a deterministic per-request command id matching
/// `routes/conversations.py:_idempotency_key`.
pub(crate) fn http_idempotency_command_id(
    operation: &str,
    owner_user_id: i64,
    resource_id: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> String {
    let supplied = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
        })
        .or_else(|| (!request_id.is_empty()).then_some(request_id))
        .map(str::to_owned)
        .unwrap_or_else(|| random_hex(16).unwrap_or_else(|_| format!("{}", now_millis())));
    let material = format!("{operation}\0{owner_user_id}\0{resource_id}\0{supplied}");
    format!("http:{}", sha256_hex(material.as_bytes()))
}

fn file_mutex_for(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = resolve_realpath_lexical(path);
    let mut guard = table.lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

#[derive(Debug)]
pub(crate) enum JsonFileError<E> {
    Io(String),
    Corrupt(String),
    Mutator(E),
}

/// Atomically read-modify-write a JSON file serialized per canonical path,
/// writing via a unique sibling temp file (`0o600` on Unix) + `sync_all` +
/// atomic `rename`. Mirrors `lib/json_store.py:update_json_atomic`.
pub(crate) fn update_json_file_atomic<F, T, E>(
    path: &Path,
    default: Value,
    strict: bool,
    mutator: F,
) -> Result<T, JsonFileError<E>>
where
    F: FnOnce(Value) -> Result<(Option<Value>, T), E>,
{
    let lock = file_mutex_for(path);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    #[cfg(unix)]
    let _server_config_lock = if path.file_name().is_some_and(|name| name == "server_config.json") {
        Some(tofu_core_utils::server_config::lock::acquire(path)
            .map_err(|error| JsonFileError::Io(error.to_string()))?)
    } else {
        None
    };

    // The operator CLI and the MCP child can transact these stores
    // independently of the API process.
    let mcp_settings = path.parent().and_then(Path::file_name)
        .is_some_and(|name| name == "mcp_servers");
    let _shared_lock = if mcp_settings || path
        .file_name()
        .is_some_and(|name| name == "lifecycle_approvals.json")
    {
        let make_lock = || -> std::io::Result<std::fs::File> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            if mcp_settings {
                use rustix::fs::OFlags;
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
            }
            let file = options.open(path.with_extension("json.lock"))?;
            if mcp_settings && !file.metadata()?.is_file() {
                return Err(std::io::Error::other("MCP settings lock is not a regular file"));
            }
            fs2::FileExt::lock_exclusive(&file)?;
            Ok(file)
        };
        Some(make_lock().map_err(|err| JsonFileError::Io(err.to_string()))?)
    } else {
        None
    };

    let current = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(val) => val,
            Err(err) if strict => {
                return Err(JsonFileError::Corrupt(format!("corrupt JSON file: {err}")));
            }
            Err(_) => default,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => default,
        Err(err) => return Err(JsonFileError::Io(err.to_string())),
    };

    let (next_opt, output) = mutator(current).map_err(JsonFileError::Mutator)?;
    let Some(next) = next_opt else {
        return Ok(output);
    };

    tofu_core_utils::json_store::replace_json_atomically(path, &next)
        .map_err(|err| JsonFileError::Io(err.to_string()))?;
    Ok(output)
}

pub(crate) fn v4_envelope_json(data_json: &str, request_id: &str, server_time_ms: i64) -> String {
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let rid_json = serde_json::to_string(rid).unwrap_or_else(|_| "\"unassigned\"".to_owned());
    format!(
        "{{\"data\":{data_json},\"meta\":{{\"requestId\":{rid_json},\"serverTimeMs\":{server_time_ms}}}}}"
    )
}

/// Build a JSON response with `Content-Type: application/json`, exact
/// `Content-Length`, and empty wire body for `HEAD`.
pub(crate) fn json_bytes_response(
    method: &Method,
    status: StatusCode,
    bytes: Vec<u8>,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let len = bytes.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    if let Some(cc) = cache_control {
        if let Ok(value) = HeaderValue::from_str(cc) {
            response.headers_mut().insert(CACHE_CONTROL, value);
        }
    }
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

/// Recursively sort every JSON object's keys in UTF-8/code-point order so wire
/// output and ETag digests match Quart's `DefaultJSONProvider(sort_keys=True)`
/// even when workspace feature unification enables `serde_json/preserve_order`.
pub(crate) fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), sort_json_value(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Build a projected API v4 non-conditional response (mutations `POST`/`PUT`/
/// `PATCH`/`DELETE` and `201 Created`) matching `lib/api_v4.py:translate_v4_envelope`:
/// wraps recursively sorted `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`
/// without setting `ETag` or `Cache-Control`.
pub(crate) fn v4_json_response(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    v4_json_response_with_headers(method, status, data, request_id, None, &[])
}

pub(crate) fn v4_json_response_with_headers(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let sorted_data = sort_json_value(data);
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    json_bytes_response(method, status, body, cache_control, extra_headers)
}

/// Escape every non-ASCII code point in a JSON string using lowercase `\uXXXX`
/// (and UTF-16 surrogate pairs for code points above `U+FFFF`), matching
/// Python's `json.dumps(..., ensure_ascii=True)` used by Quart's
/// `DefaultJSONProvider` when hashing the pre-envelope `api_ok(...)` payload
/// for weak ETag derivation.
pub(crate) fn escape_json_ascii(json: &str) -> String {
    if json.is_ascii() {
        return json.to_owned();
    }
    let mut out = String::with_capacity(json.len() + 32);
    for ch in json.chars() {
        let cp = ch as u32;
        if cp <= 0x7f {
            out.push(ch);
        } else if cp <= 0xffff {
            use std::fmt::Write;
            let _ = write!(out, "\\u{cp:04x}");
        } else {
            use std::fmt::Write;
            let adjusted = cp - 0x1_0000;
            let hi = 0xd800 + (adjusted >> 10);
            let lo = 0xdc00 + (adjusted & 0x3ff);
            let _ = write!(out, "\\u{hi:04x}\\u{lo:04x}");
        }
    }
    out
}

/// Build a projected API v4 conditional GET/HEAD response matching
/// `lib/api_v4.py:translate_v4_envelope`:
/// - derives weak ETag `W/"<sha256[:32]>"` from the pre-envelope `api_ok(data)`
///   JSON representation (`{"ok":true,...}\n` in recursively sorted-key compact
///   ASCII wire order, matching Quart `jsonify` before `success_envelope` strips `ok`);
/// - sets `Cache-Control: private, no-cache`;
/// - wraps `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`.
pub(crate) fn v4_conditional_read_response(
    method: &Method,
    headers: &HeaderMap,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let sorted_data = sort_json_value(data);
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
    let pre_envelope = match &sorted_data {
        Value::Object(map) => {
            let mut with_ok = map.clone();
            with_ok.entry("ok".to_owned()).or_insert(Value::Bool(true));
            sort_json_value(&Value::Object(with_ok))
        }
        other => other.clone(),
    };
    let pre_envelope_json =
        serde_json::to_string(&pre_envelope).unwrap_or_else(|_| data_json.clone());
    let pre_envelope_ascii = escape_json_ascii(&pre_envelope_json);
    let mut hasher = Sha256::new();
    hasher.update(pre_envelope_ascii.as_bytes());
    hasher.update(b"\n");
    let digest = hex::encode(hasher.finalize());
    let tag = &digest[..32];
    let weak_etag = format!("W/\"{tag}\"");
    if if_none_match_matches(headers, tag, true) {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(value) = HeaderValue::from_str(&weak_etag) {
            response.headers_mut().insert(ETAG, value);
        }
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
        return response;
    }
    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    let mut extra = Vec::with_capacity(1);
    if let Ok(value) = HeaderValue::from_str(&weak_etag) {
        extra.push((ETAG, value));
    }
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-cache"),
        &extra,
    )
}

/// Emit an RFC 7807 `application/problem+json` response matching
/// `lib/api_v4.py:problem_response`.
pub(crate) fn v4_problem(
    method: &Method,
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let mut response =
        crate::v4_problem_response(status, code, title, detail, instance, request_id);
    if method == Method::HEAD {
        *response.body_mut() = full_body(Bytes::new());
    }
    response
}

pub(crate) fn v4_status_title(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "Bad request",
        StatusCode::UNAUTHORIZED => "Authentication required",
        StatusCode::FORBIDDEN => "Permission denied",
        StatusCode::NOT_FOUND => "Resource not found",
        StatusCode::METHOD_NOT_ALLOWED => "Method not allowed",
        StatusCode::CONFLICT => "Conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "Payload too large",
        StatusCode::UPGRADE_REQUIRED => "API client upgrade required",
        StatusCode::TOO_MANY_REQUESTS => "Rate limit exceeded",
        StatusCode::INTERNAL_SERVER_ERROR => "Internal server error",
        StatusCode::SERVICE_UNAVAILABLE => "Service unavailable",
        _ => "HTTP error",
    }
}

pub(crate) fn raw_json_response(
    method: &Method,
    status: StatusCode,
    value: &Value,
) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, status, bytes, Some("no-store"), &[])
}

pub(crate) fn v4_status_problem(
    method: &Method,
    status: StatusCode,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let code = match status {
        StatusCode::BAD_GATEWAY => "bad_gateway",
        StatusCode::GATEWAY_TIMEOUT => "gateway_timeout",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        StatusCode::BAD_REQUEST => "bad_request",
        _ => "http_error",
    };
    v4_problem(
        method,
        status,
        code,
        v4_status_title(status),
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_bad_request(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::BAD_REQUEST,
        "bad_request",
        "Bad request",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_forbidden(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::FORBIDDEN,
        "permission_denied",
        "Permission denied",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_not_found(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::NOT_FOUND,
        "not_found",
        "Resource not found",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_unauthorized(
    method: &Method,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Authentication required",
        "Authentication required",
        instance,
        request_id,
    )
}

pub(crate) fn v4_problem_with_code(
    method: &Method,
    status: StatusCode,
    code: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        status,
        code,
        v4_status_title(status),
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_conflict(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::CONFLICT,
        "conflict",
        "Conflict",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_internal_error(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "Internal server error",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_service_unavailable(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "Service unavailable",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_payload_too_large(
    method: &Method,
    max_bytes: usize,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let detail = format!(
        "Payload too large (max {:.1} MB)",
        max_bytes as f64 / (1024.0 * 1024.0)
    );
    v4_problem(
        method,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "Payload too large",
        &detail,
        instance,
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn v4_problem_with_headers(
    method: &Method,
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let mut response = v4_problem(method, status, code, title, detail, instance, request_id);
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

/// Map a [`RouteStorageError`] to an RFC 7807 response on projected v4 routes
/// (mirroring `routes/common.py:_db_safe` + `lib/api_response.py:_v4_error_response`
/// + `lib/http_transport/error_handlers.py:handle_uncaught`).
pub(crate) fn v4_storage_problem(
    method: &Method,
    error: &RouteStorageError,
    instance: &str,
    request_id: &str,
    db_safe: bool,
) -> Response<BoxBody> {
    let status = error.http_status();
    if db_safe && status == StatusCode::CONFLICT {
        return v4_problem(
            method,
            status,
            "conflict",
            "Conflict",
            &error.code,
            instance,
            request_id,
        );
    }
    if db_safe && status == StatusCode::SERVICE_UNAVAILABLE {
        return v4_problem(
            method,
            status,
            "service_unavailable",
            "Service unavailable",
            &error.code,
            instance,
            request_id,
        );
    }
    v4_problem(
        method,
        status,
        "storage_unavailable",
        "Storage request failed",
        "The storage authority could not complete this request.",
        instance,
        request_id,
    )
}

// ── Request JSON body parsing (mirrors `lib/request_parser.py`) ───────

fn request_is_json(headers: &HeaderMap) -> bool {
    let Some(ct) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || (mime.starts_with("application/") && mime.ends_with("+json"))
}

/// Parse a request JSON body into an object map, mirroring
/// `lib/request_parser.py:parse_body`.
pub(crate) fn parse_json_body(
    body: &[u8],
    headers: &HeaderMap,
    force: bool,
    strict: bool,
    exact: Option<&[&str]>,
) -> Result<Map<String, Value>, String> {
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|start| &body[start..])
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    if !force && !request_is_json(headers) {
        if strict {
            return Err("Request body contains malformed JSON".to_owned());
        }
        return Ok(Map::new());
    }
    let parsed: Value = match serde_json::from_slice(trimmed) {
        Ok(value) => value,
        Err(_) if !strict => return Ok(Map::new()),
        Err(_) => return Err("Request body contains malformed JSON".to_owned()),
    };
    let map = match parsed {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err("Request body must be a JSON object".to_owned()),
    };
    if let Some(allowed) = exact {
        let allowed_set: BTreeSet<&str> = allowed.iter().copied().collect();
        let unknown: Vec<&str> = map
            .keys()
            .map(String::as_str)
            .filter(|key| !allowed_set.contains(key))
            .collect();
        if !unknown.is_empty() {
            let mut sorted = unknown;
            sorted.sort_unstable();
            return Err(format!("Unexpected field(s): {}", sorted.join(", ")));
        }
    }
    Ok(map)
}

pub(crate) fn require_str(
    body: &Map<String, Value>,
    field: &str,
    max_len: Option<usize>,
) -> Result<String, String> {
    let Some(val) = body.get(field) else {
        return Err(format!("{field} is required"));
    };
    if val.is_null() {
        return Err(format!("{field} is required"));
    }
    let Some(text) = val.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is required"));
    }
    if let Some(limit) = max_len {
        if trimmed.chars().count() > limit {
            return Err(format!("{field} too long (max {limit} chars)"));
        }
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn optional_str(
    body: &Map<String, Value>,
    field: &str,
    default: &str,
    max_len: Option<usize>,
) -> Result<String, String> {
    let Some(val) = body.get(field) else {
        return Ok(default.to_owned());
    };
    if val.is_null() {
        return Ok(default.to_owned());
    }
    let Some(text) = val.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    let trimmed = text.trim();
    if let Some(limit) = max_len {
        if trimmed.chars().count() > limit {
            return Err(format!("{field} too long (max {limit} chars)"));
        }
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn coerce_int(val: &Value, field: &str) -> Result<i64, String> {
    match val {
        Value::Bool(_) => Err(format!("{field} must be an integer")),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                Ok(i)
            } else if let Some(f) = num.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64
                {
                    Ok(f as i64)
                } else {
                    Err(format!("{field} must be an integer"))
                }
            } else {
                Err(format!("{field} must be an integer"))
            }
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{field} must be an integer")),
        _ => Err(format!("{field} must be an integer")),
    }
}

pub(crate) fn optional_int(
    body: &Map<String, Value>,
    field: &str,
    default: Option<i64>,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<Option<i64>, String> {
    let Some(val) = body.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    let n = coerce_int(val, field)?;
    if let Some(lo) = min {
        if n < lo {
            return Err(format!("{field} must be >= {lo}"));
        }
    }
    if let Some(hi) = max {
        if n > hi {
            return Err(format!("{field} must be <= {hi}"));
        }
    }
    Ok(Some(n))
}

pub(crate) fn optional_bool(
    body: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, String> {
    let Some(val) = body.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    match val {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => Ok(n.as_f64().is_some_and(|v| v != 0.0)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" | "" => Ok(false),
            _ => Err(format!("{field} must be a boolean")),
        },
        _ => Err(format!("{field} must be a boolean")),
    }
}

pub(crate) fn optional_list_str(
    body: &Map<String, Value>,
    field: &str,
) -> Result<Vec<String>, String> {
    let Some(val) = body.get(field) else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(format!("{field} must be a list"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(format!("{field}[{idx}] must be a str"));
        };
        out.push(text.to_owned());
    }
    Ok(out)
}

// ── Native conversation-sync/v3 error helpers ─────────────────────────

/// Native `tofu.conversation-sync/v3` error JSON matching
/// `lib/api_response.py` on `NativeContractBlueprint` (sorted keys + trailing `\n`).
pub(crate) fn native_error_response(
    method: &Method,
    status: StatusCode,
    error: &str,
    field: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    body.insert("error".to_owned(), Value::String(error.to_owned()));
    if let Some(field) = field {
        body.insert("field".to_owned(), Value::String(field.to_owned()));
    }
    body.insert("ok".to_owned(), Value::Bool(false));
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, status, bytes, None, &[])
}

/// Native `tofu.conversation-sync/v3` storage failure mapping matching
/// `routes/conversation_turn_errors.py:storage_failure_response`.
pub(crate) fn native_storage_error_response(
    method: &Method,
    error: &RouteStorageError,
    operation: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = error.http_status();
    let retry_after_ms = error.retry_after_ms.unwrap_or(0);
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(false));
    body.insert(
        "operationId".to_owned(),
        error
            .operation_id
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    body.insert("retryAfterMs".to_owned(), Value::from(retry_after_ms));
    body.insert("storageCode".to_owned(), Value::String(error.code.clone()));

    let mut extra_headers = Vec::new();
    match status {
        StatusCode::SERVICE_UNAVAILABLE => {
            let retry_after_s = std::cmp::max(1, retry_after_ms.saturating_add(999) / 1000);
            body.insert("retryAfter".to_owned(), Value::from(retry_after_s));
            body.insert(
                "error".to_owned(),
                serde_json::json!({
                    "context": operation,
                    "detail": format!(
                        "数据库暂时无法完成请求，请稍后重试。 / Storage temporarily unavailable; retry shortly.\n{}",
                        error.message
                    ),
                    "extensions": {
                        "operationId": error.operation_id,
                        "storageCode": error.code,
                    },
                    "kind": "storage_unavailable",
                    "retryable": error.retryable,
                    "source": "storage",
                }),
            );
            if let Ok(value) = HeaderValue::from_str(&retry_after_s.to_string()) {
                extra_headers.push((RETRY_AFTER, value));
            }
        }
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::CONFLICT => {
            body.insert("error".to_owned(), Value::String(error.message.clone()));
        }
        StatusCode::PAYLOAD_TOO_LARGE => {
            body.insert(
                "error".to_owned(),
                Value::String(
                    "This turn is too large to save. Remove a large inline attachment and retry."
                        .to_owned(),
                ),
            );
        }
        _ => {
            body.insert(
                "error".to_owned(),
                serde_json::json!({
                    "context": operation,
                    "detail": error.message,
                    "extensions": {
                        "operationId": error.operation_id,
                        "storageCode": error.code,
                    },
                    "kind": "internal",
                    "retryable": false,
                    "source": "storage",
                }),
            );
        }
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, status, bytes, None, &extra_headers)
}

/// Evaluate `If-None-Match` against `bare_tag` (the unquoted token).
/// When `weak` is `true`, weak comparison (`W/"tag"` == `"tag"`) is used;
/// when `weak` is `false`, strong comparison (`"tag"` only, matching Werkzeug
/// `etag in request.if_none_match`) is used.
pub(crate) fn if_none_match_matches(headers: &HeaderMap, bare_tag: &str, weak: bool) -> bool {
    for value in headers.get_all(IF_NONE_MATCH) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for raw_candidate in text.split(',') {
            let candidate = raw_candidate.trim();
            if candidate == "*" {
                return true;
            }
            let (is_weak, quoted) = if let Some(rest) = candidate.strip_prefix("W/") {
                (true, rest.trim())
            } else {
                (false, candidate)
            };
            if !weak && is_weak {
                continue;
            }
            if let Some(inner) = quoted
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
            {
                if inner == bare_tag {
                    return true;
                }
            }
        }
    }
    false
}

/// Percent-decode a single path segment, rejecting invalid UTF-8, NUL bytes,
/// and encoded slashes.
pub(crate) fn percent_decode_segment(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[index + 1])?;
            let lo = hex_nibble(bytes[index + 2])?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() || decoded.contains('\0') || decoded.contains('/') {
        return None;
    }
    Some(decoded)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ── Pure-Rust local time & RFC 8536 TZif reader (no `unsafe`) ─────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CivilDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub microsecond: u32,
    /// Python `datetime.weekday()`: Monday = 0 .. Sunday = 6.
    pub weekday: i32,
}

impl CivilDateTime {
    pub fn format_iso_no_micros(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    pub fn format_iso(&self) -> String {
        if self.microsecond == 0 {
            self.format_iso_no_micros()
        } else {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
                self.year,
                self.month,
                self.day,
                self.hour,
                self.minute,
                self.second,
                self.microsecond
            )
        }
    }
}

/// Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
pub(crate) fn civil_from_unix_secs(local_secs: i64, microsecond: u32) -> CivilDateTime {
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // 1970-01-01 was Thursday (Python weekday = 3).
    let weekday = (days + 3).rem_euclid(7) as i32;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + i64::from(month <= 2)) as i32;

    CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
        weekday,
    }
}

pub(crate) fn unix_secs_from_civil(dt: &CivilDateTime) -> i64 {
    let y = i64::from(dt.year) - i64::from(dt.month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(dt.month);
    let d = u64::from(dt.day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    days * 86_400 + i64::from(dt.hour) * 3_600 + i64::from(dt.minute) * 60 + i64::from(dt.second)
}

pub(crate) use tofu_contracts::utc::local_utc_offset_seconds;

pub(crate) fn local_now() -> CivilDateTime {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let unix_secs = duration.as_secs() as i64;
    let micros = duration.subsec_micros();
    let offset = local_utc_offset_seconds(unix_secs);
    civil_from_unix_secs(unix_secs.saturating_add(offset), micros)
}

pub(crate) fn local_iso_now() -> String {
    local_now().format_iso()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_handles_weak_strong_and_star() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("W/\"abc123\""));
        assert!(if_none_match_matches(&headers, "abc123", true));
        assert!(!if_none_match_matches(&headers, "abc123", false));

        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_static("\"xyz\", \"abc123\""),
        );
        assert!(if_none_match_matches(&headers, "abc123", true));
        assert!(if_none_match_matches(&headers, "abc123", false));

        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match_matches(&headers, "anything", false));
    }

    #[test]
    fn percent_decode_segment_rejects_slashes_and_nul() {
        assert_eq!(percent_decode_segment("conv-123"), Some("conv-123".into()));
        assert_eq!(percent_decode_segment("a%20b"), Some("a b".into()));
        assert_eq!(percent_decode_segment("a%2Fb"), None);
        assert_eq!(percent_decode_segment("a%00b"), None);
        assert_eq!(percent_decode_segment(""), None);
    }

    #[test]
    fn storage_error_status_mapping_matches_python() {
        let err = |code: &str| RouteStorageError::new(code, "m", false, None, None);
        assert_eq!(
            err("database_not_found").http_status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            err("database_invalid_payload").http_status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(err("database_conflict").http_status(), StatusCode::CONFLICT);
        assert_eq!(
            err("database_unavailable").http_status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            err("database_internal").http_status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn civil_datetime_round_trip_and_weekday_match_python() {
        // 2026-11-30 09:30:00 is a Monday (weekday = 0).
        let dt = CivilDateTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 9,
            minute: 30,
            second: 0,
            microsecond: 0,
            weekday: 0,
        };
        let secs = unix_secs_from_civil(&dt);
        let back = civil_from_unix_secs(secs, 0);
        assert_eq!(back, dt);
        assert_eq!(back.format_iso_no_micros(), "2026-11-30T09:30:00");

        // 1970-01-01 00:00:00 is a Thursday (weekday = 3).
        let epoch = civil_from_unix_secs(0, 0);
        assert_eq!(epoch.year, 1970);
        assert_eq!(epoch.month, 1);
        assert_eq!(epoch.day, 1);
        assert_eq!(epoch.weekday, 3);
    }

    #[test]
    fn parse_json_body_enforces_exact_and_type_checks() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let ok = parse_json_body(br#"{"name":"a"}"#, &headers, false, false, Some(&["name"]));
        assert!(ok.is_ok());

        let unknown = parse_json_body(
            br#"{"name":"a","extra":1,"bad":2}"#,
            &headers,
            false,
            false,
            Some(&["name"]),
        );
        assert_eq!(unknown.unwrap_err(), "Unexpected field(s): bad, extra");

        let array = parse_json_body(b"[1,2]", &headers, false, false, None);
        assert_eq!(array.unwrap_err(), "Request body must be a JSON object");

        let empty = parse_json_body(b"", &headers, false, false, Some(&["name"]));
        assert_eq!(empty.unwrap(), Map::new());
    }

    #[test]
    fn sha1_hex_and_project_channel_key_match_python() {
        // Known FIPS 180-4 test vectors.
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // `project_channel_key('/tmp/demo/')` normalizes trailing slash and
        // returns the first 16 hex chars of SHA-1 (matching `lib/conversations/project_identity.py`).
        let key_a = project_channel_key("/tmp/demo");
        let key_b = project_channel_key("/tmp/demo/");
        assert_eq!(key_a, key_b);
        assert_eq!(key_a, sha1_hex(b"/tmp/demo")[..16]);
    }
}
