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
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tofu_core_rs::engine::memory_store::MemoryStore;
use tofu_core_rs::engine::ports::{DurableStore, StoreError};
use tofu_core_rs::engine::provider_adapters::ProviderVendor;
use tofu_core_rs::engine::provider_routing::{ProviderDialect, StorageProviderResolver};
use tofu_core_rs::engine::provider_wire::{
    HttpStreamingTransport, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use tofu_core_rs::engine::redaction::{ExactValueRedactor, SettlementRedactor};
use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use tofu_core_rs::engine::serve::LiveProjection;
use tofu_core_rs::engine::storage_v2::{
    CheckpointArchive, PaidHeadlessRoute, SteerRequeue, StorageCredentialRedactor, StorageIdentity,
    StorageV2DurableStore,
};
use tofu_core_rs::engine::tools::{web, McpHostClient, ProductionToolPort, SessionRole};
use tofu_core_rs::wire::Protocol;
use tofu_storage_client::StorageV2Client;

use crate::compaction_worker::{
    ClientCompactionStorage, LedgerStorageConfig, ProviderCompactionSummarizer,
    ResidentCompactionWorker, StorageLedgerPort,
};
use crate::engine::{EnginePorts, EnginePortsFactory};
use crate::error::HostError;
use crate::ops::StartRequest;

mod headless;

pub type HeadlessRoundSettlement = Box<dyn FnOnce(Value) -> Result<(), String> + Send>;
pub type PaidHeadlessAdmitter = dyn Fn(&PaidHeadlessRoute, &str) -> Result<HeadlessRoundSettlement, String> + Send + Sync;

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
pub type RouterProjectFactory = dyn Fn(&StartRequest) -> Option<Arc<tofu_core_rs::engine::tools::RouterProjectTool>> + Send + Sync;

pub struct NativeEnginePortsFactory {
    config: NativeEngineConfig,
    command_registry: Arc<ActiveTurnRegistry>,
    human_gates: Arc<PendingHumanGateRegistry>,
    browser: Option<Arc<tofu_browser::bridge::BrowserBridge>>,
    router_project: std::sync::OnceLock<Arc<RouterProjectFactory>>,
    search: Option<SearchHosts>,
    public_page_data_dir: Option<PathBuf>,
    model_routing_config_dir: Option<PathBuf>,
    paid_headless_admitter: Option<Arc<PaidHeadlessAdmitter>>,
}

struct SearchHosts {
    binary: PathBuf,
    config_dir: PathBuf,
    clients: Mutex<HashMap<u64, Arc<McpHostClient>>>,
}

impl NativeEnginePortsFactory {
    pub fn new(config: NativeEngineConfig) -> Self {
        Self {
            config,
            command_registry: ActiveTurnRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            browser: None,
            router_project: std::sync::OnceLock::new(),
            search: None,
            public_page_data_dir: None,
            model_routing_config_dir: None,
            paid_headless_admitter: None,
        }
    }

    pub fn install_router_project(&self, factory: Arc<RouterProjectFactory>) {
        let _ = self.router_project.set(factory);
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
    ) -> EnginePorts {
        EnginePorts { provider, tools, store, redactor: self.redactor(), ledger: None, compaction: None }
    }

    pub fn human_gates(&self) -> &Arc<PendingHumanGateRegistry> {
        &self.human_gates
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
        let owner_route = task.context.get("headlessCheckpoint")
            .and_then(|_| task.context["headlessRoute"].as_object());
        let dispatch_route = self.config.storage_client.as_ref().and_then(|client| {
            let dispatch = task.context["dagNodeId"].is_string() || task.context["dagCoordinatorWake"] == true;
            (dispatch && self.config.default_provider_base_url.is_none()).then(|| {
                serde_json::Map::from_iter([("tenantId".to_owned(), json!(
                    client.tenant_id().map(|tenant| tenant.to_string()).unwrap_or_default()
                ))])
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
            identity: crate::TaskIdentity {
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
    }

    fn provider_with_owner_route(
        &self,
        task: &StartRequest,
        owner_route: Option<&serde_json::Map<String, Value>>,
        include_tools: bool,
    ) -> Result<Arc<dyn tofu_core_rs::engine::ports::ProviderPort>, HostError> {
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
            .unwrap_or(4096);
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
            routes.insert(
                fallback.clone(),
                vec![WireEndpointTarget {
                    wire_model_id: fallback.clone(),
                    base_url,
                    api_key,
                    protocol,
                    extra_headers: Vec::new(),
                    inference_profile: None,
                    max_tokens,
                }],
            );
        }
        let transport = Arc::new(HttpStreamingTransport::new().map_err(|error| {
            HostError::LaunchFailed {
                detail: format!("provider transport: {error:?}"),
            }
        })?);
        let mut tools = include_tools.then(|| provider.get("tools").and_then(Value::as_array).cloned()).flatten();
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
                if !specs.is_empty() { tools = Some(specs); }
            }
        }
        if include_tools && self.router_project.get().and_then(|factory| factory(task)).is_some() {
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
        if task.context["dagNodeId"].as_str().is_some() {
            let can_write = task.context["writeScopes"].as_array().is_some_and(|scopes| !scopes.is_empty());
            let schemas = tofu_core_rs::engine::tools::registry::builtin_tool_schemas()
                .into_iter().collect::<std::collections::BTreeMap<_, _>>();
            tools = Some(schemas.into_iter()
                .filter(|(name, _)| tofu_core_rs::engine::tools::tool_role_policy::dag_worker_tool(name, can_write))
                .map(|(name, schema)| json!({"type":"function","function":{"name":name,"parameters":schema}}))
                .collect());
        }
        Ok(Arc::new(ResilientStreamingProvider {
            routes,
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: provider.get("temperature").and_then(Value::as_f64),
            tools,
            reasoning: provider.get("reasoning").cloned(),
            lineage: task.identity.conversation_id.clone(),
            working_dir: self.workspace(task).to_string_lossy().into_owned(),
            trace_id: format!("native-{}", task.identity.attempt_id),
            sleep_fn: None,
            circuit_breaker: None,
        }))
    }

    fn colab_host(&self, task: &StartRequest) -> Option<Arc<McpHostClient>> {
        let resources_enabled = self.permits_resource_tools(task)
            && task.context.as_object().is_none_or(ProductionToolPort::permits_resource_execution)
            && self.config.data_root.join("config").join("colab-oauth.json").is_file();
        resources_enabled.then(|| self.web_search_host(task.identity.owner_user_id)).flatten()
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
        task.context
            .get("workspace")
            .or_else(|| task.context.get("workingDir"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.data_root.clone())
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
        let projection = Arc::new(LiveProjection::new(
            task.base_revision,
            1,
            task.content.clone(),
            String::new(),
            Vec::new(),
        ));
        let store = StorageV2DurableStore::new(
            Arc::clone(client),
            identity,
            CheckpointArchive {
                archive_id: format!("ckpt-{}", task.identity.attempt_id),
                created_at_ms: now_unix_ms(),
            },
            projection,
            Arc::new(NoopSteerRequeue),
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

fn ledger_config(task: &StartRequest) -> LedgerStorageConfig {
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
        .unwrap_or(4096);
    let Some(window) = window.filter(|window| *window > 0) else {
        return LedgerStorageConfig::default();
    };
    let safety = (window / 50).max(1024);
    let reserved = max_output.saturating_add(1_200).saturating_add(safety);
    LedgerStorageConfig {
        b_hist_tokens: u32::try_from(window.saturating_sub(reserved).max(4_096))
            .unwrap_or(u32::MAX),
        policy: "coding_react".to_owned(),
    }
}

impl EnginePortsFactory for NativeEnginePortsFactory {
    fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
        Some(&self.command_registry)
    }

    fn validate(&self, task: &StartRequest) -> Result<(), HostError> {
        if task.context.get("headlessCheckpoint").is_some() {
            return self.headless_ports(task).map(|_| ());
        }
        self.provider(task)?;
        self.store(task).map(|_| ())
    }

    fn ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        if task.context.get("headlessCheckpoint").is_some() {
            return self.headless_ports(task);
        }
        let provider = self.provider(task)?;
        let workspace = self.workspace(task);
        let mut tools = ProductionToolPort::new(
            workspace,
            task.identity.owner_user_id,
            task.identity.task_id.clone(),
            Some(Arc::clone(&self.command_registry)),
            None,
        );
        let search_enabled = task.context.as_object().is_none_or(web::search_enabled);
        let search_host = search_enabled
            .then(|| self.web_search_host(task.identity.owner_user_id))
            .flatten();
        tools = tools.with_managed_web_search(search_enabled, search_host);
        if task.context.as_object().is_some_and(ProductionToolPort::permits_resource_execution) {
            tools.web_config.home_resources = self.public_page_data_dir.clone().map(|data_dir| {
                web::HomeResourceEndpoint { data_dir, owner: task.identity.owner_user_id }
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
        if let Some(client) = &self.config.storage_client {
            tools = tools.with_storage(Arc::clone(client), task.identity.conversation_id.clone());
        }
        let node_id = task.context.get("dagNodeId").or_else(|| task.context.get("dag_node_id")).and_then(Value::as_str);
        let role = SessionRole::resolve(
            task.context.get("sessionRole").or_else(|| task.context.get("session_role")).and_then(Value::as_str),
            node_id.is_some_and(|id| !id.trim().is_empty()),
        );
        tools = tools.with_session_role(role);
        if let Some(tool) = self.router_project.get().and_then(|factory| factory(task)) {
            tools = tools.with_router_project(tool);
        }
        if role == SessionRole::TaskWorkerL2
            && task.context["writeScopes"].as_array().is_none_or(Vec::is_empty)
        {
            tools = tools.with_dag_read_only();
        }
        if role == SessionRole::TaskWorkerL2 {
            if let (Some(client), Some(project), Some(node_id), Ok(owner)) = (
                &self.config.storage_client,
                task.context.get("projectPath").or_else(|| task.context.get("project_path")).and_then(Value::as_str).filter(|path| !path.is_empty()),
                node_id,
                i64::try_from(task.identity.owner_user_id),
            ) {
                tools = tools.with_dag_pulse(crate::dag_pulse::DispatchLeasePulse::start(
                    Arc::clone(client), owner, project.to_owned(), node_id.to_owned(), task.identity.conversation_id.clone(),
                ));
            }
        }
        let config = ledger_config(task);
        let (ledger, compaction) = match self.config.storage_client.as_ref() {
            Some(client) => {
                // One provider-backed resident worker per running task: the
                // tickets belong to this task's frame, and the summarizer uses
                // the task's already-resolved provider route without inventing
                // another route authority. Its threads join when the task
                // ports drop.
                let summary_provider = self.provider_with_tools(task, false)?;
                let summarizer = Arc::new(ProviderCompactionSummarizer::new(
                    summary_provider,
                    task.model.clone(),
                ));
                let worker = Arc::new(ResidentCompactionWorker::new(
                    Arc::new(ClientCompactionStorage::new(Arc::clone(client))),
                    summarizer,
                    None,
                    config.clone(),
                ));
                (
                    Some(Arc::new(StorageLedgerPort::new(Arc::clone(client), config))
                        as Arc<dyn tofu_core_rs::engine::ports::ContextLedgerPort>),
                    Some(worker as Arc<dyn tofu_core_rs::engine::ports::CompactionWorkerPort>),
                )
            }
            None => (None, None),
        };
        Ok(EnginePorts {
            provider,
            tools: Arc::new(tools),
            store: self.store(task)?,
            redactor: self.redactor(),
            ledger,
            compaction,
        })
    }
}

struct NoopSteerRequeue;

impl SteerRequeue for NoopSteerRequeue {
    fn confirm(&self, _identity: &StorageIdentity, _steers: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue(
        &self,
        _identity: &StorageIdentity,
        _committed_record: &Value,
        _command_id: &str,
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

fn config_dir(data_root: &Path) -> PathBuf {
    if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.to_path_buf()
    }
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
