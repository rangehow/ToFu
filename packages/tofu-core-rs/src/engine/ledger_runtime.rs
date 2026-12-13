//! Unified context-ledger runtime: storage adapter (`StorageLedgerPort`) and
//! resident background compaction worker (`ResidentCompactionWorker`).
//!
//! Shared by both `execution_host` (`NativeEnginePortsFactory`) and
//! `tofu-engine serve` (`ServeContext`) so every execution host owns one
//! storage adapter and one process-wide background archival pool instead of
//! spawning per-task OS threads.
//!
//! Invariants:
//! * single-flight per `(owner, conversation, frame, is_era)`, so a slow
//!   summary never queues a second identical job;
//! * a bounded `sync_channel`, so a full queue drops the ticket instead of
//!   blocking the model loop;
//! * it always seals exactly the complete-TurnGroup range the server
//!   returned (`actual_seq_end`), never the wider ticket range;
//! * follow-up `soft_seal_ticket` / `era_rollup_ticket` returned by
//!   `seal_episode` / `seal_era` are chained onto the pool immediately so a
//!   truncated 512 KiB slice or a 16th episode drains without waiting for
//!   another main-loop turn;
//! * two summary attempts, then `fallback_deterministic: true`, so progress
//!   is guaranteed while every provider is unavailable;
//! * a stale CAS (`StaleCasRejected`) drops an expired result; the main loop
//!   already advanced the watermark.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_memory::project_memory::compaction::{
    ArchiveSnapshotInput, CrystallizeReport, EpisodeCrystallizeInput, EraCrystallizeInput,
};
use tofu_memory::project_memory::{
    compute_source_fingerprint, ActorClass, CreateMemoryRequest, EvidenceAnchor, MemoryKind,
    ProjectMemoryStore, ReviewState, TrustClass, Visibility,
};
use tofu_storage_client::{StorageError, StorageV2Client};

use super::cancel::CancelToken;
use super::ports::{
    CompactionWorkerPort, ContextLedgerPort, LedgerFrame, LedgerTickets, ProviderPort,
    ProviderRequest, StoreError, StreamItem,
};
use super::seal_codec::{
    format_episode_seal_prompt, format_era_rollup_prompt, validate_episode_seal,
    validate_era_rollup, EpisodeRollupInput, SpanSummaryInput, EPISODE_SEAL_SYSTEM_PROMPT,
    ERA_ROLLUP_SYSTEM_PROMPT,
};
use super::types::{Message, ProviderOutcome, Role};

/// The task book fixes two background OS threads per process for archival work.
pub const COMPACTION_WORKER_THREADS: usize = 2;
/// Bounded ticket queue; a full queue returns `false`, never blocks.
pub const COMPACTION_QUEUE_DEPTH: usize = 128;
/// One lightweight summary attempt plus one transient retry.
pub const SUMMARIZER_ATTEMPTS: usize = 2;
const LOAD_SLICE_DEADLINE: Duration = Duration::from_secs(30);
const SEAL_DEADLINE: Duration = Duration::from_secs(30);

fn store_error(error: StorageError) -> StoreError {
    StoreError {
        code: error.code,
        message: error.message,
        transient: error.retryable,
        not_dispatched: error.request_not_dispatched,
    }
}

fn stale_cas(error: &StorageError) -> bool {
    error.code == "database_conflict" && error.message.contains("StaleCasRejected")
}

/// The three storage calls the background worker makes. The production
/// implementation is the shared `StorageV2Client`; tests inject truncation,
/// CAS and slow-model behaviour without a daemon.
pub trait CompactionStorage: Send + Sync {
    fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError>;
    fn seal_episode(
        &self,
        payload: &Map<String, Value>,
        command_id: &str,
    ) -> Result<Value, StorageError>;
    fn seal_era(
        &self,
        payload: &Map<String, Value>,
        command_id: &str,
    ) -> Result<Value, StorageError>;
}

pub struct ClientCompactionStorage {
    client: Arc<StorageV2Client>,
}

impl ClientCompactionStorage {
    pub fn new(client: Arc<StorageV2Client>) -> Self {
        Self { client }
    }
}

impl CompactionStorage for ClientCompactionStorage {
    fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError> {
        self.client.query(
            "turn.compaction.load_slice",
            Some(payload),
            Some(LOAD_SLICE_DEADLINE),
            None,
        )
    }

    fn seal_episode(
        &self,
        payload: &Map<String, Value>,
        command_id: &str,
    ) -> Result<Value, StorageError> {
        self.client.command(
            "turn.compaction.seal_episode",
            Some(payload),
            Some(command_id),
            Some(SEAL_DEADLINE),
        )
    }

    fn seal_era(
        &self,
        payload: &Map<String, Value>,
        command_id: &str,
    ) -> Result<Value, StorageError> {
        self.client.command(
            "turn.compaction.seal_era",
            Some(payload),
            Some(command_id),
            Some(SEAL_DEADLINE),
        )
    }
}

/// One frame's ledger defaults. `b_hist_tokens` is the compiled history
/// budget; `policy` is one of the four shipped presets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerStorageConfig {
    pub b_hist_tokens: u32,
    pub policy: String,
}

impl Default for LedgerStorageConfig {
    fn default() -> Self {
        Self {
            b_hist_tokens: 120_000,
            policy: "coding_react".to_owned(),
        }
    }
}

/// Pricing-tier cliff boundary (272K tokens): above this threshold, 1M-context
/// frontier models double their per-token input rate, so the ledger caps
/// working history comfortably below the cliff unless explicitly overridden.
pub const LONG_CONTEXT_PRICE_CLIFF_TOKENS: u64 = 272_000;
/// Dispatch-only coordinators (`GlobalRouterL0`, `ProjectCoordinatorL1`,
/// `AttendedCoordinator`, `Watchdog`) stay bounded at 180K working history so
/// long-horizon orchestration never bloats cost or degrades instruction recall.
pub const DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS: u64 = 180_000;

fn is_dispatch_coordinator_role(session_role: Option<&str>) -> bool {
    matches!(
        session_role,
        Some(
            "project_coordinator_l1"
                | "l1"
                | "project_coordinator"
                | "attended_coordinator"
                | "global_router_l0"
                | "global_router"
                | "l0"
                | "watchdog"
        )
    )
}

impl LedgerStorageConfig {
    /// Compute the effective history budget (subtracting fixed overhead such
    /// as system prompt and tool schemas plus output reservation and 2% safety
    /// margin, guarded by the 272K pricing-tier cliff and 180K dispatch-only
    /// coordinator ceiling) and select the matching shipped preset.
    pub fn select(
        context_window: Option<u64>,
        max_output_tokens: u64,
        fixed_overhead_tokens: u64,
        explicit_policy: Option<&str>,
        session_role: Option<&str>,
        frame_id: u64,
        is_autopilot: bool,
        has_tools: bool,
    ) -> Self {
        let policy = select_ledger_policy(
            explicit_policy,
            session_role,
            frame_id,
            is_autopilot,
            has_tools,
        );
        let coordinator = is_dispatch_coordinator_role(session_role);
        let Some(window) = context_window.filter(|window| *window > 0) else {
            let default_hist = if coordinator {
                Self::default()
                    .b_hist_tokens
                    .min(DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS as u32)
            } else {
                Self::default().b_hist_tokens
            };
            return Self {
                b_hist_tokens: default_hist,
                policy,
            };
        };
        // Guard against 2× long-context pricing cliffs above 272K tokens on
        // 1M-window models so proactive archival keeps steady-state requests in
        // the standard-price tier.
        let effective_window = if window > LONG_CONTEXT_PRICE_CLIFF_TOKENS {
            LONG_CONTEXT_PRICE_CLIFF_TOKENS
        } else {
            window
        };
        let safety = (effective_window / 50).max(1024);
        let reserved = max_output_tokens
            .min(effective_window / 2)
            .saturating_add(fixed_overhead_tokens)
            .saturating_add(1_200)
            .saturating_add(safety);
        let mut hist = effective_window.saturating_sub(reserved).max(4_096);
        if coordinator {
            hist = hist.min(DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS);
        }
        let b_hist_tokens = u32::try_from(hist).unwrap_or(u32::MAX);
        Self {
            b_hist_tokens,
            policy,
        }
    }
}

fn select_ledger_policy(
    explicit_policy: Option<&str>,
    session_role: Option<&str>,
    frame_id: u64,
    is_autopilot: bool,
    has_tools: bool,
) -> String {
    if let Some(explicit) = explicit_policy.map(str::trim).filter(|value| {
        matches!(
            *value,
            "ordinary_chat" | "coding_react" | "autopilot_workflow" | "subagent_swarm"
        )
    }) {
        return explicit.to_owned();
    }
    if frame_id > 0 || matches!(session_role, Some("task_worker_l2" | "l2" | "task_worker")) {
        return "subagent_swarm".to_owned();
    }
    if is_autopilot
        || matches!(
            session_role,
            Some(
                "project_coordinator_l1"
                    | "l1"
                    | "project_coordinator"
                    | "global_router_l0"
                    | "global_router"
                    | "l0"
            )
        )
    {
        return "autopilot_workflow".to_owned();
    }
    if has_tools {
        "coding_react".to_owned()
    } else {
        "ordinary_chat".to_owned()
    }
}

/// `ContextLedgerPort` over the single storage.v2 client.
pub struct StorageLedgerPort {
    client: Arc<StorageV2Client>,
    config: LedgerStorageConfig,
}

impl StorageLedgerPort {
    pub fn new(client: Arc<StorageV2Client>, config: LedgerStorageConfig) -> Self {
        Self { client, config }
    }

    fn frame_payload(&self, frame: &LedgerFrame) -> Map<String, Value> {
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), json!(frame.owner_user_id));
        payload.insert("conversation_id".to_owned(), json!(frame.conversation_id));
        payload.insert("frame_id".to_owned(), json!(frame.frame_id));
        payload.insert("b_hist_tokens".to_owned(), json!(self.config.b_hist_tokens));
        payload.insert("policy".to_owned(), json!(self.config.policy));
        payload
    }
}

impl ContextLedgerPort for StorageLedgerPort {
    fn settle_cold_resume(
        &self,
        frame: &LedgerFrame,
        resume_token: &str,
    ) -> Result<(), StoreError> {
        let mut payload = self.frame_payload(frame);
        payload.insert("op".to_owned(), json!("settle_cold_resume"));
        let token = if resume_token.is_empty() {
            "default"
        } else {
            resume_token
        };
        let command_id = format!(
            "ledger-settle:{}:{}:{}:{token}",
            frame.owner_user_id, frame.conversation_id, frame.frame_id
        );
        self.client
            .command(
                "turn.frame.fold",
                Some(&payload),
                Some(&command_id),
                Some(SEAL_DEADLINE),
            )
            .map(|_| ())
            .map_err(store_error)
    }

    fn append_round_group(
        &self,
        frame: &LedgerFrame,
        group_token: &str,
        spans: &[Value],
    ) -> Result<LedgerTickets, StoreError> {
        let mut payload = self.frame_payload(frame);
        payload.insert("spans".to_owned(), Value::Array(spans.to_vec()));
        let command_id = group_command_id(frame, group_token, spans);
        let reply = self
            .client
            .command(
                "turn.ledger.append_group",
                Some(&payload),
                Some(&command_id),
                Some(SEAL_DEADLINE),
            )
            .map_err(store_error)?;
        Ok(LedgerTickets {
            soft_seal: reply
                .get("soft_seal_ticket")
                .filter(|v| !v.is_null())
                .cloned(),
            era_rollup: reply
                .get("era_rollup_ticket")
                .filter(|v| !v.is_null())
                .cloned(),
            sync_fallback_episodes: reply
                .get("sync_fallback_episode_ranges")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            sync_fallback_eras: reply
                .get("sync_fallback_era_ranges")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        })
    }

    fn compile_round_context(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
    ) -> Result<Vec<Value>, StoreError> {
        let mut payload = self.frame_payload(frame);
        payload.insert("mode".to_owned(), json!("normal"));
        payload.insert("system_prompt".to_owned(), json!(system_prompt));
        let reply = self
            .client
            .query(
                "turn.ledger.compile_view",
                Some(&payload),
                Some(LOAD_SLICE_DEADLINE),
                None,
            )
            .map_err(store_error)?;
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
        fold_token: &str,
    ) -> Result<(), StoreError> {
        let mut payload = self.frame_payload(frame);
        payload.insert("op".to_owned(), json!("fold"));
        payload.insert("child_frame_id".to_owned(), json!(child_frame_id));
        payload.insert("receipt_text".to_owned(), json!(receipt_text));
        payload.insert("created_at_ms".to_owned(), json!(now_ms()));
        let command_id = format!(
            "ledger-fold:{}:{}:{}:{}:{fold_token}",
            frame.owner_user_id, frame.conversation_id, frame.frame_id, child_frame_id
        );
        self.client
            .command(
                "turn.frame.fold",
                Some(&payload),
                Some(&command_id),
                Some(SEAL_DEADLINE),
            )
            .map(|_| ())
            .map_err(store_error)
    }

    fn emergency_compact_context(
        &self,
        frame: &LedgerFrame,
        system_prompt: &str,
        compact_token: &str,
    ) -> Result<Option<Vec<Value>>, StoreError> {
        // Align watermarks & collapse live L0 spans into L1 skeletons, then
        // recompile the four-layer view synchronously.
        self.settle_cold_resume(frame, compact_token)?;
        let compiled = self.compile_round_context(frame, system_prompt)?;
        Ok((!compiled.is_empty()).then_some(compiled))
    }
}

fn group_command_id(frame: &LedgerFrame, group_token: &str, spans: &[Value]) -> String {
    // Deterministic identity of the exact group. A retried round replays the
    // same receipt instead of duplicating spans.
    let mut hasher = Sha256::new();
    hasher.update(b"tofu.ledger.append_group.v1\0");
    hasher.update(frame.owner_user_id.to_be_bytes());
    hasher.update(frame.conversation_id.as_bytes());
    hasher.update(frame.frame_id.to_be_bytes());
    hasher.update(group_token.as_bytes());
    for span in spans {
        hasher.update(serde_json::to_vec(span).unwrap_or_default());
    }
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    format!("ledger-group:{}", &encoded[..32])
}

/// Optional observer notified with `(model, usage_json)` after every
/// background summarizer call so compaction token usage is metered instead of
/// dropped.
pub type CompactionUsageObserver = dyn Fn(&str, &Value) + Send + Sync;
pub type CompactionUsageHook = Arc<CompactionUsageObserver>;

/// Injected lightweight model used by the worker. Returning `None` (or an
/// invalid object) consumes one attempt; after both, the server synthesizes
/// the deterministic archive itself.
pub trait CompactionSummarizer: Send + Sync {
    fn summarize_episode(&self, prompt: &str, covered: (u64, u64)) -> Option<Value>;
    fn summarize_era(&self, prompt: &str, covered: (u64, u64)) -> Option<Value>;
}

/// A lightweight model summarizer over an already-admitted non-reasoning
/// provider route. It is called only from the background worker thread; the
/// main agent loop never waits for it.
pub struct ProviderCompactionSummarizer {
    provider: Arc<dyn ProviderPort>,
    model: String,
    usage_hook: Option<CompactionUsageHook>,
}

impl ProviderCompactionSummarizer {
    pub fn new(provider: Arc<dyn ProviderPort>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            usage_hook: None,
        }
    }

    pub fn with_usage_hook(mut self, hook: CompactionUsageHook) -> Self {
        self.usage_hook = Some(hook);
        self
    }

    fn complete_json(
        &self,
        system_prompt: &str,
        prompt: &str,
        covered: (u64, u64),
        era: bool,
    ) -> Option<Value> {
        let request = ProviderRequest::new(
            self.model.clone(),
            vec![
                Message::text(Role::System, system_prompt),
                Message::text(Role::User, prompt),
            ],
            1,
            false,
        );
        let mut streamed = String::new();
        let outcome = self.provider.stream(
            &request,
            &mut |item| {
                if let StreamItem::Text(text) = item {
                    streamed.push_str(&text);
                }
            },
            &CancelToken::new(),
        );
        let ProviderOutcome::Completed { text, usage, .. } = outcome else {
            return None;
        };
        if let Some(hook) = &self.usage_hook {
            if usage.as_object().is_some_and(|map| !map.is_empty()) {
                hook(&self.model, &usage);
            }
        }
        let reply = if text.trim().is_empty() {
            streamed
        } else {
            text
        };
        if era {
            validate_era_rollup(&reply, covered)
                .ok()
                .map(|seal| seal.to_json_value())
        } else {
            validate_episode_seal(&reply, covered)
                .ok()
                .map(|seal| seal.to_json_value())
        }
    }
}

impl CompactionSummarizer for ProviderCompactionSummarizer {
    fn summarize_episode(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.complete_json(EPISODE_SEAL_SYSTEM_PROMPT, prompt, covered, false)
    }

    fn summarize_era(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.complete_json(ERA_ROLLUP_SYSTEM_PROMPT, prompt, covered, true)
    }
}

/// The default: no provider is composed with the background worker, so the
/// deterministic fallback owns every seal.
pub struct NoModelSummarizer;

impl CompactionSummarizer for NoModelSummarizer {
    fn summarize_episode(&self, _prompt: &str, _covered: (u64, u64)) -> Option<Value> {
        None
    }
    fn summarize_era(&self, _prompt: &str, _covered: (u64, u64)) -> Option<Value> {
        None
    }
}

/// Optional event observer for the contracted `compaction` / `compaction_done`
/// publications the frontend already understands.
pub type CompactionEventObserver = dyn Fn(&str, Value) + Send + Sync;
pub type CompactionEventHook = Arc<CompactionEventObserver>;

/// Target workspace for online compaction -> `.tofu/memory/` crystallization.
/// Only attached to Project Coordinator / Router sessions, never temporary L2 workers.
#[derive(Clone, Debug)]
pub struct ProjectMemoryCompactionTarget {
    pub workspace: PathBuf,
}

struct CompactionJob {
    frame: LedgerFrame,
    ticket: Value,
    is_era: bool,
    config: LedgerStorageConfig,
    summarizer: Arc<dyn CompactionSummarizer>,
    events: Option<CompactionEventHook>,
    project_memory: Option<ProjectMemoryCompactionTarget>,
}

#[derive(Default)]
struct FollowUpTickets {
    soft_seal: Option<Value>,
    era_rollup: Option<Value>,
}

type FlightKey = (u64, String, u64, bool);

/// Two-thread process-wide resident archival worker pool.
///
/// Hosts instantiate ONE shared pool per process (via [`Self::new_shared`])
/// and hand each task a lightweight [`ScopedCompactionHandle`] (via
/// [`Self::scoped_handle`]) carrying that task's summarizer, event hook, and
/// ledger config. Dropping a task's handle never blocks or stops background
/// seals.
pub struct ResidentCompactionWorker {
    sender: Arc<Mutex<Option<SyncSender<CompactionJob>>>>,
    in_flight: Arc<Mutex<HashSet<FlightKey>>>,
    closed: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
    default_summarizer: Arc<dyn CompactionSummarizer>,
    default_events: Option<CompactionEventHook>,
    config: LedgerStorageConfig,
}

/// Lightweight per-task handle referencing a shared [`ResidentCompactionWorker`].
/// Dropping it does not join or tear down the shared OS worker threads.
pub struct ScopedCompactionHandle {
    pool: Arc<ResidentCompactionWorker>,
    summarizer: Arc<dyn CompactionSummarizer>,
    events: Option<CompactionEventHook>,
    config: LedgerStorageConfig,
    project_memory: Option<ProjectMemoryCompactionTarget>,
}

impl ScopedCompactionHandle {
    /// Attach a workspace target so sealed Episodes and Eras crystallize into
    /// `.tofu/memory/` asynchronously on the background compaction pool.
    pub fn with_project_memory(self: Arc<Self>, workspace: PathBuf) -> Arc<ScopedCompactionHandle> {
        Arc::new(ScopedCompactionHandle {
            pool: Arc::clone(&self.pool),
            summarizer: Arc::clone(&self.summarizer),
            events: self.events.clone(),
            config: self.config.clone(),
            project_memory: Some(ProjectMemoryCompactionTarget { workspace }),
        })
    }
}

impl CompactionWorkerPort for ScopedCompactionHandle {
    fn enqueue_soft_episode(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.pool.enqueue_with(
            frame,
            ticket,
            false,
            self.config.clone(),
            Arc::clone(&self.summarizer),
            self.events.clone(),
            self.project_memory.clone(),
        )
    }

    fn enqueue_era_rollup(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.pool.enqueue_with(
            frame,
            ticket,
            true,
            self.config.clone(),
            Arc::clone(&self.summarizer),
            self.events.clone(),
            self.project_memory.clone(),
        )
    }
}

impl ResidentCompactionWorker {
    /// Construct a shared process-wide worker pool. Tasks obtain per-task
    /// handles via [`Self::scoped_handle`].
    pub fn new_shared(storage: Arc<dyn CompactionStorage>) -> Arc<Self> {
        Arc::new(Self::new(
            storage,
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        ))
    }

    /// Create a lightweight per-task handle backed by this shared pool.
    pub fn scoped_handle(
        self: &Arc<Self>,
        summarizer: Arc<dyn CompactionSummarizer>,
        events: Option<CompactionEventHook>,
        config: LedgerStorageConfig,
    ) -> Arc<ScopedCompactionHandle> {
        Arc::new(ScopedCompactionHandle {
            pool: Arc::clone(self),
            summarizer,
            events,
            config,
            project_memory: None,
        })
    }

    pub fn new(
        storage: Arc<dyn CompactionStorage>,
        summarizer: Arc<dyn CompactionSummarizer>,
        events: Option<CompactionEventHook>,
        config: LedgerStorageConfig,
    ) -> Self {
        let (sender, receiver) = sync_channel::<CompactionJob>(COMPACTION_QUEUE_DEPTH);
        let shared_sender = Arc::new(Mutex::new(Some(sender)));
        let receiver = Arc::new(Mutex::new(receiver));
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let mut threads = Vec::with_capacity(COMPACTION_WORKER_THREADS);
        for index in 0..COMPACTION_WORKER_THREADS {
            let storage = Arc::clone(&storage);
            let receiver = Arc::clone(&receiver);
            let in_flight = Arc::clone(&in_flight);
            let closed = Arc::clone(&closed);
            let last_error = Arc::clone(&last_error);
            let chain_sender = Arc::clone(&shared_sender);
            threads.push(
                std::thread::Builder::new()
                    .name(format!("tofu-compaction-{index}"))
                    .spawn(move || loop {
                        let job = {
                            let receiver = receiver.lock().unwrap_or_else(|p| p.into_inner());
                            receiver.recv()
                        };
                        let Ok(job) = job else {
                            break;
                        };
                        if closed.load(Ordering::Acquire) {
                            break;
                        }
                        let key = (
                            job.frame.owner_user_id,
                            job.frame.conversation_id.clone(),
                            job.frame.frame_id,
                            job.is_era,
                        );
                        let result = run_job(
                            storage.as_ref(),
                            job.summarizer.as_ref(),
                            job.events.as_deref(),
                            &job,
                        );
                        // Clear single-flight BEFORE chaining follow-up tickets
                        // so a newly issued next-slice episode or 16th-episode
                        // era rollup can enqueue immediately.
                        in_flight
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&key);
                        match result {
                            Ok(follow_up) => {
                                if !closed.load(Ordering::Acquire) {
                                    if let Some(next_ep) = follow_up.soft_seal {
                                        try_enqueue_on(
                                            &chain_sender,
                                            &in_flight,
                                            &closed,
                                            CompactionJob {
                                                frame: job.frame.clone(),
                                                ticket: next_ep,
                                                is_era: false,
                                                config: job.config.clone(),
                                                summarizer: Arc::clone(&job.summarizer),
                                                events: job.events.clone(),
                                                project_memory: job.project_memory.clone(),
                                            },
                                        );
                                    }
                                    if let Some(next_era) = follow_up.era_rollup {
                                        try_enqueue_on(
                                            &chain_sender,
                                            &in_flight,
                                            &closed,
                                            CompactionJob {
                                                frame: job.frame.clone(),
                                                ticket: next_era,
                                                is_era: true,
                                                config: job.config.clone(),
                                                summarizer: Arc::clone(&job.summarizer),
                                                events: job.events.clone(),
                                                project_memory: job.project_memory.clone(),
                                            },
                                        );
                                    }
                                }
                            }
                            Err(error) => {
                                *last_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(format!("{}: {}", error.code, error.message));
                            }
                        }
                    })
                    .expect("spawning the compaction worker thread cannot fail"),
            );
        }
        Self {
            sender: shared_sender,
            in_flight,
            closed,
            threads,
            last_error,
            default_summarizer: summarizer,
            default_events: events,
            config,
        }
    }

    /// Last background failure, if any. Diagnostics only; a failed ticket is
    /// retried by the next append's fresh ticket.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn enqueue_with(
        &self,
        frame: &LedgerFrame,
        ticket: &Value,
        is_era: bool,
        config: LedgerStorageConfig,
        summarizer: Arc<dyn CompactionSummarizer>,
        events: Option<CompactionEventHook>,
        project_memory: Option<ProjectMemoryCompactionTarget>,
    ) -> bool {
        try_enqueue_on(
            &self.sender,
            &self.in_flight,
            &self.closed,
            CompactionJob {
                frame: frame.clone(),
                ticket: ticket.clone(),
                is_era,
                config,
                summarizer,
                events,
                project_memory,
            },
        )
    }

    pub fn shutdown(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.sender.lock().unwrap_or_else(|p| p.into_inner()).take();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn try_enqueue_on(
    sender_slot: &Mutex<Option<SyncSender<CompactionJob>>>,
    in_flight: &Mutex<HashSet<FlightKey>>,
    closed: &AtomicBool,
    job: CompactionJob,
) -> bool {
    if closed.load(Ordering::Acquire) {
        return false;
    }
    let key = (
        job.frame.owner_user_id,
        job.frame.conversation_id.clone(),
        job.frame.frame_id,
        job.is_era,
    );
    {
        let mut guard = in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if guard.contains(&key) {
            return false;
        }
        guard.insert(key.clone());
    }
    let sent = {
        let sender_guard = sender_slot.lock().unwrap_or_else(|p| p.into_inner());
        match sender_guard.as_ref() {
            Some(sender) => sender.try_send(job),
            None => Err(TrySendError::Disconnected(job)),
        }
    };
    match sent {
        Ok(()) => true,
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
            in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
            false
        }
    }
}

impl Drop for ResidentCompactionWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CompactionWorkerPort for ResidentCompactionWorker {
    fn enqueue_soft_episode(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.enqueue_with(
            frame,
            ticket,
            false,
            self.config.clone(),
            Arc::clone(&self.default_summarizer),
            self.default_events.clone(),
            None,
        )
    }

    fn enqueue_era_rollup(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.enqueue_with(
            frame,
            ticket,
            true,
            self.config.clone(),
            Arc::clone(&self.default_summarizer),
            self.default_events.clone(),
            None,
        )
    }
}

fn run_job(
    storage: &dyn CompactionStorage,
    summarizer: &dyn CompactionSummarizer,
    events: Option<&CompactionEventObserver>,
    job: &CompactionJob,
) -> Result<FollowUpTickets, StorageError> {
    if job.is_era {
        run_era_job(storage, summarizer, events, job)
    } else {
        run_episode_job(storage, summarizer, events, job)
    }
}

fn run_episode_job(
    storage: &dyn CompactionStorage,
    summarizer: &dyn CompactionSummarizer,
    events: Option<&CompactionEventObserver>,
    job: &CompactionJob,
) -> Result<FollowUpTickets, StorageError> {
    let Some(seq_start) = job
        .ticket
        .get("seal_seq_range")
        .and_then(Value::as_array)
        .and_then(|range| range.first())
        .and_then(Value::as_u64)
    else {
        return Ok(FollowUpTickets::default());
    };
    let Some(seq_end) = job
        .ticket
        .get("seal_seq_range")
        .and_then(Value::as_array)
        .and_then(|range| range.get(1))
        .and_then(Value::as_u64)
    else {
        return Ok(FollowUpTickets::default());
    };
    let expected_prev = job
        .ticket
        .get("expected_prev_sealed_seq")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut load = base_payload(&job.frame, &job.config);
    load.insert("kind".to_owned(), json!("episode_spans"));
    load.insert("seq_start".to_owned(), json!(seq_start));
    load.insert("seq_end".to_owned(), json!(seq_end));
    let slice = storage.load_slice(&load)?;
    let truncated = slice
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let actual_seq_end = slice
        .get("actual_seq_end")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if actual_seq_end < seq_start {
        return Ok(FollowUpTickets::default());
    }
    let _ = truncated;
    let items = slice
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let spans: Vec<SpanSummaryInput> = items
        .iter()
        .map(|item| SpanSummaryInput {
            seq_no: item.get("seq_no").and_then(Value::as_u64).unwrap_or(0),
            role_tag: item
                .get("role_tag")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            tool_name: item
                .get("tool_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            is_error: item
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            l1_stub_text: item
                .get("l1_stub_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            tool_calls_l1: item
                .get("tool_calls_l1")
                .and_then(Value::as_array)
                .map(|calls| {
                    calls
                        .iter()
                        .filter_map(|call| {
                            let pair = call.as_array()?;
                            Some((
                                pair.first()?.as_str()?.to_owned(),
                                pair.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect();
    if spans.is_empty() {
        return Ok(FollowUpTickets::default());
    }
    let covered = (seq_start, actual_seq_end);
    let prompt = format_episode_seal_prompt(covered, &spans);
    let mut payload = None;
    for _ in 0..SUMMARIZER_ATTEMPTS {
        let Some(candidate) = summarizer.summarize_episode(&prompt, covered) else {
            continue;
        };
        let Ok(rendered) = serde_json::to_string(&candidate) else {
            continue;
        };
        if let Ok(validated) = validate_episode_seal(&rendered, covered) {
            payload = Some(validated.to_json_value());
            break;
        }
    }

    let mut seal = base_payload(&job.frame, &job.config);
    seal.insert("expected_prev_sealed_seq".to_owned(), json!(expected_prev));
    seal.insert(
        "covered_seq_range".to_owned(),
        json!([covered.0, covered.1]),
    );
    seal.insert("created_at_ms".to_owned(), json!(now_ms()));
    let episode_payload_for_memory = payload.clone();
    if let Some(payload) = payload {
        seal.insert("episode_payload".to_owned(), payload);
    } else {
        seal.insert("fallback_deterministic".to_owned(), json!(true));
    }
    let command_id = format!(
        "ledger-seal-episode:{}:{}:{}:{}:{}",
        job.frame.owner_user_id,
        job.frame.conversation_id,
        job.frame.frame_id,
        covered.0,
        covered.1
    );
    match storage.seal_episode(&seal, &command_id) {
        Ok(reply) => {
            if let (Some(target), Some(ep_json)) =
                (&job.project_memory, &episode_payload_for_memory)
            {
                let episode_id = reply.get("episode_id").and_then(Value::as_u64).unwrap_or(0);
                let input = EpisodeCrystallizeInput {
                    conversation_id: job.frame.conversation_id.clone(),
                    episode_id,
                    covered_seq_range: [covered.0, covered.1],
                    objective_narrative: ep_json
                        .get("objective_narrative")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    pinned_decisions: string_list(ep_json.get("pinned_decisions")),
                    rejected_alternatives: string_list(ep_json.get("rejected_alternatives")),
                    touched_files_and_symbols: string_list(
                        ep_json.get("touched_files_and_symbols"),
                    ),
                    unresolved_threads: string_list(ep_json.get("unresolved_threads")),
                    anchor_terms: string_list(ep_json.get("anchor_terms")),
                };
                // Fail-soft: compaction seal already committed durably; project memory
                // distillation runs best-effort on the same background thread.
                let _ = ProjectMemoryStore::new(&target.workspace).crystallize_episode(&input);
            }
            if let Some(hook) = events {
                hook(
                    "compaction",
                    json!({
                        "conversationId": job.frame.conversation_id,
                        "coveredSeqRange": [covered.0, covered.1],
                        "episodeId": reply.get("episode_id"),
                    }),
                );
                hook(
                    "compaction_done",
                    json!({
                        "conversationId": job.frame.conversation_id,
                        "coveredSeqRange": [covered.0, covered.1],
                    }),
                );
            }
            Ok(FollowUpTickets {
                soft_seal: reply
                    .get("soft_seal_ticket")
                    .filter(|v| !v.is_null())
                    .cloned(),
                era_rollup: reply
                    .get("era_rollup_ticket")
                    .filter(|v| !v.is_null())
                    .cloned(),
            })
        }
        Err(error) if stale_cas(&error) => Ok(FollowUpTickets::default()),
        Err(error) => Err(error),
    }
}

fn run_era_job(
    storage: &dyn CompactionStorage,
    summarizer: &dyn CompactionSummarizer,
    events: Option<&CompactionEventObserver>,
    job: &CompactionJob,
) -> Result<FollowUpTickets, StorageError> {
    let Some(range) = job.ticket.get("episode_range").and_then(Value::as_array) else {
        return Ok(FollowUpTickets::default());
    };
    let Some(start) = range.first().and_then(Value::as_u64) else {
        return Ok(FollowUpTickets::default());
    };
    let Some(end) = range.get(1).and_then(Value::as_u64) else {
        return Ok(FollowUpTickets::default());
    };
    let expected_prev = job
        .ticket
        .get("expected_prev_era_covered_ep")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut load = base_payload(&job.frame, &job.config);
    load.insert("kind".to_owned(), json!("era_episodes"));
    load.insert("episode_start".to_owned(), json!(start));
    load.insert("episode_end".to_owned(), json!(end));
    let reply = storage.load_slice(&load)?;
    let episodes: Vec<EpisodeRollupInput> = reply
        .get("episodes")
        .and_then(Value::as_array)
        .map(|episodes| {
            episodes
                .iter()
                .map(|episode| EpisodeRollupInput {
                    episode_id: episode
                        .get("episode_id")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    covered_seq_range: episode
                        .get("covered_seq_range")
                        .and_then(Value::as_array)
                        .map(|range| {
                            (
                                range.first().and_then(Value::as_u64).unwrap_or(0),
                                range.get(1).and_then(Value::as_u64).unwrap_or(0),
                            )
                        })
                        .unwrap_or((0, 0)),
                    objective_narrative: episode
                        .get("objective_narrative")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    pinned_decisions: string_list(episode.get("pinned_decisions")),
                    touched_files_and_symbols: string_list(
                        episode.get("touched_files_and_symbols"),
                    ),
                    unresolved_threads: string_list(episode.get("unresolved_threads")),
                    anchor_terms: string_list(episode.get("anchor_terms")),
                })
                .collect()
        })
        .unwrap_or_default();
    if episodes.is_empty() {
        return Ok(FollowUpTickets::default());
    }
    let covered = (start, end);
    let prompt = format_era_rollup_prompt(covered, &episodes);
    let mut payload = None;
    for _ in 0..SUMMARIZER_ATTEMPTS {
        let Some(candidate) = summarizer.summarize_era(&prompt, covered) else {
            continue;
        };
        let Ok(rendered) = serde_json::to_string(&candidate) else {
            continue;
        };
        if let Ok(validated) = validate_era_rollup(&rendered, covered) {
            payload = Some(validated.to_json_value());
            break;
        }
    }
    let mut seal = base_payload(&job.frame, &job.config);
    seal.insert(
        "expected_prev_era_covered_ep".to_owned(),
        json!(expected_prev),
    );
    seal.insert(
        "covered_episode_range".to_owned(),
        json!([covered.0, covered.1]),
    );
    seal.insert("created_at_ms".to_owned(), json!(now_ms()));
    let era_payload_for_memory = payload.clone();
    if let Some(payload) = payload {
        seal.insert("era_payload".to_owned(), payload);
    } else {
        seal.insert("fallback_deterministic".to_owned(), json!(true));
    }
    let command_id = format!(
        "ledger-seal-era:{}:{}:{}:{}:{}",
        job.frame.owner_user_id,
        job.frame.conversation_id,
        job.frame.frame_id,
        covered.0,
        covered.1
    );
    match storage.seal_era(&seal, &command_id) {
        Ok(reply) => {
            if let (Some(target), Some(era_json)) = (&job.project_memory, &era_payload_for_memory) {
                let era_id = reply.get("era_id").and_then(Value::as_u64).unwrap_or(0);
                let covered_seq_range = [
                    episodes.first().map(|e| e.covered_seq_range.0).unwrap_or(0),
                    episodes.last().map(|e| e.covered_seq_range.1).unwrap_or(0),
                ];
                let input = EraCrystallizeInput {
                    conversation_id: job.frame.conversation_id.clone(),
                    era_id,
                    covered_episode_range: [covered.0, covered.1],
                    covered_seq_range,
                    macro_summary: era_json
                        .get("macro_summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    global_milestones: string_list(era_json.get("global_milestones")),
                    anchor_terms: string_list(era_json.get("anchor_terms")),
                };
                let _ = ProjectMemoryStore::new(&target.workspace).crystallize_era(&input);
            }
            if let Some(hook) = events {
                hook(
                    "compaction",
                    json!({
                        "conversationId": job.frame.conversation_id,
                        "coveredEpisodeRange": [covered.0, covered.1],
                        "eraId": reply.get("era_id"),
                    }),
                );
                hook(
                    "compaction_done",
                    json!({
                        "conversationId": job.frame.conversation_id,
                        "coveredEpisodeRange": [covered.0, covered.1],
                    }),
                );
            }
            Ok(FollowUpTickets {
                soft_seal: None,
                era_rollup: reply
                    .get("era_rollup_ticket")
                    .filter(|v| !v.is_null())
                    .cloned(),
            })
        }
        Err(error) if stale_cas(&error) => Ok(FollowUpTickets::default()),
        Err(error) => Err(error),
    }
}

fn base_payload(frame: &LedgerFrame, config: &LedgerStorageConfig) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(frame.owner_user_id));
    payload.insert("conversation_id".to_owned(), json!(frame.conversation_id));
    payload.insert("frame_id".to_owned(), json!(frame.frame_id));
    payload.insert("b_hist_tokens".to_owned(), json!(config.b_hist_tokens));
    payload.insert("policy".to_owned(), json!(config.policy));
    payload
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(1)
        .max(1)
}

// ── Online Coordinator Ledger <-> `.tofu/memory/` Sync & Cold-Start Bootstrap ─

/// Synchronize an already-running (or historical) Coordinator conversation's
/// sealed Episodes, Eras, RuleBoard, and legacy flat `.tofu/memories/*.md` into
/// `<workspace>/.tofu/memory/`.
///
/// Uses incremental `turn.compaction.load_slice(kind="archive_snapshot")` on
/// TofuDB, gracefully falling back to `compaction_archive.list` on SQLite or
/// older authorities. Also seeds standing rules from `.tofu/memory/RULES.md`
/// into a fresh conversation whose `RuleBoard` is still empty.
pub fn sync_project_memory_from_ledger(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    frame_id: u64,
    workspace: &Path,
) -> Result<CrystallizeReport, String> {
    let store = ProjectMemoryStore::new(workspace);
    let _ = store.adopt_legacy_flat_memories();

    let manifest = store.read_manifest().map_err(|e| e.to_string())?;
    let wm = manifest
        .as_ref()
        .and_then(|m| m.synced_conversations.get(conversation_id));
    let after_episode_id = wm.map(|w| w.last_episode_id).unwrap_or(0);
    let after_era_id = wm.map(|w| w.last_era_id).unwrap_or(0);

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(owner_user_id));
    payload.insert("conversation_id".to_owned(), json!(conversation_id));
    payload.insert("frame_id".to_owned(), json!(frame_id));
    payload.insert("kind".to_owned(), json!("archive_snapshot"));
    payload.insert("after_episode_id".to_owned(), json!(after_episode_id));
    payload.insert("after_era_id".to_owned(), json!(after_era_id));

    match client.query(
        "turn.compaction.load_slice",
        Some(&payload),
        Some(LOAD_SLICE_DEADLINE),
        None,
    ) {
        Ok(reply) => {
            let episodes: Vec<EpisodeCrystallizeInput> = reply
                .get("episodes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|ep| EpisodeCrystallizeInput {
                            conversation_id: conversation_id.to_owned(),
                            episode_id: ep.get("episode_id").and_then(Value::as_u64).unwrap_or(0),
                            covered_seq_range: parse_u64_pair(ep.get("covered_seq_range")),
                            objective_narrative: ep
                                .get("objective_narrative")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            pinned_decisions: string_list(ep.get("pinned_decisions")),
                            rejected_alternatives: string_list(ep.get("rejected_alternatives")),
                            touched_files_and_symbols: string_list(
                                ep.get("touched_files_and_symbols"),
                            ),
                            unresolved_threads: string_list(ep.get("unresolved_threads")),
                            anchor_terms: string_list(ep.get("anchor_terms")),
                        })
                        .collect()
                })
                .unwrap_or_default();

            let eras: Vec<EraCrystallizeInput> = reply
                .get("eras")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|era| EraCrystallizeInput {
                            conversation_id: conversation_id.to_owned(),
                            era_id: era.get("era_id").and_then(Value::as_u64).unwrap_or(0),
                            covered_episode_range: parse_u64_pair(era.get("covered_episode_range")),
                            covered_seq_range: parse_u64_pair(era.get("covered_seq_range")),
                            macro_summary: era
                                .get("macro_summary")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            global_milestones: string_list(era.get("global_milestones")),
                            anchor_terms: string_list(era.get("anchor_terms")),
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut rule_board = BTreeMap::new();
            if let Some(map) = reply.get("rule_board").and_then(Value::as_object) {
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        rule_board.insert(k.clone(), s.to_owned());
                    }
                }
            }
            let rule_board_revision = reply
                .get("rule_board_revision")
                .and_then(Value::as_u64)
                .unwrap_or(0);

            // Cold-start seeding: if this Coordinator has an empty RuleBoard but
            // `.tofu/memory/RULES.md` already has standing rules (e.g. after server
            // migration or starting a fresh Lead session), seed them into the live
            // ledger RuleBoard so Layer 3 carries them natively.
            if rule_board.is_empty() && rule_board_revision == 0 {
                if let Ok(disk_rules) = store.read_rules() {
                    for rule in disk_rules {
                        let cmd_id = format!(
                            "pm-seed-rule:{owner_user_id}:{conversation_id}:{frame_id}:{}",
                            rule.key
                        );
                        let seed_payload = json!({
                            "owner_user_id": owner_user_id,
                            "conversation_id": conversation_id,
                            "frame_id": frame_id,
                            "op": "set",
                            "key": rule.key,
                            "value": rule.value,
                            "updated_by_seq": 0,
                        });
                        let _ = client.command(
                            "turn.rule_board.mutate",
                            seed_payload.as_object(),
                            Some(&cmd_id),
                            Some(Duration::from_secs(5)),
                        );
                    }
                }
            }

            let snapshot = ArchiveSnapshotInput {
                conversation_id: conversation_id.to_owned(),
                episodes,
                eras,
                rule_board,
                rule_board_revision,
            };
            store
                .crystallize_archive_snapshot(&snapshot)
                .map_err(|e| e.to_string())
        }
        Err(_) => {
            // Fallback for SQLite or older engines without `archive_snapshot`:
            // read latest `compaction_archive.list` summary if available.
            let mut report = CrystallizeReport::default();
            let list_payload = json!({
                "conversation_id": conversation_id,
                "limit": 5,
            });
            if let Ok(archives) = client.query(
                "compaction_archive.list",
                list_payload.as_object(),
                Some(Duration::from_secs(10)),
                None,
            ) {
                let items = archives
                    .as_array()
                    .or_else(|| archives.get("items").and_then(Value::as_array))
                    .or_else(|| archives.get("archives").and_then(Value::as_array))
                    .cloned()
                    .unwrap_or_default();
                for (idx, arch) in items.iter().enumerate() {
                    let summary = arch
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if summary.chars().count() < 20 {
                        continue;
                    }
                    let arch_id = arch.get("id").and_then(Value::as_str).unwrap_or("latest");
                    let fp = compute_source_fingerprint(
                        "compaction_archive",
                        &format!("{conversation_id}:{arch_id}:{summary}"),
                    );
                    let title = format!("Compaction Archive Digest ({arch_id})");
                    match store.create_item(CreateMemoryRequest {
                        id: None,
                        kind: MemoryKind::Digest,
                        title,
                        summary: None,
                        body: summary.to_owned(),
                        tags: vec!["compaction-archive".to_owned()],
                        related_paths: Vec::new(),
                        evidence: vec![EvidenceAnchor {
                            kind: "conversation_origin".to_owned(),
                            r#ref: Some(arch_id.to_owned()),
                            path: None,
                            sha256: None,
                            conversation_id: Some(conversation_id.to_owned()),
                            turn_range: None,
                            seq_range: None,
                            episode_id: None,
                            era_id: None,
                            note: Some(format!("Legacy compaction archive #{idx}")),
                        }],
                        trust: Some(TrustClass::Inferred),
                        review_state: Some(ReviewState::Pending),
                        visibility: Some(Visibility::RepoShared),
                        supersedes_id: None,
                        source_fingerprint: Some(fp),
                        author_agent: Some("tofu-online-compaction".to_owned()),
                        actor: ActorClass::Compaction,
                    }) {
                        Ok(created) => report.created_ids.push(created.id),
                        Err(_) => report.skipped_duplicate += 1,
                    }
                }
            }
            Ok(report)
        }
    }
}

fn parse_u64_pair(val: Option<&Value>) -> [u64; 2] {
    let Some(arr) = val.and_then(Value::as_array) else {
        return [0, 0];
    };
    [
        arr.first().and_then(Value::as_u64).unwrap_or(0),
        arr.get(1).and_then(Value::as_u64).unwrap_or(0),
    ]
}

fn bootstrapped_coordinators_cache() -> &'static Mutex<HashSet<(String, String)>> {
    static CACHE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Fail-soft once-per-process bootstrap for online Coordinators:
/// ensures an already-running Coordinator's existing episodes/eras/rule_board
/// are synced into `.tofu/memory/`, and seeds `.tofu/memory/RULES.md` into fresh
/// Coordinator sessions automatically.
pub fn bootstrap_online_coordinator_memory(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    frame_id: u64,
    workspace: &Path,
) {
    if conversation_id.trim().is_empty() || !workspace.is_dir() {
        return;
    }
    let key = (
        workspace.to_string_lossy().into_owned(),
        conversation_id.to_owned(),
    );
    let first_seen = {
        let mut guard = bootstrapped_coordinators_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.insert(key)
    };
    if !first_seen {
        return;
    }
    let _ = sync_project_memory_from_ledger(
        client,
        owner_user_id,
        conversation_id,
        frame_id,
        workspace,
    );
}
