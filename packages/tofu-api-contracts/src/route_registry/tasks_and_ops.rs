//! Tasks, scheduler, orchestrations, automations, agents, trading, database, logs, and operations routes.

use super::{route, v4, Access::Public, Access::Require, Owner, RouteRegistration};

const PAGES: Owner = owner!("routes/pages", "routes/non_v4", "routes/meta");
const UPLOADS: Owner = owner!("routes/uploads", "routes/media_document_upload");
const META_WITH_NON_V4: Owner = owner!("routes/meta", "routes/non_v4");
const PUSH_HUB: Owner = owner!("push/hub");
const RESPONSE_SURFACES: Owner = owner!("routes/response_surfaces", "routes/non_v4");
const ACTIVITY: Owner = owner!("routes/activity");
const AGENTS_WITH_LLM_LIVE: Owner = owner!("routes/agents", "routes/llm_live");
const AGENTS_WITH_SWARM_LLM_LIVE: Owner =
    owner!("routes/agents", "routes/swarm", "routes/llm_live");
const CONVERSATIONS_SYNC_PROJECTION: Owner =
    owner!("routes/conversations/sync_projection", "conversation_sse");
const AUTOMATIONS: Owner = owner!(
    "routes/automations/mod",
    "routes/automations/definitions",
    "routes/automations/runs",
    "routes/automations/skill_sources"
);
const META: Owner = owner!("routes/meta");
const CAPABILITIES: Owner = owner!("routes/capabilities");
const CLIENT_SUPPORT: Owner = owner!("routes/client_support");
const DATABASE_PANEL: Owner = owner!("routes/database_panel");
const CONFIG_SURFACE: Owner = owner!("routes/config_surface", "routes/server_config");
const FOLDERS: Owner = owner!("routes/folders");
const CREDENTIALS: Owner = owner!("routes/credentials");
const LOCAL_SERVE: Owner = owner!("routes/local_serve", "routes/local_serve_reconcile");
const LOGS: Owner = owner!(
    "routes/logs/mod",
    "routes/logs/aggregates",
    "routes/logs/diagnose"
);
const MODEL_INTELLIGENCE: Owner = owner!("routes/model_intelligence");
const ORCHESTRATIONS: Owner = owner!("routes/orchestrations");
const ORCHESTRATIONS_EXT: Owner = owner!("routes/orchestrations_ext");
const ORCHESTRATIONS_EXT_LIVE_REPLAY: Owner = owner!("routes/orchestrations_ext/live_replay");
const TASKS: Owner = owner!("routes/tasks", "routes/tasks/archive_and_trace");
const ORCHESTRATIONS_EXT_WITH_CONTROL_START: Owner = owner!(
    "routes/orchestrations_ext",
    "routes/orchestrations_ext/control_start"
);
const MEMORY: Owner = owner!(
    "routes/memory",
    "routes/memory/flat_crud",
    "routes/memory/working_facts_handlers"
);
const PAPER_FOLDERS_LIBRARY: Owner = owner!("routes/paper/folders_library");
const DEVICES_FABRIC: Owner = owner!("routes/devices/fabric", "routes/devices/fabric/public_page");
const PROOF: Owner = owner!("routes/proof");
const SCHEDULER: Owner = owner!(
    "routes/scheduler",
    "routes/scheduler/timer_check",
    "routes/scheduler/timer_workspace"
);
const SITE_PACKS: Owner = owner!("routes/site_packs");
const SWARM: Owner = owner!("routes/swarm");
const AGENTS_WITH_MCP: Owner = owner!("routes/agents", "routes/mcp");
const TRADING_CASH: Owner = owner!("routes/trading_cash");
const TRADING_HOLDINGS: Owner = owner!("routes/trading_holdings");
const TRADING_HOLDINGS_WRITE: Owner = owner!("routes/trading_holdings_write");
const TRADING_HOLDINGS_CLEAR: Owner = owner!("routes/trading_holdings_clear");
const TRADING_RECONCILE: Owner = owner!("routes/trading_reconcile");
const TRADING_PROVIDER_HISTORY: Owner = owner!("routes/trading_provider_history");
const TRADING_NAV_HISTORY: Owner = owner!("routes/trading_nav_history");
const TRADING_REPLAY_JOBS: Owner = owner!("routes/trading_replay_jobs");
const TRADING_REPLAYS: Owner = owner!("routes/trading_replays");
const TRADING_ASSET_SEARCH: Owner = owner!("routes/trading_asset_search");
const TRADING_MARKET_COVERAGE: Owner = owner!("routes/trading_market_coverage");
const TRADING_PRICE_SNAPSHOTS: Owner = owner!("routes/trading_price_snapshots");
const TRADING_SIM_ARCHIVE: Owner = owner!("routes/trading_sim_archive");
const TRADING_STRATEGY_ARCHIVE: Owner = owner!("routes/trading_strategy_archive");
const TRADING_TRANSACTIONS: Owner = owner!("routes/trading_transactions");
const USAGE: Owner = owner!("routes/usage");
const VIDEO_UPLOAD: Owner = owner!("routes/video_upload");
const WEBHOOKS: Owner = owner!("routes/webhooks");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("POST", "/api/client-error", Require(&["conversations"]))
        .operation("common_client_error_post")
        .describe(&["legacy"], "common.client_error")
        .undocumented()
        .handler(PAGES, "client_error"),
    route("POST", "/api/doc/parse", Require(&["conversations"]))
        .operation("upload_parse_document_post")
        .describe(&["legacy"], "upload.parse_document")
        .undocumented()
        .handler(UPLOADS, "parse_document"),
    route("GET", "/api/docs", Public)
        .raw_success()
        .handler(META_WITH_NON_V4, "swagger_ui"),
    route("GET", "/api/openapi.json", Public)
        .undocumented()
        .handler(META_WITH_NON_V4, "openapi_json"),
    route("POST", "/api/openapi.refresh", Require(&["admin"]))
        .raw_success()
        .handler(META_WITH_NON_V4, "openapi_refresh"),
    route("GET", "/api/openapi.yaml", Public)
        .raw_success()
        .handler(META_WITH_NON_V4, "openapi_yaml"),
    route("POST", "/api/pdf/parse", Require(&["conversations"]))
        .operation("upload_parse_pdf_post")
        .describe(&["legacy"], "upload.parse_pdf")
        .undocumented()
        .handler(UPLOADS, "parse_pdf"),
    route("POST", "/api/pdf/vlm-parse", Require(&["tasks"]))
        .operation("upload_pdf_vlm_parse_post")
        .describe(&["legacy"], "upload.pdf_vlm_parse")
        .undocumented()
        .handler(UPLOADS, "pdf_vlm_parse"),
    route("GET", "/api/push", Require(&["conversations"]))
        .operation("push_push_ws_get")
        .describe(&["legacy"], "push.push_ws")
        .undocumented()
        .websocket()
        .handler(PUSH_HUB, "push_ws"),
    route("POST", "/api/push/debug/presence", Require(&["admin"]))
        .operation("push_debug_presence_post")
        .describe(&["legacy"], "push.debug_presence")
        .undocumented()
        .handler(PUSH_HUB, "debug_presence"),
    route("GET", "/api/push/front-door-bridge", Require(&["admin"]))
        .operation("push_push_front_door_bridge_get")
        .describe(&["legacy"], "push.push_front_door_bridge")
        .undocumented()
        .websocket()
        .handler(PUSH_HUB, "push_front_door_bridge"),
    route("GET", "/api/ready", Public)
        .operation("common_readiness_check_get")
        .describe(&["legacy"], "common.readiness_check")
        .undocumented()
        .handler(PAGES, "readiness_check"),
    route("GET", "/api/redoc", Public)
        .raw_success()
        .handler(META_WITH_NON_V4, "redoc_ui"),
    route("GET", "/api/response-assets/<asset_id>", Require(&["conversations"]))
        .operation("response_assets_response_asset_get")
        .openapi_path("/api/response-assets/{asset_id}")
        .describe(&["artifacts"], "Get an owned response image")
        .raw_success()
        .handler(RESPONSE_SURFACES, "response_asset"),
    route("GET", "/api/response-assets/artifacts/<artifact_id>", Require(&["conversations"]))
        .operation("response_assets_response_artifact_get")
        .openapi_path("/api/response-assets/artifacts/{artifact_id}")
        .describe(&["artifacts"], "Resolve an owned same-conversation rich artifact action")
        .raw_success()
        .handler(RESPONSE_SURFACES, "response_artifact"),
    route("GET", "/api/response-surfaces/providers", Require(&["conversations"]))
        .operation("response_assets_response_providers_get")
        .describe(&["artifacts"], "List configured resource providers in an owned response context")
        .raw_success()
        .handler(RESPONSE_SURFACES, "response_providers"),
    route("GET", "/api/response-surfaces/resources", Require(&["conversations"]))
        .operation("response_assets_response_resources_get")
        .describe(&["artifacts"], "Read live compute resources in an owned response context")
        .raw_success()
        .handler(RESPONSE_SURFACES, "response_resources"),
    v4("GET", "/api/v4/activity/background", Require(&["tasks"]))
        .operation("api_v1_activity_v4_background_activity_0_get")
        .describe(&["activity"], "Live background activity (swarms + background commands)")
        .handler(ACTIVITY, "background_activity"),
    v4("POST", "/api/v4/agent/run", Require(&["agents:run"]))
        .operation("api_v1_agent_run_v4_agent_run_0_post")
        .describe(&["agents"], "Single-call agent runtime")
        .handler(AGENTS_WITH_LLM_LIVE, "agent_run"),
    v4("POST", "/api/v4/agents/browser/fetch", Require(&["agents:browser"]))
        .operation("api_v1_agents_v4_browser_fetch_10_post")
        .describe(&["agents"], "Fetch a URL via the server-side browser pipeline")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "browser_fetch"),
    v4("POST", "/api/v4/agents/image-gen", Require(&["agents:image"]))
        .operation("api_v1_agents_v4_image_gen_11_post")
        .describe(&["agents"], "Generate an image (delegates to the image-gen tool)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "image_gen"),
    v4("POST", "/api/v4/agents/memory/search", Require(&["agents:memory"]))
        .operation("api_v1_agents_v4_memory_search_7_post")
        .describe(&["agents"], "Search memories")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "memory_search"),
    v4("POST", "/api/v4/agents/paper/report", Require(&["agents:paper"]))
        .operation("api_v1_agents_v4_paper_report_start_0_post")
        .describe(&["agents"], "Start a paper-report task")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "paper_report_start"),
    v4("GET", "/api/v4/agents/paper/report/poll", Require(&["agents:paper"]))
        .operation("api_v1_agents_v4_paper_report_poll_v1_5_get")
        .describe(&["agents"], "Poll a paper-report task (cursor-based event replay)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "paper_report_poll_v1"),
    v4("POST", "/api/v4/agents/paper/translate", Require(&["agents:paper"]))
        .operation("api_v1_agents_v4_paper_translate_start_1_post")
        .describe(&["agents"], "Start a paper-translate task")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "paper_translate_start"),
    v4("GET", "/api/v4/agents/paper/translate/poll", Require(&["agents:paper"]))
        .operation("api_v1_agents_v4_paper_translate_poll_v1_6_get")
        .describe(&["agents"], "Poll a paper-translate task (cursor-based event replay)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "paper_translate_poll_v1"),
    v4("POST", "/api/v4/agents/search", Require(&["agents:search"]))
        .operation("api_v1_agents_v4_search_run_8_post")
        .describe(&["agents"], "Run a web search (synchronous, full pipeline)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "search_run"),
    v4("POST", "/api/v4/agents/search/async", Require(&["agents:search"]))
        .operation("api_v1_agents_v4_search_run_async_9_post")
        .describe(&["agents"], "Run a web search asynchronously (returns task_id)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "search_run_async"),
    v4("POST", "/api/v4/agents/swarm/abort/<task_id>", Require(&["agents:swarm"]))
        .operation("api_v1_agents_v4_swarm_abort_13_post")
        .openapi_path("/api/v4/agents/swarm/abort/{task_id}")
        .describe(&["agents"], "Abort a swarm")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "swarm_abort"),
    v4("GET", "/api/v4/agents/swarm/status/<task_id>", Require(&["agents:swarm"]))
        .operation("api_v1_agents_v4_swarm_status_12_get")
        .openapi_path("/api/v4/agents/swarm/status/{task_id}")
        .describe(&["agents"], "Get swarm status for a task")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "swarm_status"),
    v4("POST", "/api/v4/agents/translate", Require(&["agents:translate"]))
        .operation("api_v1_agents_v4_translate_start_2_post")
        .describe(&["agents"], "Start a translation task")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "translate_start"),
    v4("GET", "/api/v4/agents/translate/poll/<task_id>", Require(&["agents:translate"]))
        .operation("api_v1_agents_v4_translate_poll_v1_3_get")
        .openapi_path("/api/v4/agents/translate/poll/{task_id}")
        .describe(&["agents"], "Poll a translation task (flat-result format)")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "translate_poll_v1"),
    v4("POST", "/api/v4/agents/translate/poll/batch", Require(&["agents:translate"]))
        .operation("api_v1_agents_v4_translate_poll_batch_v1_4_post")
        .describe(&["agents"], "Batch-poll multiple translation tasks")
        .handler(AGENTS_WITH_SWARM_LLM_LIVE, "translate_poll_batch_v1"),
    route("POST", "/api/v4/attempts/<attempt_id>/abort", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationAttemptAbort")
        .openapi_path("/api/v4/attempts/{attemptId}/abort")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_attempt_abort_v3"),
    v4("GET", "/api/v4/automations/actions", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_actions_2_get")
        .describe(&["automations"], "List admitted automation action contracts")
        .handler(AUTOMATIONS, "actions"),
    v4("GET", "/api/v4/automations/conversations/<conversation_id>/attempts/<attempt_id>/presentations", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_presentations_13_get")
        .openapi_path("/api/v4/automations/conversations/{conversation_id}/attempts/{attempt_id}/presentations")
        .describe(&["automations"], "Read owned task-start presentations from immutable run outputs")
        .handler(AUTOMATIONS, "presentations"),
    v4("GET", "/api/v4/automations/definitions", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_definitions_3_get")
        .describe(&["automations"], "Page owned automation definitions")
        .handler(AUTOMATIONS, "definitions"),
    v4("DELETE", "/api/v4/automations/definitions/<entity_id>", Require(&["automations:read", "automations:manage"]))
        .operation("api_v1_automations_v4_retire_7_delete")
        .openapi_path("/api/v4/automations/definitions/{entity_id}")
        .describe(&["automations"], "Retire an owned automation without deleting accepted runs")
        .scope(Some("automations:manage"))
        .handler(AUTOMATIONS, "retire"),
    v4("GET", "/api/v4/automations/definitions/<entity_id>", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_definition_4_get")
        .openapi_path("/api/v4/automations/definitions/{entity_id}")
        .describe(&["automations"], "Read an owned automation definition")
        .handler(AUTOMATIONS, "definition"),
    v4("PUT", "/api/v4/automations/definitions/<entity_id>", Require(&["automations:read", "automations:manage"]))
        .operation("api_v1_automations_v4_publish_5_put")
        .openapi_path("/api/v4/automations/definitions/{entity_id}")
        .describe(&["automations"], "Atomically publish an approved automation revision")
        .scope(Some("automations:manage"))
        .handler(AUTOMATIONS, "publish"),
    v4("POST", "/api/v4/automations/definitions/<entity_id>/pause", Require(&["automations:read", "automations:manage"]))
        .operation("api_v1_automations_v4_pause_6_post")
        .openapi_path("/api/v4/automations/definitions/{entity_id}/pause")
        .describe(&["automations"], "Pause future automatic occurrences")
        .scope(Some("automations:manage"))
        .handler(AUTOMATIONS, "pause"),
    v4("GET", "/api/v4/automations/definitions/<entity_id>/runs", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_history_9_get")
        .openapi_path("/api/v4/automations/definitions/{entity_id}/runs")
        .describe(&["automations"], "Page recent runs newest first")
        .handler(AUTOMATIONS, "history"),
    v4("POST", "/api/v4/automations/definitions/<entity_id>/runs", Require(&["automations:read", "automations:execute"]))
        .operation("api_v1_automations_v4_start_8_post")
        .openapi_path("/api/v4/automations/definitions/{entity_id}/runs")
        .describe(&["automations"], "Admit or recover one manual occurrence of an exact revision")
        .scope(Some("automations:execute"))
        .handler(AUTOMATIONS, "start"),
    v4("GET", "/api/v4/automations/projects", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_projects_14_get")
        .describe(&["automations"], "Page owned automation project bindings")
        .handler(AUTOMATIONS, "projects"),
    v4("PUT", "/api/v4/automations/projects", Require(&["automations:manage"]))
        .operation("api_v1_automations_v4_update_project_16_put")
        .describe(&["automations"], "Register or revise an owned automation project binding")
        .handler(AUTOMATIONS, "update_project"),
    v4("GET", "/api/v4/automations/projects/<entity_id>", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_project_15_get")
        .openapi_path("/api/v4/automations/projects/{entity_id}")
        .describe(&["automations"], "Read an owned automation project binding")
        .handler(AUTOMATIONS, "project"),
    v4("GET", "/api/v4/automations/runs/<entity_id>", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_run_10_get")
        .openapi_path("/api/v4/automations/runs/{entity_id}")
        .describe(&["automations"], "Read one owned automation run")
        .handler(AUTOMATIONS, "run"),
    v4("POST", "/api/v4/automations/runs/<entity_id>/approve", Require(&["automations:read", "automations:manage", "automations:execute"]))
        .operation("api_v1_automations_v4_approve_12_post")
        .openapi_path("/api/v4/automations/runs/{entity_id}/approve")
        .describe(&["automations"], "Approve one reviewed automation step and wake its owned run")
        .scope(Some("automations:manage"))
        .handler(AUTOMATIONS, "approve"),
    v4("POST", "/api/v4/automations/runs/<entity_id>/cancel", Require(&["automations:read", "automations:manage"]))
        .operation("api_v1_automations_v4_cancel_11_post")
        .openapi_path("/api/v4/automations/runs/{entity_id}/cancel")
        .describe(&["automations"], "Record owned run cancellation intent")
        .scope(Some("automations:manage"))
        .handler(AUTOMATIONS, "cancel"),
    v4("GET", "/api/v4/automations/skill-source", Require(&["automations:read"]))
        .operation("api_v1_automations_v4_skill_source_0_get")
        .describe(&["automations"], "Read owned skill provider configuration")
        .handler(AUTOMATIONS, "skill_source"),
    v4("PUT", "/api/v4/automations/skill-source", Require(&["automations:manage"]))
        .operation("api_v1_automations_v4_update_skill_source_1_put")
        .describe(&["automations"], "Configure owned skill provider credentials")
        .handler(AUTOMATIONS, "update_skill_source"),
    route("GET", "/api/v4/boot", Require(&["capabilities"]))
        .operation("api_v4_boot_status_get")
        .describe(&["v4"], "api_v4.boot_status")
        .undocumented()
        .handler(META, "boot_status"),
    route("POST", "/api/v4/boot/retry", Require(&["admin"]))
        .operation("api_v4_boot_retry_post")
        .describe(&["v4"], "api_v4.boot_retry")
        .undocumented()
        .handler(META, "boot_retry"),
    v4("GET", "/api/v4/capabilities", Public)
        .operation("api_v1_capabilities_v4_capabilities_0_get")
        .describe(&["capabilities"], "Capabilities — runtime model/tool/agent registry")
        .handler(CAPABILITIES, "capabilities"),
    v4("POST", "/api/v4/capabilities/environment/refresh", Require(&["admin"]))
        .operation("api_v1_capabilities_v4_refresh_environment_capabilities_1_post")
        .describe(&["capabilities"], "Re-scan this kernel's environment capabilities")
        .handler(CAPABILITIES, "refresh_environment_capabilities"),
    v4("POST", "/api/v4/client/browser-reports", Require(&["conversations"]))
        .operation("api_v1_client_support_v4_client_browser_reports_post_v1_3_post")
        .describe(&["diagnostics"], "Receive same-origin Reporting API crash reports")
        .handler(CLIENT_SUPPORT, "client_browser_reports_post_v1"),
    v4("POST", "/api/v4/client/crash-report", Require(&["conversations"]))
        .operation("api_v1_client_support_v4_client_crash_report_post_v1_2_post")
        .describe(&["diagnostics"], "Record the unclean exit of a browser page instance")
        .handler(CLIENT_SUPPORT, "client_crash_report_post_v1"),
    route("GET", "/api/v4/conversation-events", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationSyncMultiplexedEvents")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_sync_multiplexed_events"),
    v4("POST", "/api/v4/database/backend", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_backend_switch_4_post")
        .describe(&["system"], "Switch the storage backend")
        .handler(DATABASE_PANEL, "database_backend_switch"),
    v4("POST", "/api/v4/database/backup", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_backup_now_7_post")
        .describe(&["system"], "Mirror one verified backup to the stable directory now")
        .handler(DATABASE_PANEL, "database_backup_now"),
    v4("GET", "/api/v4/database/migration", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_migration_5_get")
        .describe(&["system"], "Poll the SQLite→TofuDB migration job")
        .handler(DATABASE_PANEL, "database_migration"),
    v4("POST", "/api/v4/database/migration/cancel", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_migration_cancel_6_post")
        .describe(&["system"], "Abandon the current SQLite→TofuDB migration")
        .handler(DATABASE_PANEL, "database_migration_cancel"),
    v4("GET", "/api/v4/database/paths", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_paths_1_get")
        .describe(&["system"], "Probe candidate storage paths")
        .handler(DATABASE_PANEL, "database_paths"),
    v4("POST", "/api/v4/database/paths", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_paths_apply_2_post")
        .describe(&["system"], "Configure native search projection or backend accelerated write front")
        .handler(DATABASE_PANEL, "database_paths_apply"),
    v4("POST", "/api/v4/database/preferences", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_preferences_3_post")
        .describe(&["system"], "Save panel preferences")
        .handler(DATABASE_PANEL, "database_preferences"),
    v4("GET", "/api/v4/database/status", Require(&["admin"]))
        .operation("api_v1_database_panel_v4_database_status_0_get")
        .describe(&["system"], "Database engine status for the settings panel")
        .handler(DATABASE_PANEL, "database_status"),
    v4("GET", "/api/v4/dispatch/endpoint-metrics", Require(&["admin"]))
        .operation("api_v1_common_v4_dispatch_endpoint_metrics_5_get")
        .describe(&["v4"], "api_v1_common_v4.dispatch_endpoint_metrics_5")
        .undocumented()
        .handler(PAGES, "dispatch_endpoint_metrics"),
    v4("POST", "/api/v4/dispatch/key-override", Require(&["admin"]))
        .operation("api_v1_common_v4_dispatch_key_override_8_post")
        .describe(&["v4"], "api_v1_common_v4.dispatch_key_override_8")
        .undocumented()
        .handler(PAGES, "dispatch_key_override"),
    v4("GET", "/api/v4/dispatch/key-stats", Require(&["admin"]))
        .operation("api_v1_common_v4_dispatch_key_stats_7_get")
        .describe(&["v4"], "api_v1_common_v4.dispatch_key_stats_7")
        .undocumented()
        .handler(PAGES, "dispatch_key_stats"),
    v4("GET", "/api/v4/dispatch/model-health", Require(&["admin"]))
        .operation("api_v1_common_v4_dispatch_model_health_6_get")
        .describe(&["v4"], "api_v1_common_v4.dispatch_model_health_6")
        .undocumented()
        .handler(PAGES, "dispatch_model_health"),
    v4("GET", "/api/v4/dispatch/quota", Require(&["admin"]))
        .operation("api_v1_common_v4_dispatch_quota_4_get")
        .describe(&["v4"], "api_v1_common_v4.dispatch_quota_4")
        .undocumented()
        .handler(PAGES, "dispatch_quota"),
    v4("GET", "/api/v4/features", Require(&["capabilities"]))
        .operation("api_v1_common_v4_features_9_get")
        .describe(&["v4"], "api_v1_common_v4.features_9")
        .undocumented()
        .handler(PAGES, "features"),
    v4("POST", "/api/v4/features", Require(&["admin"]))
        .operation("api_v1_common_v4_save_features_10_post")
        .describe(&["v4"], "api_v1_common_v4.save_features_10")
        .undocumented()
        .handler(PAGES, "save_features"),
    v4("GET", "/api/v4/feishu/status", Require(&["conversations"]))
        .operation("api_v1_config_v4_feishu_status_3_get")
        .describe(&["v4"], "api_v1_config_v4.feishu_status_3")
        .undocumented()
        .handler(CONFIG_SURFACE, "feishu_status"),
    v4("GET", "/api/v4/folders", Require(&["conversations"]))
        .operation("api_v1_folders_v4_list_folders_0_get")
        .describe(&["conversations"], "List conversation folders")
        .handler(FOLDERS, "list_folders"),
    v4("POST", "/api/v4/folders", Require(&["conversations"]))
        .operation("api_v1_folders_v4_create_folder_1_post")
        .describe(&["conversations"], "Create a folder")
        .handler(FOLDERS, "create_folder"),
    v4("DELETE", "/api/v4/folders/<folder_id>", Require(&["conversations"]))
        .operation("api_v1_folders_v4_delete_folder_3_delete")
        .openapi_path("/api/v4/folders/{folder_id}")
        .describe(&["conversations"], "Delete a folder")
        .handler(FOLDERS, "delete_folder"),
    v4("PUT", "/api/v4/folders/<folder_id>", Require(&["conversations"]))
        .operation("api_v1_folders_v4_update_folder_2_put")
        .openapi_path("/api/v4/folders/{folder_id}")
        .describe(&["conversations"], "Update project folder settings")
        .handler(FOLDERS, "update_folder"),
    v4("POST", "/api/v4/folders/reorder", Require(&["conversations"]))
        .operation("api_v1_folders_v4_reorder_folders_4_post")
        .describe(&["conversations"], "Reorder folders")
        .handler(FOLDERS, "reorder_folders"),
    v4("GET", "/api/v4/keys", Require(&["admin"]))
        .operation("api_v1_keys_v4_list_keys_route_1_get")
        .describe(&["keys"], "List API keys")
        .handler(CREDENTIALS, "list_keys_route"),
    v4("POST", "/api/v4/keys", Require(&["admin"]))
        .operation("api_v1_keys_v4_create_key_route_2_post")
        .describe(&["keys"], "Create an API key")
        .handler(CREDENTIALS, "create_key_route"),
    v4("DELETE", "/api/v4/keys/<key_id>", Require(&["admin"]))
        .operation("api_v1_keys_v4_delete_key_route_5_delete")
        .openapi_path("/api/v4/keys/{key_id}")
        .describe(&["keys"], "Revoke an API key")
        .handler(CREDENTIALS, "delete_key_route"),
    v4("GET", "/api/v4/keys/<key_id>", Require(&["admin"]))
        .operation("api_v1_keys_v4_get_key_route_3_get")
        .openapi_path("/api/v4/keys/{key_id}")
        .describe(&["keys"], "Get an API key")
        .handler(CREDENTIALS, "get_key_route"),
    v4("PATCH", "/api/v4/keys/<key_id>", Require(&["admin"]))
        .operation("api_v1_keys_v4_update_key_route_4_patch")
        .openapi_path("/api/v4/keys/{key_id}")
        .describe(&["keys"], "Update an API key")
        .handler(CREDENTIALS, "update_key_route"),
    v4("GET", "/api/v4/keys/whoami", Public)
        .operation("api_v1_keys_v4_whoami_0_get")
        .describe(&["keys"], "Current authentication context")
        .handler(CREDENTIALS, "whoami"),
    v4("GET", "/api/v4/local-serve/deployments", Require(&["providers"]))
        .operation("api_v1_local_serve_v4_get_local_serve_deployments_2_get")
        .describe(&["models"], "List managed local deployments with live status")
        .handler(LOCAL_SERVE, "get_local_serve_deployments"),
    v4("GET", "/api/v4/local-serve/hardware", Require(&["providers"]))
        .operation("api_v1_local_serve_v4_get_local_serve_hardware_0_get")
        .describe(&["models"], "Probe local hardware for model deployment")
        .handler(LOCAL_SERVE, "get_local_serve_hardware"),
    v4("GET", "/api/v4/local-serve/recommendations", Require(&["providers"]))
        .operation("api_v1_local_serve_v4_get_local_serve_recommendations_1_get")
        .describe(&["models"], "Rank the open-model catalog against local hardware")
        .handler(LOCAL_SERVE, "get_local_serve_recommendations"),
    v4("GET", "/api/v4/logs/aggregates", Require(&["chat"]))
        .operation("api_v1_logs_v4_log_aggregates_view_8_get")
        .describe(&["logs"], "error.log fingerprint rollup, sorted by frequency")
        .handler(LOGS, "log_aggregates_view"),
    v4("POST", "/api/v4/logs/clean", Require(&["chat"]))
        .operation("api_v1_logs_v4_logs_clean_0_post")
        .describe(&["logs"], "Detect log noise and return a cleaning report")
        .handler(LOGS, "logs_clean"),
    v4("POST", "/api/v4/logs/client", Require(&["chat"]))
        .operation("api_v1_logs_v4_client_logs_relay_6_post")
        .describe(&["logs"], "Relay browser console lines into logs/frontend.log")
        .handler(LOGS, "client_logs_relay"),
    v4("POST", "/api/v4/logs/compress", Require(&["admin"]))
        .operation("api_v1_common_v4_log_compress_0_post")
        .describe(&["v4"], "api_v1_common_v4.log_compress_0")
        .undocumented()
        .handler(PAGES, "log_compress"),
    v4("GET", "/api/v4/logs/diagnostics", Require(&["admin"]))
        .operation("api_v1_logs_v4_log_diagnostics_view_7_get")
        .describe(&["logs"], "Storage-independent, model-sized incident diagnosis")
        .handler(LOGS, "log_diagnostics_view"),
    v4("GET", "/api/v4/logs/digest", Require(&["chat"]))
        .operation("api_v1_logs_v4_log_digest_view_9_get")
        .describe(&["logs"], "LLM-facing differential log digest (NEW/ESCALATING/RECURRING/RESOLVED)")
        .handler(LOGS, "log_digest_view"),
    v4("POST", "/api/v4/messages/cost", Require(&["chat"]))
        .operation("api_v1_logs_v4_message_cost_4_post")
        .describe(&["logs"], "Compute USD + CNY cost from a usage dict")
        .handler(LOGS, "message_cost"),
    v4("POST", "/api/v4/messages/cost/batch", Require(&["chat"]))
        .operation("api_v1_logs_v4_message_cost_batch_5_post")
        .describe(&["logs"], "Compute cost for many usages in one round-trip")
        .handler(LOGS, "message_cost_batch"),
    v4("POST", "/api/v4/messages/extract-file-changes", Require(&["chat"]))
        .operation("api_v1_logs_v4_extract_file_changes_route_1_post")
        .describe(&["logs"], "Extract file-change list from a tool-rounds blob")
        .handler(LOGS, "extract_file_changes_route"),
    v4("POST", "/api/v4/messages/extract-file-changes/batch", Require(&["chat"]))
        .operation("api_v1_logs_v4_extract_file_changes_batch_route_2_post")
        .describe(&["logs"], "Batch extract file-change lists for many messages")
        .handler(LOGS, "extract_file_changes_batch_route"),
    v4("GET", "/api/v4/model-intelligence/aa", Require(&["providers"]))
        .operation("api_v1_model_intelligence_v4_get_aa_scores_0_get")
        .describe(&["models"], "Read owner Artificial Analysis score enrichment")
        .handler(MODEL_INTELLIGENCE, "get_aa_scores"),
    v4("PUT", "/api/v4/model-intelligence/aa/key", Require(&["providers"]))
        .operation("api_v1_model_intelligence_v4_put_aa_key_4_put")
        .describe(&["models"], "Save or clear the owner Artificial Analysis API key")
        .handler(MODEL_INTELLIGENCE, "put_aa_key"),
    v4("POST", "/api/v4/model-intelligence/aa/refresh", Require(&["providers"]))
        .operation("api_v1_model_intelligence_v4_refresh_aa_scores_1_post")
        .describe(&["models"], "Refresh owner Artificial Analysis scores")
        .handler(MODEL_INTELLIGENCE, "refresh_aa_scores"),
    v4("GET", "/api/v4/model-intelligence/openrouter-pricing", Require(&["providers"]))
        .operation("api_v1_model_intelligence_v4_get_openrouter_pricing_2_get")
        .describe(&["models"], "Read the OpenRouter pricing cross-check report")
        .handler(MODEL_INTELLIGENCE, "get_openrouter_pricing"),
    v4("POST", "/api/v4/model-intelligence/openrouter-pricing/refresh", Require(&["providers"]))
        .operation("api_v1_model_intelligence_v4_refresh_openrouter_pricing_3_post")
        .describe(&["models"], "Refresh OpenRouter pricing and fill uncovered Model list prices")
        .handler(MODEL_INTELLIGENCE, "refresh_openrouter_pricing"),
    v4("POST", "/api/v4/network/proxy-test", Require(&["admin"]))
        .operation("api_v1_config_v4_test_network_proxy_4_post")
        .describe(&["v4"], "api_v1_config_v4.test_network_proxy_4")
        .undocumented()
        .handler(CONFIG_SURFACE, "test_network_proxy"),
    route("GET", "/api/v4/openapi.json", Public)
        .operation("getApiV4OpenApi")
        .describe(&[], "Return this canonical OpenAPI document")
        .undocumented()
        .handler(META, "api_v4_openapi"),
    v4("GET", "/api/v4/orchestrations", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_list_orchestrations_0_get")
        .describe(&["orchestrations"], "List orchestration definitions")
        .handler(ORCHESTRATIONS, "register_orchestration_definition_routes.<locals>.list_orchestrations"),
    v4("POST", "/api/v4/orchestrations", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_create_orchestration_2_post")
        .describe(&["orchestrations"], "Create an orchestration definition")
        .handler(ORCHESTRATIONS, "register_orchestration_definition_routes.<locals>.create_orchestration"),
    v4("DELETE", "/api/v4/orchestrations/<orch_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_delete_orchestration_4_delete")
        .openapi_path("/api/v4/orchestrations/{orch_id}")
        .describe(&["orchestrations"], "Delete an orchestration definition")
        .handler(ORCHESTRATIONS, "register_orchestration_definition_routes.<locals>.delete_orchestration"),
    v4("GET", "/api/v4/orchestrations/<orch_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_get_orchestration_1_get")
        .openapi_path("/api/v4/orchestrations/{orch_id}")
        .describe(&["orchestrations"], "Get one orchestration definition")
        .handler(ORCHESTRATIONS, "register_orchestration_definition_routes.<locals>.get_orchestration"),
    v4("PUT", "/api/v4/orchestrations/<orch_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_update_orchestration_3_put")
        .openapi_path("/api/v4/orchestrations/{orch_id}")
        .describe(&["orchestrations"], "Replace an orchestration definition")
        .handler(ORCHESTRATIONS, "register_orchestration_definition_routes.<locals>.update_orchestration"),
    v4("GET", "/api/v4/orchestrations/authoring-contract", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_authoring_contract_orchestration_8_get")
        .describe(&["orchestrations"], "Get the Orchestration Studio authoring contract")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_authoring_routes.<locals>.authoring_contract_orchestration"),
    v4("GET", "/api/v4/orchestrations/builtin/<name>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_builtin_orchestration_7_get")
        .openapi_path("/api/v4/orchestrations/builtin/{name}")
        .describe(&["orchestrations"], "Get a built-in canonical flow definition")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_authoring_routes.<locals>.builtin_orchestration"),
    v4("POST", "/api/v4/orchestrations/compose", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_compose_orchestration_6_post")
        .describe(&["orchestrations"], "Compose / edit a definition from natural language")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_authoring_routes.<locals>.compose_orchestration"),
    v4("POST", "/api/v4/orchestrations/layout", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_layout_orchestration_9_post")
        .describe(&["orchestrations"], "Auto-layout a definition (tidy node positions)")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_authoring_routes.<locals>.layout_orchestration"),
    v4("POST", "/api/v4/orchestrations/plan", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_plan_orchestration_10_post")
        .describe(&["orchestrations"], "Dry-run a definition (no agents run)")
        .handler(ORCHESTRATIONS_EXT_LIVE_REPLAY, "register_orchestration_runtime_routes.<locals>.plan_orchestration"),
    v4("POST", "/api/v4/orchestrations/run", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_run_orchestration_11_post")
        .describe(&["orchestrations"], "Execute an orchestration (background task)")
        .handler(ORCHESTRATIONS_EXT_LIVE_REPLAY, "register_orchestration_runtime_routes.<locals>.run_orchestration"),
    v4("POST", "/api/v4/orchestrations/run/abort/<task_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4__abort_22_post")
        .openapi_path("/api/v4/orchestrations/run/abort/{task_id}")
        .describe(&["orchestrations"], "Abort orchestration-run task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("POST", "/api/v4/orchestrations/run/human-approve", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_orchestration_human_approve_18_post")
        .describe(&["orchestrations"], "Resolve a human approval gate in a running flow")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_mutation_routes.<locals>.orchestration_human_approve"),
    v4("POST", "/api/v4/orchestrations/run/human-input", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_orchestration_human_input_19_post")
        .describe(&["orchestrations"], "Resolve a human input gate in a running flow")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_mutation_routes.<locals>.orchestration_human_input"),
    v4("GET", "/api/v4/orchestrations/run/poll/<task_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4__poll_12_get")
        .openapi_path("/api/v4/orchestrations/run/poll/{task_id}")
        .describe(&["orchestrations"], "Poll orchestration-run task events")
        .handler(TASKS, "register_task_routes.<locals>._poll"),
    v4("GET", "/api/v4/orchestrations/tasks", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_list_run_tasks_15_get")
        .describe(&["orchestrations"], "List durable run instances")
        .handler(ORCHESTRATIONS_EXT_WITH_CONTROL_START, "register_orchestration_task_routes.<locals>.list_run_tasks"),
    v4("POST", "/api/v4/orchestrations/tasks", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_create_run_task_13_post")
        .describe(&["orchestrations"], "Create a durable orchestration run instance (Task Mode)")
        .handler(ORCHESTRATIONS_EXT_WITH_CONTROL_START, "register_orchestration_task_routes.<locals>.create_run_task"),
    v4("DELETE", "/api/v4/orchestrations/tasks/<run_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_delete_run_task_21_delete")
        .openapi_path("/api/v4/orchestrations/tasks/{run_id}")
        .describe(&["orchestrations"], "Delete a durable run instance and its events")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_mutation_routes.<locals>.delete_run_task"),
    v4("GET", "/api/v4/orchestrations/tasks/<run_id>", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_get_run_task_16_get")
        .openapi_path("/api/v4/orchestrations/tasks/{run_id}")
        .describe(&["orchestrations"], "Fetch one durable run instance (header + definition)")
        .handler(ORCHESTRATIONS_EXT_WITH_CONTROL_START, "register_orchestration_task_routes.<locals>.get_run_task"),
    v4("POST", "/api/v4/orchestrations/tasks/<run_id>/abort", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_abort_run_task_20_post")
        .openapi_path("/api/v4/orchestrations/tasks/{run_id}/abort")
        .describe(&["orchestrations"], "Abort a running durable run instance")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_mutation_routes.<locals>.abort_run_task"),
    v4("GET", "/api/v4/orchestrations/tasks/<run_id>/events", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_get_run_task_events_17_get")
        .openapi_path("/api/v4/orchestrations/tasks/{run_id}/events")
        .describe(&["orchestrations"], "Durable cursor replay of a run's events")
        .handler(ORCHESTRATIONS_EXT_WITH_CONTROL_START, "register_orchestration_task_routes.<locals>.get_run_task_events"),
    v4("POST", "/api/v4/orchestrations/tasks/<run_id>/resume", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_resume_run_task_14_post")
        .openapi_path("/api/v4/orchestrations/tasks/{run_id}/resume")
        .describe(&["orchestrations"], "Resume a server-interrupted Flow or conversation Goal")
        .handler(ORCHESTRATIONS_EXT_WITH_CONTROL_START, "register_orchestration_task_routes.<locals>.resume_run_task"),
    v4("POST", "/api/v4/orchestrations/validate", Require(&["tasks"]))
        .operation("api_v1_orchestrations_v4_validate_orchestration_5_post")
        .describe(&["orchestrations"], "Validate a definition without saving")
        .handler(ORCHESTRATIONS_EXT, "register_orchestration_authoring_routes.<locals>.validate_orchestration"),
    v4("GET", "/api/v4/owner-memory", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_search_owner_memory_v1_9_get")
        .describe(&["memory"], "Search what Tofu knows about the owner")
        .handler(MEMORY, "search_owner_memory_v1"),
    v4("GET", "/api/v4/owner-memory/<item_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_explain_owner_memory_v1_10_get")
        .openapi_path("/api/v4/owner-memory/{item_id}")
        .describe(&["memory"], "Why Tofu believes one owner-memory item")
        .handler(MEMORY, "explain_owner_memory_v1"),
    v4("GET", "/api/v4/paper-folders", Require(&["agents:paper"]))
        .operation("api_v1_paper_folders_v4_list_paper_folders_0_get")
        .describe(&["paper"], "List paper-library folders")
        .handler(PAPER_FOLDERS_LIBRARY, "list_paper_folders"),
    v4("POST", "/api/v4/paper-folders", Require(&["agents:paper"]))
        .operation("api_v1_paper_folders_v4_create_paper_folder_1_post")
        .describe(&["paper"], "Create a paper folder")
        .handler(PAPER_FOLDERS_LIBRARY, "create_paper_folder"),
    v4("DELETE", "/api/v4/paper-folders/<folder_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_folders_v4_delete_paper_folder_3_delete")
        .openapi_path("/api/v4/paper-folders/{folder_id}")
        .describe(&["paper"], "Delete a paper folder")
        .handler(PAPER_FOLDERS_LIBRARY, "delete_paper_folder"),
    v4("PUT", "/api/v4/paper-folders/<folder_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_folders_v4_update_paper_folder_2_put")
        .openapi_path("/api/v4/paper-folders/{folder_id}")
        .describe(&["paper"], "Update a paper folder")
        .handler(PAPER_FOLDERS_LIBRARY, "update_paper_folder"),
    v4("POST", "/api/v4/paper-folders/reorder", Require(&["agents:paper"]))
        .operation("api_v1_paper_folders_v4_reorder_paper_folders_4_post")
        .describe(&["paper"], "Reorder paper folders")
        .handler(PAPER_FOLDERS_LIBRARY, "reorder_paper_folders"),
    v4("DELETE", "/api/v4/pdf/vlm-parse/<task_id>", Require(&["tasks"]))
        .operation("api_v1_uploads_v4_pdf_vlm_cancel_3_delete")
        .openapi_path("/api/v4/pdf/vlm-parse/{task_id}")
        .describe(&["v4"], "api_v1_uploads_v4.pdf_vlm_cancel_3")
        .undocumented()
        .handler(UPLOADS, "pdf_vlm_cancel"),
    v4("GET", "/api/v4/pdf/vlm-parse/<task_id>", Require(&["tasks"]))
        .operation("api_v1_uploads_v4_pdf_vlm_status_2_get")
        .openapi_path("/api/v4/pdf/vlm-parse/{task_id}")
        .describe(&["v4"], "api_v1_uploads_v4.pdf_vlm_status_2")
        .undocumented()
        .handler(UPLOADS, "pdf_vlm_status"),
    v4("GET", "/api/v4/pdf/vlm-tasks", Require(&["tasks"]))
        .operation("api_v1_uploads_v4_pdf_vlm_find_tasks_4_get")
        .describe(&["v4"], "api_v1_uploads_v4.pdf_vlm_find_tasks_4")
        .undocumented()
        .handler(UPLOADS, "pdf_vlm_find_tasks"),
    v4("GET", "/api/v4/private-hosts", Require(&["admin"]))
        .operation("api_v1_private_hosts_v4_list_private_hosts_0_get")
        .describe(&["capabilities"], "List internal-host allowlist entries")
        .handler(DEVICES_FABRIC, "list_private_hosts"),
    v4("POST", "/api/v4/private-hosts", Require(&["admin"]))
        .operation("api_v1_private_hosts_v4_upsert_private_host_1_post")
        .describe(&["capabilities"], "Create or update an internal-host allowlist entry")
        .handler(DEVICES_FABRIC, "upsert_private_host"),
    v4("DELETE", "/api/v4/private-hosts/<host>", Require(&["admin"]))
        .operation("api_v1_private_hosts_v4_delete_private_host_3_delete")
        .openapi_path("/api/v4/private-hosts/{host}")
        .describe(&["capabilities"], "Remove an internal-host allowlist entry")
        .handler(DEVICES_FABRIC, "delete_private_host"),
    v4("POST", "/api/v4/private-hosts/<host>/toggle", Require(&["admin"]))
        .operation("api_v1_private_hosts_v4_toggle_private_host_2_post")
        .openapi_path("/api/v4/private-hosts/{host}/toggle")
        .describe(&["capabilities"], "Enable/disable an internal-host allowlist entry")
        .handler(DEVICES_FABRIC, "toggle_private_host"),
    v4("GET", "/api/v4/profile", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_get_user_profile_v1_17_get")
        .describe(&["memory"], "Get the legacy profile projection")
        .handler(MEMORY, "get_user_profile_v1"),
    v4("PUT", "/api/v4/profile", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_put_user_profile_v1_18_put")
        .describe(&["memory"], "Edit My Context through the legacy profile shape")
        .handler(MEMORY, "put_user_profile_v1"),
    v4("POST", "/api/v4/profile/pending/<pending_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_resolve_profile_pending_v1_19_post")
        .openapi_path("/api/v4/profile/pending/{pending_id}")
        .describe(&["memory"], "Confirm or dismiss a staged preference proposal")
        .handler(MEMORY, "resolve_profile_pending_v1"),
    v4("POST", "/api/v4/proof/verify", Require(&["tasks"]))
        .operation("api_v1_proof_v4_proof_verify_1_post")
        .describe(&["proof"], "Proof bundle: verify a submitted bundle")
        .handler(PROOF, "proof_verify"),
    v4("GET", "/api/v4/scheduler/proactive/status", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_proactive_status_4_get")
        .describe(&["scheduler"], "Proactive-agent summary status")
        .handler(SCHEDULER, "proactive_status"),
    v4("GET", "/api/v4/scheduler/tasks", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_list_tasks_0_get")
        .describe(&["scheduler"], "List scheduled tasks")
        .handler(SCHEDULER, "list_tasks"),
    v4("DELETE", "/api/v4/scheduler/tasks/<task_id>", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_delete_task_7_delete")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}")
        .describe(&["scheduler"], "Delete a scheduled task")
        .handler(SCHEDULER, "delete_task"),
    v4("GET", "/api/v4/scheduler/tasks/<task_id>", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_get_task_1_get")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}")
        .describe(&["scheduler"], "Get a scheduled task")
        .handler(SCHEDULER, "get_task"),
    v4("GET", "/api/v4/scheduler/tasks/<task_id>/history", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_task_history_2_get")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}/history")
        .describe(&["scheduler"], "Task execution history")
        .handler(SCHEDULER, "task_history"),
    v4("POST", "/api/v4/scheduler/tasks/<task_id>/pause", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_pause_task_5_post")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}/pause")
        .describe(&["scheduler"], "Pause (disable) a scheduled task")
        .handler(SCHEDULER, "pause_task"),
    v4("GET", "/api/v4/scheduler/tasks/<task_id>/poll-log", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_proactive_poll_log_3_get")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}/poll-log")
        .describe(&["scheduler"], "Proactive-agent poll-decision log")
        .handler(SCHEDULER, "proactive_poll_log"),
    v4("POST", "/api/v4/scheduler/tasks/<task_id>/resume", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_resume_task_6_post")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}/resume")
        .describe(&["scheduler"], "Resume (enable) a scheduled task")
        .handler(SCHEDULER, "resume_task"),
    v4("POST", "/api/v4/scheduler/tasks/<task_id>/trigger", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_trigger_proactive_task_8_post")
        .openapi_path("/api/v4/scheduler/tasks/{task_id}/trigger")
        .describe(&["scheduler"], "Manually trigger a proactive agent task")
        .handler(SCHEDULER, "trigger_proactive_task"),
    v4("GET", "/api/v4/site-packs", Require(&["capabilities"]))
        .operation("api_v1_site_packs_v4_list_site_packs_0_get")
        .describe(&["capabilities"], "List registered site packs")
        .handler(SITE_PACKS, "list_site_packs"),
    v4("POST", "/api/v4/site-packs", Require(&["admin"]))
        .operation("api_v1_site_packs_v4_install_site_pack_1_post")
        .describe(&["capabilities"], "Install a user-tier site pack")
        .handler(SITE_PACKS, "install_site_pack"),
    v4("DELETE", "/api/v4/site-packs/<pack_id>", Require(&["admin"]))
        .operation("api_v1_site_packs_v4_delete_site_pack_2_delete")
        .openapi_path("/api/v4/site-packs/{pack_id}")
        .describe(&["capabilities"], "Remove a user-tier site pack")
        .handler(SITE_PACKS, "delete_site_pack"),
    v4("POST", "/api/v4/swarm/abort/<task_id>", Require(&["agents:swarm"]))
        .operation("api_v1_swarm_v4_swarm_abort_1_post")
        .openapi_path("/api/v4/swarm/abort/{task_id}")
        .describe(&["agents"], "Abort all sub-agents in a swarm")
        .handler(SWARM, "swarm_abort"),
    v4("GET", "/api/v4/swarm/config", Require(&["agents:swarm"]))
        .operation("api_v1_swarm_v4_swarm_config_3_get")
        .describe(&["agents"], "Swarm role registry")
        .handler(SWARM, "swarm_config"),
    v4("POST", "/api/v4/swarm/runs/<swarm_id>/agents/<agent_id>/stop", Require(&["agents:swarm"]))
        .operation("api_v1_swarm_v4_swarm_agent_stop_2_post")
        .openapi_path("/api/v4/swarm/runs/{swarm_id}/agents/{agent_id}/stop")
        .describe(&["agents"], "Stop one running sub-agent of a live swarm run")
        .handler(SWARM, "swarm_agent_stop"),
    v4("GET", "/api/v4/swarm/status/<task_id>", Require(&["agents:swarm"]))
        .operation("api_v1_swarm_v4_swarm_status_0_get")
        .openapi_path("/api/v4/swarm/status/{task_id}")
        .describe(&["agents"], "Get swarm status for a task (UI shape)")
        .handler(SWARM, "swarm_status"),
    v4("GET", "/api/v4/system-prompt/blocks", Require(&["capabilities"]))
        .operation("api_v1_capabilities_v4_system_prompt_blocks_3_get")
        .describe(&["capabilities"], "Built-in system prompt, split into toggleable blocks")
        .handler(CAPABILITIES, "system_prompt_blocks"),
    v4("GET", "/api/v4/system-prompt/default", Require(&["capabilities"]))
        .operation("api_v1_capabilities_v4_system_prompt_default_2_get")
        .describe(&["capabilities"], "Default (built-in) system prompt")
        .handler(CAPABILITIES, "system_prompt_default"),
    v4("GET", "/api/v4/tasks", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_list_tasks_1_get")
        .describe(&["tasks"], "List tasks")
        .handler(TASKS, "list_tasks"),
    v4("DELETE", "/api/v4/tasks/<task_id>", Require(&["admin"]))
        .operation("api_v1_tasks_v4_task_delete_13_delete")
        .openapi_path("/api/v4/tasks/{task_id}")
        .describe(&["tasks"], "Drop a task from the registry (admin)")
        .handler(TASKS, "task_delete"),
    v4("GET", "/api/v4/tasks/<task_id>", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_get_task_2_get")
        .openapi_path("/api/v4/tasks/{task_id}")
        .describe(&["tasks"], "Get task state")
        .handler(TASKS, "get_task"),
    v4("POST", "/api/v4/tasks/<task_id>/abort", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_abort_11_post")
        .openapi_path("/api/v4/tasks/{task_id}/abort")
        .describe(&["tasks"], "Abort a task")
        .handler(TASKS, "task_abort"),
    v4("GET", "/api/v4/tasks/<task_id>/events", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_events_3_get")
        .openapi_path("/api/v4/tasks/{task_id}/events")
        .describe(&["tasks"], "Cursor-based event replay (long-poll)")
        .handler(TASKS, "task_events"),
    v4("GET", "/api/v4/tasks/<task_id>/proof", Require(&["tasks"]))
        .operation("api_v1_proof_v4_task_proof_export_0_get")
        .openapi_path("/api/v4/tasks/{task_id}/proof")
        .describe(&["tasks", "proof"], "Proof bundle: export verifiable deliverable evidence")
        .handler(PROOF, "task_proof_export"),
    v4("GET", "/api/v4/tasks/<task_id>/raw-archives/<archive_id>/<part>", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_raw_archive_chunk_9_get")
        .openapi_path("/api/v4/tasks/{task_id}/raw-archives/{archive_id}/{part}")
        .describe(&["tasks"], "Request Inspector: bounded raw provider archive chunk")
        .handler(TASKS, "task_raw_archive_chunk"),
    v4("GET", "/api/v4/tasks/<task_id>/requests", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_requests_6_get")
        .openapi_path("/api/v4/tasks/{task_id}/requests")
        .describe(&["tasks"], "Request Inspector: metadata-only request rows")
        .handler(TASKS, "task_requests"),
    v4("GET", "/api/v4/tasks/<task_id>/requests/<round_num>", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_request_payload_8_get")
        .openapi_path("/api/v4/tasks/{task_id}/requests/{round_num}")
        .describe(&["tasks"], "Request Inspector: full payload for one round")
        .handler(TASKS, "task_request_payload"),
    v4("GET", "/api/v4/tasks/<task_id>/stream", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_stream_10_get")
        .openapi_path("/api/v4/tasks/{task_id}/stream")
        .describe(&["tasks"], "Server-Sent Events stream of task events")
        .handler(TASKS, "task_stream"),
    v4("POST", "/api/v4/tasks/<task_id>/tool_result", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_tool_result_12_post")
        .openapi_path("/api/v4/tasks/{task_id}/tool_result")
        .describe(&["tasks"], "Return a client-executed custom tool result")
        .handler(TASKS, "task_tool_result"),
    v4("GET", "/api/v4/tasks/<task_id>/trace", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_task_trace_7_get")
        .openapi_path("/api/v4/tasks/{task_id}/trace")
        .describe(&["tasks"], "Turn Trace: per-task timing span fold")
        .handler(TASKS, "task_trace"),
    v4("GET", "/api/v4/tasks/by-conv/<conv_id>", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_tasks_by_conv_4_get")
        .openapi_path("/api/v4/tasks/by-conv/{conv_id}")
        .describe(&["tasks"], "Request Inspector: task rows for a conversation")
        .handler(TASKS, "tasks_by_conv"),
    v4("GET", "/api/v4/tasks/conv-wire/<conv_id>", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_tasks_conv_wire_5_get")
        .openapi_path("/api/v4/tasks/conv-wire/{conv_id}")
        .describe(&["tasks"], "Request Inspector: flat wire feed for a conversation")
        .handler(TASKS, "tasks_conv_wire"),
    v4("POST", "/api/v4/tasks/start", Require(&["tasks"]))
        .operation("api_v1_tasks_v4_start_task_0_post")
        .describe(&["tasks"], "Start a registered production job")
        .handler(TASKS, "start_task"),
    v4("POST", "/api/v4/text/detect-language", Require(&["chat"]))
        .operation("api_v1_logs_v4_detect_text_language_3_post")
        .describe(&["logs"], "Detect predominant language of a text blob")
        .handler(LOGS, "detect_text_language"),
    v4("POST", "/api/v4/timer/<timer_id>/cancel", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_timer_cancel_11_post")
        .openapi_path("/api/v4/timer/{timer_id}/cancel")
        .describe(&["scheduler"], "Cancel an active timer")
        .handler(SCHEDULER, "timer_cancel"),
    v4("POST", "/api/v4/timer/<timer_id>/check", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_timer_check_13_post")
        .openapi_path("/api/v4/timer/{timer_id}/check")
        .describe(&["scheduler"], "Check a timer now; deliver its continuation only when ready")
        .handler(SCHEDULER, "timer_check"),
    v4("GET", "/api/v4/timer/<timer_id>/status", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_timer_status_10_get")
        .openapi_path("/api/v4/timer/{timer_id}/status")
        .describe(&["scheduler"], "Timer details + recent poll log")
        .handler(SCHEDULER, "timer_status"),
    v4("POST", "/api/v4/timer/<timer_id>/trigger", Require(&["admin"]))
        .operation("api_v1_scheduler_v4_timer_trigger_12_post")
        .openapi_path("/api/v4/timer/{timer_id}/trigger")
        .describe(&["scheduler"], "Force-trigger a timer (skip polling, execute now)")
        .handler(SCHEDULER, "timer_trigger"),
    v4("GET", "/api/v4/timer/list", Require(&["tasks"]))
        .operation("api_v1_scheduler_v4_timer_list_9_get")
        .describe(&["scheduler"], "List timer watchers")
        .handler(SCHEDULER, "timer_list"),
    v4("GET", "/api/v4/tools", Require(&["capabilities"]))
        .operation("api_v1_tools_v4_list_tools_v1_0_get")
        .describe(&["tools"], "Live tool-registry inventory")
        .handler(AGENTS_WITH_MCP, "list_tools_v1"),
    v4("GET", "/api/v4/trading/cash", Require(&["tasks"]))
        .operation("getTradingCash")
        .describe(&["trading"], "Read available trading cash")
        .handler(TRADING_CASH, "handle"),
    v4("POST", "/api/v4/trading/cash", Require(&["tasks"]))
        .operation("setTradingCash")
        .describe(&["trading"], "Set available trading cash")
        .handler(TRADING_CASH, "handle"),
    v4("GET", "/api/v4/trading/holdings", Require(&["tasks"]))
        .operation("getTradingHoldings")
        .describe(&["trading"], "Read retained trading holdings and cash")
        .handler(TRADING_HOLDINGS, "handle"),
    v4("POST", "/api/v4/trading/holdings", Require(&["tasks"]))
        .operation("addTradingHolding")
        .describe(&["trading"], "Add an owned holding to the trading book")
        .handler(TRADING_HOLDINGS_WRITE, "handle"),
    v4("DELETE", "/api/v4/trading/holdings/<holding_id>", Require(&["tasks"]))
        .operation("removeTradingHolding")
        .openapi_path("/api/v4/trading/holdings/{holding_id}")
        .describe(&["trading"], "Remove an owned book position")
        .handler(TRADING_HOLDINGS_WRITE, "handle"),
    v4("PUT", "/api/v4/trading/holdings/<holding_id>", Require(&["tasks"]))
        .operation("editTradingHolding")
        .openapi_path("/api/v4/trading/holdings/{holding_id}")
        .describe(&["trading"], "Edit an owned book position")
        .handler(TRADING_HOLDINGS_WRITE, "handle"),
    v4("DELETE", "/api/v4/trading/holdings/all", Require(&["tasks"]))
        .operation("clearTradingHoldings")
        .describe(&["trading"], "Clear the selected portfolio holdings")
        .handler(TRADING_HOLDINGS_CLEAR, "handle"),
    v4("GET", "/api/v4/trading/reconcile/plan", Require(&["tasks"]))
        .operation("getTradingReconcilePlan")
        .describe(&["trading"], "Derive real-time Target Portfolio vs Actual Holdings reconciliation plan with explained skip gates")
        .handler(TRADING_RECONCILE, "handle"),
    v4("GET", "/api/v4/trading/reconcile/target", Require(&["tasks"]))
        .operation("listTradingReconcileTargets")
        .describe(&["trading"], "List owner-scoped target portfolio allocations and implied cash weight")
        .handler(TRADING_RECONCILE, "handle"),
    v4("POST", "/api/v4/trading/reconcile/target", Require(&["tasks"]))
        .operation("upsertTradingReconcileTarget")
        .describe(&["trading"], "Create or update a target portfolio allocation proposal or approved weight")
        .handler(TRADING_RECONCILE, "handle"),
    v4("POST", "/api/v4/trading/reconcile/target/<symbol>/approve", Require(&["tasks"]))
        .operation("approveTradingReconcileTarget")
        .openapi_path("/api/v4/trading/reconcile/target/{symbol}/approve")
        .describe(&["trading"], "Approve a proposed target portfolio weight so it drives daily reconciliation")
        .handler(TRADING_RECONCILE, "handle"),
    v4("DELETE", "/api/v4/trading/reconcile/target/<symbol>", Require(&["tasks"]))
        .operation("deleteTradingReconcileTarget")
        .openapi_path("/api/v4/trading/reconcile/target/{symbol}")
        .describe(&["trading"], "Delete a target portfolio allocation")
        .handler(TRADING_RECONCILE, "handle"),
    v4("POST", "/api/v4/trading/reconcile/action/<plan_date>/<symbol>/status", Require(&["tasks"]))
        .operation("recordTradingReconcileActionStatus")
        .openapi_path("/api/v4/trading/reconcile/action/{plan_date}/{symbol}/status")
        .describe(&["trading"], "Record real adoption status (done/skipped/expired) with executed fill price, shares, and slippage")
        .handler(TRADING_RECONCILE, "handle"),
    v4("GET", "/api/v4/trading/reconcile/adoption", Require(&["tasks"]))
        .operation("getTradingReconcileAdoption")
        .describe(&["trading"], "Read persisted recommendation follow-through rate, mean execution slippage (bps), and recent adoption history")
        .handler(TRADING_RECONCILE, "handle"),
    v4("GET", "/api/v4/trading/market/history", Require(&["tasks"]))
        .operation("getTradingProviderMarketHistory")
        .describe(&["trading"], "Read historical daily prices from the market provider")
        .handler(TRADING_PROVIDER_HISTORY, "handle"),
    v4("GET", "/api/v4/trading/nav_history", Require(&["tasks"]))
        .operation("getTradingNavHistory")
        .describe(&["trading"], "Read archived trading market history")
        .handler(TRADING_NAV_HISTORY, "handle"),
    v4("GET", "/api/v4/trading/replay-jobs", Require(&["tasks"]))
        .operation("listTradingReplayJobs")
        .describe(&["trading"], "List active historical replay jobs")
        .handler(TRADING_REPLAY_JOBS, "handle"),
    v4("GET", "/api/v4/trading/replay-jobs/<run_id>", Require(&["tasks"]))
        .operation("getTradingReplayJob")
        .openapi_path("/api/v4/trading/replay-jobs/{run_id}")
        .describe(&["trading"], "Read the status of an owned replay job")
        .handler(TRADING_REPLAY_JOBS, "handle"),
    v4("POST", "/api/v4/trading/replay-jobs/<run_id>/cancel", Require(&["tasks"]))
        .operation("cancelTradingReplayJob")
        .openapi_path("/api/v4/trading/replay-jobs/{run_id}/cancel")
        .describe(&["trading"], "Request cancellation of an owned replay job")
        .handler(TRADING_REPLAY_JOBS, "handle"),
    v4("POST", "/api/v4/trading/replays", Require(&["tasks"]))
        .operation("submitTradingReplay")
        .describe(&["trading"], "Submit a scripted historical replay")
        .handler(TRADING_REPLAY_JOBS, "handle"),
    v4("GET", "/api/v4/trading/replays/<run_id>", Require(&["tasks"]))
        .operation("getTradingReplay")
        .openapi_path("/api/v4/trading/replays/{run_id}")
        .describe(&["trading"], "Read historical trading replay status")
        .handler(TRADING_REPLAYS, "handle"),
    v4("GET", "/api/v4/trading/replays/<run_id>/benchmark", Require(&["tasks"]))
        .operation("getTradingReplayBenchmark")
        .openapi_path("/api/v4/trading/replays/{run_id}/benchmark")
        .describe(&["trading"], "Compare terminal historical replay with a retained index")
        .handler(TRADING_REPLAYS, "handle"),
    v4("GET", "/api/v4/trading/replays/<run_id>/days/<date>", Require(&["tasks"]))
        .operation("getTradingReplayDay")
        .openapi_path("/api/v4/trading/replays/{run_id}/days/{date}")
        .describe(&["trading"], "Read an accepted historical trading day")
        .handler(TRADING_REPLAYS, "handle"),
    v4("GET", "/api/v4/trading/replays/<run_id>/performance", Require(&["tasks"]))
        .operation("getTradingReplayPerformance")
        .openapi_path("/api/v4/trading/replays/{run_id}/performance")
        .describe(&["trading"], "Read terminal historical replay performance")
        .handler(TRADING_REPLAYS, "handle"),
    v4("GET", "/api/v4/trading/search", Require(&["tasks"]))
        .operation("searchTradingAssets")
        .describe(&["trading"], "Search listed securities and open-end funds")
        .handler(TRADING_ASSET_SEARCH, "handle"),
    v4("GET", "/api/v4/trading/sim/coverage", Require(&["tasks"]))
        .operation("getTradingSimCoverage")
        .describe(&["trading"], "Read retained simulation data coverage")
        .handler(TRADING_MARKET_COVERAGE, "handle"),
    v4("POST", "/api/v4/trading/sim/fetch-data", Require(&["tasks"]))
        .operation("acquireTradingPriceSnapshot")
        .describe(&["trading"], "Acquire a reusable snapshot of listed trading prices")
        .handler(TRADING_PRICE_SNAPSHOTS, "handle"),
    v4("GET", "/api/v4/trading/sim/fetch-progress/<snapshot_id>", Require(&["tasks"]))
        .operation("getTradingPriceSnapshotProgress")
        .openapi_path("/api/v4/trading/sim/fetch-progress/{snapshot_id}")
        .describe(&["trading"], "Read progress for a trading price snapshot")
        .handler(TRADING_PRICE_SNAPSHOTS, "handle"),
    v4("GET", "/api/v4/trading/sim/journal/<session_id>", Require(&["tasks"]))
        .operation("listTradingSimJournal")
        .openapi_path("/api/v4/trading/sim/journal/{session_id}")
        .describe(&["trading"], "Read the retained trading simulation journal")
        .handler(TRADING_SIM_ARCHIVE, "handle"),
    v4("GET", "/api/v4/trading/sim/search", Require(&["tasks"]))
        .operation("searchTradingSimulationAssets")
        .describe(&["trading"], "Search listed securities and open-end funds")
        .handler(TRADING_ASSET_SEARCH, "handle"),
    v4("GET", "/api/v4/trading/sim/session/<session_id>", Require(&["tasks"]))
        .operation("getTradingSimSession")
        .openapi_path("/api/v4/trading/sim/session/{session_id}")
        .describe(&["trading"], "Read a retained trading simulation")
        .handler(TRADING_SIM_ARCHIVE, "handle"),
    v4("GET", "/api/v4/trading/sim/sessions", Require(&["tasks"]))
        .operation("listTradingSimSessions")
        .describe(&["trading"], "List retained trading simulations")
        .handler(TRADING_SIM_ARCHIVE, "handle"),
    v4("GET", "/api/v4/trading/sim/strategies", Require(&["tasks"]))
        .operation("getTradingSimStrategies")
        .describe(&["trading"], "Read retained trading strategies and performance")
        .handler(TRADING_STRATEGY_ARCHIVE, "handle"),
    v4("GET", "/api/v4/trading/transactions", Require(&["tasks"]))
        .operation("getTradingTransactions")
        .describe(&["trading"], "Read retained portfolio transactions")
        .handler(TRADING_TRANSACTIONS, "handle"),
    v4("GET", "/api/v4/usage", Require(&["usage"]))
        .operation("api_v1_usage_v4_get_usage_0_get")
        .describe(&["usage"], "Per-key usage analytics")
        .handler(USAGE, "get_usage"),
    v4("GET", "/api/v4/usage/summary", Require(&["admin"]))
        .operation("api_v1_usage_v4_get_summary_1_get")
        .describe(&["usage"], "Aggregate usage summary across all keys (admin)")
        .handler(USAGE, "get_summary"),
    v4("GET", "/api/v4/videos/<video_id>", Require(&["conversations"]))
        .operation("api_v1_videos_v4_video_status_1_get")
        .openapi_path("/api/v4/videos/{video_id}")
        .describe(&["v4"], "api_v1_videos_v4.video_status_1")
        .undocumented()
        .handler(VIDEO_UPLOAD, "video_status"),
    v4("POST", "/api/v4/videos/upload", Require(&["conversations"]))
        .operation("api_v1_videos_v4_upload_video_0_post")
        .describe(&["v4"], "api_v1_videos_v4.upload_video_0")
        .undocumented()
        .handler(VIDEO_UPLOAD, "upload_video"),
    v4("GET", "/api/v4/webhooks", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_list_subs_0_get")
        .describe(&["webhooks"], "List webhook subscriptions")
        .handler(WEBHOOKS, "list_subs"),
    v4("POST", "/api/v4/webhooks", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_create_sub_1_post")
        .describe(&["webhooks"], "Subscribe a URL to event delivery")
        .handler(WEBHOOKS, "create_sub"),
    v4("DELETE", "/api/v4/webhooks/<sub_id>", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_delete_sub_2_delete")
        .openapi_path("/api/v4/webhooks/{sub_id}")
        .describe(&["webhooks"], "Delete a webhook subscription")
        .handler(WEBHOOKS, "delete_sub"),
    v4("PATCH", "/api/v4/webhooks/<sub_id>", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_update_sub_3_patch")
        .openapi_path("/api/v4/webhooks/{sub_id}")
        .describe(&["webhooks"], "Update a webhook subscription")
        .handler(WEBHOOKS, "update_sub"),
    v4("POST", "/api/v4/webhooks/<sub_id>/test", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_test_sub_4_post")
        .openapi_path("/api/v4/webhooks/{sub_id}/test")
        .describe(&["webhooks"], "Deliver a signed test event to a webhook subscription")
        .handler(WEBHOOKS, "test_sub"),
    v4("GET", "/api/v4/webhooks/<sub_id>/deliveries", Require(&["webhooks"]))
        .operation("api_v1_webhooks_v4_list_deliveries_5_get")
        .openapi_path("/api/v4/webhooks/{sub_id}/deliveries")
        .describe(&["webhooks"], "List recorded webhook delivery attempts")
        .handler(WEBHOOKS, "list_deliveries"),
    v4("GET", "/api/videos/<filename>", Require(&["conversations"]))
        .operation("api_v1_videos_v4_serve_video_2_get")
        .openapi_path("/api/videos/{filename}")
        .describe(&["legacy"], "api_v1_videos_v4.serve_video_2")
        .raw_success()
        .handler(VIDEO_UPLOAD, "serve_video"),
];
