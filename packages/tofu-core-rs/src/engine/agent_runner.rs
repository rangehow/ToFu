//! Single authoritative `AgentRunner` and unified Turn assembly helpers.
//!
//! Eliminates the split assembly roots between:
//! 1. Resident worker (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`)
//! 2. In-process server host (`packages/tofu-server/src/execution_host/storage.rs`)
//! 3. Standalone headless CLI (`tofu run` / `tofu chat`) & `/api/v4/agent/run`
//!
//! All three paths share one Layer-1 KV-cache-immutable system prompt builder
//! (with per-compaction-epoch snapshot freeze), one Layer-4 ephemeral
//! `<system_turn_context>` builder, one `ToolProfile` + `tool_lifecycle`
//! surface resolver, one session-scoped `read_before_edit` policy, and one
//! `AgentRunner` over `ProviderPort` / `ToolPort` / `DurableStore` / `EventSink`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::context::{ArtifactOffloadPort, ContextBudgetConfig, ScratchArtifactOffloader};
use super::jsonl_session::{export_atif_trajectory_with_options, AtifExportOptions};
use super::memory_index::{
    build_stable_turn1_context, build_static_layer1_context,
    build_turn_tail_injection_with_memories, PASSIVE_BACKGROUND_NOTICE,
};
use super::memory_store::MemoryStore;
use super::ports::{ApprovalGatePort, EventSink, NullEventSink};
use super::provider_wire::{
    HttpStreamingTransport, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use super::redaction::ExactValueRedactor;
use super::serve::resource_context;
use super::session::{
    consolidate_system_messages, run_with_runtime, Ports, RuntimeOptions, SessionConfig,
    SessionOutcome,
};
use super::tools::fs_ops::ReadFileTracker;
use super::tools::surface::{
    advertise_role_tools_with_profile, compose_coordination_turn_note, compose_system_prompt,
    deferred_deliverable_tool_specs_for, deferred_rich_response_tool_specs,
    deferred_role_tool_specs, has_multi_node_resources_in_config,
    reconcile_turn_tool_surface_with_deferred, should_enable_deliverables,
    LifecycleSurfaceProjection, SurfaceProfile, ToolProfile, ToolSurfaceOptions,
};
use super::tools::{ProductionToolPort, SessionRole};
use super::types::{Message, Role};
use crate::wire::Protocol;

/// Durable storage namespace holding the session-start frozen Layer-1 system
/// prompt prefix keyed by `u{owner}:{conversation_id}:ep{compaction_epoch}` so
/// Turn 2..N stay byte-identical even when `.tofu/memory/INDEX.md` or paired
/// devices mutate mid-session.
pub const LAYER1_PREFIX_SNAPSHOT_NAMESPACE: &str = "session_layer1_prefix_v1";

/// Unified default `max_tokens` ceiling shared by `AgentRunner` (`tofu run`),
/// `/api/v4/agent/run`, and headless `/api/v4/conversations` turns.
pub use tofu_contracts::conversation_supervision::DEFAULT_HEADLESS_MAX_TOKENS;

/// Default per-round `max_tokens` ceiling when omitted from a Turn's config.
///
/// Headless turns (`presentationSurface == "headless"`) and lean coding
/// profiles (`minimal` / `coding`) default to [`DEFAULT_HEADLESS_MAX_TOKENS`]
/// (`16_384`), while legacy/full interactive turns without an explicit ceiling
/// retain `4096` so compact-context fixtures stay admitted.
pub fn default_turn_max_tokens(config: &Map<String, Value>) -> u64 {
    let is_headless = config
        .get("presentationSurface")
        .or_else(|| config.get("presentation_surface"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("headless"));
    if is_headless || ToolProfile::from_config(config).is_lean_coding() {
        DEFAULT_HEADLESS_MAX_TOKENS
    } else {
        4096
    }
}

/// Canonical reasoning effort levels accepted by `tofu run --reasoning-effort`,
/// `tofu chat --reasoning-effort`, and headless `/api/v4/agent/run` (aligned
/// with `pi --thinking` and Harbor `reasoning_effort`).
pub const VALID_REASONING_EFFORTS: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// Validate and normalize a `--reasoning-effort` CLI / API value.
pub fn parse_reasoning_effort(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some("off"),
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

/// Build the `(provider_reasoning_arg, target_inference_profile)` pair used by
/// standalone/direct-URL `AgentRunner` and `bootstrap_turn` routes so explicit
/// `--reasoning-effort` compiles cleanly through `crate::reasoning::compile`
/// and `crate::wire` across OpenAI Chat, OpenAI Responses, Anthropic Messages,
/// and Gemini without guessing per-model defaults.
pub fn build_standalone_reasoning_payload(effort: &str) -> (Value, Value) {
    let normalized = effort.trim().to_ascii_lowercase();
    let wire_effort = match normalized.as_str() {
        "off" => "none",
        other => other,
    };
    let reasoning_arg = json!({
        "effort": wire_effort,
    });
    let inference_profile = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "reasoning_effort",
            "can_disable": true,
            "disabled_effort": "none",
            "supported_efforts": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        }
    });
    (reasoning_arg, inference_profile)
}

/// Single authority rule for whether `read_before_edit` is enforced on a Turn
/// (shared across `execute_job.rs`, `execution_host/storage.rs`, and `AgentRunner`).
pub fn should_enforce_read_before_edit(role: SessionRole, has_project_workspace: bool) -> bool {
    has_project_workspace && matches!(role, SessionRole::Unspecified | SessionRole::TaskWorkerL2)
}

/// Inputs for assembling the frozen, byte-immutable Layer-1 `Role::System`
/// prefix for a Turn.
pub struct Layer1AssemblyInput<'a> {
    pub storage_client: Option<&'a StorageV2Client>,
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub compaction_epoch: i64,
    pub attempt_id: &'a str,
    pub role: SessionRole,
    pub profile: ToolProfile,
    pub config: &'a Map<String, Value>,
    pub data_root: Option<&'a Path>,
    pub workspace: Option<&'a Path>,
    pub include_resource_context: bool,
    pub colab_execution_available: bool,
    pub resource_charter: Option<&'a tofu_resource_fabric::supply::ResourceCharter>,
    pub preloaded_routing_authority: Option<&'a Value>,
    pub precomputed_stable_ctx: Option<String>,
    pub precomputed_resource_ctx: Option<String>,
}

/// Assemble the single canonical, KV-cache-immutable Layer-1 `Role::System`
/// prompt string for a Turn.
///
/// When a durable storage authority and non-empty `conversation_id` are bound,
/// Turn 1's assembled static context snapshot (`AGENTS.md`, `.tofu/memory/{RULES,INDEX}.md`,
/// `skills_index`, `[Available User Resources]`) is frozen once in
/// `session_layer1_prefix_v1` per `(owner, conversation_id, compaction_epoch)`
/// and reused verbatim on Turn 2..N so mid-session mutations to `INDEX.md` or
/// paired devices NEVER break upstream KV caches.
pub fn assemble_layer1_system_prompt(input: &Layer1AssemblyInput<'_>) -> Option<String> {
    let base_prompt = compose_system_prompt(input.role, input.config, None, &[]);

    let snapshot_key = (!input.conversation_id.is_empty()).then(|| {
        format!(
            "u{}:{}:ep{}:p{}",
            input.owner_user_id,
            input.conversation_id,
            input.compaction_epoch,
            input.profile.as_str()
        )
    });

    // 1. Check frozen Turn-1 static context snapshot for Turn 2+ KV-cache stability.
    let frozen_static_ctx = match (input.storage_client, snapshot_key.as_deref()) {
        (Some(client), Some(key)) => {
            let req = json!({
                "namespace": LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                "key": key,
            });
            client
                .query("record.get", req.as_object(), None, None)
                .ok()
                .filter(|row| !row.is_null())
                .and_then(|row| {
                    row.pointer("/value/context")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
        }
        _ => None,
    };

    let static_ctx_block = if let Some(frozen) = frozen_static_ctx {
        (!frozen.is_empty()).then_some(frozen)
    } else {
        let mut parts: Vec<String> = Vec::new();
        let stable_ctx = match input.precomputed_stable_ctx.clone() {
            Some(pre) => Some(pre),
            None if input.profile.is_lean_coding() => {
                // Lean headless coding profiles include ONLY static workspace
                // instructions (`AGENTS.md`), zero memory-index / resource bloat.
                build_static_layer1_context(None, input.workspace, input.owner_user_id)
            }
            None => {
                build_stable_turn1_context(input.data_root, input.workspace, input.owner_user_id)
            }
        };
        if let Some(s) = stable_ctx.filter(|s| !s.trim().is_empty()) {
            parts.push(s);
        }
        let res_ctx = if input.profile.is_lean_coding() || !input.include_resource_context {
            None
        } else if let Some(pre) = input.precomputed_resource_ctx.clone() {
            Some(pre)
        } else if let (Some(client), Some(data_root)) = (input.storage_client, input.data_root) {
            let default_charter;
            let charter = match input.resource_charter {
                Some(c) => c,
                None => {
                    default_charter =
                        tofu_resource_fabric::supply::ResourceCharter::global_default(0);
                    &default_charter
                }
            };
            resource_context::build_system_context_with_authority(
                client,
                data_root,
                input.owner_user_id,
                input.colab_execution_available,
                input.role,
                charter,
                input.preloaded_routing_authority,
            )
        } else {
            None
        };
        if let Some(r) = res_ctx.filter(|s| !s.trim().is_empty()) {
            parts.push(r);
        }
        let joined = parts.join("\n\n");
        if let (Some(client), Some(key)) = (input.storage_client, snapshot_key.as_deref()) {
            if !joined.is_empty() {
                let put_p = json!({
                    "namespace": LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                    "key": key,
                    "value": {
                        "version": 1,
                        "context": joined,
                    },
                    "expected_version": 0,
                });
                let cmd_id = format!(
                    "layer1-prefix:{}:{}",
                    input.attempt_id, input.compaction_epoch
                );
                let _ = client.command("record.put", put_p.as_object(), Some(&cmd_id), None);
            }
        }
        (!joined.is_empty()).then_some(joined)
    };

    let mut sections: Vec<String> = Vec::new();
    if let Some(base) = base_prompt.filter(|s| !s.trim().is_empty()) {
        sections.push(base);
    }
    if let Some(ctx) = static_ctx_block.filter(|s| !s.trim().is_empty()) {
        sections.push(ctx);
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

/// Inputs for assembling Layer-4 ephemeral `<system_turn_context>` tail notes
/// injected right before the current turn's opening user message (and NEVER
/// persisted to durable L0 history).
pub struct Layer4TailInput<'a> {
    pub storage_client: Option<&'a StorageV2Client>,
    pub data_root: Option<&'a Path>,
    pub workspace: Option<&'a Path>,
    pub owner_user_id: u64,
    pub role: SessionRole,
    pub turn: Option<&'a Value>,
    pub config: &'a Map<String, Value>,
    pub last_user_text: Option<&'a str>,
    pub memory_enabled: bool,
    pub preloaded_memories: Option<Vec<(u64, Value)>>,
    pub lifecycle_projection: Option<&'a LifecycleSurfaceProjection>,
    pub initial_disclosed_tools: &'a [String],
    pub watchdog_advisory: Option<String>,
    pub mailbox_blocks: Vec<String>,
}

/// Assemble the single Layer-4 ephemeral `<system_turn_context>` message
/// combining volatile per-turn coordination lines, tool catalog deltas,
/// disclosed tools, passive memory/state recall, watchdog/mailbox advisories,
/// and free-supply failover notes — wrapped ONCE with the concise 1-line
/// [`PASSIVE_BACKGROUND_NOTICE`].
pub fn assemble_layer4_turn_context(input: Layer4TailInput<'_>) -> Option<Message> {
    let mut tail_notes: Vec<String> = Vec::new();

    if let Some(coord_note) = compose_coordination_turn_note(input.role, input.turn) {
        tail_notes.push(coord_note);
    }
    if let Some(proj) = input.lifecycle_projection {
        if let Some(ref delta) = proj.catalog_delta_content {
            tail_notes.push(delta.clone());
        }
    }
    if !input.initial_disclosed_tools.is_empty() {
        tail_notes.push(format!(
            "<disclosed_tools>\nPreviously disclosed tools available via `execute`: {}\n</disclosed_tools>",
            input.initial_disclosed_tools.join(", ")
        ));
    }
    if let Some(user_text) = input.last_user_text {
        if let Some(tail_ctx) = build_turn_tail_injection_with_memories(
            input.storage_client,
            input.data_root,
            input.workspace,
            input.owner_user_id,
            user_text,
            input.memory_enabled,
            input.preloaded_memories,
        ) {
            let stripped = tail_ctx
                .strip_prefix(PASSIVE_BACKGROUND_NOTICE)
                .map(str::trim_start)
                .unwrap_or(&tail_ctx);
            if !stripped.is_empty() {
                tail_notes.push(stripped.to_owned());
            }
        }
    }
    if let Some(wd_advisory) = input.watchdog_advisory {
        tail_notes.push(wd_advisory);
    }
    tail_notes.extend(input.mailbox_blocks);

    if let Some(failover) = input.config.get("_freeSupplyFailover") {
        let trail_str = failover
            .get("trail")
            .map(|t| t.to_string())
            .unwrap_or_else(|| "[]".into());
        let wt = failover
            .get("worktreeStatus")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let wt_note = if wt.is_empty() {
            "The worktree is clean (zero partial edits from the failed free attempt).".to_owned()
        } else {
            format!(
                "The failed free attempt left worktree changes (`git status --porcelain`):\n{wt}\nInspect and reconcile them before editing so no work is duplicated or corrupted."
            )
        };
        tail_notes.push(format!(
            "<free_supply_failover>\nThis delegated Worker automatically failed over from the free external supply pool to the owner's native route after free-resource failures: {trail_str}\n{wt_note}\nContinue and complete the objective cleanly.\n</free_supply_failover>"
        ));
    }

    if tail_notes.is_empty() {
        return None;
    }

    let wrapped = format!(
        "<system_turn_context authority=\"passive_reference_only\" authored_by=\"system\">\n\
         {PASSIVE_BACKGROUND_NOTICE}\n\n\
         {}\n\
         </system_turn_context>",
        tail_notes.join("\n\n")
    );
    let mut note_msg = Message::text(Role::User, wrapped);
    note_msg.is_meta = true;
    Some(note_msg)
}

/// Insert a Layer-4 `<system_turn_context>` message right before the last
/// non-meta `Role::User` message.
pub fn insert_layer4_turn_context(messages: &mut Vec<Message>, note_msg: Message) {
    let insert_at = messages
        .iter()
        .rposition(|m| m.role == Role::User && !m.is_meta)
        .unwrap_or(messages.len());
    messages.insert(insert_at, note_msg);
}

/// Unified tool surface resolution for a Turn (honoring `ToolProfile`,
/// `should_enable_deliverables`, multi-node `workspace_candidates` pruning,
/// and prefix-preserving `tool_lifecycle` reconciliation).
#[allow(clippy::too_many_arguments)]
pub fn resolve_turn_tool_surface(
    initial_specs: Vec<Value>,
    opts: &ToolSurfaceOptions<'_>,
    profile: ToolProfile,
    surface_profile: SurfaceProfile,
    has_publication_root: bool,
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    previous_baseline: Option<&Value>,
    disclosed_names: &[String],
) -> LifecycleSurfaceProjection {
    resolve_turn_tool_surface_filtered(
        initial_specs,
        opts,
        profile,
        surface_profile,
        has_publication_root,
        owner_user_id,
        conversation_id,
        compaction_epoch,
        previous_baseline,
        disclosed_names,
        &[],
    )
}

/// Variant of [`resolve_turn_tool_surface`] allowing the caller (e.g.,
/// `execute_job.rs`) to exclude role-conditional tools such as
/// `report_to_user` / `update_task_progress` when no board/report binding is
/// granted on the attempt, while keeping a single tool-surface authority.
#[allow(clippy::too_many_arguments)]
pub fn resolve_turn_tool_surface_filtered(
    mut initial_specs: Vec<Value>,
    opts: &ToolSurfaceOptions<'_>,
    profile: ToolProfile,
    surface_profile: SurfaceProfile,
    has_publication_root: bool,
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    previous_baseline: Option<&Value>,
    disclosed_names: &[String],
    exclude_names: &[&str],
) -> LifecycleSurfaceProjection {
    let has_multi_node = has_multi_node_resources_in_config(opts.config);
    advertise_role_tools_with_profile(&mut initial_specs, opts, profile, has_multi_node);
    if !exclude_names.is_empty() {
        initial_specs.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_none_or(|name| !exclude_names.contains(&name))
        });
    }

    let mut deferred_searchable =
        if profile.is_lean_coding() && opts.role == SessionRole::Unspecified {
            Vec::new()
        } else {
            deferred_role_tool_specs(opts)
        };
    if should_enable_deliverables(
        opts.role,
        opts.config,
        surface_profile,
        opts.has_project_workspace,
        profile,
    ) {
        deferred_searchable.extend(deferred_deliverable_tool_specs_for(
            opts.role,
            opts.can_write_worker,
        ));
    }
    if !profile.is_lean_coding() {
        deferred_searchable.extend(deferred_rich_response_tool_specs(
            surface_profile,
            has_publication_root,
        ));
    }

    reconcile_turn_tool_surface_with_deferred(
        initial_specs,
        &deferred_searchable,
        opts.config,
        owner_user_id,
        conversation_id,
        compaction_epoch,
        previous_baseline,
        disclosed_names,
    )
}

/// Auto-detect wire [`Protocol`] from provider base URL and model name when not
/// explicitly specified.
pub fn infer_protocol(provider_url: &str, model: &str, explicit: Option<&str>) -> Protocol {
    if let Some(proto) = explicit.and_then(Protocol::parse) {
        return proto;
    }
    let url_l = provider_url.to_ascii_lowercase();
    let model_l = model.to_ascii_lowercase();
    if url_l.contains("anthropic.com") || url_l.ends_with("/messages") {
        return Protocol::Anthropic;
    }
    if url_l.contains("generativelanguage.googleapis.com")
        || url_l.contains(":streamgeneratecontent")
    {
        return Protocol::Gemini;
    }
    if url_l.ends_with("/responses") {
        return Protocol::Responses;
    }
    if model_l.starts_with("claude-") && url_l.contains("anthropic") {
        return Protocol::Anthropic;
    }
    Protocol::OpenAi
}

/// Configuration for running [`AgentRunner`] directly in-process (zero daemon,
/// zero database required — usable from `tofu run`, `tofu chat`, and headless
/// `/api/v4/agent/run` workspace execution).
#[derive(Debug, Clone)]
pub struct StandaloneRunConfig {
    pub workspace: PathBuf,
    pub model: String,
    pub wire_model: Option<String>,
    pub provider_url: String,
    pub api_key: String,
    pub provider_id: String,
    pub protocol: Protocol,
    pub extra_headers: Vec<(String, String)>,
    pub profile: ToolProfile,
    pub system_prompt: Option<String>,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    pub max_tokens: u64,
    pub context_window: Option<u64>,
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub task_id: String,
    pub scratch_dir: PathBuf,
    pub disabled_tools: HashSet<String>,
    pub read_only_roots: Vec<PathBuf>,
    pub allowed_tool_names: Option<HashSet<String>>,
}

impl StandaloneRunConfig {
    pub fn new(workspace: PathBuf, model: String, provider_url: String, api_key: String) -> Self {
        let protocol = infer_protocol(&provider_url, &model, None);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let scratch_dir = std::env::temp_dir().join(format!(
            "tofu-agent-scratch-{}-{now_ms}",
            std::process::id()
        ));
        Self {
            workspace,
            model,
            wire_model: None,
            provider_url,
            api_key,
            provider_id: "direct".to_owned(),
            protocol,
            extra_headers: Vec::new(),
            profile: ToolProfile::MinimalCoding,
            system_prompt: None,
            temperature: None,
            reasoning_effort: None,
            max_tokens: DEFAULT_HEADLESS_MAX_TOKENS,
            context_window: None,
            owner_user_id: 1,
            conversation_id: format!("headless-{now_ms}"),
            task_id: format!("run-{now_ms}"),
            scratch_dir,
            disabled_tools: HashSet::new(),
            read_only_roots: Vec::new(),
            allowed_tool_names: None,
        }
    }
}

/// Result returned by [`AgentRunner::run_turn`].
pub struct AgentRunResult {
    pub outcome: SessionOutcome,
    pub output: String,
    pub model: String,
    pub wire_tools: Vec<Value>,
    pub system_prompt_bytes: usize,
    pub tool_schema_bytes: usize,
    pub atif_trajectory: Value,
}

fn shared_standalone_transport() -> Result<Arc<HttpStreamingTransport>, String> {
    static TRANSPORT: OnceLock<Result<Arc<HttpStreamingTransport>, String>> = OnceLock::new();
    TRANSPORT
        .get_or_init(|| {
            HttpStreamingTransport::new()
                .map(Arc::new)
                .map_err(|e| format!("failed to initialize HTTP streaming transport: {e:?}"))
        })
        .clone()
}

/// Single authoritative headless/standalone agent execution engine.
///
/// Reuses the exact `engine::session::run_with_runtime`, `ResilientStreamingProvider`,
/// `ProductionToolPort` (`storage_client: None`), `MemoryStore`,
/// `ScratchArtifactOffloader`, and `ToolProfile` surfaces with zero daemon or DB.
pub struct AgentRunner {
    config: StandaloneRunConfig,
    read_tracker: Arc<Mutex<ReadFileTracker>>,
}

impl AgentRunner {
    pub fn new(config: StandaloneRunConfig) -> Self {
        Self {
            config,
            read_tracker: Arc::new(Mutex::new(ReadFileTracker::default())),
        }
    }

    pub fn config(&self) -> &StandaloneRunConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut StandaloneRunConfig {
        &mut self.config
    }

    pub fn shared_read_tracker(&self) -> Arc<Mutex<ReadFileTracker>> {
        Arc::clone(&self.read_tracker)
    }

    /// Build the exact Turn-1 wire tools and canonical Layer-1 system prompt for
    /// this runner's configuration (also used for deterministic budget tests and
    /// Turn-1 telemetry).
    pub fn build_surface_and_system_prompt(
        &self,
    ) -> (Vec<Value>, Map<String, Value>, Option<String>) {
        let mut cfg = Map::new();
        cfg.insert(
            "workspace".into(),
            json!(self.config.workspace.to_string_lossy()),
        );
        cfg.insert("toolProfile".into(), json!(self.config.profile.as_str()));
        cfg.insert("presentationSurface".into(), json!("headless"));
        cfg.insert("savedConversation".into(), json!(false));
        cfg.insert("memoryEnabled".into(), json!(false));
        cfg.insert("humanGuidanceEnabled".into(), json!(false));
        if let Some(sys) = self.config.system_prompt.as_deref() {
            if !sys.trim().is_empty() {
                cfg.insert("systemPrompt".into(), json!(sys));
            }
        }
        if !self.config.disabled_tools.is_empty() {
            let mut disabled: Vec<&str> = self
                .config
                .disabled_tools
                .iter()
                .map(String::as_str)
                .collect();
            disabled.sort();
            cfg.insert("disabledTools".into(), json!(disabled));
        }

        let opts = ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &cfg,
            ledger_active: false,
            can_write_worker: true,
            has_git_workspace: self.config.workspace.join(".git").exists(),
            conversation_input_allowed: false,
            has_project_workspace: true,
            mcp_tools: &[],
        };
        let mut projection = resolve_turn_tool_surface(
            Vec::new(),
            &opts,
            self.config.profile,
            SurfaceProfile::Headless,
            false,
            self.config.owner_user_id,
            &self.config.conversation_id,
            0,
            None,
            &[],
        );
        if let Some(allowed) = &self.config.allowed_tool_names {
            projection.wire_tools.retain(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .is_some_and(|n| allowed.contains(n))
            });
        }

        let sys_prompt = assemble_layer1_system_prompt(&Layer1AssemblyInput {
            storage_client: None,
            owner_user_id: self.config.owner_user_id,
            conversation_id: "",
            compaction_epoch: 0,
            attempt_id: &self.config.task_id,
            role: SessionRole::Unspecified,
            profile: self.config.profile,
            config: &cfg,
            data_root: None,
            workspace: self
                .config
                .workspace
                .is_dir()
                .then_some(self.config.workspace.as_path()),
            include_resource_context: false,
            colab_execution_available: false,
            resource_charter: None,
            preloaded_routing_authority: None,
            precomputed_stable_ctx: None,
            precomputed_resource_ctx: None,
        });

        (projection.wire_tools, projection.wire_extras, sys_prompt)
    }

    /// Execute one complete multi-round agent turn through `engine::session::run_with_runtime`.
    pub fn run_turn(
        &self,
        history: &[Message],
        event_sink: Option<&dyn EventSink>,
        approval_gate: Option<&dyn ApprovalGatePort>,
        cancel: &CancelToken,
    ) -> Result<AgentRunResult, String> {
        let transport = shared_standalone_transport()?;
        let (wire_tools, wire_extras, system_prompt) = self.build_surface_and_system_prompt();

        let system_prompt_bytes = system_prompt.as_ref().map_or(0, String::len);
        let tool_schema_bytes = serde_json::to_string(&wire_tools)
            .map(|s| s.len())
            .unwrap_or(0);

        let mut messages: Vec<Message> = Vec::with_capacity(history.len() + 1);
        let caller_has_system = history.iter().any(|m| m.role == Role::System);
        if !caller_has_system {
            if let Some(sys) = system_prompt {
                messages.push(Message::text(Role::System, sys));
            }
        }
        messages.extend(history.iter().cloned());
        consolidate_system_messages(&mut messages);

        let wire_model_id = self
            .config
            .wire_model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let normalized_effort = self
            .config
            .reasoning_effort
            .as_deref()
            .and_then(parse_reasoning_effort);
        let (provider_reasoning, target_profile) = match normalized_effort {
            Some(eff) => {
                let (reasoning_arg, profile) = build_standalone_reasoning_payload(eff);
                (Some(reasoning_arg), Some(profile))
            }
            None => (None, None),
        };
        let target = WireEndpointTarget {
            wire_model_id,
            base_url: self.config.provider_url.clone(),
            api_key: self.config.api_key.clone(),
            protocol: self.config.protocol,
            extra_headers: self.config.extra_headers.clone(),
            inference_profile: target_profile,
            max_tokens: self.config.max_tokens,
            provider_id: self.config.provider_id.clone(),
            ..WireEndpointTarget::default()
        };
        let mut routes: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
        routes.insert(self.config.model.clone(), vec![target]);

        let provider = ResilientStreamingProvider {
            routes,
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: self.config.temperature,
            tools: (!wire_tools.is_empty()).then_some(wire_tools.clone()),
            reasoning: provider_reasoning,
            lineage: self.config.task_id.clone(),
            working_dir: self.config.workspace.to_string_lossy().into_owned(),
            trace_id: self.config.task_id.clone(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: (!wire_extras.is_empty()).then_some(wire_extras),
            oauth_manager: None,
        };

        let mut tools = ProductionToolPort::new(
            self.config.workspace.clone(),
            self.config.owner_user_id,
            self.config.task_id.clone(),
            None,
            None,
        )
        .with_surface_profile(SurfaceProfile::Headless)
        .with_session_role(SessionRole::Unspecified)
        .with_read_before_edit(should_enforce_read_before_edit(
            SessionRole::Unspecified,
            true,
        ))
        .with_shared_read_tracker(Arc::clone(&self.read_tracker))
        .with_tool_output_scratch_dir(self.config.scratch_dir.clone())
        .with_disabled_tools(self.config.disabled_tools.clone());

        if !self.config.read_only_roots.is_empty() {
            tools.read_only_roots = self.config.read_only_roots.clone();
        }
        tools.seed_read_paths_from_messages(&messages);

        let store = MemoryStore::new();
        let redactor = ExactValueRedactor::default();
        let null_sink = NullEventSink;
        let sink: &dyn EventSink = event_sink.unwrap_or(&null_sink);
        let offloader = ScratchArtifactOffloader::new(self.config.scratch_dir.clone());

        let context_window = self.config.context_window.unwrap_or_else(|| {
            let state = tofu_model_routing::model_info::ModelInfoState::default();
            tofu_model_routing::model_info::op_static_context_profile(
                &state,
                &json!({"model": &self.config.model}),
            )
            .ok()
            .and_then(|v| v.get("window").and_then(Value::as_u64))
            .filter(|&w| w > 0)
            .unwrap_or(200_000)
        });
        let mut budget = ContextBudgetConfig::new(
            self.config.conversation_id.clone(),
            context_window,
            self.config.max_tokens,
        )
        .with_model(
            self.config.model.clone(),
            Some(self.config.provider_id.clone()),
        );
        budget.tool_schema_tokens = super::context::estimate_tool_schemas_tokens(Some(&wire_tools));

        let session_cfg = SessionConfig {
            owner_user_id: self.config.owner_user_id,
            task_id: self.config.task_id.clone(),
            attempt_id: format!("{}-att1", self.config.task_id),
            turn_id: self.config.task_id.clone(),
            primary_model: self.config.model.clone(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };

        let mut tool_schemas = BTreeMap::new();
        for spec in &wire_tools {
            if let Some(name) = spec["function"]["name"].as_str() {
                tool_schemas.insert(name.to_owned(), spec["function"]["parameters"].clone());
            }
        }
        let tool_schemas_hash: HashMap<String, Value> = tool_schemas.into_iter().collect();

        let runtime = RuntimeOptions {
            context_budget: Some(budget),
            artifact_offloader: Some(&offloader as &dyn ArtifactOffloadPort),
            approval_gate,
            tool_schemas: Some(&tool_schemas_hash),
            enable_tool_input_repair: true,
            enable_streaming_tool_exec: true,
            emit_round_usage: true,
            ..RuntimeOptions::default()
        };
        let pause = |seconds: f64| {
            if seconds <= 0.0 || cancel.is_cancelled() {
                return;
            }
            let dur = std::time::Duration::from_secs_f64(seconds.min(30.0));
            let pair = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let pair_wake = Arc::clone(&pair);
            let _guard = cancel.on_cancel(move || {
                let (lock, cv) = &*pair_wake;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cv.notify_all();
                }
            });
            let (lock, cv) = &*pair;
            if let Ok(guard) = lock.lock() {
                if !*guard && !cancel.is_cancelled() {
                    let _ = cv.wait_timeout(guard, dur);
                }
            };
        };
        let ports = Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink,
            redactor: &redactor,
            pause: &pause,
        };

        let outcome = run_with_runtime(
            &session_cfg,
            messages,
            String::new(),
            &ports,
            &runtime,
            cancel,
        );
        let cancel_reason = cancel.reason();
        let atif_opts = AtifExportOptions {
            reasoning_effort: normalized_effort,
            exit_reason: cancel_reason.as_deref(),
            interrupted: cancel.is_cancelled(),
            trajectory_id: Some(&self.config.task_id),
            notes: None,
        };
        let atif_trajectory = export_atif_trajectory_with_options(
            &self.config.conversation_id,
            &self.config.model,
            self.config.profile.as_str(),
            Some(&self.config.workspace),
            &outcome,
            &atif_opts,
        );
        let output = outcome.content.clone();
        Ok(AgentRunResult {
            outcome,
            output,
            model: self.config.model.clone(),
            wire_tools,
            system_prompt_bytes,
            tool_schema_bytes,
            atif_trajectory,
        })
    }
}
