//! The agent loop of one Turn attempt, composed from the policy modules.
//!
//! Responsibility: drive rounds until the attempt settles exactly once.
//! Each round: take committed steers at the boundary, request the model on
//! the model `fallback` selects, decide the outcome (accept, resend, fall
//! back, re-run the turn, fail), run the requested tool calls in parallel
//! behind their effect intents, checkpoint the protocol-valid history and
//! commit the round's events before publishing them. A Stop is accepted by
//! the cancel token and settled here; a drain/restart stop saves the
//! checkpoint first and settles paused. Python owners replaced:
//! `packages/tofu-core-rs/src/engine`, `_tool_dispatch_round`,
//! `_finalize`, `packages/tofu-tasks/src`, `packages/tofu-tasks/src`.
//!
//! Observable rules pinned against the Python loop (`tests/rust_parity_engine`):
//! the terminal event is always `done` (an error settles `done` with
//! `finishReason=error` and an error envelope); a stream that ends in tool
//! calls announces `tool_start` while streaming (first attempt of a round)
//! and then resets the live text (`delta_reset`); a refusal's partial text is
//! reset before `model_fallback`; a dropped stream resets, closes the round
//! and consumes a retry from the existing Turn budget before it can resend
//! in a new round; a whole-turn re-run
//! (`turn_retry`) closes the round and emits `retry_reset`.
//!
//! Entry point: `run(&SessionConfig, Vec<Message>, &Ports, &CancelToken)`.
//! The loop is synchronous and deterministic: time and randomness enter only
//! through ports (`Ports::pause`), so a scripted session replays exactly.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

pub(super) mod attended_tool_budget;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::cancel::CancelToken;
use super::checkpoint::{
    build_checkpoint_cached, settle_plan, CheckpointInput, CheckpointMessageCache,
};
use super::context::{
    compact_after_context_overflow, enforce_context_before_round, maybe_offload_large_tool_result,
    ArtifactOffloadPort, ContextBudgetConfig, ContextEnforcement, OverflowCompaction,
    DEFAULT_MAX_INLINE_TOOL_CHARS,
};
use super::context::{ScheduledSummary, ScheduledSummarySource};
use super::cost::TurnUsageTotals;
use super::events::{Emitter, EventRefused};
use super::fallback::{
    auto_retry_turn, http_error_kind, FailureKind, FallbackDecision, FallbackState,
    FALLBACK_REASON_CHAR_LIMIT,
};
use super::intent_stall::{
    delivered_answer, detect_failing_cycle, detect_redundant_cycle, detect_same_error_stall,
    format_command_timeout_recovery_suffix, format_failing_cycle_recovery_suffix,
    format_redundant_cycle_recovery_suffix, format_same_error_stall_recovery_suffix,
    has_post_edit_diagnostic_error, is_command_timeout_result, is_empty_length_truncation,
    is_silent_turn, paragraph_separator, parse_end_turn_reason, stall_decision, StallDecision,
    StallInputs, ToolCallFingerprint, ToolResultMeta, ToolRoundOutcome, DIAGNOSTIC_ERROR_BADGE,
    EMPTY_LENGTH_RECOVERY_TEXT, REASON_EMPTY_LENGTH_TRUNCATION,
};
use super::ports::{
    ApprovalDecision, ApprovalGatePort, CompactionWorkerPort, ContextLedgerPort, DurableStore,
    EventSink, HarnessHook, HookDecision, LedgerFrame, LedgerTickets, LedgerViewWatermark,
    ProviderPort, ProviderRequest, RedactingEventSink, SettleDecision, StoreError, StreamItem,
    ToolPort, WorkingFactWireInput, FILE_WRITE_PREPARED,
};
use super::redaction::{
    redact_creation_receipt, redact_tool_content, redact_tool_run, SettlementRedactor,
};
use super::settlement::{stop_done_event, TerminalCandidate, TerminalKind, TurnSettlement};
use super::steer::{delivery_record, inject_steers, take_steers, SteerLedger};
use super::tool_diagnostics::{emit_tool_failure, ToolFailureLog};
use super::tool_effect::{
    decide_entry, intent_event, plan_effect, project_failure, settle_effect, EffectScope,
    EntryDecision, EntryRefusal, ExecutionEffect, FailureContext, RecoveryPolicy, ToolFailure,
    TypedToolError, INTENT_NOT_ACKNOWLEDGED,
};
use super::tool_repair::{
    parse_and_repair_tool_arguments, parse_and_repair_tool_arguments_for_finish,
    truncated_tool_call_error,
};
use super::types::{
    EffectClass, Message, MessageImage, MessageVideo, ProviderOutcome, RaisedClass, ReasoningBlock,
    Role, ToolCall, ToolRun,
};
use crate::pyjson::{dumps_spaced, py_prefix};
use tofu_contracts::compaction_archive::{
    LEDGER_SYNTHETIC_ARCHIVE_PREFIX, LEDGER_SYNTHETIC_RECEIPT_STATUS,
    LEDGER_SYNTHETIC_SNAPSHOT_KIND, LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND,
};

/// `turn_retry._AUTO_TURN_RETRY_MAX` is the default of the per-task
/// `autoTurnRetryMax` config; the session takes the resolved value.
pub use super::fallback::AUTO_TURN_RETRY_MAX;

/// `_execute._argument_preview`: `json.dumps(args)[:300]`.
pub(crate) const ARGUMENT_PREVIEW_CHARS: usize = 300;

pub struct SessionConfig {
    pub task_id: String,
    pub attempt_id: String,
    pub turn_id: String,
    pub owner_user_id: u64,
    pub primary_model: String,
    /// The configured fallback model; `None` (or equal to the primary) means
    /// a refusal has nowhere to go and settles as a model refusal.
    pub fallback_model: Option<String>,
    /// A resumed attempt runs on the accepted model, never the last fallback.
    pub resumed_accepted_model: Option<String>,
    /// The task's `autoTurnRetryMax` (default `AUTO_TURN_RETRY_MAX`).
    pub auto_turn_retry_max: u32,
}

pub struct Ports<'a> {
    pub provider: &'a dyn ProviderPort,
    pub tools: &'a dyn ToolPort,
    pub store: &'a dyn DurableStore,
    pub sink: &'a dyn EventSink,
    pub redactor: &'a dyn SettlementRedactor,
    /// Waits `seconds` (provider backoff). The host sleeps; replay records.
    pub pause: &'a (dyn Fn(f64) + Sync),
}

/// Optional production runtime capabilities enabled by `tofu-engine serve`
/// while keeping default `run` / `run_with_content` replay parity byte-identical.
#[derive(Default)]
pub struct RuntimeOptions<'a> {
    /// Automatic context budget enforcement & L2 summary compaction.
    pub context_budget: Option<ContextBudgetConfig>,
    /// Fenced owner's summary at an eligible plain-text model boundary.
    pub scheduled_summary: Option<&'a dyn ScheduledSummarySource>,
    /// Durable artifact offloader for oversized tool results (`tool_compacted`).
    pub artifact_offloader: Option<&'a dyn ArtifactOffloadPort>,
    /// Repair & schema-validate malformed tool arguments before effect entry.
    pub enable_tool_input_repair: bool,
    /// Optional per-tool JSON schemas used for argument coercion & validation.
    pub tool_schemas: Option<&'a HashMap<String, Value>>,
    /// Speculatively execute safe `EffectClass::ReadOnly` tool calls on OS
    /// threads while the provider response is still streaming (attempt == 0).
    pub enable_streaming_tool_exec: bool,
    /// Emit contracted `round_usage` events after each accepted round.
    pub emit_round_usage: bool,
    /// Optional human-approval gate checked before mutating tool entry.
    pub approval_gate: Option<&'a dyn ApprovalGatePort>,
    /// Optional unified context ledger. When bound, every committed round is
    /// appended and every request is compiled from the four-layer view; the
    /// legacy in-memory history still feeds checkpoints and recovery.
    pub ledger: Option<LedgerBinding<'a>>,
    /// When true (e.g., Coordinator / Lead turns), nudge prose-only replies
    /// that promise dispatch/delegation without issuing any tool call.
    pub require_action_on_open_work: bool,
    /// When true (production hosts that only inspect counts/summary and persist
    /// events directly through `DurableStore`), omit retaining every
    /// `ProviderRequest`, emitted `Value` event, and raw usage round in
    /// `SessionOutcome` to avoid quadratic heap retention across long Turns.
    pub omit_trace_history: bool,
    /// Ordered healthy fallback model chain compiled by runtime routing
    /// (explicit `fallback_model` first, followed by cost-optimal healthy
    /// owner-authorized alternatives for automatic quota failover).
    pub fallback_models: Vec<String>,
    /// When true (`disableModelFallback`), never cross-model switch on failure
    /// (same-model multi-source failover inside the provider still runs).
    pub fallback_disabled: bool,
    /// Optional per-request cap override for `FallbackState`'s same-model
    /// transient 429 retry budget (`fallbackMax429Attempts`).
    pub fallback_429_max_override: Option<i64>,
    /// Ranked upstream provider identifiers for each logical model in the route
    /// map, used to diversify cross-source failover and annotate fallback notices.
    pub model_providers: HashMap<String, Vec<String>>,
    /// Declared capability tags (e.g. `"text"`, `"vision"`, `"video"`) per
    /// logical model, used to preserve required multimodal/tool capabilities
    /// during automatic cross-model failover.
    pub model_capabilities: HashMap<String, Vec<String>>,
    /// Known context window sizes (tokens) per logical model, used by
    /// `ContextOverflow` recovery and availability failover to keep prompts
    /// within the destination's context capacity.
    pub model_context_windows: HashMap<String, u64>,
    /// Declared reasoning support per logical model (`true` when
    /// `inference_profile.reasoning.support == "supported"` or `"thinking"` is
    /// declared; `false` when explicitly unsupported), used to prefer
    /// reasoning-capable models during failover when reasoning is active.
    pub model_reasoning_supported: HashMap<String, bool>,
    /// When true, the Turn carries an active reasoning intent (e.g.
    /// `thinkingDepth` not `"off"`/`"default"`), so availability failover
    /// prefers reasoning-capable healthy models before degrading gracefully to
    /// non-reasoning models.
    pub request_wants_reasoning: bool,
    /// Optional unified [`SupplyHealthAuthority`] enabling observable
    /// `supply_wait` SSE events and instant recovery wakeups.
    pub supply_authority: Option<Arc<tofu_model_routing::resilience::SupplyHealthAuthority>>,
    /// Optional startup failover event emitted via the session's own monotonic
    /// `Emitter` when primary route resolution failed over before Round 1.
    pub startup_fallback_event: Option<tofu_contracts::generated_events_v1::ModelFallbackEvent>,
    /// Optional live availability probe returning currently healthy (non-Open)
    /// provider identifiers for a logical model. When `Some`, models with zero
    /// healthy providers are skipped in 0 ms and candidates on providers other
    /// than those already rate-limited/exhausted this round are preferred.
    pub healthy_providers_for_model: Option<&'a (dyn Fn(&str) -> Vec<String> + Sync)>,
    /// Composable lifecycle hooks executed around tool calls and round boundaries.
    pub hooks: Vec<Arc<dyn HarnessHook>>,
    /// Durable committed thinking lane adopted from a recovered source attempt
    /// (paired with the `content` argument passed to [`run_with_runtime`]).
    pub resumed_committed_thinking: String,
    /// Optional cooperative planned-restart quiesce probe backed by
    /// `ActiveTurnRegistry::is_quiescing`. When it returns `true`, the loop
    /// checkpoints and yields cleanly at the next protocol-valid boundary.
    pub is_quiescing: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Optional callback invoked strictly after a clean boundary checkpoint
    /// commits while quiescing (wired to `ActiveTurnRegistry::mark_resumable_boundary`).
    pub on_resumable_boundary: Option<&'a (dyn Fn() + Sync)>,
    /// Durable background-command receipts whose full texts are already
    /// appended to the initial messages (proactive Wake Turns). Seeded into
    /// [`BackgroundReceiptLedger`] alongside mid-turn round-boundary and
    /// `poll`-delivered receipts so every carrier confirms under the same
    /// verified-provider-return invariant. Empty on ordinary attempts.
    #[allow(private_interfaces)]
    pub initial_background_receipts: Vec<super::tools::command_background_wake::BackgroundReceipt>,
    /// Owning conversation id stamped into `event=tool.failed` diagnostics so
    /// `tofu inspect-conversation <id>` and the diagnostics endpoint can match
    /// the failure log line by whole id.
    pub conversation_id: String,
    /// Starting `Emitter` sequence when continuing an attempt that already
    /// committed durable events (e.g. external-runtime failover to native).
    /// Zero defaults to `1`.
    pub initial_event_seq: i64,
    /// Number of rounds already emitted on this attempt before entering the
    /// native loop (e.g. external-runtime failover). The first native round
    /// emits `roundNum = initial_round_offset + 1`.
    pub initial_round_offset: u32,
    /// Next tool round number when continuing an attempt whose prior phase
    /// already emitted tool rounds. Zero defaults to `1`.
    pub initial_tool_round_num: u32,
    /// Optional compiled ledger view prefetched concurrently in Group B so
    /// `prepare_ledger` skips a duplicate `turn.ledger.compile_view` RPC.
    pub precompiled_ledger_view: Option<super::ports::CompiledRoundContext>,
    /// Exact count of prior-turn `Role::Tool` messages present in the initial
    /// `messages` prefix. `Some(n)` is supplied by checkpoint adoption so
    /// multi-hop resumes preserve the Turn's exact baseline; `None` infers the
    /// count from `messages` on fresh Attempts (`resumed_accepted_model.is_none()`)
    /// and defaults to `0` on resumed Attempts without an explicit count.
    pub prior_turn_tool_count: Option<usize>,
}

impl RuntimeOptions<'_> {
    /// Attach a composable [`HarnessHook`] to observe rounds and observe/intercept tool calls.
    pub fn with_hook(mut self, hook: Arc<dyn HarnessHook>) -> Self {
        self.hooks.push(hook);
        self
    }
}

pub struct LedgerBinding<'a> {
    pub port: &'a dyn ContextLedgerPort,
    pub worker: Option<&'a dyn CompactionWorkerPort>,
    pub conversation_id: String,
    pub frame_id: u64,
    /// `true` when the initial messages are the new turn's input, so the
    /// engine appends the trailing user message. A recovered attempt passes
    /// `false`: its rounds were already committed before the crash.
    pub append_initial: bool,
    /// `true` only on a genuine crash/cold-resume recovery so `settle_cold_resume`
    /// aligns `projected_*` and collapses stale L0. Ordinary turns keep this
    /// `false` so consecutive turns stay prefix-cache-hot in L0.
    pub cold_resume: bool,
}

/// One settled tool call as the loop recorded it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRecord {
    /// The model round that requested the call (its batch identity).
    pub round: u32,
    pub call: ToolCall,
    pub effect: Option<ExecutionEffect>,
    pub is_error: bool,
    pub result: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FallbackRecord {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub from_provider: Option<String>,
    pub to_provider: Option<String>,
}

/// Everything observable about one run: the settled terminal and the trace
/// the parity boundary projects. `events` is in emission order (intents
/// included) and holds only events whose commit succeeded or is pending
/// with the terminal.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionOutcome {
    pub kind: TerminalKind,
    /// `kind` is a verdict, not proof of durability; only a committed terminal
    /// authorizes completion delivery or successor dispatch.
    pub terminal_committed: bool,
    pub settlement_error: Option<StoreError>,
    pub pending_terminal: Option<TerminalCandidate>,
    pub pending_steer_acks: Vec<Value>,
    pub pending_steer_requeues: Vec<Value>,
    /// Wake-batch `background_command_ack` values whose registration failed
    /// after a verified provider return. The queue rows stay pending (the
    /// host re-drives them from the durable queue), never silently dropped.
    pub pending_background_acks: Vec<Value>,
    pub control_errors: Vec<StoreError>,
    pub finish_reason: Option<String>,
    pub content: String,
    /// Structured `[END_TURN: ...]` declaration captured before display stripping.
    pub end_turn_reason: Option<String>,
    /// True when the assistant explicitly settled with bare `[SILENT]`.
    pub silent: bool,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
    /// Total provider requests issued across all rounds (populated even when
    /// `RuntimeOptions::omit_trace_history` is enabled).
    pub request_count: u32,
    pub requests: Vec<ProviderRequest>,
    pub tools: Vec<ToolRecord>,
    pub fallbacks: Vec<FallbackRecord>,
    pub billing_labels: Vec<String>,
    /// Per-round provider usage payloads captured from accepted `Completed` outcomes.
    pub usage_rounds: Vec<Value>,
    /// Cumulative normalized token & USD cost totals across all accepted rounds.
    pub usage_totals: TurnUsageTotals,
    pub events: Vec<Value>,
    pub messages: Vec<Message>,
}

type PreExecutedMap = HashMap<String, (String, String, ToolRun, f64)>;

#[derive(Debug, Clone)]
struct CachedToolRepair {
    args: Arc<Value>,
    args_json: String,
    repaired_meta: Option<Value>,
}

#[derive(Debug, Clone)]
struct AnnouncedToolMeta {
    call_id: String,
    tool_name: String,
    tool_round_num: u32,
    query: String,
    t_start: f64,
    repaired_meta: Option<Value>,
    /// Cached result of parsing (and optionally schema-repairing) the call's
    /// arguments once at announcement time so speculation, execution, and
    /// settlement reuse the exact parsed `Value` without re-parsing JSON.
    parsed_outcome: Result<CachedToolRepair, super::tool_repair::ToolInputError>,
}

enum RoundEnd {
    Answer {
        text: String,
        tool_calls: Vec<ToolCall>,
        tool_metas: Vec<AnnouncedToolMeta>,
        finish_reason: String,
        reasoning_blocks: Vec<ReasoningBlock>,
        carried_steers: BTreeSet<String>,
        carried_bg_receipts: BTreeSet<String>,
        pre_executed: PreExecutedMap,
    },
    /// The stream ended without a provider finish: resend the identical
    /// request in a new round.
    Resend {
        text_only: bool,
        backoff_s: f64,
    },
    /// A whole-turn re-run (`turn_retry`) after `backoff_s`.
    RetryTurn {
        backoff_s: f64,
        kind: String,
    },
    /// The stream was aborted mid-flight after verbatim runaway suffix
    /// repetition; inject a concise recovery steer and continue next round.
    RecoverRepetition,
    Failed {
        finish_reason: String,
        kind: String,
        detail: String,
    },
    Stopped {
        partial: String,
    },
}

/// Compact per-call metadata maintained regardless of `omit_trace_history` so
/// ledger spans, checkpoint cut analysis, and intent-stall checks run in O(1).
#[derive(Debug, Clone)]
struct CompactToolMeta {
    round: u32,
    name: String,
    arguments: String,
    is_error: bool,
    has_diagnostic_error: bool,
    effect_state: Option<super::tool_effect::EffectState>,
    result_is_interrupted: bool,
    /// Populated only when `is_error == true` (for non-retryable stall checks).
    error_reason: String,
}

struct Loop<'a> {
    config: &'a SessionConfig,
    ports: &'a Ports<'a>,
    runtime: &'a RuntimeOptions<'a>,
    cancel: &'a CancelToken,
    emitter: Emitter,
    fallback: FallbackState,
    /// Active context budget for the currently executing model. Starts from
    /// `runtime.context_budget` and dynamically reconfigures on model failover
    /// so a dead 32K primary never traps a 200K/1M fallback in 15K amnesia.
    active_context_budget: Option<ContextBudgetConfig>,
    ledger: SteerLedger,
    settlement: TurnSettlement,
    pending_events: Vec<Value>,
    /// The ledger-compiled request view for the next provider call.
    request_messages: Option<Vec<std::sync::Arc<Message>>>,
    /// Exact `(ledger_generation, sealed_count, active_watermark)` of the
    /// cached `request_messages` view so normal tool rounds append delta
    /// messages incrementally without recompiling the full history.
    cached_ledger_watermark: Option<LedgerViewWatermark>,
    /// True when the trailing message of `request_messages` resides in the L0
    /// verbatim tail (so its trailing `cache_breakpoint` moves forward on
    /// incremental appends without disturbing Layer 1/2/L1 breakpoints).
    ledger_last_msg_is_l0: bool,
    /// Original `cache_breakpoint = false` `Arc<Message>` for the trailing L0
    /// message so the next incremental append restores it in O(1) without
    /// cloning or discarding its memoized `estimated_tokens`.
    ledger_unmarked_tail: Option<std::sync::Arc<Message>>,
    /// Incremental per-message serialized JSON cache for round checkpoints so
    /// round `k` only serializes newly appended messages.
    checkpoint_cache: CheckpointMessageCache,
    /// Full model-visible history with shared message bodies: rounds clone
    /// the `Arc` list (refcounts) instead of deep-cloning every message.
    /// Materialized into `trace.messages` once at return.
    history: Vec<std::sync::Arc<Message>>,
    /// Number of `Role::Tool` messages in `self.history` originating from
    /// prior completed Turns (e.g. hydrated from the compiled L0 context
    /// ledger at Turn startup), excluded from `resumeWitness.toolRoundCount`.
    prior_turn_tool_count: usize,
    /// Call IDs of the initial prior-turn `Role::Tool` messages so non-ledger
    /// mid-turn compaction of `self.history` keeps `prior_turn_tool_count` exact.
    prior_turn_tool_call_ids: std::collections::HashSet<String>,
    turn_retries: u32,
    stall_nudges: u32,
    /// Recovered presentation and answers vetoed by an intent-stall nudge.
    live_text: String,
    /// Recovered thinking lane matching `live_text` until reset.
    live_thinking: String,
    /// Fallback committed `(content, thinking)` lanes updated strictly when
    /// `delta` / `delta_reset` / `retry_reset` events are acknowledged by the
    /// store (used when `DurableStore::committed_presentation` returns `None`).
    committed_content: String,
    committed_thinking: String,
    /// Set when streamed deltas are discarded uncommitted on cancel or fail to
    /// commit; cleared only after a `delta_reset` or `retry_reset` commits.
    stream_deltas_discarded: bool,
    /// Suppresses checkpointing in `settle_failed` after an unverified tool
    /// settlement failure so a prior clean checkpoint is never overwritten.
    skip_next_checkpoint: bool,
    /// `toolRoundCount` of the most recent cleanly committed empty-prose
    /// checkpoint (`committed_content == ""`, `committed_thinking == ""`),
    /// preventing terminal settlement after a mid-prose interruption/failure
    /// from overwriting that rewindable checkpoint's empty `executionDigest`.
    last_clean_checkpoint_tool_rounds: Option<usize>,
    deadline_usage_unconfirmed: bool,
    interrupted_usage_unconfirmed: bool,
    tool_limit: Option<u64>,
    admitted_tool_calls: u64,
    next_tool_round_num: u32,
    last_request_round: u32,
    bounded_tool_receipt_error: Option<StoreError>,
    tool_settlement_error: Option<StoreError>,
    tool_call_meta: HashMap<String, CompactToolMeta>,
    tool_outcome_order: Vec<String>,
    tool_call_fingerprints: Vec<ToolCallFingerprint>,
    consecutive_repetition_aborts: u32,
    consecutive_empty_length_recoveries: u32,
    /// Deferred-confirm ledger for durable background-command receipts across
    /// all carriers (proactive wake startup, mid-turn round-boundary injection,
    /// and `poll` tool results). Mirrors `ledger: SteerLedger`.
    bg_ledger: super::tools::command_background_wake::BackgroundReceiptLedger,
    trace: SessionOutcome,
}

pub fn run(
    config: &SessionConfig,
    messages: Vec<Message>,
    ports: &Ports,
    cancel: &CancelToken,
) -> SessionOutcome {
    run_with_content(config, messages, String::new(), ports, cancel)
}

/// Continue an accepted Turn attempt from a verified recovered message history
/// and durable presentation prefix (`content`). Callers outside replay must
/// supply only state validated by `engine::recovery`.
pub fn run_with_content(
    config: &SessionConfig,
    messages: Vec<Message>,
    content: String,
    ports: &Ports,
    cancel: &CancelToken,
) -> SessionOutcome {
    let runtime = RuntimeOptions::default();
    run_with_runtime(config, messages, content, ports, &runtime, cancel)
}

/// Merge multiple leading `Role::System` messages into one canonical
/// `Role::System` message so ledger and non-ledger execution paths always
/// present an identical single Layer-1 system prefix.
pub fn consolidate_system_messages(messages: &mut Vec<Message>) {
    let sys_count = messages
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    if sys_count <= 1 {
        return;
    }
    let drained: Vec<Message> = messages.drain(..sys_count).collect();
    let cache_breakpoint = drained.iter().any(|m| m.cache_breakpoint);
    let parts: Vec<&str> = drained
        .iter()
        .map(|m| m.content.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let mut merged = Message::text(Role::System, parts.join("\n\n"));
    merged.cache_breakpoint = cache_breakpoint;
    messages.insert(0, merged);
}

/// Run an accepted Turn attempt with production [`RuntimeOptions`] (automatic
/// context compaction, artifact offloading, tool-input repair, concurrent
/// streaming read-only tool execution, `round_usage` accounting, and human
/// approval gates).
pub fn run_with_runtime(
    config: &SessionConfig,
    mut messages: Vec<Message>,
    content: String,
    ports: &Ports,
    runtime: &RuntimeOptions,
    cancel: &CancelToken,
) -> SessionOutcome {
    consolidate_system_messages(&mut messages);
    let redacting_sink = RedactingEventSink::new(ports.sink, ports.redactor, config.owner_user_id);
    let wrapped_ports = Ports {
        provider: ports.provider,
        tools: ports.tools,
        store: ports.store,
        sink: &redacting_sink,
        redactor: ports.redactor,
        pause: ports.pause,
    };
    let ports = &wrapped_ports;
    let primary = config
        .resumed_accepted_model
        .as_ref()
        .unwrap_or(&config.primary_model)
        .clone();
    let mut fallback_chain = Vec::new();
    if !runtime.fallback_disabled {
        if let Some(fb) = config.fallback_model.as_deref().filter(|s| !s.is_empty()) {
            fallback_chain.push(fb.to_owned());
        }
        fallback_chain.extend(runtime.fallback_models.iter().cloned());
    }
    let fallback = FallbackState::with_fallback_chain(
        primary,
        &fallback_chain,
        runtime.fallback_disabled,
        runtime.fallback_429_max_override,
    );
    let prior_turn_tool_count = match runtime.prior_turn_tool_count {
        Some(count) => count,
        None if config.resumed_accepted_model.is_none() => {
            messages.iter().filter(|m| m.role == Role::Tool).count()
        }
        None => 0,
    };
    let prior_turn_tool_call_ids: std::collections::HashSet<String> = if prior_turn_tool_count == 0
    {
        std::collections::HashSet::new()
    } else {
        messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .take(prior_turn_tool_count)
            .filter_map(|m| m.tool_call_id.as_deref())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut state = Loop {
        config,
        ports,
        runtime,
        cancel,
        emitter: Emitter::starting_at(
            &config.task_id,
            &config.attempt_id,
            runtime.initial_event_seq.max(1),
        ),
        fallback,
        active_context_budget: runtime.context_budget.clone(),
        ledger: SteerLedger::default(),
        settlement: TurnSettlement::new(),
        pending_events: Vec::new(),
        request_messages: None,
        cached_ledger_watermark: None,
        ledger_last_msg_is_l0: false,
        ledger_unmarked_tail: None,
        checkpoint_cache: CheckpointMessageCache::new(),
        history: messages.into_iter().map(std::sync::Arc::new).collect(),
        prior_turn_tool_count,
        prior_turn_tool_call_ids,
        turn_retries: 0,
        stall_nudges: 0,
        live_text: content.clone(),
        live_thinking: runtime.resumed_committed_thinking.clone(),
        committed_content: content.clone(),
        committed_thinking: runtime.resumed_committed_thinking.clone(),
        stream_deltas_discarded: false,
        skip_next_checkpoint: false,
        last_clean_checkpoint_tool_rounds: None,
        deadline_usage_unconfirmed: false,
        interrupted_usage_unconfirmed: false,
        tool_limit: ports.tools.attended_tool_limit(),
        admitted_tool_calls: 0,
        next_tool_round_num: runtime.initial_tool_round_num.max(1),
        last_request_round: runtime.initial_round_offset.saturating_add(1),
        bounded_tool_receipt_error: None,
        tool_settlement_error: None,
        tool_call_meta: HashMap::new(),
        tool_outcome_order: Vec::new(),
        tool_call_fingerprints: Vec::new(),
        consecutive_repetition_aborts: 0,
        consecutive_empty_length_recoveries: 0,
        bg_ledger: super::tools::command_background_wake::BackgroundReceiptLedger::from_initial(
            runtime.initial_background_receipts.clone(),
        ),
        trace: SessionOutcome {
            kind: TerminalKind::Error,
            terminal_committed: false,
            settlement_error: None,
            pending_terminal: None,
            pending_steer_acks: Vec::new(),
            pending_steer_requeues: Vec::new(),
            pending_background_acks: Vec::new(),
            control_errors: Vec::new(),
            finish_reason: None,
            content,
            end_turn_reason: None,
            silent: false,
            error_kind: None,
            error_detail: None,
            request_count: 0,
            requests: Vec::new(),
            tools: Vec::new(),
            fallbacks: Vec::new(),
            billing_labels: Vec::new(),
            usage_rounds: Vec::new(),
            usage_totals: TurnUsageTotals::default(),
            events: Vec::new(),
            messages: Vec::new(),
        },
    };
    state.drive();
    state.trace.messages = state.history.iter().map(|m| (**m).clone()).collect();
    state.trace
}

impl Loop<'_> {
    fn drive(&mut self) {
        if let Some(error) = self.prepare_ledger() {
            return self.settle_storage_failure(&error);
        }
        if let Some(ref startup_ev) = self.runtime.startup_fallback_event {
            self.publish_fallback_with_providers(
                startup_ev.clone(),
                startup_ev.from_provider.clone(),
                startup_ev.to_provider.clone(),
            );
        }
        let mut round: u32 = self.runtime.initial_round_offset;
        let mut native_round: u32 = 0;
        let mut canonical_text_retry = true;
        let mut applied_scheduled_request = None;
        loop {
            round += 1;
            native_round += 1;
            if self.cancel.is_cancelled() {
                return self.settle_stopped("");
            }
            if self.is_quiescing() {
                return self.yield_for_quiesce(round, false, false);
            }
            let prefetch_bg = !self
                .history
                .last()
                .is_some_and(|m| m.role == Role::Assistant && !m.tool_calls.is_empty());
            let (steers_res, prefetched_bg_res) = if prefetch_bg {
                let store = self.ports.store;
                let cancel = self.cancel;
                std::thread::scope(|scope| {
                    let bg_h = scope.spawn(|| {
                        Self::retry_transient_with(store, cancel, |s| s.take_background_receipts())
                    });
                    let steers = Self::retry_transient_with(store, cancel, |s| s.take_steers());
                    let bg = bg_h.join().unwrap_or_else(|_| {
                        Self::retry_transient_with(store, cancel, |s| s.take_background_receipts())
                    });
                    (steers, Some(bg))
                })
            } else {
                (self.retry_transient(|store| store.take_steers()), None)
            };
            match self.inject_round_steers_from(round, steers_res) {
                Ok(steered) => canonical_text_retry &= !steered,
                Err(error) => return self.settle_storage_failure(&error),
            }
            match self.inject_round_background_receipts_from(round, prefetched_bg_res) {
                Ok(injected) => canonical_text_retry &= !injected,
                Err(error) => return self.settle_storage_failure(&error),
            }
            if native_round > 1 {
                if let Err(error) = self.inject_mcp_catalog_delta(round) {
                    return self.settle_storage_failure(&error);
                }
            }
            let mut compacted = false;
            if self.runtime.ledger.is_some() {
                if let Some(budget_cfg) = self.active_context_budget.as_ref() {
                    let admission_budget = budget_cfg.admission_budget();
                    if budget_cfg.tool_schema_tokens >= admission_budget.hard_ceiling {
                        let refusal = super::compaction::Refusal::ToolSchemaFloor {
                            tool_schema_tokens: budget_cfg.tool_schema_tokens,
                            hard_ceiling: admission_budget.hard_ceiling,
                        };
                        return self.settle_failed(
                            round,
                            "context_limit",
                            "context_limit",
                            &format!("{refusal:?}"),
                        );
                    }
                }
            }
            if self.runtime.ledger.is_none() {
                let scheduled = self
                    .runtime
                    .scheduled_summary
                    .filter(|_| canonical_text_retry && applied_scheduled_request.is_none())
                    .and_then(ScheduledSummarySource::claim);
                let active_budget_snapshot = self.active_context_budget.clone();
                let budgets = [
                    scheduled
                        .as_ref()
                        .map(|summary| (&summary.budget, Some(summary))),
                    active_budget_snapshot.as_ref().map(|budget| (budget, None)),
                ];
                for (budget_cfg, scheduled) in budgets.into_iter().flatten() {
                    let active_model = self.fallback.model_for_request(false).to_owned();
                    match self.enforce_reply_context(budget_cfg, &active_model, round, scheduled) {
                        ContextEnforcement::Admitted {
                            compacted: adopted, ..
                        } => {
                            compacted = adopted;
                            if adopted {
                                self.ports.tools.on_context_compacted();
                                if let Some(summary) = scheduled {
                                    applied_scheduled_request = Some(summary.request_id.clone());
                                }
                                break;
                            }
                        }
                        ContextEnforcement::Cancelled => {
                            return self.settle_stopped("");
                        }
                        ContextEnforcement::Refused { refusal, .. } => {
                            return self.settle_failed(
                                round,
                                "context_limit",
                                "context_limit",
                                &format!("{refusal:?}"),
                            );
                        }
                    }
                }
            }
            if let Err(error) = self.compile_ledger_request() {
                return self.settle_storage_failure(&error);
            }
            if self.cancel.is_cancelled() {
                return self.settle_stopped("");
            }
            if self.is_quiescing() {
                return self.yield_for_quiesce(round, false, false);
            }
            self.emit("round_start", json!({"roundNum": round}));
            match self.request_round(round, canonical_text_retry, &mut applied_scheduled_request) {
                RoundEnd::Stopped { partial } => {
                    if !self.cancel.is_cancelled() && self.is_quiescing() {
                        return self.yield_for_quiesce(round, false, false);
                    }
                    self.trace.content = format!("{}{partial}", self.live_text);
                    return self.settle_stopped("");
                }
                RoundEnd::Failed {
                    finish_reason,
                    kind,
                    detail,
                } => return self.settle_failed(round, &finish_reason, &kind, &detail),
                RoundEnd::Resend {
                    text_only,
                    backoff_s,
                } => {
                    canonical_text_retry &= text_only;
                    let boundary = self.runtime.scheduled_summary.filter(|_| {
                        self.runtime.ledger.is_none()
                            && canonical_text_retry
                            && applied_scheduled_request.is_none()
                    });
                    if let Some(source) = boundary {
                        source.begin_reply_retry(&self.history);
                    }
                    self.emit("round_end", json!({"roundNum": round, "reason": "resend"}));
                    self.flush_events();
                    (self.ports.pause)(backoff_s);
                    if let Some(source) = boundary {
                        source.end_reply_retry();
                    }
                }
                RoundEnd::RetryTurn { backoff_s, kind } => {
                    canonical_text_retry = false;
                    self.emit("round_end", json!({"roundNum": round, "reason": "error"}));
                    self.live_text.clear();
                    self.live_thinking.clear();
                    self.trace.content.clear();
                    if self.runtime.supply_authority.is_some()
                        && backoff_s > 0.0
                        && matches!(kind.as_str(), "ratelimit" | "quota" | "overloaded")
                    {
                        let wait_ms = (backoff_s * 1000.0).ceil() as u64;
                        let wake_at_ms = super::serve::now_unix_ms().saturating_add(wait_ms);
                        self.emit(
                            "supply_wait",
                            json!({
                                "wakeAtMs": wake_at_ms,
                                "waitMs": wait_ms,
                                "reason": format!("Rate limit cooldown ({kind}); resuming automatically in {}s.", wait_ms.div_ceil(1000)),
                                "resumingModel": self.fallback.model_for_request(false),
                                "triedRoutes": [],
                            }),
                        );
                        self.flush_events();
                    }
                    self.emit(
                        "retry_reset",
                        json!({"attempt": self.turn_retries, "max": self.config.auto_turn_retry_max,
                               "kind": kind, "contentEpoch": round}),
                    );
                    (self.ports.pause)(backoff_s);
                }
                RoundEnd::RecoverRepetition => {
                    canonical_text_retry = false;
                    self.consecutive_empty_length_recoveries = 0;
                    let before = self.history.len();
                    let mut recovery_msg = Message::text(
                        Role::User,
                        "[SYSTEM: STREAM ABORTED — REPETITIVE OUTPUT DETECTED]\n\
                         Your previous response entered a verbatim repetition loop and was stopped mid-stream.\n\
                         Do not repeat prior thoughts; state one concise next step and immediately invoke the needed tool (or give your concise final answer).",
                    );
                    recovery_msg.is_meta = true;
                    self.history.push(std::sync::Arc::new(recovery_msg));
                    if let Err(error) = self.append_ledger_delta_tagged(
                        before,
                        &format!("{}:{round}:repetition_recovery", self.config.attempt_id),
                    ) {
                        return self.settle_storage_failure(&error);
                    }
                    self.emit(
                        "round_end",
                        json!({"roundNum": round, "reason": "degenerate_repetition"}),
                    );
                }
                RoundEnd::Answer {
                    text,
                    tool_calls,
                    tool_metas,
                    finish_reason,
                    reasoning_blocks,
                    carried_steers,
                    carried_bg_receipts,
                    pre_executed,
                } => {
                    let confirmed = self.ledger.confirm_consumed(&carried_steers);
                    let records: Vec<_> = confirmed
                        .iter()
                        .map(|item| delivery_record(item, round, "delivered"))
                        .collect();
                    if !records.is_empty() {
                        if let Err(error) =
                            self.retry_transient(|store| store.confirm_steers(&records))
                        {
                            self.trace.control_errors.push(error);
                            self.trace.pending_steer_acks.extend(records);
                        }
                    }
                    // Unified deferred-confirm for every background-command
                    // receipt carried in this verified provider request (wake
                    // startup, mid-turn injection, or prior-round `poll` tool
                    // result). Register the ACK before emitting so the single
                    // `background_command_inject` record commits `_bgCommandInjects`
                    // and removes the exact queue rows atomically right now.
                    let confirmed_bg = self.bg_ledger.confirm_consumed(&carried_bg_receipts);
                    if !confirmed_bg.is_empty() {
                        let deliveries: Vec<(String, String)> = confirmed_bg
                            .iter()
                            .map(|receipt| (receipt.queue_id.clone(), receipt.command_id.clone()))
                            .collect();
                        if let Err(error) = self.retry_transient(|store| {
                            store.confirm_background_receipts(round, &deliveries)
                        }) {
                            self.trace.control_errors.push(error);
                            self.trace.pending_background_acks.push(json!({
                                "round": round,
                                "deliveries": deliveries
                                    .iter()
                                    .map(|(queue_id, command_id)| json!({
                                        "queueId": queue_id, "commandId": command_id,
                                    }))
                                    .collect::<Vec<_>>(),
                            }));
                        }
                        self.emit(
                            "background_command_inject",
                            super::tools::command_background_wake::build_inject_event(
                                round,
                                &confirmed_bg,
                            ),
                        );
                        self.flush_events();
                    }
                    if tool_calls.is_empty() {
                        if is_empty_length_truncation(&text, &tool_calls, &finish_reason) {
                            if self.consecutive_empty_length_recoveries == 0 {
                                self.consecutive_empty_length_recoveries = 1;
                                canonical_text_retry = false;
                                let before = self.history.len();
                                let mut recovery_msg =
                                    Message::text(Role::User, EMPTY_LENGTH_RECOVERY_TEXT);
                                recovery_msg.is_meta = true;
                                self.history.push(std::sync::Arc::new(recovery_msg));
                                if let Err(error) = self.append_ledger_delta_tagged(
                                    before,
                                    &format!(
                                        "{}:{round}:empty_length_recovery",
                                        self.config.attempt_id
                                    ),
                                ) {
                                    return self.settle_storage_failure(&error);
                                }
                                self.emit(
                                    "round_end",
                                    json!({
                                        "roundNum": round,
                                        "reason": REASON_EMPTY_LENGTH_TRUNCATION,
                                    }),
                                );
                                self.flush_events();
                                continue;
                            }
                        } else {
                            self.consecutive_empty_length_recoveries = 0;
                        }
                        let rounds = self.tool_round_outcomes();
                        let decision = stall_decision(&StallInputs {
                            tool_rounds: &rounds,
                            answer_text: &text,
                            answer_tool_calls: &[],
                            pending_human_guidance: false,
                            nudges_used: self.stall_nudges,
                            round_num: i64::from(round),
                            require_action_on_open_work: self.runtime.require_action_on_open_work,
                        });
                        if let StallDecision::Nudge(nudge) = decision {
                            canonical_text_retry = false;
                            self.stall_nudges += 1;
                            let before = self.history.len();
                            self.history.push(std::sync::Arc::new(nudge.assistant));
                            self.history.push(std::sync::Arc::new(nudge.nudge));
                            if let Err(error) = self.append_ledger_delta_tagged(
                                before,
                                &format!(
                                    "{}:{round}:nudge:{}",
                                    self.config.attempt_id, self.stall_nudges
                                ),
                            ) {
                                return self.settle_storage_failure(&error);
                            }
                            self.live_text.push_str(&text);
                            self.live_text
                                .push_str(paragraph_separator(&self.live_text));
                            self.trace.content = self.live_text.clone();
                            self.emit(
                                "round_end",
                                json!({"roundNum": round, "reason": "intent_stall"}),
                            );
                        } else {
                            let mut settle_veto: Option<String> = None;
                            if !self.cancel.is_cancelled() {
                                for hook in &self.runtime.hooks {
                                    match hook.before_settle(round, &text, self.cancel) {
                                        SettleDecision::Accept => {}
                                        SettleDecision::ContinueWithFeedback(feedback) => {
                                            settle_veto = Some(feedback);
                                            break;
                                        }
                                    }
                                    if self.cancel.is_cancelled() {
                                        break;
                                    }
                                }
                            }
                            if self.cancel.is_cancelled() {
                                self.trace.content = format!("{}{text}", self.live_text);
                                return self.settle_stopped("");
                            }
                            if let Some(feedback) = settle_veto {
                                canonical_text_retry = false;
                                if !text.is_empty() {
                                    self.emit_reset(round, true);
                                }
                                let before = self.history.len();
                                self.history.push(std::sync::Arc::new(Message {
                                    retained_user_history: Vec::new(),
                                    images: Vec::new(),
                                    videos: Vec::new(),
                                    role: Role::Assistant,
                                    content: text.trim_end().to_string(),
                                    tool_calls: Vec::new(),
                                    tool_call_id: None,
                                    reasoning_blocks: reasoning_blocks.clone(),
                                    ..Message::default()
                                }));
                                let mut feedback_msg = Message::text(Role::User, feedback);
                                feedback_msg.is_meta = true;
                                self.history.push(std::sync::Arc::new(feedback_msg));
                                if let Err(error) = self.append_ledger_delta_tagged(
                                    before,
                                    &format!(
                                        "{}:{round}:before_settle_veto",
                                        self.config.attempt_id
                                    ),
                                ) {
                                    return self.settle_storage_failure(&error);
                                }
                                self.emit(
                                    "round_end",
                                    json!({"roundNum": round, "reason": "before_settle_veto"}),
                                );
                                let checkpointed = self.checkpoint(None);
                                let active_model =
                                    self.fallback.model_for_request(false).to_owned();
                                for hook in &self.runtime.hooks {
                                    hook.on_round_complete(
                                        round,
                                        &active_model,
                                        0,
                                        "before_settle_veto",
                                    );
                                }
                                if self.is_quiescing() {
                                    return self.yield_for_quiesce(round, true, checkpointed);
                                }
                                self.flush_events();
                                continue;
                            }
                            let before = self.history.len();
                            self.history.push(std::sync::Arc::new(Message {
                                retained_user_history: Vec::new(),
                                images: Vec::new(),
                                videos: Vec::new(),
                                role: Role::Assistant,
                                content: text.trim_end().to_string(),
                                tool_calls: Vec::new(),
                                tool_call_id: None,
                                reasoning_blocks: reasoning_blocks.clone(),
                                ..Message::default()
                            }));
                            if let Err(error) = self.append_ledger_delta(before, round) {
                                return self.settle_storage_failure(&error);
                            }
                            let answer = format!("{}{text}", self.live_text);
                            self.trace.end_turn_reason =
                                parse_end_turn_reason(&answer).map(str::to_owned);
                            self.trace.silent = is_silent_turn(&answer);
                            self.trace.content = delivered_answer(&answer).into_owned();
                            let publishes_scheduled_retry =
                                canonical_text_retry && applied_scheduled_request.is_some();
                            if (native_round == 1 || publishes_scheduled_retry)
                                && finish_reason == "stop"
                                && confirmed.is_empty()
                                && confirmed_bg.is_empty()
                                && pre_executed.is_empty()
                            {
                                self.ports.store.stage_completed_model_view(
                                    &self.config.turn_id,
                                    self.fallback.model_for_request(false),
                                    &self.trace.content,
                                    &self.history,
                                    compacted || publishes_scheduled_retry,
                                    applied_scheduled_request.as_deref(),
                                );
                            }
                            let active_model = self.fallback.model_for_request(false).to_owned();
                            for hook in &self.runtime.hooks {
                                hook.on_round_complete(round, &active_model, 0, &finish_reason);
                            }
                            return self.settle_done(round, &finish_reason);
                        }
                        self.flush_events();
                        continue;
                    }
                    canonical_text_retry = false;
                    self.consecutive_empty_length_recoveries = 0;
                    let before = self.history.len();
                    self.history.push(std::sync::Arc::new(Message {
                        retained_user_history: Vec::new(),
                        images: Vec::new(),
                        videos: Vec::new(),
                        role: Role::Assistant,
                        content: text.trim_end().to_string(),
                        tool_calls: tool_calls.clone(),
                        tool_call_id: None,
                        reasoning_blocks: reasoning_blocks.clone(),
                        ..Message::default()
                    }));
                    if let Some(reason) = self.tool_limit.and_then(|limit| {
                        attended_tool_budget::refusal(limit, self.admitted_tool_calls, &tool_calls)
                    }) {
                        self.refuse_tool_batch(round, &tool_calls, &tool_metas, reason);
                        if let Some(error) = self.bounded_tool_receipt_error.take() {
                            return self.settle_storage_failure(&error);
                        }
                        return self.settle_failed(round, "error", "budget_exceeded", reason);
                    }
                    self.run_tools(
                        round,
                        &tool_calls,
                        &tool_metas,
                        pre_executed,
                        finish_reason == "length",
                    );
                    if let Some(error) = self
                        .bounded_tool_receipt_error
                        .take()
                        .or_else(|| self.tool_settlement_error.take())
                    {
                        self.skip_next_checkpoint = true;
                        return self.settle_storage_failure(&error);
                    }
                    if let Err(error) = self.append_ledger_delta(before, round) {
                        return self.settle_storage_failure(&error);
                    }
                    if let Err(error) = self.fold_pending_subframes(round) {
                        return self.settle_storage_failure(&error);
                    }
                    self.emit(
                        "round_end",
                        json!({"roundNum": round, "reason": "tool_calls"}),
                    );
                    let checkpointed = self.checkpoint(None);
                    let active_model = self.fallback.model_for_request(false).to_owned();
                    for hook in &self.runtime.hooks {
                        hook.on_round_complete(
                            round,
                            &active_model,
                            tool_calls.len(),
                            &finish_reason,
                        );
                    }
                    if self.is_quiescing() {
                        return self.yield_for_quiesce(round, true, checkpointed);
                    }
                }
            }
            self.flush_events();
        }
    }

    fn inject_round_steers_from(
        &mut self,
        round: u32,
        steers_res: Result<Vec<Value>, StoreError>,
    ) -> Result<bool, StoreError> {
        let records = steers_res?;
        let mut items = Vec::new();
        for mut item in take_steers(&records, Vec::new(), &self.ledger) {
            if let Some(witness) = &item.report_witness {
                let Some(text) = self.retry_transient(|store| {
                    store.read_router_report_steer(witness, &item.injection_id, &item.value)
                })?
                else {
                    continue;
                };
                item.value = text;
            }
            items.push(item);
        }
        let steered = !items.is_empty();
        let before = self.history.len();
        inject_steers(&mut self.history, items, &mut self.ledger);
        if steered && self.history.len() > before {
            self.append_ledger_delta_tagged(
                before,
                &format!("{}:{round}:steer", self.config.attempt_id),
            )?;
        }
        Ok(steered)
    }

    fn inject_round_background_receipts_from(
        &mut self,
        round: u32,
        prefetched: Option<
            Result<Vec<super::tools::command_background_wake::BackgroundReceipt>, StoreError>,
        >,
    ) -> Result<bool, StoreError> {
        // Never append a user message inside an open assistant tool-call batch.
        if self
            .history
            .last()
            .is_some_and(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        {
            return Ok(false);
        }
        self.bg_ledger.reconcile_history(&self.history);
        let fetched = match prefetched {
            Some(res) => res?,
            None => self.retry_transient(|store| store.take_background_receipts())?,
        };
        let batch = self.bg_ledger.take_new_for_injection(fetched);
        if batch.is_empty() {
            return Ok(false);
        }
        let before = self.history.len();
        let joined = batch
            .iter()
            .map(|receipt| receipt.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut msg = Message::text(Role::User, joined);
        msg.bg_receipt_ids = batch
            .iter()
            .map(|receipt| receipt.queue_id.clone())
            .collect();
        self.history.push(std::sync::Arc::new(msg));
        self.append_ledger_delta_tagged(
            before,
            &format!("{}:{round}:bg_receipt", self.config.attempt_id),
        )?;
        Ok(true)
    }

    fn inject_mcp_catalog_delta(&mut self, round: u32) -> Result<(), StoreError> {
        let Some(delta) = self.ports.tools.drain_mcp_catalog_delta() else {
            return Ok(());
        };
        let before = self.history.len();
        self.history.push(std::sync::Arc::new(Message {
            role: Role::User,
            content: delta.text,
            is_meta: true,
            ..Message::default()
        }));
        self.append_ledger_delta_tagged(
            before,
            &format!(
                "{}:{round}:mcp_catalog:{}",
                self.config.attempt_id, delta.generation
            ),
        )?;
        Ok(())
    }

    fn ledger_frame(&self) -> Option<LedgerFrame> {
        let binding = self.runtime.ledger.as_ref()?;
        Some(LedgerFrame {
            owner_user_id: self.config.owner_user_id,
            conversation_id: binding.conversation_id.clone(),
            frame_id: binding.frame_id,
        })
    }

    fn invalidate_ledger_view_cache(&mut self) {
        self.request_messages = None;
        self.ledger_unmarked_tail = None;
        self.ledger_last_msg_is_l0 = false;
    }

    fn append_messages_to_cached_request_view(&mut self, messages: &[std::sync::Arc<Message>]) {
        if messages.is_empty() {
            return;
        }
        let Some(req) = self.request_messages.as_mut() else {
            return;
        };
        if self.ledger_last_msg_is_l0 {
            if let Some(last) = req.last_mut() {
                if let Some(unmarked) = self.ledger_unmarked_tail.take() {
                    *last = unmarked;
                } else if last.cache_breakpoint {
                    let mut cleared = (**last).clone();
                    cleared.cache_breakpoint = false;
                    *last = std::sync::Arc::new(cleared);
                }
            }
        }
        let last_idx = messages.len().saturating_sub(1);
        for (idx, msg) in messages.iter().enumerate() {
            let wire_msg = if msg.role == Role::Assistant {
                match crate::canonical::fold_rich_ui_blocks_for_replay(&msg.content) {
                    std::borrow::Cow::Borrowed(_) => std::sync::Arc::clone(msg),
                    std::borrow::Cow::Owned(folded_text) => {
                        let mut folded = (**msg).clone();
                        folded.content = folded_text;
                        std::sync::Arc::new(folded)
                    }
                }
            } else {
                std::sync::Arc::clone(msg)
            };
            if idx == last_idx {
                self.ledger_unmarked_tail = Some(std::sync::Arc::clone(&wire_msg));
                if wire_msg.cache_breakpoint {
                    req.push(wire_msg);
                } else {
                    let mut marked = (*wire_msg).clone();
                    marked.cache_breakpoint = true;
                    req.push(std::sync::Arc::new(marked));
                }
            } else {
                req.push(wire_msg);
            }
        }
        self.ledger_last_msg_is_l0 = true;
    }

    fn reconcile_cached_request_view(
        &mut self,
        messages: &[std::sync::Arc<Message>],
        tickets: &LedgerTickets,
    ) {
        if self.request_messages.is_none() {
            self.cached_ledger_watermark = tickets.view_watermark;
            return;
        }
        let watermark_unchanged = matches!(
            (self.cached_ledger_watermark, tickets.view_watermark),
            (Some(prev), Some(next)) if prev == next
        );
        let appends_user = messages.iter().any(|m| m.role == Role::User);
        let active_wm = tickets.view_watermark.map_or(0, |w| w.active_watermark);
        // When L1 spans exist (active_watermark > 1) and a new User span is
        // appended, earlier L1 Assistant reasoning blocks may now be stripped
        // because `span.seq_no <= last_user_wire_seq`: conservatively recompile.
        let l1_reasoning_sensitive = appends_user
            && active_wm > 1
            && self.request_messages.as_ref().is_some_and(|req| {
                req.iter()
                    .any(|m| m.role == Role::Assistant && !m.reasoning_blocks.is_empty())
            });
        if watermark_unchanged
            && !tickets.has_recalled_attachment
            && tickets.sync_fallback_episodes == 0
            && tickets.sync_fallback_eras == 0
            && !l1_reasoning_sensitive
        {
            self.append_messages_to_cached_request_view(messages);
        } else {
            self.invalidate_ledger_view_cache();
            self.cached_ledger_watermark = tickets.view_watermark;
        }
    }

    /// Align a genuinely cold-resumed frame and append either the full
    /// pre-existing history (when bootstrapping an empty ledger) or the new
    /// turn's trailing user message. Ordinary turns skip `settle_cold_resume`
    /// so L0 stays prefix-cache-hot across consecutive turns.
    fn prepare_ledger(&mut self) -> Option<StoreError> {
        let binding = self.runtime.ledger.as_ref()?;
        let frame = self.ledger_frame()?;
        if binding.cold_resume {
            if let Err(error) = binding
                .port
                .settle_cold_resume(&frame, &self.config.attempt_id)
            {
                return Some(error);
            }
        }
        // Fast path for Turn 1 (at most one non-meta user turn and no prior
        // assistant/tool messages in history): checking whether the ledger is
        // empty via an extra `compile_view` RPC is unnecessary — append the
        // pending user messages directly. If a prior assistant turn failed with
        // empty content, `non_meta_user_count > 1`, so we must inspect the
        // existing ledger instead of blindly re-appending Turn 0.
        let non_meta_user_count = self
            .history
            .iter()
            .filter(|message| message.role == Role::User && !message.is_meta)
            .count();
        let only_initial_user_messages = non_meta_user_count <= 1
            && self
                .history
                .iter()
                .all(|message| matches!(message.role, Role::System | Role::User));
        if !binding.cold_resume && binding.append_initial && only_initial_user_messages {
            let pending: Vec<std::sync::Arc<Message>> = self
                .history
                .iter()
                .filter(|message| message.role == Role::User)
                .cloned()
                .collect();
            let tickets = match self.append_ledger_messages_returning_tickets(&pending, 0) {
                Ok(t) => t,
                Err(error) => return Some(error),
            };
            // On a provably fresh Turn-1 root frame (`frame_id == 0`,
            // `seq_start == 1`, zero sealed/archived/recalled/fallback work),
            // `compile_view_readonly` deterministically emits `[System(bp),
            // ...pending User spans (last bp)]` — identical to `self.history`.
            // Seed `request_messages` locally to skip a redundant
            // `turn.ledger.compile_view` IPC before Round 1.
            let fresh_root_turn1 = frame.frame_id == 0
                && !pending.is_empty()
                && tickets.as_ref().is_some_and(|t| {
                    t.seq_start == Some(1)
                        && !t.has_recalled_attachment
                        && t.sync_fallback_episodes == 0
                        && t.sync_fallback_eras == 0
                        && t.view_watermark
                            .is_some_and(|w| w.sealed_count == 0 && w.active_watermark <= 1)
                });
            if fresh_root_turn1 {
                let mut seeded: Vec<std::sync::Arc<Message>> =
                    Vec::with_capacity(self.history.len());
                for msg in &self.history {
                    if msg.role == Role::System {
                        if msg.cache_breakpoint {
                            seeded.push(std::sync::Arc::clone(msg));
                        } else {
                            let mut cloned = (**msg).clone();
                            cloned.cache_breakpoint = true;
                            seeded.push(std::sync::Arc::new(cloned));
                        }
                    } else if msg.role == Role::User {
                        if !msg.cache_breakpoint {
                            seeded.push(std::sync::Arc::clone(msg));
                        } else {
                            let mut cloned = (**msg).clone();
                            cloned.cache_breakpoint = false;
                            seeded.push(std::sync::Arc::new(cloned));
                        }
                    }
                }
                if let Some(last) = seeded.last_mut() {
                    if last.role == Role::User && !last.cache_breakpoint {
                        let mut cloned = (**last).clone();
                        cloned.cache_breakpoint = true;
                        *last = std::sync::Arc::new(cloned);
                    }
                }
                if !seeded.is_empty() {
                    self.request_messages = Some(seeded);
                    self.cached_ledger_watermark = tickets.and_then(|t| t.view_watermark);
                    self.ledger_last_msg_is_l0 = true;
                    self.ledger_unmarked_tail = None;
                }
            }
            return None;
        }
        // Pass empty `system_prompt` so multi-KB system prompts never ship over
        // IPC; `messages_from_compiled_view` prepends/hydrates the local system
        // `Arc<Message>` directly from `self.history`. When Group B already
        // prefetched `compile_view` concurrently, reuse it with zero extra RPC.
        let precompiled = if !binding.cold_resume {
            self.runtime.precompiled_ledger_view.clone().or_else(|| {
                binding
                    .port
                    .compile_round_context_with_watermark(&frame, "")
                    .ok()
            })
        } else {
            binding
                .port
                .compile_round_context_with_watermark(&frame, "")
                .ok()
        };
        let ledger_empty = precompiled.as_ref().is_some_and(|compiled| {
            compiled.messages.iter().all(|message| {
                message.get("kind").and_then(Value::as_str) == Some("system")
                    || message.get("is_meta").and_then(Value::as_bool) == Some(true)
            })
        });
        if ledger_empty {
            // Backfill all pre-existing non-system messages grouped by user
            // turn boundaries so a conversation migrating onto the ledger
            // preserves its prior history instead of only the final turn.
            let non_system: Vec<std::sync::Arc<Message>> = self
                .history
                .iter()
                .filter(|message| message.role != Role::System)
                .cloned()
                .collect();
            let mut group: Vec<std::sync::Arc<Message>> = Vec::new();
            let mut group_idx: u32 = 0;
            for message in non_system {
                if message.role == Role::User && !message.is_meta && !group.is_empty() {
                    if let Err(error) = self.append_ledger_messages_tagged(
                        &group,
                        &format!("{}:bootstrap:{group_idx}", self.config.attempt_id),
                    ) {
                        return Some(error);
                    }
                    group.clear();
                    group_idx = group_idx.saturating_add(1);
                }
                group.push(message);
            }
            if !group.is_empty() {
                if let Err(error) = self.append_ledger_messages_tagged(
                    &group,
                    &format!("{}:bootstrap:{group_idx}", self.config.attempt_id),
                ) {
                    return Some(error);
                }
            }
        } else if binding.append_initial {
            // Hydrate the precompiled view BEFORE appending the new turn's user
            // message so an unchanged watermark appends incrementally and
            // eliminates the duplicate Round 1 `compile_round_context` IPC!
            if let Some(compiled) = precompiled {
                if !compiled.messages.is_empty() {
                    self.request_messages = Some(messages_from_compiled_view(
                        &compiled.messages,
                        &self.history,
                    ));
                    self.cached_ledger_watermark = compiled.watermark;
                    self.ledger_last_msg_is_l0 = compiled.last_span_is_l0;
                    self.ledger_unmarked_tail = None;
                }
            }
            let trailing_start = self
                .history
                .iter()
                .rposition(|message| message.role != Role::User)
                .map(|index| index + 1)
                .unwrap_or(0);
            let mut pending: Vec<std::sync::Arc<Message>> = self.history[trailing_start..]
                .iter()
                .filter(|message| message.role == Role::User)
                .cloned()
                .collect();
            // When a prior assistant turn failed with empty content, `pending`
            // contains both the previously recorded user turn(s) and the new
            // turn's user message. Skip the leading prefix already present at
            // the tail of the populated ledger so earlier user turns are never
            // duplicated.
            let pending_real_users = pending.iter().filter(|m| !m.is_meta).count();
            if pending_real_users > 1 {
                if let Some(existing_req) = self.request_messages.as_ref() {
                    let existing_tail_users: Vec<&str> = existing_req
                        .iter()
                        .rev()
                        .take_while(|m| m.role == Role::User)
                        .filter(|m| !m.is_meta)
                        .map(|m| m.content.as_str())
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    if !existing_tail_users.is_empty() {
                        let mut matched = 0usize;
                        let mut drop_through = 0usize;
                        for (idx, msg) in pending.iter().enumerate() {
                            if msg.is_meta {
                                continue;
                            }
                            if matched < existing_tail_users.len()
                                && msg.content == existing_tail_users[matched]
                            {
                                matched += 1;
                                drop_through = idx + 1;
                            } else {
                                break;
                            }
                        }
                        if matched == existing_tail_users.len() && drop_through < pending.len() {
                            pending.drain(..drop_through);
                        }
                    }
                }
            }
            if let Err(error) = self.append_ledger_messages(&pending, 0) {
                return Some(error);
            }
        } else if let Some(compiled) = precompiled {
            // Nothing was appended (e.g. cold resume onto a populated ledger):
            // reuse the compiled view directly in round 1 without issuing a
            // second `compile_round_context` RPC.
            self.request_messages = (!compiled.messages.is_empty())
                .then(|| messages_from_compiled_view(&compiled.messages, &self.history));
            self.cached_ledger_watermark = compiled.watermark;
            self.ledger_last_msg_is_l0 = compiled.last_span_is_l0;
            self.ledger_unmarked_tail = None;
        }
        None
    }

    fn compile_ledger_request(&mut self) -> Result<(), StoreError> {
        let Some(binding) = self.runtime.ledger.as_ref() else {
            self.invalidate_ledger_view_cache();
            return Ok(());
        };
        if self.request_messages.is_some() {
            return Ok(());
        }
        let Some(frame) = self.ledger_frame() else {
            return Err(StoreError {
                code: "ledger_frame_missing".to_owned(),
                message: "bound ledger missing active frame".to_owned(),
                transient: false,
                not_dispatched: true,
            });
        };
        let compiled = binding
            .port
            .compile_round_context_with_watermark(&frame, "")?;
        if compiled.messages.is_empty() {
            self.invalidate_ledger_view_cache();
        } else {
            self.request_messages = Some(messages_from_compiled_view(
                &compiled.messages,
                &self.history,
            ));
            self.cached_ledger_watermark = compiled.watermark.or(self.cached_ledger_watermark);
            self.ledger_last_msg_is_l0 = compiled.last_span_is_l0;
            self.ledger_unmarked_tail = None;
        }
        Ok(())
    }

    fn append_ledger_delta(&mut self, from: usize, round: u32) -> Result<(), StoreError> {
        self.append_ledger_delta_tagged(from, &format!("{}:{round}", self.config.attempt_id))
    }

    fn append_ledger_delta_tagged(
        &mut self,
        from: usize,
        group_token: &str,
    ) -> Result<(), StoreError> {
        let pending: Vec<std::sync::Arc<Message>> =
            self.history[from.min(self.history.len())..].to_vec();
        if pending.is_empty() {
            return Ok(());
        }
        self.append_ledger_messages_tagged(&pending, group_token)?;
        Ok(())
    }

    fn append_ledger_messages(
        &mut self,
        messages: &[std::sync::Arc<Message>],
        round: u32,
    ) -> Result<(), StoreError> {
        self.append_ledger_messages_tagged(messages, &format!("{}:{round}", self.config.attempt_id))
    }

    fn append_ledger_messages_returning_tickets(
        &mut self,
        messages: &[std::sync::Arc<Message>],
        round: u32,
    ) -> Result<Option<LedgerTickets>, StoreError> {
        self.append_ledger_messages_tagged_returning_tickets(
            messages,
            &format!("{}:{round}", self.config.attempt_id),
        )
    }

    fn append_ledger_messages_tagged(
        &mut self,
        messages: &[std::sync::Arc<Message>],
        group_token: &str,
    ) -> Result<(), StoreError> {
        self.append_ledger_messages_tagged_returning_tickets(messages, group_token)
            .map(|_| ())
    }

    fn append_ledger_messages_tagged_returning_tickets(
        &mut self,
        messages: &[std::sync::Arc<Message>],
        group_token: &str,
    ) -> Result<Option<LedgerTickets>, StoreError> {
        let Some(binding) = self.runtime.ledger.as_ref() else {
            return Ok(None);
        };
        // A coordinator wake can start a Turn with only system context, so the
        // pending user delta is empty. The ledger has nothing to append and
        // `turn.ledger.append_group` rejects an empty group; skipping the no-op
        // keeps the Turn alive without inventing a synthetic user span.
        if messages.is_empty() {
            return Ok(None);
        }
        let Some(frame) = self.ledger_frame() else {
            return Err(StoreError {
                code: "ledger_frame_missing".to_owned(),
                message: "bound ledger missing active frame".to_owned(),
                transient: false,
                not_dispatched: true,
            });
        };
        let spans: Vec<Value> = messages
            .iter()
            .map(|message| self.ledger_span(message))
            .collect();
        let tickets = binding
            .port
            .append_round_group(&frame, group_token, &spans)?;
        if let Some(worker) = binding.worker {
            if let Some(ticket) = tickets.soft_seal.as_ref() {
                if !worker.enqueue_soft_episode(&frame, ticket) {
                    eprintln!(
                        "[session] soft episode seal enqueue skipped/full conv={}",
                        frame.conversation_id
                    );
                }
            }
            if let Some(ticket) = tickets.era_rollup.as_ref() {
                if !worker.enqueue_era_rollup(&frame, ticket) {
                    eprintln!(
                        "[session] era rollup enqueue skipped/full conv={}",
                        frame.conversation_id
                    );
                }
            }
        }
        if tickets.sync_fallback_episodes > 0 || tickets.sync_fallback_eras > 0 {
            self.ports.tools.on_context_compacted();
            let conv_id = frame.conversation_id.clone();
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let model = self.fallback.model_for_request(false).to_owned();
            let (compaction, compaction_done) = ledger_sync_fallback_compaction_fields(
                &conv_id,
                group_token,
                &model,
                tickets.sync_fallback_episodes,
                tickets.sync_fallback_eras,
                ts,
            );
            self.emit("compaction", compaction);
            self.emit("compaction_done", compaction_done);
        }
        self.reconcile_cached_request_view(messages, &tickets);
        Ok(Some(tickets))
    }

    fn fold_pending_subframes(&mut self, round: u32) -> Result<(), StoreError> {
        let pending = self.ports.tools.drain_pending_subframe_folds();
        if pending.is_empty() {
            return Ok(());
        }
        let Some(binding) = self.runtime.ledger.as_ref() else {
            return Ok(());
        };
        let Some(frame) = self.ledger_frame() else {
            return Err(StoreError {
                code: "ledger_frame_missing".to_owned(),
                message: "bound ledger missing active frame".to_owned(),
                transient: false,
                not_dispatched: true,
            });
        };
        for (child_frame_id, receipt) in pending {
            let token = format!("{}:{round}:{child_frame_id}", self.config.attempt_id);
            binding
                .port
                .fold_subframe(&frame, child_frame_id, &receipt, &token)?;
        }
        self.invalidate_ledger_view_cache();
        self.cached_ledger_watermark = None;
        Ok(())
    }

    fn ledger_span(&self, message: &Message) -> Value {
        match message.role {
            Role::Tool => {
                let call_id = message.tool_call_id.as_deref().unwrap_or_default();
                let (mut tool_name, mut tool_arguments_json, is_error) = self
                    .tool_call_meta
                    .get(call_id)
                    .map(|meta| (meta.name.clone(), meta.arguments.clone(), meta.is_error))
                    .unwrap_or_default();
                // During bootstrap backfill from prior turns, `tool_call_meta`
                // has not seen historical calls: recover `tool_name` and
                // `arguments_json` from the matching prior assistant `tool_calls`.
                if tool_name.is_empty() && !call_id.is_empty() {
                    if let Some(found) = self.history.iter().rev().find_map(|msg| {
                        (msg.role == Role::Assistant)
                            .then(|| msg.tool_calls.iter().find(|c| c.id == call_id))
                            .flatten()
                    }) {
                        tool_name = found.name.clone();
                        tool_arguments_json = found.arguments.clone();
                    }
                }
                let mut span = json!({
                    "role": "tool_result",
                    "content_text": message.content,
                    "tool_call_id": message.tool_call_id,
                    "tool_name": tool_name,
                    "is_error": is_error,
                });
                if !tool_arguments_json.is_empty() {
                    span["tool_arguments_json"] = Value::String(tool_arguments_json);
                }
                span
            }
            Role::Assistant => {
                let reasoning: Vec<Value> = message
                    .reasoning_blocks
                    .iter()
                    .map(|block| {
                        json!({
                            "text": block.text,
                            "signature": block.signature,
                            "redacted_data": block.redacted_data,
                            "provider_hint": block.provider_hint,
                        })
                    })
                    .collect();
                let calls: Vec<Value> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "name": call.name,
                            "arguments_json": call.arguments,
                        })
                    })
                    .collect();
                let replay_text =
                    crate::canonical::fold_rich_ui_blocks_for_replay(&message.content);
                json!({
                    "role": "assistant",
                    "content_text": replay_text,
                    "reasoning_blocks": reasoning,
                    "tool_calls": calls,
                })
            }
            _ => {
                let mut span = json!({
                    "role": "user",
                    "content_text": message.content,
                });
                if !message.images.is_empty() {
                    let images: Vec<Value> = message
                        .images
                        .iter()
                        .map(|image| image.reference().checkpoint_entry())
                        .collect();
                    span["images"] = Value::Array(images);
                }
                if !message.videos.is_empty() {
                    let videos: Vec<Value> = message
                        .videos
                        .iter()
                        .map(|video| video.reference().checkpoint_entry())
                        .collect();
                    span["videos"] = Value::Array(videos);
                }
                if message.is_meta {
                    span["is_meta"] = json!(true);
                }
                span
            }
        }
    }

    fn enforce_reply_context(
        &mut self,
        budget: &ContextBudgetConfig,
        model: &str,
        round: u32,
        scheduled: Option<&ScheduledSummary<'_>>,
    ) -> ContextEnforcement {
        let mut summary_usage = None;
        let mut outcome = enforce_context_before_round(
            budget,
            model,
            round,
            &mut self.history,
            self.ports.provider,
            self.ports.store,
            self.cancel,
            &mut summary_usage,
            scheduled,
        );
        self.sync_prior_turn_tool_count_after_compaction();
        if summary_usage.is_none()
            && matches!(outcome, ContextEnforcement::Cancelled)
            && self.cancel.reason().as_deref() == Some(super::serve::attended_deadline::EXCEEDED)
        {
            self.deadline_usage_unconfirmed = true;
        }
        if let Some(usage) = summary_usage {
            let fields = self
                .trace
                .usage_totals
                .record_round(round, model, "SUMMARY", &usage);
            if !self.runtime.omit_trace_history {
                self.trace.usage_rounds.push(usage);
            }
            if self.runtime.emit_round_usage {
                self.emit("round_usage", fields);
            }
        }
        let drained_events = match &mut outcome {
            ContextEnforcement::Admitted { events, .. }
            | ContextEnforcement::Refused { events, .. } => std::mem::take(events),
            ContextEnforcement::Cancelled => Vec::new(),
        };
        if !drained_events.is_empty() {
            for (event, fields) in drained_events {
                self.emit(event, fields);
            }
            self.flush_events();
        }
        outcome
    }

    fn request_round(
        &mut self,
        round: u32,
        mut canonical_text_retry: bool,
        applied_scheduled_request: &mut Option<String>,
    ) -> RoundEnd {
        let python_round = round - 1;
        // The refusal handler resends the refused request on the fallback
        // itself; only a later request probes the primary.
        let mut resend_on_fallback = false;
        let mut deprioritized_providers: HashSet<String> = HashSet::new();
        let mut failed_sources: Vec<Value> = Vec::new();
        let mut continuation_prefix = String::new();
        let mut attempt_counter: u32 = 0;
        loop {
            let attempt = attempt_counter;
            attempt_counter = attempt_counter.saturating_add(1);
            if attempt > 0 && !self.cancel.is_cancelled() && self.is_quiescing() {
                return RoundEnd::Stopped {
                    partial: String::new(),
                };
            }
            let in_refused_tool_loop =
                resend_on_fallback || self.fallback.take_refused_tool_loop(&self.history);
            if let Some(event) = self.fallback.switch_back_event(python_round) {
                if self.fallback.model_for_request(in_refused_tool_loop) == event.fallback_model {
                    self.publish_fallback(event);
                }
            }
            let model = self
                .fallback
                .begin_request(in_refused_tool_loop)
                .to_string();
            let (dispatched_providers, _) = self.providers_for_model(&model);
            let planner_text_only = self.ports.tools.planner_text_only();
            let mut request_msgs = self
                .request_messages
                .clone()
                .unwrap_or_else(|| self.history.clone());
            self.ports.tools.project_tool_results(&mut request_msgs);
            if !continuation_prefix.is_empty() {
                request_msgs.push(std::sync::Arc::new(Message::text(
                    Role::Assistant,
                    &continuation_prefix,
                )));
                let mut cue = Message::text(
                    Role::User,
                    "[SYSTEM: STREAM CONTINUATION]\nThe previous model connection was interrupted mid-response. Continue seamlessly from the exact point where your previous assistant message stopped without repeating any already emitted text.",
                );
                cue.is_meta = true;
                request_msgs.push(std::sync::Arc::new(cue));
            }
            let mut request = ProviderRequest {
                allow_tools: !planner_text_only,
                model,
                messages: request_msgs,
                round,
            };
            let fact_input = if self.ports.tools.has_working_facts() {
                let headroom = match self.active_context_budget.as_ref() {
                    Some(cfg) => {
                        let budget = cfg.admission_budget();
                        let used = super::context::estimate_messages_tokens(&request.messages)
                            .saturating_add(cfg.tool_schema_tokens);
                        budget.hard_ceiling.saturating_sub(used)
                    }
                    None => u64::MAX / 2,
                };
                self.ports
                    .tools
                    .select_working_fact_input(headroom, self.cancel)
            } else {
                None
            };
            let fact_position = fact_input.as_ref().map(|input| {
                // Inject mutable working_facts at Layer 4 tail (right before the
                // current user message, never between Layer 1 system and Layer 2/3
                // cached history, and never splitting an assistant+tool run).
                let insert_at = if input.message.role == Role::System {
                    request
                        .messages
                        .iter()
                        .take_while(|message| message.role == Role::System)
                        .count()
                } else if let Some(last_user) = request
                    .messages
                    .iter()
                    .rposition(|message| message.role == Role::User)
                {
                    last_user
                } else {
                    request.messages.len()
                };
                request
                    .messages
                    .insert(insert_at, std::sync::Arc::new(input.message.clone()));
                insert_at
            });
            self.last_request_round = request.round;
            self.trace.request_count = self.trace.request_count.saturating_add(1);
            if !self.runtime.omit_trace_history {
                self.trace.requests.push(request.clone());
            }
            // Everything emitted so far is durable before the paid request.
            self.flush_events();
            let mut streamed = String::new();
            let mut streamed_thinking = String::new();
            let mut streamed_partial_usage: Option<Value> = None;
            let mut announced: Vec<(ToolCall, Option<AnnouncedToolMeta>)> = Vec::new();
            let provider = self.ports.provider;
            let tools = self.ports.tools;
            let cancel = self.cancel;
            let hooks_intercept_readonly = self
                .runtime
                .hooks
                .iter()
                .any(|hook| hook.intercepts_readonly_speculation());
            let enable_spec = !planner_text_only
                && self.runtime.enable_streaming_tool_exec
                && !hooks_intercept_readonly
                && attempt == 0
                && self.tool_limit.is_none();
            let enable_repair = self.runtime.enable_tool_input_repair;
            let tool_schemas = self.runtime.tool_schemas;

            let spec_cancel = CancelToken::new();
            let spec_cancel_hook = spec_cancel.clone();
            let _parent_cancel_guard = cancel.on_cancel(move || {
                spec_cancel_hook.cancel("parent_cancelled");
            });

            let (outcome, pre_executed, facts_returned) = std::thread::scope(|scope| {
                let mut spec_handles: Vec<
                    std::thread::ScopedJoinHandle<'_, (String, String, String, ToolRun, f64)>,
                > = Vec::new();
                let store = self.ports.store;
                let sink = self.ports.sink;
                let omit_trace = self.runtime.omit_trace_history;
                let delta_shared = Arc::new(StreamingDeltaShared::new(
                    std::mem::replace(
                        &mut self.emitter,
                        Emitter::new(&self.config.task_id, &self.config.attempt_id),
                    ),
                    !omit_trace,
                ));
                let delta_cancel_wake = Arc::clone(&delta_shared);
                let _delta_cancel_guard = cancel.on_cancel(move || {
                    delta_cancel_wake.wake();
                });
                let delta_worker_shared = Arc::clone(&delta_shared);
                let delta_handle = std::thread::Builder::new()
                    .name("tofu-stream-delta".to_owned())
                    .spawn_scoped(scope, move || {
                        delta_worker_shared.run_flusher(store, sink, cancel);
                    })
                    .ok();
                let _delta_close_guard = delta_handle
                    .is_some()
                    .then(|| FlusherCloseGuard(&delta_shared));
                if delta_handle.is_none() {
                    // Thread creation refused by the OS (`docs/RESOURCE_CONTROL.md`):
                    // restore emitter and fall back to inline synchronous commits.
                    match delta_shared.take_emitter_and_trace() {
                        Ok((emitter, _, _)) => self.emitter = emitter,
                        Err(error) => self.trace.control_errors.push(error),
                    }
                }
                let has_async_flusher = delta_handle.is_some();
                let mut saw_mutating = false;

                let mut on_item = |item| match item {
                    StreamItem::Usage(usage) => {
                        if usage.as_object().is_some_and(|m| !m.is_empty()) {
                            streamed_partial_usage = Some(usage);
                        }
                    }
                    _ if cancel.is_cancelled() => {}
                    StreamItem::Text(text) => {
                        if text.is_empty() {
                            return;
                        }
                        streamed.push_str(&text);
                        if has_async_flusher {
                            delta_shared.push_content(&text);
                        } else {
                            self.emit("delta", json!({"content": text}));
                            if self.commit_pending_events().is_err() {
                                self.stream_deltas_discarded = true;
                            }
                        }
                    }
                    StreamItem::Thinking(thinking) => {
                        if thinking.is_empty() {
                            return;
                        }
                        streamed_thinking.push_str(&thinking);
                        if has_async_flusher {
                            delta_shared.push_thinking(&thinking);
                        } else {
                            self.emit("delta", json!({"thinking": thinking}));
                            if self.commit_pending_events().is_err() {
                                self.stream_deltas_discarded = true;
                            }
                        }
                    }
                    StreamItem::ToolCall(call) => {
                        if planner_text_only {
                            announced.push((call, None));
                            return;
                        }
                        // A round's first attempt announces each call as it
                        // streams, before the stream ends. With the async
                        // flusher the delta drain, `tool_start` commit and
                        // publication are queued in stream order; the network
                        // reader never blocks on storage, so provider timing
                        // excludes durable persistence. The fallback path
                        // keeps the inline synchronous commit.
                        let (announced_meta, mut tool_start_ack) = if attempt == 0 {
                            let is_first = announced.is_empty();
                            let (meta, fields) = self.prepare_tool_start(
                                round,
                                &call,
                                is_first.then_some(streamed.as_str()),
                                is_first.then_some(streamed_thinking.as_str()),
                            );
                            let ack = if has_async_flusher {
                                Some(delta_shared.enqueue_tool_start(Value::Object(fields)))
                            } else {
                                self.emit("tool_start", Value::Object(fields));
                                self.flush_events();
                                None
                            };
                            (Some(meta), ack)
                        } else {
                            (None, None)
                        };
                        let call_effect_class = tools.effect_class(&call.name);
                        if call_effect_class != EffectClass::ReadOnly {
                            saw_mutating = true;
                        }
                        if enable_spec
                            && !saw_mutating
                            && call_effect_class == EffectClass::ReadOnly
                            && !tools.requires_live_events(&call.name)
                            && !cancel.is_cancelled()
                        {
                            let maybe_repaired: Option<(ToolCall, Option<Arc<Value>>)> =
                                if let Some(meta) = announced_meta.as_ref() {
                                    match &meta.parsed_outcome {
                                        Ok(cached) => Some((
                                            ToolCall {
                                                id: call.id.clone(),
                                                name: call.name.clone(),
                                                arguments: cached.args_json.clone(),
                                            },
                                            Some(Arc::clone(&cached.args)),
                                        )),
                                        Err(_) if enable_repair => None,
                                        Err(_) => Some((call.clone(), None)),
                                    }
                                } else if enable_repair {
                                    let schema = tool_schemas.and_then(|m| m.get(&call.name));
                                    parse_and_repair_tool_arguments(
                                        &call.name,
                                        &call.arguments,
                                        schema,
                                    )
                                    .ok()
                                    .map(|r| {
                                        let args_json = serde_json::to_string(&r.args)
                                            .unwrap_or_else(|_| call.arguments.clone());
                                        (
                                            ToolCall {
                                                id: call.id.clone(),
                                                name: call.name.clone(),
                                                arguments: args_json,
                                            },
                                            Some(Arc::new(r.args)),
                                        )
                                    })
                                } else {
                                    let parsed = serde_json::from_str::<Value>(&call.arguments)
                                        .ok()
                                        .map(Arc::new);
                                    Some((call.clone(), parsed))
                                };
                            if let Some((exec_call, exec_parsed)) =
                                maybe_repaired.filter(|(call, parsed)| {
                                    tools.permits_speculation_parsed(call, parsed.as_deref())
                                })
                            {
                                let sc = &spec_cancel;
                                let start_ack = tool_start_ack.take();
                                spec_handles.push(scope.spawn(move || {
                                    let execute =
                                        || {
                                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                                || {
                                                    tools.run_parsed(
                                                        &exec_call,
                                                        exec_parsed.as_deref(),
                                                        sc,
                                                    )
                                                },
                                            ))
                                            .unwrap_or_else(|_| ToolRun::LostAfterEntry {
                                                detail: "tool executor panicked after entry".into(),
                                            })
                                        };
                                    let run = match start_ack {
                                        Some(ack) => match ack.recv() {
                                            Err(_) => ToolRun::Cancelled { entered: false },
                                            Ok(_) if sc.is_cancelled() => {
                                                ToolRun::Cancelled { entered: false }
                                            }
                                            Ok(_) => execute(),
                                        },
                                        None => execute(),
                                    };
                                    let t_end = super::serve::now_unix_ms() as f64;
                                    (
                                        exec_call.id,
                                        exec_call.name,
                                        exec_call.arguments,
                                        run,
                                        t_end,
                                    )
                                }));
                            }
                        }
                        announced.push((call, announced_meta));
                    }
                };
                let (outcome, facts_returned) =
                    if let Some((input, position)) = fact_input.as_ref().zip(fact_position) {
                        let mut admit = || tools.prepare_working_fact_input(input, cancel);
                        let mut observation = WorkingFactWireInput {
                            position,
                            content: &input.message.content,
                            admit: &mut admit,
                            returned: false,
                        };
                        let outcome = provider.stream_reply(
                            &request,
                            Some(&mut observation),
                            &mut on_item,
                            cancel,
                        );
                        (outcome, observation.returned)
                    } else {
                        (
                            provider.stream_reply(&request, None, &mut on_item, cancel),
                            false,
                        )
                    };
                drop(on_item);
                if let Some(handle) = delta_handle {
                    delta_shared.close();
                    let _ = handle.join();
                    match delta_shared.take_emitter_and_trace() {
                        Ok((emitter, trace_events, delta_sync)) => {
                            self.emitter = emitter;
                            if !self.runtime.omit_trace_history {
                                self.trace.events.extend(trace_events);
                            }
                            self.merge_delta_sync(delta_sync);
                        }
                        Err(error) => self.trace.control_errors.push(error),
                    }
                }
                let keep_spec = matches!(
                    outcome,
                    ProviderOutcome::Completed {
                        ref finish_reason,
                        ..
                    } if finish_reason != "length"
                ) && !cancel.is_cancelled();
                if !keep_spec {
                    spec_cancel.cancel("speculative_discarded");
                }
                let mut pre_map: PreExecutedMap = HashMap::new();
                let had_spec = !spec_handles.is_empty();
                for handle in spec_handles {
                    if let Ok((id, name, args, run, t_end)) = handle.join() {
                        if keep_spec {
                            pre_map.insert(id, (name, args, run, t_end));
                        }
                    }
                }
                if !keep_spec && had_spec {
                    tools.discard_pending_tool_images();
                    tools.discard_polled_background_receipts();
                }
                (outcome, pre_map, facts_returned)
            });

            if self.cancel.is_cancelled() || matches!(outcome, ProviderOutcome::Cancelled { .. }) {
                self.discard_announced_tools(round, &announced);
                if self.cancel.reason().as_deref()
                    == Some(super::serve::attended_deadline::EXCEEDED)
                {
                    match &outcome {
                        ProviderOutcome::Completed { usage, .. }
                            if ["prompt_tokens", "input_tokens", "promptTokenCount"]
                                .iter()
                                .any(|key| usage[*key].is_u64())
                                && [
                                    "completion_tokens",
                                    "output_tokens",
                                    "candidatesTokenCount",
                                ]
                                .iter()
                                .any(|key| usage[*key].is_u64()) =>
                        {
                            self.record_reply_usage(round, &request.model, usage);
                        }
                        _ => self.deadline_usage_unconfirmed = true,
                    }
                } else {
                    // Preserve confirmed usage if the stream completed right around cancel,
                    // or record provider-reported partial usage / deterministic estimates
                    // when tokens actually streamed before interruption (e.g. long thinking
                    // stopped mid-stream) while marking `usageComplete: false`.
                    let has_confirmed_completed = matches!(
                        &outcome,
                        ProviderOutcome::Completed { usage, .. }
                            if usage.as_object().is_some_and(|m| !m.is_empty())
                    );
                    if let ProviderOutcome::Completed { usage, .. } = &outcome {
                        if has_confirmed_completed {
                            self.record_reply_usage(round, &request.model, usage);
                        }
                    }
                    if !has_confirmed_completed
                        && (streamed_partial_usage.is_some()
                            || !streamed.is_empty()
                            || !streamed_thinking.is_empty()
                            || !announced.is_empty())
                    {
                        let mut merged = streamed_partial_usage
                            .and_then(|v| v.as_object().cloned())
                            .unwrap_or_default();
                        let has_provider_input = [
                            "prompt_tokens",
                            "input_tokens",
                            "inputTokens",
                            "promptTokenCount",
                        ]
                        .iter()
                        .any(|k| merged.get(*k).and_then(Value::as_u64).unwrap_or(0) > 0);
                        let has_provider_output = [
                            "completion_tokens",
                            "output_tokens",
                            "outputTokens",
                            "candidatesTokenCount",
                        ]
                        .iter()
                        .any(|k| merged.get(*k).and_then(Value::as_u64).unwrap_or(0) > 0);
                        let mut estimated_any = false;
                        if !has_provider_input {
                            let schema_tokens = self
                                .active_context_budget
                                .as_ref()
                                .map_or(0, |cfg| cfg.tool_schema_tokens);
                            let est_in =
                                super::context::estimate_messages_tokens(&request.messages)
                                    .saturating_add(schema_tokens);
                            merged.insert("prompt_tokens".into(), json!(est_in));
                            estimated_any = true;
                        }
                        let est_thinking = super::context::estimate_text_tokens(&streamed_thinking);
                        let est_text = super::context::estimate_text_tokens(&streamed);
                        if !has_provider_output {
                            let est_out = est_text.saturating_add(est_thinking);
                            merged.insert("completion_tokens".into(), json!(est_out));
                            estimated_any = true;
                        }
                        let has_reasoning =
                            ["reasoning_tokens", "thinking_tokens", "thinkingTokens"]
                                .iter()
                                .any(|k| merged.get(*k).and_then(Value::as_u64).unwrap_or(0) > 0);
                        if !has_reasoning && est_thinking > 0 {
                            merged.insert("reasoning_tokens".into(), json!(est_thinking));
                            merged.insert("thinking_tokens".into(), json!(est_thinking));
                            estimated_any = true;
                        }
                        let in_val = [
                            "prompt_tokens",
                            "input_tokens",
                            "inputTokens",
                            "promptTokenCount",
                        ]
                        .iter()
                        .find_map(|k| merged.get(*k).and_then(Value::as_u64))
                        .unwrap_or(0);
                        let out_val = [
                            "completion_tokens",
                            "output_tokens",
                            "outputTokens",
                            "candidatesTokenCount",
                        ]
                        .iter()
                        .find_map(|k| merged.get(*k).and_then(Value::as_u64))
                        .unwrap_or(0);
                        merged
                            .entry("total_tokens".to_owned())
                            .or_insert_with(|| json!(in_val.saturating_add(out_val)));
                        merged.insert("interrupted".into(), json!(true));
                        merged.insert("partial".into(), json!(true));
                        if estimated_any {
                            merged.insert("estimated".into(), json!(true));
                            self.interrupted_usage_unconfirmed = true;
                        }
                        self.record_reply_usage(round, &request.model, &Value::Object(merged));
                    }
                }
                return RoundEnd::Stopped { partial: streamed };
            }
            if planner_text_only
                && (!announced.is_empty()
                    || matches!(
                        &outcome,
                        ProviderOutcome::Completed { tool_calls, finish_reason, .. }
                            if !tool_calls.is_empty() || finish_reason == "tool_calls"
                    ))
            {
                if let ProviderOutcome::Completed { usage, .. } = &outcome {
                    self.record_reply_usage(round, &request.model, usage);
                }
                self.reset_live_text(round, &streamed, &streamed_thinking);
                return RoundEnd::Failed {
                    finish_reason: "error".into(),
                    kind: "planning_tool_call".into(),
                    detail: "Plan Mode admits text responses only".into(),
                };
            }
            let text_only =
                announced.is_empty() && streamed_thinking.is_empty() && fact_input.is_none();
            if let ProviderOutcome::Dropped { ref detail, .. } = outcome {
                if detail.starts_with(super::provider_wire::DEGENERATE_REPETITION_PREFIX) {
                    self.discard_announced_tools(round, &announced);
                    self.reset_live_text(round, &streamed, &streamed_thinking);
                    if self.consecutive_repetition_aborts == 0 {
                        self.consecutive_repetition_aborts = 1;
                        return RoundEnd::RecoverRepetition;
                    }
                    return RoundEnd::Failed {
                        finish_reason: "error".to_owned(),
                        kind: "degenerate_repetition".to_owned(),
                        detail: detail.clone(),
                    };
                }
                if super::delivery_fence::is_delivery_unknown_detail(detail) {
                    // The request was already delivered but its outcome is
                    // unknown; replaying could double-execute or double-bill.
                    // Never resend or enter the whole-turn retry budget.
                    self.discard_announced_tools(round, &announced);
                    self.reset_live_text(round, &streamed, &streamed_thinking);
                    return RoundEnd::Failed {
                        finish_reason: "error".to_owned(),
                        kind: super::delivery_fence::DELIVERY_UNKNOWN_ERROR_KIND.to_owned(),
                        detail: detail.clone(),
                    };
                }
                // Mid-stream transport drop after visible text was already
                // emitted (with zero ambiguous tool calls): preserve emitted
                // output as continuation prefix and seamlessly continue on the
                // next healthy fallback route instead of wiping visible output!
                if !streamed.is_empty()
                    && announced.is_empty()
                    && !self.fallback.is_fallback_disabled()
                {
                    let needs_vision = request
                        .messages
                        .iter()
                        .any(|m| !m.is_meta && !m.images.is_empty());
                    let needs_video = request
                        .messages
                        .iter()
                        .any(|m| !m.is_meta && !m.videos.is_empty());
                    let requires_tools = request.allow_tools
                        && self.runtime.tool_schemas.is_some_and(|s| !s.is_empty());
                    let estimated_request_tokens =
                        super::context::estimate_messages_tokens(&request.messages).saturating_add(
                            self.active_context_budget
                                .as_ref()
                                .map_or(0, |b| b.tool_schema_tokens),
                        );
                    let runtime_ref = self.runtime;
                    let deprioritized_ref = &deprioritized_providers;
                    let drop_decision = self.fallback.on_outcome_with_selector(
                        python_round,
                        &outcome,
                        |remaining, current, _| {
                            select_best_fallback_candidate(
                                runtime_ref,
                                remaining,
                                current,
                                needs_vision,
                                needs_video,
                                requires_tools,
                                estimated_request_tokens,
                                deprioritized_ref,
                            )
                        },
                    );
                    if let FallbackDecision::RetryOnFallback {
                        event,
                        billing_label,
                        ..
                    } = drop_decision
                    {
                        continuation_prefix.push_str(&streamed);
                        self.trace.billing_labels.push(billing_label);
                        let from_provider = dispatched_providers.first().cloned();
                        let (next_providers, _) = self.providers_for_model(&event.fallback_model);
                        let to_provider = next_providers.first().cloned();
                        self.publish_fallback_with_providers(*event, from_provider, to_provider);
                        resend_on_fallback = true;
                        canonical_text_retry = false;
                        continue;
                    }
                }
                self.discard_announced_tools(round, &announced);
                self.reset_live_text(round, &streamed, &streamed_thinking);
                let kind = "premature_close";
                let Some(backoff_s) = self.turn_retry(kind) else {
                    return RoundEnd::Failed {
                        finish_reason: "error".to_owned(),
                        kind: kind.to_owned(),
                        detail: detail.clone(),
                    };
                };
                return RoundEnd::Resend {
                    text_only: canonical_text_retry && attempt == 0 && text_only,
                    backoff_s,
                };
            }
            if let ProviderOutcome::ContextOverflow { detail } = outcome {
                self.discard_announced_tools(round, &announced);
                self.reset_live_text(round, &streamed, &streamed_thinking);
                match self.heal_context_overflow(round, &request.model, attempt) {
                    OverflowHeal::Shrank => {
                        canonical_text_retry = false;
                        continue;
                    }
                    OverflowHeal::Cancelled => {
                        return RoundEnd::Stopped { partial: streamed };
                    }
                    OverflowHeal::Unshrinkable => {
                        // Before failing `context_limit`, check if any healthy
                        // fallback model has a strictly larger context window!
                        let current_win = self
                            .runtime
                            .model_context_windows
                            .get(&request.model)
                            .copied()
                            .or_else(|| {
                                self.active_context_budget
                                    .as_ref()
                                    .map(|b| b.context_window)
                            })
                            .unwrap_or(0);
                        if current_win > 0 && !self.fallback.is_fallback_disabled() {
                            let runtime_ref = self.runtime;
                            let needs_vision = request
                                .messages
                                .iter()
                                .any(|m| !m.is_meta && !m.images.is_empty());
                            let needs_video = request
                                .messages
                                .iter()
                                .any(|m| !m.is_meta && !m.videos.is_empty());
                            let requires_tools = request.allow_tools
                                && runtime_ref.tool_schemas.is_some_and(|s| !s.is_empty());
                            if let Some(event) = self.fallback.switch_for_context_overflow(
                                python_round,
                                &detail,
                                |remaining, current| {
                                    let mut best: Option<(usize, u64)> = None;
                                    for (idx, candidate) in remaining.iter().enumerate() {
                                        if candidate.is_empty() || candidate.as_str() == current {
                                            continue;
                                        }
                                        if !model_supports_request_capabilities(
                                            runtime_ref,
                                            candidate,
                                            needs_vision,
                                            needs_video,
                                            requires_tools,
                                        ) {
                                            continue;
                                        }
                                        let (_, avail) = providers_for_model_from_runtime(
                                            runtime_ref,
                                            candidate,
                                        );
                                        if !avail {
                                            continue;
                                        }
                                        let Some(&cand_win) =
                                            runtime_ref.model_context_windows.get(candidate)
                                        else {
                                            continue;
                                        };
                                        if cand_win > current_win
                                            && best.is_none_or(|(_, prev)| cand_win > prev)
                                        {
                                            best = Some((idx, cand_win));
                                        }
                                    }
                                    best.map(|(idx, _)| idx)
                                },
                            ) {
                                let from_provider = dispatched_providers.first().cloned();
                                let (next_providers, _) =
                                    self.providers_for_model(&event.fallback_model);
                                let to_provider = next_providers.first().cloned();
                                self.publish_fallback_with_providers(
                                    event,
                                    from_provider,
                                    to_provider,
                                );
                                resend_on_fallback = true;
                                canonical_text_retry = false;
                                continue;
                            }
                        }
                        return RoundEnd::Failed {
                            finish_reason: "context_limit".to_owned(),
                            kind: "context_limit".to_owned(),
                            detail,
                        };
                    }
                }
            }
            let now_ms = super::serve::now_unix_ms();
            let mut outcome_failed_provider: Option<String> = None;
            let mut upstream_wait_s: Option<f64> = None;
            if let ProviderOutcome::HttpError { status, detail, .. } = &outcome {
                let err_kind = http_error_kind(*status, detail);
                if matches!(*status, 402 | 429 | 529) || err_kind == "quota" {
                    upstream_wait_s = extract_retry_after_secs(detail, now_ms);
                    let extracted = extract_failed_sources_from_detail(detail);
                    if !extracted.is_empty() {
                        for src in extracted {
                            if let Some(pid) = src
                                .get("provider_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                if outcome_failed_provider.is_none() {
                                    outcome_failed_provider = Some(pid.to_owned());
                                }
                                deprioritized_providers.insert(pid.to_owned());
                            }
                            let mut entry = src;
                            if let Some(obj) = entry.as_object_mut() {
                                obj.entry("model".to_owned())
                                    .or_insert_with(|| json!(&request.model));
                            }
                            failed_sources.push(entry);
                        }
                    } else {
                        for pid in &dispatched_providers {
                            if !pid.is_empty() {
                                if outcome_failed_provider.is_none() {
                                    outcome_failed_provider = Some(pid.clone());
                                }
                                deprioritized_providers.insert(pid.clone());
                            }
                        }
                        let mut entry = json!({
                            "model": request.model,
                            "provider_id": outcome_failed_provider.as_deref().unwrap_or(""),
                            "status": status,
                            "kind": if *status == 529 { "overloaded" } else { err_kind },
                        });
                        if let Some(wait) = upstream_wait_s {
                            if let Some(obj) = entry.as_object_mut() {
                                obj.insert(
                                    "retry_after_seconds".to_owned(),
                                    json!(wait.ceil() as u64),
                                );
                                obj.insert(
                                    "resets_at".to_owned(),
                                    json!((now_ms / 1000).saturating_add(wait.ceil() as u64)),
                                );
                            }
                        }
                        failed_sources.push(entry);
                    }
                }
            }
            let needs_vision = request
                .messages
                .iter()
                .any(|m| !m.is_meta && !m.images.is_empty());
            let needs_video = request
                .messages
                .iter()
                .any(|m| !m.is_meta && !m.videos.is_empty());
            let requires_tools =
                request.allow_tools && self.runtime.tool_schemas.is_some_and(|s| !s.is_empty());
            let estimated_request_tokens =
                super::context::estimate_messages_tokens(&request.messages).saturating_add(
                    self.active_context_budget
                        .as_ref()
                        .map_or(0, |b| b.tool_schema_tokens),
                );
            let runtime_ref = self.runtime;
            let deprioritized_ref = &deprioritized_providers;
            let decision = self.fallback.on_outcome_with_selector(
                python_round,
                &outcome,
                |remaining, current, _kind| {
                    select_best_fallback_candidate(
                        runtime_ref,
                        remaining,
                        current,
                        needs_vision,
                        needs_video,
                        requires_tools,
                        estimated_request_tokens,
                        deprioritized_ref,
                    )
                },
            );
            match decision {
                FallbackDecision::Accept { .. } => {
                    self.consecutive_repetition_aborts = 0;
                    let ProviderOutcome::Completed {
                        text,
                        tool_calls,
                        finish_reason,
                        usage,
                        reasoning_blocks,
                    } = outcome
                    else {
                        return RoundEnd::Failed {
                            finish_reason: "error".into(),
                            kind: "internal".into(),
                            detail: "fallback accepted non-completed outcome".into(),
                        };
                    };
                    if let Some(input) = fact_input.as_ref().filter(|_| facts_returned) {
                        self.ports
                            .tools
                            .confirm_working_fact_input(input, self.cancel);
                    }
                    self.record_reply_usage(round, &request.model, &usage);
                    let tool_metas = if !tool_calls.is_empty() {
                        let pre_thinking = if !streamed_thinking.is_empty() {
                            streamed_thinking.clone()
                        } else {
                            reasoning_blocks
                                .iter()
                                .filter_map(|b| b.text.as_deref())
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        let streamed_live = attempt == 0 && !announced.is_empty();
                        self.announce_tools(
                            round,
                            &tool_calls,
                            attempt == 0,
                            streamed_live,
                            &announced,
                            &text,
                            &pre_thinking,
                        )
                    } else {
                        self.discard_announced_tools(round, &announced);
                        Vec::new()
                    };
                    let full_text = if continuation_prefix.is_empty() {
                        text
                    } else {
                        format!("{continuation_prefix}{text}")
                    };
                    return RoundEnd::Answer {
                        text: full_text,
                        tool_calls,
                        tool_metas,
                        finish_reason,
                        reasoning_blocks,
                        carried_steers: self.ledger.carried_blocks(&request.messages),
                        carried_bg_receipts: self.bg_ledger.carried_ids(&request.messages),
                        pre_executed,
                    };
                }
                FallbackDecision::RetrySameModel { backoff_s, .. } => {
                    self.discard_announced_tools(round, &announced);
                    self.reset_live_text(round, &streamed, &streamed_thinking);
                    // A same-model 429 resend waits exactly the provider's
                    // named reset (the pause is cancellable) instead of
                    // failing fast merely because that wait exceeds the
                    // generic local backoff cap. With no named reset, keep
                    // the pre-existing short-backoff resend: the provider
                    // may have reset instantly, and the bounded 429 budget
                    // still stops a persistently closed window honestly.
                    let effective_backoff = upstream_wait_s
                        .filter(|wait| *wait > backoff_s)
                        .unwrap_or(backoff_s);
                    if self.runtime.supply_authority.is_some() && effective_backoff > 0.0 {
                        let wait_ms = (effective_backoff * 1000.0).ceil() as u64;
                        let wake_at_ms = super::serve::now_unix_ms().saturating_add(wait_ms);
                        self.emit(
                            "supply_wait",
                            json!({
                                "wakeAtMs": wake_at_ms,
                                "waitMs": wait_ms,
                                "reason": format!(
                                    "Rate limit cooldown; retrying {} in {}s.",
                                    request.model,
                                    wait_ms.div_ceil(1000)
                                ),
                                "resumingModel": request.model,
                                "resumingProvider": dispatched_providers.first(),
                                "triedRoutes": failed_sources,
                            }),
                        );
                        self.flush_events();
                    }
                    (self.ports.pause)(effective_backoff);
                    canonical_text_retry &= text_only
                        && matches!(
                            &outcome,
                            ProviderOutcome::Completed { text, tool_calls, finish_reason, .. }
                                if super::fallback::is_empty_stop(text, tool_calls.is_empty(), finish_reason)
                        );
                    if self.runtime.ledger.is_none()
                        && canonical_text_retry
                        && self.request_messages.is_none()
                        && applied_scheduled_request.is_none()
                        && !self.cancel.is_cancelled()
                    {
                        let scheduled = self
                            .runtime
                            .scheduled_summary
                            .and_then(ScheduledSummarySource::claim);
                        if let Some(summary) = scheduled.as_ref() {
                            match self.enforce_reply_context(
                                &summary.budget,
                                &request.model,
                                round,
                                Some(summary),
                            ) {
                                ContextEnforcement::Admitted {
                                    compacted: true, ..
                                } => {
                                    *applied_scheduled_request = Some(summary.request_id.clone());
                                }
                                ContextEnforcement::Admitted { .. } => {}
                                ContextEnforcement::Cancelled => {
                                    return RoundEnd::Stopped { partial: streamed }
                                }
                                ContextEnforcement::Refused { refusal, .. } => {
                                    return RoundEnd::Failed {
                                        finish_reason: "context_limit".to_owned(),
                                        kind: "context_limit".to_owned(),
                                        detail: format!("{refusal:?}"),
                                    }
                                }
                            }
                        }
                    }
                }
                FallbackDecision::RetryOnFallback {
                    mut event,
                    billing_label,
                    discard_partial,
                } => {
                    canonical_text_retry = false;
                    self.discard_announced_tools(round, &announced);
                    let refusal = event.fallback_kind == super::fallback::CONTENT_FILTER_KIND;
                    if !refusal && !streamed.is_empty() && announced.is_empty() {
                        // Preserve already-streamed visible bytes as an explicit
                        // continuation prefix rather than wiping/replaying them!
                        continuation_prefix.push_str(&streamed);
                    } else if discard_partial {
                        self.reset_live_text(round, &streamed, &streamed_thinking);
                    }
                    self.trace.billing_labels.push(billing_label);
                    let from_provider = outcome_failed_provider
                        .clone()
                        .or_else(|| dispatched_providers.first().cloned())
                        .filter(|s| !s.is_empty());
                    let (next_providers, _) = self.providers_for_model(&event.fallback_model);
                    let to_provider = next_providers
                        .iter()
                        .find(|p| !deprioritized_providers.contains(*p))
                        .or_else(|| next_providers.first())
                        .cloned()
                        .filter(|s| !s.is_empty());
                    if !refusal && (from_provider.is_some() || to_provider.is_some()) {
                        annotate_fallback_reason(
                            &mut event,
                            from_provider.as_deref(),
                            to_provider.as_deref(),
                        );
                    }
                    self.publish_fallback_with_providers(*event, from_provider, to_provider);
                    if refusal {
                        self.fallback.record_refused_history(&self.history);
                    }
                    resend_on_fallback = true;
                }
                FallbackDecision::Fail { kind } => {
                    self.discard_announced_tools(round, &announced);
                    if kind == FailureKind::ModelRefusal {
                        self.reset_live_text(round, &streamed, &streamed_thinking);
                    }
                    let (finish_reason, kind, mut detail) = failure_text(&kind, &outcome);
                    // Whether the provider named a reset time decides only
                    // how the exhausted-sources receipt is phrased. It must
                    // never veto the whole-turn retry budget below: a 41s
                    // reset is still inside retryable ratelimit, and the
                    // generic local backoff cap is not a provider limit.
                    let has_named_reset = upstream_wait_s.is_some();
                    if matches!(kind.as_str(), "quota" | "ratelimit")
                        && (failed_sources.len() > 1 || has_named_reset)
                    {
                        detail = format_exhausted_sources_detail(&failed_sources, &detail, &kind);
                    }
                    // A provider-named reset (Retry-After / resets_at) is
                    // protocol-sourced: honor it with a turn-level retry
                    // instead of settling failed. Same-model 429 fallback
                    // attempts do not suppress a named-reset retry.
                    let skip_turn_retry = kind == "ratelimit"
                        && self.fallback.fallback_429_attempts() > 0
                        && !has_named_reset;
                    if !skip_turn_retry {
                        if let Some(backoff_s) = self.turn_retry(&kind) {
                            let wait_s = upstream_wait_s.filter(|wait| *wait > backoff_s);
                            return RoundEnd::RetryTurn {
                                backoff_s: wait_s.unwrap_or(backoff_s),
                                kind,
                            };
                        }
                    }
                    return RoundEnd::Failed {
                        finish_reason,
                        kind,
                        detail,
                    };
                }
            }
        }
    }

    fn heal_context_overflow(&mut self, round: u32, model: &str, attempt: u32) -> OverflowHeal {
        if self.cancel.is_cancelled() {
            return OverflowHeal::Cancelled;
        }
        let base_messages = self.request_messages.as_ref().unwrap_or(&self.history);
        let tokens_before = super::context::estimate_messages_tokens(base_messages);
        let msgs_before = base_messages.len() as i64;

        // 1. If a unified context ledger is bound, try emergency ledger
        //    alignment/compaction first (adopting any sealed episodes/eras and
        //    degrading live spans to L1 skeletons).
        if let Some(binding) = self.runtime.ledger.as_ref() {
            if let Some(frame) = self.ledger_frame() {
                let compact_token =
                    format!("{}:{round}:overflow:{attempt}", self.config.attempt_id);
                if let Ok(Some(compiled)) =
                    binding
                        .port
                        .emergency_compact_context(&frame, "", &compact_token)
                {
                    let next_view = messages_from_compiled_view(&compiled, &self.history);
                    let tokens_after = super::context::estimate_messages_tokens(&next_view);
                    if tokens_after < tokens_before {
                        let msgs_after = next_view.len() as i64;
                        self.request_messages = Some(next_view);
                        self.cached_ledger_watermark = None;
                        self.ledger_unmarked_tail = None;
                        self.ledger_last_msg_is_l0 = false;
                        self.ports.tools.on_context_compacted();
                        let conv_id = frame.conversation_id.clone();
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let (compaction, compaction_done) = ledger_overflow_compaction_fields(
                            &conv_id,
                            round,
                            &self.config.attempt_id,
                            model,
                            tokens_before as i64,
                            tokens_after as i64,
                            msgs_before,
                            msgs_after,
                            ts,
                        );
                        self.emit("compaction", compaction);
                        self.emit("compaction_done", compaction_done);
                        self.flush_events();
                        return OverflowHeal::Shrank;
                    }
                }
            }
        }

        // 2. Synchronous L2 summary compaction with strict progress invariant:
        //    estimated tokens MUST strictly decrease before re-dispatch.
        let conv_id = self
            .active_context_budget
            .as_ref()
            .map(|cfg| cfg.conversation_id.clone())
            .or_else(|| {
                self.runtime
                    .ledger
                    .as_ref()
                    .map(|l| l.conversation_id.clone())
            })
            .unwrap_or_else(|| self.config.turn_id.clone());
        let checklist = self
            .active_context_budget
            .as_ref()
            .and_then(|cfg| cfg.checklist.as_ref());
        let tool_schema_tokens = self
            .active_context_budget
            .as_ref()
            .map_or(0, |cfg| cfg.tool_schema_tokens);

        let mut summary_usage = None;
        let outcome = if self.runtime.ledger.is_some() {
            let mut working = self
                .request_messages
                .clone()
                .unwrap_or_else(|| self.history.clone());
            let res = compact_after_context_overflow(
                &conv_id,
                checklist,
                tool_schema_tokens,
                model,
                round,
                &mut working,
                self.ports.provider,
                self.ports.store,
                self.cancel,
                &mut summary_usage,
            );
            if matches!(res, OverflowCompaction::Shrank { .. }) {
                self.request_messages = Some(working);
                self.cached_ledger_watermark = None;
                self.ledger_unmarked_tail = None;
                self.ledger_last_msg_is_l0 = false;
            }
            res
        } else {
            let res = compact_after_context_overflow(
                &conv_id,
                checklist,
                tool_schema_tokens,
                model,
                round,
                &mut self.history,
                self.ports.provider,
                self.ports.store,
                self.cancel,
                &mut summary_usage,
            );
            self.sync_prior_turn_tool_count_after_compaction();
            res
        };

        if summary_usage.is_none()
            && matches!(outcome, OverflowCompaction::Cancelled)
            && self.cancel.reason().as_deref() == Some(super::serve::attended_deadline::EXCEEDED)
        {
            self.deadline_usage_unconfirmed = true;
        }
        if let Some(usage) = summary_usage {
            let fields = self
                .trace
                .usage_totals
                .record_round(round, model, "SUMMARY", &usage);
            if !self.runtime.omit_trace_history {
                self.trace.usage_rounds.push(usage);
            }
            if self.runtime.emit_round_usage {
                self.emit("round_usage", fields);
            }
        }
        match outcome {
            OverflowCompaction::Shrank { events, .. } => {
                for (event, fields) in events {
                    self.emit(event, fields);
                }
                self.flush_events();
                let after_messages = self.request_messages.as_ref().unwrap_or(&self.history);
                if super::context::estimate_messages_tokens(after_messages) < tokens_before {
                    self.ports.tools.on_context_compacted();
                    OverflowHeal::Shrank
                } else {
                    OverflowHeal::Unshrinkable
                }
            }
            OverflowCompaction::Unshrinkable { events } => {
                for (event, fields) in events {
                    self.emit(event, fields);
                }
                self.flush_events();
                OverflowHeal::Unshrinkable
            }
            OverflowCompaction::Cancelled => OverflowHeal::Cancelled,
        }
    }

    fn turn_retry(&mut self, kind: &str) -> Option<f64> {
        if self.turn_retries >= self.config.auto_turn_retry_max {
            return None;
        }
        let backoff = auto_retry_turn(kind, self.turn_retries, false, false)?;
        self.turn_retries += 1;
        Some(backoff)
    }

    /// Streamed calls are announced as they arrive on a round's first
    /// attempt; a retried attempt announces them after its reset.
    fn record_reply_usage(&mut self, round: u32, model: &str, usage: &Value) {
        if let Some(pf) = usage
            .get("_dispatch")
            .and_then(|d| d.get("provider_failover"))
            .and_then(Value::as_object)
        {
            let from_p = pf
                .get("from_provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let to_p = pf
                .get("to_provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reason = pf
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("ratelimit")
                .trim();
            if !to_p.is_empty() && from_p != to_p {
                self.trace.fallbacks.push(FallbackRecord {
                    from: model.to_owned(),
                    to: model.to_owned(),
                    kind: reason.to_owned(),
                    from_provider: (!from_p.is_empty()).then(|| from_p.to_owned()),
                    to_provider: Some(to_p.to_owned()),
                });
            }
        }
        let has_usage = usage.as_object().is_some_and(|m| !m.is_empty());
        if has_usage && !self.runtime.omit_trace_history {
            self.trace.usage_rounds.push(usage.clone());
        }
        let tag = if model != self.config.primary_model {
            "FALLBACK".to_owned()
        } else {
            format!("R{round}")
        };
        if has_usage || self.runtime.emit_round_usage {
            let ev_fields = self
                .trace
                .usage_totals
                .record_round(round, model, &tag, usage);
            if self.runtime.emit_round_usage {
                self.emit("round_usage", ev_fields);
            }
        }
    }

    fn alloc_tool_round_num(&mut self) -> u32 {
        let current = self.next_tool_round_num;
        self.next_tool_round_num = self.next_tool_round_num.saturating_add(1);
        current
    }

    fn discard_announced_tools(
        &mut self,
        round: u32,
        announced: &[(ToolCall, Option<AnnouncedToolMeta>)],
    ) {
        let mut emitted = false;
        let llm_round = i64::from(round.saturating_sub(1));
        let t_end = super::serve::now_unix_ms() as f64;
        for (_, maybe_meta) in announced {
            let Some(meta) = maybe_meta else {
                continue;
            };
            emitted = true;
            self.emit(
                "tool_result",
                json!({
                    "roundNum": i64::from(meta.tool_round_num),
                    "llmRound": llm_round,
                    "toolCallId": meta.call_id,
                    "toolName": meta.tool_name,
                    "query": meta.query,
                    "results": [],
                    "status": "aborted",
                    "_providerAttemptDiscarded": true,
                    "tStart": meta.t_start,
                    "tEnd": t_end,
                }),
            );
        }
        if emitted {
            self.flush_events();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn announce_tools(
        &mut self,
        round: u32,
        calls: &[ToolCall],
        while_streaming: bool,
        already_announced: bool,
        announced: &[(ToolCall, Option<AnnouncedToolMeta>)],
        pre_tool_text: &str,
        pre_tool_thinking: &str,
    ) -> Vec<AnnouncedToolMeta> {
        if !while_streaming {
            self.emit_reset(round, false);
        }
        let mut metas = Vec::with_capacity(calls.len());
        if already_announced {
            let mut used = vec![false; announced.len()];
            for (idx, call) in calls.iter().enumerate() {
                if let Some((pos, (_, Some(meta)))) =
                    announced.iter().enumerate().find(|(i, (ann_call, meta))| {
                        !used[*i] && meta.is_some() && ann_call.id == call.id
                    })
                {
                    used[pos] = true;
                    metas.push(meta.clone());
                } else {
                    let meta = self.emit_tool_start(
                        round,
                        call,
                        (idx == 0).then_some(pre_tool_text),
                        (idx == 0).then_some(pre_tool_thinking),
                    );
                    metas.push(meta);
                }
            }
        } else {
            for (idx, call) in calls.iter().enumerate() {
                let meta = self.emit_tool_start(
                    round,
                    call,
                    (idx == 0).then_some(pre_tool_text),
                    (idx == 0).then_some(pre_tool_thinking),
                );
                metas.push(meta);
            }
        }
        if while_streaming {
            self.emit_reset(round, false);
        }
        metas
    }

    fn emit_tool_start(
        &mut self,
        round: u32,
        call: &ToolCall,
        pre_tool_text: Option<&str>,
        pre_tool_thinking: Option<&str>,
    ) -> AnnouncedToolMeta {
        let (meta, fields) = self.prepare_tool_start(round, call, pre_tool_text, pre_tool_thinking);
        self.emit("tool_start", Value::Object(fields));
        meta
    }

    /// Build one streaming tool announcement and its contracted event fields
    /// without stamping `seq`. The streaming flusher stamps identity/sequence
    /// and commits it in order behind any buffered deltas; non-streaming
    /// callers use [`Self::emit_tool_start`].
    fn prepare_tool_start(
        &mut self,
        round: u32,
        call: &ToolCall,
        pre_tool_text: Option<&str>,
        pre_tool_thinking: Option<&str>,
    ) -> (AnnouncedToolMeta, Map<String, Value>) {
        let tool_round_num = self.alloc_tool_round_num();
        let llm_round = i64::from(round.saturating_sub(1));
        let t_start = super::serve::now_unix_ms() as f64;
        let (parsed_args, tool_args_str, repaired_meta, parsed_outcome) =
            if self.runtime.enable_tool_input_repair {
                let schema = self
                    .runtime
                    .tool_schemas
                    .and_then(|map| map.get(&call.name));
                match parse_and_repair_tool_arguments(&call.name, &call.arguments, schema) {
                    Ok(repaired) => {
                        let args_str = serde_json::to_string(&repaired.args)
                            .unwrap_or_else(|_| call.arguments.clone());
                        let rep_meta = repaired
                            .repaired
                            .then(|| build_repaired_meta(&repaired.notes));
                        let args_arc = Arc::new(repaired.args);
                        (
                            Arc::clone(&args_arc),
                            args_str.clone(),
                            rep_meta.clone(),
                            Ok(CachedToolRepair {
                                args: args_arc,
                                args_json: args_str,
                                repaired_meta: rep_meta,
                            }),
                        )
                    }
                    Err(failure) => {
                        let fallback = Arc::new(
                            serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null),
                        );
                        (fallback, call.arguments.clone(), None, Err(failure))
                    }
                }
            } else {
                let args_arc =
                    Arc::new(serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null));
                let args_str = call.arguments.clone();
                (
                    Arc::clone(&args_arc),
                    args_str.clone(),
                    None,
                    Ok(CachedToolRepair {
                        args: args_arc,
                        args_json: args_str,
                        repaired_meta: None,
                    }),
                )
            };
        let display = tofu_tasks::tool_display::format_tool_start(&call.name, &parsed_args);
        let mut obj = Map::new();
        obj.insert("roundNum".into(), json!(i64::from(tool_round_num)));
        obj.insert("llmRound".into(), json!(llm_round));
        obj.insert("toolCallId".into(), json!(call.id));
        obj.insert("toolName".into(), json!(call.name));
        obj.insert("query".into(), json!(display.query));
        obj.insert("toolArgs".into(), json!(tool_args_str));
        obj.insert("status".into(), json!("searching"));
        obj.insert("attentionKind".into(), json!(display.attention_kind));
        obj.insert("source".into(), json!("native_direct"));
        obj.insert("tStart".into(), json!(t_start));
        for (k, v) in display.extra_fields {
            obj.entry(k).or_insert(v);
        }
        if let Some(ref rep) = repaired_meta {
            obj.insert("_repaired".into(), rep.clone());
        }
        if let Some(text) = pre_tool_text.filter(|s| !s.trim().is_empty()) {
            obj.insert("assistantContent".into(), json!(text));
        }
        if let Some(think) = pre_tool_thinking.filter(|s| !s.trim().is_empty()) {
            obj.insert("thinking".into(), json!(think));
        }
        (
            AnnouncedToolMeta {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                tool_round_num,
                query: display.query,
                t_start,
                repaired_meta,
                parsed_outcome,
            },
            obj,
        )
    }

    fn reset_live_text(&mut self, round: u32, streamed: &str, streamed_thinking: &str) {
        if !streamed.is_empty() || !streamed_thinking.is_empty() {
            self.emit_reset(round, true);
        }
    }

    fn emit_reset(&mut self, round: u32, discard: bool) {
        self.live_text.clear();
        self.live_thinking.clear();
        self.trace.content.clear();
        self.emit(
            "delta_reset",
            json!({"roundNum": round, "discard": discard, "contentEpoch": round}),
        );
    }

    fn providers_for_model(&self, model: &str) -> (Vec<String>, bool) {
        providers_for_model_from_runtime(self.runtime, model)
    }

    fn publish_fallback(&mut self, event: tofu_contracts::generated_events_v1::ModelFallbackEvent) {
        self.publish_fallback_with_providers(event, None, None);
    }

    fn publish_fallback_with_providers(
        &mut self,
        mut event: tofu_contracts::generated_events_v1::ModelFallbackEvent,
        from_provider: Option<String>,
        to_provider: Option<String>,
    ) {
        if event.from_provider.is_none() {
            event.from_provider = from_provider.clone();
        }
        if event.to_provider.is_none() {
            event.to_provider = to_provider.clone();
        }
        if let Some(&new_window) = self
            .runtime
            .model_context_windows
            .get(&event.fallback_model)
            .filter(|&&w| w > 0)
        {
            let (max_out, fixed_overhead) =
                if let Some(budget) = self.active_context_budget.as_mut() {
                    budget.context_window = new_window;
                    budget.model_id = Some(event.fallback_model.clone());
                    budget.provider_id = to_provider.clone();
                    (budget.max_output_tokens, budget.tool_schema_tokens)
                } else {
                    (0, 0)
                };
            if let Some(binding) = self.runtime.ledger.as_ref() {
                binding.port.reconfigure_for_model(
                    new_window,
                    max_out,
                    fixed_overhead,
                    &event.fallback_model,
                    to_provider.as_deref(),
                );
                self.request_messages = None;
                self.cached_ledger_watermark = None;
                self.ledger_unmarked_tail = None;
            }
        }
        self.trace.fallbacks.push(FallbackRecord {
            from: event.fallback_from.clone(),
            to: event.fallback_model.clone(),
            kind: event.fallback_kind.clone(),
            from_provider,
            to_provider,
        });
        let fields = serde_json::to_value(&event).expect("generated events serialize");
        self.emit("model_fallback", fields);
    }

    /// Plan every call, repair/validate arguments, enforce optional human
    /// approval gates, commit durable intents in call order, run the admitted
    /// calls at once (one thread per call, no pool), then settle in order.
    fn refuse_tool_batch(
        &mut self,
        round: u32,
        calls: &[ToolCall],
        tool_metas: &[AnnouncedToolMeta],
        reason: &str,
    ) {
        self.flush_events();
        for (index, call) in calls.iter().enumerate() {
            let meta = tool_metas.get(index);
            let tool_round_num = meta.map_or(round, |m| m.tool_round_num);
            let query = meta.map_or(call.arguments.as_str(), |m| m.query.as_str());
            let t_start = meta.map_or_else(|| super::serve::now_unix_ms() as f64, |m| m.t_start);
            let effect = plan_effect(
                call,
                i64::from(tool_round_num),
                RecoveryPolicy::from(self.ports.tools.effect_class(&call.name)),
                EffectScope::Attempt,
                operation_id(&self.config.attempt_id, round, index, &call.id),
            )
            .effect;
            self.settle_tool(
                round,
                tool_round_num,
                call,
                meta.and_then(|m| m.parsed_outcome.as_ref().ok().map(|c| c.args.as_ref())),
                effect,
                ToolRun::RefusedBeforeEntry {
                    reason: reason.into(),
                },
                query,
                t_start,
                None,
                meta.and_then(|m| m.repaired_meta.as_ref()),
                Some(Value::Object(build_rejection_map(
                    "budget_exceeded",
                    &call.name,
                    &call.arguments,
                    reason,
                ))),
            );
        }
    }

    fn run_tools(
        &mut self,
        round: u32,
        calls: &[ToolCall],
        tool_metas: &[AnnouncedToolMeta],
        mut pre_executed: PreExecutedMap,
        truncated_at_length: bool,
    ) {
        let mut effective_calls: Vec<ToolCall> = calls.to_vec();
        let tool_round_nums: Vec<u32> = calls
            .iter()
            .enumerate()
            .map(|(idx, _)| tool_metas.get(idx).map_or(round, |m| m.tool_round_num))
            .collect();
        let mut queries: Vec<String> = calls
            .iter()
            .enumerate()
            .map(|(idx, call)| {
                tool_metas
                    .get(idx)
                    .map(|m| m.query.clone())
                    .unwrap_or_else(|| {
                        let parsed =
                            serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null);
                        tofu_tasks::tool_display::format_tool_start(&call.name, &parsed).query
                    })
            })
            .collect();
        let t_starts: Vec<f64> = calls
            .iter()
            .enumerate()
            .map(|(idx, _)| {
                tool_metas
                    .get(idx)
                    .map_or_else(|| super::serve::now_unix_ms() as f64, |m| m.t_start)
            })
            .collect();
        let mut repaired_metas: Vec<Option<Value>> = calls
            .iter()
            .enumerate()
            .map(|(idx, _)| tool_metas.get(idx).and_then(|m| m.repaired_meta.clone()))
            .collect();
        let mut parsed_args_cache: Vec<Option<Arc<Value>>> = calls
            .iter()
            .enumerate()
            .map(|(idx, _)| {
                tool_metas
                    .get(idx)
                    .and_then(|m| m.parsed_outcome.as_ref().ok().map(|c| Arc::clone(&c.args)))
            })
            .collect();
        let mut rejections: Vec<Option<Value>> = vec![None; calls.len()];
        let mut t_ends: Vec<Option<f64>> = vec![None; calls.len()];
        let mut admitted = Vec::new();
        let mut settled: Vec<Option<(ExecutionEffect, ToolRun)>> = vec![None; calls.len()];
        let active_model = self.fallback.model_for_request(false).to_owned();
        let llm_round_u32 = round.saturating_sub(1);
        let llm_round = i64::from(llm_round_u32);
        let tools = self.ports.tools;
        let cancel = self.cancel;

        for (index, raw_call) in calls.iter().enumerate() {
            let tool_round_num = tool_round_nums[index];
            let t_start = t_starts[index];
            let policy = RecoveryPolicy::from(self.ports.tools.effect_class(&raw_call.name));
            let op_id = operation_id(&self.config.attempt_id, round, index, &raw_call.id);
            // Planning only uses the call identity. Every slot must settle, even if
            // Stop arrived while an earlier call was waiting for approval.
            let planned = plan_effect(
                raw_call,
                i64::from(tool_round_num),
                policy,
                EffectScope::Attempt,
                op_id,
            );
            if cancel.is_cancelled() || self.is_quiescing() {
                settled[index] = Some((planned.effect, ToolRun::Cancelled { entered: false }));
                continue;
            }

            // 1. Optional tool-input JSON salvage, alias normalization, and schema validation.
            //    When the provider ended at `finish_reason == "length"`, delimiter-balancing
            //    salvage is disabled and incomplete/unparseable calls are refused before entry.
            //    Otherwise reuse the announcement-stage parse/repair result so each call's
            //    JSON arguments are parsed and validated once.
            if self.runtime.enable_tool_input_repair {
                let cached_or_fresh = match tool_metas.get(index) {
                    Some(meta) if !truncated_at_length && meta.call_id == raw_call.id => {
                        match &meta.parsed_outcome {
                            Ok(cached) => Ok((
                                Arc::clone(&cached.args),
                                cached.args_json.clone(),
                                cached.repaired_meta.clone(),
                            )),
                            Err(failure) => Err(failure.clone()),
                        }
                    }
                    _ => {
                        let schema = self
                            .runtime
                            .tool_schemas
                            .and_then(|map| map.get(&raw_call.name));
                        parse_and_repair_tool_arguments_for_finish(
                            &raw_call.name,
                            &raw_call.arguments,
                            schema,
                            truncated_at_length,
                        )
                        .map(|repaired| {
                            let args_json = serde_json::to_string(&repaired.args)
                                .unwrap_or_else(|_| raw_call.arguments.clone());
                            let rep_meta = repaired
                                .repaired
                                .then(|| build_repaired_meta(&repaired.notes));
                            (Arc::new(repaired.args), args_json, rep_meta)
                        })
                    }
                };
                match cached_or_fresh {
                    Ok((args_arc, repaired_args_str, rep_meta)) => {
                        effective_calls[index].arguments = repaired_args_str;
                        parsed_args_cache[index] = Some(Arc::clone(&args_arc));
                        if let Some(rep_meta) = rep_meta {
                            if repaired_metas[index].is_none() {
                                let refreshed = tofu_tasks::tool_display::format_tool_start(
                                    &raw_call.name,
                                    &args_arc,
                                );
                                queries[index] = refreshed.query.clone();
                                self.emit(
                                    "tool_progress",
                                    json!({
                                        "roundNum": i64::from(tool_round_num),
                                        "toolCallId": raw_call.id,
                                        "toolName": raw_call.name,
                                        "query": refreshed.query,
                                        "_repaired": rep_meta,
                                        "tStart": t_start,
                                    }),
                                );
                                self.flush_events();
                                repaired_metas[index] = Some(rep_meta);
                            }
                        }
                    }
                    Err(failure) => {
                        let reason_code = if truncated_at_length {
                            "truncated_at_max_tokens"
                        } else {
                            "invalid_tool_arguments"
                        };
                        self.emit(
                            "tool_schema_rejected",
                            json!({
                                "toolCallId": raw_call.id,
                                "toolName": raw_call.name,
                                "stage": "tool_input_validation",
                                "reasonCode": reason_code,
                                "detail": failure.message,
                                "action": "refused_before_entry",
                                "model": active_model,
                                "parentSpanId": format!("{}:r{round}", self.config.attempt_id),
                                "roundNum": i64::from(tool_round_num),
                            }),
                        );
                        self.flush_events();
                        rejections[index] = Some(Value::Object(build_rejection_map(
                            if truncated_at_length {
                                "truncated_at_max_tokens"
                            } else {
                                "schema_validation"
                            },
                            &raw_call.name,
                            &raw_call.arguments,
                            &failure.message,
                        )));
                        settled[index] = Some((
                            planned.effect,
                            ToolRun::RefusedBeforeEntry {
                                reason: failure.to_model_message(&raw_call.name),
                            },
                        ));
                        continue;
                    }
                }
            } else if truncated_at_length {
                let trimmed = raw_call.arguments.trim();
                let valid_complete_object = !trimmed.is_empty()
                    && serde_json::from_str::<Value>(trimmed).is_ok_and(|value| value.is_object());
                if !valid_complete_object {
                    let failure = truncated_tool_call_error(&raw_call.name);
                    self.emit(
                        "tool_schema_rejected",
                        json!({
                            "toolCallId": raw_call.id,
                            "toolName": raw_call.name,
                            "stage": "tool_input_validation",
                            "reasonCode": "truncated_at_max_tokens",
                            "detail": failure.message,
                            "action": "refused_before_entry",
                            "model": active_model,
                            "parentSpanId": format!("{}:r{round}", self.config.attempt_id),
                            "roundNum": i64::from(tool_round_num),
                        }),
                    );
                    self.flush_events();
                    rejections[index] = Some(Value::Object(build_rejection_map(
                        "truncated_at_max_tokens",
                        &raw_call.name,
                        &raw_call.arguments,
                        &failure.message,
                    )));
                    settled[index] = Some((
                        planned.effect,
                        ToolRun::RefusedBeforeEntry {
                            reason: failure.to_model_message(&raw_call.name),
                        },
                    ));
                    continue;
                }
            }

            let call = &effective_calls[index];

            // 2. Optional human-approval gate before mutating effect entry.
            if policy != RecoveryPolicy::ReadOnly {
                if let Some(gate) = self.runtime.approval_gate {
                    if gate.requires_approval(call) {
                        let guidance_id =
                            format!("approve:{}:{round}:{index}", self.config.attempt_id);
                        let detail = format!(
                            "Approve tool {}({})",
                            call.name,
                            py_prefix(&call.arguments, ARGUMENT_PREVIEW_CHARS)
                        );
                        self.emit("approval_required", json!({"detail": detail}));
                        self.emit(
                            "human_guidance_request",
                            json!({
                                "roundNum": i64::from(tool_round_num),
                                "toolCallId": call.id,
                                "guidanceId": guidance_id,
                                "question": detail,
                                "responseType": "choice",
                                "options": [
                                    {"id": "approve", "label": "Approve"},
                                    {"id": "deny", "label": "Deny"},
                                ],
                            }),
                        );
                        self.flush_events();
                        match gate.await_approval(&guidance_id, call, self.cancel) {
                            ApprovalDecision::Approved if !cancel.is_cancelled() => {}
                            ApprovalDecision::Denied(reason) => {
                                rejections[index] = Some(Value::Object(build_rejection_map(
                                    "approval_denied",
                                    &call.name,
                                    &call.arguments,
                                    &reason,
                                )));
                                settled[index] =
                                    Some((planned.effect, ToolRun::RefusedBeforeEntry { reason }));
                                continue;
                            }
                            ApprovalDecision::Cancelled | ApprovalDecision::Approved => {
                                settled[index] =
                                    Some((planned.effect, ToolRun::Cancelled { entered: false }));
                                continue;
                            }
                        }
                    }
                }
            }

            // 2b. Optional composable `HarnessHook::before_tool` interception before effect entry.
            let mut hook_refusal: Option<String> = None;
            if !cancel.is_cancelled() {
                for hook in &self.runtime.hooks {
                    match hook.before_tool(round, call, cancel) {
                        HookDecision::Continue => {}
                        HookDecision::Refuse { reason } => {
                            hook_refusal = Some(reason);
                            break;
                        }
                    }
                    if cancel.is_cancelled() {
                        break;
                    }
                }
            }
            if cancel.is_cancelled() {
                settled[index] = Some((planned.effect, ToolRun::Cancelled { entered: false }));
                continue;
            }
            if let Some(reason) = hook_refusal {
                rejections[index] = Some(Value::Object(build_rejection_map(
                    "hook_refused",
                    &call.name,
                    &call.arguments,
                    &reason,
                )));
                settled[index] = Some((planned.effect, ToolRun::RefusedBeforeEntry { reason }));
                continue;
            }

            // 3. Stop may have arrived during hooks or the event flush. Check
            // before writing an entered intent and again after its ACK.
            self.flush_events();
            if cancel.is_cancelled() || self.is_quiescing() {
                settled[index] = Some((planned.effect, ToolRun::Cancelled { entered: false }));
                continue;
            }
            let ack = planned
                .intent
                .as_ref()
                .map(|intent| self.retry_transient(|store| store.commit_tool_intent(intent)));
            if let (Some(intent), Some(Ok(()))) = (&planned.intent, &ack) {
                if !self.runtime.omit_trace_history {
                    self.trace.events.push(intent.clone());
                }
                self.ports.sink.publish(intent);
            }
            match decide_entry(planned, ack, self.cancel.is_cancelled()) {
                EntryDecision::Enter(effect) => {
                    if self.tool_limit.is_some() {
                        self.admitted_tool_calls = self.admitted_tool_calls.saturating_add(1);
                    }
                    if policy == RecoveryPolicy::ReadOnly {
                        if let Some((pre_name, pre_args, pre_run, pre_t_end)) =
                            pre_executed.remove(&call.id)
                        {
                            if pre_name == call.name && pre_args == call.arguments {
                                settled[index] = Some((effect, pre_run));
                                t_ends[index] = Some(pre_t_end);
                                continue;
                            }
                        }
                    }
                    let guidance_id = format!("hg_{}", effect.operation_id);
                    match tools.prepare_human_guidance(call, &guidance_id, cancel) {
                        Ok(Some(prompt)) => {
                            if round == self.runtime.initial_round_offset.saturating_add(1)
                                && call.name == "ask_human"
                                && prompt.response_type == "free_text"
                                && self.config.resumed_accepted_model.is_none()
                            {
                                if let Some(assistant) = self.history.last().filter(|message| {
                                    message.role == Role::Assistant
                                        && matches!(message.tool_calls.as_slice(), [original] if original == call)
                                }) {
                                    let witness = tofu_contracts::pending_guidance::PendingGuidanceWitness {
                                        guidance_id: guidance_id.clone(),
                                        tool_call_id: call.id.clone(),
                                        operation_id: effect.operation_id.clone(),
                                        arguments: call.arguments.clone(),
                                        assistant_content: assistant.content.clone(),
                                        question: prompt.question.clone(),
                                    };
                                    if witness.is_valid() {
                                        self.checkpoint_with_guidance(None, Some(witness));
                                    }
                                }
                            }
                            self.emit(
                                "human_guidance_request",
                                json!({
                                    "roundNum": i64::from(tool_round_num),
                                    "toolCallId": call.id,
                                    "guidanceId": guidance_id,
                                    "question": prompt.question,
                                    "responseType": prompt.response_type,
                                    "options": prompt.options,
                                }),
                            );
                            if self.commit_pending_events().is_ok() {
                                admitted.push((index, effect, Some(prompt.wait)));
                            } else {
                                settled[index] = Some((
                                    effect,
                                    ToolRun::RefusedBeforeEntry {
                                        reason: "human question could not be published".into(),
                                    },
                                ));
                            }
                        }
                        Ok(None) => admitted.push((index, effect, None)),
                        Err(reason) => {
                            settled[index] = Some((effect, ToolRun::RefusedBeforeEntry { reason }));
                        }
                    }
                }
                EntryDecision::Refused { effect, reason } => {
                    let reason = match reason {
                        EntryRefusal::IntentNotAcknowledged(_) => INTENT_NOT_ACKNOWLEDGED,
                        EntryRefusal::Cancelled => "cancelled before entry",
                    };
                    settled[index] = Some((
                        effect,
                        ToolRun::RefusedBeforeEntry {
                            reason: reason.to_string(),
                        },
                    ));
                }
            }
        }
        let issued: HashMap<_, _> = admitted
            .iter()
            .filter(|(index, _, _)| {
                let name = effective_calls[*index].name.as_str();
                tofu_contracts::project_file_write::supports_managed_replacement(name)
                    && tools.requires_live_events(name)
            })
            .map(|(index, effect, _)| (*index, effect.clone()))
            .collect();
        let mut prepared_files = HashMap::new();
        let tool_round_nums_ref = &tool_round_nums;
        let parsed_args_ref = &parsed_args_cache;
        let waves = match partition_causal_waves(admitted, &effective_calls, tools) {
            Ok(waves) => waves,
            Err(error) => {
                self.tool_settlement_error.get_or_insert(error);
                return;
            }
        };
        let is_quiescing = self.runtime.is_quiescing;
        let mut runs: Vec<(usize, ExecutionEffect, ToolRun, f64)> = Vec::new();
        for wave in waves {
            if cancel.is_cancelled() || self.is_quiescing() {
                let now_ms = super::serve::now_unix_ms() as f64;
                for (index, effect, _guidance) in wave {
                    runs.push((index, effect, ToolRun::Cancelled { entered: false }, now_ms));
                }
                continue;
            }
            let wave_runs: Vec<(usize, ExecutionEffect, ToolRun, f64)> =
                std::thread::scope(|scope| {
                    let (events, live_events) = std::sync::mpsc::channel();
                    let handles: Vec<_> =
                        wave.into_iter()
                            .map(|(index, effect, guidance)| {
                                let call = &effective_calls[index];
                                let parsed_args = parsed_args_ref[index].as_deref();
                                let tool_round_num = tool_round_nums_ref[index];
                                let events = events.clone();
                                scope.spawn(move || {
                                    if cancel.is_cancelled()
                                        || is_quiescing.is_some_and(|check| check())
                                    {
                                        return (
                                            index,
                                            effect,
                                            ToolRun::Cancelled { entered: false },
                                            super::serve::now_unix_ms() as f64,
                                        );
                                    }
                                    let run = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| match guidance {
                                            Some(wait) => wait(),
                                            None => {
                                                let tool_call_id = call.id.clone();
                                                let publish = std::sync::Arc::new(
                                                    move |kind, fields: Value| {
                                                        let (complete, ack) =
                                                            std::sync::mpsc::sync_channel(1);
                                                        events
                                                            .send((
                                                                index,
                                                                kind,
                                                                fields,
                                                                tool_call_id.clone(),
                                                                complete,
                                                            ))
                                                            .ok()
                                                            .map(|()| ack)
                                                    },
                                                );
                                                tools.run_with_live_events_in_llm_round_parsed(
                                                    call,
                                                    parsed_args,
                                                    tool_round_num,
                                                    llm_round_u32,
                                                    &effect.operation_id,
                                                    publish,
                                                    cancel,
                                                )
                                            }
                                        }),
                                    )
                                    .unwrap_or_else(|_| ToolRun::LostAfterEntry {
                                        detail: "tool executor panicked after entry".into(),
                                    });
                                    let t_end = super::serve::now_unix_ms() as f64;
                                    (index, effect, run, t_end)
                                })
                            })
                            .collect();
                    drop(events);
                    let mut progress_acks = Vec::new();
                    for ((index, kind, fields, tool_call_id, ack), flush) in
                        live_event_stream(live_events)
                    {
                        let parent_round_num = tool_round_nums[index];
                        if kind == FILE_WRITE_PREPARED {
                            let accepted = if let Some(effect) =
                                issued.get(&index).filter(|effect| {
                                    !prepared_files.contains_key(&index)
                                        && fields["kind"] == "project_file_write"
                                        && fields["changeId"] == effect.operation_id
                                        && !cancel.is_cancelled()
                                }) {
                                let mut effect = effect.clone();
                                effect.recovery = RecoveryPolicy::Reconcile;
                                effect.reconciliation = Some(fields);
                                let intent = intent_event(
                                    &effective_calls[index],
                                    i64::from(parent_round_num),
                                    &effect,
                                );
                                if self.commit_pending_events().is_ok()
                                    && self
                                        .retry_transient(|store| store.commit_tool_intent(&intent))
                                        .is_ok()
                                {
                                    prepared_files.insert(index, effect);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            let _ = ack.send(accepted);
                            continue;
                        }
                        if kind == "tool_effect" {
                            if let Err(error) = self.commit_pending_events() {
                                self.tool_settlement_error.get_or_insert(error);
                                let _ = ack.send(false);
                                continue;
                            }
                            let mut effect_event = self
                                .ports
                                .redactor
                                .redact_value(self.config.owner_user_id, &fields);
                            if let Some(obj) = effect_event.as_object_mut() {
                                obj.insert("type".into(), json!("tool_effect"));
                                if obj.get("roundNum").is_none_or(Value::is_null) {
                                    obj.insert(
                                        "roundNum".into(),
                                        json!(i64::from(parent_round_num)),
                                    );
                                }
                                if obj.get("llmRound").is_none_or(Value::is_null) {
                                    obj.insert("llmRound".into(), json!(llm_round));
                                }
                                if obj.get("toolCallId").is_none_or(Value::is_null) {
                                    obj.insert("toolCallId".into(), json!(tool_call_id));
                                }
                            }
                            let state = effect_event
                                .get("executionEffect")
                                .and_then(|e| e.get("state"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let ok = match state {
                                "entered" => {
                                    match self.retry_transient(|store| {
                                        store.commit_tool_intent(&effect_event)
                                    }) {
                                        Ok(()) => {
                                            if !self.runtime.omit_trace_history {
                                                self.trace.events.push(effect_event.clone());
                                            }
                                            self.ports.sink.publish(&effect_event);
                                            true
                                        }
                                        Err(_) => false,
                                    }
                                }
                                "returned" | "not_started" | "unknown" => self
                                    .retry_transient(|store| {
                                        store.commit_tool_settlement(&effect_event)
                                    })
                                    .is_ok(),
                                _ => false,
                            };
                            let _ = ack.send(ok);
                            continue;
                        }
                        let mut fields = self
                            .ports
                            .redactor
                            .redact_value(self.config.owner_user_id, &fields);
                        if let Some(obj) = fields.as_object_mut() {
                            if obj.get("roundNum").is_none_or(Value::is_null) {
                                obj.insert("roundNum".into(), json!(i64::from(parent_round_num)));
                            }
                            let is_program_event = matches!(
                                kind,
                                "program_start" | "program_progress" | "program_output"
                            );
                            if is_program_event {
                                obj.remove("toolCallId");
                            } else if obj.get("toolCallId").is_none_or(Value::is_null) {
                                obj.insert("toolCallId".into(), json!(tool_call_id));
                            }
                            if obj.get("llmRound").is_none_or(Value::is_null) {
                                obj.insert("llmRound".into(), json!(llm_round));
                            }
                        }
                        if kind == "tool_complete"
                            && fields.get("isError").and_then(Value::as_bool) == Some(true)
                            && fields.get("status").and_then(Value::as_str) != Some("aborted")
                        {
                            emit_tool_failure(&ToolFailureLog {
                                owner: self.config.owner_user_id,
                                conversation_id: self.runtime.conversation_id.clone(),
                                task_id: self.config.task_id.clone(),
                                attempt_id: self.config.attempt_id.clone(),
                                turn_id: self.config.turn_id.clone(),
                                tool_round: fields
                                    .get("roundNum")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| u32::try_from(n).ok())
                                    .unwrap_or(parent_round_num),
                                llm_round: fields
                                    .get("llmRound")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| u32::try_from(n).ok())
                                    .unwrap_or_else(|| {
                                        u32::try_from(llm_round.max(0)).unwrap_or(0)
                                    }),
                                tool: fields
                                    .get("toolName")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                call_id: fields
                                    .get("toolCallId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| tool_call_id.clone()),
                                parent_call_id: fields
                                    .get("parentToolCallId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                program_call_id: fields
                                    .get("programCallId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                operation_id: None,
                                status: fields
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("error")
                                    .to_owned(),
                                effect_state: fields
                                    .pointer("/executionEffect/state")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                workspace: self
                                    .ports
                                    .tools
                                    .workspace()
                                    .map(|path| path.to_string_lossy().into_owned()),
                                duration_ms: fields
                                    .get("tStart")
                                    .and_then(Value::as_f64)
                                    .zip(fields.get("tEnd").and_then(Value::as_f64))
                                    .map(|(start, end)| (end - start).max(0.0)),
                                error: fields
                                    .get("toolContent")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            });
                        }
                        self.emit(kind, fields);
                        progress_acks.push(ack);
                        if flush {
                            let committed = self.commit_pending_events().is_ok();
                            for reply in progress_acks.drain(..) {
                                let _ = reply.send(committed);
                            }
                        }
                    }
                    handles
                        .into_iter()
                        .zip(0..)
                        .map(|(handle, _)| match handle.join() {
                            Ok(run) => run,
                            Err(panic) => std::panic::resume_unwind(panic),
                        })
                        .collect()
                });
            runs.extend(wave_runs);
        }
        for (index, effect, run, t_end) in runs {
            settled[index] = Some((effect, run));
            t_ends[index] = Some(t_end);
        }
        let mut round_meta_notes: Vec<String> = Vec::new();
        for (index, (call, slot)) in effective_calls.iter().zip(settled).enumerate() {
            let (effect, run) = match planned_tool_slot(slot, index) {
                Ok(planned) => planned,
                Err(error) => {
                    self.tool_settlement_error.get_or_insert(error);
                    break;
                }
            };
            let effect = prepared_files.remove(&index).unwrap_or(effect);
            round_meta_notes.extend(self.settle_tool(
                round,
                tool_round_nums[index],
                call,
                parsed_args_cache[index].as_deref(),
                effect,
                run,
                &queries[index],
                t_starts[index],
                t_ends[index],
                repaired_metas[index].as_ref(),
                rejections[index].take(),
            ));
        }
        if self.tool_settlement_error.is_some() {
            self.ports.tools.discard_pending_tool_images();
            self.ports.tools.discard_polled_background_receipts();
            return;
        }
        if !round_meta_notes.is_empty() {
            self.history.push(std::sync::Arc::new(Message {
                role: Role::User,
                content: round_meta_notes.join("\n\n"),
                is_meta: true,
                ..Message::default()
            }));
        }
        let staged_images = self.ports.tools.drain_pending_tool_images();
        if !staged_images.is_empty() {
            let active_model = self.fallback.model_for_request(false);
            let supports_vision = super::provider_wire::model_supports_vision(active_model, None);
            let mut captions = Vec::with_capacity(staged_images.len());
            let mut images = Vec::with_capacity(staged_images.len());
            for (caption, img) in staged_images {
                captions.push(caption);
                if supports_vision {
                    images.push(img);
                }
            }
            let content = if supports_vision {
                format!("[Visual inspection output]\n{}", captions.join("\n"))
            } else {
                format!(
                    "[Visual inspection output (active model `{active_model}` is text-only; image bytes omitted)]\n{}",
                    captions.join("\n")
                )
            };
            self.history.push(std::sync::Arc::new(Message {
                role: Role::User,
                content,
                images,
                is_meta: true,
                ..Message::default()
            }));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_tool(
        &mut self,
        round: u32,
        tool_round_num: u32,
        call: &ToolCall,
        cached_parsed_args: Option<&Value>,
        effect: ExecutionEffect,
        run: ToolRun,
        query: &str,
        t_start: f64,
        finished_at_ms: Option<f64>,
        repaired_meta: Option<&Value>,
        rejection_override: Option<Value>,
    ) -> Vec<String> {
        let owner = self.config.owner_user_id;
        let llm_round = i64::from(round.saturating_sub(1));
        let is_refused = matches!(run, ToolRun::RefusedBeforeEntry { .. });
        let is_cancelled = matches!(run, ToolRun::Cancelled { .. });
        let creation_receipt = match (&run, effect.reconciliation.as_ref()) {
            (
                ToolRun::Finished {
                    output,
                    is_error: false,
                },
                Some(reference),
            ) if call.name == "write_file" => {
                redact_creation_receipt(self.ports.redactor, owner, reference, output)
            }
            _ => None,
        };
        let run = redact_tool_run(self.ports.redactor, owner, &run);
        let mut effect = settle_effect(&effect, &run);
        let (result, is_error) = match &run {
            ToolRun::Finished { output, is_error } if output.trim().is_empty() => (
                format!("({} completed with no output)", call.name),
                *is_error,
            ),
            ToolRun::Finished { output, is_error } => (output.clone(), *is_error),
            ToolRun::RefusedBeforeEntry { reason } => (reason.clone(), true),
            ToolRun::Cancelled { .. } => {
                let reason = self.cancel.reason().unwrap_or_else(|| {
                    if self.is_quiescing() {
                        super::abort::PLANNED_RESTART.to_owned()
                    } else {
                        String::new()
                    }
                });
                let paused = super::abort::is_pause(&reason)
                    .then(|| super::abort::system_abort_label(&reason));
                let projected = project_failure(
                    &FailureContext {
                        tool_name: &call.name,
                        current_policy: effect.recovery,
                        paused_by: paused.as_deref(),
                        actuals_complete: true,
                        message: None,
                    },
                    Some(&effect),
                    &ToolFailure {
                        kind: super::tool_effect::FailureKind::Cancelled,
                        type_name: "Cancelled",
                        detail: &"tool cancellation",
                    },
                );
                if let Some(settled) = projected.effect {
                    effect = settled;
                }
                (model_error_text(&projected.error), true)
            }
            ToolRun::LostAfterEntry { detail } => {
                let projected =
                    self.project_raised(call, &effect, "LostExecutor", detail, &RaisedClass::Other);
                effect = projected.0;
                (projected.1, true)
            }
            ToolRun::Raised {
                type_name,
                detail,
                class,
            } => {
                let projected = self.project_raised(call, &effect, type_name, detail, class);
                effect = projected.0;
                (projected.1, true)
            }
        };
        let mut result = redact_tool_content(self.ports.redactor, owner, &result);
        let failure_error = (is_error && !is_cancelled).then(|| result.clone());
        let owned_parsed_args;
        let parsed_args = match cached_parsed_args {
            Some(parsed) => parsed,
            None => {
                owned_parsed_args =
                    serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null);
                &owned_parsed_args
            }
        };
        let result_display = tofu_tasks::tool_display::format_tool_result(
            &call.name,
            parsed_args,
            &result,
            is_error,
        );
        let raw_tool_tokens = super::context::estimate_text_tokens(&result) as i64;
        let mut compaction_meta: Option<(i64, i64, i64, i64)> = None;
        if let Some(offloader) = self.runtime.artifact_offloader {
            let max_inline = self
                .active_context_budget
                .as_ref()
                .map_or(DEFAULT_MAX_INLINE_TOOL_CHARS, |c| c.max_inline_tool_chars);
            // A bounded `read_file` result already comes from an on-disk file and
            // enforces `DEFAULT_READ_MAX_BYTES`; allow room for its one-line footer
            // instead of writing a duplicate scratch copy of the file just read.
            let effective_max_inline = if call.name == "read_file" {
                max_inline.saturating_add(512)
            } else {
                max_inline
            };
            if let Some(notice) = maybe_offload_large_tool_result(
                Some(offloader),
                &call.id,
                &call.name,
                &result,
                effective_max_inline,
            ) {
                self.emit(
                    "tool_compacted",
                    json!({
                        "toolCallId": call.id,
                        "roundNum": i64::from(tool_round_num),
                        "toolName": call.name,
                        "compactionLayer": "L1",
                        "compactedFromChars": notice.original_chars as i64,
                        "compactedToChars": notice.compacted_chars as i64,
                        "toolTokens": notice.compacted_tokens as i64,
                        "compactedContent": notice.preview,
                    }),
                );
                self.ports.tools.stage_offloaded_result(
                    tool_round_num,
                    call,
                    &notice.artifact_id,
                    &result,
                    &notice.preview,
                );
                compaction_meta = Some((
                    notice.original_chars as i64,
                    notice.compacted_chars as i64,
                    notice.compacted_tokens as i64,
                    raw_tool_tokens,
                ));
                result = notice.preview;
            }
        }
        let status = if is_refused {
            "rejected"
        } else if is_cancelled {
            "aborted"
        } else if is_error {
            "error"
        } else {
            "done"
        };
        let effective_query = result_display
            .query_override
            .unwrap_or_else(|| query.to_owned());
        let rejection_obj = if is_refused {
            rejection_override
                .and_then(|v| v.as_object().cloned())
                .or_else(|| {
                    Some(build_rejection_map(
                        classify_refusal_kind(&result),
                        &call.name,
                        &call.arguments,
                        &result,
                    ))
                })
        } else {
            None
        };
        let t_end = finished_at_ms
            .unwrap_or_else(|| super::serve::now_unix_ms() as f64)
            .max(t_start);
        if let Some(error) = failure_error {
            emit_tool_failure(&ToolFailureLog {
                owner,
                conversation_id: self.runtime.conversation_id.clone(),
                task_id: self.config.task_id.clone(),
                attempt_id: self.config.attempt_id.clone(),
                turn_id: self.config.turn_id.clone(),
                tool_round: tool_round_num,
                llm_round: u32::try_from(llm_round.max(0)).unwrap_or(0),
                tool: call.name.clone(),
                call_id: call.id.clone(),
                parent_call_id: None,
                program_call_id: None,
                operation_id: Some(effect.operation_id.clone()),
                status: status.to_owned(),
                effect_state: Some(effect.state.as_str().to_owned()),
                workspace: self
                    .ports
                    .tools
                    .workspace()
                    .map(|path| path.to_string_lossy().into_owned()),
                duration_ms: Some((t_end - t_start).max(0.0)),
                error,
            });
        }
        if effect.recovery != RecoveryPolicy::ReadOnly || self.tool_limit.is_some() {
            // Flush buffered events (e.g., an earlier ReadOnly call's `tool_complete`
            // in the same multi-tool round) before committing this call's direct
            // `tool_effect` settlement so the durable task log preserves declaration order.
            self.flush_events();
            let mut settlement = json!({
                "type": "tool_effect",
                "roundNum": i64::from(tool_round_num),
                "llmRound": llm_round,
                "toolName": call.name,
                "toolCallId": call.id,
                "toolArgs": call.arguments,
                "query": effective_query,
                "executionEffect": effect.to_json(),
                "toolContent": result,
                "isError": is_error,
            });
            if let Some(ref receipt) = creation_receipt {
                settlement["creationReceipt"] = json!(receipt);
            }
            // The settled state lands on the tool round; a lost commit leaves
            // the durable `entered` intent, which recovery reads as uncertain.
            // Never silently advance `self.history` past an uncommitted effect.
            if let Err(error) =
                self.retry_transient(|store| store.commit_tool_settlement(&settlement))
            {
                self.trace.control_errors.push(error.clone());
                if self.tool_limit.is_some() {
                    self.bounded_tool_receipt_error.get_or_insert(error.clone());
                }
                self.tool_settlement_error.get_or_insert(error);
                return Vec::new();
            }
        }
        if self.tool_settlement_error.is_some() {
            return Vec::new();
        }
        let evidence_delta = self.ports.tools.take_tool_evidence_delta(&call.id);
        let merged_results = result_display
            .results
            .filter(|rows| !rows.is_empty())
            .or_else(|| {
                evidence_delta
                    .as_ref()
                    .and_then(|delta| delta.results.clone())
                    .filter(|rows| !rows.is_empty())
            });
        let ledger_snapshot = evidence_delta.and_then(|delta| delta.ledger_snapshot);
        let emitted_tool_result = merged_results.is_some()
            || !result_display.extra_fields.is_empty()
            || effective_query != query;
        if emitted_tool_result {
            let mut result_obj = Map::new();
            result_obj.insert("roundNum".into(), json!(i64::from(tool_round_num)));
            result_obj.insert("llmRound".into(), json!(llm_round));
            result_obj.insert("toolCallId".into(), json!(call.id));
            result_obj.insert("toolName".into(), json!(call.name));
            result_obj.insert("toolArgs".into(), json!(call.arguments));
            result_obj.insert("query".into(), json!(effective_query));
            result_obj.insert(
                "results".into(),
                Value::Array(merged_results.unwrap_or_default()),
            );
            result_obj.insert("status".into(), json!(status));
            result_obj.insert("tStart".into(), json!(t_start));
            result_obj.insert("tEnd".into(), json!(t_end));
            for (k, v) in result_display.extra_fields {
                result_obj.entry(k).or_insert(v);
            }
            if let Some(ref ledger) = ledger_snapshot {
                result_obj.insert("evidenceLedger".into(), ledger.clone());
            }
            if let Some(ref rej) = rejection_obj {
                result_obj.insert("rejection".into(), Value::Object(rej.clone()));
                result_obj.insert("_rejected".into(), Value::Object(rej.clone()));
            }
            if let Some(rep) = repaired_meta {
                result_obj.insert("_repaired".into(), rep.clone());
            }
            self.emit("tool_result", Value::Object(result_obj));
        }
        let mut complete_obj = Map::new();
        complete_obj.insert("roundNum".into(), json!(i64::from(tool_round_num)));
        complete_obj.insert("llmRound".into(), json!(llm_round));
        complete_obj.insert("toolCallId".into(), json!(call.id));
        complete_obj.insert("toolName".into(), json!(call.name));
        complete_obj.insert("toolArgs".into(), json!(call.arguments));
        complete_obj.insert("query".into(), json!(effective_query));
        complete_obj.insert("toolContent".into(), json!(result));
        complete_obj.insert("isError".into(), json!(is_error));
        complete_obj.insert("status".into(), json!(status));
        complete_obj.insert("tStart".into(), json!(t_start));
        complete_obj.insert("tEnd".into(), json!(t_end));
        if !emitted_tool_result {
            if let Some(ledger) = ledger_snapshot {
                complete_obj.insert("evidenceLedger".into(), ledger);
            }
        }
        if let Some((from_chars, to_chars, comp_tokens, raw_tokens)) = compaction_meta {
            complete_obj.insert("compactionLayer".into(), json!("L1"));
            complete_obj.insert("compactedFromChars".into(), json!(from_chars));
            complete_obj.insert("compactedToChars".into(), json!(to_chars));
            complete_obj.insert("toolTokens".into(), json!(comp_tokens));
            complete_obj.insert("rawToolTokens".into(), json!(raw_tokens));
        }
        if let Some(ref rej) = rejection_obj {
            complete_obj.insert("rejection".into(), Value::Object(rej.clone()));
            complete_obj.insert("_rejected".into(), Value::Object(rej.clone()));
        }
        self.emit("tool_complete", Value::Object(complete_obj));
        let mut meta_notes: Vec<String> = Vec::new();
        if !self.cancel.is_cancelled() {
            for hook in &self.runtime.hooks {
                if let Some(feedback) = hook.after_tool(round, call, &result, is_error, self.cancel)
                {
                    if self.cancel.is_cancelled() {
                        break;
                    }
                    let trimmed = feedback.trim();
                    if !trimmed.is_empty() {
                        meta_notes.push(trimmed.to_owned());
                    }
                }
                if self.cancel.is_cancelled() {
                    break;
                }
            }
        }
        if self.cancel.is_cancelled() {
            meta_notes.clear();
        }
        let result_is_interrupted = is_error
            && (result.contains("interrupted")
                || result.contains("cancelled")
                || result.contains("paused"));
        let compact = CompactToolMeta {
            round,
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            is_error,
            has_diagnostic_error: !is_error && has_post_edit_diagnostic_error(&call.name, &result),
            effect_state: Some(effect.state),
            result_is_interrupted,
            error_reason: if is_error {
                result.clone()
            } else {
                String::new()
            },
        };
        if !self.tool_call_meta.contains_key(&call.id) {
            self.tool_outcome_order.push(call.id.clone());
        }
        self.tool_call_meta.insert(call.id.clone(), compact);
        if !is_cancelled && !result_is_interrupted {
            self.tool_call_fingerprints
                .push(ToolCallFingerprint::with_result(
                    &call.name,
                    &call.arguments,
                    is_error,
                    &result,
                ));
            let push_hint = |notes: &mut Vec<String>, raw: &str| {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    notes.push(trimmed.to_owned());
                }
            };
            if is_error {
                if let Some(cycle) = detect_failing_cycle(&self.tool_call_fingerprints) {
                    push_hint(
                        &mut meta_notes,
                        &format_failing_cycle_recovery_suffix(&cycle),
                    );
                } else if let Some(stall) = detect_same_error_stall(&self.tool_call_fingerprints) {
                    push_hint(
                        &mut meta_notes,
                        &format_same_error_stall_recovery_suffix(&stall),
                    );
                }
                if is_command_timeout_result(&call.name, is_error, &result) {
                    push_hint(&mut meta_notes, format_command_timeout_recovery_suffix());
                }
            } else if let Some(cycle) = detect_redundant_cycle(&self.tool_call_fingerprints) {
                if cycle.period == 1 && compaction_meta.is_none() && status == "done" {
                    self.note_exact_repeat(round, call, &result);
                }
                push_hint(
                    &mut meta_notes,
                    &format_redundant_cycle_recovery_suffix(&cycle),
                );
            }
        }
        // Keep `Role::Tool` strictly equal to the raw committed `result` so
        // checkpoint recovery never fails `checkpoint_tool_prefix_mismatch`;
        // recovery hints and PostToolUse feedback ride in a trailing `is_meta`
        // user message emitted after the round's tool results close.
        let mut tool_msg = Message::tool_result(&call.id, result.clone());
        let polled_bg = self.ports.tools.take_polled_background_receipts(&call.id);
        if !is_error && !polled_bg.is_empty() {
            tool_msg.bg_receipt_ids = self.bg_ledger.record_polled(polled_bg);
        }
        self.history.push(std::sync::Arc::new(tool_msg));
        self.trace.tools.push(ToolRecord {
            round,
            call: call.clone(),
            effect: Some(effect),
            is_error,
            result,
        });
        meta_notes
    }

    // The cycle detector canonicalizes arguments. A wire reference requires
    // exact arguments and text across separate rounds.
    fn note_exact_repeat(&self, round: u32, call: &ToolCall, result: &str) {
        let Some(prior) = self.trace.tools.last() else {
            return;
        };
        let Some(digest) = self
            .tool_call_fingerprints
            .last()
            .and_then(|f| f.result_sha256)
        else {
            return;
        };
        if !prior.is_error
            && prior.round != round
            && prior.call.id != call.id
            && prior.call.name == call.name
            && prior.call.arguments == call.arguments
            && prior.result == result
        {
            self.ports
                .tools
                .note_repeated_result(&prior.call.id, call, result, digest);
        }
    }

    /// `_handler_error_result` + `tool_exception_result`: the executor's
    /// message, the effect class and the typed envelope the model reads.
    fn project_raised(
        &self,
        call: &ToolCall,
        effect: &ExecutionEffect,
        type_name: &str,
        detail: &str,
        class: &RaisedClass,
    ) -> (ExecutionEffect, String) {
        let arguments = serde_json::from_str::<Value>(&call.arguments)
            .map(|value| dumps_spaced(&value))
            .unwrap_or_else(|_| call.arguments.clone());
        let message = format!(
            "Error: tool \"{}\" execution failed with {type_name}: {detail}. Arguments received: {}",
            call.name,
            py_prefix(&arguments, ARGUMENT_PREVIEW_CHARS)
        );
        let kind = match class {
            RaisedClass::AdmissionRefusal => super::tool_effect::FailureKind::AdmissionRefusal,
            RaisedClass::Storage { code, transient } => super::tool_effect::FailureKind::Storage {
                code: code.clone(),
                transient: *transient,
                retry_after_ms: None,
            },
            RaisedClass::Other => super::tool_effect::FailureKind::Other,
        };
        let context = FailureContext {
            tool_name: &call.name,
            current_policy: effect.recovery,
            paused_by: None,
            actuals_complete: true,
            message: Some(&message),
        };
        let failure = ToolFailure {
            kind,
            type_name,
            detail: &detail,
        };
        let projected = project_failure(&context, Some(effect), &failure);
        let effect = projected.effect.unwrap_or_else(|| effect.clone());
        (effect, model_error_text(&projected.error))
    }

    /// The Turn's tool rounds as the intent-stall classifier reads them.
    fn tool_round_outcomes(&self) -> Vec<ToolRoundOutcome> {
        self.tool_outcome_order
            .iter()
            .filter_map(|call_id| self.tool_call_meta.get(call_id))
            .map(|meta| {
                let status = if meta.is_error { "error" } else { "done" };
                ToolRoundOutcome {
                    tool_name: meta.name.clone(),
                    batch: u64::from(meta.round),
                    round_num: Some(i64::from(meta.round)),
                    status: status.into(),
                    rejected: None,
                    rejection_kind: None,
                    results: vec![ToolResultMeta {
                        not_run: false,
                        badge: if meta.has_diagnostic_error {
                            DIAGNOSTIC_ERROR_BADGE.into()
                        } else {
                            String::new()
                        },
                        result_type: if meta.is_error {
                            "error".into()
                        } else {
                            String::new()
                        },
                        exit_code: None,
                        rejected: false,
                        reason: meta.error_reason.clone(),
                    }],
                }
            })
            .collect()
    }

    fn sync_prior_turn_tool_count_after_compaction(&mut self) {
        if self.prior_turn_tool_count == 0 {
            return;
        }
        if self.prior_turn_tool_call_ids.is_empty() {
            self.prior_turn_tool_count = self
                .prior_turn_tool_count
                .min(self.history.iter().filter(|m| m.role == Role::Tool).count());
            return;
        }
        self.prior_turn_tool_count = self
            .history
            .iter()
            .filter(|m| {
                m.role == Role::Tool
                    && m.tool_call_id
                        .as_deref()
                        .is_some_and(|id| self.prior_turn_tool_call_ids.contains(id))
            })
            .count();
    }

    fn checkpoint(&mut self, abort_reason: Option<&str>) -> bool {
        self.checkpoint_with_guidance(abort_reason, None)
    }

    fn repeatable_cut_call_ids(&self, abort_reason: Option<&str>) -> Vec<String> {
        if !abort_reason.is_some_and(super::abort::is_pause) {
            return Vec::new();
        }
        let spans = super::checkpoint::tool_round_spans(&self.history);
        let Some(&(start, end)) = spans.last() else {
            return Vec::new();
        };
        if end != self.history.len() {
            return Vec::new();
        }
        let prior_tools_before_span = self.history[..start]
            .iter()
            .filter(|m| m.role == Role::Tool)
            .count();
        if prior_tools_before_span < self.prior_turn_tool_count {
            return Vec::new();
        }
        let announced = &self.history[start].tool_calls;
        if announced.is_empty() {
            return Vec::new();
        }
        // Only treat the final batch as cut if at least one call did not finish
        // cleanly (missing tool result, non-Returned effect, or pause/cancel error).
        let answered_ids: std::collections::HashSet<&str> = self.history[start + 1..end]
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        let mut any_cut = false;
        let mut ids = Vec::with_capacity(announced.len());
        for call in announced {
            let meta = self.tool_call_meta.get(&call.id);
            let committed_state = meta.and_then(|m| m.effect_state);
            let call_was_cut = !answered_ids.contains(call.id.as_str())
                || matches!(
                    committed_state,
                    Some(
                        super::tool_effect::EffectState::Entered
                            | super::tool_effect::EffectState::Unknown
                            | super::tool_effect::EffectState::NotStarted
                    )
                )
                || meta.is_some_and(|m| m.result_is_interrupted);
            if call_was_cut {
                any_cut = true;
            }
            let declared = self.ports.tools.recovery_policy(&call.name);
            let run_cmd_repeatable = if call.name == "run_command" {
                serde_json::from_str::<Value>(&call.arguments)
                    .ok()
                    .and_then(|v| v.get("command").and_then(Value::as_str).map(str::to_owned))
                    .is_some_and(|cmd| {
                        matches!(
                            super::tool_effect::run_command_effect_class(&cmd),
                            super::tool_effect::CutEffectClass::ReadOnly
                                | super::tool_effect::CutEffectClass::Idempotent
                        )
                    })
            } else {
                false
            };
            if !super::tool_effect::repeatable_cut_call(
                &call.name,
                committed_state,
                declared,
                run_cmd_repeatable,
            ) {
                return Vec::new();
            }
            ids.push(call.id.clone());
        }
        if any_cut {
            ids
        } else {
            Vec::new()
        }
    }

    fn checkpoint_with_guidance(
        &mut self,
        abort_reason: Option<&str>,
        pending_guidance: Option<tofu_contracts::pending_guidance::PendingGuidanceWitness>,
    ) -> bool {
        let Ok(deferred_publish) = self.commit_pending_events_inner(true) else {
            return false;
        };
        let (committed_content, committed_thinking) = self
            .ports
            .store
            .committed_presentation()
            .unwrap_or_else(|| {
                (
                    self.committed_content.clone(),
                    self.committed_thinking.clone(),
                )
            });
        let repeatable_cut = self.repeatable_cut_call_ids(abort_reason);
        let input = CheckpointInput {
            turn_id: &self.config.turn_id,
            attempt_id: &self.config.attempt_id,
            messages: &self.history,
            includes_current_run: true,
            unverified_inbox_delivery: !self.ledger.pending().is_empty(),
            repeatable_cut_call_ids: &repeatable_cut,
            prior_turn_tool_count: self.prior_turn_tool_count,
            content: &committed_content,
            thinking: &committed_thinking,
        };
        let mut saved = false;
        if let Ok(mut checkpoint) =
            build_checkpoint_cached(&input, abort_reason, &mut self.checkpoint_cache)
        {
            let held_rounds = checkpoint["resumeWitness"]["toolRoundCount"]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok());
            // Never overwrite an already-committed clean empty-prose tool-round
            // checkpoint with a prose-bearing `executionDigest` at the exact
            // same tool-round frontier: when a Turn streams partial prose on
            // round N+1 and is then interrupted or fails, `checkpoint_resume`
            // rewinds that partial prose into `rolledBack` and requires the
            // checkpoint's `executionDigest` to witness the empty-prose tool
            // boundary `("", "")`.
            if pending_guidance.is_none()
                && !committed_content.is_empty()
                && held_rounds.is_some()
                && held_rounds == self.last_clean_checkpoint_tool_rounds
            {
                saved = true;
            } else {
                let mut valid_guidance = true;
                if let Some(ref witness) = pending_guidance {
                    if checkpoint["resumeWitness"]["toolRoundCount"] != 0 {
                        valid_guidance = false;
                    } else {
                        checkpoint["resumeWitness"]
                            [tofu_contracts::pending_guidance::PENDING_GUIDANCE_KEY] =
                            json!(witness);
                        if serde_json::to_vec(&checkpoint).map_or(true, |bytes| {
                            bytes.len() > super::checkpoint::MAX_CHECKPOINT_VIEW_BYTES
                        }) {
                            valid_guidance = false;
                        }
                    }
                }
                if valid_guidance {
                    // A checkpoint is recovery evidence, not the Turn's result: a
                    // failed save keeps the previous one and the round continues.
                    saved = self
                        .retry_transient(|store| store.save_checkpoint(&checkpoint))
                        .is_ok();
                    if saved
                        && pending_guidance.is_none()
                        && committed_content.is_empty()
                        && committed_thinking.is_empty()
                    {
                        self.last_clean_checkpoint_tool_rounds = held_rounds;
                    }
                }
            }
        }
        // Publish deferred `round_end` (and any trailing events) strictly after
        // `save_checkpoint` finishes so observers watching `round_end` always
        // see the durable checkpoint frontier, while the durable task log still
        // has `round_end` committed before `save_checkpoint`.
        for event in &deferred_publish {
            self.ports.sink.publish(event);
        }
        saved
    }

    fn merge_delta_sync(&mut self, sync: DeltaSync) {
        if sync.dropped_uncommitted {
            self.stream_deltas_discarded = true;
        }
        if !sync.committed_content.is_empty() {
            self.committed_content.push_str(&sync.committed_content);
        }
        if !sync.committed_thinking.is_empty() {
            self.committed_thinking.push_str(&sync.committed_thinking);
        }
    }

    fn is_quiescing(&self) -> bool {
        self.runtime.is_quiescing.is_some_and(|check| check())
    }

    /// Yield cooperatively at a protocol-valid boundary during planned-restart
    /// quiesce: flush events, persist the checkpoint, mark the resumable
    /// boundary when saved, stamp `PLANNED_RESTART` on `self.cancel` (keeping
    /// any earlier cancel reason if one raced us), and settle `interrupted`.
    fn has_preserved_clean_checkpoint(&self, abort_reason: Option<&str>) -> bool {
        let Some(clean_rounds) = self.last_clean_checkpoint_tool_rounds else {
            return false;
        };
        if clean_rounds == 0
            || self.skip_next_checkpoint
            || self.tool_settlement_error.is_some()
            || !self.ledger.pending().is_empty()
            || !self.repeatable_cut_call_ids(abort_reason).is_empty()
        {
            return false;
        }
        let Some((view, _)) = super::checkpoint::rewind_slice(&self.history) else {
            return false;
        };
        if view.len() != self.history.len() {
            return false;
        }
        let total_tool_messages = view.iter().filter(|m| m.role == Role::Tool).count();
        total_tool_messages.checked_sub(self.prior_turn_tool_count) == Some(clean_rounds)
    }

    fn yield_for_quiesce(
        &mut self,
        round: u32,
        round_already_closed: bool,
        already_checkpointed: bool,
    ) {
        if self.cancel.is_cancelled() {
            return self.settle_stopped_inner("", already_checkpointed, Some(already_checkpointed));
        }
        let checkpointed = if already_checkpointed {
            match self.commit_pending_events() {
                Ok(()) => true,
                Err(error) => {
                    self.trace.control_errors.push(error);
                    false
                }
            }
        } else {
            if !round_already_closed {
                self.emit("round_end", json!({"roundNum": round, "reason": "aborted"}));
            }
            if !self.stream_deltas_discarded {
                self.checkpoint(Some(super::abort::PLANNED_RESTART))
            } else {
                let events_committed = match self.commit_pending_events() {
                    Ok(()) => true,
                    Err(error) => {
                        self.trace.control_errors.push(error);
                        false
                    }
                };
                events_committed
                    && self.has_preserved_clean_checkpoint(Some(super::abort::PLANNED_RESTART))
            }
        };
        if checkpointed {
            if let Some(mark) = self.runtime.on_resumable_boundary {
                mark();
            }
        }
        self.cancel.cancel(super::abort::PLANNED_RESTART);
        self.settle_stopped_inner("", true, Some(checkpointed));
    }

    fn emit(&mut self, event_type: &str, fields: Value) {
        let event = match self.emitter.emit(event_type, fields) {
            Ok(event) => event,
            Err(refused) => {
                report_skipped_event(event_type, &refused);
                return;
            }
        };
        if !self.runtime.omit_trace_history {
            self.trace.events.push(event.clone());
        }
        self.pending_events.push(event);
    }

    /// Commit pending events, then publish them in commit order. A batch the
    /// authority refuses (non-transient) is not published and does not stop
    /// the Turn: the terminal carries the verdict and commits on its own, as
    /// Python's `record_task_event` failures do.
    fn flush_events(&mut self) {
        let _ignored = self.commit_pending_events();
    }

    fn commit_pending_events(&mut self) -> Result<(), StoreError> {
        self.commit_pending_events_inner(false).map(|_| ())
    }

    fn commit_pending_events_inner(
        &mut self,
        defer_round_end_publish: bool,
    ) -> Result<Vec<Value>, StoreError> {
        if self.pending_events.is_empty() {
            return Ok(Vec::new());
        }
        let events = std::mem::take(&mut self.pending_events);
        let result = if events.iter().any(|event| event["type"] == "tool_complete") {
            self.retry_transient(|store| store.record_event_sequences(&events))
        } else {
            self.retry_transient(|store| store.record_events(&events))
                .map(|_| None)
        };
        let sequences = match result {
            Ok(sequences) => sequences,
            Err(error) => {
                if events.iter().any(|event| {
                    matches!(
                        event["type"].as_str(),
                        Some("delta" | "delta_reset" | "retry_reset")
                    )
                }) {
                    self.stream_deltas_discarded = true;
                }
                // Restore the uncommitted batch ahead of any events emitted
                // after it so no durable-order event is silently dropped.
                let mut retained = events;
                retained.append(&mut self.pending_events);
                self.pending_events = retained;
                return Err(error);
            }
        };
        let mut deferred = Vec::new();
        let mut deferring = false;
        for (index, event) in events.into_iter().enumerate() {
            match event["type"].as_str() {
                Some("delta") => {
                    if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                        self.committed_content.push_str(chunk);
                    }
                    if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                        self.committed_thinking.push_str(chunk);
                    }
                }
                Some("delta_reset" | "retry_reset") => {
                    self.committed_content.clear();
                    self.committed_thinking.clear();
                    self.stream_deltas_discarded = false;
                }
                Some("tool_complete") => {
                    let sequence = sequences.as_ref().and_then(|rows| rows.get(index)).copied();
                    self.ports
                        .tools
                        .committed_result(&event, sequence, self.cancel);
                }
                Some("round_end") if defer_round_end_publish => {
                    deferring = true;
                }
                _ => {}
            }
            if deferring {
                deferred.push(event);
            } else {
                self.ports.sink.publish(&event);
            }
        }
        Ok(deferred)
    }

    fn retry_transient_with<T>(
        store: &dyn DurableStore,
        cancel: &CancelToken,
        mut call: impl FnMut(&dyn DurableStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        loop {
            match call(store) {
                Err(error) if error.transient && !cancel.is_cancelled() => continue,
                other => return other,
            }
        }
    }

    /// Replay-safe storage calls wait out transient errors while the
    /// authority is alive (`docs/STORAGE.md` "Client retry contract"); the
    /// storage client owns the waiting, the loop only re-issues.
    fn retry_transient<T>(
        &self,
        call: impl FnMut(&dyn DurableStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        Self::retry_transient_with(self.ports.store, self.cancel, call)
    }

    /// `requeue_steers` is replay-safe: its storage command identity is
    /// deterministic (`steer-requeue-enqueue:<digest>`). Terminal salvage runs
    /// after a Stop/cancel, so the `retry_transient` cancel gate would
    /// abandon the first transient error and record the steer only in
    /// `pending_steer_requeues`, which has no consumer. Wait out transient
    /// failures regardless of cancellation; the storage client owns the wait.
    fn retry_requeue_transient(&self, records: &[Value]) -> Result<(), StoreError> {
        loop {
            match self.ports.store.requeue_steers(records) {
                Err(error) if error.transient => continue,
                other => return other,
            }
        }
    }

    fn projection(&self, status: &str) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("turnId".into(), json!(self.config.turn_id));
        map.insert("attemptId".into(), json!(self.config.attempt_id));
        map.insert("status".into(), json!(status));
        map.insert("content".into(), json!(self.trace.content));
        if let Some(ref reason) = self.trace.end_turn_reason {
            map.insert("endTurnReason".into(), json!(reason));
        }
        if self.trace.silent {
            map.insert("silent".into(), json!(true));
        }
        Value::Object(map)
    }

    fn settle_done(&mut self, round: u32, finish_reason: &str) {
        self.emit(
            "round_end",
            json!({"roundNum": round, "reason": "complete"}),
        );
        self.trace.finish_reason = Some(finish_reason.to_string());
        let fields =
            json!({"finishReason": finish_reason, "model": self.fallback.model_for_request(false)});
        let done = match parse_done_event_fields(fields) {
            Ok(done) => done,
            Err(error) => {
                self.trace.control_errors.push(error.clone());
                self.tool_settlement_error.get_or_insert(error);
                match parse_done_event_fields(json!({"finishReason": finish_reason})) {
                    Ok(done) => done,
                    Err(fallback_error) => {
                        self.trace.control_errors.push(fallback_error);
                        return;
                    }
                }
            }
        };
        let projection = self.projection("done");
        self.commit_terminal(TerminalCandidate::done(done, projection));
    }

    /// A failed Turn settles `done` with its error envelope, as
    /// `_finalize` does; there is no separate terminal `error` event.
    fn settle_failed(&mut self, round: u32, finish_reason: &str, kind: &str, detail: &str) {
        self.emit("round_end", json!({"roundNum": round, "reason": "error"}));
        if kind == "internal" {
            // `handle_task_fatal` closes the round again from the post-loop tail.
            self.emit("round_end", json!({"roundNum": round, "reason": "error"}));
        }
        let checkpoint_saved = if !std::mem::take(&mut self.skip_next_checkpoint) {
            self.checkpoint(None)
        } else {
            false
        };
        let redacted_detail =
            redact_tool_content(self.ports.redactor, self.config.owner_user_id, detail);
        self.trace.error_kind = Some(kind.to_string());
        self.trace.error_detail =
            (!redacted_detail.trim().is_empty()).then(|| redacted_detail.clone());
        self.trace.finish_reason = Some(finish_reason.to_string());
        let mut envelope = Map::new();
        envelope.insert("kind".into(), Value::from(kind));
        envelope.insert("detail".into(), Value::from(redacted_detail));
        let fields =
            json!({"finishReason": finish_reason, "error": Value::Object(envelope.clone())});
        let done = match parse_done_event_fields(fields) {
            Ok(done) => done,
            Err(error) => {
                self.trace.control_errors.push(error.clone());
                self.tool_settlement_error.get_or_insert(error);
                match parse_done_event_fields(
                    json!({"finishReason": finish_reason, "error": Value::Object(envelope)}),
                ) {
                    Ok(done) => done,
                    Err(fallback_error) => {
                        self.trace.control_errors.push(fallback_error);
                        return;
                    }
                }
            }
        };
        let mut projection = self.projection("error");
        projection["checkpointCommitted"] = Value::Bool(checkpoint_saved);
        if self.deadline_usage_unconfirmed {
            projection["usageComplete"] = Value::Bool(false);
        }
        self.commit_terminal(TerminalCandidate::done(done, projection));
    }

    fn settle_storage_failure(&mut self, error: &StoreError) {
        let round = self.last_request_round;
        self.settle_failed(round, "error", &error.code, &error.message);
    }

    fn settle_stopped(&mut self, pre_abort_finish: &str) {
        self.settle_stopped_inner(pre_abort_finish, false, None);
    }

    fn settle_stopped_inner(
        &mut self,
        pre_abort_finish: &str,
        already_closed_and_checkpointed: bool,
        quiesce_checkpointed: Option<bool>,
    ) {
        let reason = self.cancel.reason().unwrap_or_default();
        let round = self.last_request_round;
        if reason == super::serve::attended_deadline::EXCEEDED {
            return self.settle_failed(round, "error", "budget_exceeded", &reason);
        }
        let plan = settle_plan(Some(&reason), false);
        let checkpoint_saved = if !already_closed_and_checkpointed {
            self.emit("round_end", json!({"roundNum": round, "reason": "aborted"}));
            if plan.save_checkpoint_first && !self.stream_deltas_discarded {
                self.checkpoint(Some(&reason))
            } else {
                let events_committed = match self.commit_pending_events() {
                    Ok(()) => true,
                    Err(error) => {
                        self.trace.control_errors.push(error);
                        false
                    }
                };
                plan.save_checkpoint_first
                    && events_committed
                    && self.has_preserved_clean_checkpoint(Some(&reason))
            }
        } else {
            quiesce_checkpointed.unwrap_or(true)
        };
        let model = self.fallback.model_for_request(false).to_string();
        let done = stop_done_event(&reason, "user", pre_abort_finish, &model);
        self.trace.finish_reason = done.finish_reason.clone();
        let status = if plan.paused {
            "interrupted"
        } else {
            "aborted"
        };
        let mut projection = self.projection(status);
        projection["checkpointCommitted"] = Value::Bool(checkpoint_saved);
        if self.interrupted_usage_unconfirmed {
            projection["usageComplete"] = Value::Bool(false);
        }
        self.commit_terminal(TerminalCandidate::done(done, projection));
    }

    fn salvage_steers(&mut self) {
        let late = match self.retry_transient(|store| store.take_steers()) {
            Ok(records) => take_steers(&records, Vec::new(), &self.ledger),
            Err(error) => {
                self.trace.control_errors.push(error);
                Vec::new()
            }
        };
        let mut pending = self.ledger.salvage();
        pending.extend(late);
        let records: Vec<_> = pending
            .iter()
            .map(|item| delivery_record(item, 0, "pending"))
            .collect();
        if !records.is_empty() {
            if let Err(error) = self.retry_requeue_transient(&records) {
                self.trace.control_errors.push(error);
                self.trace.pending_steer_requeues.extend(records);
            }
        }
    }

    fn commit_terminal(&mut self, candidate: TerminalCandidate) {
        let kind = candidate.kind;
        let terminal_event = candidate.event.clone();
        let retained_candidate = candidate.clone();
        if self.settlement.propose(candidate).is_err() {
            return;
        }
        self.salvage_steers();
        self.flush_events();
        loop {
            match self.settlement.commit(self.ports.store, self.ports.sink) {
                Ok(settled) => {
                    self.trace.kind = settled;
                    self.trace.terminal_committed = true;
                    if !self.runtime.omit_trace_history {
                        self.trace.events.push(terminal_event);
                    }
                    return;
                }
                Err(super::settlement::CommitError::Store(error))
                    if error.transient && !self.cancel.is_cancelled() && !self.is_quiescing() =>
                {
                    continue;
                }
                Err(error) => {
                    self.trace.kind = kind;
                    self.trace.pending_terminal = Some(retained_candidate);
                    if let super::settlement::CommitError::Store(error) = error {
                        self.trace.settlement_error = Some(error);
                    }
                    return;
                }
            }
        }
    }
}

/// Retry only the retained terminal event/projection, without executing the
/// model, tools, checkpoint or terminal observers again.
/// Reconstruct owned non-system `Message`s from a compiled ledger view so the
/// resident host can initialize `Session`'s bounded active history window
/// directly from `turn.ledger.compile_view` without O(N) `turn.context.read`
/// pagination across thousands of archived turns.
pub(crate) fn non_system_messages_from_compiled_view(messages: &[Value]) -> Vec<Message> {
    messages_from_compiled_view(messages, &[])
        .into_iter()
        .filter(|m| m.role != Role::System)
        .map(|arc| match std::sync::Arc::try_unwrap(arc) {
            Ok(msg) => msg,
            Err(shared) => (*shared).clone(),
        })
        .collect()
}

fn messages_from_compiled_view(
    messages: &[Value],
    verified_history: &[std::sync::Arc<Message>],
) -> Vec<std::sync::Arc<Message>> {
    let mut verified_images: HashMap<(String, String), MessageImage> = HashMap::new();
    let mut verified_videos: HashMap<(String, String), MessageVideo> = HashMap::new();
    let mut pending_steers: Vec<(&str, &Vec<String>)> = Vec::new();
    let mut pending_user_bg: Vec<(&str, &Vec<String>)> = Vec::new();
    let mut pending_tool_bg: HashMap<&str, &Vec<String>> = HashMap::new();
    for existing in verified_history {
        for image in &existing.images {
            let reference = image.reference();
            verified_images
                .entry((
                    reference.attachment_id().to_owned(),
                    reference.digest().to_owned(),
                ))
                .or_insert_with(|| image.clone());
        }
        for video in &existing.videos {
            let reference = video.reference();
            verified_videos
                .entry((
                    reference.attachment_id().to_owned(),
                    reference.digest().to_owned(),
                ))
                .or_insert_with(|| video.clone());
        }
        if existing.role == Role::User && !existing.steer_blocks.is_empty() {
            pending_steers.push((existing.content.as_str(), &existing.steer_blocks));
        }
        if existing.role == Role::User && !existing.bg_receipt_ids.is_empty() {
            pending_user_bg.push((existing.content.as_str(), &existing.bg_receipt_ids));
        }
        if existing.role == Role::Tool && !existing.bg_receipt_ids.is_empty() {
            if let Some(call_id) = existing.tool_call_id.as_deref() {
                pending_tool_bg.insert(call_id, &existing.bg_receipt_ids);
            }
        }
    }
    let system_messages: Vec<&std::sync::Arc<Message>> = verified_history
        .iter()
        .filter(|m| m.role == Role::System)
        .collect();
    let local_single_system = (system_messages.len() == 1).then(|| system_messages[0]);
    let local_joined_system = (system_messages.len() > 1).then(|| {
        system_messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    let has_system_message = !system_messages.is_empty();
    let mut saw_system = false;
    let mut out = Vec::with_capacity(messages.len() + usize::from(has_system_message));
    for message in messages {
        let kind = message.get("kind").and_then(Value::as_str).unwrap_or("");
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let breakpoint = message
            .get("cache_breakpoint")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match kind {
            "system" => {
                saw_system = true;
                if content.is_empty() {
                    if let Some(sys) = local_single_system {
                        if sys.cache_breakpoint == breakpoint {
                            out.push(std::sync::Arc::clone(sys));
                        } else {
                            let mut parsed = (**sys).clone();
                            parsed.cache_breakpoint = breakpoint;
                            out.push(std::sync::Arc::new(parsed));
                        }
                    } else if let Some(ref joined) = local_joined_system {
                        let mut parsed = Message::text(Role::System, joined.clone());
                        parsed.cache_breakpoint = breakpoint;
                        out.push(std::sync::Arc::new(parsed));
                    }
                } else if let Some(sys) = local_single_system
                    .filter(|s| s.content == content && s.cache_breakpoint == breakpoint)
                {
                    out.push(std::sync::Arc::clone(sys));
                } else {
                    let mut parsed = Message::text(Role::System, content);
                    parsed.cache_breakpoint = breakpoint;
                    out.push(std::sync::Arc::new(parsed));
                }
            }
            "user" => {
                let mut parsed = Message::text(Role::User, content);
                parsed.is_meta = message
                    .get("is_meta")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                parsed.cache_breakpoint = breakpoint;
                if !parsed.is_meta {
                    if let Some((_, blocks)) = pending_steers.iter().rev().find(|(text, _)| {
                        parsed.content == *text
                            || parsed.content.strip_prefix(*text).is_some_and(|rest| {
                                rest.starts_with("\n\n<recalled_archive_evidence")
                            })
                    }) {
                        parsed.steer_blocks = (*blocks).clone();
                    }
                    if let Some((_, ids)) = pending_user_bg.iter().rev().find(|(text, _)| {
                        parsed.content == *text
                            || parsed.content.strip_prefix(*text).is_some_and(|rest| {
                                rest.starts_with("\n\n<recalled_archive_evidence")
                            })
                    }) {
                        parsed.bg_receipt_ids = (*ids).clone();
                    }
                }
                if let Some(items) = message.get("images").and_then(Value::as_array) {
                    for item in items {
                        if let Some(reference) =
                            tofu_contracts::image_attachments::ImageReference::from_projection(item)
                        {
                            let key = (
                                reference.attachment_id().to_owned(),
                                reference.digest().to_owned(),
                            );
                            let resolved = verified_images
                                .get(&key)
                                .cloned()
                                .unwrap_or(MessageImage::Reference(reference));
                            parsed.images.push(resolved);
                        }
                    }
                }
                if let Some(items) = message.get("videos").and_then(Value::as_array) {
                    for item in items {
                        if let Some(reference) =
                            tofu_contracts::video_attachments::VideoReference::from_projection(item)
                        {
                            let key = (
                                reference.attachment_id().to_owned(),
                                reference.digest().to_owned(),
                            );
                            let resolved = verified_videos
                                .get(&key)
                                .cloned()
                                .unwrap_or(MessageVideo::Reference(reference));
                            parsed.videos.push(resolved);
                        }
                    }
                }
                out.push(std::sync::Arc::new(parsed));
            }
            "assistant" => {
                let tool_calls = message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|call| ToolCall {
                                id: call
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                name: call
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                arguments: call
                                    .get("arguments_json")
                                    .and_then(Value::as_str)
                                    .unwrap_or("{}")
                                    .to_owned(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let reasoning_blocks = message
                    .get("reasoning_blocks")
                    .and_then(Value::as_array)
                    .map(|blocks| {
                        blocks
                            .iter()
                            .map(|block| ReasoningBlock {
                                text: block.get("text").and_then(Value::as_str).map(str::to_owned),
                                signature: block
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                redacted_data: block
                                    .get("redacted_data")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                provider_hint: block
                                    .get("provider_hint")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(std::sync::Arc::new(Message {
                    role: Role::Assistant,
                    content,
                    images: Vec::new(),
                    videos: Vec::new(),
                    tool_calls,
                    tool_call_id: None,
                    retained_user_history: Vec::new(),
                    reasoning_blocks,
                    cache_breakpoint: breakpoint,
                    is_meta: false,
                    steer_blocks: Vec::new(),
                    ..Message::default()
                }));
            }
            "tool_result" => {
                let call_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut parsed = Message::tool_result(call_id, content);
                parsed.cache_breakpoint = breakpoint;
                if let Some(ids) = pending_tool_bg.get(call_id) {
                    parsed.bg_receipt_ids = (*ids).clone();
                }
                out.push(std::sync::Arc::new(parsed));
            }
            _ => {}
        }
    }
    if !saw_system && has_system_message {
        let sys_arc = if let Some(sys) = local_single_system {
            if sys.cache_breakpoint {
                std::sync::Arc::clone(sys)
            } else {
                let mut parsed = (**sys).clone();
                parsed.cache_breakpoint = true;
                std::sync::Arc::new(parsed)
            }
        } else {
            let mut parsed = Message::text(Role::System, local_joined_system.unwrap_or_default());
            parsed.cache_breakpoint = true;
            std::sync::Arc::new(parsed)
        };
        out.insert(0, sys_arc);
    }
    out
}

pub fn retry_terminal(
    outcome: &mut SessionOutcome,
    store: &dyn DurableStore,
    sink: &dyn EventSink,
) -> Result<(), super::settlement::CommitError> {
    if outcome.terminal_committed {
        return Err(super::settlement::CommitError::AlreadySettled(outcome.kind));
    }
    let candidate = outcome
        .pending_terminal
        .as_ref()
        .ok_or(super::settlement::CommitError::NoTerminal)?
        .clone();
    let mut settlement = TurnSettlement::new();
    settlement
        .propose(candidate.clone())
        .expect("fresh settlement");
    match settlement.commit(store, sink) {
        Ok(kind) => {
            outcome.kind = kind;
            outcome.terminal_committed = true;
            outcome.settlement_error = None;
            outcome.pending_terminal = None;
            outcome.events.push(candidate.event);
            Ok(())
        }
        Err(error) => {
            if let super::settlement::CommitError::Store(store_error) = &error {
                outcome.settlement_error = Some(store_error.clone());
            }
            Err(error)
        }
    }
}

/// `(finishReason, error kind, detail)` of a settled provider failure.
fn providers_for_model_from_runtime(
    runtime: &RuntimeOptions<'_>,
    model: &str,
) -> (Vec<String>, bool) {
    if let Some(probe) = runtime.healthy_providers_for_model {
        let healthy = probe(model);
        let available = !healthy.is_empty();
        return (healthy, available);
    }
    if let Some(configured) = runtime.model_providers.get(model) {
        return (configured.clone(), !configured.is_empty());
    }
    (Vec::new(), true)
}

fn model_supports_reasoning(runtime: &RuntimeOptions<'_>, model: &str) -> bool {
    if let Some(&supported) = runtime.model_reasoning_supported.get(model) {
        return supported;
    }
    runtime
        .model_capabilities
        .get(model)
        .is_some_and(|caps| caps.iter().any(|c| c == "thinking"))
}

/// Deterministic, zero-hyperparameter failover selector over `remaining`
/// fallback candidates. Enforces hard capability gates (`vision`, `video`,
/// chat/tools, healthy providers), then ranks eligible candidates
/// lexicographically by:
/// 1. Fits the current prompt's estimated token footprint (or largest window
///    when every healthy fallback is smaller than the current prompt).
/// 2. Has at least one healthy provider outside `deprioritized_providers`.
/// 3. Preserves reasoning support when `runtime.request_wants_reasoning`.
/// 4. Original compiled quality/tier/diversification order (`idx`).
#[allow(clippy::too_many_arguments)]
fn select_best_fallback_candidate(
    runtime: &RuntimeOptions<'_>,
    remaining: &[String],
    current: &str,
    needs_vision: bool,
    needs_video: bool,
    requires_tools: bool,
    estimated_request_tokens: u64,
    deprioritized_providers: &HashSet<String>,
) -> Option<usize> {
    let mut best: Option<((bool, bool, std::cmp::Reverse<u64>, bool, usize), usize)> = None;
    for (idx, candidate) in remaining.iter().enumerate() {
        if candidate.is_empty() || candidate.as_str() == current {
            continue;
        }
        if !model_supports_request_capabilities(
            runtime,
            candidate,
            needs_vision,
            needs_video,
            requires_tools,
        ) {
            continue;
        }
        let (providers, available) = providers_for_model_from_runtime(runtime, candidate);
        if !available {
            continue;
        }
        let cand_win = runtime
            .model_context_windows
            .get(candidate)
            .copied()
            .filter(|&w| w > 0);
        let fits_context =
            estimated_request_tokens == 0 || cand_win.is_none_or(|w| w >= estimated_request_tokens);
        let all_deprioritized = !providers.is_empty()
            && providers
                .iter()
                .all(|p| deprioritized_providers.contains(p));
        let overflow_window_rank = if fits_context {
            std::cmp::Reverse(0u64)
        } else {
            std::cmp::Reverse(cand_win.unwrap_or(0))
        };
        let missing_reasoning =
            runtime.request_wants_reasoning && !model_supports_reasoning(runtime, candidate);
        let key = (
            !fits_context,
            all_deprioritized,
            overflow_window_rank,
            missing_reasoning,
            idx,
        );
        if best.is_none_or(|(prev_key, _)| key < prev_key) {
            best = Some((key, idx));
        }
    }
    best.map(|(_, idx)| idx)
}

fn model_supports_request_capabilities(
    runtime: &RuntimeOptions<'_>,
    model: &str,
    needs_vision: bool,
    needs_video: bool,
    requires_tools: bool,
) -> bool {
    const CHAT_EXCLUDED_CAPS: &[&str] = &[
        "audio_gen",
        "embedding",
        "image_gen",
        "reranking",
        "transcription",
        "tts",
        "video_gen",
    ];
    if let Some(caps) = runtime
        .model_capabilities
        .get(model)
        .filter(|c| !c.is_empty())
    {
        if needs_vision
            && !caps
                .iter()
                .any(|c| matches!(c.as_str(), "vision" | "image" | "images" | "multimodal"))
        {
            return false;
        }
        if needs_video && !caps.iter().any(|c| c == "video") {
            return false;
        }
        if requires_tools
            && caps
                .iter()
                .any(|c| CHAT_EXCLUDED_CAPS.contains(&c.as_str()))
        {
            return false;
        }
        return true;
    }
    if needs_vision && !super::provider_wire::model_supports_vision(model, None) {
        return false;
    }
    if needs_video && !model.to_ascii_lowercase().contains("gemini") {
        return false;
    }
    true
}

fn extract_failed_sources_from_detail(detail: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(detail.trim())
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("sources"))
                .or_else(|| v.get("sources"))
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
}

fn extract_retry_after_secs(detail: &str, now_ms: u64) -> Option<f64> {
    if let Ok(parsed) = serde_json::from_str::<Value>(detail.trim()) {
        for obj in [
            parsed.get("error").and_then(Value::as_object),
            parsed.as_object(),
        ]
        .into_iter()
        .flatten()
        {
            for key in ["retry_after_seconds", "resets_in_seconds", "retry_after"] {
                if let Some(secs) = obj
                    .get(key)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                {
                    return Some(secs);
                }
            }
        }
    }
    super::provider_wire::parse_rate_limit_reset_from_body(detail, now_ms)
        .filter(|&reset_ms| reset_ms > now_ms)
        .map(|reset_ms| (reset_ms.saturating_sub(now_ms) as f64) / 1000.0)
}

fn annotate_fallback_reason(
    event: &mut tofu_contracts::generated_events_v1::ModelFallbackEvent,
    from_provider: Option<&str>,
    to_provider: Option<&str>,
) {
    let from = from_provider.unwrap_or("unknown");
    let to = to_provider.unwrap_or("unknown");
    let tag = format!("[{from} -> {to}]");
    let prefix = format!("{}: ", event.fallback_kind);
    let updated = if let Some(rest) = event.fallback_reason.strip_prefix(&prefix) {
        format!("{prefix}{tag} {rest}")
    } else if event.fallback_reason == event.fallback_kind {
        format!("{}: {tag}", event.fallback_kind)
    } else {
        format!("{tag} {}", event.fallback_reason)
    };
    event.fallback_reason = updated.chars().take(FALLBACK_REASON_CHAR_LIMIT).collect();
}

fn format_exhausted_sources_detail(
    failed_sources: &[Value],
    raw_detail: &str,
    kind: &str,
) -> String {
    let earliest_resets_at = failed_sources
        .iter()
        .filter_map(|s| s.get("resets_at").and_then(Value::as_u64))
        .min();
    let earliest_retry_secs = failed_sources
        .iter()
        .filter_map(|s| s.get("retry_after_seconds").and_then(Value::as_u64))
        .min();
    let mut labels = Vec::new();
    for src in failed_sources {
        let model = src.get("model").and_then(Value::as_str).unwrap_or("");
        let provider = src.get("provider_id").and_then(Value::as_str).unwrap_or("");
        let status = src.get("status").and_then(Value::as_u64).unwrap_or(429);
        let label = match (model.is_empty(), provider.is_empty()) {
            (false, false) => format!("{model}@{provider} ({status})"),
            (false, true) => format!("{model} ({status})"),
            (true, false) => format!("{provider} ({status})"),
            (true, true) => format!("unknown ({status})"),
        };
        if !labels.iter().any(|existing| existing == &label) {
            labels.push(label);
        }
    }
    let reset_note = match (earliest_retry_secs, earliest_resets_at) {
        (Some(secs), Some(ts)) => format!(" Earliest reset in {secs}s (unix={ts})."),
        (Some(secs), None) => format!(" Earliest reset in {secs}s."),
        (None, Some(ts)) => format!(" Earliest reset at unix={ts}."),
        (None, None) => String::new(),
    };
    let last_msg = serde_json::from_str::<Value>(raw_detail.trim())
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| raw_detail.trim().to_owned());
    let summary = format!(
        "All eligible sources hit {kind}: {}.{}",
        labels.join(", "),
        reset_note
    );
    let mut err_obj = Map::new();
    err_obj.insert("kind".to_owned(), json!(kind));
    err_obj.insert(
        "code".to_owned(),
        json!(if kind == "quota" {
            "insufficient_quota"
        } else {
            "rate_limit_exceeded"
        }),
    );
    err_obj.insert("message".to_owned(), json!(summary));
    if !last_msg.is_empty() {
        err_obj.insert("last_error".to_owned(), json!(last_msg));
    }
    if let Some(ts) = earliest_resets_at {
        err_obj.insert("earliest_resets_at".to_owned(), json!(ts));
        err_obj.insert("resets_at".to_owned(), json!(ts));
    }
    if let Some(secs) = earliest_retry_secs {
        err_obj.insert("retry_after_seconds".to_owned(), json!(secs));
    }
    err_obj.insert("sources".to_owned(), Value::Array(failed_sources.to_vec()));
    json!({ "error": err_obj }).to_string()
}

/// `(finishReason, error kind, detail)` of a settled provider failure.
fn failure_text(kind: &FailureKind, outcome: &ProviderOutcome) -> (String, String, String) {
    let detail = match outcome {
        ProviderOutcome::ContentFilter { detail, .. }
        | ProviderOutcome::ContextOverflow { detail }
        | ProviderOutcome::HttpError { detail, .. }
        | ProviderOutcome::Dropped { detail, .. }
        | ProviderOutcome::Internal { detail } => detail.clone(),
        ProviderOutcome::RouteUnavailable { reason } => reason.detail(),
        other => format!("{other:?}"),
    };
    match kind {
        FailureKind::ModelRefusal => ("content_filter".into(), "content_filter".into(), detail),
        FailureKind::GatewayContentFilter => {
            ("error".into(), "gateway_content_filter".into(), detail)
        }
        FailureKind::AbnormalStop => ("error".into(), "abnormal_stop".into(), detail),
        FailureKind::ContextLimit => ("context_limit".into(), "context_limit".into(), detail),
        FailureKind::ProviderError { kind } => ("error".into(), kind.clone(), detail),
    }
}

enum OverflowHeal {
    Shrank,
    Unshrinkable,
    Cancelled,
}

enum CausalAccess {
    ReadOnly,
    FilePaths(BTreeSet<std::path::PathBuf>),
    OpaqueBarrier,
}

enum OpenWaveKind {
    ReadOnly,
    FileWrites(BTreeSet<std::path::PathBuf>),
}

type AdmittedGuidance<'a> = Option<Box<dyn FnOnce() -> ToolRun + Send + 'a>>;
type AdmittedCall<'a> = (usize, ExecutionEffect, AdmittedGuidance<'a>);

type LiveToolEvent = (
    usize,
    &'static str,
    Value,
    String,
    std::sync::mpsc::SyncSender<bool>,
);

/// Mark the end of each ready run of gateway progress for one outer call.
/// Look ahead by one *without waiting*: a synchronous producer can be blocked
/// on this very acknowledgement. Effects, file preparation, terminal program
/// output and unrelated events always retain their own commit boundaries.
fn live_event_stream(
    rx: std::sync::mpsc::Receiver<LiveToolEvent>,
) -> impl Iterator<Item = (LiveToolEvent, bool)> {
    fn progress((_, kind, fields, _, _): &LiveToolEvent) -> bool {
        match *kind {
            "program_progress" => true,
            "tool_start" | "tool_result" | "tool_complete" => {
                fields["parentToolCallId"].is_string()
            }
            _ => false,
        }
    }
    let mut next = None;
    std::iter::from_fn(move || {
        let event = next.take().or_else(|| rx.recv().ok())?;
        if progress(&event) {
            next = rx.try_recv().ok();
        }
        let flush = !next
            .as_ref()
            .is_some_and(|queued| queued.0 == event.0 && progress(queued));
        Some((event, flush))
    })
}

/// Typed failure for malformed internal session state (never panic on a
/// missing/invalid slot; the caller settles it through the storage-failure path).
fn session_shape_error(label: &str, detail: &str) -> StoreError {
    StoreError {
        code: "invalid_session_state".to_owned(),
        message: format!("session {label}: {detail}"),
        transient: false,
        not_dispatched: false,
    }
}

/// Every admitted tool call must own a planned settlement slot.
fn planned_tool_slot(
    slot: Option<(ExecutionEffect, ToolRun)>,
    index: usize,
) -> Result<(ExecutionEffect, ToolRun), StoreError> {
    slot.ok_or_else(|| {
        session_shape_error(
            "tool planning",
            &format!("call index {index} has no planned settlement slot"),
        )
    })
}

/// Parse the constructed `done` event fields into the generated contract type
/// or report a typed error instead of panicking on a malformed shape.
fn parse_done_event_fields(
    fields: Value,
) -> Result<tofu_contracts::generated_events_v1::DoneEvent, StoreError> {
    serde_json::from_value(fields)
        .map_err(|error| session_shape_error("done event", &error.to_string()))
}

/// Push into the currently open causal wave; an open wave with no backing
/// vector is malformed state, reported as a typed error.
fn push_open_wave<T>(waves: &mut [Vec<T>], item: T) -> Result<(), StoreError> {
    let wave = waves.last_mut().ok_or_else(|| {
        session_shape_error(
            "causal wave partition",
            "open wave missing before pushing an admitted call",
        )
    })?;
    wave.push(item);
    Ok(())
}

/// Partition admitted tool calls into ordered causal waves:
/// - Consecutive `ReadOnly` calls execute concurrently in one wave.
/// - Consecutive file-mutating calls targeting disjoint normalized paths
///   execute concurrently in one wave.
/// - Same-path conflicts or opaque mutating calls (`run_command`, `apply_patch`,
///   mutating MCP calls, human guidance) introduce a wave barrier so every
///   preceding wave finishes before the next begins.
fn partition_causal_waves<'a>(
    admitted: Vec<AdmittedCall<'a>>,
    effective_calls: &[ToolCall],
    tools: &dyn ToolPort,
) -> Result<Vec<Vec<AdmittedCall<'a>>>, StoreError> {
    let mut waves: Vec<Vec<AdmittedCall<'a>>> = Vec::new();
    let mut open_kind: Option<OpenWaveKind> = None;

    for item in admitted {
        let (index, _, ref guidance) = item;
        let call = &effective_calls[index];
        let access = if guidance.is_some() {
            CausalAccess::OpaqueBarrier
        } else if tools.effect_class(&call.name) == EffectClass::ReadOnly {
            CausalAccess::ReadOnly
        } else if let Some(paths) = tools.mutating_target_paths(call) {
            let set: BTreeSet<std::path::PathBuf> = paths.into_iter().collect();
            if set.is_empty() {
                CausalAccess::OpaqueBarrier
            } else {
                CausalAccess::FilePaths(set)
            }
        } else {
            CausalAccess::OpaqueBarrier
        };

        match access {
            CausalAccess::ReadOnly => match open_kind {
                Some(OpenWaveKind::ReadOnly) => {
                    push_open_wave(&mut waves, item)?;
                }
                _ => {
                    waves.push(vec![item]);
                    open_kind = Some(OpenWaveKind::ReadOnly);
                }
            },
            CausalAccess::FilePaths(paths) => match &mut open_kind {
                Some(OpenWaveKind::FileWrites(claimed)) if claimed.is_disjoint(&paths) => {
                    claimed.extend(paths);
                    push_open_wave(&mut waves, item)?;
                }
                _ => {
                    waves.push(vec![item]);
                    open_kind = Some(OpenWaveKind::FileWrites(paths));
                }
            },
            CausalAccess::OpaqueBarrier => {
                waves.push(vec![item]);
                open_kind = None;
            }
        }
    }
    Ok(waves)
}

/// `ToolResultEnvelope.to_model_text` for an error: compact sorted JSON of
/// the sparse projection (`packages/tofu-core-rs/src/tools_catalog`).
fn model_error_text(error: &TypedToolError) -> String {
    let mut projection = std::collections::BTreeMap::new();
    projection.insert("code", Value::from(error.code.as_str()));
    projection.insert("message", Value::from(error.message.as_str()));
    projection.insert("nextAction", Value::from(error.next_action.as_str()));
    projection.insert("retryable", Value::from(error.retryable));
    projection.insert("status", Value::from("error"));
    serde_json::to_string(&projection).expect("strings and bools encode")
}

/// The admitted occurrence, not the recyclable provider call id, owns the
/// operation id. Retries retain it; later rounds and duplicate batch positions
/// never alias each other's effect evidence.
fn operation_id(attempt_id: &str, round: u32, position: usize, call_id: &str) -> String {
    let digest = Sha256::digest(format!("{attempt_id}\0{round}\0{position}\0{call_id}").as_bytes());
    hex::encode(&digest[..16])
}

fn build_repaired_meta(notes: &[String]) -> Value {
    let detail = if notes.is_empty() {
        "Repaired malformed tool arguments".to_owned()
    } else {
        notes.join(", ")
    };
    json!({
        "label": "Auto-repaired arguments",
        "detail": detail,
        "patterns": notes,
    })
}

fn build_rejection_map(
    kind: &str,
    tool: &str,
    attempted: &str,
    reason: &str,
) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("kind".into(), json!(kind));
    map.insert("tool".into(), json!(tool));
    map.insert(
        "attempted".into(),
        json!(py_prefix(attempted, ARGUMENT_PREVIEW_CHARS)),
    );
    map.insert("reason".into(), json!(reason));
    map
}

fn classify_refusal_kind(reason: &str) -> &'static str {
    if reason.contains("plan_mode_soft_revoked") {
        "plan_mode"
    } else if reason.contains("disabled_by_user") {
        "disabled_tool"
    } else if reason.contains("git_guard") {
        "git_guard"
    } else if reason.contains("invalid arguments") || reason.contains("schema") {
        "schema_validation"
    } else if reason.contains("approval") || reason.contains("denied") {
        "approval_denied"
    } else if reason.contains("unknown tool") {
        "unknown_tool"
    } else {
        "refused_before_entry"
    }
}

/// Asynchronous backpressure-coalescing flusher for streamed text/thinking
/// deltas. Never introduces artificial timers or debounce windows: the first
/// token wakes the flusher immediately (0 ms added delay when storage is fast),
/// while tokens arriving during an in-flight storage commit coalesce into a
/// single `delta` event bounded only by the protocol's
/// `MAX_TURN_PROJECTION_TEXT_APPEND_BYTES`. Barriers before `tool_start` and at
/// stream end guarantee strict sequence/revision ordering.
#[derive(Default)]
struct DeltaSync {
    dropped_uncommitted: bool,
    committed_content: String,
    committed_thinking: String,
}

enum StreamingDeltaWork {
    Delta {
        thinking: String,
        content: String,
    },
    ToolStart {
        fields: Value,
        ack: std::sync::mpsc::SyncSender<bool>,
    },
}

fn push_bounded_delta_work(
    queued: &mut VecDeque<StreamingDeltaWork>,
    mut thinking: String,
    mut content: String,
    max_bytes: usize,
) {
    while !thinking.is_empty() || !content.is_empty() {
        let (thinking_chunk, content_chunk) =
            take_bounded_delta_chunks(&mut thinking, &mut content, max_bytes);
        if thinking_chunk.is_empty() && content_chunk.is_empty() {
            break;
        }
        queued.push_back(StreamingDeltaWork::Delta {
            thinking: thinking_chunk,
            content: content_chunk,
        });
    }
}

struct StreamingDeltaState {
    pending_content: String,
    pending_thinking: String,
    queued: VecDeque<StreamingDeltaWork>,
    committed_content: String,
    committed_thinking: String,
    dropped_uncommitted: bool,
    flushing: bool,
    closed: bool,
    exited: bool,
    capture_trace: bool,
    emitter: Option<Emitter>,
    trace_events: Vec<Value>,
}

struct StreamingDeltaShared {
    state: Mutex<StreamingDeltaState>,
    cond: Condvar,
}

struct FlusherCloseGuard<'a>(&'a StreamingDeltaShared);

impl Drop for FlusherCloseGuard<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl StreamingDeltaShared {
    fn new(emitter: Emitter, capture_trace: bool) -> Self {
        Self {
            state: Mutex::new(StreamingDeltaState {
                pending_content: String::new(),
                pending_thinking: String::new(),
                queued: VecDeque::new(),
                committed_content: String::new(),
                committed_thinking: String::new(),
                dropped_uncommitted: false,
                flushing: false,
                closed: false,
                exited: false,
                capture_trace,
                emitter: Some(emitter),
                trace_events: Vec::new(),
            }),
            cond: Condvar::new(),
        }
    }

    fn wake(&self) {
        self.cond.notify_all();
    }

    fn push_content(&self, text: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending_content.push_str(text);
        self.cond.notify_all();
    }

    fn push_thinking(&self, thinking: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending_thinking.push_str(thinking);
        self.cond.notify_all();
    }

    /// Queue one `tool_start` commit in strict stream order behind all deltas
    /// already received. Returns immediately: the dedicated flusher coalesces
    /// buffered deltas, commits them, then commits and publishes the tool
    /// announcement and signals `ack` after the durable attempt completes.
    fn enqueue_tool_start(&self, fields: Value) -> std::sync::mpsc::Receiver<bool> {
        let max_bytes = tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES;
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let thinking = std::mem::take(&mut state.pending_thinking);
            let content = std::mem::take(&mut state.pending_content);
            push_bounded_delta_work(&mut state.queued, thinking, content, max_bytes);
            state.queued.push_back(StreamingDeltaWork::ToolStart {
                fields,
                ack: ack_tx,
            });
            self.cond.notify_all();
        }
        ack_rx
    }

    fn take_sync_locked(state: &mut StreamingDeltaState) -> DeltaSync {
        DeltaSync {
            dropped_uncommitted: std::mem::take(&mut state.dropped_uncommitted),
            committed_content: std::mem::take(&mut state.committed_content),
            committed_thinking: std::mem::take(&mut state.committed_thinking),
        }
    }

    #[cfg(test)]
    fn drain_and_sync_into(
        &self,
        target_emitter: &mut Emitter,
        target_trace: &mut Vec<Value>,
    ) -> DeltaSync {
        let max_bytes = tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let thinking = std::mem::take(&mut state.pending_thinking);
        let content = std::mem::take(&mut state.pending_content);
        if !thinking.is_empty() || !content.is_empty() {
            push_bounded_delta_work(&mut state.queued, thinking, content, max_bytes);
            self.cond.notify_all();
        }
        while (!state.queued.is_empty()
            || !state.pending_content.is_empty()
            || !state.pending_thinking.is_empty()
            || state.flushing)
            && !state.exited
        {
            state = self.cond.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(emitter) = state.emitter.take() {
            *target_emitter = emitter;
        }
        target_trace.append(&mut state.trace_events);
        Self::take_sync_locked(&mut state)
    }

    #[cfg(test)]
    fn restore_emitter(&self, emitter: Emitter) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.emitter = Some(emitter);
        self.cond.notify_all();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.cond.notify_all();
    }

    fn take_emitter_and_trace(&self) -> Result<(Emitter, Vec<Value>, DeltaSync), StoreError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let emitter = state.emitter.take().ok_or_else(|| {
            session_shape_error(
                "streaming delta",
                "emitter ownership is missing at the drain barrier",
            )
        })?;
        let trace = std::mem::take(&mut state.trace_events);
        let sync = Self::take_sync_locked(&mut state);
        Ok((emitter, trace, sync))
    }

    fn run_flusher(&self, store: &dyn DurableStore, sink: &dyn EventSink, cancel: &CancelToken) {
        let max_bytes = tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES;
        enum FlushSlot {
            Delta {
                event: Value,
            },
            ToolStart {
                event: Value,
                ack: std::sync::mpsc::SyncSender<bool>,
            },
        }
        loop {
            let slot = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if cancel.is_cancelled() {
                        let had_uncommitted_delta = !state.pending_content.is_empty()
                            || !state.pending_thinking.is_empty()
                            || state
                                .queued
                                .iter()
                                .any(|work| matches!(work, StreamingDeltaWork::Delta { .. }));
                        if had_uncommitted_delta {
                            state.dropped_uncommitted = true;
                        }
                        state.pending_content.clear();
                        state.pending_thinking.clear();
                        state.queued.clear();
                        state.flushing = false;
                        state.exited = true;
                        self.cond.notify_all();
                        return;
                    }
                    let idle_without_work = state.queued.is_empty()
                        && state.pending_content.is_empty()
                        && state.pending_thinking.is_empty();
                    if idle_without_work && state.closed {
                        state.flushing = false;
                        state.exited = true;
                        self.cond.notify_all();
                        return;
                    }
                    if state.emitter.is_none() {
                        // Temporarily borrowed by main thread at an explicit
                        // drain barrier; wait until restored before emitting.
                        state = self.cond.wait(state).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    if idle_without_work {
                        state = self.cond.wait(state).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    let work = if let Some(work) = state.queued.pop_front() {
                        work
                    } else {
                        let s = &mut *state;
                        let (thinking_chunk, content_chunk) = take_bounded_delta_chunks(
                            &mut s.pending_thinking,
                            &mut s.pending_content,
                            max_bytes,
                        );
                        StreamingDeltaWork::Delta {
                            thinking: thinking_chunk,
                            content: content_chunk,
                        }
                    };
                    match work {
                        StreamingDeltaWork::Delta { thinking, content } => {
                            if thinking.is_empty() && content.is_empty() {
                                continue;
                            }
                            let mut fields = Map::new();
                            if !thinking.is_empty() {
                                fields.insert("thinking".into(), Value::String(thinking));
                            }
                            if !content.is_empty() {
                                fields.insert("content".into(), Value::String(content));
                            }
                            let Some(emitter) = state.emitter.as_mut() else {
                                continue;
                            };
                            match emitter.emit("delta", Value::Object(fields)) {
                                Ok(admitted) => {
                                    if state.capture_trace {
                                        state.trace_events.push(admitted.clone());
                                    }
                                    state.flushing = true;
                                    break FlushSlot::Delta { event: admitted };
                                }
                                Err(refused) => {
                                    report_skipped_event("delta", &refused);
                                    continue;
                                }
                            }
                        }
                        StreamingDeltaWork::ToolStart { fields, ack } => {
                            let Some(emitter) = state.emitter.as_mut() else {
                                let _ = ack.send(false);
                                continue;
                            };
                            match emitter.emit("tool_start", fields) {
                                Ok(admitted) => {
                                    if state.capture_trace {
                                        state.trace_events.push(admitted.clone());
                                    }
                                    state.flushing = true;
                                    break FlushSlot::ToolStart {
                                        event: admitted,
                                        ack,
                                    };
                                }
                                Err(refused) => {
                                    report_skipped_event("tool_start", &refused);
                                    let _ = ack.send(false);
                                    continue;
                                }
                            }
                        }
                    }
                }
            };
            match slot {
                FlushSlot::Delta { event } => {
                    let committed = loop {
                        match store.record_events(std::slice::from_ref(&event)) {
                            Err(error) if error.transient && !cancel.is_cancelled() => continue,
                            other => break other.is_ok(),
                        }
                    };
                    if committed {
                        sink.publish(&event);
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                            state.committed_content.push_str(chunk);
                        }
                        if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                            state.committed_thinking.push_str(chunk);
                        }
                        state.flushing = false;
                        self.cond.notify_all();
                    } else {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.dropped_uncommitted = true;
                        state.flushing = false;
                        self.cond.notify_all();
                    }
                }
                FlushSlot::ToolStart { event, ack } => {
                    let committed = loop {
                        match store.record_events(std::slice::from_ref(&event)) {
                            Err(error) if error.transient && !cancel.is_cancelled() => continue,
                            other => break other.is_ok(),
                        }
                    };
                    if committed {
                        sink.publish(&event);
                    }
                    {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.flushing = false;
                        self.cond.notify_all();
                    }
                    let _ = ack.send(committed);
                }
            }
        }
    }
}

/// Report a refused non-contract event without panicking when stderr is
/// closed or a broken pipe (e.g. EPIPE on a detached supervisor).
fn skipped_event_warning(
    writer: &mut impl std::io::Write,
    event_type: &str,
    refused: &EventRefused,
) {
    let _ = writeln!(
        writer,
        "tofu-core-rs session: skipped non-contract event type={event_type:?}: {refused:?}"
    );
}

fn report_skipped_event(event_type: &str, refused: &EventRefused) {
    let mut stderr = std::io::stderr().lock();
    skipped_event_warning(&mut stderr, event_type, refused);
}

/// Contract-valid `compaction` + `compaction_done` fields for the synchronous
/// ledger sync-fallback seal. This is a ledger-internal marker, not a persisted
/// archive: the id is synthetic, `snapshotKind` is `none`, and all counts are
/// unmeasured zero placeholders (`tokenCountKind: synthetic_zero`).
pub(crate) fn ledger_sync_fallback_compaction_fields(
    conv_id: &str,
    group_token: &str,
    model: &str,
    episodes_sealed: usize,
    eras_sealed: usize,
    ts: i64,
) -> (Value, Value) {
    let archive_id = format!("{LEDGER_SYNTHETIC_ARCHIVE_PREFIX}{conv_id}:sync:{group_token}");
    let receipt = json!({
        "format": "tofu.compaction-receipt/v1",
        "trigger": "reactive",
        "status": LEDGER_SYNTHETIC_RECEIPT_STATUS,
        "strategy": "ledger_sync_fallback",
        "implementation": "native",
        "mode": "ledger_sync_fallback",
        "model": model,
        "summaryGenerated": false,
        "tokensBefore": 0_i64,
        "tokensAfter": 0_i64,
        "tokenCountKind": LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND,
        "msgsBefore": 0_i64,
        "msgsAfter": 0_i64,
    });
    let compaction = json!({
        "archiveId": archive_id.clone(),
        "convId": conv_id,
        "trigger": "reactive",
        "roundNum": 0_i64,
        "tokensBefore": 0_i64,
        "tokensAfter": 0_i64,
        "tokenCountKind": LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND,
        "msgsBefore": 0_i64,
        "msgsAfter": 0_i64,
        "model": model,
        "taskModel": model,
        "reason": "ledger_sync_fallback",
        "snapshotKind": LEDGER_SYNTHETIC_SNAPSHOT_KIND,
        "ts": ts,
        "conversationId": conv_id,
        "origin": "ledger_sync_fallback",
        "episodesSealed": episodes_sealed,
        "erasSealed": eras_sealed,
    });
    let compaction_done = json!({
        "archiveId": archive_id,
        "convId": conv_id,
        "trigger": "reactive",
        "tokensBefore": 0_i64,
        "tokensAfter": 0_i64,
        "tokenCountKind": LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND,
        "msgsBefore": 0_i64,
        "msgsAfter": 0_i64,
        "reductionPct": 0.0_f64,
        "roundNum": 0_i64,
        "receipt": receipt,
        "taskModel": model,
        "conversationId": conv_id,
        "origin": "ledger_sync_fallback",
        "episodesSealed": episodes_sealed,
        "erasSealed": eras_sealed,
    });
    (compaction, compaction_done)
}

/// Contract-valid `compaction` + `compaction_done` fields for reactive
/// overflow-ledger healing. The counts are measured estimates of the compiled
/// working view, but the event has no persisted archive snapshot: its id is
/// synthetic and `snapshotKind` is `none`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ledger_overflow_compaction_fields(
    conv_id: &str,
    round: u32,
    attempt_id: &str,
    model: &str,
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: i64,
    msgs_after: i64,
    ts: i64,
) -> (Value, Value) {
    let archive_id =
        format!("{LEDGER_SYNTHETIC_ARCHIVE_PREFIX}{conv_id}:overflow:{round}:{attempt_id}");
    let reduction_pct = if tokens_before > 0 {
        ((tokens_before as f64 - tokens_after as f64) / tokens_before as f64) * 100.0
    } else {
        0.0_f64
    };
    let receipt = json!({
        "format": "tofu.compaction-receipt/v1",
        "trigger": "reactive",
        "status": "completed",
        "strategy": "context_overflow_ledger",
        "implementation": "native",
        "mode": "context_overflow_ledger",
        "model": model,
        "summaryGenerated": false,
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
    });
    let compaction = json!({
        "archiveId": archive_id.clone(),
        "convId": conv_id,
        "trigger": "reactive",
        "roundNum": i64::from(round),
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "model": model,
        "taskModel": model,
        "reason": "context_overflow_ledger",
        "snapshotKind": LEDGER_SYNTHETIC_SNAPSHOT_KIND,
        "ts": ts,
        "conversationId": conv_id,
        "origin": "context_overflow_ledger",
    });
    let compaction_done = json!({
        "archiveId": archive_id,
        "convId": conv_id,
        "trigger": "reactive",
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "roundNum": i64::from(round),
        "receipt": receipt,
        "taskModel": model,
        "conversationId": conv_id,
        "origin": "context_overflow_ledger",
    });
    (compaction, compaction_done)
}

fn take_utf8_prefix(source: &mut String, max_bytes: usize) -> String {
    if source.is_empty() || max_bytes == 0 {
        return String::new();
    }
    if source.len() <= max_bytes {
        return std::mem::take(source);
    }
    let mut split = max_bytes;
    while split > 0 && !source.is_char_boundary(split) {
        split -= 1;
    }
    if split == 0 {
        // A single multi-byte scalar value cannot be smaller than its UTF-8
        // width; advance past that one char to guarantee forward progress.
        split = source
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(source.len());
    }
    let remainder = source.split_off(split);
    std::mem::replace(source, remainder)
}

fn take_bounded_delta_chunks(
    thinking: &mut String,
    content: &mut String,
    max_bytes: usize,
) -> (String, String) {
    if thinking.len().saturating_add(content.len()) <= max_bytes {
        return (std::mem::take(thinking), std::mem::take(content));
    }
    let thinking_chunk = take_utf8_prefix(thinking, max_bytes);
    let remaining = max_bytes.saturating_sub(thinking_chunk.len());
    let content_chunk = take_utf8_prefix(content, remaining);
    (thinking_chunk, content_chunk)
}

#[cfg(test)]
mod streaming_delta_tests {
    use super::*;
    use crate::engine::ports::{DurableStore, EventSink, StoreError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn queued_gateway_events_flush_at_effects_parent_changes_and_empty_queue() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let mut acks = Vec::new();
        for (index, kind) in [
            (0, "tool_result"),
            (0, "tool_complete"),
            (0, "program_progress"),
            (0, "tool_effect"),
            (0, "tool_start"),
            (1, "tool_result"),
            (1, "program_output"),
            (1, "tool_start"),
            (1, FILE_WRITE_PREPARED),
            (1, "tool_complete"),
        ] {
            let (ack, received) = mpsc::sync_channel(1);
            tx.send((
                index,
                kind,
                json!({"parentToolCallId":"outer"}),
                "outer".to_owned(),
                ack,
            ))
            .unwrap();
            acks.push(received);
        }
        // Producers can be waiting for an ACK without closing the channel.
        let mut stream = live_event_stream(rx);
        let mut batch = Vec::new();
        let mut sizes = Vec::new();
        for ack in &acks {
            let ((_, _, _, _, reply), flush) = stream.next().unwrap();
            assert!(ack.try_recv().is_err());
            batch.push(reply);
            if flush {
                sizes.push(batch.len());
                for reply in batch.drain(..) {
                    reply.send(sizes.len() != 1).unwrap();
                }
            }
        }
        assert_eq!(sizes, [3, 1, 1, 1, 1, 1, 1, 1]);
        for (i, ack) in acks.into_iter().enumerate() {
            assert_eq!(ack.try_recv(), Ok(i >= 3));
        }
        drop(tx);
        assert!(stream.next().is_none());
    }

    struct SlowCountingStore {
        recorded: Mutex<Vec<Value>>,
        calls: AtomicUsize,
        first_commit_entered: Barrier,
        release_first_commit: Barrier,
    }

    impl DurableStore for SlowCountingStore {
        fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                self.first_commit_entered.wait();
                self.release_first_commit.wait();
            }
            self.recorded.lock().unwrap().extend(events.iter().cloned());
            Ok(())
        }
        fn commit_tool_intent(&self, _intent: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_settlement(&self, _settlement: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn settle_terminal(
            &self,
            _terminal: &Value,
            _projection: &Value,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct RecordingSink(Mutex<Vec<Value>>);

    impl EventSink for RecordingSink {
        fn publish(&self, event: &Value) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    #[test]
    fn take_bounded_delta_chunks_respects_utf8_and_max_bytes() {
        let mut thinking = "你好世界🎉".to_string(); // 3+3+3+3+4 = 16 bytes
        let mut content = "abcdef".to_string();
        let (t1, c1) = take_bounded_delta_chunks(&mut thinking, &mut content, 7);
        assert_eq!(t1, "你好"); // 6 bytes, splits cleanly on UTF-8 boundary
        assert_eq!(c1, "a"); // remaining 1 byte
        let (t2, c2) = take_bounded_delta_chunks(&mut thinking, &mut content, 100);
        assert_eq!(t2, "世界🎉");
        assert_eq!(c2, "bcdef");
        assert!(thinking.is_empty() && content.is_empty());
    }

    #[test]
    fn streaming_delta_flusher_coalesces_under_backpressure_and_preserves_barrier_order() {
        let emitter = Emitter::new("task-1", "attempt-1");
        let shared = Arc::new(StreamingDeltaShared::new(emitter, true));
        let store = SlowCountingStore {
            recorded: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            first_commit_entered: Barrier::new(2),
            release_first_commit: Barrier::new(2),
        };
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let cancel = CancelToken::new();

        std::thread::scope(|scope| {
            let flusher_shared = Arc::clone(&shared);
            let store_ref = &store;
            let sink_ref = &sink;
            let cancel_ref = &cancel;
            scope.spawn(move || {
                flusher_shared.run_flusher(store_ref, sink_ref, cancel_ref);
            });
            let _close_guard = FlusherCloseGuard(&shared);

            // First token wakes flusher immediately and enters slow storage commit #0.
            shared.push_thinking("t0");
            store.first_commit_entered.wait();

            // While commit #0 is in flight, 50 tokens arrive and coalesce into ONE commit.
            for i in 1..=50 {
                shared.push_thinking(&format!("-{i}"));
            }
            shared.push_content("answer-part-1");
            store.release_first_commit.wait();

            // Drain barrier (as before tool_start) waits until all queued deltas are durable.
            let mut borrowed = Emitter::new("task-1", "attempt-1");
            let mut trace = Vec::new();
            shared.drain_and_sync_into(&mut borrowed, &mut trace);
            let tool_event = borrowed
                .emit(
                    "tool_start",
                    json!({
                        "roundNum": 1,
                        "llmRound": 0,
                        "toolCallId": "call-1",
                        "toolName": "read_file",
                        "query": "README.md",
                        "status": "searching"
                    }),
                )
                .unwrap();
            store.record_events(&[tool_event]).unwrap();
            shared.restore_emitter(borrowed);

            // Post-barrier delta arrives after tool_start.
            shared.push_content("-part-2");
            shared.close();
        });

        let recorded = store.recorded.lock().unwrap();
        // Should be 4 total events: commit #0 ("t0"), coalesced commit #1 (50 thinking + part-1),
        // tool_start, and commit #2 ("-part-2") — NOT 53 commits!
        assert_eq!(
            recorded.len(),
            4,
            "expected backpressure coalescing into 4 events: {recorded:?}"
        );
        assert_eq!(recorded[0]["thinking"], "t0");
        let expected_coalesced_thinking: String = (1..=50).map(|i| format!("-{i}")).collect();
        assert_eq!(recorded[1]["thinking"], expected_coalesced_thinking);
        assert_eq!(recorded[1]["content"], "answer-part-1");
        assert_eq!(recorded[2]["type"], "tool_start");
        assert_eq!(recorded[3]["content"], "-part-2");
        // Strictly monotonic sequence numbers across flusher + barrier.
        let seqs: Vec<u64> = recorded
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
    }

    #[test]
    fn streaming_tool_start_barrier_queues_without_blocking_and_preserves_order() {
        let emitter = Emitter::new("task-1", "attempt-1");
        let shared = Arc::new(StreamingDeltaShared::new(emitter, true));
        let store = SlowCountingStore {
            recorded: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            first_commit_entered: Barrier::new(2),
            release_first_commit: Barrier::new(2),
        };
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let cancel = CancelToken::new();

        std::thread::scope(|scope| {
            let flusher_shared = Arc::clone(&shared);
            let store_ref = &store;
            let sink_ref = &sink;
            let cancel_ref = &cancel;
            scope.spawn(move || {
                flusher_shared.run_flusher(store_ref, sink_ref, cancel_ref);
            });
            let _close_guard = FlusherCloseGuard(&shared);

            shared.push_content("before");
            store.first_commit_entered.wait();

            // Queue a tool_start while the prior delta commit is blocked: the
            // provider-stream callback must not wait for durable persistence.
            let ack = shared.enqueue_tool_start(json!({
                "roundNum": 1,
                "llmRound": 0,
                "toolCallId": "call-after",
                "toolName": "read_file",
                "query": "README.md",
                "status": "searching"
            }));
            assert!(
                ack.try_recv().is_err(),
                "tool_start must remain queued behind the in-flight delta commit"
            );

            // Text arriving after the call remains ordered after tool_start.
            shared.push_content("after");
            store.release_first_commit.wait();
            assert!(
                ack.recv_timeout(std::time::Duration::from_secs(2))
                    .expect("flusher acknowledges the tool_start commit"),
                "tool_start commit succeeds"
            );
            shared.close();
        });

        let recorded = store.recorded.lock().unwrap();
        let types: Vec<&str> = recorded
            .iter()
            .map(|event| event["type"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(types, vec!["delta", "tool_start", "delta"]);
        assert_eq!(recorded[0]["content"], "before");
        assert_eq!(recorded[1]["toolCallId"], "call-after");
        assert_eq!(recorded[2]["content"], "after");
        let seqs: Vec<u64> = recorded
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        let (_emitter, trace, sync) = shared.take_emitter_and_trace().unwrap();
        assert_eq!(
            trace
                .iter()
                .map(|event| event["type"].as_str().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["delta", "tool_start", "delta"]
        );
        assert_eq!(sync.committed_content, "beforeafter");
    }

    #[test]
    fn harness_hook_observes_rounds_and_can_refuse_tool_before_entry() {
        use std::sync::atomic::AtomicUsize;

        struct ScriptedProvider(AtomicUsize);
        impl ProviderPort for ScriptedProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        let calls = vec![
                            ToolCall {
                                id: "c-allow".into(),
                                name: "read_file".into(),
                                arguments: r#"{"path":"a.rs"}"#.into(),
                            },
                            ToolCall {
                                id: "c-deny".into(),
                                name: "forbidden_tool".into(),
                                arguments: r#"{"x":1}"#.into(),
                            },
                        ];
                        for c in &calls {
                            on_item(StreamItem::ToolCall(c.clone()));
                        }
                        ProviderOutcome::Completed {
                            text: String::new(),
                            tool_calls: calls,
                            finish_reason: "tool_calls".into(),
                            usage: json!({"prompt_tokens": 50, "completion_tokens": 10}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                    _ => {
                        let saw_refusal = request.messages.iter().any(|m| {
                            m.role == Role::Tool
                                && m.tool_call_id.as_deref() == Some("c-deny")
                                && m.content.contains("blocked by policy hook")
                        });
                        let text = if saw_refusal {
                            "done-ok [END_TURN: done]"
                        } else {
                            "missing-refusal [END_TURN: done]"
                        };
                        on_item(StreamItem::Text(text.into()));
                        ProviderOutcome::Completed {
                            text: text.into(),
                            tool_calls: Vec::new(),
                            finish_reason: "stop".into(),
                            usage: json!({"prompt_tokens": 70, "completion_tokens": 5}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                }
            }
        }

        struct CountingToolPort(AtomicUsize);
        impl ToolPort for CountingToolPort {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                self.0.fetch_add(1, Ordering::SeqCst);
                ToolRun::Finished {
                    output: format!("ran:{}", call.name),
                    is_error: false,
                }
            }
        }

        struct AuditAndBlockHook {
            after_seen: Mutex<Vec<(u32, String, bool)>>,
            rounds_seen: Mutex<Vec<(u32, usize, String)>>,
        }
        impl HarnessHook for AuditAndBlockHook {
            fn intercepts_readonly_speculation(&self) -> bool {
                true
            }
            fn before_tool(
                &self,
                _round: u32,
                call: &ToolCall,
                _cancel: &CancelToken,
            ) -> HookDecision {
                if call.name == "forbidden_tool" {
                    HookDecision::Refuse {
                        reason: "permission denied: blocked by policy hook".into(),
                    }
                } else {
                    HookDecision::Continue
                }
            }
            fn after_tool(
                &self,
                round: u32,
                call: &ToolCall,
                _result: &str,
                is_error: bool,
                _cancel: &CancelToken,
            ) -> Option<String> {
                self.after_seen
                    .lock()
                    .unwrap()
                    .push((round, call.name.clone(), is_error));
                None
            }
            fn on_round_complete(
                &self,
                round: u32,
                _model: &str,
                tool_call_count: usize,
                finish_reason: &str,
            ) {
                self.rounds_seen.lock().unwrap().push((
                    round,
                    tool_call_count,
                    finish_reason.to_owned(),
                ));
            }
        }

        struct NullStore;
        impl DurableStore for NullStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }

        let hook = Arc::new(AuditAndBlockHook {
            after_seen: Mutex::new(Vec::new()),
            rounds_seen: Mutex::new(Vec::new()),
        });
        let tools = CountingToolPort(AtomicUsize::new(0));
        let provider = ScriptedProvider(AtomicUsize::new(0));
        let store = NullStore;
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cfg = SessionConfig {
            task_id: "t-hook".into(),
            attempt_id: "a-hook".into(),
            turn_id: "turn-hook".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            omit_trace_history: true,
            ..Default::default()
        }
        .with_hook(Arc::clone(&hook) as Arc<dyn HarnessHook>);

        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "go")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &CancelToken::new(),
        );
        assert!(outcome.terminal_committed);
        assert_eq!(outcome.content, "done-ok");
        assert_eq!(
            tools.0.load(Ordering::SeqCst),
            1,
            "forbidden_tool must never enter ToolPort::run"
        );
        // omit_trace_history: true keeps trace vectors empty while preserving request_count and usage_totals.
        assert_eq!(outcome.request_count, 2);
        assert!(outcome.requests.is_empty());
        assert!(outcome.events.is_empty());
        assert!(outcome.usage_rounds.is_empty());
        assert_eq!(outcome.usage_totals.input_tokens, 120);
        assert_eq!(outcome.usage_totals.output_tokens, 15);
        assert_eq!(
            *hook.after_seen.lock().unwrap(),
            vec![
                (1, "read_file".to_owned(), false),
                (1, "forbidden_tool".to_owned(), true),
            ]
        );
        assert_eq!(
            *hook.rounds_seen.lock().unwrap(),
            vec![(1, 2, "tool_calls".to_owned()), (2, 0, "stop".to_owned())]
        );
    }

    #[test]
    fn background_wake_confirms_once_after_provider_return_and_never_on_failure() {
        use super::super::tools::command_background_wake::BackgroundReceipt;

        struct AnswerProvider;
        impl ProviderPort for AnswerProvider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                on_item(StreamItem::Text("summarized [END_TURN: done]".into()));
                ProviderOutcome::Completed {
                    text: "summarized [END_TURN: done]".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 10, "completion_tokens": 3}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
        struct FailProvider;
        impl ProviderPort for FailProvider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                ProviderOutcome::HttpError {
                    status: 500,
                    detail: "boom".into(),
                    partial_text: String::new(),
                }
            }
        }
        struct NoTools;
        impl ToolPort for NoTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                unreachable!()
            }
        }
        struct ConfirmRecordingStore {
            confirmed: Mutex<Vec<(u32, Vec<(String, String)>)>>,
            fail_confirm: bool,
        }
        impl DurableStore for ConfirmRecordingStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn confirm_background_receipts(
                &self,
                round: u32,
                deliveries: &[(String, String)],
            ) -> Result<(), StoreError> {
                if self.fail_confirm {
                    return Err(StoreError {
                        code: "database_protocol_error".into(),
                        message: "confirm refused".into(),
                        transient: false,
                        not_dispatched: true,
                    });
                }
                self.confirmed
                    .lock()
                    .unwrap()
                    .push((round, deliveries.to_vec()));
                Ok(())
            }
        }

        let receipt = BackgroundReceipt {
            queue_id: "background:bg_x".into(),
            command_id: "bg_x".into(),
            text: "exit_code=0\nok".into(),
            preview: json!({"queueId": "background:bg_x", "commandId": "bg_x"}),
        };
        let expected_deliveries = vec![("background:bg_x".to_owned(), "bg_x".to_owned())];
        let wake_messages = || {
            let mut msg = Message::text(Role::User, "exit_code=0\nok");
            msg.bg_receipt_ids.push("background:bg_x".into());
            vec![Message::text(Role::User, "batch done"), msg]
        };
        let cfg = SessionConfig {
            task_id: "t-wake".into(),
            attempt_id: "a-wake".into(),
            turn_id: "turn-wake".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let tools = NoTools;

        // Provider return: confirmed exactly once, inject event emitted.
        let store = ConfirmRecordingStore {
            confirmed: Mutex::new(Vec::new()),
            fail_confirm: false,
        };
        let runtime = RuntimeOptions {
            initial_background_receipts: vec![receipt.clone()],
            ..Default::default()
        };
        let outcome = run_with_runtime(
            &cfg,
            wake_messages(),
            String::new(),
            &Ports {
                provider: &AnswerProvider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &CancelToken::new(),
        );
        assert_eq!(
            *store.confirmed.lock().unwrap(),
            vec![(1, expected_deliveries)]
        );
        assert!(outcome.pending_background_acks.is_empty());
        assert!(
            sink.0.lock().unwrap().iter().any(|event| {
                event["type"] == "background_command_inject"
                    && event["roundNum"] == 1
                    && event["count"] == 1
            }),
            "inject event must publish after commit: {:?}",
            sink.0.lock().unwrap()
        );

        // Registration failure: recorded pending, never silently dropped.
        let failing = ConfirmRecordingStore {
            confirmed: Mutex::new(Vec::new()),
            fail_confirm: true,
        };
        let runtime = RuntimeOptions {
            initial_background_receipts: vec![receipt.clone()],
            ..Default::default()
        };
        let outcome = run_with_runtime(
            &cfg,
            wake_messages(),
            String::new(),
            &Ports {
                provider: &AnswerProvider,
                tools: &tools,
                store: &failing,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &CancelToken::new(),
        );
        assert_eq!(outcome.pending_background_acks.len(), 1);
        assert_eq!(outcome.pending_background_acks[0]["round"], 1);
        assert!(!outcome.control_errors.is_empty());

        // Provider failure: never confirmed, rows stay pending.
        let store = ConfirmRecordingStore {
            confirmed: Mutex::new(Vec::new()),
            fail_confirm: false,
        };
        let runtime = RuntimeOptions {
            initial_background_receipts: vec![receipt],
            ..Default::default()
        };
        let _outcome = run_with_runtime(
            &cfg,
            wake_messages(),
            String::new(),
            &Ports {
                provider: &FailProvider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &CancelToken::new(),
        );
        assert!(
            store.confirmed.lock().unwrap().is_empty(),
            "a failed provider round must confirm nothing"
        );
    }

    #[test]
    fn midturn_and_polled_background_receipts_inject_or_confirm_once_without_duplication() {
        use super::super::tools::command_background_wake::BackgroundReceipt;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let mid_receipt = BackgroundReceipt {
            queue_id: "background:bg_aaaaaaaaaaaa".into(),
            command_id: "bg_aaaaaaaaaaaa".into(),
            text: "<background-command id=\"bg_aaaaaaaaaaaa\" status=\"completed\">\nmidturn-ok\n</background-command>".into(),
            preview: json!({
                "queueId": "background:bg_aaaaaaaaaaaa",
                "commandId": "bg_aaaaaaaaaaaa",
                "text": "midturn-ok",
                "backgroundCommand": {"commandId": "bg_aaaaaaaaaaaa", "status": "completed", "exitCode": 0}
            }),
        };
        let polled_receipt = BackgroundReceipt {
            queue_id: "background:bg_bbbbbbbbbbbb".into(),
            command_id: "bg_bbbbbbbbbbbb".into(),
            text: "<background-command id=\"bg_bbbbbbbbbbbb\" status=\"completed\">\npolled-ok\n</background-command>".into(),
            preview: json!({
                "queueId": "background:bg_bbbbbbbbbbbb",
                "commandId": "bg_bbbbbbbbbbbb",
                "text": "polled-ok",
                "backgroundCommand": {"commandId": "bg_bbbbbbbbbbbb", "status": "completed", "exitCode": 0}
            }),
        };

        struct ScriptedStore {
            available: Mutex<Vec<BackgroundReceipt>>,
            confirmed: Mutex<Vec<(u32, Vec<(String, String)>)>>,
        }
        impl DurableStore for ScriptedStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_background_receipts(&self) -> Result<Vec<BackgroundReceipt>, StoreError> {
                Ok(self.available.lock().unwrap().clone())
            }
            fn confirm_background_receipts(
                &self,
                round: u32,
                deliveries: &[(String, String)],
            ) -> Result<(), StoreError> {
                let ids: BTreeSet<&str> = deliveries.iter().map(|(q, _)| q.as_str()).collect();
                self.available
                    .lock()
                    .unwrap()
                    .retain(|r| !ids.contains(r.queue_id.as_str()));
                self.confirmed
                    .lock()
                    .unwrap()
                    .push((round, deliveries.to_vec()));
                Ok(())
            }
        }

        struct ScriptedTools {
            store: Arc<ScriptedStore>,
            mid_receipt: BackgroundReceipt,
            polled_receipt: BackgroundReceipt,
            staged_polled: Mutex<HashMap<String, Vec<BackgroundReceipt>>>,
        }
        impl ToolPort for ScriptedTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
                if call.name == "work_step" {
                    // Simulate bg_a finishing while Round 1's tool runs.
                    self.store
                        .available
                        .lock()
                        .unwrap()
                        .push(self.mid_receipt.clone());
                    ToolRun::Finished {
                        output: "step1-ok".into(),
                        is_error: false,
                    }
                } else if call.name == "poll" {
                    // Simulate bg_b already in storage AND returned by `poll`.
                    self.store
                        .available
                        .lock()
                        .unwrap()
                        .push(self.polled_receipt.clone());
                    self.staged_polled
                        .lock()
                        .unwrap()
                        .insert(call.id.clone(), vec![self.polled_receipt.clone()]);
                    ToolRun::Finished {
                        output:
                            "== bg_bbbbbbbbbbbb (background command) ==\ncompleted:\n\npolled-ok"
                                .into(),
                        is_error: false,
                    }
                } else {
                    unreachable!("unexpected tool {}", call.name)
                }
            }
            fn take_polled_background_receipts(&self, call_id: &str) -> Vec<BackgroundReceipt> {
                self.staged_polled
                    .lock()
                    .unwrap()
                    .remove(call_id)
                    .unwrap_or_default()
            }
            fn discard_polled_background_receipts(&self) {
                self.staged_polled.lock().unwrap().clear();
            }
        }

        struct ScriptedProvider {
            calls: AtomicUsize,
            seen_requests: Mutex<Vec<Vec<Message>>>,
        }
        impl ProviderPort for ScriptedProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push(request.messages.iter().map(|m| (**m).clone()).collect());
                match n {
                    // Round 1: invoke work_step (causes bg_a to finish mid-turn).
                    0 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-work-1".into(),
                            name: "work_step".into(),
                            arguments: "{}".into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 10, "completion_tokens": 5}),
                        reasoning_blocks: Vec::new(),
                    },
                    // Round 2 attempt 1: transient stream cut -> must resend without duplicating bg_a.
                    1 => ProviderOutcome::Dropped {
                        detail: "transient cut".into(),
                        partial_text: String::new(),
                    },
                    // Round 2 resend (now round 3): sees bg_a injected once -> calls poll for bg_b.
                    2 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-poll-b".into(),
                            name: "poll".into(),
                            arguments: r#"{"id":"bg_bbbbbbbbbbbb"}"#.into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 20, "completion_tokens": 5}),
                        reasoning_blocks: Vec::new(),
                    },
                    // Round 4: sees poll tool result for bg_b (NOT a duplicate user message) -> finishes.
                    _ => {
                        on_item(StreamItem::Text("all done [END_TURN: done]".into()));
                        ProviderOutcome::Completed {
                            text: "all done [END_TURN: done]".into(),
                            tool_calls: Vec::new(),
                            finish_reason: "stop".into(),
                            usage: json!({"prompt_tokens": 30, "completion_tokens": 5}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                }
            }
        }

        let store = Arc::new(ScriptedStore {
            available: Mutex::new(Vec::new()),
            confirmed: Mutex::new(Vec::new()),
        });
        let tools = ScriptedTools {
            store: Arc::clone(&store),
            mid_receipt,
            polled_receipt,
            staged_polled: Mutex::new(HashMap::new()),
        };
        let provider = ScriptedProvider {
            calls: AtomicUsize::new(0),
            seen_requests: Mutex::new(Vec::new()),
        };
        let cfg = SessionConfig {
            task_id: "t-mid".into(),
            attempt_id: "a-mid".into(),
            turn_id: "turn-mid".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 2,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "start long task")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: store.as_ref(),
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(
            outcome.error_kind, None,
            "unexpected failure: {:?}",
            outcome.error_detail
        );
        assert!(
            store.available.lock().unwrap().is_empty(),
            "available={:?} confirmed={:?} requests={}",
            store.available.lock().unwrap(),
            store.confirmed.lock().unwrap(),
            provider.seen_requests.lock().unwrap().len(),
        );

        let requests = provider.seen_requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        // After StreamCut resend, bg_a must appear ONCE in request[2] (never duplicated).
        let bg_a_user_msgs = requests[2]
            .iter()
            .filter(|m| m.role == Role::User && m.content.contains("midturn-ok"))
            .count();
        assert_eq!(
            bg_a_user_msgs, 1,
            "resend must not duplicate bg_a injection"
        );
        // After `poll` delivered bg_b, request[3] must NOT inject a duplicate User message for bg_b.
        let bg_b_user_msgs = requests[3]
            .iter()
            .filter(|m| m.role == Role::User && m.content.contains("polled-ok"))
            .count();
        assert_eq!(
            bg_b_user_msgs, 0,
            "poll-delivered bg_b must NOT be re-injected as a User message"
        );
        assert!(
            requests[3]
                .iter()
                .any(|m| m.role == Role::Tool && m.content.contains("polled-ok")),
            "poll tool result must carry bg_b to the model"
        );

        // Confirmations: round 3 confirmed bg_a, round 4 confirmed bg_b.
        let confirmed = store.confirmed.lock().unwrap();
        assert_eq!(
            *confirmed,
            vec![
                (
                    3,
                    vec![(
                        "background:bg_aaaaaaaaaaaa".to_owned(),
                        "bg_aaaaaaaaaaaa".to_owned()
                    )]
                ),
                (
                    4,
                    vec![(
                        "background:bg_bbbbbbbbbbbb".to_owned(),
                        "bg_bbbbbbbbbbbb".to_owned()
                    )]
                ),
            ]
        );
        let inject_events: Vec<Value> = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "background_command_inject")
            .cloned()
            .collect();
        assert_eq!(inject_events.len(), 2, "{inject_events:?}");
        assert_eq!(inject_events[0]["roundNum"], 3);
        assert_eq!(inject_events[1]["roundNum"], 4);
    }

    #[test]
    fn parse_compiled_ledger_messages_preserves_bg_receipt_ids_on_user_and_tool_messages() {
        let mut user_bg = Message::text(
            Role::User,
            "<background-command id=\"bg_1\">ok</background-command>",
        );
        user_bg.bg_receipt_ids.push("background:bg_1".into());
        let mut tool_bg = Message::tool_result("call-poll-99", "== bg_2 ==\ncompleted");
        tool_bg.bg_receipt_ids.push("background:bg_2".into());
        let history = vec![Arc::new(user_bg.clone()), Arc::new(tool_bg.clone())];
        let compiled = vec![
            json!({
                "kind": "user",
                "content": format!("{}\n\n<recalled_archive_evidence>x</recalled_archive_evidence>", user_bg.content),
            }),
            json!({
                "kind": "tool_result",
                "tool_call_id": "call-poll-99",
                "content": "== bg_2 ==\ncompleted",
            }),
        ];
        let parsed = messages_from_compiled_view(&compiled, &history);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].bg_receipt_ids, vec!["background:bg_1"]);
        assert_eq!(parsed[1].bg_receipt_ids, vec!["background:bg_2"]);
    }

    #[test]
    fn ledger_span_recovers_tool_name_and_arguments_during_bootstrap_backfill() {
        struct DummyProvider;
        impl ProviderPort for DummyProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                unreachable!()
            }
        }
        struct DummyTools;
        impl ToolPort for DummyTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                unreachable!()
            }
        }
        struct DummyStore;
        impl DurableStore for DummyStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }
        let cfg = SessionConfig {
            task_id: "t".into(),
            attempt_id: "a".into(),
            turn_id: "u".into(),
            owner_user_id: 1,
            primary_model: "m".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let provider = DummyProvider;
        let tools = DummyTools;
        let store = DummyStore;
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let ports = Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        };
        let runtime = RuntimeOptions::default();
        let cancel = CancelToken::new();
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls = vec![ToolCall {
            id: "hist-call-1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"src/lib.rs"}"#.into(),
        }];
        let tool_msg = Message::tool_result("hist-call-1", "fn main() {}");
        let state = Loop {
            config: &cfg,
            ports: &ports,
            runtime: &runtime,
            cancel: &cancel,
            emitter: Emitter::new("t", "a"),
            fallback: FallbackState::new("m", ""),
            active_context_budget: runtime.context_budget.clone(),
            ledger: SteerLedger::default(),
            settlement: TurnSettlement::new(),
            pending_events: Vec::new(),
            request_messages: None,
            cached_ledger_watermark: None,
            ledger_last_msg_is_l0: false,
            ledger_unmarked_tail: None,
            checkpoint_cache: CheckpointMessageCache::new(),
            history: vec![Arc::new(assistant), Arc::new(tool_msg.clone())],
            prior_turn_tool_count: 0,
            prior_turn_tool_call_ids: std::collections::HashSet::new(),
            turn_retries: 0,
            stall_nudges: 0,
            live_text: String::new(),
            live_thinking: String::new(),
            committed_content: String::new(),
            committed_thinking: String::new(),
            stream_deltas_discarded: false,
            skip_next_checkpoint: false,
            last_clean_checkpoint_tool_rounds: None,
            deadline_usage_unconfirmed: false,
            interrupted_usage_unconfirmed: false,
            tool_limit: None,
            admitted_tool_calls: 0,
            next_tool_round_num: 1,
            last_request_round: 1,
            bounded_tool_receipt_error: None,
            tool_settlement_error: None,
            tool_call_meta: HashMap::new(),
            tool_outcome_order: Vec::new(),
            tool_call_fingerprints: Vec::new(),
            consecutive_repetition_aborts: 0,
            consecutive_empty_length_recoveries: 0,
            bg_ledger:
                super::super::tools::command_background_wake::BackgroundReceiptLedger::default(),
            trace: SessionOutcome {
                kind: TerminalKind::Error,
                terminal_committed: false,
                settlement_error: None,
                pending_terminal: None,
                pending_steer_acks: Vec::new(),
                pending_steer_requeues: Vec::new(),
                pending_background_acks: Vec::new(),
                control_errors: Vec::new(),
                finish_reason: None,
                content: String::new(),
                end_turn_reason: None,
                silent: false,
                error_kind: None,
                error_detail: None,
                request_count: 0,
                requests: Vec::new(),
                tools: Vec::new(),
                fallbacks: Vec::new(),
                billing_labels: Vec::new(),
                usage_rounds: Vec::new(),
                usage_totals: TurnUsageTotals::default(),
                events: Vec::new(),
                messages: Vec::new(),
            },
        };
        let span = state.ledger_span(&tool_msg);
        assert_eq!(span["tool_name"], "read_file");
        assert_eq!(span["tool_arguments_json"], r#"{"path":"src/lib.rs"}"#);
    }

    #[test]
    fn pending_event_write_failure_retains_events_and_returns_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlakyEventStore {
            fail: AtomicBool,
        }
        impl DurableStore for FlakyEventStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                if self.fail.load(Ordering::SeqCst) {
                    Err(StoreError {
                        code: "storage_unavailable".into(),
                        message: "pending event write failed".into(),
                        transient: false,
                        not_dispatched: false,
                    })
                } else {
                    Ok(())
                }
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }
        struct DummyProvider;
        impl ProviderPort for DummyProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                unreachable!()
            }
        }
        struct DummyTools;
        impl ToolPort for DummyTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                unreachable!()
            }
        }

        let cfg = SessionConfig {
            task_id: "t".into(),
            attempt_id: "a".into(),
            turn_id: "u".into(),
            owner_user_id: 1,
            primary_model: "m".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let provider = DummyProvider;
        let tools = DummyTools;
        let store = FlakyEventStore {
            fail: AtomicBool::new(true),
        };
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let ports = Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        };
        let runtime = RuntimeOptions::default();
        let cancel = CancelToken::new();
        let events = vec![
            json!({"type": "round_start", "roundNum": 1}),
            json!({"type": "delta", "content": "hello"}),
        ];
        let mut state = Loop {
            config: &cfg,
            ports: &ports,
            runtime: &runtime,
            cancel: &cancel,
            emitter: Emitter::new("t", "a"),
            fallback: FallbackState::new("m", ""),
            active_context_budget: runtime.context_budget.clone(),
            ledger: SteerLedger::default(),
            settlement: TurnSettlement::new(),
            pending_events: events.clone(),
            request_messages: None,
            cached_ledger_watermark: None,
            ledger_last_msg_is_l0: false,
            ledger_unmarked_tail: None,
            checkpoint_cache: CheckpointMessageCache::new(),
            history: Vec::new(),
            prior_turn_tool_count: 0,
            prior_turn_tool_call_ids: std::collections::HashSet::new(),
            turn_retries: 0,
            stall_nudges: 0,
            live_text: String::new(),
            live_thinking: String::new(),
            committed_content: String::new(),
            committed_thinking: String::new(),
            stream_deltas_discarded: false,
            skip_next_checkpoint: false,
            last_clean_checkpoint_tool_rounds: None,
            deadline_usage_unconfirmed: false,
            interrupted_usage_unconfirmed: false,
            tool_limit: None,
            admitted_tool_calls: 0,
            next_tool_round_num: 1,
            last_request_round: 1,
            bounded_tool_receipt_error: None,
            tool_settlement_error: None,
            tool_call_meta: HashMap::new(),
            tool_outcome_order: Vec::new(),
            tool_call_fingerprints: Vec::new(),
            consecutive_repetition_aborts: 0,
            consecutive_empty_length_recoveries: 0,
            bg_ledger:
                super::super::tools::command_background_wake::BackgroundReceiptLedger::default(),
            trace: SessionOutcome {
                kind: TerminalKind::Error,
                terminal_committed: false,
                settlement_error: None,
                pending_terminal: None,
                pending_steer_acks: Vec::new(),
                pending_steer_requeues: Vec::new(),
                pending_background_acks: Vec::new(),
                control_errors: Vec::new(),
                finish_reason: None,
                content: String::new(),
                end_turn_reason: None,
                silent: false,
                error_kind: None,
                error_detail: None,
                request_count: 0,
                requests: Vec::new(),
                tools: Vec::new(),
                fallbacks: Vec::new(),
                billing_labels: Vec::new(),
                usage_rounds: Vec::new(),
                usage_totals: TurnUsageTotals::default(),
                events: Vec::new(),
                messages: Vec::new(),
            },
        };

        let error = state.commit_pending_events().unwrap_err();
        assert_eq!(error.code, "storage_unavailable");
        assert_eq!(
            state.pending_events, events,
            "failed pending-event write must restore the batch in order"
        );
        assert!(
            sink.0.lock().unwrap().is_empty(),
            "failed pending-event write must not publish"
        );
        assert!(state.stream_deltas_discarded);

        // Success path is unchanged: commit clears pending and publishes in order.
        store.fail.store(false, Ordering::SeqCst);
        state.stream_deltas_discarded = false;
        state.commit_pending_events().unwrap();
        assert!(state.pending_events.is_empty());
        assert_eq!(*sink.0.lock().unwrap(), events);
        assert_eq!(state.committed_content, "hello");
    }

    #[test]
    fn partition_causal_waves_coalesces_readonly_mcp_and_splits_on_mutating() {
        struct McpHintPort;
        impl ToolPort for McpHintPort {
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "ok".into(),
                    is_error: false,
                }
            }
            fn effect_class(&self, name: &str) -> EffectClass {
                if name.starts_with("mcp__docs__read_") {
                    EffectClass::ReadOnly
                } else {
                    EffectClass::Mutating
                }
            }
        }

        let calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "mcp__docs__read_a".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "mcp__docs__read_b".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c3".into(),
                name: "mcp__docs__read_c".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c4".into(),
                name: "mcp__docs__write_d".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "c5".into(),
                name: "mcp__docs__read_e".into(),
                arguments: "{}".into(),
            },
        ];
        let admitted: Vec<AdmittedCall<'_>> = (0..calls.len())
            .map(|idx| {
                (
                    idx,
                    ExecutionEffect {
                        operation_id: format!("op-{idx}"),
                        state: crate::engine::tool_effect::EffectState::Entered,
                        recovery: RecoveryPolicy::ReadOnly,
                        scope: EffectScope::Process,
                        reconciliation: None,
                        inspection: None,
                    },
                    None,
                )
            })
            .collect();
        let waves = partition_causal_waves(admitted, &calls, &McpHintPort).unwrap();
        assert_eq!(
            waves.len(),
            3,
            "expected [3 parallel RO MCP, 1 mutating MCP, 1 RO MCP], got {} waves",
            waves.len()
        );
        assert_eq!(waves[0].len(), 3);
        assert_eq!(waves[1].len(), 1);
        assert_eq!(calls[waves[1][0].0].name, "mcp__docs__write_d");
        assert_eq!(waves[2].len(), 1);
        assert_eq!(calls[waves[2][0].0].name, "mcp__docs__read_e");
    }

    #[test]
    fn system_turn_context_is_retained_as_ordered_meta_prefix_across_turns() {
        use std::sync::Mutex;

        use crate::engine::memory_store::MemoryStore;
        use crate::engine::ports::NullEventSink;
        use crate::engine::redaction::ExactValueRedactor;

        struct RecordingProvider {
            seen_requests: Mutex<Vec<Vec<Arc<Message>>>>,
            reply: String,
        }
        impl ProviderPort for RecordingProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push(request.messages.clone());
                on_item(StreamItem::Text(self.reply.clone()));
                ProviderOutcome::Completed {
                    text: self.reply.clone(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: Value::Null,
                    reasoning_blocks: Vec::new(),
                }
            }
        }
        pub(super) struct NoopTools;
        impl ToolPort for NoopTools {
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "ok".into(),
                    is_error: false,
                }
            }
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
        }

        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "u1".into(),
            owner_user_id: 1,
            primary_model: "mock-model".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };

        // Turn 1: initial messages contain a Layer-4 `<system_turn_context>` meta message
        // plus two leading system messages to also verify single-canonical-system consolidation.
        let mut meta_ctx = Message::text(
            Role::User,
            "<system_turn_context authority=\"passive_reference_only\">\nTURN1_EPHEMERAL_MARKER\n</system_turn_context>",
        );
        meta_ctx.is_meta = true;
        let initial_turn1 = vec![
            Message::text(Role::System, "Base prompt."),
            Message::text(Role::System, "Static workspace rules."),
            meta_ctx,
            Message::text(Role::User, "Hello turn 1"),
        ];

        let provider1 = RecordingProvider {
            seen_requests: Mutex::new(Vec::new()),
            reply: "Reply 1".into(),
        };
        let store1 = MemoryStore::default();
        let sink1 = NullEventSink;
        let redactor = ExactValueRedactor::default();
        let ports1 = Ports {
            provider: &provider1,
            tools: &NoopTools,
            store: &store1,
            sink: &sink1,
            redactor: &redactor,
            pause: &|_| {},
        };
        let cancel = CancelToken::new();
        let out1 = run(&cfg, initial_turn1, &ports1, &cancel);
        assert_eq!(out1.kind, TerminalKind::Done);

        // 1. Provider request on Turn 1 DID receive consolidated single System message AND `<system_turn_context>`.
        let reqs1 = provider1.seen_requests.lock().unwrap();
        assert_eq!(reqs1.len(), 1);
        let sys_count = reqs1[0].iter().filter(|m| m.role == Role::System).count();
        assert_eq!(
            sys_count, 1,
            "leading Role::System messages must consolidate into ONE canonical system message"
        );
        assert!(
            reqs1[0]
                .iter()
                .any(|m| m.content.contains("TURN1_EPHEMERAL_MARKER") && m.is_meta),
            "Turn 1 provider request must include <system_turn_context> as meta"
        );

        // 2. Turn 1 durable outcome keeps the exact sent prefix including the meta turn context,
        // so Turn 2 can replay it byte-identically for KV-cache continuity.
        assert!(
            out1.messages
                .iter()
                .any(|m| m.content.contains("TURN1_EPHEMERAL_MARKER") && m.is_meta),
            "sent <system_turn_context> must remain in ordered history: {:?}",
            out1.messages
        );
        let turn1_sent: Vec<(String, String, bool)> = reqs1[0]
            .iter()
            .map(|m| (m.role.as_str().to_owned(), m.content.clone(), m.is_meta))
            .collect();

        // 3. Turn 2 replays Turn 1's ordered messages verbatim, appending a fresh turn context
        // before the new user message; Turn 1's sent prefix must remain a strict prefix.
        let mut initial_turn2 = out1.messages.clone();
        let mut fresh_ctx = Message::text(
            Role::User,
            "<system_turn_context authority=\"passive_reference_only\">\nTURN2_FRESH_MARKER\n</system_turn_context>",
        );
        fresh_ctx.is_meta = true;
        initial_turn2.push(fresh_ctx);
        initial_turn2.push(Message::text(Role::User, "Hello turn 2"));
        let provider2 = RecordingProvider {
            seen_requests: Mutex::new(Vec::new()),
            reply: "Reply 2".into(),
        };
        let store2 = MemoryStore::default();
        let ports2 = Ports {
            provider: &provider2,
            tools: &NoopTools,
            store: &store2,
            sink: &sink1,
            redactor: &redactor,
            pause: &|_| {},
        };
        let out2 = run(&cfg, initial_turn2, &ports2, &cancel);
        assert_eq!(out2.kind, TerminalKind::Done);
        let reqs2 = provider2.seen_requests.lock().unwrap();
        let turn2_sent: Vec<(String, String, bool)> = reqs2[0]
            .iter()
            .map(|m| (m.role.as_str().to_owned(), m.content.clone(), m.is_meta))
            .collect();
        assert!(
            turn2_sent.len() > turn1_sent.len()
                && turn2_sent[..turn1_sent.len()] == turn1_sent[..],
            "Turn 1 sent prefix must remain unchanged at Turn 2 for KV-cache reuse:\nTurn1={turn1_sent:?}\nTurn2={turn2_sent:?}"
        );
        assert!(
            reqs2[0]
                .iter()
                .any(|m| m.content.contains("TURN1_EPHEMERAL_MARKER") && m.is_meta),
            "Turn 2 must replay Turn 1's <system_turn_context> verbatim"
        );
        assert!(
            reqs2[0]
                .iter()
                .any(|m| m.content.contains("TURN2_FRESH_MARKER") && m.is_meta),
            "Turn 2 must still include the fresh <system_turn_context>"
        );
    }

    #[test]
    fn speculative_readonly_runs_in_parallel_with_non_intercepting_hook_and_respects_intercepting_hook(
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        struct MutatingOnlyHook {
            after_count: AtomicUsize,
            rounds_count: AtomicUsize,
        }
        impl HarnessHook for MutatingOnlyHook {
            // Default `intercepts_readonly_speculation() == false`.
            fn after_tool(
                &self,
                _round: u32,
                _call: &ToolCall,
                _result: &str,
                _is_error: bool,
                _cancel: &CancelToken,
            ) -> Option<String> {
                self.after_count.fetch_add(1, Ordering::SeqCst);
                None
            }
            fn on_round_complete(
                &self,
                _round: u32,
                _model: &str,
                _tool_call_count: usize,
                _finish_reason: &str,
            ) {
                self.rounds_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        struct BlockingReadOnlyHook;
        impl HarnessHook for BlockingReadOnlyHook {
            fn intercepts_readonly_speculation(&self) -> bool {
                true
            }
            fn before_tool(
                &self,
                _round: u32,
                call: &ToolCall,
                _cancel: &CancelToken,
            ) -> HookDecision {
                if call.name == "blocked_read" {
                    HookDecision::Refuse {
                        reason: "blocked by readonly-intercepting hook".into(),
                    }
                } else {
                    HookDecision::Continue
                }
            }
        }

        struct SpeculativeProbeTools {
            started: Arc<(Mutex<usize>, Condvar)>,
            runs: AtomicUsize,
        }
        impl ToolPort for SpeculativeProbeTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                self.runs.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*self.started;
                let mut count = lock.lock().unwrap();
                *count += 1;
                cv.notify_all();
                ToolRun::Finished {
                    output: format!("ok:{}", call.id),
                    is_error: false,
                }
            }
        }

        struct StreamingWaitProvider {
            round: AtomicUsize,
            started: Arc<(Mutex<usize>, Condvar)>,
            observed_spec_during_stream: AtomicBool,
            call_names: Vec<String>,
        }
        impl ProviderPort for StreamingWaitProvider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let r = self.round.fetch_add(1, Ordering::SeqCst);
                if r == 0 {
                    let calls: Vec<ToolCall> = self
                        .call_names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| ToolCall {
                            id: format!("spec_{i}"),
                            name: name.clone(),
                            arguments: "{}".into(),
                        })
                        .collect();
                    for call in &calls {
                        on_item(StreamItem::ToolCall(call.clone()));
                    }
                    // Wait briefly while still inside the provider stream to prove
                    // speculative read-only execution started BEFORE stream completion.
                    let (lock, cv) = &*self.started;
                    let guard = lock.lock().unwrap();
                    let (guard, _) = cv
                        .wait_timeout_while(guard, Duration::from_millis(500), |c| *c < calls.len())
                        .unwrap();
                    if *guard == calls.len() {
                        self.observed_spec_during_stream
                            .store(true, Ordering::SeqCst);
                    }
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: calls,
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "done".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-spec-hook".into(),
            attempt_id: "a-spec-hook".into(),
            turn_id: "turn-spec-hook".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let cancel = CancelToken::new();

        // Case 1: Non-intercepting hook preserves streaming speculative read-only parallelism.
        let started1 = Arc::new((Mutex::new(0usize), Condvar::new()));
        let tools1 = SpeculativeProbeTools {
            started: Arc::clone(&started1),
            runs: AtomicUsize::new(0),
        };
        let provider1 = StreamingWaitProvider {
            round: AtomicUsize::new(0),
            started: Arc::clone(&started1),
            observed_spec_during_stream: AtomicBool::new(false),
            call_names: vec!["read_file".into(), "glob".into()],
        };
        let hook1 = Arc::new(MutatingOnlyHook {
            after_count: AtomicUsize::new(0),
            rounds_count: AtomicUsize::new(0),
        });
        let store1 = super::super::memory_store::MemoryStore::default();
        let sink1 = super::super::ports::NullEventSink;
        let ports1 = Ports {
            provider: &provider1,
            tools: &tools1,
            store: &store1,
            sink: &sink1,
            redactor: &redactor,
            pause: &|_| {},
        };
        let rt1 = RuntimeOptions {
            enable_streaming_tool_exec: true,
            ..Default::default()
        }
        .with_hook(Arc::clone(&hook1) as Arc<dyn HarnessHook>);
        let out1 = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "inspect")],
            String::new(),
            &ports1,
            &rt1,
            &cancel,
        );
        assert_eq!(out1.kind, TerminalKind::Done);
        assert!(
            provider1.observed_spec_during_stream.load(Ordering::SeqCst),
            "read-only tools must execute speculatively during streaming with non-intercepting hook attached"
        );
        assert_eq!(
            tools1.runs.load(Ordering::SeqCst),
            2,
            "speculatively pre-executed calls must be reused without double execution"
        );
        assert_eq!(hook1.after_count.load(Ordering::SeqCst), 2);
        assert_eq!(hook1.rounds_count.load(Ordering::SeqCst), 2);

        // Case 2: Hook returning `intercepts_readonly_speculation() == true` disables speculation
        // so refused read-only tools never execute before `before_tool`.
        let started2 = Arc::new((Mutex::new(0usize), Condvar::new()));
        let tools2 = SpeculativeProbeTools {
            started: Arc::clone(&started2),
            runs: AtomicUsize::new(0),
        };
        let provider2 = StreamingWaitProvider {
            round: AtomicUsize::new(0),
            started: Arc::clone(&started2),
            observed_spec_during_stream: AtomicBool::new(false),
            call_names: vec!["blocked_read".into()],
        };
        let store2 = super::super::memory_store::MemoryStore::default();
        let ports2 = Ports {
            provider: &provider2,
            tools: &tools2,
            store: &store2,
            sink: &sink1,
            redactor: &redactor,
            pause: &|_| {},
        };
        let rt2 = RuntimeOptions {
            enable_streaming_tool_exec: true,
            ..Default::default()
        }
        .with_hook(Arc::new(BlockingReadOnlyHook));
        let out2 = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "blocked")],
            String::new(),
            &ports2,
            &rt2,
            &cancel,
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert!(
            !provider2.observed_spec_during_stream.load(Ordering::SeqCst),
            "readonly-intercepting hook must disable speculative execution"
        );
        assert_eq!(
            tools2.runs.load(Ordering::SeqCst),
            0,
            "refused read-only tool must never enter execution"
        );
    }

    #[test]
    fn session_injects_failing_cycle_recovery_suffix_and_skips_on_valid_progress() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CycleProvider {
            step: AtomicUsize,
            seen_tool_results: Mutex<Vec<String>>,
            script: Vec<Vec<ToolCall>>,
        }
        impl ProviderPort for CycleProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if let Some(tool_idx) = request.messages.iter().rposition(|m| m.role == Role::Tool)
                {
                    let mut combined = request.messages[tool_idx].content.clone();
                    assert!(
                        !combined.contains("REPEATED FAILING CALL DETECTED")
                            && !combined.contains("FAILING TOOL CYCLE DETECTED"),
                        "raw Role::Tool result must stay free of recovery suffix: {combined}"
                    );
                    if let Some(meta) = request.messages.get(tool_idx + 1) {
                        if meta.role == Role::User && meta.is_meta {
                            combined.push('\n');
                            combined.push_str(&meta.content);
                        }
                    }
                    self.seen_tool_results.lock().unwrap().push(combined);
                }
                let idx = self.step.fetch_add(1, Ordering::SeqCst);
                if let Some(calls) = self.script.get(idx) {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: calls.clone(),
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "recovered [END_TURN: done]".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        struct ScriptedToolPort;
        impl ToolPort for ScriptedToolPort {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                if call.name == "edit_file" {
                    ToolRun::Finished {
                        output: "applied 1 replacement".into(),
                        is_error: false,
                    }
                } else {
                    ToolRun::Finished {
                        output: "exit 1: assertion failed".into(),
                        is_error: true,
                    }
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-cycle".into(),
            attempt_id: "a-cycle".into(),
            turn_id: "turn-cycle".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();

        // 1. Repeated identical failing call (with reordered JSON keys) triggers recovery suffix.
        let p_cycle = CycleProvider {
            step: AtomicUsize::new(0),
            seen_tool_results: Mutex::new(Vec::new()),
            script: vec![
                vec![ToolCall {
                    id: "c1".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"pytest","cwd":"."}"#.into(),
                }],
                vec![ToolCall {
                    id: "c2".into(),
                    name: "run_command".into(),
                    arguments: r#"{"cwd":".","command":"pytest"}"#.into(),
                }],
            ],
        };
        let store1 = super::super::memory_store::MemoryStore::default();
        let out1 = run(
            &cfg,
            vec![Message::text(Role::User, "fix tests")],
            &Ports {
                provider: &p_cycle,
                tools: &ScriptedToolPort,
                store: &store1,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out1.kind, TerminalKind::Done);
        let seen1 = p_cycle.seen_tool_results.lock().unwrap();
        assert_eq!(seen1.len(), 2);
        assert!(
            !seen1[0].contains("REPEATED FAILING CALL DETECTED"),
            "first failure must not trigger cycle suffix: {}",
            seen1[0]
        );
        assert!(
            seen1[1].contains("REPEATED FAILING CALL DETECTED"),
            "second identical failure must inject recovery suffix: {}",
            seen1[1]
        );

        // 2. Intervening successful `edit_file` between identical failing `run_command`s does NOT trigger.
        let p_progress = CycleProvider {
            step: AtomicUsize::new(0),
            seen_tool_results: Mutex::new(Vec::new()),
            script: vec![
                vec![ToolCall {
                    id: "p1".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"pytest"}"#.into(),
                }],
                vec![ToolCall {
                    id: "p2".into(),
                    name: "edit_file".into(),
                    arguments: r#"{"path":"a.py","target":"x","replacement":"y"}"#.into(),
                }],
                vec![ToolCall {
                    id: "p3".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"pytest"}"#.into(),
                }],
            ],
        };
        let store2 = super::super::memory_store::MemoryStore::default();
        let out2 = run(
            &cfg,
            vec![Message::text(Role::User, "fix tests")],
            &Ports {
                provider: &p_progress,
                tools: &ScriptedToolPort,
                store: &store2,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert!(
            p_progress
                .seen_tool_results
                .lock()
                .unwrap()
                .iter()
                .all(|msg| !msg.contains("REPEATED FAILING CALL DETECTED")
                    && !msg.contains("FAILING TOOL CYCLE DETECTED")),
            "valid edit-retest progress must never trigger failing-cycle suffix"
        );
    }

    #[test]
    fn session_recovers_from_mid_stream_degenerate_repetition_abort_on_next_round() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RepetitionProvider {
            step: AtomicUsize,
            always_repeat: bool,
            seen_recovery_prompt: Mutex<bool>,
        }
        impl ProviderPort for RepetitionProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let s = self.step.fetch_add(1, Ordering::SeqCst);
                if request
                    .messages
                    .iter()
                    .any(|m| m.content.contains("REPETITIVE OUTPUT DETECTED"))
                {
                    *self.seen_recovery_prompt.lock().unwrap() = true;
                }
                if s == 0 || self.always_repeat {
                    on_item(StreamItem::Thinking("Wait, let me check. ".repeat(10)));
                    ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: format!(
                            "{}: channel=thinking period_bytes=20 repetitions=52 span_bytes=1040",
                            super::super::provider_wire::DEGENERATE_REPETITION_PREFIX
                        ),
                    }
                } else {
                    on_item(StreamItem::Text("Recovered cleanly.".into()));
                    ProviderOutcome::Completed {
                        text: "Recovered cleanly.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        pub(super) struct NoopTools;
        impl ToolPort for NoopTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: String::new(),
                    is_error: false,
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-rep".into(),
            attempt_id: "a-rep".into(),
            turn_id: "turn-rep".into(),
            owner_user_id: 1,
            primary_model: "deepseek-v4.1-flash".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();

        // 1. Single mid-stream degenerate repetition recovers cleanly on the next round.
        let p_recover = RepetitionProvider {
            step: AtomicUsize::new(0),
            always_repeat: false,
            seen_recovery_prompt: Mutex::new(false),
        };
        let store1 = super::super::memory_store::MemoryStore::default();
        let out1 = run(
            &cfg,
            vec![Message::text(Role::User, "solve")],
            &Ports {
                provider: &p_recover,
                tools: &NoopTools,
                store: &store1,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out1.kind, TerminalKind::Done);
        assert_eq!(out1.content, "Recovered cleanly.");
        assert!(*p_recover.seen_recovery_prompt.lock().unwrap());
        assert!(out1
            .events
            .iter()
            .any(|e| e["type"] == "round_end" && e["reason"] == "degenerate_repetition"));

        // 2. Back-to-back degenerate repetition aborts settle cleanly instead of infinite looping.
        let p_stuck = RepetitionProvider {
            step: AtomicUsize::new(0),
            always_repeat: true,
            seen_recovery_prompt: Mutex::new(false),
        };
        let store2 = super::super::memory_store::MemoryStore::default();
        let out2 = run(
            &cfg,
            vec![Message::text(Role::User, "solve")],
            &Ports {
                provider: &p_stuck,
                tools: &NoopTools,
                store: &store2,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert_eq!(out2.finish_reason.as_deref(), Some("error"));
        assert_eq!(out2.error_kind.as_deref(), Some("degenerate_repetition"));
        assert_eq!(out2.request_count, 2);
    }

    #[test]
    fn session_does_not_resend_delivery_unknown_even_with_default_retry_and_fallback_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DeliveryUnknownProvider {
            calls: AtomicUsize,
        }
        impl ProviderPort for DeliveryUnknownProvider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                on_item(StreamItem::Text("partial-before-drop".into()));
                ProviderOutcome::Dropped {
                    partial_text: "partial-before-drop".into(),
                    detail: super::super::provider_wire::delivery_unknown_outcome_detail(
                        "response head failed: connection reset",
                    ),
                }
            }
        }

        struct NoopTools;
        impl ToolPort for NoopTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: String::new(),
                    is_error: false,
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-delivery-unknown".into(),
            attempt_id: "a-delivery-unknown".into(),
            turn_id: "turn-delivery-unknown".into(),
            owner_user_id: 1,
            primary_model: "deepseek-v4.1-flash".into(),
            fallback_model: Some("fallback-model".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let provider = DeliveryUnknownProvider {
            calls: AtomicUsize::new(0),
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();
        let store = super::super::memory_store::MemoryStore::default();
        let outcome = run(
            &cfg,
            vec![Message::text(Role::User, "solve")],
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("error"));
        assert_eq!(outcome.error_kind.as_deref(), Some("delivery_unknown"));
        assert!(
            outcome
                .error_detail
                .as_deref()
                .unwrap_or_default()
                .contains("Provider request delivery is unknown. Automatic replay stopped."),
            "settled detail must state delivery ambiguity: {:?}",
            outcome.error_detail
        );
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            1,
            "session must never resend a delivery-unknown POST"
        );
        assert_eq!(outcome.request_count, 1);
        assert!(
            outcome
                .events
                .iter()
                .all(|event| event["type"] != "model_fallback"
                    && event["type"] != "retry_reset"
                    && !(event["type"] == "round_end" && event["reason"] == "resend")),
            "no fallback, whole-turn retry, or resend may follow delivery-unknown: {:?}",
            outcome.events
        );
    }

    #[test]
    fn session_recovers_from_empty_length_truncation_preserving_prefix_stability() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct EmptyLengthProvider {
            step: AtomicUsize,
            always_empty_length: bool,
            request_prefixes: Mutex<Vec<Vec<(Role, String)>>>,
        }
        impl ProviderPort for EmptyLengthProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let snap: Vec<(Role, String)> = request
                    .messages
                    .iter()
                    .map(|m| (m.role, m.content.clone()))
                    .collect();
                self.request_prefixes.lock().unwrap().push(snap);
                let s = self.step.fetch_add(1, Ordering::SeqCst);
                if s == 0 || self.always_empty_length {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: Vec::new(),
                        finish_reason: "length".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    on_item(StreamItem::Text("Completed after length recovery.".into()));
                    ProviderOutcome::Completed {
                        text: "Completed after length recovery.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        pub(super) struct NoopTools;
        impl ToolPort for NoopTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: String::new(),
                    is_error: false,
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-len".into(),
            attempt_id: "a-len".into(),
            turn_id: "turn-len".into(),
            owner_user_id: 1,
            primary_model: "muse-ember-1.1".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();

        // 1. Single empty `finish_reason == "length"` recovers once and preserves 100% prefix stability.
        let p_recover = EmptyLengthProvider {
            step: AtomicUsize::new(0),
            always_empty_length: false,
            request_prefixes: Mutex::new(Vec::new()),
        };
        let store1 = super::super::memory_store::MemoryStore::default();
        let out1 = run(
            &cfg,
            vec![
                Message::text(Role::System, "minimal system prompt"),
                Message::text(Role::User, "build filter"),
            ],
            &Ports {
                provider: &p_recover,
                tools: &NoopTools,
                store: &store1,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out1.kind, TerminalKind::Done);
        assert_eq!(out1.content, "Completed after length recovery.");
        assert_eq!(out1.request_count, 2);
        assert!(out1
            .events
            .iter()
            .any(|e| e["type"] == "round_end" && e["reason"] == "empty_length_truncation"));
        let prefixes = p_recover.request_prefixes.lock().unwrap();
        assert_eq!(prefixes.len(), 2);
        assert_eq!(
            prefixes[0],
            prefixes[1][..prefixes[0].len()],
            "recovery must strictly append without mutating prior messages (100% KV-cache prefix stability)"
        );
        assert!(prefixes[1]
            .last()
            .is_some_and(|(role, content)| *role == Role::User
                && content.contains("RESPONSE TRUNCATED AT MAX_TOKENS BEFORE ACTION")));

        // 2. Back-to-back empty `finish_reason == "length"` settles cleanly without infinite looping.
        let p_stuck = EmptyLengthProvider {
            step: AtomicUsize::new(0),
            always_empty_length: true,
            request_prefixes: Mutex::new(Vec::new()),
        };
        let store2 = super::super::memory_store::MemoryStore::default();
        let out2 = run(
            &cfg,
            vec![Message::text(Role::User, "build filter")],
            &Ports {
                provider: &p_stuck,
                tools: &NoopTools,
                store: &store2,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert_eq!(out2.finish_reason.as_deref(), Some("length"));
        assert_eq!(out2.request_count, 2);
    }

    #[test]
    fn session_detects_same_error_stall_redundant_cycle_and_command_timeout_preserving_prefix() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ScriptedProvider {
            step: AtomicUsize,
            script: Vec<Vec<ToolCall>>,
            seen_requests: Mutex<Vec<Vec<(Role, String)>>>,
        }
        impl ProviderPort for ScriptedProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let snap: Vec<(Role, String)> = request
                    .messages
                    .iter()
                    .map(|m| (m.role, m.content.clone()))
                    .collect();
                self.seen_requests.lock().unwrap().push(snap);
                let s = self.step.fetch_add(1, Ordering::SeqCst);
                if let Some(calls) = self.script.get(s) {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: calls.clone(),
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    on_item(StreamItem::Text("Done.".into()));
                    ProviderOutcome::Completed {
                        text: "Done.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        struct ScriptedTools;
        impl ToolPort for ScriptedTools {
            fn effect_class(&self, name: &str) -> EffectClass {
                if name == "read_file" {
                    EffectClass::ReadOnly
                } else {
                    EffectClass::Mutating
                }
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                if call.arguments.contains("pip install") {
                    ToolRun::Finished {
                        output: "[Command timed out]\n[Terminated by signal 15]".into(),
                        is_error: true,
                    }
                } else if call.name == "run_command" {
                    ToolRun::Finished {
                        output: "same_probe_output\n".into(),
                        is_error: false,
                    }
                } else {
                    ToolRun::Finished {
                        output: "applied 1 replacement".into(),
                        is_error: false,
                    }
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-stall".into(),
            attempt_id: "a-stall".into(),
            turn_id: "turn-stall".into(),
            owner_user_id: 1,
            primary_model: "muse-ember-1.1".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();

        // Sequence:
        // R1: pip install a b -> timeout (COMMAND TIMED OUT hint)
        // R2: pip install b a -> identical timeout output (REPEATED IDENTICAL ERROR + COMMAND TIMED OUT)
        // R3: probe -> ok
        // R4: same probe -> identical ok output (REDUNDANT TOOL CALL DETECTED)
        let provider = ScriptedProvider {
            step: AtomicUsize::new(0),
            script: vec![
                vec![ToolCall {
                    id: "c1".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"pip install a b"}"#.into(),
                }],
                vec![ToolCall {
                    id: "c2".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"pip install b a"}"#.into(),
                }],
                vec![ToolCall {
                    id: "c3".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"python3 probe.py"}"#.into(),
                }],
                vec![ToolCall {
                    id: "c4".into(),
                    name: "run_command".into(),
                    arguments: r#"{"command":"python3 probe.py"}"#.into(),
                }],
            ],
            seen_requests: Mutex::new(Vec::new()),
        };
        let store = super::super::memory_store::MemoryStore::default();
        let out = run(
            &cfg,
            vec![
                Message::text(Role::System, "minimal system prompt"),
                Message::text(Role::User, "solve"),
            ],
            &Ports {
                provider: &provider,
                tools: &ScriptedTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out.kind, TerminalKind::Done);

        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 5);
        // Verify 100% byte-strict prefix stability across every follow-up round.
        for pair in reqs.windows(2) {
            assert_eq!(
                pair[0],
                pair[1][..pair[0].len()],
                "every follow-up request must preserve prior messages byte-for-byte"
            );
        }
        let msgs = &reqs[4];
        let tool_indices: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter_map(|(idx, (role, _))| (*role == Role::Tool).then_some(idx))
            .collect();
        assert_eq!(tool_indices.len(), 4);
        let hint_after = |idx: usize| -> &str {
            match msgs.get(idx + 1) {
                Some((Role::User, content)) => content.as_str(),
                _ => "",
            }
        };
        for &idx in &tool_indices {
            assert!(!msgs[idx].1.contains("COMMAND TIMED OUT"));
            assert!(!msgs[idx].1.contains("REPEATED IDENTICAL ERROR DETECTED"));
            assert!(!msgs[idx].1.contains("REDUNDANT TOOL CALL DETECTED"));
        }
        assert!(hint_after(tool_indices[0]).contains("COMMAND TIMED OUT"));
        assert!(!hint_after(tool_indices[0]).contains("REPEATED IDENTICAL ERROR DETECTED"));
        assert!(hint_after(tool_indices[1]).contains("REPEATED IDENTICAL ERROR DETECTED"));
        assert!(hint_after(tool_indices[1]).contains("COMMAND TIMED OUT"));
        assert!(!hint_after(tool_indices[2]).contains("REDUNDANT TOOL CALL DETECTED"));
        assert!(hint_after(tool_indices[3]).contains("REDUNDANT TOOL CALL DETECTED"));
    }

    #[test]
    fn ten_round_incremental_ledger_drops_compile_view_ipcs_from_eleven_to_one_and_invalidates_on_change(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tofu_compaction::context_ledger::ops::parse as parse_ledger_op;
        use tofu_compaction::context_ledger::MemoryLedgerStore;

        struct CountingMemoryLedgerPort {
            store: Mutex<MemoryLedgerStore>,
            compile_calls: AtomicUsize,
            compile_system_prompt_bytes: AtomicUsize,
            append_calls: AtomicUsize,
            force_generation_bump_on_append: AtomicUsize,
        }

        impl ContextLedgerPort for CountingMemoryLedgerPort {
            fn settle_cold_resume(
                &self,
                _frame: &LedgerFrame,
                _resume_token: &str,
            ) -> Result<(), StoreError> {
                Ok(())
            }

            fn append_round_group(
                &self,
                frame: &LedgerFrame,
                _group_token: &str,
                spans: &[Value],
            ) -> Result<LedgerTickets, StoreError> {
                let n = self.append_calls.fetch_add(1, Ordering::SeqCst) + 1;
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "b_hist_tokens": 120_000,
                    "spans": spans,
                });
                let reply = parse_ledger_op(
                    "turn.ledger.append_group",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                let mut gen = reply["ledger_generation"].as_u64().unwrap();
                if self.force_generation_bump_on_append.load(Ordering::SeqCst) == n {
                    gen = gen.wrapping_add(1);
                }
                Ok(LedgerTickets {
                    view_watermark: Some(LedgerViewWatermark {
                        ledger_generation: gen,
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    has_recalled_attachment: reply["has_recalled_attachment"]
                        .as_bool()
                        .unwrap_or(false),
                    seq_start: reply["seq_start"].as_u64(),
                    ..LedgerTickets::default()
                })
            }

            fn compile_round_context(
                &self,
                frame: &LedgerFrame,
                system_prompt: &str,
            ) -> Result<Vec<Value>, StoreError> {
                Ok(self
                    .compile_round_context_with_watermark(frame, system_prompt)?
                    .messages)
            }

            fn compile_round_context_with_watermark(
                &self,
                frame: &LedgerFrame,
                system_prompt: &str,
            ) -> Result<super::super::ports::CompiledRoundContext, StoreError> {
                self.compile_calls.fetch_add(1, Ordering::SeqCst);
                self.compile_system_prompt_bytes
                    .fetch_add(system_prompt.len(), Ordering::SeqCst);
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "mode": "normal",
                });
                let reply = parse_ledger_op(
                    "turn.ledger.compile_view",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                Ok(super::super::ports::CompiledRoundContext {
                    messages: reply["messages"].as_array().cloned().unwrap_or_default(),
                    watermark: Some(LedgerViewWatermark {
                        ledger_generation: reply["ledger_generation"].as_u64().unwrap(),
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    last_span_is_l0: reply["last_span_is_l0"].as_bool().unwrap_or(false),
                })
            }
        }

        struct TenRoundProvider {
            round: AtomicUsize,
            seen_requests: Mutex<Vec<Vec<Arc<Message>>>>,
        }

        impl ProviderPort for TenRoundProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                // Touch token estimator on every round to verify Arc memoization survives.
                let _ = super::super::context::estimate_messages_tokens(&request.messages);
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push(request.messages.clone());
                let step = self.round.fetch_add(1, Ordering::SeqCst);
                if step < 9 {
                    let call = ToolCall {
                        id: format!("c-{step}"),
                        name: "read_file".into(),
                        arguments: format!("{{\"path\":\"src/m{step}.rs\"}}"),
                    };
                    on_item(StreamItem::ToolCall(call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 100, "completion_tokens": 10}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    let ans = "All 10 rounds finished cleanly.".to_owned();
                    on_item(StreamItem::Text(ans.clone()));
                    ProviderOutcome::Completed {
                        text: ans,
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 200, "completion_tokens": 15}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        struct SimpleReadTools;
        impl ToolPort for SimpleReadTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: format!("contents for {}", call.id),
                    is_error: false,
                }
            }
        }

        // Seed Turn 1 in the ledger so Turn 2 enters the populated-ledger path
        // (historically 1 compile_view in prepare_ledger + 10 in compile_ledger_request = 11 IPCs!).
        let ledger_port = CountingMemoryLedgerPort {
            store: Mutex::new(MemoryLedgerStore::default()),
            compile_calls: AtomicUsize::new(0),
            compile_system_prompt_bytes: AtomicUsize::new(0),
            append_calls: AtomicUsize::new(0),
            force_generation_bump_on_append: AtomicUsize::new(0),
        };
        let frame = LedgerFrame {
            owner_user_id: 7,
            conversation_id: "conv-10r".into(),
            frame_id: 0,
        };
        ledger_port
            .append_round_group(
                &frame,
                "seed-turn-1",
                &[
                    json!({"role": "user", "content_text": "turn 1 prompt"}),
                    json!({"role": "assistant", "content_text": "turn 1 reply", "tool_calls": [], "reasoning_blocks": []}),
                ],
            )
            .unwrap();
        ledger_port.append_calls.store(0, Ordering::SeqCst);

        let large_sys_prompt = format!("MULTI_KB_SYSTEM_PROMPT: {}", "S".repeat(8192));
        let provider = TenRoundProvider {
            round: AtomicUsize::new(0),
            seen_requests: Mutex::new(Vec::new()),
        };
        let store = super::super::memory_store::MemoryStore::default();
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cancel = CancelToken::new();
        let cfg = SessionConfig {
            task_id: "t-10r".into(),
            attempt_id: "a-10r".into(),
            turn_id: "turn-10r".into(),
            owner_user_id: 7,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            ledger: Some(LedgerBinding {
                port: &ledger_port,
                worker: None,
                conversation_id: "conv-10r".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &cfg,
            vec![
                Message::text(Role::System, large_sys_prompt.clone()),
                Message::text(Role::User, "turn 1 prompt"),
                Message::text(Role::Assistant, "turn 1 reply"),
                Message::text(Role::User, "turn 2 run 10 rounds"),
            ],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &SimpleReadTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.request_count, 10);
        // 11 -> 1 compile_view IPCs across a full 10-round populated-ledger turn!
        assert_eq!(
            ledger_port.compile_calls.load(Ordering::SeqCst),
            1,
            "10-round populated ledger turn must issue exactly 1 compile_view IPC (11 -> 1)"
        );
        assert_eq!(
            ledger_port
                .compile_system_prompt_bytes
                .load(Ordering::SeqCst),
            0,
            "multi-KB system_prompt must never be shipped in compile_view IPC"
        );
        let seen = provider.seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 10);
        // System prompt was prepended locally and shares the exact same Arc<Message> across all 10 rounds!
        assert_eq!(seen[0][0].content, large_sys_prompt);
        assert!(seen[0][0].cache_breakpoint);
        for req in seen.iter().skip(1) {
            assert!(
                Arc::ptr_eq(&seen[0][0], &req[0]),
                "system Arc<Message> (and its memoized estimated_tokens) must be shared across rounds"
            );
            // Only the system message and the trailing L0 message should carry cache_breakpoint!
            let bp_count = req.iter().filter(|m| m.cache_breakpoint).count();
            assert_eq!(
                bp_count, 2,
                "must maintain exact 2 L0 breakpoints (system + tail)"
            );
        }
        // Earlier assistant tool-call Arc<Message> from round 1 is pointer-shared in round 10!
        assert!(
            Arc::ptr_eq(&seen[1][4], &seen[9][4]),
            "incremental append must preserve Arc<Message> identity and memoized estimated_tokens"
        );

        // Now verify strict invalidation: forcing a generation bump on append #3 triggers exactly 1 extra compile_view!
        ledger_port.compile_calls.store(0, Ordering::SeqCst);
        ledger_port.append_calls.store(0, Ordering::SeqCst);
        ledger_port
            .force_generation_bump_on_append
            .store(3, Ordering::SeqCst);
        let provider2 = TenRoundProvider {
            round: AtomicUsize::new(0),
            seen_requests: Mutex::new(Vec::new()),
        };
        let outcome2 = run_with_runtime(
            &cfg,
            vec![
                Message::text(Role::System, large_sys_prompt),
                Message::text(Role::User, "turn 1 prompt"),
                Message::text(Role::Assistant, "turn 1 reply"),
                Message::text(Role::User, "turn 3 with generation bump"),
            ],
            String::new(),
            &Ports {
                provider: &provider2,
                tools: &SimpleReadTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome2.kind, TerminalKind::Done);
        assert_eq!(
            ledger_port.compile_calls.load(Ordering::SeqCst),
            2,
            "generation change on append #3 must invalidate and recompile exactly once (1 + 1 = 2)"
        );
    }

    #[test]
    fn wave3_turn1_zero_recompile_and_turn2_precompiled_ledger_view_skip_compile_view_ipc() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tofu_compaction::context_ledger::ops::parse as parse_ledger_op;
        use tofu_compaction::context_ledger::MemoryLedgerStore;

        struct CountingLedger {
            store: Mutex<MemoryLedgerStore>,
            compile_calls: AtomicUsize,
        }

        impl ContextLedgerPort for CountingLedger {
            fn settle_cold_resume(&self, _: &LedgerFrame, _: &str) -> Result<(), StoreError> {
                Ok(())
            }

            fn append_round_group(
                &self,
                frame: &LedgerFrame,
                _group_token: &str,
                spans: &[Value],
            ) -> Result<LedgerTickets, StoreError> {
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "b_hist_tokens": 120_000,
                    "spans": spans,
                });
                let reply = parse_ledger_op(
                    "turn.ledger.append_group",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                Ok(LedgerTickets {
                    view_watermark: Some(LedgerViewWatermark {
                        ledger_generation: reply["ledger_generation"].as_u64().unwrap(),
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    has_recalled_attachment: reply["has_recalled_attachment"]
                        .as_bool()
                        .unwrap_or(false),
                    seq_start: reply["seq_start"].as_u64(),
                    ..LedgerTickets::default()
                })
            }

            fn compile_round_context(
                &self,
                frame: &LedgerFrame,
                system_prompt: &str,
            ) -> Result<Vec<Value>, StoreError> {
                Ok(self
                    .compile_round_context_with_watermark(frame, system_prompt)?
                    .messages)
            }

            fn compile_round_context_with_watermark(
                &self,
                frame: &LedgerFrame,
                _system_prompt: &str,
            ) -> Result<super::super::ports::CompiledRoundContext, StoreError> {
                self.compile_calls.fetch_add(1, Ordering::SeqCst);
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "mode": "normal",
                });
                let reply = parse_ledger_op(
                    "turn.ledger.compile_view",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                Ok(super::super::ports::CompiledRoundContext {
                    messages: reply["messages"].as_array().cloned().unwrap_or_default(),
                    watermark: Some(LedgerViewWatermark {
                        ledger_generation: reply["ledger_generation"].as_u64().unwrap(),
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    last_span_is_l0: reply["last_span_is_l0"].as_bool().unwrap_or(false),
                })
            }
        }

        struct CapturingOneShotProvider {
            reply: String,
            seen: Mutex<Vec<Vec<Arc<Message>>>>,
        }
        impl ProviderPort for CapturingOneShotProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.seen.lock().unwrap().push(request.messages.clone());
                on_item(StreamItem::Text(self.reply.clone()));
                ProviderOutcome::Completed {
                    text: self.reply.clone(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 50, "completion_tokens": 5}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
        struct NoopTools;
        impl ToolPort for NoopTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: String::new(),
                    is_error: false,
                }
            }
        }

        let ledger_port = CountingLedger {
            store: Mutex::new(MemoryLedgerStore::default()),
            compile_calls: AtomicUsize::new(0),
        };
        let store = super::super::memory_store::MemoryStore::default();
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cancel = CancelToken::new();

        // 1) Fresh Turn 1 on root frame 0: ZERO `compile_view` IPCs!
        let p1 = CapturingOneShotProvider {
            reply: "hello from turn 1".into(),
            seen: Mutex::new(Vec::new()),
        };
        let cfg1 = SessionConfig {
            task_id: "t-w3-1".into(),
            attempt_id: "a-w3-1".into(),
            turn_id: "turn-w3-1".into(),
            owner_user_id: 7,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let rt1 = RuntimeOptions {
            ledger: Some(LedgerBinding {
                port: &ledger_port,
                worker: None,
                conversation_id: "conv-w3".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        };
        let out1 = run_with_runtime(
            &cfg1,
            vec![
                Message::text(Role::System, "SYS_PROMPT"),
                Message::text(Role::User, "turn 1 hello"),
            ],
            String::new(),
            &Ports {
                provider: &p1,
                tools: &NoopTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &rt1,
            &cancel,
        );
        assert_eq!(out1.kind, TerminalKind::Done);
        assert_eq!(
            ledger_port.compile_calls.load(Ordering::SeqCst),
            0,
            "fresh root Turn 1 must execute with 0 compile_view IPCs"
        );
        let req1 = p1.seen.lock().unwrap()[0].clone();
        assert_eq!(req1.len(), 2);
        assert_eq!(req1[0].role, Role::System);
        assert!(req1[0].cache_breakpoint);
        assert_eq!(req1[1].role, Role::User);
        assert_eq!(req1[1].content, "turn 1 hello");
        assert!(req1[1].cache_breakpoint);

        // 2) Turn 2 passing Group-B's `precompiled_ledger_view`: ZERO `compile_view`
        //    IPCs inside `run_with_runtime`!
        let frame = LedgerFrame {
            owner_user_id: 7,
            conversation_id: "conv-w3".into(),
            frame_id: 0,
        };
        let precompiled = ledger_port
            .compile_round_context_with_watermark(&frame, "")
            .unwrap();
        ledger_port.compile_calls.store(0, Ordering::SeqCst);

        let mut history2 = non_system_messages_from_compiled_view(&precompiled.messages);
        history2.insert(0, Message::text(Role::System, "SYS_PROMPT"));
        history2.push(Message::text(Role::User, "turn 2 follow-up"));

        let p2 = CapturingOneShotProvider {
            reply: "hello from turn 2".into(),
            seen: Mutex::new(Vec::new()),
        };
        let cfg2 = SessionConfig {
            task_id: "t-w3-2".into(),
            attempt_id: "a-w3-2".into(),
            turn_id: "turn-w3-2".into(),
            ..cfg1
        };
        let rt2 = RuntimeOptions {
            ledger: Some(LedgerBinding {
                port: &ledger_port,
                worker: None,
                conversation_id: "conv-w3".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            precompiled_ledger_view: Some(precompiled),
            ..RuntimeOptions::default()
        };
        let out2 = run_with_runtime(
            &cfg2,
            history2,
            String::new(),
            &Ports {
                provider: &p2,
                tools: &NoopTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &rt2,
            &cancel,
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert_eq!(
            ledger_port.compile_calls.load(Ordering::SeqCst),
            0,
            "Turn 2 with Group-B precompiled_ledger_view must issue 0 extra compile_view IPCs"
        );
        let req2 = p2.seen.lock().unwrap()[0].clone();
        let roles_and_text: Vec<(Role, &str, bool)> = req2
            .iter()
            .map(|m| (m.role, m.content.as_str(), m.cache_breakpoint))
            .collect();
        assert_eq!(
            roles_and_text,
            vec![
                (Role::System, "SYS_PROMPT", true),
                (Role::User, "turn 1 hello", false),
                (Role::Assistant, "hello from turn 1", false),
                (Role::User, "turn 2 follow-up", true),
            ]
        );
    }

    #[test]
    fn prepare_ledger_does_not_duplicate_turn0_when_prior_assistant_was_empty() {
        use tofu_compaction::context_ledger::ops::parse as parse_ledger_op;
        use tofu_compaction::context_ledger::MemoryLedgerStore;

        struct SimpleLedgerPort {
            store: Mutex<MemoryLedgerStore>,
        }
        impl ContextLedgerPort for SimpleLedgerPort {
            fn settle_cold_resume(
                &self,
                _frame: &LedgerFrame,
                _resume_token: &str,
            ) -> Result<(), StoreError> {
                Ok(())
            }
            fn append_round_group(
                &self,
                frame: &LedgerFrame,
                _group_token: &str,
                spans: &[Value],
            ) -> Result<LedgerTickets, StoreError> {
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "b_hist_tokens": 120_000,
                    "spans": spans,
                });
                let reply = parse_ledger_op(
                    "turn.ledger.append_group",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                Ok(LedgerTickets {
                    view_watermark: Some(LedgerViewWatermark {
                        ledger_generation: reply["ledger_generation"].as_u64().unwrap(),
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    seq_start: reply["seq_start"].as_u64(),
                    ..LedgerTickets::default()
                })
            }
            fn compile_round_context(
                &self,
                frame: &LedgerFrame,
                system_prompt: &str,
            ) -> Result<Vec<Value>, StoreError> {
                Ok(self
                    .compile_round_context_with_watermark(frame, system_prompt)?
                    .messages)
            }
            fn compile_round_context_with_watermark(
                &self,
                frame: &LedgerFrame,
                _system_prompt: &str,
            ) -> Result<super::super::ports::CompiledRoundContext, StoreError> {
                let mut guard = self.store.lock().unwrap();
                let payload = json!({
                    "owner_user_id": frame.owner_user_id,
                    "conversation_id": frame.conversation_id,
                    "frame_id": frame.frame_id,
                    "mode": "normal",
                });
                let reply = parse_ledger_op(
                    "turn.ledger.compile_view",
                    payload.as_object().unwrap(),
                    frame.owner_user_id,
                )
                .unwrap()
                .unwrap()
                .execute_on(&mut *guard)
                .unwrap();
                Ok(super::super::ports::CompiledRoundContext {
                    messages: reply["messages"].as_array().cloned().unwrap_or_default(),
                    watermark: Some(LedgerViewWatermark {
                        ledger_generation: reply["ledger_generation"].as_u64().unwrap(),
                        sealed_count: reply["sealed_count"].as_u64().unwrap(),
                        active_watermark: reply["active_watermark"].as_u64().unwrap(),
                    }),
                    last_span_is_l0: reply["last_span_is_l0"].as_bool().unwrap_or(false),
                })
            }
        }

        struct CaptureProvider {
            seen: Mutex<Vec<Vec<Arc<Message>>>>,
        }
        impl ProviderPort for CaptureProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.seen.lock().unwrap().push(request.messages.clone());
                ProviderOutcome::Completed {
                    text: "ack".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 50, "completion_tokens": 5}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }

        let ledger = SimpleLedgerPort {
            store: Mutex::new(MemoryLedgerStore::default()),
        };
        let frame = LedgerFrame {
            owner_user_id: 7,
            conversation_id: "conv-empty-assistant".into(),
            frame_id: 0,
        };
        ledger
            .append_round_group(
                &frame,
                "att-1:0",
                &[json!({"role": "user", "content_text": "first prompt"})],
            )
            .unwrap();

        let provider = CaptureProvider {
            seen: Mutex::new(Vec::new()),
        };
        let tools = smart_429_failover_tests::NoopTools;
        let store = smart_429_failover_tests::NoopStore;
        let sink = smart_429_failover_tests::NoopSink;
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cancel = CancelToken::new();
        let cfg = SessionConfig {
            task_id: "t-2".into(),
            attempt_id: "att-2".into(),
            turn_id: "turn-3".into(),
            owner_user_id: 7,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            ledger: Some(LedgerBinding {
                port: &ledger,
                worker: None,
                conversation_id: "conv-empty-assistant".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &cfg,
            vec![
                Message::text(Role::System, "sys"),
                Message::text(Role::User, "first prompt"),
                Message::text(Role::User, "second prompt"),
            ],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        let reqs = provider.seen.lock().unwrap();
        let user_texts: Vec<&str> = reqs[0]
            .iter()
            .filter(|m| m.role == Role::User && !m.is_meta)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            user_texts,
            vec!["first prompt", "second prompt"],
            "Turn-1 ledger fast path must not duplicate Turn 0 when a prior assistant turn was empty"
        );
    }

    #[test]
    fn before_settle_command_verification_hook_vetoes_premature_completion_until_exit_zero() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "tofu-before-settle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status.txt"), "BROKEN\n").unwrap();

        struct RepairingProvider {
            step: AtomicUsize,
            seen_feedback: Mutex<Vec<String>>,
        }

        impl ProviderPort for RepairingProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let s = self.step.fetch_add(1, Ordering::SeqCst);
                if let Some(last) = request.messages.last() {
                    if last.is_meta && last.content.contains("VERIFICATION GATE FAILED") {
                        self.seen_feedback
                            .lock()
                            .unwrap()
                            .push(last.content.clone());
                    }
                }
                match s {
                    // Round 1: prematurely claims completion while status.txt is still BROKEN!
                    0 => {
                        let txt = "Prematurely claiming done!".to_owned();
                        on_item(StreamItem::Text(txt.clone()));
                        ProviderOutcome::Completed {
                            text: txt,
                            tool_calls: Vec::new(),
                            finish_reason: "stop".into(),
                            usage: json!({"prompt_tokens": 50, "completion_tokens": 10}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                    // Round 2: sees verification stderr, calls tool to fix status.txt.
                    1 => {
                        let call = ToolCall {
                            id: "fix-1".into(),
                            name: "fix_status".into(),
                            arguments: "{}".into(),
                        };
                        on_item(StreamItem::ToolCall(call.clone()));
                        ProviderOutcome::Completed {
                            text: String::new(),
                            tool_calls: vec![call],
                            finish_reason: "tool_calls".into(),
                            usage: json!({"prompt_tokens": 80, "completion_tokens": 12}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                    // Round 3: settles cleanly now that status.txt is FIXED!
                    _ => {
                        let txt = "Fixed status.txt and verified exit 0.".to_owned();
                        on_item(StreamItem::Text(txt.clone()));
                        ProviderOutcome::Completed {
                            text: txt,
                            tool_calls: Vec::new(),
                            finish_reason: "stop".into(),
                            usage: json!({"prompt_tokens": 110, "completion_tokens": 14}),
                            reasoning_blocks: Vec::new(),
                        }
                    }
                }
            }
        }

        struct FixTools {
            dir: std::path::PathBuf,
        }
        impl ToolPort for FixTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn run(&self, _call: &ToolCall, _: &CancelToken) -> ToolRun {
                std::fs::write(self.dir.join("status.txt"), "FIXED\n").unwrap();
                ToolRun::Finished {
                    output: "updated status.txt to FIXED".into(),
                    is_error: false,
                }
            }
        }

        let hook = Arc::new(super::super::ports::CommandVerificationHook::new(
            &dir,
            "grep -qx FIXED status.txt || (echo 'EXPECTED_FIXED_MARKER' >&2; exit 42)",
        ));
        let provider = RepairingProvider {
            step: AtomicUsize::new(0),
            seen_feedback: Mutex::new(Vec::new()),
        };
        let tools = FixTools { dir: dir.clone() };
        let store = super::super::memory_store::MemoryStore::default();
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cancel = CancelToken::new();
        let cfg = SessionConfig {
            task_id: "t-verify".into(),
            attempt_id: "a-verify".into(),
            turn_id: "turn-verify".into(),
            owner_user_id: 7,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime =
            RuntimeOptions::default().with_hook(Arc::clone(&hook) as Arc<dyn HarnessHook>);
        let outcome = run_with_runtime(
            &cfg,
            vec![
                Message::text(Role::System, "sys"),
                Message::text(Role::User, "ensure status.txt is FIXED"),
            ],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );

        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
        assert_eq!(outcome.request_count, 3);
        assert!(hook.passed(), "verification hook must have exited 0");
        assert_eq!(
            hook.runs(),
            2,
            "must have run once on fail and once on pass"
        );
        assert_eq!(
            outcome.content, "Fixed status.txt and verified exit 0.",
            "vetoed premature claim must not pollute final verified answer"
        );
        let fb = provider.seen_feedback.lock().unwrap();
        assert_eq!(fb.len(), 1);
        assert!(
            fb[0].contains("exit code 42") && fb[0].contains("EXPECTED_FIXED_MARKER"),
            "verification feedback must inject exact exit code and stderr: {}",
            fb[0]
        );
        assert!(outcome
            .events
            .iter()
            .any(|e| e["type"] == "round_end" && e["reason"] == "before_settle_veto"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod smart_429_failover_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::super::provider_wire::{
        ProviderCircuitBreaker, ResilientStreamingProvider, RetryBackoffConfig, StreamingHttpBody,
        StreamingTransportPort, TransportFailure, UpstreamResponseMeta, WireEndpointTarget,
    };
    use super::super::types::{MessageImage, MessageVideo};
    use crate::wire::{Protocol, SealedRequest};

    pub(super) struct NoopTools;
    impl ToolPort for NoopTools {
        fn has_working_facts(&self) -> bool {
            false
        }
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }

    pub(super) struct NoopStore;
    impl DurableStore for NoopStore {
        fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }

    pub(super) struct NoopSink;
    impl EventSink for NoopSink {
        fn publish(&self, _: &Value) {}
    }

    struct RoutingScriptTransport {
        handler: Box<dyn Fn(&str, &str) -> (u16, Option<u64>, String) + Send + Sync>,
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl StreamingTransportPort for RoutingScriptTransport {
        fn open_stream(
            &self,
            request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            let body_json: Value = serde_json::from_slice(&request.payload).unwrap_or(Value::Null);
            let model = body_json["model"].as_str().unwrap_or("").to_owned();
            self.seen
                .lock()
                .unwrap()
                .push((request.url.clone(), model.clone()));
            let (status, retry_after, body) = (self.handler)(&request.url, &model);
            Ok(StreamingHttpBody {
                status,
                retry_after_secs: retry_after,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(std::io::Cursor::new(body.into_bytes())),
            })
        }
    }

    fn sse_ok(text: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})
        )
    }

    fn target(provider: &str, host: &str, model: &str, cred: &str) -> WireEndpointTarget {
        WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: format!("https://{host}/v1"),
            api_key: format!("sk-{cred}"),
            wire_model_id: model.into(),
            provider_id: provider.into(),
            credential_id: cred.into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        }
    }

    #[test]
    fn cross_model_failover_skips_same_exhausted_source_and_records_source_receipt_with_zero_sleep()
    {
        let now_ms = 1_800_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        // model-a (prov X), model-c (also prov X, DIFFERENT cred so only deprioritized on transient 429),
        // model-b (prov Y, healthy).
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![target(
                "bailian_token_plan",
                "x.example",
                "model-a",
                "cred-x1",
            )],
        );
        routes.insert(
            "model-c".into(),
            vec![target(
                "bailian_token_plan",
                "x.example",
                "model-c",
                "cred-x2",
            )],
        );
        routes.insert(
            "model-b".into(),
            vec![target("opencode_go", "y.example", "model-b", "cred-y")],
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let wire_sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let wire_sleeps_r = Arc::clone(&wire_sleeps);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(|url, _| {
                    if url.contains("x.example") {
                        (
                            429,
                            Some(30),
                            r#"{"error":{"code":"insufficient_quota","message":"Your token plan usage limit has been reached"}}"#.into(),
                        )
                    } else {
                        (200, None, sse_ok("answered-from-y"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-cm".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                wire_sleeps_r.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let pauses = Mutex::new(Vec::<f64>::new());
        let pause = |s: f64| pauses.lock().unwrap().push(s);
        let probe = |m: &str| provider.healthy_providers_for_model(m);
        let mut model_providers = HashMap::new();
        model_providers.insert("model-a".into(), vec!["bailian_token_plan".into()]);
        model_providers.insert("model-c".into(), vec!["bailian_token_plan".into()]);
        model_providers.insert("model-b".into(), vec!["opencode_go".into()]);

        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let runtime = RuntimeOptions {
            // Put model-c (same exhausted source) BEFORE model-b (different healthy source)
            // to prove dynamic source deprioritization jumps directly to model-b!
            fallback_models: vec!["model-c".into(), "model-b".into()],
            model_providers,
            healthy_providers_for_model: Some(&probe),
            ..Default::default()
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hello")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &CancelToken::new(),
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.content, "answered-from-y");
        assert!(wire_sleeps.lock().unwrap().is_empty());
        assert!(pauses.lock().unwrap().is_empty());
        let calls: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(
            calls,
            vec!["model-a", "model-b"],
            "must skip model-c on exhausted provider X"
        );
        assert_eq!(outcome.fallbacks.len(), 1);
        assert_eq!(outcome.fallbacks[0].from, "model-a");
        assert_eq!(outcome.fallbacks[0].to, "model-b");
        assert_eq!(outcome.fallbacks[0].kind, "quota");
        assert_eq!(
            outcome.fallbacks[0].from_provider.as_deref(),
            Some("bailian_token_plan")
        );
        assert_eq!(
            outcome.fallbacks[0].to_provider.as_deref(),
            Some("opencode_go")
        );
        let fb_ev = outcome
            .events
            .iter()
            .find(|e| e["type"] == "model_fallback")
            .expect("model_fallback event emitted");
        assert_eq!(fb_ev["fallbackKind"], "quota");
        assert!(
            fb_ev["fallbackReason"]
                .as_str()
                .unwrap()
                .contains("[bailian_token_plan -> opencode_go]"),
            "{}",
            fb_ev["fallbackReason"]
        );
    }

    #[test]
    fn disable_model_fallback_allows_same_model_source_switch_but_blocks_cross_model_and_fails_fast(
    ) {
        let now_ms = 1_800_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        // Subcase 1: same-model 2-source succeeds with disableModelFallback=true.
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![
                target("bailian_token_plan", "x.example", "model-a", "cred-x"),
                target("opencode_go", "y.example", "model-a", "cred-y"),
            ],
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(|url, _| {
                    if url.contains("x.example") {
                        (402, None, r#"{"error":{"message":"余额不足"}}"#.into())
                    } else {
                        (200, None, sse_ok("same-model-y"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-dis1".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let probe = |m: &str| provider.healthy_providers_for_model(m);
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: Some("model-b".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let runtime = RuntimeOptions {
            fallback_models: vec!["model-b".into()],
            fallback_disabled: true,
            healthy_providers_for_model: Some(&probe),
            ..Default::default()
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &|s| panic!("unexpected pause {s}"),
            },
            &runtime,
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.content, "same-model-y");

        // Subcase 2: sole source hits hard quota exhaustion -> never touches model-b, 0ms fail fast.
        let mut routes2 = HashMap::new();
        routes2.insert(
            "model-a".into(),
            vec![target(
                "bailian_token_plan",
                "x.example",
                "model-a",
                "cred-x2",
            )],
        );
        routes2.insert(
            "model-b".into(),
            vec![target("opencode_go", "y.example", "model-b", "cred-y2")],
        );
        let seen2 = Arc::new(Mutex::new(Vec::new()));
        let provider2 = ResilientStreamingProvider {
            routes: routes2,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen2),
                handler: Box::new(|_, _| {
                    (
                        429,
                        Some(3600),
                        r#"{"error":{"message":"当前账户余额不足，请充值"}}"#.into(),
                    )
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-dis2".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(ProviderCircuitBreaker::new(3, Duration::from_secs(30))),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let out2 = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider2,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &|s| panic!("unexpected pause {s}"),
            },
            &RuntimeOptions {
                fallback_models: vec!["model-b".into()],
                fallback_disabled: true,
                ..Default::default()
            },
            &CancelToken::new(),
        );
        assert_eq!(out2.kind, TerminalKind::Done);
        assert_eq!(out2.finish_reason.as_deref(), Some("error"));
        assert_eq!(out2.error_kind.as_deref(), Some("quota"));
        let models_tried: Vec<String> = seen2
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(models_tried, vec!["model-a"]);
    }

    #[test]
    fn quota_failover_from_xhigh_reasoning_primary_to_non_reasoning_fallback_completes_cleanly() {
        use std::io::Cursor;

        let now_ms = 1_800_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        let mut neon = target(
            "sub_credit_antigravity",
            "neon.example",
            "gemini-4-neon",
            "cred-neon",
        );
        neon.inference_profile = Some(json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "medium", "high", "xhigh"],
                "default_effort": "high"
            }
        }));
        let mut qwen = target(
            "auto_vllm_8000",
            "vllm.example",
            "qwen2.5-7b-instruct",
            "cred-vllm",
        );
        qwen.inference_profile = Some(json!({
            "source": "official",
            "reasoning": {"support": "unsupported", "wire_format": "none"}
        }));

        let mut routes = HashMap::new();
        routes.insert("gemini-4-neon".into(), vec![neon]);
        routes.insert("qwen2.5-7b-instruct".into(), vec![qwen]);

        let captured_bodies = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        struct CapturingTransport {
            captured: Arc<Mutex<Vec<(String, Value)>>>,
        }
        impl StreamingTransportPort for CapturingTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body: Value = serde_json::from_slice(&request.payload).unwrap_or(Value::Null);
                let model = body["model"].as_str().unwrap_or("").to_owned();
                self.captured.lock().unwrap().push((model.clone(), body));
                if model == "gemini-4-neon" {
                    Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: Some(6147),
                        reader: Box::new(Cursor::new(
                            br#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#
                                .to_vec(),
                        )),
                        response_meta: Default::default(),
                    })
                } else {
                    Ok(StreamingHttpBody {
                        status: 200,
                        retry_after_secs: None,
                        reader: Box::new(Cursor::new(sse_ok("completed-on-fallback").into_bytes())),
                        response_meta: Default::default(),
                    })
                }
            }
        }

        let provider = ResilientStreamingProvider {
            routes,
            transport: CapturingTransport {
                captured: Arc::clone(&captured_bodies),
            },
            retry: RetryBackoffConfig::default(),
            temperature: Some(1.0),
            tools: None,
            reasoning: Some(json!({
                "thinking_depth": "xhigh",
                "thinking_enabled": true
            })),
            lineage: "mxxth1ow102our".into(),
            working_dir: String::new(),
            trace_id: "t-xhigh-failover".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 1,
            lazy_fallback_routes: None,
        };

        let cfg = SessionConfig {
            task_id: "conversation-attempt:att-xhigh".into(),
            attempt_id: "att-xhigh".into(),
            turn_id: "turn-xhigh".into(),
            owner_user_id: 1,
            primary_model: "gemini-4-neon".into(),
            fallback_model: Some("qwen2.5-7b-instruct".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = crate::engine::redaction::ExactValueRedactor::default();
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "finish analysis")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &|s| panic!("unexpected pause {s}"),
            },
            &RuntimeOptions {
                fallback_models: vec!["qwen2.5-7b-instruct".into()],
                request_wants_reasoning: true,
                ..Default::default()
            },
            &CancelToken::new(),
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
        assert_eq!(outcome.content, "completed-on-fallback");
        assert_eq!(outcome.fallbacks.len(), 1);
        assert_eq!(outcome.fallbacks[0].from, "gemini-4-neon");
        assert_eq!(outcome.fallbacks[0].to, "qwen2.5-7b-instruct");
        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0].0, "gemini-4-neon");
        assert_eq!(bodies[0].1["reasoning_effort"], json!("xhigh"));
        assert_eq!(bodies[1].0, "qwen2.5-7b-instruct");
        assert!(bodies[1].1.get("reasoning_effort").is_none());
        assert!(bodies[1].1.get("thinking").is_none());
    }

    #[test]
    fn ratelimit_429_with_named_reset_retries_turn_after_fallback_429_budget_is_spent() {
        // Regression: a provider 429 with a protocol retry_after must not settle
        // failed/ratelimit when the turn can wait and retry, even after the
        // fallback model's same-model 429 budget (fallback_429_attempts > 0)
        // was consumed. The fallback chain must be non-empty so the turn really
        // dispatches the fallback model before this branch is reached.
        let now_ms = 1_800_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let clock_cb = Arc::clone(&clock);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock_cb.load(Ordering::SeqCst)),
        );
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![target("prov_a", "a.example", "model-a", "cred-a")],
        );
        routes.insert(
            "model-b".into(),
            vec![target("prov_b", "b.example", "model-b", "cred-b")],
        );
        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        // primary call #0 returns 429 with 60s reset -> falls back to model-b.
        // The fallback model answers 429 with a 45s named reset four times
        // (three same-model retries plus the budget-exhausted failure), then
        // recovers only when the turn-level named-reset retry runs.
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls_h = Arc::clone(&fallback_calls);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(move |_url, model| {
                    if model == "model-a" {
                        (429, Some(60), "rate limit".into())
                    } else {
                        let n = fallback_calls_h.fetch_add(1, Ordering::SeqCst);
                        if n < 4 {
                            (429, Some(45), "rate limit".into())
                        } else {
                            (200, None, sse_ok("recovered-after-reset"))
                        }
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-rl".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: Some("model-b".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let clock_p = Arc::clone(&clock);
        let pauses = Arc::new(Mutex::new(Vec::<f64>::new()));
        let pauses_p = Arc::clone(&pauses);
        let pause = move |s: f64| {
            pauses_p.lock().unwrap().push(s);
            clock_p.fetch_add(50_000, Ordering::SeqCst);
        };
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done, "{out:?}");
        assert_eq!(out.content, "recovered-after-reset");
        assert!(out.error_kind.is_none(), "{:?}", out.error_kind);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 5);
        let models: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(models.first().map(String::as_str), Some("model-a"));
        assert!(
            models[1..].iter().all(|m| m == "model-b"),
            "turn retry must stay on the latched fallback model: {models:?}"
        );
        assert!(
            out.events
                .iter()
                .any(|event| event["type"] == "retry_reset" && event["kind"] == "ratelimit"),
            "named-reset retry must emit the turn retry_reset event: {:?}",
            out.events
        );
        let pauses = pauses.lock().unwrap();
        assert!(
            pauses.iter().any(|s| *s >= 45.0),
            "must wait out the provider-named reset, got {pauses:?}"
        );
    }

    #[test]
    fn ratelimit_429_without_named_reset_still_settles_after_fallback_429_budget() {
        // Companion guard: without a provider-named reset, consuming the
        // fallback model's same-model 429 budget must still suppress a
        // whole-turn retry and settle ratelimit instead of looping.
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![target("prov_a", "a.example", "model-a", "cred-a")],
        );
        routes.insert(
            "model-b".into(),
            vec![target("prov_b", "b.example", "model-b", "cred-b")],
        );
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls_h = Arc::clone(&fallback_calls);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::new(Mutex::new(Vec::new())),
                handler: Box::new(move |_url, model| {
                    if model == "model-a" {
                        (429, None, "rate limit".into())
                    } else {
                        fallback_calls_h.fetch_add(1, Ordering::SeqCst);
                        (429, None, "rate limit".into())
                    }
                }),
            },
            retry: RetryBackoffConfig {
                max_retries_per_endpoint: 0,
                max_total_attempts: 1,
                ..RetryBackoffConfig::default()
            },
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-rl-nonamed".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(ProviderCircuitBreaker::new(3, Duration::from_secs(30))),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: Some("model-b".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pauses = Arc::new(Mutex::new(Vec::<f64>::new()));
        let pauses_p = Arc::clone(&pauses);
        let pause = move |s: f64| {
            pauses_p.lock().unwrap().push(s);
        };
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(out.error_kind.as_deref(), Some("ratelimit"), "{out:?}");
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 4);
        assert!(
            !out.events
                .iter()
                .any(|event| event["type"] == "retry_reset"),
            "no named reset must not start a turn-level retry loop: {:?}",
            out.events
        );
    }

    #[test]
    fn all_sources_exhausted_with_long_retry_after_waits_for_reset_and_recovers() {
        let now_ms = 1_800_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let clock_cb = Arc::clone(&clock);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock_cb.load(Ordering::SeqCst)),
        );
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![target("prov_a", "a.example", "model-a", "cred-a")],
        );
        routes.insert(
            "model-b".into(),
            vec![target("prov_b", "b.example", "model-b", "cred-b")],
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        // After the named reset, the primary source answers again: the turn
        // must wait out the provider window and then succeed, not settle
        // failed on the first 429.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_h = Arc::clone(&calls);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(move |url, _| {
                    if url.contains("a.example") {
                        if calls_h.load(Ordering::SeqCst) == 0 {
                            calls_h.store(1, Ordering::SeqCst);
                            (429, Some(60), "rate limit a".into())
                        } else {
                            (200, None, sse_ok("recovered-after-reset"))
                        }
                    } else if calls_h.load(Ordering::SeqCst) == 0 {
                        (429, Some(120), "rate limit b".into())
                    } else {
                        // The session latches onto the fallback after the
                        // first switch, so it recovers there once that
                        // source's own window has passed.
                        (200, None, sse_ok("recovered-after-reset"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-all".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let probe = |m: &str| provider.healthy_providers_for_model(m);
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pauses = Arc::new(Mutex::new(Vec::<f64>::new()));
        // The test clock is frozen, so the recording pause must advance it
        // past the circuit breaker's exact reset — production pauses sleep
        // in wall-clock time, which advances the real clock the same way.
        let clock_p = Arc::clone(&clock);
        let pauses_p = Arc::clone(&pauses);
        let pause = move |s: f64| {
            pauses_p.lock().unwrap().push(s);
            // The session waits for the LAST exhausted source's reset
            // (120s); by then the primary's earlier 60s reset has passed
            // too, so the retry can actually reach it.
            clock_p.store(now_ms + 130_000, Ordering::SeqCst);
        };
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &RuntimeOptions {
                fallback_models: vec!["model-b".into()],
                healthy_providers_for_model: Some(&probe),
                ..Default::default()
            },
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.content, "recovered-after-reset");
        assert!(out.error_kind.is_none(), "{:?}", out.error_kind);
        // Every wait this turn took was a provider-named reset: after the
        // failover latch, the fallback source answers once its own window
        // passes, so no local-cap-sized sleep and no fast failure occur.
        assert!(
            pauses.lock().unwrap().iter().all(|s| *s >= 60.0),
            "{:?}",
            pauses.lock().unwrap()
        );
    }

    #[test]
    fn single_source_ratelimit_reset_over_local_cap_waits_and_recovers() {
        // The owner's actual failure shape: one eligible source, a 41s
        // named reset, no fallback model to switch to. The turn must wait
        // out the window and answer, never settle `failed/ratelimit` on
        // the first 429.
        let mut routes = HashMap::new();
        routes.insert(
            "model-a".into(),
            vec![target("opencode_go", "a.example", "model-a", "cred-a")],
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_h = Arc::clone(&calls);
        let clock_single = Arc::new(AtomicU64::new(1_800_000_000_000u64));
        let clock_p = Arc::clone(&clock_single);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(move |_url, _| {
                    if calls_h.fetch_add(1, Ordering::SeqCst) == 0 {
                        (429, Some(41), "rate limit".into())
                    } else {
                        (200, None, sse_ok("recovered-after-41s"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-single".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(ProviderCircuitBreaker::with_clock(
                3,
                Duration::from_secs(30),
                Arc::new(move || clock_single.load(Ordering::SeqCst)),
            )),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "model-a".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pauses = Arc::new(Mutex::new(Vec::<f64>::new()));
        // Advance the frozen circuit-breaker clock by the waited duration,
        // exactly as a production wall-clock sleep would.
        let pauses_p = Arc::clone(&pauses);
        let pause = move |s: f64| {
            pauses_p.lock().unwrap().push(s);
            clock_p.fetch_add((s * 1000.0) as u64, Ordering::SeqCst);
        };
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.content, "recovered-after-41s");
        assert!(out.error_kind.is_none(), "{:?}", out.error_kind);
        assert_eq!(*pauses.lock().unwrap(), vec![41.0]);
    }

    #[test]
    fn google_spend_based_rate_limit_retries_instead_of_poisoning_credential_until_midnight() {
        // Production failure shape (`mxxtta6ey268vf` / `mxxtv9axb348jp`):
        // Google Gemini OpenAI-compat returns HTTP 429 with `RESOURCE_EXHAUSTED`
        // and "spend-based rate limit" with no Retry-After header. It MUST
        // retry with transient backoff and recover—never fail fast as `quota`
        // and never poison sibling models on the same credential until UTC midnight.
        let now_ms = 1_797_891_297_000u64;
        let clock = Arc::new(AtomicU64::new(now_ms));
        let clock_cb = Arc::clone(&clock);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock_cb.load(Ordering::SeqCst)),
        );
        let mut routes = HashMap::new();
        routes.insert(
            "gemini-4-neon".into(),
            vec![target(
                "sub_credit_antigravity",
                "generativelanguage.googleapis.com",
                "models/gemini-4-neon",
                "cred_95322c8b435cc8783eff664cd0ca5eef",
            )],
        );
        let sibling_flash = target(
            "sub_credit_antigravity",
            "generativelanguage.googleapis.com",
            "models/gemini-3.6-flash",
            "cred_95322c8b435cc8783eff664cd0ca5eef",
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_h = Arc::clone(&calls);
        let spend_rate_429 = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying. For more information, head to: https://aistudio.google.com/docs/rate-limits#spend-rate-limits"}}]"#;
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_h = Arc::clone(&sleeps);
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(move |_url, _| {
                    if calls_h.fetch_add(1, Ordering::SeqCst) == 0 {
                        (429, None, spend_rate_429.to_owned())
                    } else {
                        (200, None, sse_ok("recovered-from-spend-rate-limit"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-google-spend-rate".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_h.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb.clone()),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 1,
            lazy_fallback_routes: None,
        };
        let cfg = SessionConfig {
            task_id: "t-spend-1".into(),
            attempt_id: "a-spend-1".into(),
            turn_id: "turn-spend-1".into(),
            owner_user_id: 1,
            primary_model: "gemini-4-neon".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pause = |_s: f64| {};
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.content, "recovered-from-spend-rate-limit");
        assert!(out.error_kind.is_none(), "{:?}", out.error_kind);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            !sleeps.lock().unwrap().is_empty(),
            "transient 429 must back off before retrying"
        );
        // Sibling model on the same credential must NOT be quota-exhausted.
        assert!(
            cb.target_open_until_for_owner(1, &sibling_flash).is_none(),
            "spend-based rate limit must never quota-poison sibling models on the shared credential"
        );
    }

    #[test]
    fn fallback_selection_preserves_vision_and_video_capabilities() {
        let mut routes = HashMap::new();
        routes.insert(
            "primary-vl".into(),
            vec![target("prov_a", "a.example", "primary-vl", "cred-a")],
        );
        routes.insert(
            "text-only".into(),
            vec![target("prov_b", "b.example", "text-only", "cred-b")],
        );
        routes.insert(
            "vision-ok".into(),
            vec![target("prov_c", "c.example", "vision-ok", "cred-c")],
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = ResilientStreamingProvider {
            routes,
            transport: RoutingScriptTransport {
                seen: Arc::clone(&seen),
                handler: Box::new(|_, m| {
                    if m == "primary-vl" {
                        (429, Some(30), "rate limit".into())
                    } else {
                        (200, None, sse_ok("saw-image"))
                    }
                }),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-vis".into(),
            sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
            circuit_breaker: Some(ProviderCircuitBreaker::new(3, Duration::from_secs(30))),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let mut caps = HashMap::new();
        caps.insert("text-only".into(), vec!["text".into()]);
        caps.insert("vision-ok".into(), vec!["text".into(), "vision".into()]);
        let img_ref = tofu_contracts::image_attachments::ImageReference::from_projection(&json!({
            "kind": "image",
            "attachmentId": "att-1",
            "imageDigest": "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let mut msg = Message::text(Role::User, "describe");
        msg.images
            .push(MessageImage::verified(img_ref, "image/png", vec![1, 2, 3]));
        let probe = |m: &str| provider.healthy_providers_for_model(m);
        let cfg = SessionConfig {
            task_id: "t1".into(),
            attempt_id: "a1".into(),
            turn_id: "turn1".into(),
            owner_user_id: 1,
            primary_model: "primary-vl".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let out = run_with_runtime(
            &cfg,
            vec![msg],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions {
                fallback_models: vec!["text-only".into(), "vision-ok".into()],
                model_capabilities: caps.clone(),
                healthy_providers_for_model: Some(&probe),
                ..Default::default()
            },
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        let calls: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(calls, vec!["primary-vl", "vision-ok"]);

        // Video capability filter rejects text-only and vision-only models.
        let vid_ref = tofu_contracts::video_attachments::VideoReference::from_projection(&json!({
            "kind": "video",
            "attachmentId": "vid-1",
            "videoDigest": "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let mut vid_msg = Message::text(Role::User, "watch");
        vid_msg.videos.push(MessageVideo::verified(
            vid_ref,
            "video/mp4".into(),
            vec![0, 1],
        ));
        caps.insert(
            "video-ok".into(),
            vec!["text".into(), "vision".into(), "video".into()],
        );
        let rt_vid = RuntimeOptions {
            model_capabilities: caps,
            ..Default::default()
        };
        assert!(!model_supports_request_capabilities(
            &rt_vid,
            "text-only",
            false,
            true,
            false
        ));
        assert!(!model_supports_request_capabilities(
            &rt_vid,
            "vision-ok",
            false,
            true,
            false
        ));
        assert!(model_supports_request_capabilities(
            &rt_vid, "video-ok", false, true, false
        ));
    }

    #[test]
    fn checkpoint_uses_committed_presentation_and_flushes_round_end_before_save() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RecordingStore {
            order: Mutex<Vec<String>>,
            checkpoints: Mutex<Vec<Value>>,
        }
        impl DurableStore for RecordingStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn committed_presentation(&self) -> Option<(String, String)> {
                Some(("committed-text".into(), "committed-think".into()))
            }
            fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
                self.order.lock().unwrap().push("save_checkpoint".into());
                self.checkpoints.lock().unwrap().push(checkpoint.clone());
                Ok(())
            }
            fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
                let mut order = self.order.lock().unwrap();
                for ev in events {
                    if let Some(t) = ev["type"].as_str() {
                        order.push(t.to_owned());
                    }
                }
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }
        struct TwoRoundProvider(AtomicUsize);
        impl ProviderPort for TwoRoundProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    on_item(StreamItem::Text("uncommitted-draft".into()));
                    ProviderOutcome::Completed {
                        text: "uncommitted-draft".into(),
                        tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "read_file".into(),
                            arguments: r#"{"path":"a.txt"}"#.into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "done".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
        struct OkTools;
        impl ToolPort for OkTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "file-body".into(),
                    is_error: false,
                }
            }
        }

        let store = RecordingStore {
            order: Mutex::new(Vec::new()),
            checkpoints: Mutex::new(Vec::new()),
        };
        let cfg = SessionConfig {
            task_id: "t-pres".into(),
            attempt_id: "a-pres".into(),
            turn_id: "turn-pres".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();
        let out = run(
            &cfg,
            vec![Message::text(Role::User, "go")],
            &Ports {
                provider: &TwoRoundProvider(AtomicUsize::new(0)),
                tools: &OkTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out.kind, TerminalKind::Done);
        let order = store.order.lock().unwrap();
        let ckpt_pos = order.iter().position(|s| s == "save_checkpoint").unwrap();
        let round_end_pos = order.iter().position(|s| s == "round_end").unwrap();
        let reset_pos = order.iter().position(|s| s == "delta_reset").unwrap();
        assert!(
            reset_pos < ckpt_pos,
            "delta_reset before checkpoint: {order:?}"
        );
        assert!(
            round_end_pos < ckpt_pos,
            "round_end before checkpoint: {order:?}"
        );
        let ckpts = store.checkpoints.lock().unwrap();
        assert_eq!(
            ckpts[0]["resumeWitness"]["executionDigest"],
            json!(super::super::checkpoint::resume_execution_digest(
                "committed-text",
                "committed-think"
            ))
        );
    }

    #[test]
    fn delta_reset_clears_resumed_text_and_settle_stopped_preserves_checkpoint_on_flush_failure() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct FailAfterRoundStore {
            fail_events: AtomicBool,
            checkpoints: Mutex<Vec<Value>>,
        }
        impl DurableStore for FailAfterRoundStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
                self.checkpoints.lock().unwrap().push(checkpoint.clone());
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                if self.fail_events.load(Ordering::SeqCst) {
                    Err(StoreError {
                        code: "storage_unavailable".into(),
                        message: "flush failed".into(),
                        transient: false,
                        not_dispatched: false,
                    })
                } else {
                    Ok(())
                }
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }
        struct StopProvider<'a> {
            step: AtomicUsize,
            fail_events: &'a AtomicBool,
        }
        impl ProviderPort for StopProvider<'_> {
            fn stream(
                &self,
                _: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                cancel: &CancelToken,
            ) -> ProviderOutcome {
                if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "c1".into(),
                            name: "read_file".into(),
                            arguments: r#"{"path":"a"}"#.into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    self.fail_events.store(true, Ordering::SeqCst);
                    on_item(StreamItem::Text("uncommitted partial".into()));
                    cancel.cancel(super::super::abort::PLANNED_RESTART);
                    ProviderOutcome::Cancelled {
                        partial_text: "uncommitted partial".into(),
                    }
                }
            }
        }
        struct OkTools;
        impl ToolPort for OkTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "ok".into(),
                    is_error: false,
                }
            }
        }

        let store = FailAfterRoundStore {
            fail_events: AtomicBool::new(false),
            checkpoints: Mutex::new(Vec::new()),
        };
        let cfg = SessionConfig {
            task_id: "t-rst".into(),
            attempt_id: "a-rst".into(),
            turn_id: "turn-rst".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: Some("gpt-5.4".into()),
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            resumed_committed_thinking: "stale-thinking".into(),
            ..Default::default()
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "resume")],
            "stale-content".into(),
            &Ports {
                provider: &StopProvider {
                    step: AtomicUsize::new(0),
                    fail_events: &store.fail_events,
                },
                tools: &OkTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.finish_reason.as_deref(), Some("aborted"));
        let ckpts = store.checkpoints.lock().unwrap();
        assert_eq!(
            ckpts.len(),
            1,
            "settle_stopped must not overwrite ckpt when flushing fails/discards: {ckpts:?}"
        );
        assert_eq!(
            ckpts[0]["resumeWitness"]["executionDigest"],
            json!(super::super::checkpoint::resume_execution_digest("", ""))
        );
        assert!(
            !out.content.contains("stale-content"),
            "delta_reset must clear stale resumed live_text: {:?}",
            out.content
        );
    }

    #[test]
    fn write_file_creation_receipt_and_failed_tool_settlement_and_quiesce_yield() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // 1. write_file stores `creationReceipt` separately from `toolContent` and
        //    failed `commit_tool_settlement` stops without advancing history/checkpoint.
        struct WriteAndFailStore {
            fail_settlement_for: Option<&'static str>,
            settlements: Mutex<Vec<Value>>,
            checkpoints: Mutex<Vec<Value>>,
        }
        impl DurableStore for WriteAndFailStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
                if self.fail_settlement_for == settlement["toolCallId"].as_str() {
                    return Err(StoreError {
                        code: "storage_unavailable".into(),
                        message: "settlement write failed".into(),
                        transient: false,
                        not_dispatched: false,
                    });
                }
                self.settlements.lock().unwrap().push(settlement.clone());
                Ok(())
            }
            fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
                self.checkpoints.lock().unwrap().push(checkpoint.clone());
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }
        struct WriteTools;
        impl ToolPort for WriteTools {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn requires_live_events(&self, _: &str) -> bool {
                true
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "unused".into(),
                    is_error: false,
                }
            }
            fn run_with_live_events(
                &self,
                call: &ToolCall,
                _round: u32,
                operation_id: &str,
                publish: super::super::ports::ToolEventPublisher,
                _cancel: &CancelToken,
            ) -> ToolRun {
                let reference = json!({
                    "kind": "project_file_write",
                    "taskId": "t-wf",
                    "changeId": operation_id,
                    "path": format!("{}.txt", call.id),
                });
                let rx = publish(FILE_WRITE_PREPARED, reference.clone()).unwrap();
                assert!(rx.recv().unwrap());
                let raw_receipt = tofu_project::modifications_cmd_core::created_file_receipt(
                    &reference,
                    &format!("created {}", call.id),
                )
                .to_string();
                ToolRun::Finished {
                    output: raw_receipt,
                    is_error: false,
                }
            }
        }
        struct SeqProvider {
            step: AtomicUsize,
            calls: Vec<ToolCall>,
        }
        impl ProviderPort for SeqProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                let idx = self.step.fetch_add(1, Ordering::SeqCst);
                if let Some(call) = self.calls.get(idx) {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call.clone()],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "done".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        let store = WriteAndFailStore {
            fail_settlement_for: Some("w2"),
            settlements: Mutex::new(Vec::new()),
            checkpoints: Mutex::new(Vec::new()),
        };
        let cfg = SessionConfig {
            task_id: "t-wf".into(),
            attempt_id: "a-wf".into(),
            turn_id: "turn-wf".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();
        let out = run(
            &cfg,
            vec![Message::text(Role::User, "write two files")],
            &Ports {
                provider: &SeqProvider {
                    step: AtomicUsize::new(0),
                    calls: vec![
                        ToolCall {
                            id: "w1".into(),
                            name: "write_file".into(),
                            arguments: r#"{"path":"w1.txt","content":"a"}"#.into(),
                        },
                        ToolCall {
                            id: "w2".into(),
                            name: "write_file".into(),
                            arguments: r#"{"path":"w2.txt","content":"b"}"#.into(),
                        },
                    ],
                },
                tools: &WriteTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &cancel,
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.finish_reason.as_deref(), Some("error"));
        assert_eq!(out.error_kind.as_deref(), Some("storage_unavailable"));
        let settlements = store.settlements.lock().unwrap();
        assert_eq!(settlements.len(), 1);
        assert!(
            settlements[0]
                .get("creationReceipt")
                .and_then(Value::as_str)
                .is_some(),
            "write_file creation receipt must live in dedicated creationReceipt field: {}",
            settlements[0]
        );
        let w1_tool_msg = out
            .messages
            .iter()
            .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("w1"))
            .unwrap();
        assert_eq!(
            settlements[0]["toolContent"],
            json!(w1_tool_msg.content),
            "tool_effect.toolContent must match Role::Tool content byte-for-byte"
        );
        assert!(
            !out.messages
                .iter()
                .any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("w2")),
            "failed commit_tool_settlement must not advance history past uncommitted w2"
        );
        assert_eq!(
            store.checkpoints.lock().unwrap().len(),
            1,
            "failed settlement must not overwrite round-1 checkpoint"
        );

        // 2. Cooperative quiesce yield: flips quiescing during round-1 tool, stops before round 2.
        let quiescing = AtomicBool::new(false);
        let marked = AtomicBool::new(false);
        struct QuiescingTools<'a>(&'a AtomicBool);
        impl ToolPort for QuiescingTools<'_> {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                self.0.store(true, Ordering::SeqCst);
                ToolRun::Finished {
                    output: "polled".into(),
                    is_error: false,
                }
            }
        }
        let q_store = super::super::memory_store::MemoryStore::default();
        let q_cancel = CancelToken::new();
        let is_q = || quiescing.load(Ordering::SeqCst);
        let on_mark = || marked.store(true, Ordering::SeqCst);
        let q_runtime = RuntimeOptions {
            is_quiescing: Some(&is_q),
            on_resumable_boundary: Some(&on_mark),
            ..Default::default()
        };
        let q_out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "poll")],
            String::new(),
            &Ports {
                provider: &SeqProvider {
                    step: AtomicUsize::new(0),
                    calls: vec![
                        ToolCall {
                            id: "p1".into(),
                            name: "poll".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "p2".into(),
                            name: "poll".into(),
                            arguments: "{}".into(),
                        },
                    ],
                },
                tools: &QuiescingTools(&quiescing),
                store: &q_store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &q_runtime,
            &q_cancel,
        );
        assert_eq!(
            q_out.request_count, 1,
            "must not start round 2 while quiescing"
        );
        assert_eq!(q_out.kind, TerminalKind::Done);
        assert_eq!(q_out.finish_reason.as_deref(), Some("aborted"));
        assert!(
            marked.load(Ordering::SeqCst),
            "must mark resumable boundary"
        );
        assert_eq!(
            q_cancel.reason().as_deref(),
            Some(super::super::abort::PLANNED_RESTART)
        );
        assert_eq!(q_store.checkpoints().len(), 1);
    }

    #[test]
    fn resident_declarative_post_tool_feedback_and_stop_deny_single_followup() {
        use super::super::hooks_declarative::{DeclarativeHookConfig, DeclarativeHookRunner};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ws = std::env::temp_dir().join(format!(
            "tofu-session-hooks-test-{}-{}",
            std::process::id(),
            super::super::serve::now_unix_ms()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        let hooks_path = ws.join("hooks.json");
        let hooks_json = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "read_file",
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"allow\",\"feedback\":\"post-hook-note\",\"additionalContext\":\"ctx=123\"}'"
                    }
                ],
                "Stop": [
                    {
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"deny\",\"feedback\":\"double-check before done\"}'"
                    }
                ]
            }
        });
        std::fs::write(&hooks_path, hooks_json.to_string()).unwrap();
        let hook_cfg = DeclarativeHookConfig::load_file(&hooks_path).unwrap();
        let runner = Arc::new(DeclarativeHookRunner::new(ws.clone(), hook_cfg));

        struct HookProvider {
            step: AtomicUsize,
            seen_requests: Mutex<Vec<Vec<(Role, bool, String)>>>,
        }
        impl ProviderPort for HookProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                self.seen_requests.lock().unwrap().push(
                    request
                        .messages
                        .iter()
                        .map(|m| (m.role, m.is_meta, m.content.clone()))
                        .collect(),
                );
                match self.step.fetch_add(1, Ordering::SeqCst) {
                    0 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "r1".into(),
                            name: "read_file".into(),
                            arguments: r#"{"path":"a.txt"}"#.into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    1 => ProviderOutcome::Completed {
                        text: "initial answer".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    _ => ProviderOutcome::Completed {
                        text: "revised answer".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                }
            }
        }
        struct RawReadTool;
        impl ToolPort for RawReadTool {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: "raw-body".into(),
                    is_error: false,
                }
            }
        }

        let provider = HookProvider {
            step: AtomicUsize::new(0),
            seen_requests: Mutex::new(Vec::new()),
        };
        let store = super::super::memory_store::MemoryStore::default();
        let cfg = SessionConfig {
            task_id: "t-hook".into(),
            attempt_id: "a-hook".into(),
            turn_id: "turn-hook".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime =
            RuntimeOptions::default().with_hook(Arc::clone(&runner) as Arc<dyn HarnessHook>);
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let cancel = CancelToken::new();
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "read and finish")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &RawReadTool,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &cancel,
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(out.content, "revised answer");
        assert_eq!(
            out.request_count, 3,
            "Stop deny must trigger exactly one follow-up round"
        );
        let reqs = provider.seen_requests.lock().unwrap();
        let tool_pos = reqs[1]
            .iter()
            .position(|(r, _, _)| *r == Role::Tool)
            .unwrap();
        assert_eq!(
            reqs[1][tool_pos].2, "raw-body",
            "Role::Tool must stay unmutated for checkpoint tool-prefix integrity"
        );
        assert_eq!(reqs[1][tool_pos + 1].0, Role::User);
        assert!(
            reqs[1][tool_pos + 1].1,
            "PostToolUse feedback must be is_meta"
        );
        assert!(reqs[1][tool_pos + 1].2.contains("post-hook-note"));
        assert!(reqs[1][tool_pos + 1].2.contains("ctx=123"));
        assert!(
            reqs[2].iter().any(|(r, is_meta, c)| *r == Role::User
                && *is_meta
                && c.contains("double-check before done")),
            "Stop-deny feedback must reach follow-up round as is_meta user message"
        );
        let stop_count = runner
            .records()
            .iter()
            .filter(|r| r.event == super::super::hooks_declarative::HookEventKind::Stop)
            .count();
        assert_eq!(
            stop_count, 1,
            "Stop hook must not re-fire after single follow-up"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn commit_terminal_exits_on_transient_store_error_when_cancelled_or_quiescing() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct TransientTerminalStore {
            calls: AtomicUsize,
            succeed_on_call: usize,
            safety_non_transient_at: usize,
        }
        impl DurableStore for TransientTerminalStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if self.succeed_on_call > 0 && n >= self.succeed_on_call {
                    return Ok(());
                }
                Err(StoreError {
                    code: "storage_busy".into(),
                    message: "transient storage blip".into(),
                    transient: n < self.safety_non_transient_at,
                    not_dispatched: false,
                })
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }

        struct CancellingProvider;
        impl ProviderPort for CancellingProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                cancel: &CancelToken,
            ) -> ProviderOutcome {
                cancel.cancel(super::super::abort::PLANNED_RESTART);
                ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                }
            }
        }

        struct QuiescingDoneProvider<'a>(&'a AtomicBool);
        impl ProviderPort for QuiescingDoneProvider<'_> {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                self.0.store(true, Ordering::SeqCst);
                ProviderOutcome::Completed {
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-ct".into(),
            attempt_id: "a-ct".into(),
            turn_id: "turn-ct".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;

        // 1. Cancelled turn must not spin retrying transient settle_terminal errors.
        let store = TransientTerminalStore {
            calls: AtomicUsize::new(0),
            succeed_on_call: 0,
            safety_non_transient_at: 4,
        };
        let out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &CancellingProvider,
                tools: &NoopTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(
            store.calls.load(Ordering::SeqCst),
            1,
            "cancelled commit_terminal must exit after a single failed transient attempt"
        );
        assert!(!out.terminal_committed);
        assert!(out.pending_terminal.is_some());
        assert!(out
            .settlement_error
            .as_ref()
            .is_some_and(|e| e.transient && e.code == "storage_busy"));

        // 2. Quiescing turn (even before cancel fires) exits without spinning on transient error.
        let quiescing = AtomicBool::new(false);
        let is_q = || quiescing.load(Ordering::SeqCst);
        let q_store = TransientTerminalStore {
            calls: AtomicUsize::new(0),
            succeed_on_call: 0,
            safety_non_transient_at: 4,
        };
        let q_out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &QuiescingDoneProvider(&quiescing),
                tools: &NoopTools,
                store: &q_store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions {
                is_quiescing: Some(&is_q),
                ..Default::default()
            },
            &CancelToken::new(),
        );
        assert_eq!(
            q_store.calls.load(Ordering::SeqCst),
            1,
            "quiescing commit_terminal must exit after a single failed transient attempt"
        );
        assert!(!q_out.terminal_committed);
        assert!(q_out.pending_terminal.is_some());
        assert!(q_out.settlement_error.as_ref().is_some_and(|e| e.transient));

        // 3. Normal (non-cancelled, non-quiescing) turn still retries transient error to success.
        let ok_quiescing = AtomicBool::new(false);
        let ok_store = TransientTerminalStore {
            calls: AtomicUsize::new(0),
            succeed_on_call: 2,
            safety_non_transient_at: 4,
        };
        let ok_out = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hi")],
            String::new(),
            &Ports {
                provider: &QuiescingDoneProvider(&ok_quiescing),
                tools: &NoopTools,
                store: &ok_store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(ok_store.calls.load(Ordering::SeqCst), 2);
        assert!(ok_out.terminal_committed);
        assert!(ok_out.pending_terminal.is_none());
        assert!(ok_out.settlement_error.is_none());
    }

    #[test]
    fn cancelled_settlement_retries_transient_steer_requeue_instead_of_losing_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TransientRequeueStore {
            steer: Value,
            requeue_calls: AtomicUsize,
            requeued: Mutex<Vec<Value>>,
        }
        impl DurableStore for TransientRequeueStore {
            fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(vec![self.steer.clone()])
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
                let call = self.requeue_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 1 {
                    return Err(StoreError {
                        code: "storage_busy".into(),
                        message: "transient requeue blip".into(),
                        transient: true,
                        not_dispatched: false,
                    });
                }
                self.requeued.lock().unwrap().extend(steers.iter().cloned());
                Ok(())
            }
        }

        struct CancelOnStreamProvider;
        impl ProviderPort for CancelOnStreamProvider {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                cancel: &CancelToken,
            ) -> ProviderOutcome {
                cancel.cancel(super::super::abort::PLANNED_RESTART);
                ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-rq".into(),
            attempt_id: "a-rq".into(),
            turn_id: "turn-rq".into(),
            owner_user_id: 56,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;
        let store = TransientRequeueStore {
            steer: json!({
                "blockId": "injection:user-steer:blk-cancel",
                "commandId": "cmd-cancel",
                "count": 1,
                "previews": [{"text": "hold on"}],
                "deliveryState": "pending",
                "author": {"actor": "human", "text": "hold on"}
            }),
            requeue_calls: AtomicUsize::new(0),
            requeued: Mutex::new(Vec::new()),
        };
        let out = run(
            &cfg,
            vec![Message::text(Role::User, "go")],
            &Ports {
                provider: &CancelOnStreamProvider,
                tools: &NoopTools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &CancelToken::new(),
        );
        assert_eq!(out.kind, TerminalKind::Done);
        assert_eq!(
            store.requeue_calls.load(Ordering::SeqCst),
            2,
            "cancelled terminal salvage must retry the idempotent transient requeue"
        );
        assert!(
            out.pending_steer_requeues.is_empty(),
            "retried requeue must not record a lost steer: {:?}",
            out.pending_steer_requeues
        );
        let requeued = store.requeued.lock().unwrap();
        assert_eq!(
            requeued.len(),
            1,
            "requeue must carry the pending ledger steer"
        );
        assert_eq!(requeued[0]["blockId"], "injection:user-steer:blk-cancel");
    }

    #[test]
    fn run_tools_skips_subsequent_tools_when_quiescing() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingStore {
            intents: Mutex<Vec<String>>,
            settlements: Mutex<Vec<Value>>,
            checkpoints: Mutex<Vec<Value>>,
        }
        impl DurableStore for RecordingStore {
            fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
                self.intents
                    .lock()
                    .unwrap()
                    .push(intent["toolCallId"].as_str().unwrap_or("").to_owned());
                Ok(())
            }
            fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
                self.settlements.lock().unwrap().push(settlement.clone());
                Ok(())
            }
            fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
                self.checkpoints.lock().unwrap().push(checkpoint.clone());
                Ok(())
            }
            fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }

        struct TwoCallProvider<'a> {
            flip_before_return: Option<&'a AtomicBool>,
        }
        impl ProviderPort for TwoCallProvider<'_> {
            fn stream(
                &self,
                _: &ProviderRequest,
                _: &mut dyn FnMut(StreamItem),
                _: &CancelToken,
            ) -> ProviderOutcome {
                if let Some(flag) = self.flip_before_return {
                    flag.store(true, Ordering::SeqCst);
                }
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            id: "m1".into(),
                            name: "opaque_mut".into(),
                            arguments: r#"{"step":1}"#.into(),
                        },
                        ToolCall {
                            id: "m2".into(),
                            name: "opaque_mut".into(),
                            arguments: r#"{"step":2}"#.into(),
                        },
                    ],
                    finish_reason: "tool_calls".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }

        struct FlipOnFirstMutTool<'a> {
            quiescing: &'a AtomicBool,
            entered: Mutex<Vec<String>>,
        }
        impl ToolPort for FlipOnFirstMutTool<'_> {
            fn effect_class(&self, _: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
                self.entered.lock().unwrap().push(call.id.clone());
                self.quiescing.store(true, Ordering::SeqCst);
                ToolRun::Finished {
                    output: format!("ran-{}", call.id),
                    is_error: false,
                }
            }
        }

        let cfg = SessionConfig {
            task_id: "t-rtq".into(),
            attempt_id: "a-rtq".into(),
            turn_id: "turn-rtq".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let redactor = super::super::redaction::ExactValueRedactor::default();
        let sink = super::super::ports::NullEventSink;

        // 1. Quiesce already active when `run_tools` begins: no intents committed, no tools entered.
        {
            let quiescing = AtomicBool::new(false);
            let marked = AtomicBool::new(false);
            let is_q = || quiescing.load(Ordering::SeqCst);
            let on_mark = || marked.store(true, Ordering::SeqCst);
            let store = RecordingStore {
                intents: Mutex::new(Vec::new()),
                settlements: Mutex::new(Vec::new()),
                checkpoints: Mutex::new(Vec::new()),
            };
            let tools = FlipOnFirstMutTool {
                quiescing: &quiescing,
                entered: Mutex::new(Vec::new()),
            };
            let cancel = CancelToken::new();
            let out = run_with_runtime(
                &cfg,
                vec![Message::text(Role::User, "run two")],
                String::new(),
                &Ports {
                    provider: &TwoCallProvider {
                        flip_before_return: Some(&quiescing),
                    },
                    tools: &tools,
                    store: &store,
                    sink: &sink,
                    redactor: &redactor,
                    pause: &|_| {},
                },
                &RuntimeOptions {
                    is_quiescing: Some(&is_q),
                    on_resumable_boundary: Some(&on_mark),
                    ..Default::default()
                },
                &cancel,
            );
            assert!(
                tools.entered.lock().unwrap().is_empty(),
                "must not enter any tool when already quiescing: {:?}",
                tools.entered.lock().unwrap()
            );
            assert!(
                store.intents.lock().unwrap().is_empty(),
                "must not commit tool intents when already quiescing: {:?}",
                store.intents.lock().unwrap()
            );
            assert!(marked.load(Ordering::SeqCst));
            assert_eq!(out.finish_reason.as_deref(), Some("aborted"));
            assert_eq!(
                cancel.reason().as_deref(),
                Some(super::super::abort::PLANNED_RESTART)
            );
        }

        // 2. Quiesce flips during wave 1 (`m1`): wave 2 (`m2`) must not launch and settles as not_started.
        {
            let quiescing = AtomicBool::new(false);
            let marked = AtomicBool::new(false);
            let is_q = || quiescing.load(Ordering::SeqCst);
            let on_mark = || marked.store(true, Ordering::SeqCst);
            let store = RecordingStore {
                intents: Mutex::new(Vec::new()),
                settlements: Mutex::new(Vec::new()),
                checkpoints: Mutex::new(Vec::new()),
            };
            let tools = FlipOnFirstMutTool {
                quiescing: &quiescing,
                entered: Mutex::new(Vec::new()),
            };
            let cancel = CancelToken::new();
            let out = run_with_runtime(
                &cfg,
                vec![Message::text(Role::User, "run two")],
                String::new(),
                &Ports {
                    provider: &TwoCallProvider {
                        flip_before_return: None,
                    },
                    tools: &tools,
                    store: &store,
                    sink: &sink,
                    redactor: &redactor,
                    pause: &|_| {},
                },
                &RuntimeOptions {
                    is_quiescing: Some(&is_q),
                    on_resumable_boundary: Some(&on_mark),
                    ..Default::default()
                },
                &cancel,
            );
            assert_eq!(
                *tools.entered.lock().unwrap(),
                vec!["m1".to_owned()],
                "must not launch second wave tool m2 after quiesce flips during m1"
            );
            let settlements = store.settlements.lock().unwrap();
            let m2_settlement = settlements
                .iter()
                .find(|s| s["toolCallId"] == "m2")
                .expect("m2 must have a durable settlement");
            assert_eq!(
                m2_settlement["executionEffect"]["state"],
                json!("not_started"),
                "{m2_settlement}"
            );
            let m2_content = m2_settlement["toolContent"].as_str().unwrap_or("");
            assert!(
                m2_content.to_ascii_lowercase().contains("restart")
                    || m2_content.to_ascii_lowercase().contains("paused"),
                "quiesce-skipped tool must record restart pause, not person cancel: {m2_content}"
            );
            assert_eq!(store.checkpoints.lock().unwrap().len(), 1);
            assert!(marked.load(Ordering::SeqCst));
            assert_eq!(out.finish_reason.as_deref(), Some("aborted"));
            assert_eq!(
                cancel.reason().as_deref(),
                Some(super::super::abort::PLANNED_RESTART)
            );
        }
    }
}

#[cfg(test)]
mod session_shape_guard_tests {
    use super::*;

    #[test]
    fn missing_planned_tool_slot_returns_typed_error_instead_of_panicking() {
        let error = planned_tool_slot(None, 3).expect_err("missing slot must be typed error");
        assert_eq!(error.code, "invalid_session_state");
        assert!(!error.transient);
        assert!(error.message.contains("call index 3"));
    }

    #[test]
    fn malformed_done_event_fields_return_typed_error_instead_of_panicking() {
        let error = parse_done_event_fields(json!({"finishReason": 42}))
            .expect_err("non-string finishReason must be a typed error");
        assert_eq!(error.code, "invalid_session_state");
        assert!(error.message.contains("done event"));
        let valid = parse_done_event_fields(json!({"finishReason": "stop", "model": "m"}))
            .expect("valid fields still parse");
        assert_eq!(valid.finish_reason.as_deref(), Some("stop"));
        assert_eq!(valid.model.as_deref(), Some("m"));
    }

    #[test]
    fn push_into_missing_open_wave_returns_typed_error_instead_of_panicking() {
        let mut waves: Vec<Vec<u32>> = Vec::new();
        let error = push_open_wave(&mut waves, 1).expect_err("missing open wave is typed error");
        assert_eq!(error.code, "invalid_session_state");
        assert!(!error.transient);
        waves.push(Vec::new());
        push_open_wave(&mut waves, 1).expect("open wave accepts the item");
        assert_eq!(waves, vec![vec![1]]);
    }

    #[test]
    fn second_emitter_take_returns_typed_error_instead_of_panicking() {
        let shared = StreamingDeltaShared::new(Emitter::new("task-1", "attempt-1"), false);
        assert!(
            shared.take_emitter_and_trace().is_ok(),
            "first take owns the emitter"
        );
        let error = match shared.take_emitter_and_trace() {
            Err(error) => error,
            Ok(_) => panic!("second take must be a typed error"),
        };
        assert_eq!(error.code, "invalid_session_state");
        assert!(error.message.contains("emitter ownership"));
    }

    #[test]
    fn context_overflow_switches_to_strictly_larger_healthy_fallback_model() {
        use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
        struct OverflowThenLargerProvider;
        impl ProviderPort for OverflowThenLargerProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if request.model == "small-128k" {
                    ProviderOutcome::ContextOverflow {
                        detail: "prompt exceeds 128k context".into(),
                    }
                } else if request.model == "large-1m" {
                    on_item(StreamItem::Text("handled by 1M context model".into()));
                    ProviderOutcome::Completed {
                        text: "handled by 1M context model".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Internal {
                        detail: format!("unexpected model {}", request.model),
                    }
                }
            }
        }
        let cancel = CancelToken::new();
        let provider = OverflowThenLargerProvider;
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pause = |_: f64| {};
        let config = SessionConfig {
            task_id: "t-overflow".into(),
            attempt_id: "a-overflow".into(),
            turn_id: "turn-overflow".into(),
            owner_user_id: 1,
            primary_model: "small-128k".into(),
            fallback_model: Some("large-1m".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            fallback_models: vec!["tiny-64k".into(), "large-1m".into()],
            model_context_windows: HashMap::from([
                ("small-128k".into(), 128_000),
                ("tiny-64k".into(), 64_000),
                ("large-1m".into(), 1_000_000),
            ]),
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &config,
            vec![Message::text(Role::User, "analyze large document")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.content, "handled by 1M context model");
        assert!(outcome
            .fallbacks
            .iter()
            .any(|f| f.from == "small-128k" && f.to == "large-1m" && f.kind == "context_limit"));
    }

    #[test]
    fn mid_stream_rate_limit_preserves_emitted_prefix_and_continues_on_fallback_without_delta_reset(
    ) {
        use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
        struct MidStreamFailProvider;
        impl ProviderPort for MidStreamFailProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if request.model == "primary-m" {
                    on_item(StreamItem::Text("Hello ".into()));
                    ProviderOutcome::HttpError {
                        status: 429,
                        partial_text: "Hello ".into(),
                        detail:
                            r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#
                                .into(),
                    }
                } else {
                    assert!(
                        request
                            .messages
                            .iter()
                            .any(|m| m.role == Role::Assistant && m.content == "Hello "),
                        "fallback request must receive the already-emitted continuation prefix"
                    );
                    on_item(StreamItem::Text("world!".into()));
                    ProviderOutcome::Completed {
                        text: "world!".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
        let cancel = CancelToken::new();
        let provider = MidStreamFailProvider;
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pause = |_: f64| {};
        let config = SessionConfig {
            task_id: "t-mid".into(),
            attempt_id: "a-mid".into(),
            turn_id: "turn-mid".into(),
            owner_user_id: 1,
            primary_model: "primary-m".into(),
            fallback_model: Some("backup-m".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let runtime = RuntimeOptions {
            fallback_models: vec!["backup-m".into()],
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &config,
            vec![Message::text(Role::User, "greet")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.content, "Hello world!");
        assert!(
            !outcome.events.iter().any(|e| e["type"] == "delta_reset"),
            "must never emit delta_reset when preserving mid-stream continuation prefix"
        );
    }

    #[test]
    fn supply_wait_event_is_emitted_when_supply_authority_is_attached_and_rate_limited() {
        use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Flaky429Provider {
            calls: AtomicUsize,
        }
        impl ProviderPort for Flaky429Provider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    ProviderOutcome::HttpError {
                        status: 429,
                        partial_text: String::new(),
                        detail: "Rate limit exceeded; retry after 5s".into(),
                    }
                } else {
                    on_item(StreamItem::Text("ok after wait".into()));
                    ProviderOutcome::Completed {
                        text: "ok after wait".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
        let cancel = CancelToken::new();
        let provider = Flaky429Provider {
            calls: AtomicUsize::new(0),
        };
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let pause = |_: f64| {};
        let config = SessionConfig {
            task_id: "t-wait".into(),
            attempt_id: "a-wait".into(),
            turn_id: "turn-wait".into(),
            owner_user_id: 1,
            primary_model: "solo-m".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 1,
        };
        let runtime = RuntimeOptions {
            fallback_disabled: true,
            supply_authority: Some(Arc::new(
                tofu_model_routing::resilience::SupplyHealthAuthority::new(),
            )),
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &config,
            vec![Message::text(Role::User, "ping")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &NoopTools,
                store: &NoopStore,
                sink: &NoopSink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &cancel,
        );
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.content, "ok after wait");
        let wait_ev = outcome
            .events
            .iter()
            .find(|e| e["type"] == "supply_wait")
            .expect("expected supply_wait SSE event before rate-limit wait");
        assert!(wait_ev["waitMs"].as_u64().unwrap_or(0) > 0);
        assert_eq!(wait_ev["resumingModel"], "solo-m");
    }

    #[test]
    fn failover_selector_prefers_context_fitting_and_reasoning_capable_models_while_degrading_cleanly(
    ) {
        let mut caps: HashMap<String, Vec<String>> = HashMap::new();
        caps.insert("qwen2.5-7b-instruct".into(), vec!["text".into()]);
        caps.insert(
            "non-reasoning-large".into(),
            vec!["text".into(), "vision".into()],
        );
        caps.insert(
            "reasoning-small".into(),
            vec!["text".into(), "vision".into(), "thinking".into()],
        );
        caps.insert(
            "reasoning-large".into(),
            vec!["text".into(), "vision".into(), "thinking".into()],
        );

        let mut windows: HashMap<String, u64> = HashMap::new();
        windows.insert("qwen2.5-7b-instruct".into(), 32_768);
        windows.insert("non-reasoning-large".into(), 500_000);
        windows.insert("reasoning-small".into(), 128_000);
        windows.insert("reasoning-large".into(), 1_000_000);

        let mut reasoning_support: HashMap<String, bool> = HashMap::new();
        reasoning_support.insert("qwen2.5-7b-instruct".into(), false);
        reasoning_support.insert("non-reasoning-large".into(), false);
        reasoning_support.insert("reasoning-small".into(), true);
        reasoning_support.insert("reasoning-large".into(), true);

        let mut providers: HashMap<String, Vec<String>> = HashMap::new();
        providers.insert("qwen2.5-7b-instruct".into(), vec!["auto_vllm_8000".into()]);
        providers.insert("non-reasoning-large".into(), vec!["provider_a".into()]);
        providers.insert("reasoning-small".into(), vec!["provider_b".into()]);
        providers.insert("reasoning-large".into(), vec!["provider_c".into()]);

        let runtime = RuntimeOptions {
            model_capabilities: caps,
            model_context_windows: windows,
            model_reasoning_supported: reasoning_support,
            model_providers: providers,
            request_wants_reasoning: true,
            ..Default::default()
        };
        let remaining = vec![
            "qwen2.5-7b-instruct".to_owned(),
            "reasoning-small".to_owned(),
            "non-reasoning-large".to_owned(),
            "reasoning-large".to_owned(),
        ];
        let deprioritized: HashSet<String> = HashSet::new();

        // 386k-token vision + reasoning prompt (mxxth1ow102our):
        // - rejects text-only qwen2.5-7b-instruct,
        // - ranks context-fitting (>= 386k) ahead of 128k reasoning-small,
        // - ranks reasoning-large ahead of non-reasoning-large!
        let picked = select_best_fallback_candidate(
            &runtime,
            &remaining,
            "gemini-4-neon",
            true,
            false,
            true,
            386_406,
            &deprioritized,
        );
        assert_eq!(picked, Some(3), "must pick reasoning-large");

        // Text-only small prompt with reasoning active: prefers reasoning-small over qwen2.5-7b-instruct.
        let picked_small_reasoning = select_best_fallback_candidate(
            &runtime,
            &remaining[..2],
            "gemini-4-neon",
            false,
            false,
            true,
            4_000,
            &deprioritized,
        );
        assert_eq!(picked_small_reasoning, Some(1), "must pick reasoning-small");

        // When every remaining candidate is smaller than 386k, picks the largest context window
        // (128k reasoning-small ahead of 32k qwen2.5-7b-instruct).
        let picked_overflow = select_best_fallback_candidate(
            &runtime,
            &remaining[..2],
            "gemini-4-neon",
            false,
            false,
            true,
            386_406,
            &deprioritized,
        );
        assert_eq!(picked_overflow, Some(1));

        // When ONLY a non-reasoning model remains for a text-only prompt, gracefully falls back to it.
        let picked_degraded = select_best_fallback_candidate(
            &runtime,
            &remaining[..1],
            "gemini-4-neon",
            false,
            false,
            true,
            4_000,
            &deprioritized,
        );
        assert_eq!(picked_degraded, Some(0));

        // Vision prompt NEVER falls back to text-only qwen2.5-7b-instruct.
        let picked_vision_blocked = select_best_fallback_candidate(
            &runtime,
            &remaining[..1],
            "gemini-4-neon",
            true,
            false,
            true,
            4_000,
            &deprioritized,
        );
        assert_eq!(picked_vision_blocked, None);
    }

    #[test]
    fn parallel_fast_tool_records_own_t_end_not_slow_sibling_duration() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        struct TwoToolProvider(AtomicUsize);
        impl ProviderPort for TwoToolProvider {
            fn stream(
                &self,
                _req: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    let fast_call = ToolCall {
                        id: "call_fast".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"a.rs"}"#.into(),
                    };
                    let slow_call = ToolCall {
                        id: "call_slow".into(),
                        name: "grep_search".into(),
                        arguments: r#"{"query":"x"}"#.into(),
                    };
                    on_item(StreamItem::ToolCall(fast_call.clone()));
                    on_item(StreamItem::ToolCall(slow_call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        reasoning_blocks: Vec::new(),
                        tool_calls: vec![fast_call, slow_call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 10, "completion_tokens": 5}),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "all-done".into(),
                        reasoning_blocks: Vec::new(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 20, "completion_tokens": 4}),
                    }
                }
            }
        }

        struct FastAndSlowTools;
        impl ToolPort for FastAndSlowTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                if call.id == "call_slow" {
                    std::thread::sleep(Duration::from_millis(250));
                }
                ToolRun::Finished {
                    output: format!("ok:{}", call.id),
                    is_error: false,
                }
            }
        }

        struct NullStore;
        impl DurableStore for NullStore {
            fn commit_tool_intent(&self, _event: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _event: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _events: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(
                &self,
                _terminal: &Value,
                _projection: &Value,
            ) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }

        struct CaptureSink(Mutex<Vec<Value>>);
        impl EventSink for CaptureSink {
            fn publish(&self, event: &Value) {
                self.0.lock().unwrap().push(event.clone());
            }
        }

        let provider = TwoToolProvider(AtomicUsize::new(0));
        let tools = FastAndSlowTools;
        let store = NullStore;
        let sink = CaptureSink(Mutex::new(Vec::new()));
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cfg = SessionConfig {
            task_id: "t-timing".into(),
            attempt_id: "a-timing".into(),
            turn_id: "turn-timing".into(),
            owner_user_id: 1,
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "go")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert!(outcome.terminal_committed);
        let events = sink.0.lock().unwrap();
        let fast_complete = events
            .iter()
            .find(|e| e["type"] == "tool_complete" && e["toolCallId"] == "call_fast")
            .expect("call_fast tool_complete");
        let slow_complete = events
            .iter()
            .find(|e| e["type"] == "tool_complete" && e["toolCallId"] == "call_slow")
            .expect("call_slow tool_complete");
        assert_eq!(fast_complete["toolArgs"], json!(r#"{"path":"a.rs"}"#));
        assert_eq!(slow_complete["toolArgs"], json!(r#"{"query":"x"}"#));
        for complete in [fast_complete, slow_complete] {
            let query = complete["query"].as_str().expect("tool_complete query");
            assert!(!query.trim().is_empty() && query != "$", "query={query:?}");
        }
        let fast_dur =
            fast_complete["tEnd"].as_f64().unwrap() - fast_complete["tStart"].as_f64().unwrap();
        let slow_dur =
            slow_complete["tEnd"].as_f64().unwrap() - slow_complete["tStart"].as_f64().unwrap();
        assert!(
            slow_dur >= 200.0,
            "slow tool duration should reflect its ~250ms sleep, got {slow_dur}ms"
        );
        assert!(
            fast_dur < 150.0,
            "fast sibling tool must record its own completion tEnd (~0ms), not the 250ms slow sibling's tEnd: fast_dur={fast_dur}ms slow_dur={slow_dur}ms"
        );
    }

    #[test]
    fn post_failover_reconfigures_context_budget_and_ledger_window() {
        use super::super::agent_runner::InMemoryContextLedgerPort;
        use super::super::ledger_runtime::LedgerStorageConfig;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FailoverThenReplyProvider {
            calls: AtomicUsize,
            seen_models: Mutex<Vec<String>>,
        }
        impl ProviderPort for FailoverThenReplyProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.seen_models.lock().unwrap().push(request.model.clone());
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ProviderOutcome::HttpError {
                        status: 503,
                        partial_text: String::new(),
                        detail: "connection refused on local 32K primary".into(),
                    }
                } else {
                    on_item(StreamItem::Text("ok after failover".into()));
                    ProviderOutcome::Completed {
                        text: "ok after failover".into(),
                        reasoning_blocks: Vec::new(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 200, "completion_tokens": 12}),
                    }
                }
            }
        }

        struct EmptyTools;
        impl ToolPort for EmptyTools {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::ReadOnly
            }
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                ToolRun::Finished {
                    output: String::new(),
                    is_error: false,
                }
            }
        }

        struct NullStore;
        impl DurableStore for NullStore {
            fn commit_tool_intent(&self, _event: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn commit_tool_settlement(&self, _event: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
                Ok(())
            }
            fn record_events(&self, _events: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn settle_terminal(
                &self,
                _terminal: &Value,
                _projection: &Value,
            ) -> Result<(), StoreError> {
                Ok(())
            }
            fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
                Ok(Vec::new())
            }
            fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
            fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
                Ok(())
            }
        }

        struct NullSink;
        impl EventSink for NullSink {
            fn publish(&self, _event: &Value) {}
        }

        // Start on a dead 32K primary (`qwen2.5-7b-instruct`), with a 1M fallback
        // (`deepseek-v4.1-flash-1214`) in `model_context_windows`.
        let initial_ledger_cfg = LedgerStorageConfig::select_for_model(
            Some(32_768),
            16_384,
            1_000,
            None,
            Some("task_worker_l2"),
            0,
            false,
            true,
            Some("qwen2.5-7b-instruct"),
            Some("auto_vllm_8000"),
        );
        assert!(
            initial_ledger_cfg.b_hist_tokens < 20_000,
            "32K primary should start clamped (~14K): {}",
            initial_ledger_cfg.b_hist_tokens
        );
        let ledger_port = InMemoryContextLedgerPort::new(initial_ledger_cfg);
        let provider = FailoverThenReplyProvider {
            calls: AtomicUsize::new(0),
            seen_models: Mutex::new(Vec::new()),
        };
        let tools = EmptyTools;
        let store = NullStore;
        let sink = NullSink;
        let redactor = super::super::redaction::ExactValueRedactor::new([]);
        let cfg = SessionConfig {
            task_id: "t-failover-win".into(),
            attempt_id: "a-failover-win".into(),
            turn_id: "turn-failover-win".into(),
            owner_user_id: 1,
            primary_model: "qwen2.5-7b-instruct".into(),
            fallback_model: Some("deepseek-v4.1-flash-1214".into()),
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let mut budget = ContextBudgetConfig::new("conv-failover-win", 32_768, 16_384)
            .with_model("qwen2.5-7b-instruct", Some("auto_vllm_8000".into()));
        budget.tool_schema_tokens = 1_000;
        let runtime = RuntimeOptions {
            context_budget: Some(budget),
            model_context_windows: HashMap::from([
                ("qwen2.5-7b-instruct".into(), 32_768),
                ("deepseek-v4.1-flash-1214".into(), 1_000_000),
            ]),
            ledger: Some(LedgerBinding {
                port: &ledger_port,
                worker: None,
                conversation_id: "conv-failover-win".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        };
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "hello after local dead")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &|_| {},
            },
            &runtime,
            &CancelToken::new(),
        );
        assert!(
            outcome.terminal_committed,
            "turn must finish after failover"
        );
        assert_eq!(
            *provider.seen_models.lock().unwrap(),
            vec![
                "qwen2.5-7b-instruct".to_owned(),
                "deepseek-v4.1-flash-1214".to_owned()
            ]
        );
        // After failing over to the 1M fallback, the ledger budget must expand
        // immediately out of the dead 32K primary's ~14K amnesia clamp!
        let reconfigured = ledger_port.current_config();
        assert!(
            reconfigured.b_hist_tokens > 200_000,
            "ledger b_hist_tokens must expand to fallback's 1M window, got {}",
            reconfigured.b_hist_tokens
        );
        assert_eq!(reconfigured.policy, "subagent_swarm");
    }
}

#[cfg(test)]
mod ledger_compaction_event_tests;
#[cfg(test)]
mod prior_turn_and_h2_tests;
