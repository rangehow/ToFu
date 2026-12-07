//! Resident background compaction and the storage-backed context ledger port.
//!
//! [`StorageLedgerPort`] is the only engine-facing adapter of the unified
//! ledger: it compiles `turn.ledger.*` / `turn.frame.fold` requests over the
//! shared `StorageV2Client`. [`ResidentCompactionWorker`] runs the archive
//! work off the agent loop:
//!
//! * single-flight per `(owner, conversation, frame, is_era)`, so a slow
//!   summary never queues a second identical job;
//! * a bounded `sync_channel`, so a full queue drops the ticket instead of
//!   blocking the model loop;
//! * it always seals exactly the complete-TurnGroup range the server
//!   returned (`actual_seq_end`), never the wider ticket range;
//! * two summary attempts, then `fallback_deterministic: true`, so progress
//!   is guaranteed while every provider is unavailable;
//! * a stale CAS (`StaleCasRejected`) drops an expired result; the main loop
//!   already advanced the watermark.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{
    CompactionWorkerPort, ContextLedgerPort, LedgerFrame, LedgerTickets, ProviderPort,
    ProviderRequest, StoreError, StreamItem,
};
use tofu_core_rs::engine::seal_codec::{
    format_episode_seal_prompt, format_era_rollup_prompt, validate_episode_seal,
    validate_era_rollup, EpisodeRollupInput, SpanSummaryInput, EPISODE_SEAL_SYSTEM_PROMPT,
    ERA_ROLLUP_SYSTEM_PROMPT,
};
use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
use tofu_storage_client::{StorageError, StorageV2Client};

/// The task book fixes two background OS threads for archival work.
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

/// The four storage calls the background worker makes. The production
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
/// budget; the archive policy name is one of the shipped presets.
#[derive(Clone, Debug)]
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
    fn settle_cold_resume(&self, frame: &LedgerFrame) -> Result<(), StoreError> {
        let mut payload = self.frame_payload(frame);
        payload.insert("op".to_owned(), json!("settle_cold_resume"));
        let command_id = format!(
            "ledger-settle:{}:{}:{}",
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

use sha2::{Digest, Sha256};

/// Injected lightweight model used by the worker. Returning `None` (or an
/// invalid object) consumes one attempt; after both, the server synthesizes
/// the deterministic archive itself.
pub trait CompactionSummarizer: Send + Sync {
    fn summarize_episode(&self, prompt: &str, covered: (u64, u64)) -> Option<Value>;
    fn summarize_era(&self, prompt: &str, covered: (u64, u64)) -> Option<Value>;
}

/// A lightweight model summarizer over the task's already-admitted provider
/// route. It is called only from the background worker thread; the main agent
/// loop never waits for it.
pub struct ProviderCompactionSummarizer {
    provider: Arc<dyn ProviderPort>,
    model: String,
}

impl ProviderCompactionSummarizer {
    pub fn new(provider: Arc<dyn ProviderPort>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
        }
    }

    fn complete_json(
        &self,
        system_prompt: &str,
        prompt: &str,
        covered: (u64, u64),
        era: bool,
    ) -> Option<Value> {
        let request = ProviderRequest {
            allow_tools: false,
            model: self.model.clone(),
            messages: vec![
                Message::text(Role::System, system_prompt),
                Message::text(Role::User, prompt),
            ],
            round: 1,
        };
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
        let ProviderOutcome::Completed { text, .. } = outcome else {
            return None;
        };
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

struct CompactionJob {
    frame: LedgerFrame,
    ticket: Value,
    is_era: bool,
    config: LedgerStorageConfig,
}

type FlightKey = (u64, String, u64, bool);

/// Two-thread resident archival worker. Construction is cheap; every worker
/// shares the single-flight set and the bounded queue.
pub struct ResidentCompactionWorker {
    sender: Option<SyncSender<CompactionJob>>,
    in_flight: Arc<Mutex<HashSet<FlightKey>>>,
    closed: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
    config: LedgerStorageConfig,
}

impl ResidentCompactionWorker {
    pub fn new(
        storage: Arc<dyn CompactionStorage>,
        summarizer: Arc<dyn CompactionSummarizer>,
        events: Option<CompactionEventHook>,
        config: LedgerStorageConfig,
    ) -> Self {
        let (sender, receiver) = sync_channel::<CompactionJob>(COMPACTION_QUEUE_DEPTH);
        let receiver = Arc::new(Mutex::new(receiver));
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let mut threads = Vec::with_capacity(COMPACTION_WORKER_THREADS);
        for index in 0..COMPACTION_WORKER_THREADS {
            let storage = Arc::clone(&storage);
            let summarizer = Arc::clone(&summarizer);
            let events = events.clone();
            let receiver = Arc::clone(&receiver);
            let in_flight = Arc::clone(&in_flight);
            let closed = Arc::clone(&closed);
            let last_error = Arc::clone(&last_error);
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
                            summarizer.as_ref(),
                            events.as_deref(),
                            &job,
                        );
                        if let Err(error) = result {
                            *last_error.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(format!("{}: {}", error.code, error.message));
                        }
                        in_flight
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&key);
                    })
                    .expect("spawning the compaction worker thread cannot fail"),
            );
        }
        Self {
            sender: Some(sender),
            in_flight,
            closed,
            threads,
            last_error,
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

    fn enqueue(
        &self,
        frame: &LedgerFrame,
        ticket: &Value,
        is_era: bool,
        config: LedgerStorageConfig,
    ) -> bool {
        let Some(sender) = self.sender.as_ref() else {
            return false;
        };
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let key = (
            frame.owner_user_id,
            frame.conversation_id.clone(),
            frame.frame_id,
            is_era,
        );
        {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
            if in_flight.contains(&key) {
                return false;
            }
            in_flight.insert(key.clone());
        }
        match sender.try_send(CompactionJob {
            frame: frame.clone(),
            ticket: ticket.clone(),
            is_era,
            config,
        }) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.in_flight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
                false
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.sender.take();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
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
        self.enqueue(frame, ticket, false, self.config.clone())
    }

    fn enqueue_era_rollup(&self, frame: &LedgerFrame, ticket: &Value) -> bool {
        self.enqueue(frame, ticket, true, self.config.clone())
    }
}

fn run_job(
    storage: &dyn CompactionStorage,
    summarizer: &dyn CompactionSummarizer,
    events: Option<&CompactionEventObserver>,
    job: &CompactionJob,
) -> Result<(), StorageError> {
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
) -> Result<(), StorageError> {
    let Some(seq_start) = job
        .ticket
        .get("seal_seq_range")
        .and_then(Value::as_array)
        .and_then(|range| range.first())
        .and_then(Value::as_u64)
    else {
        return Ok(());
    };
    let Some(seq_end) = job
        .ticket
        .get("seal_seq_range")
        .and_then(Value::as_array)
        .and_then(|range| range.get(1))
        .and_then(Value::as_u64)
    else {
        return Ok(());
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
    if actual_seq_end == 0 {
        return Ok(());
    }
    if truncated && actual_seq_end < seq_end {
        // The worker follows the server's complete-group right edge.
        debug_assert!(actual_seq_end >= seq_start);
    }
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
        return Ok(());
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
            Ok(())
        }
        Err(error) if stale_cas(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

fn run_era_job(
    storage: &dyn CompactionStorage,
    summarizer: &dyn CompactionSummarizer,
    events: Option<&CompactionEventObserver>,
    job: &CompactionJob,
) -> Result<(), StorageError> {
    let Some(range) = job.ticket.get("episode_range").and_then(Value::as_array) else {
        return Ok(());
    };
    let Some(start) = range.first().and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(end) = range.get(1).and_then(Value::as_u64) else {
        return Ok(());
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
        return Ok(());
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
            Ok(())
        }
        Err(error) if stale_cas(&error) => Ok(()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    struct FakeStorage {
        slice: Value,
        blocks: bool,
        entered: Mutex<bool>,
        entered_cv: Condvar,
        release: Mutex<bool>,
        release_cv: Condvar,
        stale_cas: bool,
        sealed: Mutex<Vec<Map<String, Value>>>,
    }

    impl FakeStorage {
        fn new(slice: Value, blocks: bool, stale_cas: bool) -> Self {
            Self {
                slice,
                blocks,
                entered: Mutex::new(false),
                entered_cv: Condvar::new(),
                release: Mutex::new(false),
                release_cv: Condvar::new(),
                stale_cas,
                sealed: Mutex::new(Vec::new()),
            }
        }

        fn wait_entered(&self) {
            let mut entered = self.entered.lock().unwrap();
            while !*entered {
                entered = self.entered_cv.wait(entered).unwrap();
            }
        }

        fn release(&self) {
            *self.release.lock().unwrap() = true;
            self.release_cv.notify_all();
        }

        fn sealed(&self) -> Vec<Map<String, Value>> {
            self.sealed.lock().unwrap().clone()
        }
    }

    impl CompactionStorage for FakeStorage {
        fn load_slice(&self, _payload: &Map<String, Value>) -> Result<Value, StorageError> {
            *self.entered.lock().unwrap() = true;
            self.entered_cv.notify_all();
            if self.blocks {
                let mut release = self.release.lock().unwrap();
                while !*release {
                    release = self.release_cv.wait(release).unwrap();
                }
            }
            Ok(self.slice.clone())
        }

        fn seal_episode(
            &self,
            payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            self.sealed.lock().unwrap().push(payload.clone());
            if self.stale_cas {
                Err(StorageError::new("database_conflict", "StaleCasRejected"))
            } else {
                Ok(json!({"episode_id": 1, "sealed_seq": 70}))
            }
        }

        fn seal_era(
            &self,
            payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            self.sealed.lock().unwrap().push(payload.clone());
            if self.stale_cas {
                Err(StorageError::new("database_conflict", "StaleCasRejected"))
            } else {
                Ok(json!({"era_id": 1}))
            }
        }
    }

    fn frame() -> LedgerFrame {
        LedgerFrame {
            owner_user_id: 11,
            conversation_id: "conv".to_owned(),
            frame_id: 0,
        }
    }

    fn episode_ticket() -> Value {
        json!({
            "expected_prev_sealed_seq": 0,
            "seal_seq_range": [1, 100]
        })
    }

    fn episode_slice() -> Value {
        json!({
            "items": [{
                "seq_no": 1,
                "role_tag": "user",
                "tool_name": null,
                "is_error": false,
                "l1_stub_text": "hello",
                "tool_calls_l1": []
            }],
            "actual_seq_end": 70,
            "truncated": true
        })
    }

    #[test]
    fn a_truncated_slice_seals_its_complete_group_right_edge() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, false));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0]["covered_seq_range"], json!([1, 70]));
        assert_eq!(sealed[0]["fallback_deterministic"], json!(true));
        drop(worker);
    }

    #[test]
    fn one_inflight_job_per_frame_suppresses_a_second_ticket() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), true, false));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        storage.wait_entered();
        assert!(
            !worker.enqueue_soft_episode(&frame(), &episode_ticket()),
            "the same frame's episode job is already in flight"
        );
        storage.release();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.sealed().len(), 1);
        drop(worker);
    }

    struct JsonProvider {
        reply: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ProviderPort for JsonProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            on_item(StreamItem::Text(self.reply.clone()));
            ProviderOutcome::Completed {
                text: self.reply.clone(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: json!({}),
                reasoning_blocks: Vec::new(),
            }
        }
    }

    fn provider_worker(
        reply: &str,
    ) -> (
        Arc<FakeStorage>,
        Arc<JsonProvider>,
        ResidentCompactionWorker,
    ) {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, false));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = Arc::new(JsonProvider {
            reply: reply.to_owned(),
            calls: Arc::clone(&calls),
        });
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(ProviderCompactionSummarizer::new(
                provider.clone(),
                "summary-model",
            )),
            None,
            LedgerStorageConfig::default(),
        );
        (storage, provider, worker)
    }

    #[test]
    fn a_provider_summary_is_validated_and_sealed_without_fallback() {
        let reply = r#"{"schema_version":"tofu.episode-seal/v1","covered_seq_start":1,"covered_seq_end":70,"objective_narrative":"model summary","pinned_decisions":[],"rejected_alternatives":[],"touched_files_and_symbols":[],"unresolved_threads":[],"anchor_terms":[]}"#;
        let (storage, provider, worker) = provider_worker(reply);
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(
            sealed[0]["episode_payload"]["objective_narrative"],
            "model summary"
        );
        assert!(
            sealed[0].get("fallback_deterministic").is_none(),
            "a validated provider summary must not be replaced by the fallback"
        );
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(worker);
    }

    #[test]
    fn invalid_model_output_retries_twice_then_seals_deterministically() {
        let (storage, provider, worker) = provider_worker("not a seal object");
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0]["fallback_deterministic"], json!(true));
        assert_eq!(
            provider.calls.load(std::sync::atomic::Ordering::SeqCst),
            SUMMARIZER_ATTEMPTS,
            "the worker must make exactly the bounded summary attempts before fallback"
        );
        drop(worker);
    }

    #[test]
    fn a_stale_cas_result_is_dropped_without_a_background_error() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, true));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.sealed().len(), 1);
        assert_eq!(worker.last_error(), None);
        drop(worker);
    }
}
