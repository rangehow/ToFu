//! The engine's side-effect boundary. The loop (`session`) talks to the
//! outside world only through these traits; `host` binds them to the
//! provider network, the tool registry and the storage.v2 client
//! (`packages/tofu-storage-client`), `memory_store` and `replay` bind them to
//! a scripted session for tests and the parity harness.

use std::sync::Arc;

use serde_json::Value;

use super::cancel::CancelToken;
use super::redaction::SettlementRedactor;
use super::types::{EffectClass, Message, ProviderOutcome, ToolCall, ToolRun};

/// One provider request as the loop issues it. The wire bytes are produced
/// by the provider adapter (the P4-wire layer of this crate), never here.
/// Messages are shared (`Arc`) so the loop can hand the full history to the
/// provider — and keep it for trace/replay evidence — without deep-cloning
/// every message body on every round.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    pub model: String,
    pub messages: Vec<Arc<Message>>,
    /// 1-based model round inside the attempt.
    pub round: u32,
    /// Whether this exchange offers the session tool catalog.
    pub allow_tools: bool,
}

impl ProviderRequest {
    pub fn new(model: String, messages: Vec<Message>, round: u32, allow_tools: bool) -> Self {
        Self {
            model,
            messages: messages.into_iter().map(Arc::new).collect(),
            round,
            allow_tools,
        }
    }
}

/// The exact managed section and its admission callback for one provider request.
pub struct WorkingFactWireInput<'a> {
    pub(crate) position: usize,
    pub(crate) content: &'a str,
    pub(crate) admit: &'a mut dyn FnMut() -> bool,
    pub(crate) returned: bool,
}

impl WorkingFactWireInput<'_> {
    pub(crate) fn without_section(&self, request: &ProviderRequest) -> ProviderRequest {
        let mut base = request.clone();
        base.messages.remove(self.position);
        base
    }
}

/// Incremental output observed while a request streams.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    Text(String),
    /// Incremental thinking / reasoning delta emitted live.
    Thinking(String),
    /// A tool call whose arguments finished streaming (announced live).
    ToolCall(super::types::ToolCall),
    /// Partial provider-reported usage observed before stream termination
    /// (e.g. Anthropic `message_start` or Gemini `usageMetadata` prior to abort).
    Usage(Value),
}

/// Evidence for one physical metered request. Entering transport means
/// ambiguous failures may have spent funds even when usage is unavailable.
#[derive(Default)]
pub struct MeteredChatEvidence {
    pub entered_transport: bool,
    pub usage: Option<Value>,
}

pub trait ProviderPort: Send + Sync {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome;

    fn stream_with_working_fact_input(
        &self,
        request: &ProviderRequest,
        input: &mut WorkingFactWireInput<'_>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream(&input.without_section(request), on_item, cancel)
    }

    /// The authoring exchange owned by the Session's retry policy.
    fn stream_reply(
        &self,
        request: &ProviderRequest,
        facts: Option<&mut WorkingFactWireInput<'_>>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match facts {
            Some(facts) => self.stream_with_working_fact_input(request, facts, on_item, cancel),
            None => self.stream(request, on_item, cancel),
        }
    }

    /// The metered wire port must authorize the sealed exchange before it sends.
    fn stream_authorized_metered_chat(
        &self,
        _request: &ProviderRequest,
        _on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
        _output_cap: u64,
        _authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        (
            ProviderOutcome::Internal {
                detail: "The metered provider is unavailable".into(),
            },
            MeteredChatEvidence::default(),
        )
    }

    fn stream_authorized_metered_messages(
        &self,
        _request: &ProviderRequest,
        _on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
        _output_cap: u64,
        _authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        (
            ProviderOutcome::Internal {
                detail: "The metered provider is unavailable".into(),
            },
            MeteredChatEvidence::default(),
        )
    }
}

/// A waiting tool whose request must be committed and published before it runs.
pub struct PreparedHumanGuidance<'a> {
    pub question: String,
    pub response_type: String,
    pub options: Vec<Value>,
    pub wait: Box<dyn FnOnce() -> ToolRun + Send + 'a>,
}

/// Serializes a live tool event through the owning Session and acknowledges
/// only events committed to the same stream as its tool intent.
pub(super) const FILE_WRITE_PREPARED: &str = "project_file_write_prepared";

pub type ToolEventPublisher = std::sync::Arc<
    dyn Fn(&'static str, Value) -> Option<std::sync::mpsc::Receiver<bool>> + Send + Sync,
>;

pub struct WorkingFactInput {
    pub(crate) message: Message,
    pub(crate) references: serde_json::Map<String, Value>,
    pub(crate) requires_confirmation: bool,
}

/// Compact append-only tail notice emitted when an MCP server's tool catalog
/// changes mid-turn (`notifications/tools/list_changed`). Appended strictly at
/// the tail of the message list so the Round-0 system prompt and Round-0 wire
/// `tools` array prefix remain 100% byte-identical for LLM KV caches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCatalogTailNotice {
    pub generation: u64,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub text: String,
}

pub trait ToolPort: Send + Sync {
    /// Workspace root the tool host resolves relative paths against, when one
    /// is bound. Used only to enrich failure diagnostics; replay/test ports
    /// have no filesystem workspace and keep the default `None`.
    fn workspace(&self) -> Option<&std::path::Path> {
        None
    }

    /// Plan Mode rejects provider tool output before tool announcement or entry.
    fn planner_text_only(&self) -> bool {
        false
    }

    fn attended_tool_limit(&self) -> Option<u64> {
        None
    }

    /// Cheap pre-check so the session loop skips `estimate_messages_tokens`
    /// on rounds where no working-fact context is attached. Defaults to `true`
    /// so mock `ToolPort`s overriding `select_working_fact_input` always run.
    fn has_working_facts(&self) -> bool {
        true
    }

    fn select_working_fact_input(
        &self,
        _tokens: u64,
        _cancel: &CancelToken,
    ) -> Option<WorkingFactInput> {
        None
    }

    fn prepare_working_fact_input(&self, _input: &WorkingFactInput, _cancel: &CancelToken) -> bool {
        false
    }

    fn confirm_working_fact_input(&self, _input: &WorkingFactInput, _cancel: &CancelToken) {}

    fn run_with_live_events(
        &self,
        call: &ToolCall,
        round: u32,
        _operation_id: &str,
        _publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_in_round(call, round, cancel)
    }

    /// Execute a call with its per-tool occurrence `round`, zero-based
    /// originating model round `llm_round`, and live event publisher.
    fn run_with_live_events_in_llm_round(
        &self,
        call: &ToolCall,
        round: u32,
        _llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_with_live_events(call, round, operation_id, publish, cancel)
    }

    /// Variant of [`Self::run_with_live_events_in_llm_round`] that forwards
    /// already-parsed JSON arguments so implementations skip redundant JSON
    /// parsing on the hot path.
    #[allow(clippy::too_many_arguments)]
    fn run_with_live_events_in_llm_round_parsed(
        &self,
        call: &ToolCall,
        _parsed_args: Option<&Value>,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_with_live_events_in_llm_round(
            call,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }

    fn prepare_human_guidance<'a>(
        &'a self,
        _call: &ToolCall,
        _guidance_id: &str,
        _cancel: &'a CancelToken,
    ) -> Result<Option<PreparedHumanGuidance<'a>>, String> {
        Ok(None)
    }

    fn effect_class(&self, name: &str) -> EffectClass;

    /// Recovery policy declared for `name` (defaults to `RecoveryPolicy::from(effect_class)`).
    fn recovery_policy(&self, name: &str) -> super::tool_effect::RecoveryPolicy {
        super::tool_effect::RecoveryPolicy::from(self.effect_class(name))
    }

    /// Return the normalized set of target paths when a mutating tool call
    /// exclusively mutates a finite set of local file paths (enabling disjoint-path
    /// parallel wave scheduling in `session::run_tools`). Returning `None` treats
    /// the call as an opaque mutation barrier.
    fn mutating_target_paths(&self, call: &ToolCall) -> Option<Vec<std::path::PathBuf>> {
        default_mutating_target_paths(call)
    }

    /// A read that needs a committed interaction event starts only after the
    /// provider round ends and the live event publisher is available.
    fn requires_live_events(&self, _name: &str) -> bool {
        false
    }

    /// Some read arguments bind task-local evidence. Such calls enter only
    /// through the admitted round that can settle their provenance.
    fn permits_speculation(&self, _call: &ToolCall) -> bool {
        true
    }

    /// Variant of [`Self::permits_speculation`] receiving already-parsed JSON
    /// arguments.
    fn permits_speculation_parsed(&self, call: &ToolCall, _parsed_args: Option<&Value>) -> bool {
        self.permits_speculation(call)
    }

    /// Bind an existing invocation to a durably offloaded body and its exact preview.
    fn stage_offloaded_result(
        &self,
        _round: u32,
        _call: &ToolCall,
        _artifact: &str,
        _body: &str,
        _preview: &str,
    ) {
    }

    /// Notify the tool host after the canonical completion event has committed.
    fn committed_result(&self, _event: &Value, _sequence: Option<u64>, _cancel: &CancelToken) {}

    /// A consecutive successful repeat identified by the session's existing
    /// cycle detector. Only a request projection may use this hint.
    fn note_repeated_result(&self, _prior: &str, _call: &ToolCall, _text: &str, _digest: [u8; 32]) {
    }

    /// Project committed results on the provider's copy of the visible history.
    /// Call identities, durable history and checkpoint messages stay intact.
    fn project_tool_results(&self, _messages: &mut [Arc<Message>]) {}

    /// Runs one call. Must observe `cancel` and report `Cancelled{entered}`
    /// itself; the engine never abandons a running call.
    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun;

    /// Variant of [`Self::run`] receiving already-parsed JSON arguments.
    fn run_parsed(
        &self,
        call: &ToolCall,
        _parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run(call, cancel)
    }

    /// Execute a call with its verified round identity.
    fn run_in_round(&self, call: &ToolCall, _round: u32, cancel: &CancelToken) -> ToolRun {
        self.run(call, cancel)
    }

    /// Variant of [`Self::run_in_round`] receiving already-parsed JSON arguments.
    fn run_in_round_parsed(
        &self,
        call: &ToolCall,
        _parsed_args: Option<&Value>,
        round: u32,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_in_round(call, round, cancel)
    }

    /// Drain any sub-agent ledger frames completed during the just-finished tool
    /// batch so the session can fold their receipts after committing the round's
    /// `[Assistant(tool_call), ToolResult]` spans in chronological order.
    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        Vec::new()
    }

    /// Drain any verified images staged by visual inspection or cinema tools
    /// (`inspect_image`, `inspect_video`, contact sheets, `read_file` on images)
    /// during the just-finished tool batch so the session can inject a synthetic
    /// meta user message carrying the images (compatible with OpenAI Chat /
    /// OpenCode Go / Responses / Anthropic / Gemini).
    fn drain_pending_tool_images(&self) -> Vec<(String, super::types::MessageImage)> {
        Vec::new()
    }

    /// Discard any staged tool images produced by speculative read-only calls
    /// whose provider stream was cancelled, dropped, or length-truncated before
    /// settlement so they never leak into a later round.
    fn discard_pending_tool_images(&self) {
        let _ = self.drain_pending_tool_images();
    }

    /// Take completed durable background-command receipts whose outputs were
    /// returned to the model by the settled `poll` / `check_background_command`
    /// call `tool_call_id`. The session loop tracks them for deferred provider
    /// consumption confirmation without injecting a duplicate user message.
    #[allow(private_interfaces)]
    fn take_polled_background_receipts(
        &self,
        _tool_call_id: &str,
    ) -> Vec<super::tools::command_background_wake::BackgroundReceipt> {
        Vec::new()
    }

    /// Discard any staged polled background receipts from speculative read-only
    /// calls whose provider stream was cancelled, dropped, or length-truncated.
    fn discard_polled_background_receipts(&self) {}

    /// Drain any mid-turn MCP tool catalog delta (`notifications/tools/list_changed`)
    /// observed since the previous round. Returning `Some` appends a compact
    /// tail notice without mutating the Round-0 system prompt or wire `tools` prefix.
    fn drain_mcp_catalog_delta(&self) -> Option<McpCatalogTailNotice> {
        None
    }

    /// Notify the tool host that conversation context has been compacted (epoch
    /// advanced) so any epoch-scoped deduplication caches (e.g. fresh-unchanged
    /// `read_file` receipts) invalidate automatically.
    fn on_context_compacted(&self) {}

    /// Take any non-model dual-channel evidence metadata (structured `results`
    /// rows and/or updated Turn `evidenceLedger` snapshot) emitted by the just-settled
    /// tool call. Kept strictly out of LLM message history.
    fn take_tool_evidence_delta(
        &self,
        _tool_call_id: &str,
    ) -> Option<super::evidence_ledger::ToolEvidenceDelta> {
        None
    }
}

/// Decision returned by [`HarnessHook::before_tool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    /// Proceed with effect planning and execution.
    Continue,
    /// Refuse the tool call cleanly before effect entry with a model-visible reason.
    Refuse { reason: String },
}

/// Decision returned by [`HarnessHook::before_settle`] before the session loop
/// accepts terminal completion on a text-only model answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleDecision {
    /// Accept the model's final answer and commit terminal `done`.
    Accept,
    /// Veto premature completion and inject deterministic feedback as a
    /// synthetic meta user message so the model repairs the failure in a new round.
    ContinueWithFeedback(String),
}

/// First-class composable lifecycle hook seam executed inside [`super::session`]
/// without duplicating loop logic. Attach via
/// [`super::session::RuntimeOptions::with_hook`].
pub trait HarnessHook: Send + Sync {
    /// Returns `true` when this hook's [`Self::before_tool`] can refuse, mutate
    /// external state on, or must observe read-only tool calls *before* they
    /// begin executing.
    ///
    /// Hooks that only intercept mutating tools (e.g. `ShadowGitCheckpointHook`)
    /// or only observe settled results in [`Self::after_tool`] /
    /// [`Self::on_round_complete`] keep the default `false`, preserving full
    /// streaming speculative read-only parallelism in [`super::session`].
    fn intercepts_readonly_speculation(&self) -> bool {
        false
    }

    /// Invoked immediately before a tool call enters effect planning/execution.
    fn before_tool(&self, _round: u32, _call: &ToolCall, _cancel: &CancelToken) -> HookDecision {
        HookDecision::Continue
    }

    /// Invoked after a tool call settles with its final redacted result.
    /// Returning `Some(feedback)` appends non-empty model-visible feedback as a
    /// separate transient `is_meta` user message after the round's tool results
    /// without mutating committed `toolContent`.
    fn after_tool(
        &self,
        _round: u32,
        _call: &ToolCall,
        _result: &str,
        _is_error: bool,
        _cancel: &CancelToken,
    ) -> Option<String> {
        None
    }

    /// Invoked when an accepted model round finishes (either final answer or after its tool batch).
    fn on_round_complete(
        &self,
        _round: u32,
        _model: &str,
        _tool_call_count: usize,
        _finish_reason: &str,
    ) {
    }

    /// Invoked once before the session loop accepts terminal completion on a
    /// text-only answer (`tool_calls.is_empty()`). Returning
    /// [`SettleDecision::ContinueWithFeedback`] vetoes premature settlement and
    /// injects exact feedback into the next round of the same loop.
    fn before_settle(
        &self,
        _round: u32,
        _final_text: &str,
        _cancel: &CancelToken,
    ) -> SettleDecision {
        SettleDecision::Accept
    }
}

/// Structured outcome of one [`CommandVerificationHook`] check execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandVerificationOutcome {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
    pub error_kind: Option<String>,
}

/// Deterministic [`HarnessHook`] implementing [`HarnessHook::before_settle`] by
/// executing a concrete `verification_command` directly in the workspace or
/// isolated Git worktree.
///
/// Exits 0 -> accepts settlement and records `passed() == true`.
/// Non-zero exit / spawn failure -> vetoes settlement and injects exact exit
/// code, stdout, and stderr back into the agent loop for self-repair (bounded
/// solely by the existing turn/attempt liveness and cancellation contract).
pub struct CommandVerificationHook {
    workspace: std::path::PathBuf,
    command: String,
    owner_user_id: u64,
    task_id: String,
    last_passed: std::sync::atomic::AtomicBool,
    runs: std::sync::atomic::AtomicU32,
    last_outcome: std::sync::Mutex<Option<CommandVerificationOutcome>>,
}

impl CommandVerificationHook {
    pub fn new(workspace: impl Into<std::path::PathBuf>, command: impl Into<String>) -> Self {
        Self {
            workspace: workspace.into(),
            command: command.into(),
            owner_user_id: 0,
            task_id: String::new(),
            last_passed: std::sync::atomic::AtomicBool::new(false),
            runs: std::sync::atomic::AtomicU32::new(0),
            last_outcome: std::sync::Mutex::new(None),
        }
    }

    pub fn with_identity(mut self, owner_user_id: u64, task_id: impl Into<String>) -> Self {
        self.owner_user_id = owner_user_id;
        self.task_id = task_id.into();
        self
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    pub fn passed(&self) -> bool {
        self.last_passed.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn runs(&self) -> u32 {
        self.runs.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn last_outcome(&self) -> Option<CommandVerificationOutcome> {
        self.last_outcome
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Execute the verification command synchronously inside `self.workspace`,
    /// observing `cancel` cleanly via the shared process-group command runner.
    pub fn run_check(&self, round: u32, cancel: &CancelToken) -> CommandVerificationOutcome {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if cancel.is_cancelled() {
            let outcome = CommandVerificationOutcome {
                command: self.command.clone(),
                passed: false,
                exit_code: None,
                signal: None,
                cancelled: true,
                stdout: String::new(),
                stderr: String::new(),
                error_kind: Some("cancelled".to_owned()),
            };
            self.last_passed
                .store(false, std::sync::atomic::Ordering::Release);
            *self.last_outcome.lock().unwrap_or_else(|p| p.into_inner()) = Some(outcome.clone());
            return outcome;
        }
        let spec = super::tools::command::CommandSpec {
            command: self.command.clone(),
            cwd: self.workspace.clone(),
            timeout: None,
            extra_env: Default::default(),
            owner_user_id: self.owner_user_id,
            task_id: self.task_id.clone(),
            tool_call_id: format!("before-settle-verify:r{round}"),
            registry: None,
        };
        let raw = super::tools::command::execute_command(&spec, cancel);
        let passed = !raw.is_error() && raw.exit_code == Some(0);
        let outcome = CommandVerificationOutcome {
            command: self.command.clone(),
            passed,
            exit_code: raw.exit_code,
            signal: raw.signal,
            cancelled: raw.cancelled,
            stdout: raw.stdout,
            stderr: raw.stderr,
            error_kind: raw.error_kind,
        };
        self.last_passed
            .store(passed, std::sync::atomic::Ordering::Release);
        *self.last_outcome.lock().unwrap_or_else(|p| p.into_inner()) = Some(outcome.clone());
        outcome
    }

    pub fn format_failure_feedback(outcome: &CommandVerificationOutcome) -> String {
        let status_summary = match (outcome.exit_code, outcome.signal, &outcome.error_kind) {
            (Some(code), _, _) => format!("exit code {code}"),
            (None, Some(sig), _) => format!("signal {sig}"),
            (None, None, Some(kind)) => format!("error ({kind})"),
            (None, None, None) => "non-zero exit".to_owned(),
        };
        let mut msg = format!(
            "[VERIFICATION GATE FAILED]\n\
             Settlement was rejected because the required verification command did not exit 0.\n\
             Command: `{}`\n\
             Status: {status_summary}\n",
            outcome.command
        );
        if !outcome.stdout.trim().is_empty() {
            let bounded = super::tool_output_budget::bound_and_redact(
                outcome.stdout.trim_end(),
                16_384,
                40,
                &[],
            );
            msg.push_str("\n--- stdout ---\n");
            msg.push_str(&bounded.text);
            msg.push('\n');
        }
        if !outcome.stderr.trim().is_empty() {
            let bounded = super::tool_output_budget::bound_and_redact(
                outcome.stderr.trim_end(),
                16_384,
                40,
                &[],
            );
            msg.push_str("\n--- stderr ---\n");
            msg.push_str(&bounded.text);
            msg.push('\n');
        }
        msg.push_str(
            "\nFix the underlying root cause in the workspace so the verification command exits 0, then conclude.",
        );
        msg
    }
}

impl HarnessHook for CommandVerificationHook {
    fn before_settle(&self, round: u32, _final_text: &str, cancel: &CancelToken) -> SettleDecision {
        let outcome = self.run_check(round, cancel);
        if outcome.passed {
            SettleDecision::Accept
        } else {
            SettleDecision::ContinueWithFeedback(Self::format_failure_feedback(&outcome))
        }
    }
}

/// A storage failure as the storage.v2 client reports it
/// (`tofu_storage_client::StorageError`): the code is the contract code,
/// `transient` is `is_transient()`, `not_dispatched` is the literal
/// `request_not_dispatched == true`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreError {
    pub code: String,
    pub message: String,
    pub transient: bool,
    pub not_dispatched: bool,
}

/// Durable operations the engine needs. The storage adapter compiles these
/// values into existing semantic operations over StorageV2Client (which owns
/// write-time redaction); it never forwards a guessed engine envelope.
/// Terminal event and full projection commit together. Checkpoints first
/// create a pending archive, then atomically adopt its completed view/receipt.
/// Steer reads observe committed records; confirmation and requeue borrow
/// the application's existing projection and scheduled-Turn admission owners.
pub trait DurableStore: Send + Sync {
    /// Commit a tool-effect intent before the effect enters.
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError>;
    /// Commit a tool-effect settlement (result already redacted).
    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError>;
    /// Return the authoritative `(content, thinking)` presentation lanes already
    /// committed to the durable Turn projection, when this store maintains one.
    fn committed_presentation(&self) -> Option<(String, String)> {
        None
    }
    /// Commit a round checkpoint (the protocol-valid history boundary).
    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError>;
    /// Commit a context-compaction archive (original transcript + compacted view).
    /// Defaults to `save_checkpoint` for in-memory/test stores; `StorageV2DurableStore`
    /// overrides this to write a `window` compaction archive directly.
    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        self.save_checkpoint(archive)
    }
    /// Commit non-terminal events of a round.
    fn record_events(&self, events: &[Value]) -> Result<(), StoreError>;
    /// Record events and, where the authority exposes them, return the exact
    /// durable task-log sequences in the same order.
    fn record_event_sequences(&self, events: &[Value]) -> Result<Option<Vec<u64>>, StoreError> {
        self.record_events(events)?;
        Ok(None)
    }
    /// Offer the resident's completed plain-text model history for the same
    /// terminal commit. Stores without continuation publication ignore it.
    fn stage_completed_model_view(
        &self,
        _turn_id: &str,
        _model: &str,
        _content: &str,
        _messages: &[Arc<Message>],
        _compacted: bool,
        _applied_scheduled_request: Option<&str>,
    ) {
    }
    /// Commit the terminal event and the Turn's terminal projection together.
    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError>;
    /// Steers committed for this attempt and not yet consumed, in order.
    fn take_steers(&self) -> Result<Vec<Value>, StoreError>;
    /// Resolve a nonhuman report's full body from its same-conversation notice.
    fn read_router_report_steer(
        &self,
        _witness: &tofu_contracts::router_report_notice::SteerWitness,
        _command: &str,
        _preview: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
    /// Persist delivery against the original block identities after a verified
    /// provider return. The host owns the existing steer projection writer.
    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError>;
    /// Return unconsumed steers to the conversation queue (failed settlement).
    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError>;
    /// Pending owner-scoped durable `background_receipt` rows for this
    /// conversation, in delivery order, to inject at the round boundary.
    /// Default empty for stores without the conversation queue lane
    /// (replay/memory/headless/subagent/planner).
    #[allow(private_interfaces)]
    fn take_background_receipts(
        &self,
    ) -> Result<Vec<super::tools::command_background_wake::BackgroundReceipt>, StoreError> {
        Ok(Vec::new())
    }
    /// Register a confirmed batch of durable background-command receipts as
    /// consumed after a verified provider return (`RoundEnd::Answer`),
    /// mirroring `confirm_steers`: the store attaches `background_command_ack`
    /// directly onto that round's `background_command_inject` event record so
    /// the `_bgCommandInjects` evidence block commits and the exact queue rows
    /// are removed in one atomic storage transaction. Default no-op for stores
    /// without the queue lane.
    fn confirm_background_receipts(
        &self,
        _round: u32,
        _deliveries: &[(String, String)],
    ) -> Result<(), StoreError> {
        Ok(())
    }
}

/// Where emitted events go after their durable commit (SSE/push mirrors).
pub trait EventSink: Send + Sync {
    fn publish(&self, event: &Value);
    /// Whether this sink discards every published event. A redacting boundary
    /// can skip scanning payloads that will never be observed.
    fn discards_events(&self) -> bool {
        false
    }
}

/// No-op [`EventSink`] used when the storage authority itself wakes SSE and
/// commit-watch subscribers atomically inside `turn.event.record`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullEventSink;

impl EventSink for NullEventSink {
    fn publish(&self, _event: &Value) {}
    fn discards_events(&self) -> bool {
        true
    }
}

/// Single live-publication boundary for every engine event: redact known
/// credentials (task-owner set) from all strings before forwarding the event
/// to the underlying sink. Durable history is redacted by the storage write
/// seam; this boundary covers live mirrors that bypass that seam.
pub struct RedactingEventSink<'a> {
    inner: &'a dyn EventSink,
    redactor: &'a dyn SettlementRedactor,
    owner_user_id: u64,
}

impl<'a> RedactingEventSink<'a> {
    pub fn new(
        inner: &'a dyn EventSink,
        redactor: &'a dyn SettlementRedactor,
        owner_user_id: u64,
    ) -> Self {
        Self {
            inner,
            redactor,
            owner_user_id,
        }
    }
}

impl EventSink for RedactingEventSink<'_> {
    fn publish(&self, event: &Value) {
        if self.inner.discards_events() {
            return;
        }
        let redacted = self.redactor.redact_value(self.owner_user_id, event);
        self.inner.publish(&redacted);
    }
}

/// Outcome of checking an interactive human-approval policy gate before a tool
/// enters its durable `tool_effect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Proceed normally (either no approval required or human approved).
    Approved,
    /// Human denied or gate refused before effect entry.
    Denied(String),
    /// Turn was cancelled while waiting on the approval gate.
    Cancelled,
}

/// Optional human-approval gate hook checked before mutating tool entry.
pub trait ApprovalGatePort: Send + Sync {
    /// Returns whether `call` requires explicit human approval.
    fn requires_approval(&self, call: &ToolCall) -> bool;
    /// Blocks cancellably until the owner answers the approval gate (via
    /// `command_control_v1` `guidance_answer`) or `cancel` fires.
    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision;
}

/// One execution frame of the unified context ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerFrame {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub frame_id: u64,
}

/// Exact view-state watermark `(ledger_generation, sealed_count, active_watermark)`
/// returned by the ledger authority so the session loop can append delta messages
/// incrementally to its cached request view whenever the compiled prefix is
/// unchanged, and invalidate strictly on generation/compaction/seal change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerViewWatermark {
    pub ledger_generation: u64,
    pub sealed_count: u64,
    pub active_watermark: u64,
}

/// Compiled four-layer context view paired with its optional exact view-state
/// watermark and whether the trailing span resides in the L0 verbatim tail.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompiledRoundContext {
    pub messages: Vec<Value>,
    pub watermark: Option<LedgerViewWatermark>,
    pub last_span_is_l0: bool,
}

/// Archive work and exact view-state watermark returned by `append_round_group`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LedgerTickets {
    pub soft_seal: Option<Value>,
    pub era_rollup: Option<Value>,
    pub sync_fallback_episodes: usize,
    pub sync_fallback_eras: usize,
    /// Exact `(ledger_generation, sealed_count, active_watermark)` reported by
    /// the authority after committing this group (`None` forces conservative
    /// full recompile on ports that do not emit watermarks).
    pub view_watermark: Option<LedgerViewWatermark>,
    /// `true` when passive recall attached `<recalled_archive_evidence>` to an
    /// appended user span (requiring a recompile so the recalled evidence is
    /// visible in the next model request).
    pub has_recalled_attachment: bool,
    /// First sequence number assigned by this `append_round_group` commit
    /// (`Some(1)` proves the ledger frame was empty prior to this commit).
    pub seq_start: Option<u64>,
}

/// The engine's context-ledger boundary. The host adapter compiles these
/// values into the existing `turn.ledger.*` / `turn.frame.fold` storage
/// operations over `StorageV2Client`; the loop itself stays sans-IO.
pub trait ContextLedgerPort: Send + Sync {
    /// Align watermarks before a genuinely resumed/recovered attempt.
    /// `resume_token` scopes the idempotency key per recovery attempt so a
    /// second crash recovery executes instead of replaying the first receipt.
    fn settle_cold_resume(&self, frame: &LedgerFrame, resume_token: &str)
        -> Result<(), StoreError>;
    /// Append one atomic `TurnGroup` (an assistant round plus its tool
    /// results, a user turn, or a steer receipt).
    fn append_round_group(
        &self,
        frame: &LedgerFrame,
        group_token: &str,
        spans: &[Value],
    ) -> Result<LedgerTickets, StoreError>;
    /// Compile the four-layer view with `mode = normal`.
    fn compile_round_context(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
    ) -> Result<Vec<Value>, StoreError>;
    /// Compile the four-layer view along with its exact [`LedgerViewWatermark`]
    /// when supported by the storage authority. Defaults to delegating to
    /// [`Self::compile_round_context`] with `None` watermark.
    fn compile_round_context_with_watermark(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
    ) -> Result<CompiledRoundContext, StoreError> {
        Ok(CompiledRoundContext {
            messages: self.compile_round_context(frame, system_prompt)?,
            watermark: None,
            last_span_is_l0: false,
        })
    }
    /// Fold a finished sub-agent child frame into one parent `SubFrameReceipt`
    /// after the current tool batch has been appended in chronological order.
    fn fold_subframe(
        &self,
        _frame: &LedgerFrame,
        _child_frame_id: u64,
        _receipt_text: &str,
        _fold_token: &str,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    /// Emergency synchronous compaction when the provider rejects a compiled
    /// ledger prompt with `ContextOverflow`. Returns `Ok(Some(messages))` with
    /// a newly compiled reduced view, or `Ok(None)` when the port delegates
    /// shrinking to the session's in-memory compactor.
    fn emergency_compact_context(
        &self,
        _frame: &LedgerFrame,
        _system_prompt: &str,
        _compact_token: &str,
    ) -> Result<Option<Vec<Value>>, StoreError> {
        Ok(None)
    }
    /// Recompute the frame's working-history budget (`b_hist_tokens`) when an
    /// in-flight turn fails over to a fallback model with a different context
    /// window or pricing-tier cliff (e.g. from a dead 32K local endpoint onto a
    /// 200K/1M cloud model, or down to a smaller fallback). Preserves the
    /// existing ledger policy and dispatch-coordinator cap.
    fn reconfigure_for_model(
        &self,
        _context_window: u64,
        _max_output_tokens: u64,
        _fixed_overhead_tokens: u64,
        _model_id: &str,
        _provider_id: Option<&str>,
    ) {
    }
}

/// Lexical path extraction for standard single/multi-file mutating tools so
/// causal wave scheduling can run disjoint-path writes/edits concurrently even
/// under custom or mock `ToolPort` implementations.
pub(crate) fn default_mutating_target_paths(call: &ToolCall) -> Option<Vec<std::path::PathBuf>> {
    fn normalize_lexical(raw: &str) -> Option<std::path::PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX) {
            return Some(std::path::PathBuf::from(trimmed));
        }
        let mut out = std::path::PathBuf::new();
        for comp in std::path::Path::new(trimmed).components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(part) => out.push(part),
                std::path::Component::ParentDir => {
                    if !out.pop() {
                        out.push("..");
                    }
                }
                std::path::Component::RootDir => out.push(comp.as_os_str()),
                std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            }
        }
        (!out.as_os_str().is_empty()).then_some(out)
    }

    let args: Value = serde_json::from_str(&call.arguments).ok()?;
    let mut paths = Vec::new();
    match call.name.as_str() {
        "write_file" | "delete_file" => {
            let raw = args
                .get("path")
                .or_else(|| args.get("Path"))
                .and_then(Value::as_str)?;
            paths.push(normalize_lexical(raw)?);
        }
        "edit_file" | "multi_edit" => {
            let default_path = args
                .get("path")
                .or_else(|| args.get("Path"))
                .and_then(Value::as_str);
            if let Some(batch) = args.get("edits").and_then(Value::as_array) {
                if batch.is_empty() {
                    return None;
                }
                for item in batch {
                    let raw = item
                        .get("path")
                        .or_else(|| item.get("Path"))
                        .and_then(Value::as_str)
                        .or(default_path)?;
                    paths.push(normalize_lexical(raw)?);
                }
            } else {
                paths.push(normalize_lexical(default_path?)?);
            }
        }
        "move_file" => {
            let src = args
                .get("source")
                .or_else(|| args.get("from"))
                .or_else(|| args.get("src"))
                .and_then(Value::as_str)?;
            let dst = args
                .get("destination")
                .or_else(|| args.get("to"))
                .or_else(|| args.get("dst"))
                .and_then(Value::as_str)?;
            paths.push(normalize_lexical(src)?);
            paths.push(normalize_lexical(dst)?);
        }
        _ => return None,
    }
    (!paths.is_empty()).then_some(paths)
}

/// Background compaction work, dispatched after a committed append. Both
/// methods must be non-blocking: a full in-flight queue returns `false`.
pub trait CompactionWorkerPort: Send + Sync {
    fn enqueue_soft_episode(&self, frame: &LedgerFrame, ticket: &Value) -> bool;
    fn enqueue_era_rollup(&self, frame: &LedgerFrame, ticket: &Value) -> bool;
}
