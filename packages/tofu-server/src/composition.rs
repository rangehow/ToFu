//! One-process composition of the Rust server owners.
//!
//! [`compose`] builds the HTTP front (`tofu-front-host`) with:
//! - `standalone` mode, so unclaimed paths are `404` and nothing proxies;
//! - the storage-backed auth gate, conversation SSE owner and native domain
//!   routes when an authority is configured, or fail-closed ports when it is
//!   not;
//! - one shared `PushHub` for native wake hints and authenticated WebSockets;
//! - the [`ExecutionGate`] before native routing, backed by the composed
//!   `execution_host` native owner;
//! - an in-process [`Lifecycle`] and an explicit [`ManagerPort`] whose default
//!   names the external supervisor as the restart owner.
//!
//! The retained `server.py`/`routes/` tree is not imported, executed or
//! spawned. `TOFU_FRONT_UPSTREAM` cannot name it (configuration refuses that).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use tofu_core_rs::engine::tools::McpHostClient;
use tofu_front_host::conversation_sse::ConversationSse;
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::NativeRoutes;
use tofu_front_host::storage_auth::{default_owner_id, AuthGate};
use tofu_front_host::{Config as FrontConfig, FrontHost};

use crate::config::{ConfigError, ServerConfig};
use crate::engine::{EngineCapability, EnginePort, UnavailableEngine};
use crate::execution::{ExecutionCapability, ExecutionGate, ExecutionPort};
use crate::execution_host::{
    deliver_swarm_complete, CoreSessionLauncher, EnginePortsFactory, EventSink, NativeEngineConfig,
    NativeEnginePortsFactory, NativeExecutionHost, PushHubEventSink, SessionLauncher,
};
use crate::lifecycle::{Lifecycle, LifecycleState};
use crate::manager::{ExternalSupervisor, ManagerPort, ManagerStatus};
use crate::native_execution::NativeExecution;
use crate::storage::{self, OpenedStorage, StorageMode, UnconfiguredStorage};
use crate::ServerError;
use tofu_front_host::project_dispatch_service::DispatchEffectPort;
use tofu_front_host::routes::execution::TaskExecutionPort;
use tofu_storage_client::{StorageBackend, StorageV2Client};

#[cfg(unix)]
pub(crate) struct KnowledgeEnrichmentSupervisor {
    primary_owner: u64,
    primary_worker: Arc<crate::knowledge_enrichment::KnowledgeEnrichment>,
    storage: Arc<StorageV2Client>,
    execution: Arc<NativeExecution>,
    data_dir: PathBuf,
}

/// Everything one server process owns, assembled and ready to bind.
pub struct Composition {
    pub host: Arc<FrontHost>,
    pub lifecycle: Arc<Lifecycle>,
    pub execution: Arc<dyn ExecutionPort>,
    pub engine: Arc<dyn EnginePort>,
    pub manager: Arc<dyn ManagerPort>,
    pub listen: SocketAddr,
    pub static_root: PathBuf,
    pub index_file: PathBuf,
    pub data_dir: PathBuf,
    pub storage_mode: StorageMode,
    pub storage_owner_id: Option<u64>,
    pub conversation_sse: bool,
    pub log_file: Option<PathBuf>,
    pub(crate) native_routes: Arc<NativeRoutes>,
    #[cfg(unix)]
    pub(crate) knowledge_enrichment: Option<KnowledgeEnrichmentSupervisor>,
    #[cfg(target_os = "linux")]
    resource_egress_resident_state: Option<PathBuf>,
    _storage: OpenedStorage,
}

/// Build the one native resident-execution owner. `tofu-server` always
/// composes it; whether a start can run a model round depends on the
/// per-request provider route or the explicit environment default, not on a
/// Python fallback.
fn native_execution(
    config: &ServerConfig,
    storage_client: Option<Arc<StorageV2Client>>,
    browser: Option<Arc<tofu_browser::bridge::BrowserBridge>>,
    resident_control: Option<PathBuf>,
    push_hub: Arc<PushHub>,
) -> (Arc<NativeExecution>, Arc<NativeEnginePortsFactory>) {
    let data_root = config
        .static_root
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let engine_config = NativeEngineConfig {
        data_root,
        storage_client: storage_client.clone(),
        default_provider_base_url: std::env::var("TOFU_NATIVE_PROVIDER_BASE_URL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        default_provider_api_key: std::env::var("TOFU_NATIVE_PROVIDER_API_KEY")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        default_protocol: std::env::var("TOFU_NATIVE_PROVIDER_PROTOCOL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    };
    let search_host = resident_control
        .is_none()
        .then(|| McpHostClient::discover_binary(None, Some(&engine_config.data_root)))
        .flatten();
    let mut factory = NativeEnginePortsFactory::new(engine_config)
        .with_public_page_data_dir(config.data_dir.clone())
        .with_model_routing_config_dir(config.data_dir.join("config"))
        .with_push_hub(Arc::clone(&push_hub));
    if let Some(client) = storage_client.clone() {
        factory = factory.with_paid_headless_admitter(Arc::new(move |route, round_id| {
            let admitted = crate::direct_chat_billing::admit_headless(
                Arc::clone(&client),
                tofu_front_host::routes::execution::DirectChatAdmission {
                    owner: route.owner,
                    wallet: route.wallet.clone(),
                    request_id: round_id.to_owned(),
                    price: route.price.clone(),
                },
                route.protocol,
            )
            .map_err(|error| error.code)?;
            Ok(Box::new(move |usage| {
                admitted.settle(usage).map_err(|error| error.code)
            }))
        }));
    }
    if let Some(binary) = search_host {
        factory = factory.with_web_search_host(binary, config.data_dir.join("config"));
    }
    if let Some(browser) = browser {
        factory = factory.with_browser(browser);
    }
    let factory = Arc::new(factory);
    let commands = factory
        .command_registry()
        .cloned()
        .expect("native factory owns live commands");
    let human_gates = Arc::clone(factory.human_gates());
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory.clone()));
    let push_sink = Arc::new(PushHubEventSink::new(Arc::clone(&push_hub)));
    let host = Arc::new(
        NativeExecutionHost::with_event_sink(
            launcher,
            Arc::clone(&push_sink) as Arc<dyn EventSink>,
        )
        .with_command_registry(Arc::clone(&commands))
        .with_human_gates(Arc::clone(&human_gates))
        .with_compact_settled_reports(storage_client.is_some()),
    );
    let weak_host = Arc::downgrade(&host);
    push_sink.bind_scope_lookup(Arc::new(move |task_id| {
        weak_host.upgrade()?.task_scope(task_id)
    }));
    let execution = NativeExecution::new(host)
        .with_command_registry(commands)
        .with_human_gates(human_gates)
        .with_push_hub(push_hub)
        .with_circuit_breaker(factory.circuit_breaker())
        .with_oauth_factory(Arc::clone(&factory))
        .with_compaction_storage(storage_client, config.data_dir.join("config"));
    let execution = Arc::new(match resident_control {
        Some(path) => execution.with_resident_control(path),
        None => execution,
    });
    execution.log_capability_handshake();
    (execution, factory)
}

/// Attach the manager's resident record, or discover a live standalone record.
/// A bound API worker keeps its exact path while the resident is unavailable.
fn discover_resident_control(
    config: &ServerConfig,
    managed_state_file: Option<PathBuf>,
) -> Result<Option<PathBuf>, ConfigError> {
    if let Some(path) = managed_state_file {
        if !path.is_absolute() {
            return Err(ConfigError::InvalidExecutionStatePath(path));
        }
        return Ok(Some(path));
    }
    let candidate = std::env::var_os("TOFU_PROJECT_PATH")
        .filter(|path| !path.is_empty())
        .map(|project| PathBuf::from(project).join("data"))
        .unwrap_or_else(|| config.data_dir.clone())
        .join(crate::execution_host::engine::EXECUTION_SERVICE_STATE_NAME);
    if std::env::var("TOFU_PROCESS_ROLE").as_deref() == Ok("api") {
        return Ok(Some(candidate));
    }
    if !candidate.is_file() {
        return Ok(None);
    }
    let owner = config
        .storage
        .as_ref()
        .map(|storage| storage.owner_id)
        .filter(|id| *id > 0)
        .unwrap_or(1);
    let Ok(Some(endpoint)) =
        crate::execution_host::engine::ControlEndpoint::probe_current_service_state(&candidate)
    else {
        return Ok(None);
    };
    let healthy = crate::execution_host::engine::CommandControlClient::call(
        &endpoint,
        "health",
        "",
        owner,
        serde_json::json!({}),
        None,
    )
    .is_ok_and(|res| res["state"].as_str() == Some("ready"));
    Ok(healthy.then_some(candidate))
}

/// Build the composition. Configuration/storage errors are typed and abort
/// startup; no fallback owner is selected.
pub fn compose(config: ServerConfig) -> Result<Composition, ServerError> {
    let managed_state_file =
        std::env::var_os(tofu_contracts::MANAGED_EXECUTION_STATE_FILE_ENV).map(PathBuf::from);
    let resident_control = discover_resident_control(&config, managed_state_file)?;
    compose_with_resident(config, resident_control)
}

/// Compose the API against an explicitly selected resident state file.
/// Standalone callers can pass None to use the in-process control owners.
pub fn compose_with_resident(
    config: ServerConfig,
    resident_control: Option<PathBuf>,
) -> Result<Composition, ServerError> {
    let storage = storage::open(&config)?;
    let owner_id = config
        .storage
        .as_ref()
        .map(|storage| storage.owner_id)
        .unwrap_or_else(default_owner_id);
    let local_browser = resident_control
        .is_none()
        .then(|| tofu_browser::bridge::BrowserBridge::new(config.data_dir.join("config")));
    let browser: Arc<dyn tofu_browser::bridge::BridgePort> = match &resident_control {
        Some(path) => Arc::new(crate::browser_bridge::ResidentBrowserBridge(path.clone())),
        None => local_browser.clone().expect("standalone browser owner"),
    };
    #[cfg(target_os = "linux")]
    let resource_egress_resident_state = resident_control.clone();
    let dispatch_resident_control = resident_control.clone();
    let live_attempts_resident_control = resident_control.clone();
    let push_hub = Arc::new(PushHub::new());
    let (execution, model_factory) = native_execution(
        &config,
        storage.client.clone(),
        local_browser,
        resident_control,
        Arc::clone(&push_hub),
    );
    let execution_port: Arc<dyn ExecutionPort> = execution.clone();
    let task_execution: Arc<dyn TaskExecutionPort> = execution.clone();
    let dispatch_effects: Arc<dyn DispatchEffectPort> = Arc::new(
        crate::dispatch_effects::NativeDispatchEffects::new(
            Arc::clone(execution.host()),
            storage.client.clone().map(|client| {
                Arc::new(crate::dispatch_effects::StorageWorkerConversations::new(
                    client,
                )) as Arc<dyn crate::dispatch_effects::WorkerConversationPort>
            }),
        )
        .with_worktree_root(config.data_dir.join("integration/dag-workers"))
        .with_resident_control(dispatch_resident_control),
    );
    let engine: Arc<dyn EnginePort> = Arc::new(UnavailableEngine);
    let supervisor_port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let manager: Arc<dyn ManagerPort> = Arc::new(ExternalSupervisor::new(supervisor_port));

    let conversation_sse = storage
        .client
        .as_ref()
        .map(|client| ConversationSse::with_storage_client(Arc::clone(client)));
    // The engine's live attempts for `GET /health/quiescence`. The process that
    // owns the attempts answers — this process's own registry when it runs the
    // engine, the resident control surface when it is the split API front door —
    // and the route says `unknown` when neither can be read (`live_attempts`).
    let live_attempts = crate::live_attempts::for_front_door(
        live_attempts_resident_control.as_deref(),
        owner_id,
        model_factory.command_registry().cloned(),
    );
    let routes = match &conversation_sse {
        Some(sse) => NativeRoutes::with_storage_client(Arc::clone(
            storage.client.as_ref().expect("SSE implies a client"),
        ))
        .with_storage_readiness_gate()
        .with_wake_broker(Arc::clone(sse.broker()))
        .with_push_hub(Arc::clone(&push_hub))
        .with_task_execution(Arc::clone(&task_execution))
        .with_dispatch_effects(Arc::clone(&dispatch_effects)),
        None => NativeRoutes::with_store(Arc::new(UnconfiguredStorage))
            .with_push_hub(Arc::clone(&push_hub))
            .with_task_execution(Arc::clone(&task_execution))
            .with_dispatch_effects(Arc::clone(&dispatch_effects)),
    };
    let routes = match live_attempts {
        Some(probe) => routes.with_live_attempts(probe),
        None => routes,
    };
    let routes = routes.with_project_root(crate::config::project_root());
    tofu_front_host::routes::update::capture_source_identity(&crate::config::project_root());
    #[cfg(unix)]
    let (routes, knowledge_enrichment) = if let Some(client) = storage.client.as_ref() {
        let primary_owner_u64 = client.owner_id();
        let owner = i64::try_from(primary_owner_u64)
            .ok()
            .filter(|owner| *owner > 0);
        if let Some(owner) = owner {
            let primary_worker = Arc::new(
                crate::knowledge_enrichment::KnowledgeEnrichment::new(
                    client.clone(),
                    config.data_dir.clone(),
                )
                .with_circuit_breaker(execution.circuit_breaker()),
            );
            let supervisor = KnowledgeEnrichmentSupervisor {
                primary_owner: primary_owner_u64,
                primary_worker: Arc::clone(&primary_worker),
                storage: Arc::clone(client),
                execution: Arc::clone(&execution),
                data_dir: config.data_dir.clone(),
            };
            (
                routes.with_knowledge_enrichment_wake(owner, primary_worker.wake.clone()),
                Some(supervisor),
            )
        } else {
            (routes, None)
        }
    } else {
        (routes, None)
    };
    let routes = match supervisor_port {
        Some(port) => routes.with_restart_supervisor(port),
        None => routes,
    };
    let motion = Arc::new(crate::motion_subtitles::MotionSubtitles::new(
        config.data_dir.clone(),
        Arc::clone(&push_hub),
        Arc::clone(&model_factory),
        storage.client.clone(),
    ));
    let routes = routes
        .with_data_dir(config.data_dir.clone())
        .with_browser_bridge(browser)
        .with_motion_subtitle_tasks(motion);
    let _ = tofu_front_host::routes::model_catalog_sync::bootstrap_persisted_catalog_overlay(
        &config.data_dir.join("config"),
    );
    let routes =
        routes.with_presentation_page_html(Arc::new(crate::presentation_preview::page_html));
    let template_data_dir = config.data_dir.clone();
    let routes = routes.with_slide_template_import(Arc::new(move |upload| {
        crate::slide_templates::import(&template_data_dir, upload)
    }));
    let routes = routes.with_slide_page_inventory(Arc::new(crate::slide_page_inventory::read));
    let routes = routes.with_slide_page_html(Arc::new(crate::slide_page_inventory::html));
    #[cfg(target_os = "linux")]
    let routes = routes.with_slide_page_patch(Arc::new(crate::slide_page_patch::apply));
    let resource_network = Arc::new(crate::resource_network::ResourceNetwork::new(
        config.data_dir.join("config"),
    ));
    #[cfg(unix)]
    let routes = {
        let install_data = config.data_dir.clone();
        let install_network = resource_network.clone();
        routes.with_antigravity_installer(Arc::new(move |owner| {
            Box::pin(crate::antigravity_install::install(
                install_data.clone(),
                install_network.clone(),
                owner,
            ))
        }))
    };
    #[cfg(unix)]
    let routes = {
        let install_data = config.data_dir.clone();
        let install_network = resource_network.clone();
        routes.with_opencode_installer(Arc::new(move |owner| {
            Box::pin(crate::opencode_install::install(
                install_data.clone(),
                install_network.clone(),
                owner,
            ))
        }))
    };
    let protected_hosts = tofu_front_host::storage_auth::ProtectedHosts::default();
    let remote_access_supervisor = Arc::new(
        tofu_front_host::routes::remote_access::RemoteAccessSupervisor::new(
            config.listen.port(),
            protected_hosts.clone(),
        ),
    );
    let routes = {
        let install_data = config.data_dir.clone();
        let install_network = resource_network.clone();
        let install_data_multi = config.data_dir.clone();
        let install_network_multi = resource_network.clone();
        routes
            .with_cloudflared_installer(Arc::new(move |owner| {
                Box::pin(crate::cloudflared_install::install(
                    install_data.clone(),
                    install_network.clone(),
                    owner,
                ))
            }))
            .with_remote_access_installer(Arc::new(move |binary, owner| {
                Box::pin(crate::cloudflared_install::install_binary(
                    install_data_multi.clone(),
                    install_network_multi.clone(),
                    binary,
                    owner,
                ))
            }))
    };
    let routes = routes
        .with_colab_transport(resource_network.clone())
        .with_gdrive_transport(resource_network.clone())
        .with_cloud_drive_transport(resource_network.clone())
        .with_remote_access_supervisor(remote_access_supervisor)
        .with_oauth_reachability(resource_network.clone())
        .with_plan_quota_network(resource_network.clone())
        .with_trading_asset_search(resource_network.clone())
        .with_trading_provider_history(resource_network.clone())
        .with_resource_endpoint_probe(resource_network)
        .with_resource_oci_runtime(Arc::new(crate::oci_runtime::DockerRuntime::default()));
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let router_roots = config.data_dir.join("router");
        let router_routes = Arc::downgrade(&routes);
        let tool_runtime = runtime.clone();
        model_factory.install_router_project(Arc::new(move |task| {
            let project = task.context["projectPath"]
                .as_str()
                .or_else(|| task.context["workspace"].as_str())?;
            if std::path::Path::new(project)
                != router_roots.join(task.identity.owner_user_id.to_string())
            {
                return None;
            }
            let owner = i64::try_from(task.identity.owner_user_id).ok()?;
            let conversation = task.identity.conversation_id.clone();
            let turn = task.identity.turn_id.clone();
            let tenant = task
                .context
                .pointer("/_conversationExecutionIdentity/principal/tenant_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let routes = router_routes.clone();
            let runtime = tool_runtime.clone();
            Some(Arc::new(move |arguments| {
                let routes = routes.upgrade().ok_or("Project routing unavailable")?;
                runtime
                    .block_on(
                        tofu_front_host::project_dispatch_service::router_project_follow_up(
                            &routes,
                            owner,
                            &conversation,
                            &turn,
                            tenant.as_deref(),
                            arguments,
                        ),
                    )
                    .map_err(|error| error.message())
            }))
        }));
        let media_routes = Arc::downgrade(&routes);
        let media_runtime = runtime.clone();
        let media_storage_tenant = storage
            .client
            .as_ref()
            .and_then(|client| client.tenant_id());
        model_factory.install_media_provider(Arc::new(move |task| {
            let tenant = resolve_media_provider_tenant_id(
                &task.context,
                task.identity.owner_user_id,
                &task.identity.conversation_id,
                media_storage_tenant,
            );
            let conversation_id = task.identity.conversation_id.clone();
            let routes = media_routes.clone();
            let runtime = media_runtime.clone();
            Some(Arc::new(move |tool_name, owner_id, args| {
                let tenant = tenant.clone()?;
                let routes = routes
                    .upgrade()
                    .ok_or("Media provider routes unavailable")?;
                let owner = i64::try_from(owner_id)
                    .map_err(|_| "invalid owner_user_id for media provider".to_string())?;
                let forwarded_args = if args
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                    || conversation_id.trim().is_empty()
                {
                    args.clone()
                } else if let Some(mut obj) = args.as_object().cloned() {
                    obj.insert(
                        "conversation_id".to_owned(),
                        Value::String(conversation_id.clone()),
                    );
                    Value::Object(obj)
                } else {
                    args.clone()
                };
                runtime.block_on(
                    tofu_front_host::routes::media_generations::execute_tool_media_generation(
                        &routes,
                        owner,
                        &tenant,
                        tool_name,
                        &forwarded_args,
                    ),
                )
            }))
        }));
        let routes = Arc::downgrade(&routes);
        let settle_storage = storage.client.clone();
        let settle_data_dir = config.data_dir.clone();
        let settle_push = Arc::clone(&push_hub);
        execution
            .host()
            .observe_settlements(Arc::new(move |task, report| {
                let owner_str = task.identity.owner_user_id.to_string();
                let task_kind = task
                    .context
                    .get("kind")
                    .or_else(|| task.context.get("taskKind"))
                    .and_then(Value::as_str)
                    .unwrap_or("task");
                let is_deliverable = matches!(
                    task_kind,
                    "longform-report" | "slides-deck" | "research" | "research-action"
                );
                let event_name = if is_deliverable {
                    if report.terminal == "done" {
                        "deliverable.completed"
                    } else {
                        "deliverable.failed"
                    }
                } else {
                    match report.terminal {
                        "done" => "task.completed",
                        "aborted" => "task.aborted",
                        _ => "task.failed",
                    }
                };
                let frame = serde_json::json!({
                    "type": event_name,
                    "task_id": task.identity.task_id,
                    "conversation_id": task.identity.conversation_id,
                    "kind": task_kind,
                    "terminal": report.terminal,
                    "finish_reason": report.finish_reason,
                })
                .to_string();
                settle_push.deliver(
                    if is_deliverable { "deliverable" } else { "task" },
                    &task.identity.task_id,
                    &owner_str,
                    None,
                    Arc::from(frame),
                );
                if let Some(swarm_id) = task
                    .context
                    .get("swarmId")
                    .or_else(|| task.context.get("swarm_id"))
                    .or_else(|| task.context.get("swarmRunId"))
                    .or_else(|| task.context.get("swarm_run_id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                {
                    let status = match report.terminal {
                        "done" if report.finish_reason.as_deref() == Some("aborted") => "aborted",
                        "done" => "completed",
                        "aborted" => "aborted",
                        _ => "failed",
                    };
                    deliver_swarm_complete(
                        &settle_push,
                        task.identity.owner_user_id,
                        &task.identity.conversation_id,
                        Some(swarm_id),
                        Some(status),
                    );
                }
                if let Some(client) = settle_storage.as_ref() {
                    // 1. Delegated worker settlement parity with `tofu-engine serve`.
                    if let Some(worker_scope) = task.context.get(
                        tofu_core_rs::engine::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY,
                    ) {
                        let worker_terminal = match report.terminal {
                            "done" => "completed",
                            "aborted" => "cancelled",
                            _ => "failed",
                        };
                        tofu_core_rs::engine::tools::coordination_runtime::settle_delegated_worker_attempt(
                            client,
                            task.identity.owner_user_id,
                            &task.identity.conversation_id,
                            Some(&task.identity.attempt_id),
                            worker_scope,
                            worker_terminal,
                            &report.content,
                            report.error_detail.as_deref(),
                            &settle_data_dir,
                            None,
                        );
                    }
                    // 2. Watchdog fault signal parity + event-driven convergence for embedded sessions.
                    let is_watchdog = task
                        .context
                        .get("sessionRole")
                        .and_then(serde_json::Value::as_str)
                        == Some("watchdog");
                    if report.terminal == "done" {
                        if is_watchdog {
                            tofu_core_rs::engine::serve::record_watchdog_review_watermark(
                                client,
                                task.identity.owner_user_id,
                                &task.identity.conversation_id,
                                &task.identity.turn_id,
                            );
                        } else {
                            tofu_core_rs::engine::serve::auto_resolve_conversation_fault_signals(
                                client,
                                task.identity.owner_user_id,
                                &task.identity.conversation_id,
                                "auto_resolved_on_succeeded_turn",
                            );
                        }
                    } else if !is_watchdog {
                        let detail = report
                            .error_detail
                            .as_deref()
                            .unwrap_or(report.terminal);
                        let code = report
                            .error_kind
                            .as_deref()
                            .unwrap_or(report.terminal);
                        let role_hint = task
                            .context
                            .get("sessionRole")
                            .or_else(|| task.context.get("session_role"))
                            .and_then(serde_json::Value::as_str);
                        let project_hint = task
                            .context
                            .get("projectPath")
                            .or_else(|| task.context.get("workspace"))
                            .and_then(serde_json::Value::as_str);
                        tofu_core_rs::engine::serve::emit_watchdog_fault_signal_with_context(
                            client,
                            task.identity.owner_user_id,
                            "embedded_turn_failure",
                            &task.identity.conversation_id,
                            code,
                            detail,
                            role_hint,
                            project_hint,
                        );
                    }
                    // 3. Coordinator board revival parity with `tofu-engine serve`.
                    if report.terminal_committed {
                        let project_hint = task
                            .context
                            .get("projectPath")
                            .or_else(|| task.context.get("workspace"))
                            .and_then(serde_json::Value::as_str);
                        let _ = tofu_core_rs::engine::tools::coordination_runtime::maybe_revive_coordinator_board(
                            client,
                            task.identity.owner_user_id,
                            &task.identity.conversation_id,
                            project_hint,
                            Some(settle_data_dir.as_path()),
                        );
                    }
                }
                let (
                    Some(routes),
                    Some(project),
                    Some(node),
                    Some(revision),
                    Some(attempt),
                    Ok(owner),
                ) = (
                    routes.upgrade(),
                    task.context["projectPath"].as_str(),
                    task.context["dagNodeId"].as_str(),
                    task.context["dagRevision"].as_u64(),
                    task.context["dagSpawnAttempt"].as_str(),
                    i64::try_from(task.identity.owner_user_id),
                )
                else {
                    return;
                };
                let project = project.to_owned();
                let node = node.to_owned();
                let attempt = attempt.to_owned();
                let worker = task.identity.conversation_id.clone();
                let mut success = report.terminal_committed && report.terminal == "done";
                let mut detail = report
                    .error_detail
                    .clone()
                    .unwrap_or_else(|| report.terminal.into());
                let mut checkpoint_sha = None;
                if success
                    && task.context["writeScopes"]
                        .as_array()
                        .is_some_and(|scopes| !scopes.is_empty())
                {
                    match crate::dispatch_effects::scoped_checkpoint(task) {
                        Ok(value) => {
                            if let Some(client) = settle_storage.as_ref() {
                                let convs =
                                    crate::dispatch_effects::StorageWorkerConversations::new(
                                        Arc::clone(client),
                                    );
                                use crate::dispatch_effects::WorkerConversationPort as _;
                                convs.persist_worker_checkpoint(
                                    owner,
                                    &worker,
                                    &task.identity.turn_id,
                                    Some(&value),
                                    None,
                                );
                            }
                            checkpoint_sha = Some(value);
                        }
                        Err(error) => {
                            if let Some(client) = settle_storage.as_ref() {
                                let convs =
                                    crate::dispatch_effects::StorageWorkerConversations::new(
                                        Arc::clone(client),
                                    );
                                use crate::dispatch_effects::WorkerConversationPort as _;
                                convs.persist_worker_checkpoint(
                                    owner,
                                    &worker,
                                    &task.identity.turn_id,
                                    None,
                                    Some(&error),
                                );
                            }
                            success = false;
                            detail = error;
                        }
                    }
                }
                runtime.spawn(async move {
                    let result = tofu_front_host::project_dispatch_service::settle_dag_worker(
                        &routes,
                        owner,
                        &project,
                        tofu_front_host::project_dispatch_service::WorkerCompletion {
                            dag_revision: revision,
                            node_id: &node,
                            conversation_id: &worker,
                            attempt_id: &attempt,
                            success,
                            checkpoint_sha,
                            detail: &detail,
                        },
                    )
                    .await;
                    if let Err(error) = result {
                        eprintln!("project DAG settlement: {}", error.message());
                    }
                });
            }));
    }
    let front_config = FrontConfig {
        listen: config.listen,
        static_root: config.static_root.clone(),
        index_file: config.index_file.clone(),
    };
    let process_agent_token = std::env::var("TOFU_DESKTOP_AGENT_TOKEN").ok();
    // The capability is resolved once and never inherited by tool children.
    std::env::remove_var("TOFU_DESKTOP_AGENT_TOKEN");
    let mut auth_gate = AuthGate::new(storage::auth_owner(&storage, owner_id));
    if let Some(client) = storage
        .client
        .as_ref()
        .filter(|client| client.backend() == StorageBackend::TofuDb)
    {
        auth_gate = auth_gate
            .with_open_mode_owner(client.owner_id())
            .map_err(ServerError::Host)?;
    }
    let mut host = FrontHost::new(front_config).map_err(ServerError::Host)?;
    host = host
        .with_native_push(Arc::clone(&push_hub))
        .with_auth(Arc::new(
            auth_gate
                .with_process_agent_token(process_agent_token)
                .with_protected_hosts(protected_hosts),
        ))
        .with_native_routes(Arc::clone(&routes))
        .with_request_gate(ExecutionGate::new(Arc::clone(&execution_port)));
    if let Some(sse) = conversation_sse {
        host = host.with_conversation_sse(sse);
    }

    Ok(Composition {
        host,
        lifecycle: Lifecycle::new(),
        execution: execution_port,
        engine,
        manager,
        listen: config.listen,
        static_root: config.static_root,
        index_file: config.index_file,
        data_dir: config.data_dir,
        storage_mode: storage.mode,
        storage_owner_id: config.storage.as_ref().map(|storage| storage.owner_id),
        conversation_sse: storage.client.is_some(),
        log_file: None,
        native_routes: routes,
        #[cfg(unix)]
        knowledge_enrichment,
        #[cfg(target_os = "linux")]
        resource_egress_resident_state,
        _storage: storage,
    })
}

/// Enumerate active positive owner IDs from the storage owner directory
/// (`tenant.user.list`), always keeping `primary_owner_id` first and falling
/// back seamlessly to that single owner in single-user mode with zero extra
/// overhead.
pub(crate) async fn enumerate_active_owners(
    routes: &NativeRoutes,
    primary_owner_id: Option<u64>,
    uses_sql_sidecar: bool,
) -> Vec<u64> {
    tofu_front_host::project_dispatch_service::enumerate_active_owners(
        routes,
        primary_owner_id,
        uses_sql_sidecar,
    )
    .await
}

/// Advance due timers independently for every active owner, isolating errors
/// per owner and returning the earliest next due horizon across all owners.
pub(crate) async fn advance_due_timers_for_owners(
    routes: &NativeRoutes,
    owners: &[u64],
    is_cancelled: &(impl Fn() -> bool + Sync),
    on_error: &(impl Fn(u64, &str) + Sync),
) -> (Option<u64>, bool) {
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_core_rs::engine::serve::FAILURE_BACKOFF_MS;
    use tofu_front_host::routes::scheduler::advance_due_timers;

    let now_ms = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    };

    let mut min_horizon: Option<u64> = None;
    let mut had_error = false;
    for &owner in owners {
        if is_cancelled() {
            break;
        }
        let owner_had_error = std::sync::atomic::AtomicBool::new(false);
        let report_owner_error = |code: &str| {
            owner_had_error.store(true, std::sync::atomic::Ordering::Relaxed);
            on_error(owner, code);
        };
        let owner_horizon =
            match advance_due_timers(routes, owner, is_cancelled, report_owner_error).await {
                Ok(horizon) => {
                    if owner_had_error.load(std::sync::atomic::Ordering::Relaxed) {
                        had_error = true;
                    }
                    horizon
                }
                Err(error) => {
                    had_error = true;
                    on_error(owner, &error.code);
                    Some(now_ms().saturating_add(FAILURE_BACKOFF_MS))
                }
            };
        if let Some(when) = owner_horizon {
            min_horizon = Some(min_horizon.map_or(when, |cur| cur.min(when)));
        }
    }
    (min_horizon, had_error)
}

impl Composition {
    /// Attach the non-blocking HTTP error-record sink while the host is unique.
    pub fn attach_request_error_log(
        &mut self,
        log: Arc<dyn tofu_front_host::RequestErrorLog>,
    ) -> Result<(), ServerError> {
        let host = Arc::get_mut(&mut self.host)
            .ok_or_else(|| ServerError::Host("front host is already shared".to_owned()))?;
        host.set_request_error_log(log);
        Ok(())
    }

    pub(crate) fn uses_sql_sidecar(&self) -> bool {
        self._storage
            .client
            .as_ref()
            .is_some_and(|client| client.capabilities().uses_sql_sidecar_transport)
    }

    pub(crate) async fn active_owners(&self) -> Vec<u64> {
        enumerate_active_owners(
            &self.native_routes,
            self.storage_owner_id,
            self.uses_sql_sidecar(),
        )
        .await
    }

    #[cfg(unix)]
    pub(crate) async fn run_knowledge_enrichment(
        &self,
        stop: Arc<crate::timer_schedule::Stop>,
        logger: Arc<crate::logging::Logger>,
    ) {
        let Some(supervisor) = self.knowledge_enrichment.as_ref() else {
            return;
        };
        let owners = enumerate_active_owners(
            &self.native_routes,
            Some(supervisor.primary_owner),
            supervisor.storage.capabilities().uses_sql_sidecar_transport,
        )
        .await;
        if owners.len() <= 1 {
            let exec = Arc::clone(&supervisor.execution);
            Arc::clone(&supervisor.primary_worker)
                .run(stop, logger, move || exec.compaction_transport())
                .await;
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for owner in owners {
            let worker = if owner == supervisor.primary_owner {
                Arc::clone(&supervisor.primary_worker)
            } else {
                match supervisor.storage.for_owner(owner) {
                    Ok(owner_storage) => Arc::new(
                        crate::knowledge_enrichment::KnowledgeEnrichment::new(
                            owner_storage,
                            supervisor.data_dir.clone(),
                        )
                        .with_circuit_breaker(supervisor.execution.circuit_breaker()),
                    ),
                    Err(err) => {
                        logger.warn(
                            "server.knowledge_enrichment.owner_init",
                            &[("owner", owner.to_string()), ("code", err.code)],
                        );
                        continue;
                    }
                }
            };
            let task_stop = Arc::clone(&stop);
            let task_logger = Arc::clone(&logger);
            let exec = Arc::clone(&supervisor.execution);
            tasks.spawn(async move {
                worker
                    .run(task_stop, task_logger, move || exec.compaction_transport())
                    .await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    pub(crate) async fn run_timer_schedule(
        &self,
        logger: &crate::logging::Logger,
        stop: Arc<crate::timer_schedule::Stop>,
    ) {
        use std::sync::Mutex;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        use tofu_core_rs::engine::serve::{
            ACTION_WAIT_MS, FAILURE_BACKOFF_MS, HORIZON_REANCHOR_MS,
        };

        let Some(storage) = self._storage.client.as_ref() else {
            return;
        };
        let initial_owners = self.active_owners().await;
        if initial_owners.is_empty() {
            return;
        }
        if initial_owners.len() == 1 {
            crate::timer_schedule::run(
                &self.native_routes,
                initial_owners[0],
                storage,
                stop,
                logger,
            )
            .await;
            return;
        }
        let now_ms = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
        };
        let last_error: Mutex<Option<(u64, String)>> = Mutex::new(None);
        let report_error = |owner: u64, code: &str| {
            let mut slot = last_error.lock().unwrap_or_else(|e| e.into_inner());
            let key = (owner, code.to_owned());
            if slot.as_ref() != Some(&key) {
                *slot = Some(key);
                logger.warn(
                    "server.timer_recovery",
                    &[("owner", owner.to_string()), ("code", code.to_owned())],
                );
            }
        };
        let reset_warnings = || {
            *last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        };
        let cancel_token = Arc::new(tofu_storage_client::Cancellation::new());
        let watch_cancel = Arc::clone(&cancel_token);
        let watch_stop = Arc::clone(&stop);
        let cancel_bridge = tokio::spawn(async move {
            watch_stop.cancelled().await;
            watch_cancel.cancel();
        });

        let mut cursor = storage
            .timer_schedule_watch_async(
                Value::Null,
                now_ms().saturating_add(ACTION_WAIT_MS),
                &cancel_token,
            )
            .await
            .unwrap_or(Value::Null);
        let mut first = true;
        let mut owners = initial_owners;

        while !stop.is_cancelled() {
            if !first {
                let refreshed = self.active_owners().await;
                if !refreshed.is_empty() {
                    owners = refreshed;
                }
            }
            let (horizon, had_error) = advance_due_timers_for_owners(
                &self.native_routes,
                &owners,
                &|| stop.is_cancelled(),
                &report_error,
            )
            .await;
            if !had_error {
                reset_warnings();
            }
            if first && !stop.is_cancelled() {
                first = false;
                logger.info(
                    "server.timer_recovery.completed",
                    &[("owners", owners.len().to_string())],
                );
            }
            if stop.is_cancelled() {
                break;
            }
            let limit = now_ms().saturating_add(HORIZON_REANCHOR_MS);
            let deadline = horizon.map_or(limit, |when| when.min(limit));
            match storage
                .timer_schedule_watch_async(cursor.clone(), deadline, &cancel_token)
                .await
            {
                Ok(next) => {
                    cursor = next;
                    reset_warnings();
                }
                Err(_) if stop.is_cancelled() => break,
                Err(error) if error.code == "database_timeout" => {}
                Err(error) => {
                    report_error(self.storage_owner_id.unwrap_or(0), &error.code);
                    let backoff = if error.code == "database_unsupported" {
                        deadline.saturating_sub(now_ms())
                    } else {
                        FAILURE_BACKOFF_MS
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff)) => {}
                        _ = stop.cancelled() => break,
                    }
                }
            }
        }
        cancel_bridge.abort();
    }

    /// Periodic money-correctness janitor that releases stale billing wallet
    /// reservations orphaned by crashes/aborts (older than 30 minutes).
    pub(crate) async fn run_billing_reserve_reaper(
        &self,
        logger: &crate::logging::Logger,
        stop: Arc<crate::timer_schedule::Stop>,
    ) {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        const RESERVE_TTL_SECS: u64 = 30 * 60;
        const SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
        const INITIAL_DELAY: Duration = Duration::from_secs(15);
        const BATCH_LIMIT: usize = 200;

        let Some(storage) = self._storage.client.clone() else {
            return;
        };
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(INITIAL_DELAY) => {}
        }
        while !stop.is_cancelled() {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let cutoff_ts = now_secs.saturating_sub(RESERVE_TTL_SECS);
            let client = Arc::clone(&storage);
            let sweep = tokio::task::spawn_blocking(move || {
                reap_stale_billing_reserves(&client, cutoff_ts, BATCH_LIMIT)
            })
            .await;
            match sweep {
                Ok(Ok(reaped)) if reaped > 0 => {
                    logger.info(
                        "server.billing_reserve_reaper",
                        &[("reaped", reaped.to_string())],
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    logger.warn("server.billing_reserve_reaper", &[("error", err)]);
                }
                Err(err) => {
                    logger.warn(
                        "server.billing_reserve_reaper",
                        &[("error", format!("join_error: {err}"))],
                    );
                }
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn bind_resource_egress(
        &self,
    ) -> std::io::Result<Vec<tofu_front_host::resource_egress::Listener>> {
        let owners = self.active_owners().await;
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        let primary = self.storage_owner_id;
        let mut listeners = Vec::with_capacity(owners.len());
        for owner in owners {
            let bind_dir = if primary == Some(owner) {
                self.data_dir.clone()
            } else {
                let owner_dir = self.data_dir.join("owners").join(owner.to_string());
                std::fs::create_dir_all(&owner_dir)?;
                owner_dir
            };
            let resident_state = self.resource_egress_resident_state.clone();
            let listener = tofu_front_host::resource_egress::Listener::bind(
                &bind_dir,
                owner,
                Arc::clone(&self.native_routes),
                move |peer| match &resident_state {
                    Some(state) => {
                        tofu_core_rs::engine::resident::ControlEndpoint::current_service_pid(state)
                            .is_ok_and(|pid| pid == peer)
                    }
                    None => peer == std::process::id(),
                },
            )?;
            listeners.push(listener);
        }
        Ok(listeners)
    }

    pub(crate) fn integration_storage(&self) -> Option<Arc<StorageV2Client>> {
        self._storage.client.clone()
    }

    /// Current boot report, including the observed lifecycle state.
    pub fn boot_report(&self) -> BootReport {
        BootReport {
            listen: self.listen,
            static_root: self.static_root.clone(),
            index_file: self.index_file.clone(),
            data_dir: self.data_dir.clone(),
            storage_mode: self.storage_mode,
            storage_owner_id: self.storage_owner_id,
            conversation_sse: self.conversation_sse,
            execution: self.execution.capability(),
            engine: self.engine.capability(),
            manager: self.manager.status(),
            lifecycle: self.lifecycle.state(),
            log_file: self.log_file.clone(),
        }
    }

    /// Set the auxiliary log file path the binary opened. Diagnostic only.
    pub fn with_log_file(mut self, path: Option<PathBuf>) -> Self {
        self.log_file = path;
        self
    }
}

pub(crate) fn reap_stale_billing_reserves(
    storage: &StorageV2Client,
    cutoff_ts: u64,
    limit: usize,
) -> Result<usize, String> {
    let query_payload = json!({
        "cutoff_ts": cutoff_ts,
        "limit": limit,
    });
    let stale = storage
        .query(
            "billing.reserve.stale",
            query_payload.as_object(),
            None,
            None,
        )
        .map_err(|err| format!("{}: {}", err.code, err.message))?;
    let Some(rows) = stale.as_array() else {
        return Ok(0);
    };
    let mut reaped = 0usize;
    for row in rows {
        let Some(user_id) = row
            .get("user_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(ref_id) = row
            .get("ref_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        // Timer model-check reservations are reconciled by `timer_schedule` with
        // timer-authorized evaluation proofs; leave them to that owner.
        if ref_id.starts_with(tofu_contracts::timer_management::MODEL_CHECK_REQUEST_PREFIX) {
            continue;
        }
        let Some(held_micro) = row
            .get("held_micro")
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
        else {
            continue;
        };
        let settle_payload = json!({
            "user_id": user_id,
            "ref_id": ref_id,
            "reserved_micro": held_micro,
            "actual_micro": 0,
            "release_id": format!("reap:{ref_id}:release"),
            "debit_id": format!("reap:{ref_id}:debit"),
            "note": "Reaped stale billing reservation orphaned past TTL",
        });
        let cmd_id = format!("billing.reap:{user_id}:{ref_id}");
        match storage.command(
            "billing.wallet.settle",
            settle_payload.as_object(),
            Some(&cmd_id),
            None,
        ) {
            Ok(resp) if resp.get("applied") == Some(&Value::Bool(true)) => {
                reaped += 1;
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "tofu-server billing_reserve_reaper: settle failed for user={user_id} ref={ref_id}: {}: {}",
                    err.code, err.message
                );
            }
        }
    }
    Ok(reaped)
}

/// JSON-safe startup truth. Every field names a composed owner or an explicit
/// gap; it never leaks a token or a storage document body.
#[derive(Clone, Debug)]
pub struct BootReport {
    pub listen: SocketAddr,
    pub static_root: PathBuf,
    pub index_file: PathBuf,
    pub data_dir: PathBuf,
    pub storage_mode: StorageMode,
    pub storage_owner_id: Option<u64>,
    pub conversation_sse: bool,
    pub execution: ExecutionCapability,
    pub engine: EngineCapability,
    pub manager: ManagerStatus,
    pub lifecycle: LifecycleState,
    pub log_file: Option<PathBuf>,
}

impl BootReport {
    pub fn to_json(&self) -> Value {
        json!({
            "service": "tofu-server",
            "version": env!("CARGO_PKG_VERSION"),
            "mode": "rust-only",
            "pythonProxy": "disabled",
            "listen": self.listen.to_string(),
            "staticRoot": self.static_root.display().to_string(),
            "indexFile": self.index_file.display().to_string(),
            "dataDir": self.data_dir.display().to_string(),
            "storage": {
                "mode": self.storage_mode.as_str(),
                "ownerId": self.storage_owner_id,
            },
            "nativeRoutes": { "mounted": true },
            "conversationSse": { "mounted": self.conversation_sse },
            "push": {
                "wakeHub": true,
                "socketDoor": true,
                "controlRpc": true,
            },
            "execution": {
                "available": self.execution.available,
                "owner": self.execution.owner.as_str(),
                "reason": self.execution.reason,
            },
            "engine": {
                "available": self.engine.available,
                "owner": self.engine.owner.as_str(),
                "reason": self.engine.reason,
            },
            "manager": {
                "kind": self.manager.kind.as_str(),
                "restartSupported": self.manager.restart_supported,
                "reason": self.manager.reason,
            },
            "lifecycle": self.lifecycle.as_str(),
            "logFile": self.log_file.as_ref().map(|path| path.display().to_string()),
        })
    }
}

fn normalize_tenant_id(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolve the logical API tenant passed to `execute_tool_media_generation`.
///
/// Matches the repository's `tenant_id_str` / `model_routing` contract:
/// personal single-user mode uses `""` (never `"default"`), trims whitespace
/// on explicit tenant identifiers, preserves `""` on personal TofuDB turns
/// where `_workingFactsScope.tenant` is `null` while the execution identity
/// carries the bound storage partition (`execute_job::resolve_attempt_tenant_id`),
/// and fails closed on conflicting or non-string tenant fields.
fn resolve_media_provider_tenant_id(
    context: &Value,
    owner_user_id: u64,
    conversation_id: &str,
    storage_tenant: Option<u64>,
) -> Result<String, String> {
    let has_envelope = context
        .pointer("/_conversationExecutionIdentity/principal")
        .is_some();
    let envelope_tenant =
        match context.pointer("/_conversationExecutionIdentity/principal/tenant_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => normalize_tenant_id(Some(raw.as_str())),
            Some(_) => {
                return Err(
                    "Attempt config contains a non-string execution identity tenant_id.".to_owned(),
                );
            }
        };
    let turn_tenant = match context.get("_turnPrincipalTenantId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => normalize_tenant_id(Some(raw.as_str())),
        Some(_) => {
            return Err("Attempt config contains a non-string _turnPrincipalTenantId.".to_owned());
        }
    };
    let principal_tenant = if has_envelope {
        if let Some(turn) = turn_tenant {
            if envelope_tenant != Some(turn) {
                return Err(
                    "Attempt tenant mismatch between execution identity and _turnPrincipalTenantId."
                        .to_owned(),
                );
            }
        }
        envelope_tenant
    } else {
        turn_tenant
    };
    let scope_tenant = context.as_object().and_then(|obj| {
        tofu_contracts::working_facts_records::attempt_tenant(obj, owner_user_id, conversation_id)
            .map(normalize_tenant_id)
    });
    match (scope_tenant, principal_tenant) {
        (Some(Some(scope)), Some(principal)) if scope != principal => Err(
            "Attempt tenant mismatch between _workingFactsScope and execution identity.".to_owned(),
        ),
        (Some(Some(scope)), _) => Ok(scope.to_owned()),
        // TODO(enterprise): remove this storage-partition carve-out once every
        // TofuDB deployment carries an explicit authenticated API tenant.
        (Some(None), Some(principal))
            if storage_tenant.is_some_and(|partition| partition.to_string() == principal) =>
        {
            Ok(String::new())
        }
        (Some(None), Some(_)) => Err(
            "Attempt tenant mismatch between _workingFactsScope and execution identity.".to_owned(),
        ),
        (Some(None), None) | (None, None) => Ok(String::new()),
        (None, Some(principal)) => Ok(principal.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;

    fn test_config() -> ServerConfig {
        ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            static_root: std::env::temp_dir().join("tofu-server-composition-static"),
            data_dir: std::env::temp_dir().join("tofu-server-composition-data"),
            index_file: std::env::temp_dir().join("tofu-server-composition-index.html"),
            storage: None,
            log_level: LogLevel::Info,
        }
    }

    #[test]
    fn unconfigured_composition_mounts_native_routes_and_fails_closed() {
        let composition = compose(test_config()).unwrap();
        assert_eq!(composition.storage_mode, StorageMode::Unconfigured);
        assert!(!composition.conversation_sse);
        let report = composition.boot_report();
        let json = report.to_json();
        assert_eq!(json["pythonProxy"], "disabled");
        assert_eq!(json["nativeRoutes"]["mounted"], true);
        assert_eq!(json["conversationSse"]["mounted"], false);
        assert_eq!(json["push"]["wakeHub"], true);
        assert_eq!(json["push"]["socketDoor"], true);
        assert_eq!(json["execution"]["available"], true);
        assert_eq!(json["execution"]["owner"], "native-core");
        assert_eq!(json["engine"]["available"], false);
        assert_eq!(json["engine"]["owner"], "tofu-core-rs");
        assert_eq!(json["manager"]["kind"], "external-supervisor");
        assert_eq!(json["manager"]["restartSupported"], false);
        assert_eq!(json["lifecycle"], "starting");
    }

    #[test]
    fn discover_resident_control_attaches_when_live_and_ignores_stale_without_api_role() {
        use tofu_core_rs::engine::resident::{
            ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
        };

        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_config();
        cfg.data_dir = tmp.path().to_path_buf();

        // Missing file -> None.
        assert!(discover_resident_control(&cfg, None).unwrap().is_none());

        // Stale/dead file -> None.
        let state_path = tmp
            .path()
            .join(crate::execution_host::engine::EXECUTION_SERVICE_STATE_NAME);
        std::fs::write(
            &state_path,
            json!({
                "format": "tofu.execution-service/v1",
                "serviceId": "stale-svc",
                "state": "ready",
                "pid": 999_999,
                "processStartTime": 1,
                "commandControl": {
                    "format": "tofu.execution-command-control/v1",
                    "serviceId": "stale-svc",
                    "token": "tok",
                    "host": "127.0.0.1",
                    "port": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(discover_resident_control(&cfg, None).unwrap().is_none());

        // Live healthy resident server -> attaches even without TOFU_PROCESS_ROLE=api.
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::new(Arc::clone(&registry));
        let server = CommandControlServer::start_with_token(
            "live-svc",
            "live-tok",
            handler.clone(),
            Some(registry),
        )
        .unwrap();
        let ep = server.endpoint().clone();
        handler.bind_endpoint(ep.clone());
        let mut state = json!({
            "format": "tofu.execution-service/v1",
            "serviceId": ep.service_id,
            "state": "ready",
            "commandControl": ep.to_json(),
            "pid": std::process::id(),
        });
        #[cfg(target_os = "linux")]
        {
            if let Some(started) =
                tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
            {
                state["processStartTime"] = json!(started);
            }
        }
        std::fs::write(&state_path, state.to_string()).unwrap();
        assert_eq!(
            discover_resident_control(&cfg, None).unwrap(),
            Some(state_path)
        );

        // An explicit manager binding still owns the attachment while its
        // record is temporarily absent, even with another live record nearby.
        let managed = tmp.path().join("manager/data/execution-service.json");
        assert_eq!(
            discover_resident_control(&cfg, Some(managed.clone())).unwrap(),
            Some(managed)
        );
        let relative = PathBuf::from("execution-service.json");
        assert_eq!(
            discover_resident_control(&cfg, Some(relative.clone())),
            Err(ConfigError::InvalidExecutionStatePath(relative))
        );

        server.close();
    }

    #[tokio::test]
    async fn active_owner_enumeration_and_timer_sweeps_isolate_multiple_owners() {
        use std::sync::Mutex;
        use tofu_front_host::routes::{ApiStoragePort, RouteStorageError};

        struct MultiOwnerStore {
            users: Value,
            queried_timer_owners: Mutex<Vec<u64>>,
            saw_admin_scope: Mutex<bool>,
            failing_owner: Option<u64>,
        }

        impl ApiStoragePort for MultiOwnerStore {
            fn query(
                &self,
                operation: &str,
                payload: &serde_json::Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "tenant.user.list" => {
                        if payload
                            .contains_key(tofu_contracts::account_read::ADMIN_USER_SCOPE_FIELD)
                        {
                            *self.saw_admin_scope.lock().unwrap() = true;
                        }
                        Ok(self.users.clone())
                    }
                    "timer.index.list" | "timer.list" => {
                        let owner = payload.get("user_id").and_then(Value::as_u64).unwrap_or(0);
                        self.queried_timer_owners.lock().unwrap().push(owner);
                        if self.failing_owner == Some(owner) {
                            return Err(RouteStorageError::new(
                                "database_unavailable",
                                "simulated per-owner failure",
                                true,
                                None,
                                None,
                            ));
                        }
                        Ok(json!([]))
                    }
                    _ => Ok(json!([])),
                }
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &serde_json::Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
        }

        // 1. Multi-owner enumeration preserves primary owner first, deduplicates,
        //    and includes every active owner in the directory.
        let store = Arc::new(MultiOwnerStore {
            users: json!([
                {"id": "u-1", "owner_user_id": 1, "status": "active"},
                {"id": "u-2", "owner_user_id": 22, "status": "active"},
                {"id": "u-3", "owner_user_id": 33, "status": "active"},
                {"id": "u-dup", "owner_user_id": 22, "status": "active"},
                {"id": "u-zero", "owner_user_id": 0, "status": "active"},
            ]),
            queried_timer_owners: Mutex::new(Vec::new()),
            saw_admin_scope: Mutex::new(false),
            failing_owner: Some(22),
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let owners = enumerate_active_owners(&routes, Some(1), true).await;
        assert_eq!(owners, vec![1, 22, 33]);
        assert!(*store.saw_admin_scope.lock().unwrap());

        // 2. Per-owner timer sweeps visit EVERY active owner with explicit owner_id
        //    isolation: a failure on owner 22 never prevents owner 33 from running.
        let errors = Mutex::new(Vec::<(u64, String)>::new());
        let (horizon, had_error) =
            advance_due_timers_for_owners(&routes, &owners, &|| false, &|owner, code| {
                errors.lock().unwrap().push((owner, code.to_owned()));
            })
            .await;
        assert!(had_error);
        assert!(horizon.is_some());
        let visited = store.queried_timer_owners.lock().unwrap().clone();
        assert!(visited.contains(&1));
        assert!(visited.contains(&22));
        assert!(visited.contains(&33));
        assert!(errors
            .lock()
            .unwrap()
            .iter()
            .any(|(owner, code)| *owner == 22 && code == "database_unavailable"));

        // 3. Single-user fallback when directory returns empty / unsupported.
        let empty_store = Arc::new(MultiOwnerStore {
            users: json!([]),
            queried_timer_owners: Mutex::new(Vec::new()),
            saw_admin_scope: Mutex::new(false),
            failing_owner: None,
        });
        let single_routes =
            NativeRoutes::with_store(Arc::clone(&empty_store) as Arc<dyn ApiStoragePort>);
        assert_eq!(
            enumerate_active_owners(&single_routes, Some(7), false).await,
            vec![7]
        );
    }

    #[test]
    fn media_provider_tenant_aligns_with_personal_and_enterprise_contracts() {
        use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

        // Omitted, null, empty, and whitespace-only tenants normalize to "" (never "default").
        for ctx in [
            json!({}),
            json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": null}}}),
            json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": ""}}}),
            json!({"_conversationExecutionIdentity": {"principal": {"tenant_id": "   "}}}),
        ] {
            assert_eq!(
                resolve_media_provider_tenant_id(&ctx, 1, "conv-1", None),
                Ok(String::new()),
                "ctx={ctx}"
            );
        }

        // Personal TofuDB (`principal.tenant_id = "1"` from storage partition, `_workingFactsScope.tenant = null`).
        let personal_tofudb = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "1"}},
            "_turnPrincipalTenantId": "1",
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
        });
        assert_eq!(
            resolve_media_provider_tenant_id(&personal_tofudb, 1, "conv-1", Some(1)),
            Ok(String::new())
        );

        // Explicit multi-user tenant matching storage partition stays "1".
        let enterprise_partition = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "1"}},
            "_turnPrincipalTenantId": "1",
            ATTEMPT_SCOPE: capture_attempt_scope(1, Some("1"), "conv-1"),
        });
        assert_eq!(
            resolve_media_provider_tenant_id(&enterprise_partition, 1, "conv-1", Some(1)),
            Ok("1".to_owned())
        );

        // Explicit named tenant trims surrounding whitespace.
        let named = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "  acme  "}},
            "_turnPrincipalTenantId": "acme",
            ATTEMPT_SCOPE: capture_attempt_scope(1, Some("acme"), "conv-1"),
        });
        assert_eq!(
            resolve_media_provider_tenant_id(&named, 1, "conv-1", Some(1)),
            Ok("acme".to_owned())
        );

        // Conflicting scope vs principal tenant fails closed.
        let mismatch = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "acme"}},
            "_turnPrincipalTenantId": "acme",
            ATTEMPT_SCOPE: capture_attempt_scope(1, Some("beta"), "conv-1"),
        });
        assert!(resolve_media_provider_tenant_id(&mismatch, 1, "conv-1", Some(1)).is_err());

        let null_vs_non_partition = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "2"}},
            "_turnPrincipalTenantId": "2",
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
        });
        assert!(
            resolve_media_provider_tenant_id(&null_vs_non_partition, 1, "conv-1", Some(1)).is_err()
        );

        // Conflicting envelope vs `_turnPrincipalTenantId` and non-string values fail closed.
        let envelope_vs_turn = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": "acme"}},
            "_turnPrincipalTenantId": "beta",
        });
        assert!(resolve_media_provider_tenant_id(&envelope_vs_turn, 1, "conv-1", None).is_err());

        let null_envelope_vs_turn = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": null}},
            "_turnPrincipalTenantId": "beta",
        });
        assert!(
            resolve_media_provider_tenant_id(&null_envelope_vs_turn, 1, "conv-1", None).is_err()
        );

        let non_string = json!({
            "_conversationExecutionIdentity": {"principal": {"tenant_id": 42}},
        });
        assert!(resolve_media_provider_tenant_id(&non_string, 1, "conv-1", None).is_err());

        // Legacy/non-envelope context honors `_turnPrincipalTenantId` and ignores unreserved keys.
        let legacy = json!({
            "_turnPrincipalTenantId": " acme ",
            "tenantId": "spoofed",
        });
        assert_eq!(
            resolve_media_provider_tenant_id(&legacy, 1, "conv-1", None),
            Ok("acme".to_owned())
        );

        let unreserved_only = json!({
            "tenantId": "spoofed",
            "tenant_id": "spoofed",
        });
        assert_eq!(
            resolve_media_provider_tenant_id(&unreserved_only, 1, "conv-1", Some(1)),
            Ok(String::new())
        );
    }
}
