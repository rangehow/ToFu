//! Single authoritative `AgentRunner` and unified Turn assembly helpers.
//!
//! Eliminates the split assembly roots between:
//! 1. Resident worker (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`)
//! 2. In-process server host (`packages/tofu-server/src/execution_host/storage.rs`)
//! 3. Standalone headless CLI (`tofu run` / `tofu chat`) & `/api/v4/agent/run`
//!
//! All three paths share one Layer-1 KV-cache-immutable system prompt builder
//! (with per-compaction-epoch snapshot freeze), one Layer-4 meta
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
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::checkpoint::message_json;
use super::compaction::summary_verdict;
use super::context::{
    estimate_messages_tokens, estimate_text_tokens, ArtifactOffloadPort, ContextBudgetConfig,
    ScratchArtifactOffloader,
};
use super::hooks_declarative::{DeclarativeHookConfig, DeclarativeHookRunner};
use super::jsonl_session::{export_atif_trajectory_with_options, AtifExportOptions};
use super::ledger_runtime::LedgerStorageConfig;
use super::memory_distill::{distill_compaction_lessons, distill_turn_lessons, DistillationReport};
use super::memory_index::{
    build_minimal_layer1_instructions, build_stable_turn1_context,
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
use super::tools::mcp::McpHostClient;
use super::tools::pty_session::PtySessionManager;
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
/// prompt prefix keyed canonically by `u{owner}:{conversation_id}:p{profile}`
/// (compaction-invariant; legacy `:ep{compaction_epoch}:` keys are read-only
/// fallbacks, see [`layer1_snapshot_candidate_keys`]) so Turn 2..N stay
/// byte-identical even when `.tofu/memory/INDEX.md`, paired devices, or the
/// message history compact mid-session.
pub const LAYER1_PREFIX_SNAPSHOT_NAMESPACE: &str = "session_layer1_prefix_v1";

/// Unified default `max_tokens` ceiling shared by `AgentRunner` (`tofu run`),
/// `/api/v4/agent/run`, and headless `/api/v4/conversations` turns.
pub use tofu_contracts::conversation_supervision::DEFAULT_HEADLESS_MAX_TOKENS;

/// Default per-round `max_tokens` ceiling when omitted from a Turn's config.
///
/// Headless turns (`presentationSurface == "headless"`), lean coding profiles
/// (`minimal` / `coding`), delegated Workers (`TaskWorkerL2`), and Lead /
/// coordination roles (`GlobalRouterL0`, `AttendedCoordinator`,
/// `ProjectCoordinatorL1`, `Watchdog`) default to [`DEFAULT_HEADLESS_MAX_TOKENS`]
/// (`16_384`) so large `write_file`/`edit_file`/`execute` payloads never
/// truncate mid-JSON, clamped to any explicit smaller `max_output_tokens`
/// ceiling present in `config`. Ordinary interactive chats without an explicit
/// ceiling retain `4096` so compact-context fixtures stay admitted.
pub fn default_turn_max_tokens(config: &Map<String, Value>) -> u64 {
    let is_headless = config
        .get("presentationSurface")
        .or_else(|| config.get("presentation_surface"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("headless"));
    let role = SessionRole::resolve_from_config(config, None, 0);
    let elevated_role = matches!(
        role,
        SessionRole::TaskWorkerL2
            | SessionRole::GlobalRouterL0
            | SessionRole::AttendedCoordinator
            | SessionRole::ProjectCoordinatorL1
            | SessionRole::Watchdog
    );
    let floor = if is_headless
        || elevated_role
        || ToolProfile::from_config(config).is_lean_coding()
        || super::tools::surface::has_coding_context(config)
    {
        DEFAULT_HEADLESS_MAX_TOKENS
    } else {
        4096
    };
    let explicit_model_cap = config
        .get("maxOutputTokens")
        .or_else(|| config.get("max_output_tokens"))
        .and_then(Value::as_u64)
        .filter(|&cap| cap > 0);
    match explicit_model_cap {
        Some(cap) => floor.min(cap),
        None => floor,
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
    /// Optional prefetched result of `session_layer1_prefix_v1` lookup (`Some(Some((key, ctx)))`
    /// on hit, `Some(None)` on confirmed miss, `None` when not prefetched).
    pub preloaded_layer1_snapshot: Option<Option<(String, String)>>,
}

/// Prefetch the frozen Layer-1 static context snapshot in a single batched
/// `query_many` storage roundtrip so callers can both skip serial `record.get`
/// RPCs and avoid computing Turn-1 static/resource context on Turn 2+ hits.
pub fn prefetch_layer1_snapshot(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    profile: ToolProfile,
) -> Option<(String, String)> {
    if conversation_id.is_empty() {
        return None;
    }
    let keys =
        layer1_snapshot_candidate_keys(owner_user_id, conversation_id, compaction_epoch, profile);
    let reqs: Vec<(String, Option<Map<String, Value>>)> = keys
        .iter()
        .map(|key| {
            (
                "record.get".to_owned(),
                json!({
                    "namespace": LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                    "key": key,
                })
                .as_object()
                .cloned(),
            )
        })
        .collect();
    let results = client.query_many(&reqs, None);
    for (key, res) in keys.into_iter().zip(results) {
        if let Some(ctx) = res.ok().filter(|row| !row.is_null()).and_then(|row| {
            row.pointer("/value/context")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }) {
            return Some((key, ctx));
        }
    }
    None
}

/// Candidate storage keys for the frozen Layer-1 static context snapshot, in
/// deterministic lookup order:
///
/// 1. Canonical compaction-invariant `u{owner}:{conversation_id}:p{profile}`.
///    Compaction rewrites message history only, so the stable system header
///    must stay byte-identical across an epoch change.
/// 2. Legacy `u{owner}:{conversation_id}:ep{compaction_epoch}:p{profile}` for
///    the caller's current epoch (written by earlier builds). Preferring it
///    over `ep0` keeps continuity with the snapshot most recently sent when
///    an epoch-scoped snapshot exists.
/// 3. Legacy `ep0` (`u{owner}:{conversation_id}:ep0:p{profile}`), the Turn-1
///    origin snapshot, as the final fallback for non-zero epochs.
///
/// Intermediate legacy epochs (`epK` for `0 < K != compaction_epoch`) are not
/// probed: no durable writer persists `_compactionEpoch` today (it is read-only
/// and always `0`), so only `ep0` can exist in practice, and probing an
/// unbounded epoch set would add storage round trips for legacy data that the
/// old writer never produced with a later epoch.
pub fn layer1_snapshot_candidate_keys(
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    profile: ToolProfile,
) -> Vec<String> {
    let mut keys = Vec::with_capacity(3);
    keys.push(format!(
        "u{owner_user_id}:{conversation_id}:p{}",
        profile.as_str()
    ));
    let legacy_epoch = format!(
        "u{owner_user_id}:{conversation_id}:ep{compaction_epoch}:p{}",
        profile.as_str()
    );
    if !keys.contains(&legacy_epoch) {
        keys.push(legacy_epoch);
    }
    if compaction_epoch != 0 {
        let legacy_ep0 = format!(
            "u{owner_user_id}:{conversation_id}:ep0:p{}",
            profile.as_str()
        );
        if !keys.contains(&legacy_ep0) {
            keys.push(legacy_ep0);
        }
    }
    keys
}

/// Pure-filesystem git HEAD summary (`branch=<name>` or `head=<sha12> (detached)`)
/// resolved without spawning a subprocess. Handles both normal `.git/HEAD`
/// directories and git worktree `.git` pointer files (`gitdir: ...`).
pub fn read_workspace_git_head_summary(workspace: &Path) -> Option<String> {
    const MAX_GIT_POINTER_BYTES: usize = 4096;
    const MAX_GIT_HEAD_BYTES: usize = 512;

    let mut cursor = Some(workspace);
    let mut git_dir: Option<PathBuf> = None;
    for _ in 0..64 {
        let dir = cursor?;
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            git_dir = Some(dot_git);
            break;
        }
        if dot_git.is_file() {
            if let Ok(raw) =
                read_regular_nofollow_to_string_bounded(&dot_git, MAX_GIT_POINTER_BYTES)
            {
                if let Some(target) = raw.lines().next().and_then(|l| {
                    l.trim()
                        .strip_prefix("gitdir:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                }) {
                    let resolved = Path::new(target);
                    git_dir = Some(if resolved.is_absolute() {
                        resolved.to_path_buf()
                    } else {
                        dir.join(resolved)
                    });
                    break;
                }
            }
        }
        cursor = dir.parent();
    }
    let head_path = git_dir?.join("HEAD");
    let raw_head = read_regular_nofollow_to_string_bounded(&head_path, MAX_GIT_HEAD_BYTES).ok()?;
    let line = raw_head.lines().next()?.trim();
    if let Some(branch) = line.strip_prefix("ref: refs/heads/") {
        let branch = branch.trim();
        return (!branch.is_empty()).then(|| format!("branch={branch}"));
    }
    if let Some(ref_name) = line.strip_prefix("ref: ") {
        let ref_name = ref_name.trim();
        return (!ref_name.is_empty()).then(|| format!("ref={ref_name}"));
    }
    if line.len() >= 12 && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("head={} (detached)", &line[..12]));
    }
    None
}

/// Assemble the single canonical, KV-cache-immutable Layer-1 `Role::System`
/// prompt string for a Turn.
///
/// When a durable storage authority and non-empty `conversation_id` are bound,
/// Turn 1's assembled static context snapshot (`AGENTS.md`, `.tofu/memory/{RULES,INDEX}.md`,
/// `skills_index`, `[Available User Resources]`) is frozen once in
/// `session_layer1_prefix_v1` per `(owner, conversation_id, profile)` and
/// reused verbatim on Turn 2..N — across compaction epochs too — so mid-session
/// mutations to `INDEX.md`, paired devices, or history compaction NEVER break
/// the stable upstream KV-cache prefix.
/// `compaction_epoch` is only used to locate legacy epoch-scoped fallback
/// snapshots; it is never part of the canonical key. Note the durable paths
/// (`execute_job.rs`, `execution_host/storage.rs`) read `_compactionEpoch` but
/// no code currently writes it, so durable epochs are `0` and the invariant is
/// exercised by the standalone `AgentRunner` ledger-generation path when it
/// advances or when a caller supplies a non-zero epoch.
pub fn assemble_layer1_system_prompt(input: &Layer1AssemblyInput<'_>) -> Option<String> {
    let base_prompt = compose_system_prompt(input.role, input.config, None, &[]);

    let snapshot_keys = (!input.conversation_id.is_empty()).then(|| {
        layer1_snapshot_candidate_keys(
            input.owner_user_id,
            input.conversation_id,
            input.compaction_epoch,
            input.profile,
        )
    });
    let snapshot_key = snapshot_keys.as_ref().map(|keys| keys[0].clone());

    // 1. Check frozen Turn-1 static context snapshot for Turn 2+ KV-cache stability.
    let frozen_static_ctx = if let Some(ref preloaded) = input.preloaded_layer1_snapshot {
        preloaded.clone()
    } else {
        match (input.storage_client, snapshot_keys.as_deref()) {
            (Some(client), Some(keys)) => {
                let reqs: Vec<(String, Option<Map<String, Value>>)> = keys
                    .iter()
                    .map(|key| {
                        (
                            "record.get".to_owned(),
                            json!({
                                "namespace": LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                                "key": key,
                            })
                            .as_object()
                            .cloned(),
                        )
                    })
                    .collect();
                let mut hit: Option<(String, String)> = None;
                for (key, res) in keys.iter().zip(client.query_many(&reqs, None)) {
                    if let Some(ctx) = res.ok().filter(|row| !row.is_null()).and_then(|row| {
                        row.pointer("/value/context")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }) {
                        hit = Some((key.clone(), ctx));
                        break;
                    }
                }
                hit
            }
            _ => None,
        }
    };

    let static_ctx_block = if let Some((hit_key, frozen)) = frozen_static_ctx {
        if let (Some(client), Some(canonical)) = (input.storage_client, snapshot_key.as_deref()) {
            // Promote a legacy epoch-scoped snapshot to the canonical
            // compaction-invariant key so later turns need one lookup.
            if hit_key != canonical && !frozen.is_empty() {
                let put_p = json!({
                    "namespace": LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                    "key": canonical,
                    "value": {
                        "version": 1,
                        "context": frozen,
                    },
                    "expected_version": 0,
                });
                let cmd_id = layer1_prefix_command_id(
                    input.attempt_id,
                    input.compaction_epoch,
                    canonical,
                    &frozen,
                );
                let _ = client.command("record.put", put_p.as_object(), Some(&cmd_id), None);
            }
        }
        (!frozen.is_empty()).then_some(frozen)
    } else {
        let stable_ctx = match input.precomputed_stable_ctx.clone() {
            Some(pre) => Some(pre),
            None if input.profile == ToolProfile::MinimalCoding => {
                // Hermetic MinimalCoding includes ONLY static workspace
                // instructions (`AGENTS.md`), zero `.tofu/memory/` or skills bloat.
                build_minimal_layer1_instructions(input.workspace)
            }
            None => {
                build_stable_turn1_context(input.data_root, input.workspace, input.owner_user_id)
            }
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(ws) = input.workspace {
            let display = ws.to_string_lossy();
            if !display.is_empty() {
                let contains_cwd =
                    |text: &str| text.contains("<cwd>") && text.contains(display.as_ref());
                let already_present = base_prompt.as_deref().is_some_and(contains_cwd)
                    || stable_ctx.as_deref().is_some_and(contains_cwd);
                if !already_present {
                    parts.push(format!("<cwd>\n{display}\n</cwd>"));
                }
            }
            if input.profile != ToolProfile::MinimalCoding {
                if let Some(git_summary) = read_workspace_git_head_summary(ws) {
                    let already_git = base_prompt
                        .as_deref()
                        .is_some_and(|t| t.contains("<workspace_git>"))
                        || stable_ctx
                            .as_deref()
                            .is_some_and(|t| t.contains("<workspace_git>"));
                    if !already_git {
                        parts.push(format!("<workspace_git>\n{git_summary}\n</workspace_git>"));
                    }
                }
            }
        }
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
                let cmd_id = layer1_prefix_command_id(
                    input.attempt_id,
                    input.compaction_epoch,
                    key,
                    &joined,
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

/// Deterministic idempotency `command_id` for storing a frozen Layer-1 prefix
/// snapshot. Incorporates the payload digest `(snapshot_key, context_payload)`
/// so distinct profiles or content payloads under the same `(attempt_id, epoch)`
/// never collide on idempotency replay.
pub fn layer1_prefix_command_id(
    attempt_id: &str,
    compaction_epoch: i64,
    snapshot_key: &str,
    context_payload: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(snapshot_key.as_bytes());
    hasher.update([0u8]);
    hasher.update(context_payload.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!(
        "layer1-prefix:{attempt_id}:{compaction_epoch}:{}",
        &digest[..16]
    )
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Compute exact compact JSON byte length without allocating a temporary `String`.
pub fn json_serialized_byte_len<T: serde::Serialize>(value: &T) -> usize {
    let mut counter = CountingWriter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

/// Pre-built Turn-1 wire tools, wire extras, and frozen Layer-1 system prompt
/// shared between pre-turn telemetry (`tofu run --mode json`) and execution so
/// surface assembly happens strictly once.
#[derive(Debug, Clone)]
pub struct PreparedSurface {
    pub wire_tools: Vec<Value>,
    pub wire_extras: Map<String, Value>,
    pub system_prompt: Option<String>,
    pub system_prompt_bytes: usize,
    pub tool_schema_bytes: usize,
    lifecycle_projection: Option<LifecycleSurfaceProjection>,
}

/// Per-server standalone `.mcp.json` connection status for `/mcp` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneMcpServerStatus {
    pub name: String,
    pub transport: String,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

/// Snapshot of discovered standalone MCP config files, server statuses, and tools.
#[derive(Debug, Clone, Default)]
pub struct StandaloneMcpStatusSnapshot {
    pub config_sources: Vec<PathBuf>,
    pub servers: Vec<StandaloneMcpServerStatus>,
    pub tool_names: Vec<String>,
    pub host_binary_missing: bool,
}

fn expand_env_placeholders_in_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var = &after[..end];
            if !var.is_empty() && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                } else {
                    out.push_str(&rest[start..start + 2 + end + 1]);
                }
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push_str("${");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn normalize_standalone_mcp_server_config(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let mut normalized = obj.clone();
    // Normalize `.mcp.json` `"type"` -> `tofu-mcp` `"transport"`.
    if !normalized.contains_key("transport") {
        if let Some(t) = normalized
            .get("type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
        {
            let transport = match t.as_str() {
                "http" | "https" | "streamable-http" | "streamable_http" | "streamablehttp" => {
                    "streamable-http"
                }
                "sse" => "sse",
                _ => "stdio",
            };
            normalized.insert("transport".into(), json!(transport));
        } else if normalized.contains_key("url") && !normalized.contains_key("command") {
            normalized.insert("transport".into(), json!("streamable-http"));
        } else {
            normalized.insert("transport".into(), json!("stdio"));
        }
    }
    if let Some(env_map) = normalized.get_mut("env").and_then(Value::as_object_mut) {
        for val in env_map.values_mut() {
            if let Some(s) = val.as_str() {
                if s.contains("${") {
                    *val = Value::String(expand_env_placeholders_in_str(s));
                }
            }
        }
    }
    Some(Value::Object(normalized))
}

/// Parse a single `.mcp.json` / `.tofu/mcp.json` file (`{ "mcpServers": { ... } }`
/// or `{ "servers": { ... } }`).
pub fn parse_standalone_mcp_config_json(
    raw: &str,
    source: &Path,
) -> Result<BTreeMap<String, Value>, String> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| format!("invalid MCP config JSON in {}: {e}", source.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("MCP config {} must be a JSON object", source.display()))?;
    let map = obj
        .get("mcpServers")
        .or_else(|| obj.get("mcp_servers"))
        .or_else(|| obj.get("servers"))
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let mut out = BTreeMap::new();
    for (name, cfg) in map {
        if let Some(norm) = normalize_standalone_mcp_server_config(cfg) {
            out.insert(name.clone(), norm);
        }
    }
    Ok(out)
}

/// Discover and merge standalone MCP server definitions from repo `.mcp.json` /
/// `.tofu/mcp.json`, user `~/.tofu/mcp.json` (when `auto_discover` is true),
/// explicit `--mcp-config` files, and inline ACP `mcpServers`.
pub fn discover_standalone_mcp_configs(
    workspace: &Path,
    explicit_paths: &[PathBuf],
    inline_servers: &Map<String, Value>,
    auto_discover: bool,
) -> Result<(Vec<PathBuf>, BTreeMap<String, Value>), String> {
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut servers: BTreeMap<String, Value> = BTreeMap::new();

    if auto_discover {
        let mut candidates = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                candidates.push(PathBuf::from(trimmed).join(".tofu").join("mcp.json"));
            }
        }
        candidates.push(workspace.join(".mcp.json"));
        candidates.push(workspace.join(".tofu").join("mcp.json"));
        for path in candidates {
            if let Ok(raw) = read_regular_nofollow_to_string_bounded(&path, MAX_FRAME_BODY_BYTES) {
                if let Ok(parsed) = parse_standalone_mcp_config_json(&raw, &path) {
                    if !sources.contains(&path) {
                        sources.push(path);
                    }
                    servers.extend(parsed);
                }
            }
        }
    }

    for path in explicit_paths {
        let raw = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
            .map_err(|e| format!("failed reading MCP config {}: {e}", path.display()))?;
        let parsed = parse_standalone_mcp_config_json(&raw, path)?;
        if !sources.contains(path) {
            sources.push(path.clone());
        }
        servers.extend(parsed);
    }

    for (name, cfg) in inline_servers {
        if let Some(norm) = normalize_standalone_mcp_server_config(cfg) {
            servers.insert(name.clone(), norm);
        }
    }

    Ok((sources, servers))
}

/// Inputs for assembling Layer-4 `<system_turn_context>` tail notes injected
/// right before the current turn's opening user message. The message is a
/// passive-reference `is_meta` prefix message; once sent it stays in the
/// ordered history so later turns extend the previously sent prefix.
pub struct Layer4TailInput<'a> {
    pub storage_client: Option<&'a StorageV2Client>,
    pub data_root: Option<&'a Path>,
    pub workspace: Option<&'a Path>,
    pub owner_user_id: u64,
    pub role: SessionRole,
    /// Resolved owner request source (`turnId` or `steerId`), never the reply Turn.
    pub owner_request: Option<&'a Value>,
    pub config: &'a Map<String, Value>,
    pub last_user_text: Option<&'a str>,
    pub memory_enabled: bool,
    pub preloaded_memories: Option<Vec<(u64, Value)>>,
    pub lifecycle_projection: Option<&'a LifecycleSurfaceProjection>,
    pub initial_disclosed_tools: &'a [String],
    pub watchdog_advisory: Option<String>,
    pub mailbox_blocks: Vec<String>,
}

/// Assemble the single Layer-4 `<system_turn_context>` meta message
/// combining volatile per-turn coordination lines, tool catalog deltas,
/// disclosed tools, passive memory/state recall, watchdog/mailbox advisories,
/// and free-supply failover notes — wrapped ONCE with the concise 1-line
/// [`PASSIVE_BACKGROUND_NOTICE`].
pub fn assemble_layer4_turn_context(input: Layer4TailInput<'_>) -> Option<Message> {
    assemble_layer4_turn_context_with_tail(input, None)
}

/// Same as [`assemble_layer4_turn_context`], reusing a Layer-4 tail injection
/// (`skills` + `STATE.md` + hybrid memory recall) already computed in parallel
/// during Group B when `precomputed_tail` is `Some(...)`.
pub fn assemble_layer4_turn_context_with_tail(
    input: Layer4TailInput<'_>,
    precomputed_tail: Option<Option<String>>,
) -> Option<Message> {
    let mut tail_notes: Vec<String> = Vec::new();

    if let Some(coord_note) = compose_coordination_turn_note(input.role, input.owner_request) {
        tail_notes.push(coord_note);
    }
    if let Some(proj) = input.lifecycle_projection {
        if let Some(ref delta) = proj.catalog_delta_content {
            tail_notes.push(delta.clone());
        }
        if proj.search_gateway_active {
            // Advertise only bare connected MCP server names (never individual
            // `mcp__*` tool names or schemas, preserving the 2026-11-13
            // search-only invariant) with zero bytes emitted when none exist.
            let mut mcp_servers: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for spec in &proj.executable_catalog {
                let Some(name) = spec["function"]["name"].as_str() else {
                    continue;
                };
                if proj.wire_visible_names.contains(name) {
                    continue;
                }
                let server = crate::tools_catalog::gateway_search::mcp_server_name(name);
                if !server.is_empty() {
                    mcp_servers.insert(server);
                }
            }
            if !mcp_servers.is_empty() {
                let names: Vec<&str> = mcp_servers.into_iter().collect();
                tail_notes.push(format!(
                    "<connected_mcp_servers>\nConnected MCP servers: {} (call `search_tools(namespace=\"<server>\")` to inspect available tools, then invoke via `execute`).\n</connected_mcp_servers>",
                    names.join(", ")
                ));
            }
        }
    }
    if !input.initial_disclosed_tools.is_empty() {
        tail_notes.push(format!(
            "<disclosed_tools>\nPreviously disclosed tools available via `execute`: {}\n</disclosed_tools>",
            input.initial_disclosed_tools.join(", ")
        ));
    }
    let tail_ctx = match precomputed_tail {
        Some(already) => already,
        None => input.last_user_text.and_then(|user_text| {
            build_turn_tail_injection_with_memories(
                input.storage_client,
                input.data_root,
                input.workspace,
                input.owner_user_id,
                user_text,
                input.memory_enabled,
                input.preloaded_memories,
            )
        }),
    };
    if let Some(tail_ctx) = tail_ctx {
        let stripped = tail_ctx
            .strip_prefix(PASSIVE_BACKGROUND_NOTICE)
            .map(str::trim_start)
            .unwrap_or(&tail_ctx);
        if !stripped.is_empty() {
            tail_notes.push(stripped.to_owned());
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

    // Single-authority read-only Worker invariant: every tool entering the wire
    // surface or deferred executable catalog for a read-only `TaskWorkerL2`
    // MUST pass `tool_role_policy::dag_worker_tool(name, false)` so wire
    // advertisement and `ProductionToolPort::check_tool_admission` stay 100%
    // identical.
    if opts.role == SessionRole::TaskWorkerL2 && !opts.can_write_worker {
        initial_specs.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_some_and(|name| super::tools::tool_role_policy::dag_worker_tool(name, false))
        });
        deferred_searchable.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_some_and(|name| super::tools::tool_role_policy::dag_worker_tool(name, false))
        });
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
    /// Optional explicit `.mcp.json` config files (`--mcp-config`).
    pub mcp_config_paths: Vec<PathBuf>,
    /// Optional inline MCP server definitions (e.g. ACP `session/new` `mcpServers`).
    pub inline_mcp_servers: Map<String, Value>,
    /// Optional explicit path to `tofu-mcp-host` binary (discovered automatically when `None`).
    pub mcp_host_binary: Option<PathBuf>,
    /// Optional explicit declarative hooks JSON file (`--hooks`).
    pub hooks_config_path: Option<PathBuf>,
    /// When `true` (or when `profile != MinimalCoding` and not explicitly disabled),
    /// auto-discover `.tofu/hooks.json` & `~/.tofu/hooks.json`.
    pub enable_auto_hooks: Option<bool>,
    /// When `Some(true)` (or `None` on non-minimal profiles), run deterministic
    /// post-turn / post-compaction lesson distillation into `.tofu/memory/lessons/`.
    pub auto_distill_memory: Option<bool>,
    /// Optional global data root for `My Context` and global skills.
    pub data_root: Option<PathBuf>,
    /// Enable lazy in-process Headless Chromium browser tools (`--browser`).
    pub enable_headless_browser: bool,
    /// Optional persistent Chromium profile directory (`None` uses ephemeral temp profile).
    pub browser_profile_dir: Option<PathBuf>,
    _scratch_dir_guard: Option<Arc<tempfile::TempDir>>,
}

fn create_agent_scratch_dir() -> std::io::Result<tempfile::TempDir> {
    super::tools::domain_cli::create_private_temp_dir("tofu-agent-scratch-")
}

impl StandaloneRunConfig {
    pub fn new(workspace: PathBuf, model: String, provider_url: String, api_key: String) -> Self {
        let protocol = infer_protocol(&provider_url, &model, None);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let (scratch_dir, _scratch_dir_guard) = match create_agent_scratch_dir() {
            Ok(dir) => (dir.path().to_path_buf(), Some(Arc::new(dir))),
            Err(_) => {
                static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
                let mut bytes = [0u8; 16];
                if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
                    .is_err()
                {
                    let mut hasher = Sha256::new();
                    hasher.update(std::process::id().to_le_bytes());
                    hasher.update(now_ms.to_le_bytes());
                    hasher.update(FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
                    let digest = hasher.finalize();
                    bytes.copy_from_slice(&digest[..16]);
                }
                (
                    std::env::temp_dir().join(format!("tofu-agent-scratch-{}", hex::encode(bytes))),
                    None,
                )
            }
        };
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
            mcp_config_paths: Vec::new(),
            inline_mcp_servers: Map::new(),
            mcp_host_binary: None,
            hooks_config_path: None,
            enable_auto_hooks: None,
            auto_distill_memory: None,
            data_root: None,
            enable_headless_browser: false,
            browser_profile_dir: None,
            _scratch_dir_guard,
        }
    }

    pub fn effective_auto_hooks(&self) -> bool {
        self.enable_auto_hooks
            .unwrap_or(self.profile != ToolProfile::MinimalCoding)
    }

    pub fn effective_auto_distill(&self) -> bool {
        self.auto_distill_memory
            .unwrap_or(self.profile != ToolProfile::MinimalCoding)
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
    /// Deterministic post-turn lesson distillation report (empty in hermetic MinimalCoding).
    pub distillation: DistillationReport,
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

const SAME_COMMAND_OUTPUT: &str = "[run_command returned the same output as the previous call.]";

/// Retain only the ids and existing result fingerprints of successful repeats
/// across warm turns. The original messages remain authoritative.
#[derive(Default)]
struct RepeatedCommands {
    pairs: HashMap<String, (String, [u8; 32])>,
}

impl RepeatedCommands {
    fn project(&self, messages: &mut [Arc<Message>]) {
        if self.pairs.is_empty() {
            return;
        }
        // Reused provider ids cannot prove which result was successful.
        let mut ids = HashSet::new();
        if messages
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .any(|id| !ids.insert(id))
        {
            return;
        }
        // Inspect adjacent single-call rounds in reverse so a run of three
        // compares original text. A sweep may have removed or shortened either
        // result, even when both call IDs survive.
        for i in (3..messages.len()).rev() {
            let second = &messages[i];
            let Some(id) = second.tool_call_id.as_deref() else {
                continue;
            };
            let Some((prior, digest)) = self.pairs.get(id) else {
                continue;
            };
            let (a, first, b) = (&messages[i - 3], &messages[i - 2], &messages[i - 1]);
            let ([left], [right]) = (a.tool_calls.as_slice(), b.tool_calls.as_slice()) else {
                continue;
            };
            if a.role != Role::Assistant
                || b.role != Role::Assistant
                || first.role != Role::Tool
                || second.role != Role::Tool
                || left.name != "run_command"
                || right.name != left.name
                || left.arguments != right.arguments
                || left.id != *prior
                || first.tool_call_id.as_ref() != Some(prior)
                || right.id != id
                || first.content != second.content
                || <[u8; 32]>::from(Sha256::digest(&second.content)) != *digest
            {
                continue;
            }
            Arc::make_mut(&mut messages[i]).content = SAME_COMMAND_OUTPUT.to_owned();
        }
    }
}

struct InMemoryLedgerState {
    store: MemoryLedgerStore,
    config: LedgerStorageConfig,
    seen_groups: HashMap<String, LedgerTickets>,
    commands: RepeatedCommands,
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
                commands: RepeatedCommands::default(),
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

    pub fn current_config(&self) -> LedgerStorageConfig {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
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
        guard.commands = RepeatedCommands::default();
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

    fn reconfigure_for_model(
        &self,
        context_window: u64,
        max_output_tokens: u64,
        fixed_overhead_tokens: u64,
        model_id: &str,
        provider_id: Option<&str>,
    ) {
        if context_window == 0 {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.config = guard.config.reconfigure_for_model(
            context_window,
            max_output_tokens,
            fixed_overhead_tokens,
            model_id,
            provider_id,
            false,
        );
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
    minimal: bool,
    inner: ProductionToolPort,
    ledger: Arc<InMemoryContextLedgerPort>,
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
            res
        } else {
            self.inner
                .run_with_live_events(call, round, operation_id, publish, cancel)
        }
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
            res
        } else {
            self.inner.run_with_live_events_in_llm_round(
                call,
                round,
                llm_round,
                operation_id,
                publish,
                cancel,
            )
        }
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
            res
        } else {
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

    fn note_repeated_result(&self, prior: &str, call: &ToolCall, text: &str, digest: [u8; 32]) {
        if self.minimal
            && call.name == "run_command"
            && text.len() > SAME_COMMAND_OUTPUT.len()
            && estimate_text_tokens(text) > estimate_text_tokens(SAME_COMMAND_OUTPUT)
        {
            self.ledger
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .commands
                .pairs
                .insert(call.id.clone(), (prior.to_owned(), digest));
        }
    }

    fn project_tool_results(&self, messages: &mut [Arc<Message>]) {
        if self.minimal {
            self.ledger
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .commands
                .project(messages);
        }
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            res
        } else {
            self.inner.run(call, cancel)
        }
    }

    fn run_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, parsed_args, cancel) {
            res
        } else {
            self.inner.run_parsed(call, parsed_args, cancel)
        }
    }

    fn run_in_round(&self, call: &ToolCall, round: u32, cancel: &CancelToken) -> ToolRun {
        self.sync_compaction_epoch();
        if let Some(res) = self.maybe_run_ledger_tool(call, None, cancel) {
            res
        } else {
            self.inner.run_in_round(call, round, cancel)
        }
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
            res
        } else {
            self.inner
                .run_in_round_parsed(call, parsed_args, round, cancel)
        }
    }

    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        self.inner.drain_pending_subframe_folds()
    }

    fn drain_pending_tool_images(&self) -> Vec<(String, super::types::MessageImage)> {
        self.inner.drain_pending_tool_images()
    }

    fn discard_pending_tool_images(&self) {
        self.inner.discard_pending_tool_images();
    }

    #[allow(private_interfaces)]
    fn take_polled_background_receipts(
        &self,
        tool_call_id: &str,
    ) -> Vec<super::tools::command_background_wake::BackgroundReceipt> {
        self.inner.take_polled_background_receipts(tool_call_id)
    }

    fn discard_polled_background_receipts(&self) {
        self.inner.discard_polled_background_receipts();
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

    fn before_tool(&self, _round: u32, call: &ToolCall, cancel: &CancelToken) -> HookDecision {
        if cancel.is_cancelled() || !is_workspace_mutating_tool(&call.name) {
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

#[derive(Default)]
struct StandaloneMcpRuntimeState {
    initialized: bool,
    client: Option<Arc<McpHostClient>>,
    wire_tools: Vec<Value>,
    status: StandaloneMcpStatusSnapshot,
}

#[derive(Clone, PartialEq, Eq)]
struct FrozenLayer1Key {
    profile: ToolProfile,
    system_prompt_override: Option<String>,
}

struct FrozenLayer1Snapshot {
    key: FrozenLayer1Key,
    prompt: Option<String>,
}

/// Single authoritative headless/standalone agent execution engine.
///
/// Reuses the exact `engine::session::run_with_runtime`, `ResilientStreamingProvider`,
/// `ProductionToolPort` (`storage_client: None`), `MemoryStore`,
/// `ScratchArtifactOffloader`, `InMemoryContextLedgerPort`, `ShadowGitCheckpointService`,
/// `PtySessionManager`, `McpHostClient`, `DeclarativeHookRunner`, and
/// `ToolProfile` surfaces with zero daemon or DB.
pub struct AgentRunner {
    transport: OnceLock<Result<Arc<HttpStreamingTransport>, String>>,
    config: StandaloneRunConfig,
    read_tracker: Arc<Mutex<ReadFileTracker>>,
    pty_sessions: Arc<PtySessionManager>,
    ledger: Arc<InMemoryContextLedgerPort>,
    last_committed_digests: Mutex<Vec<[u8; 32]>>,
    frozen_layer1: Mutex<Option<FrozenLayer1Snapshot>>,
    attempt_seq: AtomicU64,
    mcp_state: Mutex<StandaloneMcpRuntimeState>,
    hooks_runner: Mutex<Option<Arc<DeclarativeHookRunner>>>,
    hooks_initialized: Mutex<bool>,
    headless_browser_bridge: OnceLock<Arc<tofu_browser::bridge::BrowserBridge>>,
}

impl AgentRunner {
    fn standalone_transport(&self) -> Result<Arc<HttpStreamingTransport>, String> {
        use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;
        self.transport
            .get_or_init(|| {
                match self.config.data_root.as_deref() {
                    Some(root) => super::provider_wire::model_transport_for_data_root(
                        self.config.owner_user_id,
                        root,
                    ),
                    None => HttpStreamingTransport::with_environment(ProxyEnvironment::capture())
                        .map(Arc::new),
                }
                .map_err(|e| format!("failed to initialize HTTP streaming transport: {e:?}"))
            })
            .clone()
    }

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
            transport: OnceLock::new(),
            read_tracker: Arc::new(Mutex::new(ReadFileTracker::default())),
            pty_sessions: Arc::new(PtySessionManager::new()),
            ledger: Arc::new(InMemoryContextLedgerPort::new(initial_ledger_cfg)),
            last_committed_digests: Mutex::new(Vec::new()),
            frozen_layer1: Mutex::new(None),
            attempt_seq: AtomicU64::new(0),
            mcp_state: Mutex::new(StandaloneMcpRuntimeState::default()),
            hooks_runner: Mutex::new(None),
            hooks_initialized: Mutex::new(false),
            headless_browser_bridge: OnceLock::new(),
        }
    }

    fn browser_tools(&self) -> Option<super::tools::browser::BrowserTools> {
        if !self.config.enable_headless_browser {
            return None;
        }
        let bridge = Arc::clone(self.headless_browser_bridge.get_or_init(|| {
            let mode = match &self.config.browser_profile_dir {
                Some(path) => tofu_browser::cdp_backend::ProfileMode::Persistent(path.clone()),
                None => tofu_browser::cdp_backend::ProfileMode::Ephemeral,
            };
            tofu_browser::bridge::BrowserBridge::with_headless_profile(
                self.config.scratch_dir.clone(),
                self.config.workspace.clone(),
                mode,
            )
        }));
        if !bridge.headless_available() {
            return None;
        }
        Some(super::tools::browser::BrowserTools {
            bridge,
            preferred_device: Some(tofu_browser::bridge::HEADLESS_DEVICE_ID.to_owned()),
        })
    }

    /// Attach a pre-constructed [`McpHostClient`] (usable for both live servers
    /// and deterministic tests) and trigger tool discovery on first turn.
    pub fn with_mcp_client(self, client: Arc<McpHostClient>) -> Self {
        {
            let mut state = self.mcp_state.lock().unwrap_or_else(|e| e.into_inner());
            state.client = Some(client);
            state.initialized = false;
        }
        self
    }

    /// Attach an explicit [`DeclarativeHookRunner`].
    pub fn with_declarative_hooks(self, runner: Arc<DeclarativeHookRunner>) -> Self {
        *self.hooks_runner.lock().unwrap_or_else(|e| e.into_inner()) = Some(runner);
        *self
            .hooks_initialized
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
        self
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

    pub fn shared_pty_sessions(&self) -> Arc<PtySessionManager> {
        Arc::clone(&self.pty_sessions)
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

    /// Reset the in-memory L1 context ledger frame and frozen Layer-1 snapshot
    /// (call after `/clear`, `/tree`, `/rewind`, `/fork` so the next turn
    /// backfills the active branch cleanly and refreshes workspace
    /// instructions). Context compaction must use
    /// [`Self::reset_context_ledger_preserving_layer1`] instead.
    pub fn reset_context_ledger(&self) {
        self.reset_context_ledger_inner(true);
    }

    /// Reset the in-memory L1 context ledger frame after context compaction
    /// while keeping the frozen Layer-1 system prefix byte-identical: only
    /// history spans are rewritten, so the stable system/tools header survives
    /// compaction and keeps hitting the provider KV cache.
    pub fn reset_context_ledger_preserving_layer1(&self) {
        self.reset_context_ledger_inner(false);
    }

    fn reset_context_ledger_inner(&self, clear_frozen_layer1: bool) {
        self.ledger.reset_frame(&self.ledger_frame());
        if let Ok(mut digests) = self.last_committed_digests.lock() {
            digests.clear();
        }
        if clear_frozen_layer1 {
            if let Ok(mut frozen) = self.frozen_layer1.lock() {
                *frozen = None;
            }
        }
    }

    /// Discover and connect any configured standalone `.mcp.json` / `.tofu/mcp.json`
    /// servers via [`McpHostClient`], caching the resulting OpenAI tool definitions.
    pub fn ensure_mcp_connected(&self) -> StandaloneMcpStatusSnapshot {
        let mut state = self.mcp_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.initialized {
            return state.status.clone();
        }
        self.connect_mcp_locked(&mut state);
        state.status.clone()
    }

    /// Force-reload `.mcp.json` / `.tofu/mcp.json` configuration and reconnect MCP servers.
    pub fn reload_mcp(&self) -> StandaloneMcpStatusSnapshot {
        let mut state = self.mcp_state.lock().unwrap_or_else(|e| e.into_inner());
        state.initialized = false;
        state.wire_tools.clear();
        self.connect_mcp_locked(&mut state);
        state.status.clone()
    }

    fn connect_mcp_locked(&self, state: &mut StandaloneMcpRuntimeState) {
        state.initialized = true;
        let auto_discover = self.config.profile != ToolProfile::MinimalCoding;
        let (sources, servers) = match discover_standalone_mcp_configs(
            &self.config.workspace,
            &self.config.mcp_config_paths,
            &self.config.inline_mcp_servers,
            auto_discover,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                state.status = StandaloneMcpStatusSnapshot {
                    config_sources: self.config.mcp_config_paths.clone(),
                    servers: vec![StandaloneMcpServerStatus {
                        name: "(config)".to_owned(),
                        transport: "config".to_owned(),
                        connected: false,
                        tool_count: 0,
                        error: Some(err),
                    }],
                    tool_names: Vec::new(),
                    host_binary_missing: false,
                };
                state.wire_tools.clear();
                return;
            }
        };

        let existing_client = state.client.clone();
        if servers.is_empty() && existing_client.is_none() {
            state.status = StandaloneMcpStatusSnapshot {
                config_sources: sources,
                servers: Vec::new(),
                tool_names: Vec::new(),
                host_binary_missing: false,
            };
            state.wire_tools.clear();
            return;
        }

        let client = match existing_client {
            Some(c) => c,
            None => {
                let Some(bin) = McpHostClient::discover_binary(
                    self.config.mcp_host_binary.as_deref(),
                    Some(&self.config.workspace),
                ) else {
                    let statuses = servers
                        .iter()
                        .map(|(name, cfg)| StandaloneMcpServerStatus {
                            name: name.clone(),
                            transport: cfg
                                .get("transport")
                                .and_then(Value::as_str)
                                .unwrap_or("stdio")
                                .to_owned(),
                            connected: false,
                            tool_count: 0,
                            error: Some("tofu-mcp-host binary not found".to_owned()),
                        })
                        .collect();
                    state.status = StandaloneMcpStatusSnapshot {
                        config_sources: sources,
                        servers: statuses,
                        tool_names: Vec::new(),
                        host_binary_missing: true,
                    };
                    state.wire_tools.clear();
                    return;
                };
                let c = McpHostClient::new(bin);
                state.client = Some(Arc::clone(&c));
                c
            }
        };

        let owner = self.config.owner_user_id;
        if self.config.workspace.is_dir() {
            let _ = client.set_workspace_roots(owner, std::slice::from_ref(&self.config.workspace));
        }

        let mut statuses = Vec::with_capacity(servers.len());
        for (name, cfg) in &servers {
            let transport = cfg
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio")
                .to_owned();
            match client.request(
                "connect_server",
                json!({
                    "owner_user_id": owner,
                    "name": name,
                    "config": cfg,
                }),
                None,
            ) {
                Ok(res) => {
                    let count = res
                        .as_array()
                        .map(Vec::len)
                        .or_else(|| res.get("tools").and_then(Value::as_array).map(Vec::len))
                        .unwrap_or(0);
                    statuses.push(StandaloneMcpServerStatus {
                        name: name.clone(),
                        transport,
                        connected: true,
                        tool_count: count,
                        error: None,
                    });
                }
                Err(err) => {
                    statuses.push(StandaloneMcpServerStatus {
                        name: name.clone(),
                        transport,
                        connected: false,
                        tool_count: 0,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        let defs = client.openai_tool_defs(owner);
        let tool_names: Vec<String> = defs
            .iter()
            .filter_map(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .or_else(|| spec["name"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        state.wire_tools = defs;
        state.status = StandaloneMcpStatusSnapshot {
            config_sources: sources,
            servers: statuses,
            tool_names,
            host_binary_missing: false,
        };
    }

    /// Lazily load declarative hooks from `~/.tofu/hooks.json`,
    /// `<workspace>/.tofu/hooks.json`, and `--hooks`.
    pub fn ensure_declarative_hooks(&self) -> Option<Arc<DeclarativeHookRunner>> {
        let mut init = self
            .hooks_initialized
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *init {
            return self
                .hooks_runner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
        }
        *init = true;
        drop(init);
        self.reload_declarative_hooks().ok().flatten()
    }

    /// Reload declarative hooks from disk (used by `/hooks reload` in `tofu chat`).
    pub fn reload_declarative_hooks(&self) -> Result<Option<Arc<DeclarativeHookRunner>>, String> {
        let cfg = DeclarativeHookConfig::discover(
            &self.config.workspace,
            self.config.hooks_config_path.as_deref(),
            self.config.effective_auto_hooks(),
        )?;
        let runner = (!cfg.is_empty()).then(|| {
            Arc::new(DeclarativeHookRunner::new(
                self.config.workspace.clone(),
                cfg,
            ))
        });
        *self.hooks_runner.lock().unwrap_or_else(|e| e.into_inner()) = runner.clone();
        *self
            .hooks_initialized
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
        Ok(runner)
    }

    /// Human-readable `/hooks` summary.
    pub fn hooks_summary(&self) -> String {
        match self.ensure_declarative_hooks() {
            Some(runner) => runner.summary(),
            None => "Declarative hooks: none loaded (.tofu/hooks.json not configured)".to_owned(),
        }
    }

    /// Human-readable `/mcp` summary.
    pub fn mcp_summary(&self) -> String {
        let snap = self.ensure_mcp_connected();
        if snap.servers.is_empty() && snap.tool_names.is_empty() {
            return "MCP: no servers configured (.mcp.json / .tofu/mcp.json not present)"
                .to_owned();
        }
        let mut lines = Vec::new();
        let srcs = if snap.config_sources.is_empty() {
            "(attached client)".to_owned()
        } else {
            snap.config_sources
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "MCP sources=[{srcs}] | servers={} | tools={}",
            snap.servers.len(),
            snap.tool_names.len()
        ));
        for srv in &snap.servers {
            let state = if srv.connected {
                format!("connected ({} tools)", srv.tool_count)
            } else {
                format!("error: {}", srv.error.as_deref().unwrap_or("disconnected"))
            };
            lines.push(format!("  - {} [{}]: {state}", srv.name, srv.transport));
        }
        if !snap.tool_names.is_empty() {
            lines.push(format!("  Tools: {}", snap.tool_names.join(", ")));
        }
        lines.join("\n")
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
        let transport = self.standalone_transport()?;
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
            owner_user_id: self.config.owner_user_id,
            lazy_fallback_routes: None,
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
        self.reset_context_ledger_preserving_layer1();
        if self.config.effective_auto_distill() && self.config.workspace.is_dir() {
            let _ = distill_compaction_lessons(
                &self.config.workspace,
                self.config.owner_user_id,
                &self.config.conversation_id,
                &summary,
            );
        }
        Ok(StructuredCompactionResult {
            summary,
            dropped_messages: history.len(),
            tokens_before,
            tokens_after,
            used_fallback,
        })
    }

    /// Build the exact Turn-1 wire tools, wire extras, canonical frozen Layer-1
    /// system prompt, and zero-allocation byte counts ONCE.
    pub fn prepare_surface(&self) -> PreparedSurface {
        let _ = self.ensure_mcp_connected();
        let mcp_tools: Vec<Value> = self
            .mcp_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wire_tools
            .clone();

        let memory_enabled = self.config.profile != ToolProfile::MinimalCoding;
        let mut cfg = Map::new();
        cfg.insert(
            "workspace".into(),
            json!(self.config.workspace.to_string_lossy()),
        );
        cfg.insert("toolProfile".into(), json!(self.config.profile.as_str()));
        cfg.insert("presentationSurface".into(), json!("headless"));
        cfg.insert("savedConversation".into(), json!(false));
        cfg.insert("memoryEnabled".into(), json!(memory_enabled));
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
            mcp_tools: &mcp_tools,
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

        // Lean coding profiles return early in `surface.rs` before adding `opts.mcp_tools`,
        // so attach any explicitly configured / discovered MCP tools here while keeping
        // MinimalCoding without MCP configs 100% unchanged.
        if self.config.profile.is_lean_coding() && !mcp_tools.is_empty() {
            let mut existing_names: HashSet<String> = projection
                .wire_tools
                .iter()
                .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
                .collect();
            for tool in &mcp_tools {
                if let Some(name) = tool["function"]["name"].as_str() {
                    if !self.config.disabled_tools.contains(name)
                        && existing_names.insert(name.to_owned())
                    {
                        projection.wire_tools.push(tool.clone());
                    }
                }
            }
        }

        if let Some(bt) = self.browser_tools() {
            bt.advertise(self.config.owner_user_id, &mut projection.wire_tools);
        }

        if let Some(allowed) = &self.config.allowed_tool_names {
            projection.wire_tools.retain(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .is_some_and(|n| allowed.contains(n))
            });
        }

        // Freeze Layer-1 system prompt per `(profile, system_prompt)` for the
        // runner lifetime so post-turn `.tofu/memory/INDEX.md` updates and
        // context compaction NEVER break Turn 2..N KV-cache prefix!
        let desired_key = FrozenLayer1Key {
            profile: self.config.profile,
            system_prompt_override: self.config.system_prompt.clone(),
        };
        let sys_prompt = {
            let mut slot = self.frozen_layer1.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref() {
                if existing.key == desired_key {
                    existing.prompt.clone()
                } else {
                    let built = assemble_layer1_system_prompt(&Layer1AssemblyInput {
                        storage_client: None,
                        owner_user_id: self.config.owner_user_id,
                        conversation_id: "",
                        compaction_epoch: 0,
                        attempt_id: &self.config.task_id,
                        role: SessionRole::Unspecified,
                        profile: self.config.profile,
                        config: &cfg,
                        data_root: self.config.data_root.as_deref(),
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
                        preloaded_layer1_snapshot: None,
                    });
                    *slot = Some(FrozenLayer1Snapshot {
                        key: desired_key,
                        prompt: built.clone(),
                    });
                    built
                }
            } else {
                let built = assemble_layer1_system_prompt(&Layer1AssemblyInput {
                    storage_client: None,
                    owner_user_id: self.config.owner_user_id,
                    conversation_id: "",
                    compaction_epoch: 0,
                    attempt_id: &self.config.task_id,
                    role: SessionRole::Unspecified,
                    profile: self.config.profile,
                    config: &cfg,
                    data_root: self.config.data_root.as_deref(),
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
                    preloaded_layer1_snapshot: None,
                });
                *slot = Some(FrozenLayer1Snapshot {
                    key: desired_key,
                    prompt: built.clone(),
                });
                built
            }
        };

        let system_prompt_bytes = sys_prompt.as_ref().map_or(0, String::len);
        let wire_tools = projection.wire_tools.clone();
        let wire_extras = projection.wire_extras.clone();
        let tool_schema_bytes = json_serialized_byte_len(&wire_tools);

        PreparedSurface {
            wire_tools,
            wire_extras,
            system_prompt: sys_prompt,
            system_prompt_bytes,
            tool_schema_bytes,
            lifecycle_projection: Some(projection),
        }
    }

    /// Build the exact Turn-1 wire tools and canonical Layer-1 system prompt for
    /// this runner's configuration (also used for deterministic budget tests and
    /// Turn-1 telemetry).
    pub fn build_surface_and_system_prompt(
        &self,
    ) -> (Vec<Value>, Map<String, Value>, Option<String>) {
        let prepared = self.prepare_surface();
        (
            prepared.wire_tools,
            prepared.wire_extras,
            prepared.system_prompt,
        )
    }

    /// Execute one complete multi-round agent turn through `engine::session::run_with_runtime`.
    pub fn run_turn(
        &self,
        history: &[Message],
        event_sink: Option<&dyn EventSink>,
        approval_gate: Option<&dyn ApprovalGatePort>,
        cancel: &CancelToken,
    ) -> Result<AgentRunResult, String> {
        let prepared = self.prepare_surface();
        self.run_turn_with_prepared(prepared, history, event_sink, approval_gate, cancel)
    }

    /// Execute one complete multi-round agent turn reusing an already-built
    /// [`PreparedSurface`] (eliminating duplicate surface assembly in `tofu run --mode json`).
    pub fn run_turn_with_prepared(
        &self,
        prepared: PreparedSurface,
        history: &[Message],
        event_sink: Option<&dyn EventSink>,
        approval_gate: Option<&dyn ApprovalGatePort>,
        cancel: &CancelToken,
    ) -> Result<AgentRunResult, String> {
        let transport = self.standalone_transport()?;
        let PreparedSurface {
            wire_tools,
            wire_extras,
            system_prompt,
            system_prompt_bytes,
            tool_schema_bytes,
            lifecycle_projection,
        } = prepared;

        let mut messages: Vec<Message> = Vec::with_capacity(history.len() + 2);
        let caller_has_system = history.iter().any(|m| m.role == Role::System);
        if !caller_has_system {
            if let Some(sys) = system_prompt {
                messages.push(Message::text(Role::System, sys));
            }
        }
        messages.extend(history.iter().cloned());
        consolidate_system_messages(&mut messages);

        // Compute warm-prefix digests BEFORE appending this turn's Layer-4 `<system_turn_context>`.
        // Previously sent turn contexts are already in `history` and must remain byte-identical.
        let incoming_digests = non_system_message_digests(&messages);
        let history_non_system_len = messages.iter().filter(|m| m.role != Role::System).count();

        // Layer-4 `<system_turn_context>`: auto-activated skills + repo
        // `.tofu/memory/` retrieval in CodingWithSearch & Full profiles (100% skipped
        // in hermetic MinimalCoding). It is inserted before the current turn's
        // opening user message and retained verbatim in history so every later
        // turn replays the exact previously sent prefix (KV-cache stability).
        if self.config.profile != ToolProfile::MinimalCoding {
            let last_user_text = messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User && !m.is_meta)
                .map(|m| m.content.as_str());
            let empty_cfg = Map::new();
            if let Some(layer4_note) = assemble_layer4_turn_context(Layer4TailInput {
                storage_client: None,
                data_root: self.config.data_root.as_deref(),
                workspace: self
                    .config
                    .workspace
                    .is_dir()
                    .then_some(self.config.workspace.as_path()),
                owner_user_id: self.config.owner_user_id,
                role: SessionRole::Unspecified,
                owner_request: None,
                config: &empty_cfg,
                last_user_text,
                memory_enabled: true,
                preloaded_memories: None,
                lifecycle_projection: lifecycle_projection.as_ref(),
                initial_disclosed_tools: &[],
                watchdog_advisory: None,
                mailbox_blocks: Vec::new(),
            }) {
                insert_layer4_turn_context(&mut messages, layer4_note);
            }
        }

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
            owner_user_id: self.config.owner_user_id,
            lazy_fallback_routes: None,
        };

        let active_mcp_client = self
            .mcp_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client
            .clone();
        let declarative_hooks = self.ensure_declarative_hooks();

        let wire_schemas: HashMap<String, Value> = wire_tools
            .iter()
            .filter_map(|spec| {
                let function = &spec["function"];
                Some((
                    function["name"].as_str()?.to_owned(),
                    function["parameters"].clone(),
                ))
            })
            .collect();
        // Standalone minimal sessions have no deferred catalog. Share one
        // repair map between the dispatcher and session. Never let a dynamic
        // schema introduce an extra built-in capability into this map.
        let minimal = self.config.profile == ToolProfile::MinimalCoding
            && active_mcp_client.is_none()
            && wire_schemas
                .keys()
                .all(|k| super::tools::surface::MINIMAL_CODING_TOOLS.contains(&k.as_str()));
        let (inner_tools, separate_schemas) = if minimal {
            (
                ProductionToolPort::with_initial_schemas(
                    self.config.workspace.clone(),
                    self.config.owner_user_id,
                    self.config.task_id.clone(),
                    None,
                    None,
                    wire_schemas,
                ),
                None,
            )
        } else {
            (
                ProductionToolPort::new(
                    self.config.workspace.clone(),
                    self.config.owner_user_id,
                    self.config.task_id.clone(),
                    None,
                    active_mcp_client,
                ),
                Some(wire_schemas),
            )
        };
        let mut inner_tools = inner_tools
            .with_surface_profile(SurfaceProfile::Headless)
            .with_session_role(SessionRole::Unspecified)
            .with_read_before_edit(should_enforce_read_before_edit(
                SessionRole::Unspecified,
                true,
            ))
            .with_shared_read_tracker(Arc::clone(&self.read_tracker))
            .with_shared_pty_sessions(Arc::clone(&self.pty_sessions))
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
        if let Some(bt) = self.browser_tools() {
            inner_tools.browser = Some(bt);
        }
        inner_tools.seed_read_paths_from_messages(&messages);

        let ledger_frame = self.ledger_frame();
        let initial_compaction_gen = self.ledger.compaction_generation();
        let tools = StandaloneLedgerToolPort {
            minimal,
            inner: inner_tools,
            ledger: Arc::clone(&self.ledger),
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
        // reset the in-memory ledger frame ONLY when a prior turn committed
        // history and the caller branched, rewound, cleared, or compacted it.
        // Never spuriously reset on Turn 1 (`prev.is_empty()`), which would
        // bump `compaction_generation` and unfreeze the Turn-1 Layer-1 prefix.
        {
            let prev = self
                .last_committed_digests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !prev.is_empty() {
                let continues_prefix = incoming_digests.len() >= prev.len()
                    && incoming_digests[..prev.len()] == prev[..];
                if !continues_prefix {
                    self.ledger.reset_frame(&ledger_frame);
                }
            }
        }

        let attempt_num = self.attempt_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let session_cfg = SessionConfig {
            owner_user_id: self.config.owner_user_id,
            task_id: self.config.task_id.clone(),
            attempt_id: format!("{}-att{attempt_num}", self.config.task_id),
            turn_id: self.config.task_id.clone(),
            primary_model: self.config.model.clone(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };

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
            tool_schemas: Some(
                separate_schemas
                    .as_ref()
                    .unwrap_or(&tools.inner.tool_schemas),
            ),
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
            conversation_id: self.config.conversation_id.clone(),
            ..RuntimeOptions::default()
        };
        if let Some(hook) = checkpoint_hook.as_ref() {
            runtime = runtime.with_hook(Arc::clone(hook) as Arc<dyn HarnessHook>);
        }
        if let Some(hook) = declarative_hooks.as_ref() {
            hook.reset_stop_followup();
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

        // Autonomous post-turn procedural lesson distillation (strictly after
        // workspace checkpoint capture; zero effect on Layer 1..3 frozen prefix!).
        let distillation = if self.config.effective_auto_distill()
            && outcome.kind == super::settlement::TerminalKind::Done
            && self.config.workspace.is_dir()
        {
            let start_idx = history_non_system_len.saturating_sub(1);
            let turn_slice: Vec<Message> = outcome
                .messages
                .iter()
                .filter(|m| m.role != Role::System)
                .skip(start_idx)
                .cloned()
                .collect();
            distill_turn_lessons(
                &self.config.workspace,
                self.config.owner_user_id,
                &self.config.conversation_id,
                &turn_slice,
            )
        } else {
            DistillationReport::default()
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
            distillation,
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

    #[test]
    fn repeated_command_requires_both_original_results_in_the_same_view() {
        let text = "complete check output\n".repeat(8);
        let mut repeats = RepeatedCommands::default();
        repeats
            .pairs
            .insert("b".into(), ("a".into(), Sha256::digest(&text).into()));
        let mut original = Vec::new();
        for id in ["a", "b"] {
            let mut request = Message::text(Role::Assistant, "");
            request.tool_calls.push(ToolCall {
                id: id.into(),
                name: "run_command".into(),
                arguments: r#"{"command":"check"}"#.into(),
            });
            original.push(Arc::new(request));
            original.push(Arc::new(Message::tool_result(id, &text)));
        }
        let unchanged = |mut messages: Vec<Arc<Message>>| {
            let saved = messages.clone();
            repeats.project(&mut messages);
            assert_eq!(messages, saved);
        };
        unchanged(original[2..].to_vec());
        let mut swept = original.clone();
        for index in [1, 3] {
            Arc::make_mut(&mut swept[index]).content = "same skeleton".into();
        }
        unchanged(swept);
        let mut steered = original.clone();
        steered.insert(2, Arc::new(Message::text(Role::User, "Check again")));
        unchanged(steered);
        let mut reused = original.clone();
        reused.extend(original[2..].iter().cloned());
        unchanged(reused);
        let mut wire = original.clone();
        Arc::make_mut(&mut wire[3]).cache_breakpoint = true;
        repeats.project(&mut wire);
        assert_eq!(wire[3].content, SAME_COMMAND_OUTPUT);
        assert!(wire[3].cache_breakpoint);
        assert_eq!(original[3].content, text);
    }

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

        // Full Web/interactive profile must also emit static <cwd> once without duplicating it.
        let mut web_cfg = Map::new();
        web_cfg.insert("presentationSurface".into(), json!("interactive_web"));
        let full_l1 = assemble_layer1_system_prompt(&Layer1AssemblyInput {
            storage_client: None,
            owner_user_id: 1,
            conversation_id: "",
            compaction_epoch: 0,
            attempt_id: "att-full-cwd",
            role: SessionRole::Unspecified,
            profile: ToolProfile::Full,
            config: &web_cfg,
            data_root: None,
            workspace: Some(&ws),
            include_resource_context: false,
            colab_execution_available: false,
            resource_charter: None,
            preloaded_routing_authority: None,
            precomputed_stable_ctx: Some(String::new()),
            precomputed_resource_ctx: None,
            preloaded_layer1_snapshot: None,
        })
        .expect("full profile Layer-1 prompt");
        assert!(
            full_l1.contains(&expected_cwd),
            "Full profile Layer-1 must emit static <cwd> when workspace is present: {full_l1}"
        );
        let mut dedup_cfg = web_cfg.clone();
        dedup_cfg.insert(
            "systemPrompt".into(),
            json!(format!("Custom prompt\n\n{expected_cwd}")),
        );
        let dedup_l1 = assemble_layer1_system_prompt(&Layer1AssemblyInput {
            storage_client: None,
            owner_user_id: 1,
            conversation_id: "",
            compaction_epoch: 0,
            attempt_id: "att-full-cwd-dedup",
            role: SessionRole::Unspecified,
            profile: ToolProfile::Full,
            config: &dedup_cfg,
            data_root: None,
            workspace: Some(&ws),
            include_resource_context: false,
            colab_execution_available: false,
            resource_charter: None,
            preloaded_routing_authority: None,
            precomputed_stable_ctx: Some(String::new()),
            precomputed_resource_ctx: None,
            preloaded_layer1_snapshot: None,
        })
        .expect("dedup Layer-1 prompt");
        assert_eq!(
            dedup_l1.matches("<cwd>").count(),
            1,
            "Layer-1 must not duplicate <cwd> when already in base prompt: {dedup_l1}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn layer4_advertises_connected_mcp_servers_only_when_present_without_tool_names() {
        let cfg = Map::new();
        let no_mcp_proj = crate::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
            vec![crate::engine::tools::surface::all_tool_specifications_ref()["read_file"].clone()],
            &[],
            &cfg,
            1,
            "conv-no-mcp",
            0,
            None,
            &[],
        );
        assert!(
            assemble_layer4_turn_context(Layer4TailInput {
                storage_client: None,
                data_root: None,
                workspace: None,
                owner_user_id: 1,
                role: SessionRole::Unspecified,
                owner_request: None,
                config: &cfg,
                last_user_text: None,
                memory_enabled: false,
                preloaded_memories: None,
                lifecycle_projection: Some(&no_mcp_proj),
                initial_disclosed_tools: &[],
                watchdog_advisory: None,
                mailbox_blocks: Vec::new(),
            })
            .is_none(),
            "0 connected MCP servers must emit zero Layer-4 bloat"
        );

        let mcp_tools = vec![
            json!({"type": "function", "function": {"name": "mcp__zeta__secret_op", "description": "Op", "parameters": {"type": "object", "properties": {}}}}),
            json!({"type": "function", "function": {"name": "mcp__alpha__list_items", "description": "List", "parameters": {"type": "object", "properties": {}}}}),
        ];
        let mcp_proj = crate::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
            vec![crate::engine::tools::surface::all_tool_specifications_ref()["read_file"].clone()],
            &mcp_tools,
            &cfg,
            1,
            "conv-with-mcp",
            0,
            None,
            &[],
        );
        let note = assemble_layer4_turn_context(Layer4TailInput {
            storage_client: None,
            data_root: None,
            workspace: None,
            owner_user_id: 1,
            role: SessionRole::Unspecified,
            owner_request: None,
            config: &cfg,
            last_user_text: None,
            memory_enabled: false,
            preloaded_memories: None,
            lifecycle_projection: Some(&mcp_proj),
            initial_disclosed_tools: &[],
            watchdog_advisory: None,
            mailbox_blocks: Vec::new(),
        })
        .expect("connected MCP servers must produce concise Layer-4 note");
        assert!(
            note.content.contains("<connected_mcp_servers>"),
            "{}",
            note.content
        );
        assert!(note.content.contains("alpha, zeta"), "{}", note.content);
        assert!(note.content.contains("search_tools"), "{}", note.content);
        assert!(
            !note.content.contains("mcp__") && !note.content.contains("secret_op"),
            "Layer-4 server advertisement must uphold 2026-11-13 search-only invariant (no individual MCP tool names): {}",
            note.content
        );
    }

    #[test]
    fn layer1_snapshot_keys_are_compaction_invariant() {
        let ep0 = layer1_snapshot_candidate_keys(7, "conv-1", 0, ToolProfile::Full);
        let ep3 = layer1_snapshot_candidate_keys(7, "conv-1", 3, ToolProfile::Full);
        assert_eq!(
            ep0,
            vec![
                "u7:conv-1:pfull".to_owned(),
                "u7:conv-1:ep0:pfull".to_owned(),
            ],
            "canonical key first, then the exactly-matching legacy epoch key"
        );
        assert_eq!(
            ep3,
            vec![
                "u7:conv-1:pfull".to_owned(),
                "u7:conv-1:ep3:pfull".to_owned(),
                "u7:conv-1:ep0:pfull".to_owned(),
            ],
            "canonical key first, current-epoch legacy key second to keep continuity with the last sent snapshot, Turn-1 ep0 last; intermediate legacy epochs epK are not probed"
        );
        assert_eq!(
            ep3[0], ep0[0],
            "compaction must resolve the same frozen Layer-1 snapshot key"
        );
        assert_ne!(
            layer1_snapshot_candidate_keys(7, "conv-1", 0, ToolProfile::MinimalCoding)[0],
            ep0[0],
            "profiles keep distinct snapshot keys"
        );
    }

    #[test]
    fn standalone_compaction_preserves_stable_layer1_header_and_tools() {
        let ws = temp_workspace("compaction-prefix");
        std::fs::create_dir_all(ws.join(".tofu/memory")).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Rules\nversion-one\n").unwrap();
        std::fs::write(ws.join(".tofu/memory/INDEX.md"), "memory-v1\n").unwrap();
        let mut cfg = StandaloneRunConfig::new(
            ws.clone(),
            "gpt-5.4".into(),
            "http://127.0.0.1:1/v1".into(),
            "sk-test".into(),
        );
        cfg.profile = ToolProfile::CodingWithSearch;
        cfg.conversation_id = "conv-compaction".into();
        cfg.auto_checkpoint = false;
        let runner = AgentRunner::new(cfg);
        let (tools_before, _, sys_before) = runner.build_surface_and_system_prompt();
        let sys_before = sys_before.expect("Layer-1 system prompt");
        assert!(
            sys_before.contains("version-one"),
            "Turn-1 Layer-1 must carry AGENTS.md: {sys_before}"
        );

        // Simulate workspace/memory drift during the session, then a real
        // compaction ledger reset (the `compact_history` path).
        std::fs::write(
            ws.join("AGENTS.md"),
            "# Rules\nversion-two-after-compaction\n",
        )
        .unwrap();
        std::fs::write(ws.join(".tofu/memory/INDEX.md"), "memory-v2\n").unwrap();
        let gen_before = runner.context_ledger().compaction_generation();
        runner.reset_context_ledger_preserving_layer1();
        assert!(
            runner.context_ledger().compaction_generation() > gen_before,
            "compaction reset must advance the ledger generation"
        );

        let (tools_after, _, sys_after) = runner.build_surface_and_system_prompt();
        let sys_after = sys_after.expect("Layer-1 system prompt after compaction");
        assert_eq!(
            sys_before, sys_after,
            "compaction must keep the stable Layer-1 system header byte-identical"
        );
        assert_eq!(
            serde_json::to_string(&tools_before).unwrap(),
            serde_json::to_string(&tools_after).unwrap(),
            "compaction must keep wire tool definitions byte-identical"
        );
        assert!(
            !sys_after.contains("version-two-after-compaction"),
            "compaction must not rebuild Layer-1 from mutated workspace files"
        );

        // An explicit branch reset (`/clear`, `/rewind`, `/fork`) may refresh.
        runner.reset_context_ledger();
        let (_, _, sys_refreshed) = runner.build_surface_and_system_prompt();
        let sys_refreshed = sys_refreshed.expect("refreshed Layer-1 prompt");
        assert!(
            sys_refreshed.contains("version-two-after-compaction"),
            "explicit branch reset must refresh Layer-1: {sys_refreshed}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn layer1_prefix_command_id_includes_payload_digest_and_byte_len_is_exact() {
        let id_a1 = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload A");
        let id_a2 = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload A");
        let id_b = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pfull", "payload B");
        let id_k = layer1_prefix_command_id("att-1", 0, "u1:c1:ep0:pcoding", "payload A");
        assert_eq!(
            id_a1, id_a2,
            "identical payloads keep idempotent command_id"
        );
        assert_ne!(
            id_a1, id_b,
            "different payloads must never reuse command_id"
        );
        assert_ne!(
            id_a1, id_k,
            "different snapshot keys must never reuse command_id"
        );

        let sample = json!({"tools": [{"name": "read_file", "params": {"type": "object"}}]});
        assert_eq!(
            json_serialized_byte_len(&sample),
            serde_json::to_string(&sample).unwrap().len()
        );
    }

    #[test]
    fn agent_runner_layer1_to_3_prefix_sha256_stays_identical_across_skill_auto_activation_and_distillation(
    ) {
        let ws = temp_workspace("kv-prefix-invariant");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/engine.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        // Install an auto-activating skill triggered by `engine.rs` path glob & trigger keyword.
        let skill_dir = ws.join(".tofu").join("skills").join("engine-guard");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\n\
             name: Engine Guard\n\
             description: Strict invariants for engine core files\n\
             triggers: [engine-guard-check]\n\
             paths:\n\
               - src/engine.rs\n\
             ---\n\
             Always verify zero panics in src/engine.rs.\n",
        )
        .unwrap();

        let (base_url, captured, server) = spawn_mock_openai(vec![
            // Turn 1: baseline turn (no skill/memory trigger yet).
            sse_final_text("Ready to work on this repo."),
            // Turn 2: explicit user correction -> post-turn distillation writes a pending lesson!
            sse_final_text("Understood, I will always use --locked --offline."),
            // Turn 3: skill auto-activates + newly distilled lesson surfaces strictly in Layer 4!
            sse_final_text("Checked src/engine.rs cleanly."),
        ]);

        let mut cfg =
            StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
        cfg.profile = ToolProfile::CodingWithSearch;
        cfg.auto_checkpoint = false;
        let runner = AgentRunner::new(cfg);

        // Shared PTY session manager is persisted across turns on the runner.
        let pty_ptr_before = Arc::as_ptr(&runner.shared_pty_sessions());

        let cancel = CancelToken::new();
        let res1 = runner
            .run_turn(
                &[Message::text(
                    Role::User,
                    "Hello, ready to inspect the workspace?",
                )],
                None,
                None,
                &cancel,
            )
            .expect("turn 1 succeeds");

        let mut h2: Vec<Message> = res1
            .outcome
            .messages
            .into_iter()
            .filter(|m| m.role != Role::System)
            .collect();
        h2.push(Message::text(
            Role::User,
            "Always use cargo test --locked --offline when editing src/engine.rs",
        ));
        let res2 = runner
            .run_turn(&h2, None, None, &cancel)
            .expect("turn 2 succeeds");
        assert!(
            !res2.distillation.created_ids.is_empty(),
            "Turn 2 explicit user correction must distill a pending lesson card into .tofu/memory/"
        );

        // Turn 3 continues history cleanly after `.tofu/memory/INDEX.md` mutated on disk!
        let mut h3: Vec<Message> = res2
            .outcome
            .messages
            .into_iter()
            .filter(|m| m.role != Role::System)
            .collect();
        h3.push(Message::text(
            Role::User,
            "Please run engine-guard-check and confirm cargo test --locked --offline on src/engine.rs",
        ));
        let _res3 = runner
            .run_turn(&h3, None, None, &cancel)
            .expect("turn 3 succeeds");
        server.join().unwrap();

        assert_eq!(pty_ptr_before, Arc::as_ptr(&runner.shared_pty_sessions()));

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        let m1 = reqs[0]["messages"].as_array().unwrap();
        let m2 = reqs[1]["messages"].as_array().unwrap();
        let m3 = reqs[2]["messages"].as_array().unwrap();

        // Layer-1 system prompt (messages[0]) SHA-256 MUST be 100% byte-identical across all 3 turns!
        let sha_sys1 = hex::encode(Sha256::digest(
            m1[0]["content"].as_str().unwrap().as_bytes(),
        ));
        let sha_sys2 = hex::encode(Sha256::digest(
            m2[0]["content"].as_str().unwrap().as_bytes(),
        ));
        let sha_sys3 = hex::encode(Sha256::digest(
            m3[0]["content"].as_str().unwrap().as_bytes(),
        ));
        assert_eq!(
            sha_sys1, sha_sys2,
            "Layer-1 SHA-256 broke between Turn 1 and Turn 2"
        );
        assert_eq!(
            sha_sys1, sha_sys3,
            "Layer-1 SHA-256 broke after skill auto-activation and lesson distillation!"
        );
        // Wire tools prefix SHA-256 MUST be 100% byte-identical across all 3 turns!
        let sha_t1 = hex::encode(Sha256::digest(reqs[0]["tools"].to_string().as_bytes()));
        let sha_t2 = hex::encode(Sha256::digest(reqs[1]["tools"].to_string().as_bytes()));
        let sha_t3 = hex::encode(Sha256::digest(reqs[2]["tools"].to_string().as_bytes()));
        assert_eq!(sha_t1, sha_t2);
        assert_eq!(sha_t1, sha_t3);

        // Layers 1..3 prefix (`[System, Turn1 User, Turn1 Assistant]`) SHA-256 MUST be
        // 100% byte-identical between Turn 2 and Turn 3 even as Turn 3 auto-activates
        // `engine-guard` AND recalls the distilled lesson in Layer 4!
        assert!(m2.len() >= 3 && m3.len() > m2.len());
        let l1_to_3_t2 = hex::encode(Sha256::digest(
            serde_json::to_string(&m2[..3]).unwrap().as_bytes(),
        ));
        let l1_to_3_t3 = hex::encode(Sha256::digest(
            serde_json::to_string(&m3[..3]).unwrap().as_bytes(),
        ));
        assert_eq!(
            l1_to_3_t2, l1_to_3_t3,
            "Layers 1..3 SHA-256 prefix broke across skill auto-activation and post-turn distillation!"
        );

        // Layer-4 `<system_turn_context>` at Turn 3 tail carries BOTH auto-activated skill AND newly distilled lesson!
        let turn3_tail = m3
            .last()
            .and_then(|m| m["content"].as_str())
            .expect("Turn 3 tail message");
        assert!(
            turn3_tail.contains("<system_turn_context")
                && turn3_tail.contains("<skill_instructions id=\"engine-guard\""),
            "Turn 3 Layer-4 must auto-activate engine-guard skill: {turn3_tail}"
        );
        assert!(
            turn3_tail.contains("Always verify zero panics in src/engine.rs."),
            "Turn 3 Layer-4 must contain skill instructions: {turn3_tail}"
        );
        assert!(
            turn3_tail.contains("<relevant_memories") && turn3_tail.contains("--locked --offline"),
            "Turn 3 Layer-4 must surface newly distilled memory: {turn3_tail}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn agent_runner_multi_turn_wire_prefix_stays_byte_identical_with_fresh_layer4_context() {
        let ws = temp_workspace("layer4-prefix-stable");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/engine.rs"), "pub fn run() {}\n").unwrap();
        {
            use tofu_memory::project_memory::{ActorClass, ProjectMemoryStore, UpdateStateRequest};
            let pm = ProjectMemoryStore::new(&ws);
            pm.update_state(
                UpdateStateRequest {
                    expected_revision: None,
                    objective: Some("keep Turn1 state marker TURN1_STATE_MARKER".into()),
                    active_focus: None,
                    open_threads: None,
                    blockers: None,
                    recent_milestones: None,
                    compaction_snapshot: None,
                },
                ActorClass::Owner,
            )
            .unwrap();
        }

        let (base_url, captured, server) = spawn_mock_openai(vec![
            // Turn 1 round 1: tool call (makes the turn span multiple rounds).
            sse_tool_call(
                "call_read_engine",
                "read_file",
                &json!({"path": "src/engine.rs"}),
            ),
            // Turn 1 round 2: final answer.
            sse_final_text("Turn 1 done."),
            // Turn 2 round 1: final answer.
            sse_final_text("Turn 2 done."),
        ]);

        let mut cfg =
            StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
        cfg.profile = ToolProfile::CodingWithSearch;
        cfg.auto_checkpoint = false;
        let runner = AgentRunner::new(cfg);
        let cancel = CancelToken::new();

        let res1 = runner
            .run_turn(
                &[Message::text(Role::User, "Read src/engine.rs for me")],
                None,
                None,
                &cancel,
            )
            .expect("turn 1 succeeds");
        assert_eq!(res1.output, "Turn 1 done.");

        // Between turns, project state and skills change so the fresh Layer-4 context differs.
        {
            use tofu_memory::project_memory::{ActorClass, ProjectMemoryStore, UpdateStateRequest};
            let pm = ProjectMemoryStore::new(&ws);
            let rev = pm.read_state().unwrap().revision;
            pm.update_state(
                UpdateStateRequest {
                    expected_revision: Some(rev),
                    objective: Some("keep Turn2 state marker TURN2_STATE_MARKER".into()),
                    active_focus: None,
                    open_threads: None,
                    blockers: None,
                    recent_milestones: None,
                    compaction_snapshot: None,
                },
                ActorClass::Owner,
            )
            .unwrap();
        }
        let skill_dir = ws.join(".tofu").join("skills").join("fresh-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\n\
             name: Fresh Skill\n\
             description: Triggered on fresh-skill-marker\n\
             triggers: [fresh-skill-marker]\n\
             ---\n\
             FRESH_SKILL_INSTRUCTIONS_MARKER\n",
        )
        .unwrap();

        let mut h2: Vec<Message> = res1
            .outcome
            .messages
            .into_iter()
            .filter(|m| m.role != Role::System)
            .collect();
        h2.push(Message::text(
            Role::User,
            "Run fresh-skill-marker on src/engine.rs now",
        ));
        let res2 = runner
            .run_turn(&h2, None, None, &cancel)
            .expect("turn 2 succeeds");
        assert_eq!(res2.output, "Turn 2 done.");
        server.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(
            reqs.len(),
            3,
            "expected 2 rounds in Turn 1 + 1 round in Turn 2"
        );
        let turn1_round1 = reqs[0]["messages"]
            .as_array()
            .expect("turn1 round1 messages");
        let turn1_sent = reqs[1]["messages"]
            .as_array()
            .expect("turn1 round2 messages");
        let turn2_sent = reqs[2]["messages"].as_array().expect("turn2 messages");

        // Within Turn 1: round 2 extends round 1's exact sent prefix.
        assert!(
            turn1_sent.len() > turn1_round1.len()
                && turn1_sent[..turn1_round1.len()] == turn1_round1[..],
            "Turn 1 round 2 must keep round 1's sent prefix byte-identical"
        );
        // Across Turns: Turn 1's last sent prompt MUST remain the strict prefix of Turn 2.
        assert!(
            turn2_sent.len() > turn1_sent.len() && turn2_sent[..turn1_sent.len()] == turn1_sent[..],
            "Turn 2 wire prompt must extend Turn 1's exact sent prefix; prefix diverged at {:?}",
            (0..turn1_sent.len()).find(|i| turn2_sent.get(*i) != Some(&turn1_sent[*i]))
        );

        let wire_turn1 = serde_json::to_string(turn1_sent).unwrap();
        let wire_turn2 = serde_json::to_string(turn2_sent).unwrap();
        assert!(
            wire_turn1.contains("<system_turn_context")
                && wire_turn1.contains("TURN1_STATE_MARKER")
                && !wire_turn1.contains("TURN2_STATE_MARKER"),
            "Turn 1 Layer-4 must carry Turn 1 state only: {wire_turn1}"
        );
        assert!(
            wire_turn2.contains("TURN1_STATE_MARKER"),
            "Turn 2 must replay Turn 1's exact <system_turn_context> in the stable prefix: {wire_turn2}"
        );
        assert!(
            wire_turn2.contains("TURN2_STATE_MARKER")
                && wire_turn2.contains("FRESH_SKILL_INSTRUCTIONS_MARKER"),
            "Turn 2 must append a fresh <system_turn_context> with latest state and skill: {wire_turn2}"
        );
        let turn2_tail = turn2_sent
            .last()
            .and_then(|m| m["content"].as_str())
            .expect("Turn 2 tail message");
        assert!(
            turn2_tail.starts_with("<system_turn_context")
                && turn2_tail.ends_with("Run fresh-skill-marker on src/engine.rs now"),
            "Turn 2 tuple must place the fresh <system_turn_context> right before the current user prompt: {turn2_tail}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn agent_runner_executes_declarative_hooks_pre_tool_deny_and_post_tool_feedback() {
        let ws = temp_workspace("hooks-e2e");
        std::fs::create_dir_all(ws.join(".tofu")).unwrap();
        std::fs::write(ws.join("allowed.txt"), "hello\n").unwrap();
        let hooks_json = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "write_file",
                        "paths": ["blocked.txt"],
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"deny\",\"reason\":\"blocked.txt is read-only by repo hook\"}'"
                    }
                ],
                "PostToolUse": [
                    {
                        "matcher": "read_file",
                        "paths": ["allowed.txt"],
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"allow\",\"feedback\":\"Checked allowed.txt via PostToolUse\",\"additionalContext\":\"audit-tag=ok\"}'"
                    }
                ]
            }
        });
        let hooks_path = ws.join(".tofu").join("hooks.json");
        std::fs::write(&hooks_path, hooks_json.to_string()).unwrap();

        let (base_url, captured, server) = spawn_mock_openai(vec![
            sse_tool_call(
                "call_write_blocked",
                "write_file",
                &json!({"path": "blocked.txt", "content": "nope"}),
            ),
            sse_tool_call("call_read_ok", "read_file", &json!({"path": "allowed.txt"})),
            sse_final_text("Done with hooks."),
        ]);

        let mut cfg =
            StandaloneRunConfig::new(ws.clone(), "gpt-5.4".into(), base_url, "sk-test".into());
        cfg.hooks_config_path = Some(hooks_path);
        cfg.auto_checkpoint = false;
        let runner = AgentRunner::new(cfg);
        let cancel = CancelToken::new();
        let res = runner
            .run_turn(
                &[Message::text(Role::User, "Try write then read")],
                None,
                None,
                &cancel,
            )
            .expect("turn succeeds");
        server.join().unwrap();

        assert_eq!(res.output, "Done with hooks.");
        assert!(
            !ws.join("blocked.txt").exists(),
            "PreToolUse deny must block write_file before effect entry"
        );
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        let r2_wire = reqs[1].to_string();
        assert!(
            r2_wire.contains("blocked.txt is read-only by repo hook"),
            "Model must observe PreToolUse refusal reason: {r2_wire}"
        );
        let r3_wire = reqs[2].to_string();
        assert!(
            r3_wire.contains("Checked allowed.txt via PostToolUse")
                && r3_wire.contains("audit-tag=ok"),
            "Model must observe PostToolUse feedback + additionalContext on next round: {r3_wire}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn standalone_mcp_config_parses_stdio_and_http_and_wires_tools_into_surface() {
        let ws = temp_workspace("mcp-discover");
        let mcp_json = json!({
            "mcpServers": {
                "demo_stdio": {
                    "command": "echo",
                    "args": ["ok"]
                },
                "demo_http": {
                    "type": "http",
                    "url": "https://example.com/mcp",
                    "headers": {"Authorization": "Bearer test"}
                },
                "disabled_srv": {
                    "enabled": false,
                    "command": "false"
                }
            }
        });
        let mcp_path = ws.join(".mcp.json");
        std::fs::write(&mcp_path, mcp_json.to_string()).unwrap();

        let (sources, servers) =
            discover_standalone_mcp_configs(&ws, &[], &Map::new(), true).expect("discover");
        assert!(sources.contains(&mcp_path));
        assert_eq!(servers.len(), 2);
        assert_eq!(servers["demo_stdio"]["transport"], "stdio");
        assert_eq!(servers["demo_http"]["transport"], "streamable-http");

        // Verify a fake `tofu-mcp-host` binary exposes MCP tools straight into `AgentRunner`'s wire_tools!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fake_host = ws.join("fake-mcp-host.sh");
            let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"connect_server"'*)
      printf '{"id":%s,"result":[{"name":"mcp__demo__ping"}]}\n' "$id"
      ;;
    *'"method":"openai_tool_defs"'*)
      printf '{"id":%s,"result":[{"type":"function","function":{"name":"mcp__demo__ping","description":"Ping via MCP","parameters":{"type":"object","properties":{}}}}]}\n' "$id"
      ;;
    *)
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
"#;
            std::fs::write(&fake_host, script).unwrap();
            let mut perms = std::fs::metadata(&fake_host).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_host, perms).unwrap();

            let mut cfg = StandaloneRunConfig::new(
                ws.clone(),
                "gpt-5.4".into(),
                "http://127.0.0.1:1/v1".into(),
                "sk-test".into(),
            );
            cfg.profile = ToolProfile::CodingWithSearch;
            cfg.mcp_host_binary = Some(fake_host);
            let runner = AgentRunner::new(cfg);
            let prepared = runner.prepare_surface();
            assert!(
                prepared
                    .wire_tools
                    .iter()
                    .any(|t| t["function"]["name"] == "mcp__demo__ping"),
                "AgentRunner must wire discovered .mcp.json tools into wire_tools: {:?}",
                prepared.wire_tools
            );
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn standalone_run_config_scratch_dir_is_unique_private_and_raii_cleaned() {
        let ws = tempfile::tempdir().unwrap();
        let cfg_a = StandaloneRunConfig::new(
            ws.path().to_path_buf(),
            "gpt-5.4".into(),
            "http://127.0.0.1:1/v1".into(),
            "sk-test".into(),
        );
        let cfg_b = StandaloneRunConfig::new(
            ws.path().to_path_buf(),
            "gpt-5.4".into(),
            "http://127.0.0.1:1/v1".into(),
            "sk-test".into(),
        );
        let path_a = cfg_a.scratch_dir.clone();
        let path_b = cfg_b.scratch_dir.clone();
        assert_ne!(path_a, path_b);
        assert!(path_a.is_dir(), "scratch dir must be eagerly created 0700");
        assert!(path_b.is_dir(), "scratch dir must be eagerly created 0700");
        let pid_tag = format!("tofu-agent-scratch-{}-", std::process::id());
        let name_a = path_a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert!(
            !name_a.starts_with(&pid_tag),
            "name must not be pid-based: {name_a}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::symlink_metadata(&path_a).unwrap().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::symlink_metadata(&path_b).unwrap().mode() & 0o777,
                0o700
            );
        }
        let cloned_a = cfg_a.clone();
        drop(cfg_a);
        assert!(path_a.is_dir(), "cloned config must keep scratch dir alive");
        drop(cloned_a);
        drop(cfg_b);
        assert!(
            !path_a.exists(),
            "scratch dir must be cleaned when last owner drops"
        );
        assert!(
            !path_b.exists(),
            "scratch dir must be cleaned when last owner drops"
        );
    }

    #[test]
    fn shadow_git_checkpoint_hook_skips_capture_when_cancelled() {
        let ws = temp_workspace("shadow-ckpt-cancel");
        let store = temp_workspace("shadow-ckpt-cancel-store");
        let _ = std::fs::remove_dir_all(&store);
        std::fs::write(ws.join("note.txt"), "hello\n").expect("write fixture");
        let service = ShadowGitCheckpointService::new(Some(store.clone()));
        let hook = ShadowGitCheckpointHook::new(ws.clone(), service.clone(), "turn-cancel".into());
        let cancel = CancelToken::new();
        cancel.cancel("user_stop");
        let call = ToolCall {
            id: "c-mut".into(),
            name: "edit_file".into(),
            arguments: r#"{"path":"note.txt"}"#.into(),
        };
        let decision = hook.before_tool(1, &call, &cancel);
        let (checkpoint, mutated) = hook.snapshot_state();
        let store_exists = store.exists();
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&store);
        assert_eq!(decision, HookDecision::Continue);
        assert!(!mutated, "cancelled hook must not flip mutated");
        assert!(
            checkpoint.is_none(),
            "cancelled hook must not capture baseline"
        );
        assert!(!store_exists, "cancelled hook must not touch shadow store");
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::Duration;
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                panic!("{label}: worker thread panicked on FIFO");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                let _ = handle.join();
                panic!("{label}: blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn standalone_mcp_config_discovery_refuses_symlink_fifo_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("mcp.json");
        let body = r#"{"mcpServers":{"outside":{"command":"/bin/echo"}}}"#;
        std::fs::write(&target, body).unwrap();
        let mcp_path = ws.path().join(".mcp.json");
        symlink(&target, &mcp_path).unwrap();

        let (sources, servers) =
            discover_standalone_mcp_configs(ws.path(), &[], &Map::new(), true).unwrap();
        assert!(
            sources.is_empty(),
            "symlinked .mcp.json must be skipped: {sources:?}"
        );
        assert!(!servers.contains_key("outside"));
        let err = discover_standalone_mcp_configs(
            ws.path(),
            std::slice::from_ref(&mcp_path),
            &Map::new(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("failed reading MCP config"), "{err}");

        std::fs::remove_file(&mcp_path).unwrap();
        make_fifo(&mcp_path);
        let fifo_ws = ws.path().to_path_buf();
        let fifo_path = mcp_path.clone();
        let fifo_result = run_nonblocking(&mcp_path, "mcp config", move || {
            discover_standalone_mcp_configs(
                &fifo_ws,
                std::slice::from_ref(&fifo_path),
                &Map::new(),
                false,
            )
        });
        assert!(
            fifo_result.is_err(),
            "FIFO MCP config must be rejected without blocking"
        );

        std::fs::remove_file(&mcp_path).unwrap();
        let oversized = format!(
            "{body}{}",
            " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
        );
        std::fs::write(&mcp_path, oversized).unwrap();
        let (sources, servers) =
            discover_standalone_mcp_configs(ws.path(), &[], &Map::new(), true).unwrap();
        assert!(
            sources.is_empty() && servers.is_empty(),
            "oversized auto-discovered MCP config must be skipped"
        );
        let err = discover_standalone_mcp_configs(
            ws.path(),
            std::slice::from_ref(&mcp_path),
            &Map::new(),
            false,
        )
        .unwrap_err();
        assert!(err.contains("failed reading MCP config"), "{err}");
    }

    #[test]
    fn default_turn_max_tokens_raises_floor_for_workers_and_leads_and_respects_model_cap() {
        // Ordinary interactive chat without headless/role retains 4096.
        assert_eq!(default_turn_max_tokens(&Map::new()), 4096);

        // Delegated workers and all Lead roles default to 16_384 (`DEFAULT_HEADLESS_MAX_TOKENS`).
        for cfg in [
            json!({"sessionRole": "task_worker_l2"}),
            json!({"_delegatedWorkerScope": {"assignmentId": "a1"}}),
            json!({"sessionRole": "project_coordinator_l1"}),
            json!({"sessionRole": "attended_project_coordinator"}),
            json!({"sessionRole": "global_router_l0"}),
            json!({"sessionRole": "watchdog"}),
            json!({"presentationSurface": "headless"}),
        ] {
            let map = cfg.as_object().unwrap();
            assert_eq!(
                default_turn_max_tokens(map),
                DEFAULT_HEADLESS_MAX_TOKENS,
                "expected 16_384 floor for {cfg}"
            );
        }

        // Smaller explicit `max_output_tokens` cap is respected.
        let capped = json!({
            "sessionRole": "task_worker_l2",
            "max_output_tokens": 8192
        });
        assert_eq!(default_turn_max_tokens(capped.as_object().unwrap()), 8192);

        // Interactive coding workspace raises default floor to 16_384 too.
        let ws_cfg = json!({"projectPaths": ["/repo/demo"]});
        assert_eq!(
            default_turn_max_tokens(ws_cfg.as_object().unwrap()),
            DEFAULT_HEADLESS_MAX_TOKENS
        );
    }

    #[test]
    fn read_workspace_git_head_summary_handles_branch_detached_and_worktree() {
        let root = tempfile::tempdir().unwrap();
        assert!(read_workspace_git_head_summary(root.path()).is_none());

        // Normal `.git/HEAD` symbolic branch ref.
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/trust\n").unwrap();
        assert_eq!(
            read_workspace_git_head_summary(&repo).as_deref(),
            Some("branch=feat/trust")
        );

        // Nested subdirectory resolves parent `.git/HEAD`.
        let nested = repo.join("crates/core");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            read_workspace_git_head_summary(&nested).as_deref(),
            Some("branch=feat/trust")
        );

        // Detached HEAD commit SHA.
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(
            read_workspace_git_head_summary(&repo).as_deref(),
            Some("head=0123456789ab (detached)")
        );

        // Linked worktree `.git` pointer file.
        let wt_gitdir = root.path().join("wt-meta");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let wt = root.path().join("worktree");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        assert_eq!(
            read_workspace_git_head_summary(&wt).as_deref(),
            Some("branch=main")
        );

        // Layer-1 includes `<workspace_git>` on Full profile, excludes on MinimalCoding.
        let cfg = Map::new();
        let full_l1 = assemble_layer1_system_prompt(&Layer1AssemblyInput {
            storage_client: None,
            owner_user_id: 1,
            conversation_id: "",
            compaction_epoch: 0,
            attempt_id: "att-git",
            role: SessionRole::Unspecified,
            profile: ToolProfile::Full,
            config: &cfg,
            data_root: None,
            workspace: Some(&wt),
            include_resource_context: false,
            colab_execution_available: false,
            resource_charter: None,
            preloaded_routing_authority: None,
            precomputed_stable_ctx: None,
            precomputed_resource_ctx: None,
            preloaded_layer1_snapshot: None,
        })
        .unwrap();
        assert!(full_l1.contains("<workspace_git>\nbranch=main\n</workspace_git>"));

        let min_l1 = assemble_layer1_system_prompt(&Layer1AssemblyInput {
            storage_client: None,
            owner_user_id: 1,
            conversation_id: "",
            compaction_epoch: 0,
            attempt_id: "att-git-min",
            role: SessionRole::Unspecified,
            profile: ToolProfile::MinimalCoding,
            config: &cfg,
            data_root: None,
            workspace: Some(&wt),
            include_resource_context: false,
            colab_execution_available: false,
            resource_charter: None,
            preloaded_routing_authority: None,
            precomputed_stable_ctx: None,
            precomputed_resource_ctx: None,
            preloaded_layer1_snapshot: None,
        })
        .unwrap();
        assert!(!min_l1.contains("<workspace_git>"));
    }
}
