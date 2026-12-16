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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_compaction::anchor::objective_anchor_index;
use tofu_compaction::context_ledger::l1_skeleton::{
    extract_error_diagnostics_window, DIAGNOSTICS_MAX_BYTES,
};
use tofu_compaction::context_ledger::ops::{
    load_meta as load_ledger_meta, parse as parse_ledger_op, reset_frame as reset_ledger_frame,
    LedgerOwner,
};
use tofu_compaction::context_ledger::span_ledger::{FrameId, FrameMeta};
use tofu_compaction::context_ledger::MemoryLedgerStore;
use tofu_compaction::continuity::{build_continuity, render_continuity};
use tofu_compaction::layer2_helpers::strip_analysis;
use tofu_compaction::prompt::{
    build_summary_user_content, extract_latest_assistant_conclusions, extract_prior_receipt,
    format_messages_for_summary, SUMMARY_MAX_TOKENS, SUMMARY_SYSTEM_PROMPT,
};
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::checkpoint::message_json;
use super::compaction::summary_verdict;
use super::context::{
    estimate_messages_tokens, estimate_text_tokens, ArtifactOffloadPort, ContextBudgetConfig,
    ScratchArtifactOffloader,
};
use super::jsonl_session::{export_atif_trajectory_with_options, AtifExportOptions};
use super::ledger_runtime::LedgerStorageConfig;
use super::memory_index::{
    build_stable_turn1_context, build_static_layer1_context,
    build_turn_tail_injection_with_memories, PASSIVE_BACKGROUND_NOTICE,
};
use super::memory_store::MemoryStore;
use super::ports::{
    ApprovalGatePort, CompactionWorkerPort, ContextLedgerPort, EventSink, HarnessHook,
    HookDecision, LedgerFrame, LedgerTickets, NullEventSink, PreparedHumanGuidance, ProviderPort,
    ProviderRequest, StoreError, ToolEventPublisher, ToolPort, WorkingFactInput,
};
use super::provider_wire::{
    model_supports_vision, HttpStreamingTransport, ResilientStreamingProvider, RetryBackoffConfig,
    WireEndpointTarget,
};
use super::redaction::ExactValueRedactor;
use super::serve::resource_context;
use super::session::{
    consolidate_system_messages, run_with_runtime, LedgerBinding, Ports, RuntimeOptions,
    SessionConfig, SessionOutcome,
};
use super::tool_effect::RecoveryPolicy;
use super::tools::checkpoint_git::{
    is_workspace_mutating_tool, CheckpointRecord, ShadowGitCheckpointService,
    WorkspaceCheckpointPort,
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
use super::types::{EffectClass, Message, Role, ToolCall, ToolRun};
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
        if input.profile.is_lean_coding() {
            if let Some(ws) = input.workspace {
                let display = ws.to_string_lossy();
                if !display.is_empty() {
                    parts.push(format!("<cwd>\n{display}\n</cwd>"));
                }
            }
        }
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
    /// Automatically capture zero-interference shadow-git checkpoints before
    /// and after turns that invoke file-writing or command tools.
    pub auto_checkpoint: bool,
    /// Optional shadow-git store root (strictly outside workspace). When
    /// `None`, shares the default `$TMPDIR/tofu-shadow-checkpoints` store with
    /// `ProductionToolPort`.
    pub checkpoint_store_root: Option<PathBuf>,
    /// OS write sandbox mode (defaults to `Workspace` for library/server callers;
    /// standalone `tofu run` sets `Auto` so OCI containers use the container boundary).
    pub sandbox_mode: super::tools::os_sandbox::SandboxMode,
    /// Optional default wall-clock timeout applied to `run_command` calls that
    /// do not pass an explicit `timeout_seconds` argument.
    pub default_command_timeout: Option<std::time::Duration>,
    /// Explicit override for whether the active model/provider accepts
    /// multimodal vision images from `read_file` (`None` auto-detects via
    /// [`model_supports_vision`]).
    pub supports_vision: Option<bool>,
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
            auto_checkpoint: true,
            checkpoint_store_root: None,
            sandbox_mode: super::tools::os_sandbox::SandboxMode::Workspace,
            default_command_timeout: None,
            supports_vision: None,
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
    /// Shadow-git checkpoint captured immediately before the turn's first
    /// workspace-mutating tool ran (when `auto_checkpoint` is enabled and a
    /// mutating tool executed).
    pub pre_turn_checkpoint: Option<CheckpointRecord>,
    /// Shadow-git checkpoint captured after a workspace-mutating turn finished.
    pub workspace_checkpoint: Option<CheckpointRecord>,
}

/// Outcome of structured `/compact` execution via [`AgentRunner::compact_history`].
#[derive(Debug, Clone)]
pub struct StructuredCompactionResult {
    pub summary: String,
    pub dropped_messages: usize,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub used_fallback: bool,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1)
        .max(1)
}

fn ledger_io_err(context: &str, err: std::io::Error) -> StoreError {
    StoreError {
        code: "in_memory_ledger_error".to_owned(),
        message: format!("{context}: {err}"),
        transient: false,
        not_dispatched: false,
    }
}

struct InMemoryLedgerState {
    store: MemoryLedgerStore,
    config: LedgerStorageConfig,
    seen_groups: HashMap<String, LedgerTickets>,
}

/// Lightweight pure-Rust in-memory [`ContextLedgerPort`] reusing the single
/// `tofu_compaction::context_ledger` engine (`l1_skeleton`, `reconcile_watermarks`,
/// `context_compiler`, `ops`) with zero daemon or database.
///
/// Prefix stability guarantee: while L0 stays below `b_l0_high` (60% of
/// `b_hist`), every previously sent span remains 100% verbatim in L0 so wire
/// prefixes stay byte-identical across turns and rounds. Once L0 crosses the
/// high-water mark (or on emergency overflow/cold-resume), older groups sweep
/// once into L1 skeletons and superseded `read_file`/`edit_file`/`write_file`/
/// `git_status`/`git_diff` outputs freeze into 24-token tombstones while
/// post-sweep prefixes remain byte-identical again.
pub struct InMemoryContextLedgerPort {
    state: Mutex<InMemoryLedgerState>,
    compaction_generation: AtomicU64,
    sealed_episodes: AtomicU64,
    sealed_eras: AtomicU64,
}

impl InMemoryContextLedgerPort {
    pub fn new(config: LedgerStorageConfig) -> Self {
        Self {
            state: Mutex::new(InMemoryLedgerState {
                store: MemoryLedgerStore::new("standalone"),
                config,
                seen_groups: HashMap::new(),
            }),
            compaction_generation: AtomicU64::new(0),
            sealed_episodes: AtomicU64::new(0),
            sealed_eras: AtomicU64::new(0),
        }
    }

    pub fn compaction_generation(&self) -> u64 {
        self.compaction_generation.load(Ordering::Acquire)
    }

    pub fn sealed_episodes_count(&self) -> u64 {
        self.sealed_episodes.load(Ordering::Acquire)
    }

    pub fn sealed_eras_count(&self) -> u64 {
        self.sealed_eras.load(Ordering::Acquire)
    }

    pub fn update_config(&self, config: LedgerStorageConfig) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.config = config;
    }

    fn frame_payload(config: &LedgerStorageConfig, frame: &LedgerFrame) -> Map<String, Value> {
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), json!(frame.owner_user_id));
        payload.insert("conversation_id".to_owned(), json!(frame.conversation_id));
        payload.insert("frame_id".to_owned(), json!(frame.frame_id));
        payload.insert("b_hist_tokens".to_owned(), json!(config.b_hist_tokens));
        payload.insert("policy".to_owned(), json!(config.policy));
        payload
    }

    /// Retire all spans, watermarks, and tombstones for `frame` (used on
    /// `/clear`, `/tree`, `/rewind`, `/compact`, or history divergence).
    pub fn reset_frame(&self, frame: &LedgerFrame) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let owner = LedgerOwner {
            owner_user_id: frame.owner_user_id,
            conversation_id: frame.conversation_id.clone(),
            frame_id: FrameId(frame.frame_id),
        };
        let _ = reset_ledger_frame(&mut guard.store, &owner, now_unix_ms());
        let prefix = format!(
            "{}:{}:{}:",
            frame.owner_user_id, frame.conversation_id, frame.frame_id
        );
        guard.seen_groups.retain(|k, _| !k.starts_with(&prefix));
        self.sealed_episodes.store(0, Ordering::Release);
        self.sealed_eras.store(0, Ordering::Release);
        self.compaction_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Deterministically seal one `soft_seal_ticket` (and any chained follow-up
    /// `soft_seal_ticket` / `era_rollup_ticket` emitted by `turn.compaction.seal_episode`)
    /// directly against the in-memory ledger store without network I/O.
    pub fn seal_soft_episode_ticket(
        &self,
        frame: &LedgerFrame,
        ticket: &Value,
    ) -> Result<usize, StoreError> {
        let mut sealed = 0usize;
        let mut next_ticket = Some(ticket.clone());
        let mut pending_eras: Vec<Value> = Vec::new();
        let owner = LedgerOwner {
            owner_user_id: frame.owner_user_id,
            conversation_id: frame.conversation_id.clone(),
            frame_id: FrameId(frame.frame_id),
        };

        while let Some(current) = next_ticket.take() {
            let Some(range) = current.get("seal_seq_range").and_then(Value::as_array) else {
                break;
            };
            let (Some(seq_start), Some(seq_end)) = (
                range.first().and_then(Value::as_u64),
                range.get(1).and_then(Value::as_u64),
            ) else {
                break;
            };
            let expected_prev = current
                .get("expected_prev_sealed_seq")
                .and_then(Value::as_u64)
                .unwrap_or(0);

            let reply = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let prev_projected = load_ledger_meta(&mut guard.store, &owner)
                    .map(|m| (m.projected_sealed_seq, m.saved_l0_start_group))
                    .ok();
                let mut payload = Self::frame_payload(&guard.config, frame);
                payload.insert("expected_prev_sealed_seq".to_owned(), json!(expected_prev));
                payload.insert("covered_seq_range".to_owned(), json!([seq_start, seq_end]));
                payload.insert("fallback_deterministic".to_owned(), json!(true));
                payload.insert("created_at_ms".to_owned(), json!(now_unix_ms()));
                let op = parse_ledger_op(
                    "turn.compaction.seal_episode",
                    &payload,
                    frame.owner_user_id,
                )
                .map_err(|e| ledger_io_err("parse seal_episode", e))?
                .ok_or_else(|| StoreError {
                    code: "in_memory_ledger_error".into(),
                    message: "turn.compaction.seal_episode unsupported".into(),
                    transient: false,
                    not_dispatched: false,
                })?;
                match op.execute_on(&mut guard.store) {
                    Ok(reply) => {
                        if let Some((prev_proj, prev_l0)) = prev_projected {
                            if let Ok(after) = load_ledger_meta(&mut guard.store, &owner) {
                                if after.projected_sealed_seq > prev_proj
                                    || after.saved_l0_start_group > prev_l0
                                {
                                    self.compaction_generation.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                        }
                        reply
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::AlreadyExists
                            || err.to_string().contains("stale") =>
                    {
                        break;
                    }
                    Err(err) => return Err(ledger_io_err("execute seal_episode", err)),
                }
            };

            sealed += 1;
            self.sealed_episodes.fetch_add(1, Ordering::AcqRel);
            if let Some(era_t) = reply.get("era_rollup_ticket").filter(|v| !v.is_null()) {
                pending_eras.push(era_t.clone());
            }
            if let Some(follow_up) = reply.get("soft_seal_ticket").filter(|v| !v.is_null()) {
                let next_expected = follow_up
                    .get("expected_prev_sealed_seq")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if next_expected > expected_prev {
                    next_ticket = Some(follow_up.clone());
                }
            }
        }

        for era_ticket in pending_eras {
            let _ = self.seal_era_rollup_ticket(frame, &era_ticket);
        }
        Ok(sealed)
    }

    /// Deterministically seal one `era_rollup_ticket` (and any chained follow-up
    /// `era_rollup_ticket`) against the in-memory ledger store.
    pub fn seal_era_rollup_ticket(
        &self,
        frame: &LedgerFrame,
        ticket: &Value,
    ) -> Result<usize, StoreError> {
        let mut sealed = 0usize;
        let mut next_ticket = Some(ticket.clone());
        while let Some(current) = next_ticket.take() {
            let Some(range) = current.get("episode_range").and_then(Value::as_array) else {
                break;
            };
            let (Some(ep_start), Some(ep_end)) = (
                range.first().and_then(Value::as_u64),
                range.get(1).and_then(Value::as_u64),
            ) else {
                break;
            };
            let expected_prev = current
                .get("expected_prev_era_covered_ep")
                .and_then(Value::as_u64)
                .unwrap_or(0);

            let reply = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut payload = Self::frame_payload(&guard.config, frame);
                payload.insert(
                    "expected_prev_era_covered_ep".to_owned(),
                    json!(expected_prev),
                );
                payload.insert(
                    "covered_episode_range".to_owned(),
                    json!([ep_start, ep_end]),
                );
                payload.insert("fallback_deterministic".to_owned(), json!(true));
                payload.insert("created_at_ms".to_owned(), json!(now_unix_ms()));
                let op = parse_ledger_op("turn.compaction.seal_era", &payload, frame.owner_user_id)
                    .map_err(|e| ledger_io_err("parse seal_era", e))?
                    .ok_or_else(|| StoreError {
                        code: "in_memory_ledger_error".into(),
                        message: "turn.compaction.seal_era unsupported".into(),
                        transient: false,
                        not_dispatched: false,
                    })?;
                match op.execute_on(&mut guard.store) {
                    Ok(reply) => reply,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::AlreadyExists
                            || err.to_string().contains("stale") =>
                    {
                        break;
                    }
                    Err(err) => return Err(ledger_io_err("execute seal_era", err)),
                }
            };

            sealed += 1;
            self.sealed_eras.fetch_add(1, Ordering::AcqRel);
            if let Some(follow_up) = reply.get("era_rollup_ticket").filter(|v| !v.is_null()) {
                let next_expected = follow_up
                    .get("expected_prev_era_covered_ep")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if next_expected > expected_prev {
                    next_ticket = Some(follow_up.clone());
                }
            }
        }
        Ok(sealed)
    }

    /// Inspect current [`FrameMeta`] watermarks & frozen tombstones (used by
    /// diagnostics and behavioral tests).
    pub fn frame_meta(&self, frame: &LedgerFrame) -> Option<FrameMeta> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let owner = LedgerOwner {
            owner_user_id: frame.owner_user_id,
            conversation_id: frame.conversation_id.clone(),
            frame_id: FrameId(frame.frame_id),
        };
        load_ledger_meta(&mut guard.store, &owner).ok()
    }

    /// Execute lossless `recall_span` directly against the in-memory ledger.
    pub fn recall_span(&self, frame: &LedgerFrame, args: &Value) -> Result<String, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut payload = Self::frame_payload(&guard.config, frame);
        if let Some(obj) = args.as_object() {
            for key in ["seq_start", "seq_end", "byte_offset", "keyword_filter"] {
                if let Some(v) = obj.get(key) {
                    payload.insert(key.to_owned(), v.clone());
                }
            }
            if !payload.contains_key("seq_start") {
                if let Some(seq) = obj.get("seq") {
                    payload.insert("seq_start".to_owned(), seq.clone());
                }
            }
        }
        let op = parse_ledger_op("turn.ledger.recall_span", &payload, frame.owner_user_id)
            .map_err(|e| format!("invalid recall_span arguments: {e}"))?
            .ok_or_else(|| "turn.ledger.recall_span unavailable".to_owned())?;
        let reply = op
            .execute_on(&mut guard.store)
            .map_err(|e| format!("recall_span failed: {e}"))?;
        Ok(reply
            .get("page_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    /// Execute `rule_board` mutation directly against the in-memory ledger.
    pub fn mutate_rule_board(&self, frame: &LedgerFrame, args: &Value) -> Result<String, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut payload = Self::frame_payload(&guard.config, frame);
        if let Some(obj) = args.as_object() {
            for key in ["op", "key", "value", "updated_by_seq"] {
                if let Some(v) = obj.get(key) {
                    payload.insert(key.to_owned(), v.clone());
                }
            }
        }
        let op = parse_ledger_op("turn.rule_board.mutate", &payload, frame.owner_user_id)
            .map_err(|e| format!("invalid rule_board arguments: {e}"))?
            .ok_or_else(|| "turn.rule_board.mutate unavailable".to_owned())?;
        let reply = op
            .execute_on(&mut guard.store)
            .map_err(|e| format!("rule_board failed: {e}"))?;
        Ok(reply.to_string())
    }
}

/// Split a `:bootstrap:` span batch into sequential TurnGroups on `assistant`
/// boundaries so resumed multi-round histories keep per-round TurnGroup
/// granularity identical to live execution.
fn split_bootstrap_span_groups(spans: &[Value], group_token: &str) -> Vec<Vec<Value>> {
    if !group_token.contains(":bootstrap:") || spans.len() <= 1 {
        return vec![spans.to_vec()];
    }
    let mut groups: Vec<Vec<Value>> = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    for span in spans {
        let role = span.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" && !current.is_empty() {
            groups.push(std::mem::take(&mut current));
        }
        current.push(span.clone());
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

impl ContextLedgerPort for InMemoryContextLedgerPort {
    fn settle_cold_resume(
        &self,
        frame: &LedgerFrame,
        _resume_token: &str,
    ) -> Result<(), StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut payload = Self::frame_payload(&guard.config, frame);
        payload.insert("op".to_owned(), json!("settle_cold_resume"));
        payload.insert("created_at_ms".to_owned(), json!(now_unix_ms()));
        let op = parse_ledger_op("turn.frame.fold", &payload, frame.owner_user_id)
            .map_err(|e| ledger_io_err("parse settle_cold_resume", e))?
            .ok_or_else(|| StoreError {
                code: "in_memory_ledger_error".into(),
                message: "turn.frame.fold unsupported".into(),
                transient: false,
                not_dispatched: false,
            })?;
        op.execute_on(&mut guard.store)
            .map(|_| {
                self.compaction_generation.fetch_add(1, Ordering::AcqRel);
            })
            .map_err(|e| ledger_io_err("execute settle_cold_resume", e))
    }

    fn append_round_group(
        &self,
        frame: &LedgerFrame,
        group_token: &str,
        spans: &[Value],
    ) -> Result<LedgerTickets, StoreError> {
        if spans.is_empty() {
            return Ok(LedgerTickets::default());
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dedup_key = format!(
            "{}:{}:{}:{group_token}",
            frame.owner_user_id, frame.conversation_id, frame.frame_id
        );
        if let Some(cached) = guard.seen_groups.get(&dedup_key) {
            return Ok(cached.clone());
        }

        let owner = LedgerOwner {
            owner_user_id: frame.owner_user_id,
            conversation_id: frame.conversation_id.clone(),
            frame_id: FrameId(frame.frame_id),
        };
        let prev_meta = load_ledger_meta(&mut guard.store, &owner)
            .map(|m| (m.projected_sealed_seq, m.saved_l0_start_group))
            .ok();

        let sub_groups = split_bootstrap_span_groups(spans, group_token);
        let mut tickets = LedgerTickets::default();
        for batch in sub_groups {
            if batch.is_empty() {
                continue;
            }
            let mut payload = Self::frame_payload(&guard.config, frame);
            payload.insert("created_at_ms".to_owned(), json!(now_unix_ms()));
            payload.insert("spans".to_owned(), Value::Array(batch));
            let op = parse_ledger_op("turn.ledger.append_group", &payload, frame.owner_user_id)
                .map_err(|e| ledger_io_err("parse append_group", e))?
                .ok_or_else(|| StoreError {
                    code: "in_memory_ledger_error".into(),
                    message: "turn.ledger.append_group unsupported".into(),
                    transient: false,
                    not_dispatched: false,
                })?;
            let reply = op
                .execute_on(&mut guard.store)
                .map_err(|e| ledger_io_err("execute append_group", e))?;
            if let Some(t) = reply.get("soft_seal_ticket").filter(|v| !v.is_null()) {
                tickets.soft_seal = Some(t.clone());
            }
            if let Some(t) = reply.get("era_rollup_ticket").filter(|v| !v.is_null()) {
                tickets.era_rollup = Some(t.clone());
            }
            tickets.sync_fallback_episodes += reply
                .get("sync_fallback_episode_ranges")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            tickets.sync_fallback_eras += reply
                .get("sync_fallback_era_ranges")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
        }
        if let Some((prev_proj, prev_l0)) = prev_meta {
            if let Ok(after) = load_ledger_meta(&mut guard.store, &owner) {
                if after.projected_sealed_seq > prev_proj || after.saved_l0_start_group > prev_l0 {
                    self.compaction_generation.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        guard.seen_groups.insert(dedup_key, tickets.clone());
        Ok(tickets)
    }

    fn compile_round_context(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
    ) -> Result<Vec<Value>, StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut payload = Self::frame_payload(&guard.config, frame);
        payload.insert("mode".to_owned(), json!("normal"));
        payload.insert("system_prompt".to_owned(), json!(system_prompt));
        let op = parse_ledger_op("turn.ledger.compile_view", &payload, frame.owner_user_id)
            .map_err(|e| ledger_io_err("parse compile_view", e))?
            .ok_or_else(|| StoreError {
                code: "in_memory_ledger_error".into(),
                message: "turn.ledger.compile_view unsupported".into(),
                transient: false,
                not_dispatched: false,
            })?;
        let reply = op
            .execute_on(&mut guard.store)
            .map_err(|e| ledger_io_err("execute compile_view", e))?;
        Ok(reply
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn fold_subframe(
        &self,
        frame: &LedgerFrame,
        child_frame_id: u64,
        receipt_text: &str,
        _fold_token: &str,
    ) -> Result<(), StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut payload = Self::frame_payload(&guard.config, frame);
        payload.insert("op".to_owned(), json!("fold"));
        payload.insert("child_frame_id".to_owned(), json!(child_frame_id));
        payload.insert("receipt_text".to_owned(), json!(receipt_text));
        payload.insert("created_at_ms".to_owned(), json!(now_unix_ms()));
        let op = parse_ledger_op("turn.frame.fold", &payload, frame.owner_user_id)
            .map_err(|e| ledger_io_err("parse fold_subframe", e))?
            .ok_or_else(|| StoreError {
                code: "in_memory_ledger_error".into(),
                message: "turn.frame.fold unsupported".into(),
                transient: false,
                not_dispatched: false,
            })?;
        op.execute_on(&mut guard.store)
            .map(|_| ())
            .map_err(|e| ledger_io_err("execute fold_subframe", e))
    }

    fn emergency_compact_context(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
        compact_token: &str,
    ) -> Result<Option<Vec<Value>>, StoreError> {
        self.settle_cold_resume(frame, compact_token)?;
        let compiled = self.compile_round_context(frame, system_prompt)?;
        Ok((!compiled.is_empty()).then_some(compiled))
    }
}

impl CompactionWorkerPort for InMemoryContextLedgerPort {
    fn enqueue_soft_episode(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.seal_soft_episode_ticket(frame, ticket).is_ok()
    }

    fn enqueue_era_rollup(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.seal_era_rollup_ticket(frame, ticket).is_ok()
    }
}

/// Thin standalone [`ToolPort`] adapter wrapping [`ProductionToolPort`] so
/// `recall_span` and `rule_board` execute directly against the in-memory
/// [`InMemoryContextLedgerPort`] while every workspace tool delegates verbatim
/// to [`ProductionToolPort`].
struct StandaloneLedgerToolPort {
    inner: ProductionToolPort,
    ledger: Arc<InMemoryContextLedgerPort>,
    read_tracker: Arc<Mutex<ReadFileTracker>>,
    frame: LedgerFrame,
    seen_compaction_gen: AtomicU64,
}

impl StandaloneLedgerToolPort {
    fn sync_compaction_epoch(&self) {
        let current = self.ledger.compaction_generation();
        let prev = self.seen_compaction_gen.load(Ordering::Acquire);
        if current != prev
            && self
                .seen_compaction_gen
                .compare_exchange(prev, current, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.inner.on_context_compacted();
        }
    }

    fn maybe_run_ledger_tool(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> Option<ToolRun> {
        match call.name.as_str() {
            "recall_span" => {
                if cancel.is_cancelled() {
                    return Some(ToolRun::Cancelled { entered: false });
                }
                let args = parsed_args
                    .cloned()
                    .or_else(|| serde_json::from_str::<Value>(&call.arguments).ok())
                    .unwrap_or_else(|| json!({}));
                Some(match self.ledger.recall_span(&self.frame, &args) {
                    Ok(text) => ToolRun::Finished {
                        output: text,
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (recall_span): {err}"),
                        is_error: true,
                    },
                })
            }
            "rule_board" => {
                if cancel.is_cancelled() {
                    return Some(ToolRun::Cancelled { entered: false });
                }
                let args = parsed_args
                    .cloned()
                    .or_else(|| serde_json::from_str::<Value>(&call.arguments).ok())
                    .unwrap_or_else(|| json!({}));
                Some(match self.ledger.mutate_rule_board(&self.frame, &args) {
                    Ok(text) => ToolRun::Finished {
                        output: text,
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (rule_board): {err}"),
                        is_error: true,
                    },
                })
            }
            _ => None,
        }
    }
}

impl ToolPort for StandaloneLedgerToolPort {
    fn planner_text_only(&self) -> bool {
        self.inner.planner_text_only()
    }

    fn attended_tool_limit(&self) -> Option<u64> {
        self.inner.attended_tool_limit()
    }

    fn has_working_facts(&self) -> bool {
        self.inner.has_working_facts()
    }

    fn select_working_fact_input(
        &self,
        tokens: u64,
        cancel: &CancelToken,
    ) -> Option<WorkingFactInput> {
        self.inner.select_working_fact_input(tokens, cancel)
    }

    fn prepare_working_fact_input(&self, input: &WorkingFactInput, cancel: &CancelToken) -> bool {
        self.inner.prepare_working_fact_input(input, cancel)
    }

    fn confirm_working_fact_input(&self, input: &WorkingFactInput, cancel: &CancelToken) {
        self.inner.confirm_working_fact_input(input, cancel)
    }

    fn run_with_live_events(
        &self,
        call: &ToolCall,
        round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            return res;
        }
        self.inner
            .run_with_live_events(call, round, operation_id, publish, cancel)
    }

    fn run_with_live_events_in_llm_round(
        &self,
        call: &ToolCall,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            return res;
        }
        self.inner.run_with_live_events_in_llm_round(
            call,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }

    fn run_with_live_events_in_llm_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, parsed_args, cancel) {
            return res;
        }
        self.inner.run_with_live_events_in_llm_round_parsed(
            call,
            parsed_args,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }

    fn prepare_human_guidance<'a>(
        &'a self,
        call: &ToolCall,
        guidance_id: &str,
        cancel: &'a CancelToken,
    ) -> Result<Option<PreparedHumanGuidance<'a>>, String> {
        self.inner.prepare_human_guidance(call, guidance_id, cancel)
    }

    fn effect_class(&self, name: &str) -> EffectClass {
        match name {
            "recall_span" => EffectClass::ReadOnly,
            "rule_board" => EffectClass::Mutating,
            _ => self.inner.effect_class(name),
        }
    }

    fn recovery_policy(&self, name: &str) -> RecoveryPolicy {
        match name {
            "recall_span" | "rule_board" => RecoveryPolicy::from(self.effect_class(name)),
            _ => self.inner.recovery_policy(name),
        }
    }

    fn mutating_target_paths(&self, call: &ToolCall) -> Option<Vec<PathBuf>> {
        self.inner.mutating_target_paths(call)
    }

    fn requires_live_events(&self, name: &str) -> bool {
        self.inner.requires_live_events(name)
    }

    fn permits_speculation(&self, call: &ToolCall) -> bool {
        if call.name == "recall_span" {
            return true;
        }
        self.inner.permits_speculation(call)
    }

    fn permits_speculation_parsed(&self, call: &ToolCall, parsed_args: Option<&Value>) -> bool {
        if call.name == "recall_span" {
            return true;
        }
        self.inner.permits_speculation_parsed(call, parsed_args)
    }

    fn stage_offloaded_result(
        &self,
        round: u32,
        call: &ToolCall,
        artifact: &str,
        body: &str,
        preview: &str,
    ) {
        self.inner
            .stage_offloaded_result(round, call, artifact, body, preview)
    }

    fn committed_result(&self, event: &Value, sequence: Option<u64>, cancel: &CancelToken) {
        self.inner.committed_result(event, sequence, cancel)
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            return res;
        }
        self.inner.run(call, cancel)
    }

    fn run_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, parsed_args, cancel) {
            return res;
        }
        self.inner.run_parsed(call, parsed_args, cancel)
    }

    fn run_in_round(&self, call: &ToolCall, round: u32, cancel: &CancelToken) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            return res;
        }
        self.inner.run_in_round(call, round, cancel)
    }

    fn run_in_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, parsed_args, cancel) {
            return res;
        }
        self.inner
            .run_in_round_parsed(call, parsed_args, round, cancel)
    }

    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        self.inner.drain_pending_subframe_folds()
    }

    fn drain_pending_tool_images(&self) -> Vec<(String, super::types::MessageImage)> {
        let mut images = self.inner.drain_pending_tool_images();
        if let Ok(mut tracker) = self.read_tracker.lock() {
            images.extend(tracker.drain_staged_images());
        }
        images
    }

    fn discard_pending_tool_images(&self) {
        self.inner.discard_pending_tool_images();
        if let Ok(mut tracker) = self.read_tracker.lock() {
            tracker.clear_staged_images();
        }
    }

    fn drain_mcp_catalog_delta(&self) -> Option<super::ports::McpCatalogTailNotice> {
        self.inner.drain_mcp_catalog_delta()
    }

    fn on_context_compacted(&self) {
        self.inner.on_context_compacted()
    }

    fn take_tool_evidence_delta(
        &self,
        tool_call_id: &str,
    ) -> Option<super::evidence_ledger::ToolEvidenceDelta> {
        self.inner.take_tool_evidence_delta(tool_call_id)
    }
}

#[derive(Default)]
struct ShadowCheckpointHookState {
    pre_turn_checkpoint: Option<CheckpointRecord>,
    mutated: bool,
}

/// Composable [`HarnessHook`] capturing a zero-interference shadow-git baseline
/// immediately before a Turn's first workspace-mutating tool executes (zero
/// subprocess overhead on read-only turns).
struct ShadowGitCheckpointHook {
    workspace: PathBuf,
    service: ShadowGitCheckpointService,
    turn_id: String,
    state: Mutex<ShadowCheckpointHookState>,
}

impl ShadowGitCheckpointHook {
    fn new(workspace: PathBuf, service: ShadowGitCheckpointService, turn_id: String) -> Self {
        Self {
            workspace,
            service,
            turn_id,
            state: Mutex::new(ShadowCheckpointHookState::default()),
        }
    }

    fn snapshot_state(&self) -> (Option<CheckpointRecord>, bool) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.pre_turn_checkpoint.clone(), guard.mutated)
    }
}

impl HarnessHook for ShadowGitCheckpointHook {
    /// Only workspace-mutating tools trigger a shadow-git checkpoint; read-only
    /// calls keep full streaming speculative parallelism (`false`).
    fn intercepts_readonly_speculation(&self) -> bool {
        false
    }

    fn before_tool(&self, _round: u32, call: &ToolCall) -> HookDecision {
        if !is_workspace_mutating_tool(&call.name) {
            return HookDecision::Continue;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.mutated {
            guard.mutated = true;
            if guard.pre_turn_checkpoint.is_none() && self.workspace.is_dir() {
                let label = format!("before-turn-{}", self.turn_id);
                if let Ok(rec) = self.service.capture_checkpoint(
                    &self.workspace,
                    &label,
                    Some(&self.turn_id),
                    true,
                ) {
                    guard.pre_turn_checkpoint = Some(rec);
                }
            }
        }
        HookDecision::Continue
    }
}

fn non_system_message_digests(messages: &[Message]) -> Vec<[u8; 32]> {
    messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| {
            let mut hasher = Sha256::new();
            let role_tag: u8 = match m.role {
                Role::System => 0,
                Role::User => 1,
                Role::Assistant => 2,
                Role::Tool => 3,
            };
            hasher.update([role_tag, u8::from(m.is_meta)]);
            hasher.update((m.content.len() as u64).to_be_bytes());
            hasher.update(m.content.as_bytes());
            if let Some(cid) = &m.tool_call_id {
                hasher.update(b"|tcid|");
                hasher.update(cid.as_bytes());
            }
            for call in &m.tool_calls {
                hasher.update(b"|tc|");
                hasher.update(call.id.as_bytes());
                hasher.update(b":");
                hasher.update(call.name.as_bytes());
                hasher.update(b":");
                hasher.update(call.arguments.as_bytes());
            }
            let out: [u8; 32] = hasher.finalize().into();
            out
        })
        .collect()
}

/// Build the canonical structured compaction prompt using
/// [`tofu_compaction::prompt::SUMMARY_SYSTEM_PROMPT`] and
/// [`tofu_compaction::prompt::format_messages_for_summary`], preserving every
/// tool call receipt, modified file path, error diagnostic, and user message
/// within `input_token_budget`.
pub fn build_structured_compaction_prompt(
    history: &[Message],
    conversation_id: &str,
    input_token_budget: u64,
) -> Vec<Message> {
    let serialized: Vec<Value> = history.iter().map(message_json).collect();
    let anchor_text = objective_anchor_index(&serialized)
        .and_then(|idx| serialized.get(idx))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_owned();
    let latest_user = history
        .iter()
        .rev()
        .find(|m| m.role == Role::User && !m.is_meta)
        .map(|m| m.content.trim().to_owned())
        .unwrap_or_default();
    let prior_receipt = extract_prior_receipt(&serialized).unwrap_or_default();
    let latest_conclusions = extract_latest_assistant_conclusions(&serialized);
    let formatted_ledger = build_continuity(&serialized, None, None, conversation_id)
        .ok()
        .map(|state| render_continuity(&state))
        .unwrap_or_default();

    let system = Message::text(Role::System, SUMMARY_SYSTEM_PROMPT);
    let effective_budget = input_token_budget.max(4_096);
    let mut char_budget = (effective_budget as usize).saturating_mul(3);
    loop {
        let (formatted_history, _, _) = format_messages_for_summary(&serialized, Some(char_budget));
        let user_content = build_summary_user_content(
            &anchor_text,
            &latest_user,
            &formatted_history,
            &formatted_ledger,
            &prior_receipt,
            &latest_conclusions,
        );
        let prompt = vec![system.clone(), Message::text(Role::User, user_content)];
        if estimate_messages_tokens(&prompt) <= effective_budget || char_budget <= 1_024 {
            return prompt;
        }
        char_budget /= 2;
    }
}

/// Deterministic structured fallback compactor backed by
/// `tofu_compaction::summary_evidence` & `l1_skeleton::extract_error_diagnostics_window`
/// used only when the summary provider is offline/unavailable. Preserves all
/// canonical headings (`Objective`, `Current Working State` with `Modified Files`,
/// `Errors & Blockers`, `Ruled Out / Dead Ends`, `Pending / Next Steps`) without
/// dropping tool outcomes, modified paths, or error diagnostics.
pub fn synthesize_structured_compaction_fallback(history: &[Message]) -> String {
    let serialized: Vec<Value> = history.iter().map(message_json).collect();
    let user_requests: Vec<&str> = history
        .iter()
        .filter(|m| m.role == Role::User && !m.is_meta && !m.content.trim().is_empty())
        .map(|m| m.content.trim())
        .collect();
    let objective = user_requests
        .last()
        .copied()
        .or_else(|| user_requests.first().copied())
        .unwrap_or("Continue active workspace task.");

    let mut tool_calls_by_id: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut modified_files: BTreeSet<String> = BTreeSet::new();
    let mut inspected_files: BTreeSet<String> = BTreeSet::new();
    let mut completed_items: Vec<String> = Vec::new();
    let mut errors_and_blockers: Vec<String> = Vec::new();
    let mut ruled_out: Vec<String> = Vec::new();

    let extract_paths = |args_json: &str| -> Vec<String> {
        let Ok(val) = serde_json::from_str::<Value>(args_json) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for key in [
            "path",
            "file_path",
            "filepath",
            "target_file",
            "destination",
            "to",
            "source",
            "from",
        ] {
            if let Some(p) = val
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(p.to_owned());
            }
        }
        if let Some(edits) = val.get("edits").and_then(Value::as_array) {
            for item in edits {
                if let Some(p) = item
                    .get("path")
                    .or_else(|| item.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    paths.push(p.to_owned());
                }
            }
        }
        paths
    };

    for msg in history {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                tool_calls_by_id.insert(
                    call.id.as_str(),
                    (call.name.as_str(), call.arguments.as_str()),
                );
            }
        }
    }

    for msg in history {
        if msg.role != Role::Tool {
            continue;
        }
        let cid = msg.tool_call_id.as_deref().unwrap_or("");
        let (tool_name, args_json) = tool_calls_by_id.get(cid).copied().unwrap_or(("tool", "{}"));
        let paths = extract_paths(args_json);
        let trimmed = msg.content.trim();
        let is_err = trimmed.starts_with("Error")
            || trimmed.starts_with("[Error")
            || trimmed.contains("[exit code:")
            || trimmed.contains("error[E")
            || trimmed.contains("FAILED")
            || trimmed.contains("panicked at");

        if !is_err {
            if is_workspace_mutating_tool(tool_name) && tool_name != "run_command" {
                for p in &paths {
                    modified_files.insert(p.clone());
                }
                if !paths.is_empty() {
                    completed_items.push(format!("`{tool_name}` updated {}", paths.join(", ")));
                }
            } else if tool_name == "read_file" {
                for p in &paths {
                    inspected_files.insert(p.clone());
                }
            } else if tool_name == "run_command" {
                let cmd_label = serde_json::from_str::<Value>(args_json)
                    .ok()
                    .and_then(|v| {
                        v.get("command")
                            .or_else(|| v.get("cmd"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "command".to_owned());
                completed_items.push(format!("`run_command` succeeded: `{cmd_label}`"));
            }
        } else {
            let diag = extract_error_diagnostics_window(&msg.content, DIAGNOSTICS_MAX_BYTES);
            let detail = if !diag.is_empty() {
                diag
            } else {
                trimmed.lines().take(6).collect::<Vec<_>>().join(" | ")
            };
            let scope = if !paths.is_empty() {
                format!(" on {}", paths.join(", "))
            } else if tool_name == "run_command" {
                serde_json::from_str::<Value>(args_json)
                    .ok()
                    .and_then(|v| {
                        v.get("command")
                            .or_else(|| v.get("cmd"))
                            .and_then(Value::as_str)
                            .map(|c| format!(" (`{c}`)"))
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            errors_and_blockers.push(format!("`{tool_name}`{scope} (call `{cid}`): {detail}"));
            ruled_out.push(format!(
                "Invocation `{tool_name}`{scope} failed with observed diagnostic above; do not blindly retry unchanged."
            ));
        }
    }

    let latest_conclusion = extract_latest_assistant_conclusions(&serialized);
    let mut out = String::new();
    out.push_str("### Objective\n");
    out.push_str(objective);
    out.push_str("\n\n### Binding Constraints & Decisions\n");
    if user_requests.len() > 1 {
        for req in user_requests.iter().take(user_requests.len() - 1) {
            out.push_str("- Prior user request: ");
            out.push_str(&req.replace('\n', " "));
            out.push('\n');
        }
    }
    out.push_str("\n### Completed & Verified\n");
    for item in &completed_items {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
    }
    if !latest_conclusion.is_empty() {
        out.push_str("- Latest assistant conclusion: ");
        out.push_str(&latest_conclusion);
        out.push('\n');
    }
    out.push_str("\n### Current Working State\n");
    if !modified_files.is_empty() {
        out.push_str("- Modified Files:\n");
        for p in &modified_files {
            out.push_str(&format!("  - `{p}`\n"));
        }
    }
    let read_only_files: Vec<&String> = inspected_files
        .iter()
        .filter(|p| !modified_files.contains(*p))
        .collect();
    if !read_only_files.is_empty() {
        out.push_str("- Inspected Files:\n");
        for p in read_only_files {
            out.push_str(&format!("  - `{p}`\n"));
        }
    }
    out.push_str("\n### Errors & Blockers\n");
    for err in &errors_and_blockers {
        out.push_str("- ");
        out.push_str(err);
        out.push('\n');
    }
    out.push_str("\n### Ruled Out / Dead Ends\n");
    for dead in &ruled_out {
        out.push_str("- ");
        out.push_str(dead);
        out.push('\n');
    }
    out.push_str("\n### Pending / Next Steps\n");
    if !errors_and_blockers.is_empty() {
        out.push_str("- Resolve the errors listed under Errors & Blockers and re-verify.\n");
    } else {
        out.push_str("- Continue from the Current Working State toward the Objective.\n");
    }
    out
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
/// `ScratchArtifactOffloader`, `InMemoryContextLedgerPort`, `ShadowGitCheckpointService`,
/// and `ToolProfile` surfaces with zero daemon or DB.
pub struct AgentRunner {
    config: StandaloneRunConfig,
    read_tracker: Arc<Mutex<ReadFileTracker>>,
    ledger: Arc<InMemoryContextLedgerPort>,
    last_committed_digests: Mutex<Vec<[u8; 32]>>,
}

impl AgentRunner {
    pub fn new(config: StandaloneRunConfig) -> Self {
        let initial_ledger_cfg = LedgerStorageConfig::select_for_model(
            config.context_window,
            config.max_tokens,
            0,
            None,
            None,
            0,
            false,
            true,
            Some(&config.model),
            Some(&config.provider_id),
        );
        Self {
            config,
            read_tracker: Arc::new(Mutex::new(ReadFileTracker::default())),
            ledger: Arc::new(InMemoryContextLedgerPort::new(initial_ledger_cfg)),
            last_committed_digests: Mutex::new(Vec::new()),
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

    pub fn clear_read_tracker(&self) {
        if let Ok(mut tracker) = self.read_tracker.lock() {
            *tracker = ReadFileTracker::default();
        }
    }

    pub fn context_ledger(&self) -> Arc<InMemoryContextLedgerPort> {
        Arc::clone(&self.ledger)
    }

    pub fn ledger_frame(&self) -> LedgerFrame {
        LedgerFrame {
            owner_user_id: self.config.owner_user_id,
            conversation_id: self.config.conversation_id.clone(),
            frame_id: 0,
        }
    }

    /// Reset the in-memory L1 context ledger frame (call after `/clear`,
    /// `/tree`, `/rewind`, or `/compact` so the next turn backfills the active
    /// branch cleanly).
    pub fn reset_context_ledger(&self) {
        self.ledger.reset_frame(&self.ledger_frame());
        if let Ok(mut digests) = self.last_committed_digests.lock() {
            digests.clear();
        }
    }

    /// Reusable shadow-git checkpoint service bound to this runner's store root.
    pub fn checkpoint_service(&self) -> ShadowGitCheckpointService {
        ShadowGitCheckpointService::new(self.config.checkpoint_store_root.clone())
    }

    /// Resolve effective physical context window for the active model.
    pub fn resolved_context_window(&self) -> u64 {
        self.config.context_window.unwrap_or_else(|| {
            let state = tofu_model_routing::model_info::ModelInfoState::default();
            tofu_model_routing::model_info::op_static_context_profile(
                &state,
                &json!({"model": &self.config.model}),
            )
            .ok()
            .and_then(|v| v.get("window").and_then(Value::as_u64))
            .filter(|&w| w > 0)
            .unwrap_or(200_000)
        })
    }

    /// Compact `history` through the canonical `tofu-compaction` structured
    /// summary pipeline (`SUMMARY_SYSTEM_PROMPT`), falling back to lossless
    /// evidence synthesis only if the provider is unreachable (never when
    /// cancelled by the user).
    pub fn compact_history(
        &self,
        history: &[Message],
        cancel: &CancelToken,
    ) -> Result<StructuredCompactionResult, String> {
        if history.is_empty() {
            return Err("nothing to compact".to_owned());
        }
        if cancel.is_cancelled() {
            return Err("compaction cancelled".to_owned());
        }
        let tokens_before = estimate_messages_tokens(history);
        let context_window = self.resolved_context_window();
        let summary_max = SUMMARY_MAX_TOKENS.max(512) as u64;
        let input_budget = context_window.saturating_sub(summary_max.min(context_window / 2));
        let prompt =
            build_structured_compaction_prompt(history, &self.config.conversation_id, input_budget);

        let wire_model_id = self
            .config
            .wire_model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let transport = shared_standalone_transport()?;
        let target = WireEndpointTarget {
            wire_model_id,
            base_url: self.config.provider_url.clone(),
            api_key: self.config.api_key.clone(),
            protocol: self.config.protocol,
            extra_headers: self.config.extra_headers.clone(),
            inference_profile: None,
            max_tokens: summary_max,
            provider_id: self.config.provider_id.clone(),
            ..WireEndpointTarget::default()
        };
        let mut routes: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
        routes.insert(self.config.model.clone(), vec![target]);
        let provider = ResilientStreamingProvider {
            routes,
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: format!("{}-compact", self.config.task_id),
            working_dir: self.config.workspace.to_string_lossy().into_owned(),
            trace_id: format!("{}-compact", self.config.task_id),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
        };

        let req = ProviderRequest::new(self.config.model.clone(), prompt, 1, false);
        let outcome = provider.stream(&req, &mut |_| {}, cancel);
        if cancel.is_cancelled() {
            return Err("compaction cancelled".to_owned());
        }
        let (summary, used_fallback) = match summary_verdict(&outcome) {
            Ok(raw) => {
                let cleaned = strip_analysis(&raw).trim().to_owned();
                if cleaned.is_empty() {
                    (synthesize_structured_compaction_fallback(history), true)
                } else {
                    (cleaned, false)
                }
            }
            Err(_) => (synthesize_structured_compaction_fallback(history), true),
        };
        let tokens_after = estimate_text_tokens(&summary);
        self.reset_context_ledger();
        Ok(StructuredCompactionResult {
            summary,
            dropped_messages: history.len(),
            tokens_before,
            tokens_after,
            used_fallback,
        })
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
            ledger_active: true,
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
        let vision_enabled = self
            .config
            .supports_vision
            .unwrap_or_else(|| model_supports_vision(&self.config.model, target_profile.as_ref()));
        if let Ok(mut tracker) = self.read_tracker.lock() {
            tracker.set_vision_enabled(vision_enabled);
            tracker.clear_staged_images();
        }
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

        let mut inner_tools = ProductionToolPort::new(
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
            inner_tools.read_only_roots = self.config.read_only_roots.clone();
        }
        if self.config.sandbox_mode.allows_full_filesystem() {
            let fs_root = PathBuf::from("/");
            if !inner_tools.extra_workspace_roots.contains(&fs_root) {
                inner_tools.extra_workspace_roots.push(fs_root);
            }
        }
        if let Some(cmd_timeout) = self.config.default_command_timeout {
            inner_tools.default_command_timeout = Some(cmd_timeout);
        }
        inner_tools.seed_read_paths_from_messages(&messages);

        let ledger_frame = self.ledger_frame();
        let initial_compaction_gen = self.ledger.compaction_generation();
        let tools = StandaloneLedgerToolPort {
            inner: inner_tools,
            ledger: Arc::clone(&self.ledger),
            read_tracker: Arc::clone(&self.read_tracker),
            frame: ledger_frame.clone(),
            seen_compaction_gen: AtomicU64::new(initial_compaction_gen),
        };

        let store = MemoryStore::new();
        let redactor = ExactValueRedactor::default();
        let null_sink = NullEventSink;
        let sink: &dyn EventSink = event_sink.unwrap_or(&null_sink);
        let offloader = ScratchArtifactOffloader::new(self.config.scratch_dir.clone());

        let context_window = self.resolved_context_window();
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

        let system_prompt_tokens = messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| estimate_text_tokens(&m.content))
            .sum::<u64>();
        let fixed_overhead = budget
            .tool_schema_tokens
            .saturating_add(system_prompt_tokens);
        let ledger_cfg = LedgerStorageConfig::select_for_model(
            Some(context_window),
            self.config.max_tokens,
            fixed_overhead,
            None,
            None,
            0,
            false,
            !wire_tools.is_empty(),
            Some(&self.config.model),
            Some(&self.config.provider_id),
        );
        self.ledger.update_config(ledger_cfg);

        // Preserve warm L0 KV-cache continuity on normal multi-turn extension;
        // reset the in-memory ledger frame automatically if the caller branched,
        // rewound, cleared, or compacted history.
        let incoming_digests = non_system_message_digests(&messages);
        {
            let prev = self
                .last_committed_digests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let continues_prefix = !prev.is_empty()
                && incoming_digests.len() >= prev.len()
                && incoming_digests[..prev.len()] == prev[..];
            if !continues_prefix {
                self.ledger.reset_frame(&ledger_frame);
            }
        }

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

        let checkpoint_service = self.checkpoint_service();
        let checkpoint_hook = self.config.auto_checkpoint.then(|| {
            Arc::new(ShadowGitCheckpointHook::new(
                self.config.workspace.clone(),
                checkpoint_service.clone(),
                self.config.task_id.clone(),
            ))
        });

        let mut runtime = RuntimeOptions {
            context_budget: Some(budget),
            artifact_offloader: Some(&offloader as &dyn ArtifactOffloadPort),
            approval_gate,
            tool_schemas: Some(&tool_schemas_hash),
            enable_tool_input_repair: true,
            enable_streaming_tool_exec: true,
            emit_round_usage: true,
            ledger: Some(LedgerBinding {
                port: self.ledger.as_ref() as &dyn ContextLedgerPort,
                worker: Some(self.ledger.as_ref() as &dyn CompactionWorkerPort),
                conversation_id: self.config.conversation_id.clone(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        };
        if let Some(hook) = checkpoint_hook.as_ref() {
            runtime = runtime.with_hook(Arc::clone(hook) as Arc<dyn HarnessHook>);
        }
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
        {
            let mut prev = self
                .last_committed_digests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *prev = non_system_message_digests(&outcome.messages);
        }

        let (pre_turn_checkpoint, workspace_checkpoint) = match checkpoint_hook {
            Some(hook) => {
                let (pre_cp, mutated) = hook.snapshot_state();
                let post_cp = if mutated && self.config.workspace.is_dir() {
                    let label = format!("after-turn-{}", self.config.task_id);
                    checkpoint_service
                        .capture_checkpoint(
                            &self.config.workspace,
                            &label,
                            Some(&self.config.task_id),
                            true,
                        )
                        .ok()
                } else {
                    None
                };
                (pre_cp, post_cp)
            }
            None => (None, None),
        };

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
            pre_turn_checkpoint,
            workspace_checkpoint,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn temp_workspace(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-agent-runner-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    fn spawn_mock_openai(
        responses: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock");
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_bg = Arc::clone(&captured);
        let handle = thread::spawn(move || {
            for body_sse in responses {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end;
                loop {
                    let n = stream.read(&mut buf).expect("read header");
                    if n == 0 {
                        header_end = raw.len();
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let headers = String::from_utf8_lossy(&raw[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut buf).expect("read body");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req_json: Value =
                    serde_json::from_slice(&raw[header_end..]).unwrap_or_else(|_| Value::Null);
                captured_bg.lock().unwrap().push(req_json);

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body_sse}"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/v1"), captured, handle)
    }

    fn sse_tool_call(id: &str, name: &str, args: &Value) -> String {
        let c1 = json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string()
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let c2 = json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    }

    fn sse_final_text(text: &str) -> String {
        let c1 = json!({
            "id": "chatcmpl-final",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": text},
                "finish_reason": null
            }]
        });
        let c2 = json!({
            "id": "chatcmpl-final",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    }

    #[test]
    fn in_memory_context_ledger_seals_soft_seal_tickets_and_adopts_episodes() {
        let cfg = LedgerStorageConfig {
            b_hist_tokens: 4096,
            policy: "coding_react".to_owned(),
        };
        let ledger = InMemoryContextLedgerPort::new(cfg);
        let frame = LedgerFrame {
            owner_user_id: 1,
            conversation_id: "conv-seal-unit".into(),
            frame_id: 0,
        };

        // Append enough TurnGroups with tool payloads so L0 sweeps into L1 and
        // emits a soft_seal_ticket, then verify CompactionWorkerPort seals it.
        let mut saw_ticket = false;
        for step in 1..=24u32 {
            let big_body = format!(
                "step-{step:02}: inspected src/module_{step:02}.rs with diagnostic payload {}",
                "alpha_beta_gamma ".repeat(65)
            );
            let spans = vec![
                json!({
                    "role": "assistant",
                    "content_text": format!("Checking module_{step:02}.rs"),
                    "tool_calls": [{
                        "id": format!("call_{step}"),
                        "name": "read_file",
                        "arguments_json": format!("{{\"path\":\"src/module_{step:02}.rs\"}}")
                    }]
                }),
                json!({
                    "role": "tool_result",
                    "tool_call_id": format!("call_{step}"),
                    "tool_name": "read_file",
                    "is_error": false,
                    "content_text": big_body
                }),
            ];
            let tickets = ledger
                .append_round_group(&frame, &format!("att:r{step}"), &spans)
                .expect("append group");
            if let Some(ticket) = tickets.soft_seal.as_ref() {
                saw_ticket = true;
                assert!(
                    ledger.enqueue_soft_episode(&frame, ticket),
                    "enqueue_soft_episode must seal soft_seal_ticket cleanly"
                );
            }
            if let Some(era_ticket) = tickets.era_rollup.as_ref() {
                assert!(ledger.enqueue_era_rollup(&frame, era_ticket));
            }
        }

        assert!(saw_ticket, "expected at least one soft_seal_ticket to fire");
        assert!(
            ledger.sealed_episodes_count() >= 1,
            "expected sealed episodes >= 1, got {}",
            ledger.sealed_episodes_count()
        );
        let meta = ledger.frame_meta(&frame).expect("frame meta");
        assert!(meta.latest_episode_id >= 1, "meta={meta:?}");
        assert!(meta.latest_sealed_seq > 0, "meta={meta:?}");
        assert!(
            meta.projected_sealed_seq > 0,
            "subsequent sweeps must adopt staged sealed episodes into projected_sealed_seq: {meta:?}"
        );
        // Lossless recall_span still retrieves archived original span text.
        let recalled = ledger
            .recall_span(&frame, &json!({"seq_start": 1, "seq_end": 2}))
            .expect("recall archived span");
        assert!(
            recalled.contains("module_01.rs"),
            "recall_span must retain lossless original span text: {recalled}"
        );
    }

    #[test]
    fn agent_runner_wires_l1_ledger_sealing_worker_end_to_end() {
        let ws = temp_workspace("ledger-seal-e2e");
        // Write 14 distinct files so each read_file round produces fresh un-deduped
        // spans that cross the tight context window's L0 high-water mark and emit
        // soft_seal_tickets inside `AgentRunner::run_turn`.
        let mut responses = Vec::new();
        for i in 1..=14usize {
            let fname = format!("mod_{i:02}.txt");
            let content = format!(
                "file {fname} header\n{}",
                (0..40)
                    .map(|line| format!("line_{i:02}_{line:02} = compute_metric_{i}({line});\n"))
                    .collect::<String>()
            );
            std::fs::write(ws.join(&fname), content).unwrap();
            responses.push(sse_tool_call(
                &format!("call_read_{i}"),
                "read_file",
                &json!({"path": fname}),
            ));
        }
        responses.push(sse_final_text("All modules inspected."));

        let (base_url, _captured, server) = spawn_mock_openai(responses);
        let mut cfg =
            StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
        cfg.context_window = Some(8_192);
        cfg.max_tokens = 1_024;
        cfg.auto_checkpoint = false;

        let runner = AgentRunner::new(cfg);
        let cancel = CancelToken::new();
        let result = runner
            .run_turn(
                &[Message::text(Role::User, "Inspect all 14 modules")],
                None,
                None,
                &cancel,
            )
            .expect("agent turn succeeds");
        server.join().unwrap();

        assert_eq!(result.output, "All modules inspected.");
        let frame = runner.ledger_frame();
        let meta = runner
            .context_ledger()
            .frame_meta(&frame)
            .expect("ledger frame meta");
        assert!(
            runner.context_ledger().sealed_episodes_count() >= 1
                || meta.latest_episode_id >= 1,
            "AgentRunner must wire CompactionWorkerPort so L1 spans actually seal (sealed={}, meta={meta:?})",
            runner.context_ledger().sealed_episodes_count()
        );
        assert!(meta.latest_sealed_seq > 0, "meta={meta:?}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn agent_runner_read_file_vision_attaches_image_for_vision_model_and_omits_for_text_only() {
        let ws = temp_workspace("vision-e2e");
        // Valid 1x1 PNG bytes.
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
            .unwrap();
        std::fs::write(ws.join("chart.png"), &png_bytes).unwrap();

        // 1. Vision-capable model (`gpt-5.4`) receives `image_url` data URI on Round 2.
        let (url_vis, cap_vis, srv_vis) = spawn_mock_openai(vec![
            sse_tool_call("c_img_1", "read_file", &json!({"path": "chart.png"})),
            sse_final_text("Saw the 1x1 PNG."),
        ]);
        let mut cfg_vis =
            StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), url_vis, "sk-test".into());
        cfg_vis.auto_checkpoint = false;
        let runner_vis = AgentRunner::new(cfg_vis);
        let cancel = CancelToken::new();
        let res_vis = runner_vis
            .run_turn(
                &[Message::text(Role::User, "Read chart.png")],
                None,
                None,
                &cancel,
            )
            .expect("vision turn succeeds");
        srv_vis.join().unwrap();
        assert_eq!(res_vis.output, "Saw the 1x1 PNG.");
        let reqs_vis = cap_vis.lock().unwrap();
        assert_eq!(reqs_vis.len(), 2);
        let round2_wire = reqs_vis[1].to_string();
        assert!(
            round2_wire.contains("data:image/png;base64,") && round2_wire.contains("\"image_url\""),
            "vision model must receive multimodal image_url block on Round 2: {round2_wire}"
        );

        // 2. Text-only model (`deepseek-v4.1-flash`) receives clean metadata without `image_url`.
        let (url_txt, cap_txt, srv_txt) = spawn_mock_openai(vec![
            sse_tool_call("c_img_2", "read_file", &json!({"path": "chart.png"})),
            sse_final_text("Checked metadata."),
        ]);
        let mut cfg_txt = StandaloneRunConfig::new(
            ws.clone(),
            "deepseek-v4.1-flash".into(),
            url_txt,
            "sk-test".into(),
        );
        cfg_txt.auto_checkpoint = false;
        let runner_txt = AgentRunner::new(cfg_txt);
        let res_txt = runner_txt
            .run_turn(
                &[Message::text(Role::User, "Read chart.png")],
                None,
                None,
                &cancel,
            )
            .expect("text-only turn succeeds");
        srv_txt.join().unwrap();
        assert_eq!(res_txt.output, "Checked metadata.");
        let reqs_txt = cap_txt.lock().unwrap();
        assert_eq!(reqs_txt.len(), 2);
        let round2_txt_wire = reqs_txt[1].to_string();
        assert!(
            !round2_txt_wire.contains("data:image/png;base64,")
                && !round2_txt_wire.contains("\"image_url\""),
            "text-only model must NOT receive multimodal image_url blocks: {round2_txt_wire}"
        );
        assert!(
            round2_txt_wire.contains("image/png") && round2_txt_wire.contains("1x1"),
            "text-only model must receive clean image metadata: {round2_txt_wire}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn agent_runner_minimal_profile_injects_static_cwd_and_preserves_prefix() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-cwd-layer1-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = StandaloneRunConfig::new(
            ws.clone(),
            "muse-ember-1.1".into(),
            "http://127.0.0.1:1/v1".into(),
            "sk-test".into(),
        );
        let runner = AgentRunner::new(cfg);
        let (_, _, sys1) = runner.build_surface_and_system_prompt();
        let (_, _, sys2) = runner.build_surface_and_system_prompt();
        let sys1 = sys1.expect("minimal profile system prompt");
        let sys2 = sys2.expect("minimal profile system prompt");
        assert_eq!(
            sys1, sys2,
            "Turn-1 and Turn-2+ Layer-1 must stay byte-identical"
        );
        let expected_cwd = format!("<cwd>\n{}\n</cwd>", ws.to_string_lossy());
        assert!(
            sys1.contains(&expected_cwd),
            "lean coding Layer-1 must carry static <cwd> block: {sys1}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }
}
