//! Production port factory used by `tofu-server` and other compositions.
//!
//! The factory binds the native host to the existing owners:
//! - provider route: an explicit per-start route (and optional composition
//!   default) through `tofu-core-rs`'s `ResilientStreamingProvider` and its
//!   rustls transport;
//! - tools: `ProductionToolPort` builtins, with storage-backed tools when a
//!   storage client is composed — the Python pyhost is deliberately never
//!   attached;
//! - durable store: the engine's `StorageV2DurableStore` over the shared
//!   storage.v2 client with the engine's `LiveProjection`, or `MemoryStore`
//!   when the composition has no storage authority;
//! - redaction: the storage client's credential redactor when storage is
//!   present, exact-value redaction otherwise.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use tofu_core_rs::engine::context::{
    estimate_tool_schemas_tokens, ArtifactOffloadPort, ContextBudgetConfig,
    DEFAULT_MAX_INLINE_TOOL_CHARS,
};
use tofu_core_rs::engine::memory_store::MemoryStore;
use tofu_core_rs::engine::ports::DurableStore;
use tofu_core_rs::engine::provider_adapters::ProviderVendor;
use tofu_core_rs::engine::provider_routing::{
    ProviderDialect, RouteLookup, StorageProviderResolver,
};
use tofu_core_rs::engine::provider_wire::{
    HttpStreamingTransport, ProviderNetworks, ResilientStreamingProvider, RetryBackoffConfig,
    WireEndpointTarget,
};
use tofu_core_rs::engine::redaction::{ExactValueRedactor, SettlementRedactor};
use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use tofu_core_rs::engine::serve::{LiveProjection, StorageArtifactOffloader};
use tofu_core_rs::engine::storage_v2::{
    CheckpointArchive, PaidHeadlessRoute, StorageCredentialRedactor, StorageIdentity,
    StorageV2DurableStore,
};
use tofu_core_rs::engine::tools::{web, McpHostClient, ProductionToolPort, SessionRole};
use tofu_core_rs::wire::Protocol;
use tofu_storage_client::StorageV2Client;

use crate::dispatch_effects::content_addressed_command_id;
use crate::execution_host::compaction_worker::{
    push_compaction_event_hook, ClientCompactionStorage, CompactionSummarizer, LedgerStorageConfig,
    ProviderCompactionSummarizer, ResidentCompactionWorker, StorageLedgerPort,
};
use crate::execution_host::engine::{EnginePorts, EnginePortsFactory};
use crate::execution_host::error::HostError;
use crate::execution_host::ops::{StartRequest, TaskIdentity};
use crate::execution_host::storage_fence::StorageReadinessFence;
use tofu_front_host::push::hub::PushHub;

mod headless;

pub type HeadlessRoundSettlement = Box<dyn FnOnce(Value) -> Result<(), String> + Send>;
pub type PaidHeadlessAdmitter =
    dyn Fn(&PaidHeadlessRoute, &str) -> Result<HeadlessRoundSettlement, String> + Send + Sync;

/// Composition defaults for the native engine factory.
#[derive(Clone, Default)]
pub struct NativeEngineConfig {
    pub data_root: PathBuf,
    /// Shared storage.v2 authority. `None` runs the task on an in-memory store.
    pub storage_client: Option<Arc<StorageV2Client>>,
    pub default_provider_base_url: Option<String>,
    pub default_provider_api_key: Option<String>,
    pub default_protocol: Option<String>,
}

/// Production `EnginePortsFactory`.
pub type RouterProjectFactory = dyn Fn(&StartRequest) -> Option<Arc<tofu_core_rs::engine::tools::RouterProjectTool>>
    + Send
    + Sync;
pub type MediaProviderFactory =
    dyn Fn(&StartRequest) -> Option<Arc<tofu_core_rs::engine::tools::MediaGenTool>> + Send + Sync;

pub struct NativeEnginePortsFactory {
    config: NativeEngineConfig,
    provider_networks: Arc<ProviderNetworks>,
    command_registry: Arc<ActiveTurnRegistry>,
    human_gates: Arc<PendingHumanGateRegistry>,
    browser: Option<Arc<tofu_browser::bridge::BrowserBridge>>,
    router_project: std::sync::OnceLock<Arc<RouterProjectFactory>>,
    media_provider: std::sync::OnceLock<Arc<MediaProviderFactory>>,
    search: Option<SearchHosts>,
    public_page_data_dir: Option<PathBuf>,
    model_routing_config_dir: Option<PathBuf>,
    paid_headless_admitter: Option<Arc<PaidHeadlessAdmitter>>,
    compaction_pool: std::sync::OnceLock<Arc<ResidentCompactionWorker>>,
    push_hub: Option<Arc<PushHub>>,
    storage_fence: Arc<StorageReadinessFence>,
    circuit_breaker: Arc<tofu_core_rs::engine::provider_wire::ProviderCircuitBreaker>,
    oauth_managers: Mutex<HashMap<u64, Arc<tofu_core_rs::engine::oauth::OAuthTokenManager>>>,
    pending_lifecycle_tails: Mutex<
        HashMap<
            String,
            (
                tofu_core_rs::engine::tools::surface::LifecycleSurfaceProjection,
                Vec<String>,
            ),
        >,
    >,
}

struct ProjectedProvider {
    provider: Arc<dyn tofu_core_rs::engine::ports::ProviderPort>,
    lifecycle_projection: Option<(
        tofu_core_rs::engine::tools::surface::LifecycleSurfaceProjection,
        Vec<String>,
    )>,
    primary_inference_profile: Option<Value>,
}

const PROJECT_CONSULTATION_MARKER: &str = "_projectConsultationV1";

struct SearchHosts {
    binary: PathBuf,
    config_dir: PathBuf,
    clients: Mutex<HashMap<u64, Arc<McpHostClient>>>,
}

/// Lightweight routing metadata captured at turn start so background archival
/// compaction can lazily construct its `ProviderCompactionSummarizer` ONLY when
/// an actual L2/L3 compaction ticket fires — never paying OAuth/routing RPCs or
/// cloning `StartRequest.messages` / `provider.tools` on normal turns.
struct LazyCompactionSpec {
    config: NativeEngineConfig,
    provider_networks: Arc<ProviderNetworks>,
    circuit_breaker: Arc<tofu_core_rs::engine::provider_wire::ProviderCircuitBreaker>,
    model_routing_config_dir: PathBuf,
    client: Arc<StorageV2Client>,
    identity: TaskIdentity,
    model: String,
    fallback_model: Option<String>,
    explicit_model: Option<String>,
    working_dir: String,
    fallback_context: Value,
}

impl LazyCompactionSpec {
    fn capture(
        factory: &NativeEnginePortsFactory,
        task: &StartRequest,
        client: &Arc<StorageV2Client>,
    ) -> Self {
        let explicit_model = task
            .context
            .get("compactionModel")
            .or_else(|| task.context.get("compaction_model"))
            .or_else(|| task.context.get("summaryModel"))
            .or_else(|| task.context.get("summary_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let working_dir = factory.workspace(task).to_string_lossy().into_owned();
        let mut fallback_ctx = serde_json::Map::new();
        if !working_dir.is_empty() {
            fallback_ctx.insert("workingDir".to_owned(), Value::String(working_dir.clone()));
        }
        for key in [
            "headlessRoute",
            "taskKind",
            "kind",
            "dagNodeId",
            "dagCoordinatorWake",
        ] {
            if let Some(val) = task.context.get(key) {
                fallback_ctx.insert(key.to_owned(), val.clone());
            }
        }
        if task.context.get("headlessCheckpoint").is_some() {
            // Only presence is checked by `provider_with_owner_route`.
            fallback_ctx.insert("headlessCheckpoint".to_owned(), Value::Bool(true));
        }
        let mut provider_meta = serde_json::Map::new();
        if let Some(provider_obj) = task.context.get("provider").and_then(Value::as_object) {
            for key in [
                "baseUrl",
                "base_url",
                "apiKey",
                "api_key",
                "protocol",
                "vendor",
                "providerId",
                "provider_id",
                "wireModel",
                "extraHeaders",
                "temperature",
            ] {
                if let Some(val) = provider_obj.get(key) {
                    provider_meta.insert(key.to_owned(), val.clone());
                }
            }
        }
        provider_meta.insert("maxTokens".to_owned(), json!(2048));
        fallback_ctx.insert("provider".to_owned(), Value::Object(provider_meta));

        Self {
            config: factory.config.clone(),
            provider_networks: Arc::clone(&factory.provider_networks),
            circuit_breaker: Arc::clone(&factory.circuit_breaker),
            model_routing_config_dir: factory.model_routing_config_dir(),
            client: Arc::clone(client),
            identity: task.identity.clone(),
            model: task.model.clone(),
            fallback_model: task.fallback_model.clone(),
            explicit_model,
            working_dir,
            fallback_context: Value::Object(fallback_ctx),
        }
    }

    fn resolve(self) -> Option<Arc<ProviderCompactionSummarizer>> {
        let tenant = self
            .client
            .tenant_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let config_dir = self.model_routing_config_dir.clone();
        let network = self
            .provider_networks
            .get(self.identity.owner_user_id, config_dir.clone())
            .ok()?;
        let oauth = tofu_core_rs::engine::oauth::OAuthTokenManager::new(
            Arc::new(Arc::clone(&self.client)),
            Arc::new(tofu_core_rs::engine::oauth::RoutedOAuthRefreshTransport {
                web_config: Default::default(),
                owner_id: self.identity.owner_user_id,
                route_service: network.routes,
            }),
            tofu_core_rs::engine::provider_routing::SecretKeySource::ConfigDir(config_dir.clone()),
        );
        let resolver = StorageProviderResolver::for_storage_client(
            Arc::clone(&self.client),
            config_dir.clone(),
        )
        .with_aa_cache_root(config_dir)
        .with_oauth_manager(Arc::clone(&oauth));
        let circuit_breaker = Arc::clone(&self.circuit_breaker);
        let cheap = if let Some(model) = self.explicit_model.as_deref() {
            let lookup = RouteLookup {
                tenant_id: tenant.clone(),
                ..RouteLookup::for_model(self.identity.owner_user_id, model)
            };
            resolver
                .resolve_all(&lookup)
                .ok()
                .filter(|routes| !routes.is_empty())
                .map(|routes| (model.to_owned(), routes))
        } else {
            resolver
                .resolve_cheap_compaction_routes_vs_main_with_health(
                    self.identity.owner_user_id,
                    &tenant,
                    Some(&self.model),
                    Some(circuit_breaker.as_ref()),
                )
                .ok()
                .flatten()
        };
        let (summary_model, fallback_models, summary_provider): (
            String,
            Vec<String>,
            Arc<dyn tofu_core_rs::engine::ports::ProviderPort>,
        ) = if let Some((cheap_model, routes)) = cheap {
            let targets: Vec<WireEndpointTarget> = routes
                .into_iter()
                .map(|route| {
                    let cap = route.max_output_tokens.unwrap_or(2048).min(2048);
                    WireEndpointTarget::from_resolved(route, cap)
                })
                .collect();
            let mut routes_map = HashMap::from([(cheap_model.clone(), targets)]);
            let mut fallbacks = Vec::new();
            let q = json!({
                "owner_user_id": self.identity.owner_user_id,
                "tenant_id": tenant,
            });
            if let Ok(row) = self
                .client
                .query("model_routing.get", q.as_object(), None, None)
            {
                if let Some(doc) = row.get("document") {
                    let extra =
                        tofu_core_rs::engine::supply_broker::resolve_healthy_fallback_models(
                            &resolver,
                            doc,
                            self.identity.owner_user_id,
                            &tenant,
                            &cheap_model,
                            "",
                            Some(&self.model),
                            true,
                            vec!["text".to_owned()],
                            2048,
                            &circuit_breaker,
                        );
                    fallbacks = tofu_core_rs::engine::supply_broker::extend_routes_with_fallbacks(
                        &mut routes_map,
                        extra,
                    );
                }
            }
            let transport = network.transport;
            (
                cheap_model,
                fallbacks,
                Arc::new(ResilientStreamingProvider {
                    routes: routes_map,
                    transport,
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 1,
                        max_total_attempts: 4,
                        ..RetryBackoffConfig::default()
                    },
                    temperature: None,
                    tools: None,
                    reasoning: None,
                    lineage: format!("{}:compaction", self.identity.conversation_id),
                    working_dir: self.working_dir,
                    trace_id: format!("native-{}-ledger-compaction", self.identity.attempt_id),
                    sleep_fn: None,
                    circuit_breaker: Some(circuit_breaker),
                    wire_extras: None,
                    oauth_manager: Some(oauth),
                    owner_user_id: self.identity.owner_user_id,
                    lazy_fallback_routes: None,
                }),
            )
        } else {
            // Fall back to the task's own already-admitted route, stripping
            // tools and reasoning/thinking effort so JSON sealing never
            // pays reasoning-token overhead, without ever cloning messages.
            let mut fallback_identity = self.identity.clone();
            fallback_identity.conversation_id =
                format!("{}:compaction", self.identity.conversation_id);
            let summary_task = StartRequest {
                identity: fallback_identity,
                model: self.model.clone(),
                fallback_model: self.fallback_model,
                auto_turn_retry_max: 0,
                messages: Vec::new(),
                content: String::new(),
                base_revision: 0,
                context: self.fallback_context,
            };
            let mut fallback_factory = NativeEnginePortsFactory::new(self.config)
                .with_model_routing_config_dir(self.model_routing_config_dir);
            fallback_factory.provider_networks = self.provider_networks;
            fallback_factory.circuit_breaker = self.circuit_breaker;
            let provider = fallback_factory
                .provider_with_tools(&summary_task, false)
                .ok()?;
            (self.model, Vec::new(), provider)
        };
        let owner = self.identity.owner_user_id;
        let conv = self.identity.conversation_id;
        let task_id = self.identity.task_id;
        let usage_client = self.client;
        Some(Arc::new(
            ProviderCompactionSummarizer::new(summary_provider, summary_model)
                .with_fallback_models(fallback_models)
                .with_usage_hook(Arc::new(move |used_model, usage| {
                    let prompt = usage
                        .get("prompt_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let completion = usage
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let ts_ms = now_unix_ms();
                    let record_key = format!("u{owner}:{conv}:{ts_ms}");
                    let put_payload = json!({
                        "namespace": "compaction_usage_v1",
                        "key": record_key,
                        "value": {
                            "ownerUserId": owner,
                            "conversationId": conv,
                            "taskId": task_id,
                            "model": used_model,
                            "promptTokens": prompt,
                            "completionTokens": completion,
                            "recordedAtMs": ts_ms,
                        },
                    });
                    let nonce = next_command_nonce();
                    let (put_payload, cmd_id) =
                        compaction_usage_command_id(owner, &task_id, ts_ms, nonce, put_payload);
                    let _ = usage_client.command(
                        "record.put",
                        put_payload.as_object(),
                        Some(&cmd_id),
                        None,
                    );
                })),
        ))
    }
}

/// Defers compaction provider/OAuth/route resolution behind a `OnceLock` so it
/// executes ONLY if and when an archival compaction ticket actually fires.
struct LazyCompactionSummarizer {
    spec: Mutex<Option<LazyCompactionSpec>>,
    resolved: OnceLock<Option<Arc<ProviderCompactionSummarizer>>>,
}

impl LazyCompactionSummarizer {
    fn new(spec: LazyCompactionSpec) -> Self {
        Self {
            spec: Mutex::new(Some(spec)),
            resolved: OnceLock::new(),
        }
    }

    fn resolve(&self) -> Option<&Arc<ProviderCompactionSummarizer>> {
        self.resolved
            .get_or_init(|| {
                let spec = self
                    .spec
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take()?;
                spec.resolve()
            })
            .as_ref()
    }
}

impl CompactionSummarizer for LazyCompactionSummarizer {
    fn summarize_episode(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.resolve()?.summarize_episode(prompt, covered)
    }

    fn summarize_era(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.resolve()?.summarize_era(prompt, covered)
    }
}

impl NativeEnginePortsFactory {
    pub fn new(config: NativeEngineConfig) -> Self {
        Self {
            config,
            provider_networks: Arc::default(),
            command_registry: ActiveTurnRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            browser: None,
            router_project: std::sync::OnceLock::new(),
            media_provider: std::sync::OnceLock::new(),
            search: None,
            public_page_data_dir: None,
            model_routing_config_dir: None,
            paid_headless_admitter: None,
            compaction_pool: std::sync::OnceLock::new(),
            push_hub: None,
            storage_fence: StorageReadinessFence::shared(),
            circuit_breaker: tofu_core_rs::engine::provider_wire::ProviderCircuitBreaker::new(
                3,
                std::time::Duration::from_secs(30),
            ),
            oauth_managers: Mutex::new(HashMap::new()),
            pending_lifecycle_tails: Mutex::new(HashMap::new()),
        }
    }

    fn oauth_manager_for_owner(
        &self,
        owner_user_id: u64,
    ) -> Option<Arc<tofu_core_rs::engine::oauth::OAuthTokenManager>> {
        let client = self.config.storage_client.as_ref()?;
        let mut cache = self
            .oauth_managers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(existing) = cache.get(&owner_user_id) {
            return Some(Arc::clone(existing));
        }
        let config_dir = self.model_routing_config_dir();
        let transport: Arc<dyn tofu_core_rs::engine::oauth::OAuthRefreshTransport> =
            if let Ok(network) = self
                .provider_networks
                .get(owner_user_id, config_dir.clone())
            {
                Arc::new(tofu_core_rs::engine::oauth::RoutedOAuthRefreshTransport {
                    web_config: Default::default(),
                    owner_id: owner_user_id,
                    route_service: network.routes,
                })
            } else {
                Arc::new(tofu_core_rs::engine::oauth::RustlsOAuthRefreshTransport {
                    web_config: Default::default(),
                })
            };
        let mgr = tofu_core_rs::engine::oauth::OAuthTokenManager::new(
            Arc::new(Arc::clone(client)),
            transport,
            tofu_core_rs::engine::provider_routing::SecretKeySource::ConfigDir(config_dir),
        );
        cache.insert(owner_user_id, Arc::clone(&mgr));
        Some(mgr)
    }

    fn shared_compaction_pool(
        &self,
        client: &Arc<StorageV2Client>,
    ) -> &Arc<ResidentCompactionWorker> {
        self.compaction_pool.get_or_init(|| {
            ResidentCompactionWorker::new_shared(Arc::new(ClientCompactionStorage::new(
                Arc::clone(client),
            )))
        })
    }

    /// Build a lazy, non-reasoning, tool-free compaction summarizer handle for
    /// background L2/L3 ledger compaction. Route/OAuth resolution runs inside a
    /// `OnceLock` only on the first actual archival compaction ticket.
    fn compaction_summarizer(
        &self,
        task: &StartRequest,
        client: &Arc<StorageV2Client>,
    ) -> Arc<dyn CompactionSummarizer> {
        Arc::new(LazyCompactionSummarizer::new(LazyCompactionSpec::capture(
            self, task, client,
        )))
    }

    pub fn install_router_project(&self, factory: Arc<RouterProjectFactory>) {
        let _ = self.router_project.set(factory);
    }

    pub fn install_media_provider(&self, factory: Arc<MediaProviderFactory>) {
        let _ = self.media_provider.set(factory);
    }

    pub fn with_browser(mut self, browser: Arc<tofu_browser::bridge::BrowserBridge>) -> Self {
        self.browser = Some(browser);
        self
    }

    pub fn with_public_page_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.public_page_data_dir = Some(data_dir);
        self
    }

    pub fn with_model_routing_config_dir(mut self, config_dir: PathBuf) -> Self {
        self.model_routing_config_dir = Some(config_dir);
        self
    }

    pub fn with_paid_headless_admitter(mut self, admit: Arc<PaidHeadlessAdmitter>) -> Self {
        self.paid_headless_admitter = Some(admit);
        self
    }

    pub fn with_push_hub(mut self, push_hub: Arc<PushHub>) -> Self {
        self.push_hub = Some(push_hub);
        self
    }

    /// Attach a shared storage readiness/drain fence used by background
    /// storage pollers (such as DAG lease pulse threads) spawned by this factory.
    pub fn with_storage_readiness_fence(mut self, fence: Arc<StorageReadinessFence>) -> Self {
        self.storage_fence = fence;
        self
    }

    pub fn storage_readiness_fence(&self) -> Arc<StorageReadinessFence> {
        Arc::clone(&self.storage_fence)
    }

    fn model_routing_config_dir(&self) -> PathBuf {
        self.model_routing_config_dir
            .clone()
            .unwrap_or_else(|| config_dir(&self.config.data_root))
    }

    pub fn with_web_search_host(mut self, binary: PathBuf, config_dir: PathBuf) -> Self {
        self.search = Some(SearchHosts {
            binary,
            config_dir,
            clients: Mutex::new(HashMap::new()),
        });
        self
    }

    fn web_search_host(&self, owner: u64) -> Option<Arc<McpHostClient>> {
        let search = self.search.as_ref()?;
        if owner == 0 {
            return None;
        }
        let mut clients = search
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Some(
            clients
                .entry(owner)
                .or_insert_with(|| {
                    McpHostClient::with_native_network(
                        search.binary.clone(),
                        owner,
                        search.config_dir.clone(),
                    )
                })
                .clone(),
        )
    }

    fn browser_tools(
        &self,
        task: &StartRequest,
    ) -> Option<tofu_core_rs::engine::tools::browser::BrowserTools> {
        self.browser.as_ref().and_then(|bridge| {
            tofu_core_rs::engine::tools::browser::BrowserTools::for_turn(bridge, &task.context)
        })
    }

    fn headless_engine_ports(
        &self,
        provider: Arc<dyn tofu_core_rs::engine::ports::ProviderPort>,
        tools: Arc<dyn tofu_core_rs::engine::ports::ToolPort>,
        store: Arc<dyn tofu_core_rs::engine::ports::DurableStore>,
        tool_schemas: Option<HashMap<String, Value>>,
    ) -> EnginePorts {
        EnginePorts {
            provider,
            tools,
            store,
            redactor: self.redactor(),
            ledger: None,
            compaction: None,
            context_budget: None,
            artifact_offloader: None,
            tool_schemas,
        }
    }

    pub fn human_gates(&self) -> &Arc<PendingHumanGateRegistry> {
        &self.human_gates
    }

    fn shared_provider_transport(
        &self,
        owner: u64,
    ) -> Result<Arc<HttpStreamingTransport>, HostError> {
        Ok(self
            .provider_networks
            .get(owner, self.model_routing_config_dir())
            .map_err(|_| HostError::LaunchFailed {
                detail: "provider network initialization failed".into(),
            })?
            .transport)
    }

    fn provider(
        &self,
        task: &StartRequest,
    ) -> Result<Arc<dyn tofu_core_rs::engine::ports::ProviderPort>, HostError> {
        self.provider_with_tools(task, true)
    }

    fn provider_with_tools(
        &self,
        task: &StartRequest,
        include_tools: bool,
    ) -> Result<Arc<dyn tofu_core_rs::engine::ports::ProviderPort>, HostError> {
        self.provider_with_projection(task, include_tools)
            .map(|built| built.provider)
    }

    fn provider_with_projection(
        &self,
        task: &StartRequest,
        include_tools: bool,
    ) -> Result<ProjectedProvider, HostError> {
        let owner_route = task
            .context
            .get("headlessCheckpoint")
            .and_then(|_| task.context["headlessRoute"].as_object());
        let dispatch_route = self.config.storage_client.as_ref().and_then(|client| {
            let explicit_base = task
                .context
                .get("provider")
                .and_then(|p| p.get("baseUrl").or_else(|| p.get("base_url")))
                .and_then(Value::as_str)
                .is_some_and(|url| !url.trim().is_empty());
            let deliverable_task = matches!(
                task.context
                    .get("taskKind")
                    .or_else(|| task.context.get("kind"))
                    .and_then(Value::as_str),
                Some("longform-report" | "slides-deck" | "research" | "research-action")
            );
            let dispatch = task.context["dagNodeId"].is_string()
                || task.context["dagCoordinatorWake"] == true
                || (deliverable_task && !explicit_base);
            (dispatch && self.config.default_provider_base_url.is_none()).then(|| {
                serde_json::Map::from_iter([(
                    "tenantId".to_owned(),
                    json!(client
                        .tenant_id()
                        .map(|tenant| tenant.to_string())
                        .unwrap_or_default()),
                )])
            })
        });
        self.provider_with_owner_route(task, owner_route.or(dispatch_route.as_ref()), include_tools)
    }

    /// Resolve an authenticated domain's model round through the shared provider.
    /// The caller cannot supply provider credentials, tools, or a base URL.
    pub fn owner_text_provider(
        &self,
        owner: u64,
        tenant: &str,
        model: &str,
        trace_id: &str,
        max_tokens: u64,
    ) -> Result<Arc<dyn tofu_core_rs::engine::ports::ProviderPort>, HostError> {
        let task = StartRequest {
            identity: crate::execution_host::TaskIdentity {
                owner_user_id: owner,
                task_id: trace_id.to_owned(),
                conversation_id: trace_id.to_owned(),
                turn_id: trace_id.to_owned(),
                attempt_id: trace_id.to_owned(),
            },
            model: model.to_owned(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: Vec::new(),
            content: String::new(),
            base_revision: 0,
            context: serde_json::json!({"provider":{"maxTokens":max_tokens}}),
        };
        task.identity.validate()?;
        let selection = serde_json::Map::from_iter([("tenantId".to_owned(), Value::from(tenant))]);
        self.provider_with_owner_route(
            &task,
            self.config.storage_client.is_some().then_some(&selection),
            false,
        )
        .map(|built| built.provider)
    }

    fn provider_with_owner_route(
        &self,
        task: &StartRequest,
        owner_route: Option<&serde_json::Map<String, Value>>,
        include_tools: bool,
    ) -> Result<ProjectedProvider, HostError> {
        let provider = task
            .context
            .get("provider")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let owner_targets = owner_route
            .map(|selection| self.owner_wire_targets(task, selection, &provider))
            .transpose()?;
        let primary = owner_targets.as_ref().and_then(|targets| targets.first());
        let base_url = provider
            .get("baseUrl")
            .or_else(|| provider.get("base_url"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| primary.map(|target| target.base_url.clone()))
            .or_else(|| self.config.default_provider_base_url.clone())
            .ok_or(HostError::ProviderNotConfigured)?;
        let api_key = provider
            .get("apiKey")
            .or_else(|| provider.get("api_key"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.config.default_provider_api_key.clone())
            .unwrap_or_default();
        let protocol_name = provider
            .get("protocol")
            .and_then(Value::as_str)
            .or(self.config.default_protocol.as_deref())
            .unwrap_or("openai");
        let protocol = primary
            .map(|target| target.protocol)
            .or_else(|| ProviderDialect::parse(protocol_name).map(|dialect| dialect.to_protocol()))
            .or_else(|| Protocol::parse(protocol_name))
            .ok_or_else(|| HostError::LaunchFailed {
                detail: format!("unsupported provider protocol {protocol_name:?}"),
            })?;
        let vendor_id = provider.get("vendor").and_then(Value::as_str).unwrap_or("");
        let vendor = ProviderVendor::detect(vendor_id, &base_url, &task.model);
        let extra_headers: Vec<(String, String)> = vendor
            .default_headers()
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let max_tokens = provider
            .get("maxTokens")
            .or_else(|| provider.get("max_tokens"))
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or_else(|| {
                task.context
                    .as_object()
                    .map(tofu_core_rs::engine::agent_runner::default_turn_max_tokens)
                    .unwrap_or(4096)
            });
        let mut extra_headers = extra_headers;
        let mut wire_model = task.model.clone();
        if task.context.get("headlessCheckpoint").is_some() {
            if let Some(model) = provider.get("wireModel").and_then(Value::as_str) {
                wire_model = model.to_owned();
            }
            if let Some(headers) = provider.get("extraHeaders").and_then(|value| {
                serde_json::from_value::<Vec<(String, String)>>(value.clone()).ok()
            }) {
                for (name, value) in headers {
                    extra_headers.retain(|(key, _)| !key.eq_ignore_ascii_case(&name));
                    extra_headers.push((name, value));
                }
            }
        }
        let target = WireEndpointTarget {
            wire_model_id: wire_model,
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            protocol,
            extra_headers,
            inference_profile: None,
            max_tokens,
            provider_id: provider
                .get("providerId")
                .or_else(|| provider.get("provider_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ..WireEndpointTarget::default()
        };
        let mut routes = std::collections::HashMap::new();
        routes.insert(
            task.model.clone(),
            owner_targets.unwrap_or_else(|| vec![target]),
        );
        if let Some(fallback) = task
            .fallback_model
            .as_ref()
            .filter(|model| !model.is_empty() && **model != task.model)
        {
            let resolved_fallback = owner_route.and_then(|selection| {
                let mut fallback_task = task.clone();
                fallback_task.model = fallback.clone();
                // Carry only tenant scope when resolving the fallback model so
                // cross-provider fallbacks are not pinned to the primary
                // model's provider, creator, or offering.
                let mut fallback_selection = serde_json::Map::new();
                if let Some(tenant_id) = selection.get("tenantId") {
                    fallback_selection.insert("tenantId".to_owned(), tenant_id.clone());
                }
                self.owner_wire_targets(&fallback_task, &fallback_selection, &provider)
                    .ok()
                    .filter(|targets| !targets.is_empty())
            });
            let fallback_targets = resolved_fallback.unwrap_or_else(|| {
                let (fb_base_url, fb_api_key, fb_protocol, fb_headers) =
                    match routes.get(&task.model).and_then(|targets| targets.first()) {
                        Some(primary) => (
                            primary.base_url.clone(),
                            primary.api_key.clone(),
                            primary.protocol,
                            primary.extra_headers.clone(),
                        ),
                        None => (base_url, api_key, protocol, Vec::new()),
                    };
                vec![WireEndpointTarget {
                    wire_model_id: fallback.clone(),
                    base_url: fb_base_url,
                    api_key: fb_api_key,
                    protocol: fb_protocol,
                    extra_headers: fb_headers,
                    inference_profile: None,
                    max_tokens,
                    ..WireEndpointTarget::default()
                }]
            });
            routes.insert(fallback.clone(), fallback_targets);
        }
        let transport = self.shared_provider_transport(task.identity.owner_user_id)?;
        let caller_supplied_tools = provider.get("tools").and_then(Value::as_array).is_some();
        let mut tools = include_tools
            .then(|| provider.get("tools").and_then(Value::as_array).cloned())
            .flatten();
        let timer_management_allowed = include_tools && self.permits_timer_management(task);
        if timer_management_allowed || tools.is_some() {
            ProductionToolPort::project_timer_management(
                tools.get_or_insert_with(Vec::new),
                timer_management_allowed,
            );
        }
        if include_tools && self.permits_resource_tools(task) {
            let specs = tools.get_or_insert_with(Vec::new);
            ProductionToolPort::advertise_resources(specs, self.colab_host(task).is_some());
        }
        if include_tools && task.context.get("headlessCheckpoint").is_none() {
            if task.context.as_object().is_none_or(web::search_enabled)
                && self.web_search_host(task.identity.owner_user_id).is_some()
            {
                web::advertise_search(tools.get_or_insert_with(Vec::new));
            } else if !task.context.as_object().is_none_or(web::search_enabled) {
                if let Some(specs) = tools.as_mut() {
                    specs.retain(|spec| !web::is_search_spec(spec));
                }
            }
            if let Some(browser) = self.browser_tools(task) {
                let mut specs = tools.take().unwrap_or_default();
                browser.advertise(task.identity.owner_user_id, &mut specs);
                if !specs.is_empty() {
                    tools = Some(specs);
                }
            }
        }
        if include_tools
            && self
                .router_project
                .get()
                .and_then(|factory| factory(task))
                .is_some()
        {
            let specs = tools.get_or_insert_with(Vec::new);
            specs.retain(|spec| spec["function"]["name"] != "router_project");
            specs.push(json!({"type": "function", "function": {
                "name": "router_project",
                "description": "Pause follow-up or archive a fully verified project under the owner's standing delegation. Use the project's current lifecycle and verified DAG revisions.",
                "parameters": {"type": "object", "properties": {
                    "projectPath": {"type": "string"},
                    "action": {"enum": ["get", "pause", "archive"]},
                    "expectedRevision": {"type": "integer"},
                    "evidenceDagRevision": {"type": "integer"},
                    "reason": {"type": "string"},
                    "idempotencyKey": {"type": "string"}
                }, "required": ["projectPath", "action"]}
            }}));
        }
        let ledger_active = self.config.storage_client.is_some();
        if task.context["dagNodeId"].as_str().is_some() {
            let can_write = task.context["writeScopes"]
                .as_array()
                .is_some_and(|scopes| !scopes.is_empty());
            let catalog = tofu_core_rs::engine::tools::surface::all_tool_specifications_ref();
            let mut specs: Vec<Value> = catalog
                .iter()
                .filter(|(name, _)| {
                    if matches!(name.as_str(), "recall_span" | "rule_board") && !ledger_active {
                        return false;
                    }
                    tofu_core_rs::engine::tools::tool_role_policy::dag_worker_tool(name, can_write)
                })
                .map(|(_, spec)| spec.clone())
                .collect();
            if can_write {
                specs.push(catalog
                    .get("integration_checkpoint")
                    .cloned()
                    .unwrap_or_else(|| json!({"type":"function","function":{"name":"integration_checkpoint","description":"Commit a verified worktree checkpoint.","parameters":{"type":"object","properties":{"note":{"type":"string"}},"additionalProperties":false}}})));
            }
            specs.sort_by(|a, b| {
                a["function"]["name"]
                    .as_str()
                    .cmp(&b["function"]["name"].as_str())
            });
            specs.dedup_by(|a, b| a["function"]["name"] == b["function"]["name"]);
            tools = Some(specs);
        } else if include_tools {
            if let Some(ctx_obj) = task.context.as_object() {
                let role = SessionRole::resolve_from_config(
                    ctx_obj,
                    Some(&self.config.data_root),
                    task.identity.owner_user_id,
                );
                if role.is_coordination_role() {
                    let specs = tools.get_or_insert_with(Vec::new);
                    let ws = self.workspace(task);
                    tofu_core_rs::engine::tools::surface::advertise_role_tools(
                        specs,
                        &tofu_core_rs::engine::tools::surface::ToolSurfaceOptions {
                            role,
                            config: ctx_obj,
                            ledger_active,
                            can_write_worker: false,
                            has_git_workspace: ws.join(".git").exists(),
                            conversation_input_allowed:
                                ProductionToolPort::permits_conversation_input(Some(ctx_obj)),
                            has_project_workspace: true,
                            mcp_tools: &[],
                        },
                    );
                    let has_coord_scope = ctx_obj
                        .contains_key(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
                        || matches!(
                            role,
                            SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator
                        );
                    if has_coord_scope {
                        for spec in tofu_core_rs::engine::serve::coordinator_report_specifications()
                        {
                            if let Some(name) = spec["function"]["name"].as_str() {
                                if !specs.iter().any(|existing| {
                                    existing["function"]["name"].as_str() == Some(name)
                                }) {
                                    specs.push(spec);
                                }
                            }
                        }
                    }
                    let poll_spec = tofu_core_rs::engine::serve::background_poll_specification();
                    if let Some(poll_name) = poll_spec["function"]["name"].as_str() {
                        if !specs.iter().any(|existing| {
                            existing["function"]["name"].as_str() == Some(poll_name)
                        }) {
                            specs.push(poll_spec);
                        }
                    }
                }
            }
        }
        let mut wire_extras = serde_json::Map::new();
        if let Some(ctx_obj) = task.context.as_object() {
            for key in [
                "_executable_tool_catalog",
                "_tool_wire_catalog",
                "_tool_search_mode",
                "_tool_search_fail_open",
                "_tool_search_catalog_size",
                "_tool_searchable_count",
                "_tool_schema_budget_tokens",
                "_tool_discovery_policy_by_name",
                "_frontend_selected_tool_names",
                "_required_direct_tool_names",
                "_programmatic_tool_calling",
                "_programmatic_stage",
                "_programmatic_tier",
                "_programmatic_eligible_tools",
                "_programmatic_exposure",
                "_force_local_programmatic",
                "_wire_tool_rows",
                "tool_choice",
            ] {
                if let Some(val) = ctx_obj.get(key) {
                    if !val.is_null() {
                        wire_extras.insert(key.to_owned(), val.clone());
                    }
                }
            }
        }
        let mut lifecycle_projection = None;
        if include_tools && task.context.get("headlessCheckpoint").is_none() {
            if let Some(specs) = tools.take().filter(|specs| !specs.is_empty()) {
                let empty_ctx = serde_json::Map::new();
                let ctx_obj = task.context.as_object().unwrap_or(&empty_ctx);
                let role = if task.context["dagNodeId"].as_str().is_some() {
                    SessionRole::TaskWorkerL2
                } else {
                    SessionRole::resolve_from_config(
                        ctx_obj,
                        Some(&self.config.data_root),
                        task.identity.owner_user_id,
                    )
                };
                let baseline_ns = "tool_wire_baseline_v1";
                let disclosure_ns = "tool_disclosure_state_v1";
                let baseline_key = format!(
                    "u{}:{}",
                    task.identity.owner_user_id, task.identity.conversation_id
                );
                let stored_baseline_row = if !task.identity.conversation_id.is_empty() {
                    self.config.storage_client.as_ref().and_then(|client| {
                        let get_p = json!({"namespace": baseline_ns, "key": baseline_key});
                        client
                            .query("record.get", get_p.as_object(), None, None)
                            .ok()
                            .filter(|v| !v.is_null())
                    })
                } else {
                    None
                };
                let prev_baseline = stored_baseline_row
                    .as_ref()
                    .and_then(|row| row.get("value"))
                    .or_else(|| ctx_obj.get("_toolWireBaseline"));
                let mut initial_disclosed_tools: Vec<String> = Vec::new();
                if !task.identity.conversation_id.is_empty() {
                    if let Some(client) = &self.config.storage_client {
                        let disc_p = json!({"namespace": disclosure_ns, "key": baseline_key});
                        if let Ok(row) = client.query("record.get", disc_p.as_object(), None, None)
                        {
                            if let Some(arr) = row.pointer("/value/names").and_then(Value::as_array)
                            {
                                initial_disclosed_tools = arr
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect();
                            }
                        }
                    }
                }
                let compaction_epoch = ctx_obj
                    .get("_compactionEpoch")
                    .or_else(|| ctx_obj.get("compactionEpoch"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let has_project_workspace = ctx_obj
                    .get("projectPath")
                    .or_else(|| ctx_obj.get("project_path"))
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.trim().is_empty());
                let mut deferred_deliverables = Vec::new();
                if !caller_supplied_tools || role != SessionRole::Unspecified {
                    let ws = self.workspace(task);
                    let surface_opts = tofu_core_rs::engine::tools::surface::ToolSurfaceOptions {
                        role,
                        config: ctx_obj,
                        ledger_active,
                        can_write_worker: false,
                        has_git_workspace: ws.join(".git").exists(),
                        conversation_input_allowed: ProductionToolPort::permits_conversation_input(
                            Some(ctx_obj),
                        ),
                        has_project_workspace,
                        mcp_tools: &[],
                    };
                    let surface_profile =
                        tofu_core_rs::engine::tools::SurfaceProfile::resolve(role, ctx_obj);
                    let tool_profile =
                        tofu_core_rs::engine::tools::surface::ToolProfile::from_config(ctx_obj);
                    if !(tool_profile.is_lean_coding() && role == SessionRole::Unspecified) {
                        deferred_deliverables.extend(
                            tofu_core_rs::engine::tools::surface::deferred_role_tool_specs(
                                &surface_opts,
                            ),
                        );
                    }
                    if tofu_core_rs::engine::tools::surface::should_enable_deliverables(
                        role,
                        ctx_obj,
                        surface_profile,
                        has_project_workspace,
                        tool_profile,
                    ) {
                        deferred_deliverables.extend(
                            tofu_core_rs::engine::tools::surface::deferred_deliverable_tool_specs(
                                role,
                            ),
                        );
                    }
                    if !tool_profile.is_lean_coding()
                        && ctx_obj.contains_key("_conversationExecutionIdentity")
                    {
                        deferred_deliverables.extend(
                            tofu_core_rs::engine::tools::surface::deferred_rich_response_tool_specs(
                                surface_profile,
                                false,
                            ),
                        );
                    }
                }
                let projection =
                    tofu_core_rs::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
                        specs,
                        &deferred_deliverables,
                        ctx_obj,
                        task.identity.owner_user_id,
                        &task.identity.conversation_id,
                        compaction_epoch,
                        prev_baseline,
                        &initial_disclosed_tools,
                    );
                if !task.identity.conversation_id.is_empty() {
                    if let Some(client) = &self.config.storage_client {
                        let baseline_unchanged = stored_baseline_row
                            .as_ref()
                            .and_then(|r| r.get("value"))
                            .is_some_and(|existing| existing == &projection.next_baseline);
                        if !baseline_unchanged {
                            let expected_ver = stored_baseline_row
                                .as_ref()
                                .and_then(|r| r.get("version"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let put_p = json!({
                                "namespace": baseline_ns,
                                "key": baseline_key,
                                "value": projection.next_baseline,
                                "expected_version": expected_ver,
                            });
                            let (put_p, cmd_id) = tool_baseline_command_id(
                                task.identity.owner_user_id,
                                &task.identity.attempt_id,
                                expected_ver,
                                put_p,
                            );
                            let _ = client.command(
                                "record.put",
                                put_p.as_object(),
                                Some(&cmd_id),
                                None,
                            );
                        }
                    }
                }
                for (k, v) in &projection.wire_extras {
                    wire_extras.insert(k.clone(), v.clone());
                }
                tools = Some(projection.wire_tools.clone());
                if let Ok(mut pending) = self.pending_lifecycle_tails.lock() {
                    pending.insert(
                        task.identity.attempt_id.clone(),
                        (projection.clone(), initial_disclosed_tools.clone()),
                    );
                }
                lifecycle_projection = Some((projection, initial_disclosed_tools));
            }
        }
        let wire_extras = (!wire_extras.is_empty()).then_some(wire_extras);
        let resolved_reasoning = provider.get("reasoning").cloned().or_else(|| {
            task.context
                .as_object()
                .and_then(tofu_core_rs::engine::tools::surface::resolve_reasoning_config)
        });
        let primary_inference_profile = routes
            .get(&task.model)
            .and_then(|targets| targets.first())
            .and_then(|target| target.inference_profile.clone())
            .or_else(|| {
                provider
                    .get("inferenceProfile")
                    .or_else(|| provider.get("inference_profile"))
                    .cloned()
            });
        Ok(ProjectedProvider {
            provider: Arc::new(ResilientStreamingProvider {
                routes,
                transport,
                retry: RetryBackoffConfig::default(),
                temperature: provider.get("temperature").and_then(Value::as_f64),
                tools,
                reasoning: resolved_reasoning,
                lineage: task.identity.conversation_id.clone(),
                working_dir: self.workspace(task).to_string_lossy().into_owned(),
                trace_id: format!("native-{}", task.identity.attempt_id),
                sleep_fn: None,
                circuit_breaker: Some(Arc::clone(&self.circuit_breaker)),
                wire_extras,
                oauth_manager: self.oauth_manager_for_owner(task.identity.owner_user_id),
                owner_user_id: task.identity.owner_user_id,
                lazy_fallback_routes: None,
            }),
            lifecycle_projection,
            primary_inference_profile,
        })
    }

    fn colab_host(&self, task: &StartRequest) -> Option<Arc<McpHostClient>> {
        let resources_enabled = self.permits_resource_tools(task)
            && task
                .context
                .as_object()
                .is_none_or(ProductionToolPort::permits_resource_execution)
            && tofu_front_host::routes::colab::has_client(&self.config.data_root.join("config"));
        resources_enabled
            .then(|| self.web_search_host(task.identity.owner_user_id))
            .flatten()
    }

    fn permits_timer_management(&self, task: &StartRequest) -> bool {
        self.config.storage_client.is_some()
            && task.context.get("headlessCheckpoint").is_none()
            && !task.identity.conversation_id.is_empty()
            && ProductionToolPort::permits_timer_management(task.context.as_object())
    }

    fn permits_resource_tools(&self, task: &StartRequest) -> bool {
        self.config.storage_client.is_some()
            && task.context.get("headlessCheckpoint").is_none()
            && !task.identity.conversation_id.is_empty()
            && ProductionToolPort::permits_conversation_input(task.context.as_object())
    }

    fn workspace(&self, task: &StartRequest) -> PathBuf {
        self.explicit_workspace(task)
            .unwrap_or_else(|| self.config.data_root.clone())
    }

    /// Resolve an explicit workspace directory configured on `task` (returning
    /// `None` for non-workspace chats that only fall back to `data_root`).
    pub fn explicit_workspace(&self, task: &StartRequest) -> Option<PathBuf> {
        task.context
            .get("workspace")
            .or_else(|| task.context.get("projectPath"))
            .or_else(|| task.context.get("project_path"))
            .or_else(|| task.context.get("workingDir"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    /// Authoritative shadow-git checkpoint store root shared with `tofu-front-host`
    /// (`routes.data_dir()`) and `tofu-engine serve` (`ctx.data_root`).
    pub fn checkpoint_store_root(&self) -> PathBuf {
        self.public_page_data_dir
            .clone()
            .or_else(|| {
                self.model_routing_config_dir
                    .as_ref()
                    .and_then(|dir| dir.parent().map(Path::to_path_buf))
            })
            .unwrap_or_else(|| self.config.data_root.clone())
    }

    /// Return the shared shadow-git checkpoint service bound to this host's data root.
    pub fn checkpoint_service(
        &self,
    ) -> tofu_core_rs::engine::tools::checkpoint_git::ShadowGitCheckpointService {
        tofu_core_rs::engine::tools::checkpoint_git::ShadowGitCheckpointService::new(Some(
            self.checkpoint_store_root(),
        ))
    }

    fn store(&self, task: &StartRequest) -> Result<Arc<dyn DurableStore>, HostError> {
        let Some(client) = &self.config.storage_client else {
            return Ok(Arc::new(MemoryStore::new()));
        };
        let identity = StorageIdentity {
            owner_user_id: task.identity.owner_user_id,
            conversation_id: task.identity.conversation_id.clone(),
            task_id: task.identity.task_id.clone(),
            turn_id: task.identity.turn_id.clone(),
            attempt_id: task.identity.attempt_id.clone(),
        };
        let initial_thinking = task
            .context
            .get("initialThinking")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let initial_tool_rounds = task
            .context
            .get("initialToolRounds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let proj_model = (!task.model.trim().is_empty()).then(|| task.model.clone());
        let proj_provider_id = task
            .context
            .get("preferredProviderId")
            .or_else(|| task.context.get("providerId"))
            .or_else(|| task.context.get("provider_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let proj_thinking_depth = task
            .context
            .get("thinkingDepth")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.trim().is_empty());
        let projection = Arc::new(
            LiveProjection::new(
                task.base_revision,
                1,
                task.content.clone(),
                initial_thinking,
                initial_tool_rounds,
            )
            .with_turn_metadata(proj_model, proj_provider_id, proj_thinking_depth),
        );
        let store = StorageV2DurableStore::new(
            Arc::clone(client),
            identity,
            CheckpointArchive {
                archive_id: format!("ckpt-{}", task.identity.attempt_id),
                created_at_ms: now_unix_ms(),
            },
            projection,
            Arc::new(tofu_core_rs::engine::serve::StorageQueueSteerRequeue::new(
                Arc::clone(client),
                task.context.clone(),
            )),
        )
        .map_err(|error| HostError::LaunchFailed {
            detail: format!("storage store: {}: {}", error.code, error.message),
        })?;
        // A scheduler that already claimed the durable worker job passes its
        // exact fence through the start context. The engine never invents a
        // claim; without one, storage enforces its own attempt checks.
        let worker_claim = task
            .context
            .get("workerClaim")
            .or_else(|| task.context.get("worker_claim"))
            .cloned();
        let flow_root = task
            .context
            .get("flowRootAttemptId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let store = match worker_claim {
            Some(claim) => store.with_publication_fence(claim, flow_root),
            None => store,
        };
        Ok(Arc::new(store))
    }

    fn redactor(&self) -> Arc<dyn SettlementRedactor> {
        match &self.config.storage_client {
            Some(client) => {
                let config_dir = self.model_routing_config_dir();
                Arc::new(StorageCredentialRedactor(
                    StorageProviderResolver::install_storage_redactor(client, &config_dir),
                ))
            }
            None => Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
        }
    }
}

fn ledger_config(
    task: &StartRequest,
    role: SessionRole,
    frame_id: u64,
    tool_tokens: u64,
) -> LedgerStorageConfig {
    let window = task
        .context
        .get("contextWindow")
        .or_else(|| task.context.get("context_window"))
        .and_then(Value::as_u64);
    let max_output = task
        .context
        .get("maxTokens")
        .or_else(|| task.context.get("max_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            task.context
                .as_object()
                .map(tofu_core_rs::engine::agent_runner::default_turn_max_tokens)
                .unwrap_or(4096)
        });
    let system_tokens: u64 = task
        .messages
        .iter()
        .filter(|message| message.role == tofu_core_rs::engine::types::Role::System)
        .map(|message| (message.content.len() as u64).div_ceil(4))
        .sum();
    let explicit_policy = task
        .context
        .get("ledgerPolicy")
        .or_else(|| task.context.get("ledger_policy"))
        .and_then(Value::as_str);
    let is_autopilot = task.context.get("dagCoordinatorWake") == Some(&Value::Bool(true))
        || task.context.get("autopilot").and_then(Value::as_bool) == Some(true)
        || task.context.get("goalRunId").is_some();
    let has_tools = task
        .context
        .get("provider")
        .and_then(|p| p.get("tools"))
        .and_then(Value::as_array)
        .is_none_or(|tools| !tools.is_empty())
        || task.context.get("dagNodeId").is_some();
    let role_str = match role {
        SessionRole::Unspecified => None,
        other => Some(other.as_str()),
    };
    let provider_id = task
        .context
        .get("preferredProviderId")
        .or_else(|| task.context.get("providerId"))
        .or_else(|| task.context.get("provider_id"))
        .or_else(|| task.context.pointer("/provider/providerId"))
        .and_then(Value::as_str);
    LedgerStorageConfig::select_for_model(
        window,
        max_output,
        tool_tokens.saturating_add(system_tokens),
        explicit_policy,
        role_str,
        frame_id,
        is_autopilot,
        has_tools,
        (!task.model.is_empty()).then_some(task.model.as_str()),
        provider_id,
    )
}

impl EnginePortsFactory for NativeEnginePortsFactory {
    fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
        Some(&self.command_registry)
    }

    fn human_gates(&self) -> Option<&Arc<PendingHumanGateRegistry>> {
        Some(&self.human_gates)
    }

    fn shadow_checkpoint_hook(
        &self,
        task: &StartRequest,
    ) -> Option<Arc<tofu_core_rs::engine::tools::checkpoint_git::TurnShadowCheckpointHook>> {
        if task.context.get("headlessCheckpoint").is_some()
            || task.context.get("plannerMode") == Some(&Value::Bool(true))
        {
            return None;
        }
        let ws = self.explicit_workspace(task)?;
        if !ws.is_dir() {
            return None;
        }
        Some(Arc::new(
            tofu_core_rs::engine::tools::checkpoint_git::TurnShadowCheckpointHook::new(
                ws,
                self.checkpoint_service(),
                task.identity.turn_id.clone(),
            ),
        ))
    }

    fn declarative_hooks(
        &self,
        task: &StartRequest,
    ) -> Option<Arc<tofu_core_rs::engine::hooks_declarative::DeclarativeHookRunner>> {
        if task.context.get("headlessCheckpoint").is_some()
            || task.context.get("plannerMode") == Some(&Value::Bool(true))
            || task.context.get("planMode") == Some(&Value::Bool(true))
            || task
                .context
                .get(PROJECT_CONSULTATION_MARKER)
                .is_some_and(Value::is_string)
            || task
                .context
                .get(tofu_contracts::project_file_grant::MARKER)
                .is_some_and(Value::is_string)
            || task
                .context
                .get(tofu_contracts::automation_agent::ATTEMPT_FIELD)
                .is_some_and(Value::is_object)
        {
            return None;
        }
        let empty_ctx = serde_json::Map::new();
        let ctx_obj = task.context.as_object().unwrap_or(&empty_ctx);
        let role = SessionRole::resolve_from_config(
            ctx_obj,
            Some(&self.config.data_root),
            task.identity.owner_user_id,
        );
        if role == SessionRole::Watchdog {
            return None;
        }
        let ws = self.explicit_workspace(task)?;
        let profile = tofu_core_rs::engine::tools::surface::ToolProfile::from_config(ctx_obj);
        tofu_core_rs::engine::hooks_declarative::discover_turn_hooks(&ws, ctx_obj, profile)
    }

    fn on_turn_settled(
        &self,
        task: &StartRequest,
        outcome: &tofu_core_rs::engine::session::SessionOutcome,
    ) {
        let Some(client) = self.config.storage_client.as_ref() else {
            return;
        };
        let conv_id = task.identity.conversation_id.as_str();
        if conv_id.is_empty() || task.identity.owner_user_id == 0 {
            return;
        }
        let watch_event = match outcome.kind {
            tofu_core_rs::engine::settlement::TerminalKind::Done
                if outcome.end_turn_reason.as_deref() == Some("awaiting_human")
                    || outcome.content.contains("[END_TURN: awaiting_human]") =>
            {
                Some(tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser)
            }
            tofu_core_rs::engine::settlement::TerminalKind::Done => {
                Some(tofu_contracts::conversation_supervision::WatchEvent::Completed)
            }
            tofu_core_rs::engine::settlement::TerminalKind::Error => {
                Some(tofu_contracts::conversation_supervision::WatchEvent::Failed)
            }
            tofu_core_rs::engine::settlement::TerminalKind::Aborted => None,
        };
        let Some(ev) = watch_event else {
            return;
        };
        let detail_key = if ev == tofu_contracts::conversation_supervision::WatchEvent::Failed {
            outcome.error_kind.as_deref().or(Some("turn_failed"))
        } else {
            Some(task.identity.attempt_id.as_str())
        };
        let _ = tofu_core_rs::engine::tools::conversation_supervision::dispatch_conversation_watch_transition(
            client,
            task.identity.owner_user_id,
            conv_id,
            ev,
            Some(task.identity.turn_id.as_str()),
            detail_key,
            serde_json::json!({
                "attempt_id": task.identity.attempt_id,
                "summary": tofu_contracts::conversation_supervision::excerpt_text(&outcome.content, 300),
                "error_kind": outcome.error_kind,
            }),
            Some(self.config.data_root.as_path()),
        );
    }

    fn enrich_messages(
        &self,
        task: &StartRequest,
        messages: &mut Vec<tofu_core_rs::engine::types::Message>,
    ) {
        if task.context.get("headlessCheckpoint").is_some()
            || task.context.get("plannerMode") == Some(&Value::Bool(true))
        {
            return;
        }
        let empty_ctx = serde_json::Map::new();
        let ctx_obj = task.context.as_object().unwrap_or(&empty_ctx);
        let role = SessionRole::resolve_from_config(
            ctx_obj,
            Some(&self.config.data_root),
            task.identity.owner_user_id,
        );
        let tool_profile = tofu_core_rs::engine::tools::surface::ToolProfile::from_config(ctx_obj);
        let compaction_epoch = ctx_obj
            .get("_compactionEpoch")
            .or_else(|| ctx_obj.get("compactionEpoch"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // Reconstruct prior conversation history on SQLite/Postgres (and
        // non-ledger wakes) when the caller only supplied the current prompt.
        let non_system_count = messages
            .iter()
            .filter(|m| m.role != tofu_core_rs::engine::types::Role::System)
            .count();
        if non_system_count <= 1
            && !task.identity.conversation_id.is_empty()
            && !task.identity.turn_id.is_empty()
            && task.context.get("dagNodeId").is_none()
        {
            if let Some(client) = &self.config.storage_client {
                if let Ok(history) = tofu_core_rs::engine::serve::load_turn_history_messages(
                    client,
                    task.identity.owner_user_id,
                    &task.identity.conversation_id,
                    &task.identity.turn_id,
                    ctx_obj,
                ) {
                    if history.len() > 1 {
                        let system_prefix: Vec<_> = messages
                            .iter()
                            .take_while(|m| m.role == tofu_core_rs::engine::types::Role::System)
                            .cloned()
                            .collect();
                        let mut rebuilt = system_prefix;
                        rebuilt.extend(
                            history
                                .into_iter()
                                .filter(|m| m.role != tofu_core_rs::engine::types::Role::System),
                        );
                        *messages = rebuilt;
                    }
                }
            }
        }
        let memory_enabled = task
            .context
            .get("memoryEnabled")
            .or_else(|| task.context.get("memory_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let data_root = (!self.config.data_root.as_os_str().is_empty())
            .then_some(self.config.data_root.as_path());
        let workspace = self.workspace(task);
        let workspace_opt = workspace.is_dir().then_some(workspace.as_path());
        if let (Some(client), Some(ws)) = (self.config.storage_client.as_deref(), workspace_opt) {
            if matches!(
                role,
                SessionRole::ProjectCoordinatorL1
                    | SessionRole::AttendedCoordinator
                    | SessionRole::GlobalRouterL0
            ) {
                tofu_core_rs::engine::ledger_runtime::bootstrap_online_coordinator_memory(
                    client,
                    task.identity.owner_user_id,
                    &task.identity.conversation_id,
                    0,
                    ws,
                );
            }
        }
        // Single-authority Layer-1 assembly (includes frozen `resource_context`
        // and static Turn-1 context, matching `execute_job.rs`).
        let has_system_msg = messages
            .iter()
            .any(|m| m.role == tofu_core_rs::engine::types::Role::System);
        if let Some(composed_layer1) =
            tofu_core_rs::engine::agent_runner::assemble_layer1_system_prompt(
                &tofu_core_rs::engine::agent_runner::Layer1AssemblyInput {
                    storage_client: self.config.storage_client.as_deref(),
                    owner_user_id: task.identity.owner_user_id,
                    conversation_id: &task.identity.conversation_id,
                    compaction_epoch,
                    attempt_id: &task.identity.attempt_id,
                    role: if !has_system_msg {
                        role
                    } else {
                        SessionRole::Unspecified
                    },
                    profile: tool_profile,
                    config: ctx_obj,
                    data_root,
                    workspace: workspace_opt,
                    include_resource_context: role != SessionRole::Watchdog
                        && !tool_profile.is_lean_coding(),
                    colab_execution_available: false,
                    resource_charter: None,
                    preloaded_routing_authority: None,
                    precomputed_stable_ctx: None,
                    precomputed_resource_ctx: None,
                    preloaded_layer1_snapshot: None,
                },
            )
        {
            let already = messages
                .iter()
                .take_while(|m| m.role == tofu_core_rs::engine::types::Role::System)
                .any(|m| m.content.contains(&composed_layer1));
            if !already {
                let end = messages
                    .iter()
                    .take_while(|m| m.role == tofu_core_rs::engine::types::Role::System)
                    .count();
                messages.insert(
                    end,
                    tofu_core_rs::engine::types::Message::text(
                        tofu_core_rs::engine::types::Role::System,
                        composed_layer1,
                    ),
                );
            }
        }
        tofu_core_rs::engine::session::consolidate_system_messages(messages);

        if role == SessionRole::Watchdog {
            return;
        }
        // Drain pending watchdog advisory, unread project mailbox, and
        // `tool_lifecycle` tail delta/disclosed tools into one Layer-4 ephemeral
        // `<system_turn_context>` message (matching `execute_job.rs`).
        let (wd_advisory, mailbox_blocks) = if !task.identity.conversation_id.is_empty() {
            if let Some(client) = &self.config.storage_client {
                let wd = tofu_core_rs::engine::serve::drain_pending_watchdog_messages(
                    client,
                    task.identity.owner_user_id,
                    &task.identity.conversation_id,
                );
                let mbox = workspace
                    .to_str()
                    .filter(|s| !s.is_empty())
                    .map(|ws| {
                        tofu_core_rs::engine::serve::drain_pending_project_mailbox(
                            client,
                            task.identity.owner_user_id,
                            ws,
                            &task.identity.conversation_id,
                        )
                    })
                    .unwrap_or_default();
                (wd, mbox)
            } else {
                (None, Vec::new())
            }
        } else {
            (None, Vec::new())
        };
        let lifecycle_tail = self
            .pending_lifecycle_tails
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&task.identity.attempt_id));
        let (proj_opt, disclosed_vec) = match lifecycle_tail {
            Some((proj, disc)) => (Some(proj), disc),
            None => (None, Vec::new()),
        };
        let last_user = messages
            .iter()
            .rev()
            .find(|m| m.role == tofu_core_rs::engine::types::Role::User && !m.is_meta)
            .map(|m| m.content.clone());
        let owner_request = matches!(
            role,
            SessionRole::GlobalRouterL0
                | SessionRole::AttendedCoordinator
                | SessionRole::ProjectCoordinatorL1
        )
        .then(|| {
            let client = self.config.storage_client.as_deref()?;
            if task.identity.owner_user_id == 0
                || task.identity.conversation_id.is_empty()
                || task.identity.turn_id.is_empty()
            {
                return None;
            }
            let reply = tofu_core_rs::engine::storage_v2::read_turn_record(
                client,
                task.identity.owner_user_id,
                &task.identity.conversation_id,
                &task.identity.turn_id,
            )
            .ok()?;
            tofu_core_rs::engine::storage_v2::resolve_owner_request_source(
                client,
                task.identity.owner_user_id,
                &task.identity.conversation_id,
                &reply,
            )
        })
        .flatten();
        if let Some(note_msg) = tofu_core_rs::engine::agent_runner::assemble_layer4_turn_context(
            tofu_core_rs::engine::agent_runner::Layer4TailInput {
                storage_client: self.config.storage_client.as_deref(),
                data_root,
                workspace: workspace_opt,
                owner_user_id: task.identity.owner_user_id,
                role,
                owner_request: owner_request.as_ref(),
                config: ctx_obj,
                last_user_text: last_user.as_deref(),
                memory_enabled,
                preloaded_memories: None,
                lifecycle_projection: proj_opt.as_ref(),
                initial_disclosed_tools: &disclosed_vec,
                watchdog_advisory: wd_advisory,
                mailbox_blocks,
            },
        ) {
            tofu_core_rs::engine::agent_runner::insert_layer4_turn_context(messages, note_msg);
        }
    }

    fn validate(&self, task: &StartRequest) -> Result<(), HostError> {
        if task.context.get("headlessCheckpoint").is_some() {
            return self.headless_ports(task).map(|_| ());
        }
        let requires_isolated_worktree = task
            .context
            .get("worktreePath")
            .or_else(|| task.context.get("worktree_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                if task.context.get("isolatedWorktree") == Some(&Value::Bool(true)) {
                    self.explicit_workspace(task)
                } else {
                    None
                }
            });
        if let Some(worktree) = requires_isolated_worktree {
            if !worktree.is_dir() {
                return Err(HostError::InvalidRequest {
                    field: "workspace",
                    detail: format!(
                        "workspace_unavailable: isolated worktree '{}' does not exist on disk",
                        worktree.display()
                    ),
                });
            }
        }
        self.provider(task)?;
        self.store(task).map(|_| ())
    }

    fn prepare(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        self.ports(task)
    }

    fn ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        if task.context.get("headlessCheckpoint").is_some() {
            return self.headless_ports(task);
        }
        let ProjectedProvider {
            provider,
            lifecycle_projection,
            primary_inference_profile,
        } = self.provider_with_projection(task, true)?;
        let read_vision_enabled = task
            .context
            .get("supportsVision")
            .or_else(|| task.context.get("supports_vision"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                tofu_core_rs::engine::provider_wire::model_supports_vision(
                    &task.model,
                    primary_inference_profile.as_ref(),
                )
            });
        let workspace = self.workspace(task);
        let workspace_for_pm = workspace.clone();
        let mut tools = ProductionToolPort::new(
            workspace,
            task.identity.owner_user_id,
            task.identity.task_id.clone(),
            Some(Arc::clone(&self.command_registry)),
            None,
        )
        .with_domain_cli(tofu_core_rs::engine::tools::DomainCliPool::new())
        .with_data_root(self.config.data_root.clone())
        .with_read_vision_enabled(read_vision_enabled);
        let has_project_workspace = task
            .context
            .get("projectPath")
            .or_else(|| task.context.get("project_path"))
            .or_else(|| task.context.get("workspace"))
            .and_then(Value::as_str)
            .is_some_and(|p| !p.trim().is_empty());
        let initial_role = task
            .context
            .as_object()
            .map(|ctx_obj| {
                SessionRole::resolve_from_config(
                    ctx_obj,
                    Some(&self.config.data_root),
                    task.identity.owner_user_id,
                )
            })
            .unwrap_or(SessionRole::Unspecified);
        if tofu_core_rs::engine::agent_runner::should_enforce_read_before_edit(
            initial_role,
            has_project_workspace,
        ) {
            tools = tools.with_read_before_edit(true);
            tools.seed_read_paths_from_messages(&task.messages);
        }
        if let Some(client_ref) = self.config.storage_client.clone() {
            tools = tools.with_channel_outbox_wake(Arc::new(move |owner: u64| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let wake_payload = json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox-wake"),
                    "value": {
                        "owner": owner,
                        "updatedAtMs": now,
                    },
                });
                let nonce = next_command_nonce();
                let (wake_payload, cmd_id) = channel_outbox_wake_command_id(
                    owner,
                    now,
                    std::process::id(),
                    nonce,
                    wake_payload,
                );
                let _ =
                    client_ref.command("record.put", wake_payload.as_object(), Some(&cmd_id), None);
            }));
        }
        if let Some(ctx_obj) = task.context.as_object() {
            tools = tools.with_disabled_tools(
                tofu_core_rs::engine::tools::surface::disabled_tool_set(ctx_obj),
            );
        }
        let search_enabled = task.context.as_object().is_none_or(web::search_enabled);
        let search_host = search_enabled
            .then(|| self.web_search_host(task.identity.owner_user_id))
            .flatten();
        tools = tools.with_managed_web_search(search_enabled, search_host);
        if task
            .context
            .as_object()
            .is_some_and(ProductionToolPort::permits_resource_execution)
        {
            tools.web_config.home_resources =
                self.public_page_data_dir
                    .clone()
                    .map(|data_dir| web::HomeResourceEndpoint {
                        data_dir,
                        owner: task.identity.owner_user_id,
                    });
        }
        tools.browser = self.browser_tools(task);
        if ProductionToolPort::permits_conversation_input(task.context.as_object())
            && !task.identity.conversation_id.is_empty()
        {
            tools = tools.with_command_stdin();
            if self.config.storage_client.is_some() {
                tools = tools.with_conversation_human_gates(
                    Arc::clone(&self.human_gates),
                    task.identity.turn_id.clone(),
                );
            }
        }
        if self.permits_timer_management(task) {
            tools = tools.with_timer_management(task.context.as_object());
        }
        if self.permits_resource_tools(task) {
            tools = tools.with_resource_tools();
            if let Some(host) = self.colab_host(task) {
                tools = tools.with_resource_execution(
                    self.config.data_root.join("config"),
                    host,
                    task.context.as_object(),
                );
            }
        }
        let frame_id = task
            .context
            .get("frameId")
            .or_else(|| task.context.get("frame_id"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(client) = &self.config.storage_client {
            tools = tools
                .with_storage(Arc::clone(client), task.identity.conversation_id.clone())
                .with_frame_id(frame_id);
        }
        let node_id = task
            .context
            .get("dagNodeId")
            .or_else(|| task.context.get("dag_node_id"))
            .and_then(Value::as_str);
        let role = task
            .context
            .as_object()
            .map(|ctx_obj| {
                SessionRole::resolve_from_config(
                    ctx_obj,
                    Some(&self.config.data_root),
                    task.identity.owner_user_id,
                )
            })
            .unwrap_or_else(|| {
                SessionRole::resolve(
                    task.context
                        .get("sessionRole")
                        .or_else(|| task.context.get("session_role"))
                        .and_then(Value::as_str),
                    node_id.is_some_and(|id| !id.trim().is_empty()),
                )
            });
        tools = tools.with_session_role(role);
        if let Some(ctx_obj) = task.context.as_object() {
            tools = tofu_core_rs::engine::serve::attach_embedded_coordinator_report(
                tools,
                self.config.storage_client.as_deref(),
                ctx_obj,
                task.identity.owner_user_id,
                &task.identity.conversation_id,
                &task.identity.turn_id,
                &task.identity.attempt_id,
            );
            if task.context.get("headlessCheckpoint").is_none() {
                tools = tofu_core_rs::engine::serve::attach_embedded_background_poll(
                    tools,
                    ctx_obj,
                    &self.config.data_root,
                    &task.identity.attempt_id,
                );
            }
        }
        if let Some(tool) = self.router_project.get().and_then(|factory| factory(task)) {
            tools = tools.with_router_project(tool);
        }
        if let Some(media) = self.media_provider.get().and_then(|factory| factory(task)) {
            tools = tools.with_media_provider(media);
        }
        if role == SessionRole::TaskWorkerL2
            && task.context["writeScopes"]
                .as_array()
                .is_none_or(Vec::is_empty)
        {
            tools = tools.with_dag_read_only();
        }
        if role == SessionRole::TaskWorkerL2 {
            if let (Some(client), Some(project), Some(node_id), Ok(owner)) = (
                &self.config.storage_client,
                task.context
                    .get("projectPath")
                    .or_else(|| task.context.get("project_path"))
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty()),
                node_id,
                i64::try_from(task.identity.owner_user_id),
            ) {
                tools = tools.with_dag_pulse(
                    crate::execution_host::dag_pulse::DispatchLeasePulse::start_with_fence(
                        Arc::clone(client),
                        owner,
                        project.to_owned(),
                        node_id.to_owned(),
                        task.identity.conversation_id.clone(),
                        Arc::clone(&self.storage_fence),
                    ),
                );
            }
        }
        if let Some((proj, disclosed)) = lifecycle_projection {
            tools = tools.with_lifecycle_projection(&proj, &disclosed);
        }
        let tool_schema_tokens = estimate_tool_schemas_tokens(
            task.context
                .get("provider")
                .and_then(|p| p.get("tools"))
                .and_then(Value::as_array)
                .map(Vec::as_slice),
        );
        let config = ledger_config(task, role, frame_id, tool_schema_tokens);
        // The unified context ledger (`turn.ledger.*` / `turn.compaction.*` /
        // `turn.frame.fold` / `turn.rule_board.mutate`) runs through the shared
        // `tofu-compaction::context_ledger` engine on TofuDB, SQLite, and
        // PostgreSQL alike.
        let (ledger, compaction) = match self.config.storage_client.as_ref() {
            Some(client) => {
                // One process-wide compaction pool shared across all tasks on
                // this host; each task holds only a lightweight scoped handle
                // whose Drop never blocks or stops in-flight archival seals.
                let summarizer = self.compaction_summarizer(task, client);
                let compaction_events = self.push_hub.as_ref().map(|hub| {
                    push_compaction_event_hook(Arc::clone(hub), task.identity.owner_user_id)
                });
                let mut worker = self.shared_compaction_pool(client).scoped_handle(
                    summarizer,
                    compaction_events,
                    config.clone(),
                );
                if role.is_coordination_role()
                    && role != SessionRole::Watchdog
                    && workspace_for_pm.is_dir()
                {
                    worker = worker.with_project_memory(workspace_for_pm);
                }
                (
                    Some(Arc::new(StorageLedgerPort::new(Arc::clone(client), config))
                        as Arc<dyn tofu_core_rs::engine::ports::ContextLedgerPort>),
                    Some(worker as Arc<dyn tofu_core_rs::engine::ports::CompactionWorkerPort>),
                )
            }
            None => (None, None),
        };
        let context_budget = task
            .context
            .get("contextWindow")
            .or_else(|| task.context.get("context_window"))
            .or_else(|| {
                task.context
                    .get("provider")
                    .and_then(|p| p.get("contextWindow").or_else(|| p.get("context_window")))
            })
            .and_then(Value::as_u64)
            .filter(|window| *window > 0)
            .map(|window| {
                let max_output = task
                    .context
                    .get("maxTokens")
                    .or_else(|| task.context.get("max_tokens"))
                    .or_else(|| {
                        task.context
                            .get("provider")
                            .and_then(|p| p.get("maxTokens").or_else(|| p.get("max_tokens")))
                    })
                    .and_then(Value::as_u64)
                    .unwrap_or(4096);
                let provider_id = task
                    .context
                    .get("preferredProviderId")
                    .or_else(|| task.context.get("providerId"))
                    .or_else(|| task.context.get("provider_id"))
                    .or_else(|| task.context.pointer("/provider/providerId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut cfg =
                    ContextBudgetConfig::new(&task.identity.conversation_id, window, max_output)
                        .with_model(task.model.clone(), provider_id);
                cfg.tool_schema_tokens = tool_schema_tokens;
                cfg.max_inline_tool_chars = task
                    .context
                    .get("maxInlineToolChars")
                    .or_else(|| task.context.get("max_inline_tool_chars"))
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(DEFAULT_MAX_INLINE_TOOL_CHARS);
                cfg.is_dispatch_coordinator = matches!(
                    role,
                    SessionRole::GlobalRouterL0 | SessionRole::ProjectCoordinatorL1
                );
                cfg
            });
        let scratch_dir = tools.session_scratch_dir().or_else(|| {
            (!self.config.data_root.as_os_str().is_empty()).then(|| {
                self.config
                    .data_root
                    .join("scratch")
                    .join(&task.identity.task_id)
            })
        });
        if let Some(ref sdir) = scratch_dir {
            tools = tools.with_tool_output_scratch_dir(sdir.clone());
        }
        let artifact_offloader = self.config.storage_client.as_ref().map(|client| {
            let mut offloader = StorageArtifactOffloader::new(
                Arc::clone(client),
                task.identity.owner_user_id,
                &task.identity.conversation_id,
                &task.identity.task_id,
                &task.identity.attempt_id,
            );
            if let Some(sdir) = scratch_dir {
                offloader = offloader.with_scratch_dir(sdir);
            }
            Arc::new(offloader) as Arc<dyn ArtifactOffloadPort>
        });
        let mut tool_schemas = tools.tool_schemas.clone();
        for (name, schema) in
            crate::execution_host::engine::extract_context_tool_schemas(&task.context)
        {
            tool_schemas.entry(name).or_insert(schema);
        }
        Ok(EnginePorts {
            provider,
            tools: Arc::new(tools),
            store: self.store(task)?,
            redactor: self.redactor(),
            ledger,
            compaction,
            context_budget,
            artifact_offloader,
            tool_schemas: Some(tool_schemas),
        })
    }
}

fn config_dir(data_root: &Path) -> PathBuf {
    if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.to_path_buf()
    }
}

static COMMAND_ID_NONCE: AtomicU64 = AtomicU64::new(1);

fn next_command_nonce() -> u64 {
    COMMAND_ID_NONCE.fetch_add(1, AtomicOrdering::Relaxed)
}

fn compaction_usage_command_id(
    owner_user_id: u64,
    task_id: &str,
    ts_ms: u64,
    nonce: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("compaction-usage:{task_id}:{ts_ms}:{nonce}");
    let fallback_prefix = format!("compaction-usage:{owner_user_id}:{ts_ms}:{nonce}");
    content_addressed_command_id(
        "record.put",
        owner_user_id as i64,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn channel_outbox_wake_command_id(
    owner_user_id: u64,
    now_ms: i64,
    pid: u32,
    nonce: u64,
    payload: Value,
) -> (Value, String) {
    let prefix = format!("channel-outbox-wake:{owner_user_id}:{now_ms}:{pid}:{nonce}");
    content_addressed_command_id(
        "record.put",
        owner_user_id as i64,
        &prefix,
        &prefix,
        payload,
    )
}

fn tool_baseline_command_id(
    owner_user_id: u64,
    attempt_id: &str,
    expected_ver: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("tool-baseline:{attempt_id}:{expected_ver}");
    let fallback_prefix = format!(
        "tool-baseline:{owner_user_id}:{expected_ver}:{}",
        tofu_bytes_util::sha256_hex(attempt_id.as_bytes())
    );
    content_addressed_command_id(
        "record.put",
        owner_user_id as i64,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// A caller-supplied port factory closure.
type PortsFactoryFn = dyn Fn(&StartRequest) -> Result<EnginePorts, HostError> + Send + Sync;

/// A factory over caller-supplied ports (scripted tests, specialized
/// single-owner compositions).
pub struct FnEnginePortsFactory {
    factory: Box<PortsFactoryFn>,
}

impl FnEnginePortsFactory {
    pub fn new(
        factory: impl Fn(&StartRequest) -> Result<EnginePorts, HostError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Box::new(factory),
        }
    }
}

impl EnginePortsFactory for FnEnginePortsFactory {
    fn ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        (self.factory)(task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_host::ops::TaskIdentity;
    use tofu_storage_client::{ClientConfig, StorageBackend};

    #[test]
    fn sqlite_backend_attaches_unified_context_ledger() {
        let mut cfg =
            ClientConfig::new("127.0.0.1", 1, b"0123456789abcdef0123456789abcdef", 7, None);
        cfg.backend = StorageBackend::Sqlite;
        let client = Arc::new(StorageV2Client::new(cfg).unwrap());
        let dir =
            std::env::temp_dir().join(format!("tofu-sqlite-ledger-gate-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: dir.clone(),
            storage_client: Some(client),
            default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
            default_provider_api_key: Some("k".into()),
            default_protocol: Some("openai".into()),
        });
        let task = StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: "t1".into(),
                conversation_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
            },
            model: "gpt-4.1".into(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: Vec::new(),
            content: String::new(),
            base_revision: 0,
            context: json!({"frameId": 4}),
        };
        let ports = factory.ports(&task).unwrap();
        assert!(
            ports.ledger.is_some() && ports.compaction.is_some(),
            "SQLite storage backend must attach the unified context ledger"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_transport_is_shared_across_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: dir.path().into(),
            storage_client: None,
            default_provider_base_url: None,
            default_provider_api_key: None,
            default_protocol: None,
        });
        let t1 = factory.shared_provider_transport(7).unwrap();
        let t2 = factory.shared_provider_transport(7).unwrap();
        assert!(
            Arc::ptr_eq(&t1, &t2),
            "provider tasks must share one pooled HttpStreamingTransport"
        );
        assert!(!Arc::ptr_eq(
            &t1,
            &factory.shared_provider_transport(8).unwrap()
        ));
        let other = factory.with_model_routing_config_dir(dir.path().join("other"));
        assert!(!Arc::ptr_eq(
            &t1,
            &other.shared_provider_transport(7).unwrap()
        ));
    }

    #[test]
    fn provider_reconciles_deferred_mcp_tools_into_wire_extras() {
        let dir =
            std::env::temp_dir().join(format!("tofu-storage-wire-extras-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: dir.clone(),
            storage_client: None,
            default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
            default_provider_api_key: Some("k".into()),
            default_protocol: Some("openai".into()),
        });
        let task = StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: "t-mcp".into(),
                conversation_id: "conv-mcp".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
            },
            model: "gpt-4.1".into(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: Vec::new(),
            content: String::new(),
            base_revision: 0,
            context: json!({
                "provider": {
                    "tools": [
                        {
                            "type": "function",
                            "function": {
                                "name": "mcp__demo__search",
                                "description": "Search demo MCP",
                                "parameters": {"type": "object", "properties": {}}
                            }
                        }
                    ]
                }
            }),
        };
        let projection = factory
            .provider_with_projection(&task, true)
            .unwrap()
            .lifecycle_projection;
        let (proj, _) = projection.expect("lifecycle projection attached for non-empty tools");
        assert!(proj.search_gateway_active);
        assert!(proj.wire_extras.contains_key("_executable_tool_catalog"));
        assert!(proj.wire_extras.contains_key("_tool_wire_catalog"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_compaction_summarizer_defers_resolution_and_strips_messages_and_tools() {
        let cfg = ClientConfig::new("127.0.0.1", 1, b"0123456789abcdef0123456789abcdef", 7, None);
        let client = Arc::new(StorageV2Client::new(cfg).unwrap());
        let dir = std::env::temp_dir().join(format!("tofu-lazy-compaction-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: dir.clone(),
            storage_client: Some(Arc::clone(&client)),
            default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
            default_provider_api_key: Some("k".into()),
            default_protocol: Some("openai".into()),
        });
        let task = StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: "t-lazy".into(),
                conversation_id: "conv-lazy".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
            },
            model: "gpt-4.1".into(),
            fallback_model: Some("gpt-4.1-mini".into()),
            auto_turn_retry_max: 0,
            messages: vec![tofu_core_rs::engine::types::Message::text(
                tofu_core_rs::engine::types::Role::User,
                "large prompt body that must never be cloned into compaction spec",
            )],
            content: "large assistant body".into(),
            base_revision: 0,
            context: json!({
                "provider": {
                    "baseUrl": "http://127.0.0.1:1/v1",
                    "reasoning": {"effort": "high"},
                    "tools": [{"type": "function", "function": {"name": "read_file"}}]
                }
            }),
        };
        let spec = LazyCompactionSpec::capture(&factory, &task, &client);
        assert!(spec.fallback_context["provider"].get("tools").is_none());
        assert!(spec.fallback_context["provider"].get("reasoning").is_none());
        assert_eq!(spec.fallback_context["provider"]["maxTokens"], 2048);

        let lazy = LazyCompactionSummarizer::new(spec);
        // Resolution must remain uninitialized until a compaction ticket runs.
        assert!(lazy.resolved.get().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn tool_baseline_command_id_changes_with_payload_or_version_and_is_idempotent() {
        let p1 = json!({
            "namespace": "tool_wire_baseline_v1",
            "key": "u7:conv-1",
            "value": {"tools": ["read_file"], "epoch": 1},
            "expected_version": 0,
        });
        let p1_reordered = json!({
            "expected_version": 0,
            "value": {"epoch": 1, "tools": ["read_file"]},
            "key": "u7:conv-1",
            "namespace": "tool_wire_baseline_v1",
        });
        let p2 = json!({
            "namespace": "tool_wire_baseline_v1",
            "key": "u7:conv-1",
            "value": {"tools": ["read_file", "write_file"], "epoch": 1},
            "expected_version": 0,
        });
        let (_, id_a) = tool_baseline_command_id(7, "att-1", 0, p1.clone());
        let (_, id_a_repeat) = tool_baseline_command_id(7, "att-1", 0, p1_reordered);
        let (_, id_b) = tool_baseline_command_id(7, "att-1", 0, p2);
        let (_, id_v1) = tool_baseline_command_id(7, "att-1", 1, p1.clone());
        let (_, id_owner) = tool_baseline_command_id(8, "att-1", 0, p1.clone());
        let (_, id_other_key) = tool_baseline_command_id(
            7,
            "att-1",
            0,
            json!({
                "namespace": "tool_wire_baseline_v1",
                "key": "u7:conv-2",
                "value": {"tools": ["read_file"], "epoch": 1},
                "expected_version": 0,
            }),
        );
        assert_eq!(id_a, id_a_repeat, "key insertion order must not change id");
        assert!(is_lower_hex_of_len(
            id_a.strip_prefix("tool-baseline:att-1:0:").expect("prefix"),
            16
        ));
        assert_ne!(id_a, id_b);
        assert_ne!(id_a, id_v1);
        assert_ne!(id_a, id_owner);
        assert_ne!(id_a, id_other_key);
        assert_ne!(next_command_nonce(), next_command_nonce());

        // Exact 200 vs 201 byte boundary: "tool-baseline:" (14) + attempt + ":0:" (3) + 16 = 33 + attempt.
        let limit = crate::dispatch_effects::MAX_RECEIPT_COMMAND_ID_BYTES;
        let exact_attempt = "a".repeat(limit - 33);
        let (_, at_200) = tool_baseline_command_id(7, &exact_attempt, 0, p1.clone());
        assert_eq!(at_200.len(), limit);
        assert!(at_200.starts_with(&format!("tool-baseline:{exact_attempt}:0:")));

        let over_attempt = "a".repeat(limit + 1 - 33);
        for bad in [
            over_attempt.clone(),
            "b".repeat(limit + 1 - 33),
            "会".repeat(80),
            "att\rbad".to_owned(),
            "att\nbad".to_owned(),
            "att\0bad".to_owned(),
        ] {
            let (_, fb) = tool_baseline_command_id(7, &bad, 0, p1.clone());
            assert!(fb.len() <= limit, "fallback exceeds {limit} bytes: {fb}");
            assert!(
                !fb.bytes().any(|b| b.is_ascii_control()),
                "control byte: {fb:?}"
            );
            let expected_prefix = format!(
                "tool-baseline:7:0:{}:",
                tofu_bytes_util::sha256_hex(bad.as_bytes())
            );
            let digest = fb
                .strip_prefix(&expected_prefix)
                .unwrap_or_else(|| panic!("unexpected tool-baseline fallback {fb}"));
            assert!(is_lower_hex_of_len(digest, 64));
        }
        let (_, fb_a) = tool_baseline_command_id(7, &over_attempt, 0, p1.clone());
        let (_, fb_b) = tool_baseline_command_id(7, &"b".repeat(limit + 1 - 33), 0, p1.clone());
        assert_ne!(fb_a, fb_b, "distinct oversized attempts must not collide");

        let (_, extreme) = tool_baseline_command_id(u64::MAX, &"x".repeat(250), u64::MAX, p1);
        assert!(extreme.len() <= limit);
    }

    #[test]
    fn compaction_usage_and_channel_outbox_wake_command_ids_are_canonical_and_bounded() {
        let limit = crate::dispatch_effects::MAX_RECEIPT_COMMAND_ID_BYTES;
        let usage_a = json!({
            "namespace": "compaction_usage_v1",
            "key": "u7:conv-1:1700000000000",
            "value": {"taskId": "task-1", "promptTokens": 10, "completionTokens": 2},
        });
        let usage_b = json!({
            "value": {"completionTokens": 2, "promptTokens": 10, "taskId": "task-1"},
            "key": "u7:conv-1:1700000000000",
            "namespace": "compaction_usage_v1",
        });
        let (_, u1) =
            compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 3, usage_a.clone());
        let (_, u2) = compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 3, usage_b);
        let (_, u_owner) =
            compaction_usage_command_id(8, "task-1", 1_700_000_000_000, 3, usage_a.clone());
        let (_, u_nonce) =
            compaction_usage_command_id(7, "task-1", 1_700_000_000_000, 4, usage_a.clone());
        assert_eq!(
            u1, u2,
            "key insertion order must not change compaction-usage id"
        );
        assert!(is_lower_hex_of_len(
            u1.strip_prefix("compaction-usage:task-1:1700000000000:3:")
                .expect("prefix"),
            16
        ));
        assert_ne!(u1, u_owner);
        assert_ne!(u1, u_nonce);

        // Exact 200 vs 201 byte boundary: "compaction-usage:" (17) + task + ":1700000000000:3:" (17) + 16 = 50 + task.
        let exact_task = "t".repeat(limit - 50);
        let (_, u_at_200) =
            compaction_usage_command_id(7, &exact_task, 1_700_000_000_000, 3, usage_a.clone());
        assert_eq!(u_at_200.len(), limit);
        assert!(u_at_200.starts_with(&format!("compaction-usage:{exact_task}:1700000000000:3:")));

        for bad in [
            "t".repeat(limit + 1 - 50),
            "会".repeat(80),
            "task\rbad".to_owned(),
            "task\nbad".to_owned(),
            "task\0bad".to_owned(),
        ] {
            let mut p = usage_a.clone();
            p["value"]["taskId"] = json!(bad);
            let (_, fb) = compaction_usage_command_id(7, &bad, 1_700_000_000_000, 3, p);
            assert!(fb.len() <= limit, "fallback exceeds {limit} bytes: {fb}");
            assert!(!fb.bytes().any(|b| b.is_ascii_control()));
            let digest = fb
                .strip_prefix("compaction-usage:7:1700000000000:3:")
                .unwrap_or_else(|| panic!("unexpected compaction-usage fallback {fb}"));
            assert!(is_lower_hex_of_len(digest, 64));
        }
        let (_, u_extreme) =
            compaction_usage_command_id(u64::MAX, &"t".repeat(250), u64::MAX, u64::MAX, usage_a);
        assert!(u_extreme.len() <= limit);

        let wake_a = json!({
            "namespace": "channels.v1",
            "user_id": 7,
            "key": "u7/outbox-wake",
            "value": {"owner": 7, "updatedAtMs": 1_700_000_000_000_i64},
        });
        let wake_b = json!({
            "value": {"updatedAtMs": 1_700_000_000_000_i64, "owner": 7},
            "key": "u7/outbox-wake",
            "user_id": 7,
            "namespace": "channels.v1",
        });
        let mut wake_diff = wake_a.clone();
        wake_diff["value"]["updatedAtMs"] = json!(1_700_000_000_001_i64);
        let (_, w1) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_a.clone());
        let (_, w2) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_b);
        let (_, w_diff) = channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 9, wake_diff);
        let (_, w_nonce) =
            channel_outbox_wake_command_id(7, 1_700_000_000_000, 42, 10, wake_a.clone());
        assert_eq!(w1, w2, "key insertion order must not change wake id");
        assert!(is_lower_hex_of_len(
            w1.strip_prefix("channel-outbox-wake:7:1700000000000:42:9:")
                .expect("prefix"),
            16
        ));
        assert_ne!(
            w1, w_diff,
            "different payload must produce different wake id"
        );
        assert_ne!(w1, w_nonce);

        let (_, w_extreme) =
            channel_outbox_wake_command_id(u64::MAX, i64::MIN, u32::MAX, u64::MAX, wake_a);
        assert!(w_extreme.len() <= limit);
        assert!(!w_extreme.bytes().any(|b| b.is_ascii_control()));
    }

    #[test]
    fn native_factory_gates_read_vision_by_model_and_profile() {
        use tofu_core_rs::engine::cancel::CancelToken;
        use tofu_core_rs::engine::types::{ToolCall, ToolRun};

        let ws = tempfile::tempdir().unwrap();
        let gif = b"GIF89a\x04\x00\x05\x00\x80\x00\x00\x00\x00\x00\xFF\xFF\xFF\x3B";
        std::fs::write(ws.path().join("dot.gif"), gif).unwrap();
        let data_root = tempfile::tempdir().unwrap();
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: data_root.path().to_path_buf(),
            storage_client: None,
            default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
            default_provider_api_key: Some("k".into()),
            default_protocol: Some("openai".into()),
        });
        let make_task = |model: &str, ctx: Value| StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: format!("t-vis-{model}"),
                conversation_id: "conv-vis".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
            },
            model: model.into(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: Vec::new(),
            content: String::new(),
            base_revision: 0,
            context: ctx,
        };
        let ws_str = ws.path().to_string_lossy().to_string();
        let read_call = ToolCall {
            id: "r1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "dot.gif"}).to_string(),
        };
        let cancel = CancelToken::new();

        // Vision model stages image bytes through `ProductionToolPort`.
        let vis_ports = factory
            .ports(&make_task("gpt-5.4", json!({"workspace": ws_str})))
            .unwrap();
        let ToolRun::Finished {
            is_error: false, ..
        } = vis_ports.tools.run(&read_call, &cancel)
        else {
            panic!("expected read_file ok");
        };
        assert_eq!(vis_ports.tools.drain_pending_tool_images().len(), 1);

        // Known text-only model skips staging image bytes.
        let txt_ports = factory
            .ports(&make_task("deepseek-r1", json!({"workspace": ws_str})))
            .unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = txt_ports.tools.run(&read_call, &cancel)
        else {
            panic!("expected read_file ok");
        };
        assert!(output.contains("does not support vision"), "{output}");
        assert!(txt_ports.tools.drain_pending_tool_images().is_empty());

        // Explicit inference_profile.vision = false overrides model name.
        let prof_ports = factory
            .ports(&make_task(
                "gpt-5.4",
                json!({
                    "workspace": ws_str,
                    "provider": {"inferenceProfile": {"vision": false}}
                }),
            ))
            .unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = prof_ports.tools.run(&read_call, &cancel)
        else {
            panic!("expected read_file ok");
        };
        assert!(output.contains("does not support vision"), "{output}");
        assert!(prof_ports.tools.drain_pending_tool_images().is_empty());
    }

    #[test]
    fn native_factory_discovers_workspace_hooks_and_skips_restricted_contexts() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".tofu")).unwrap();
        std::fs::write(
            ws.path().join(".tofu/hooks.json"),
            json!({"PreToolUse": [{"matcher": "write_file", "command": "exit 0"}]}).to_string(),
        )
        .unwrap();
        let data_root = tempfile::tempdir().unwrap();
        let factory = NativeEnginePortsFactory::new(NativeEngineConfig {
            data_root: data_root.path().to_path_buf(),
            storage_client: None,
            default_provider_base_url: Some("http://127.0.0.1:1/v1".into()),
            default_provider_api_key: Some("k".into()),
            default_protocol: Some("openai".into()),
        });
        let ws_str = ws.path().to_string_lossy().to_string();
        let task_with = |ctx: Value| StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: "t-hook".into(),
                conversation_id: "conv-hook".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
            },
            model: "gpt-5.4".into(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: Vec::new(),
            content: String::new(),
            base_revision: 0,
            context: ctx,
        };

        assert!(factory
            .declarative_hooks(&task_with(json!({"workspace": ws_str})))
            .is_some());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, "enableAutoHooks": false})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, "toolProfile": "minimal"})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, "sessionRole": "watchdog"})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, "plannerMode": true})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(json!({"workspace": ws_str, "planMode": true})))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, "headlessCheckpoint": {}})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(
                json!({"workspace": ws_str, PROJECT_CONSULTATION_MARKER: "c1"})
            ))
            .is_none());
        assert!(factory
            .declarative_hooks(&task_with(json!({
                "workspace": ws_str,
                tofu_contracts::project_file_grant::MARKER: "g1"
            })))
            .is_none());
        assert!(factory.declarative_hooks(&task_with(json!({}))).is_none());
    }
}
