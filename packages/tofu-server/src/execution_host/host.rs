//! The resident execution host: admission, owner scoping, live steer, Stop and
//! terminal status over one launcher per accepted task.
//!
//! Concurrency model: each accepted task runs on its own OS thread
//! (`std::thread::spawn`), never a hardware-derived pool. The host holds only
//! live control planes and compact settled receipts; durable task state and
//! events remain with the composed `DurableStore`/`EventSink` owners.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::ports::EventSink;
use tofu_core_rs::engine::steer::{SteerCommand, MAX_COMMAND_ID_CHARS, MAX_STEER_TEXT_CHARS};
use tofu_front_host::routes::execution::{
    MAX_HUMAN_GATE_REQUEST_ID_LENGTH, MAX_HUMAN_GATE_RESPONSE_LENGTH,
};

use crate::execution_host::engine::{
    ActiveTurnRegistry, ControlEventSink, NullEventSink, PendingHumanGateRegistry, SessionLauncher,
    TaskEnvelopeEventSink, TeeSink,
};
use crate::execution_host::error::{HostError, OWNER};
use crate::execution_host::ops::{
    AbortReceipt, AbortRequest, BackgroundCommandRequest, EventRequest, ExecutionHostPort,
    HostCapability, ShutdownSummary, StartReceipt, StartRequest, SteerReceipt, SteerRequest,
    TaskSnapshot,
};
use crate::execution_host::storage_fence::StorageReadinessFence;
use crate::execution_host::task::{SessionReport, TaskControl, TaskStatus};

pub const HOST_REASON: &str =
    "the resident execution host runs the tofu-core-rs agent loop in-process over the composed \
     provider/tool/storage/event ports; no Python execution host is spawned";

struct ActiveTask {
    owner_user_id: u64,
    conversation_id: String,
    attempt_id: String,
    kind: String,
    meta_extra: Map<String, Value>,
    created_at_ms: u64,
    registered_at: SystemTime,
    control: Arc<TaskControl>,
    join: Option<std::thread::JoinHandle<()>>,
    done: Arc<AtomicBool>,
}

/// Default `ResourceClass::Retention` TTL for in-memory settled task receipts
/// (matches `TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS` in `contracts/resource_policy_v1.json`).
const DEFAULT_SETTLED_RETENTION_TTL_SECONDS: u64 = 600;
/// Bounded `ResourceClass::Retention` capacity for in-memory settled receipts.
/// Eviction is strictly retention-only (durable storage owns authoritative
/// terminal records) and never limits active tasks.
const DEFAULT_SETTLED_RETENTION_MAX_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug)]
struct SettledRetentionPolicy {
    ttl_ms: u64,
    max_entries: usize,
}

impl SettledRetentionPolicy {
    fn from_env() -> Self {
        let ttl_secs = std::env::var("TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_SETTLED_RETENTION_TTL_SECONDS);
        Self {
            ttl_ms: ttl_secs.saturating_mul(1_000),
            max_entries: DEFAULT_SETTLED_RETENTION_MAX_ENTRIES,
        }
    }
}

struct SettledTask {
    owner_user_id: u64,
    conversation_id: String,
    attempt_id: String,
    kind: String,
    meta_extra: Map<String, Value>,
    created_at_ms: u64,
    finished_at_ms: u64,
    status: TaskStatus,
    report: SessionReport,
    last_activity_at_ms: u64,
    retention_gen: u64,
}

trait OwnedConversationTask {
    fn owner_user_id(&self) -> u64;
    fn conversation_id(&self) -> &str;
}

impl OwnedConversationTask for ActiveTask {
    fn owner_user_id(&self) -> u64 {
        self.owner_user_id
    }

    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }
}

impl OwnedConversationTask for SettledTask {
    fn owner_user_id(&self) -> u64 {
        self.owner_user_id
    }

    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }
}

/// Task map with a secondary `(owner_user_id, conversation_id) -> BTreeSet<task_id>`
/// index kept in lockstep with `by_id` so owner snapshots and conversation aborts
/// never scan across foreign owners or unrelated conversations.
struct TaskTable<T> {
    by_id: HashMap<String, T>,
    by_owner_conv: HashMap<u64, HashMap<String, BTreeSet<String>>>,
}

impl<T: OwnedConversationTask> TaskTable<T> {
    fn new() -> Self {
        Self {
            by_id: HashMap::new(),
            by_owner_conv: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.by_id.len()
    }

    fn get(&self, task_id: &str) -> Option<&T> {
        self.by_id.get(task_id)
    }

    fn get_mut(&mut self, task_id: &str) -> Option<&mut T> {
        self.by_id.get_mut(task_id)
    }

    fn values_mut(&mut self) -> std::collections::hash_map::ValuesMut<'_, String, T> {
        self.by_id.values_mut()
    }

    fn iter_mut(&mut self) -> std::collections::hash_map::IterMut<'_, String, T> {
        self.by_id.iter_mut()
    }

    fn insert(&mut self, task_id: String, entry: T) {
        let owner = entry.owner_user_id();
        let conv = entry.conversation_id().to_owned();
        if let Some(prev) = self.by_id.insert(task_id.clone(), entry) {
            self.remove_index_entry(prev.owner_user_id(), prev.conversation_id(), &task_id);
        }
        self.by_owner_conv
            .entry(owner)
            .or_default()
            .entry(conv)
            .or_default()
            .insert(task_id);
    }

    fn remove(&mut self, task_id: &str) -> Option<T> {
        let prev = self.by_id.remove(task_id)?;
        self.remove_index_entry(prev.owner_user_id(), prev.conversation_id(), task_id);
        Some(prev)
    }

    fn remove_index_entry(&mut self, owner: u64, conversation_id: &str, task_id: &str) {
        let Some(convs) = self.by_owner_conv.get_mut(&owner) else {
            return;
        };
        if let Some(ids) = convs.get_mut(conversation_id) {
            ids.remove(task_id);
            if ids.is_empty() {
                convs.remove(conversation_id);
            }
        }
        if convs.is_empty() {
            self.by_owner_conv.remove(&owner);
        }
    }

    fn owner_task_ids(&self, owner_user_id: u64) -> impl Iterator<Item = &str> {
        self.by_owner_conv
            .get(&owner_user_id)
            .into_iter()
            .flat_map(|convs| convs.values())
            .flat_map(|ids| ids.iter().map(String::as_str))
    }

    fn conversation_task_ids(
        &self,
        owner_user_id: u64,
        conversation_id: &str,
    ) -> Option<&BTreeSet<String>> {
        self.by_owner_conv
            .get(&owner_user_id)
            .and_then(|convs| convs.get(conversation_id))
    }
}

/// Bounded `ResourceClass::Retention` cache over `TaskTable<SettledTask>`.
/// Evicts settled rows once they age past `policy.ttl_ms` or exceed
/// `policy.max_entries` (oldest-first) so long-running daemons never leak
/// memory or bloat `snapshot_owned()`.
struct SettledTable {
    table: TaskTable<SettledTask>,
    order: VecDeque<(u64, String, u64)>,
    next_gen: u64,
    policy: SettledRetentionPolicy,
}

impl SettledTable {
    fn new(policy: SettledRetentionPolicy) -> Self {
        Self {
            table: TaskTable::new(),
            order: VecDeque::new(),
            next_gen: 0,
            policy,
        }
    }

    fn get(&self, task_id: &str) -> Option<&SettledTask> {
        self.table.get(task_id)
    }

    fn remove(&mut self, task_id: &str) -> Option<SettledTask> {
        let removed = self.table.remove(task_id);
        self.prune_dead_front();
        removed
    }

    fn owner_task_ids(&self, owner_user_id: u64) -> impl Iterator<Item = &str> {
        self.table.owner_task_ids(owner_user_id)
    }

    fn conversation_task_ids(
        &self,
        owner_user_id: u64,
        conversation_id: &str,
    ) -> Option<&BTreeSet<String>> {
        self.table
            .conversation_task_ids(owner_user_id, conversation_id)
    }

    fn insert(&mut self, task_id: String, mut entry: SettledTask, now_ms: u64) {
        self.evict_expired(now_ms);
        if self.policy.max_entries == 0 {
            self.table.remove(&task_id);
            return;
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let gen = self.next_gen;
        entry.retention_gen = gen;
        let finished_at_ms = entry.finished_at_ms;
        self.table.insert(task_id.clone(), entry);
        self.order.push_back((gen, task_id, finished_at_ms));
        self.evict_overflow();
    }

    fn evict_expired(&mut self, now_ms: u64) {
        while let Some((gen, task_id, finished_at_ms)) = self.order.front() {
            let is_live = self
                .table
                .get(task_id.as_str())
                .is_some_and(|entry| entry.retention_gen == *gen);
            if !is_live {
                self.order.pop_front();
                continue;
            }
            if now_ms.saturating_sub(*finished_at_ms) >= self.policy.ttl_ms {
                let Some((_, expired_id, _)) = self.order.pop_front() else {
                    break;
                };
                self.table.remove(&expired_id);
            } else {
                break;
            }
        }
        self.compact_order_if_sparse();
    }

    fn evict_overflow(&mut self) {
        while self.table.len() > self.policy.max_entries {
            let Some((gen, task_id, _)) = self.order.pop_front() else {
                break;
            };
            if self
                .table
                .get(&task_id)
                .is_some_and(|entry| entry.retention_gen == gen)
            {
                self.table.remove(&task_id);
            }
        }
        self.compact_order_if_sparse();
    }

    fn prune_dead_front(&mut self) {
        while let Some((gen, task_id, _)) = self.order.front() {
            let is_live = self
                .table
                .get(task_id.as_str())
                .is_some_and(|entry| entry.retention_gen == *gen);
            if is_live {
                break;
            }
            self.order.pop_front();
        }
    }

    fn compact_order_if_sparse(&mut self) {
        if self.order.len() > self.table.len().saturating_mul(2).saturating_add(64) {
            self.order.retain(|(gen, task_id, _)| {
                self.table
                    .get(task_id.as_str())
                    .is_some_and(|entry| entry.retention_gen == *gen)
            });
        }
    }
}

#[derive(Default)]
struct ExitTrackerState {
    deadline: Option<Instant>,
    drained: bool,
}

/// Shared mutex/condvar completion signal so `shutdown_until` wakes as soon as
/// any worker thread exits without busy-polling or arbitrary sleep intervals.
#[derive(Default)]
struct WorkerExitTracker {
    state: Mutex<ExitTrackerState>,
    changed: Condvar,
}

impl WorkerExitTracker {
    fn record_deadline_if_unset(&self, deadline: Instant) -> Instant {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *state.deadline.get_or_insert(deadline)
    }

    fn tighten_deadline(&self, deadline: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.deadline = Some(match state.deadline {
            Some(existing) => existing.min(deadline),
            None => deadline,
        });
    }

    fn deadline(&self) -> Option<Instant> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deadline
    }

    fn mark_drained(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.drained = true;
    }

    fn is_drained(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).drained
    }
}

struct WorkerExitGuard {
    done: Arc<AtomicBool>,
    tracker: Arc<WorkerExitTracker>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        // Hold the tracker mutex while publishing `done = true` so a waiter
        // checking `done` before `Condvar::wait_timeout` cannot miss the wakeup.
        let _state = self.tracker.state.lock().unwrap_or_else(|e| e.into_inner());
        self.done.store(true, Ordering::Release);
        self.tracker.changed.notify_all();
    }
}

struct PendingWorker {
    task_id: String,
    attempt_id: String,
    handle: std::thread::JoinHandle<()>,
    done: Arc<AtomicBool>,
}

type SettlementObserver = dyn Fn(&StartRequest, &SessionReport) + Send + Sync;

struct HostInner {
    launcher: Arc<dyn SessionLauncher>,
    settlement: OnceLock<Arc<SettlementObserver>>,
    commands: OnceLock<Arc<ActiveTurnRegistry>>,
    human_gates: OnceLock<Arc<PendingHumanGateRegistry>>,
    sink: Arc<dyn EventSink>,
    admission: Mutex<()>,
    active: Mutex<TaskTable<ActiveTask>>,
    settled: Mutex<SettledTable>,
    settled_retention: SettledRetentionPolicy,
    shutting_down: AtomicBool,
    compact_settled_reports: AtomicBool,
    storage_fence: Arc<StorageReadinessFence>,
    exit_tracker: Arc<WorkerExitTracker>,
}

impl HostInner {
    fn find_active<'a>(
        &self,
        active: &'a TaskTable<ActiveTask>,
        owner_user_id: u64,
        task_id: &str,
    ) -> Result<&'a ActiveTask, HostError> {
        match active.get(task_id) {
            Some(entry) if entry.owner_user_id == owner_user_id => Ok(entry),
            Some(_) => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
            None => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
        }
    }
}

/// The resident execution owner.
pub struct NativeExecutionHost {
    inner: Arc<HostInner>,
}

/// Outcome of removing a row from the owner-scoped task registry.
#[derive(Debug, Eq, PartialEq)]
pub enum TaskRemoval {
    Removed,
    Active,
    Settling,
    Missing,
}

impl NativeExecutionHost {
    pub fn new(launcher: Arc<dyn SessionLauncher>) -> Self {
        Self::with_event_sink(launcher, Arc::new(NullEventSink))
    }

    /// Cancel an active task or drop its settled row once the launcher exits.
    pub fn remove_owned_task(&self, owner_user_id: u64, task_id: &str) -> TaskRemoval {
        // Match the worker's lock order when it publishes the settled row.
        let mut settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = active.get(task_id) {
            if entry.owner_user_id != owner_user_id {
                return TaskRemoval::Missing;
            }
            if entry.control.status().is_terminal() {
                return TaskRemoval::Settling;
            }
            entry.control.cancel("user_abort");
            return TaskRemoval::Active;
        }
        if settled
            .get(task_id)
            .is_some_and(|row| row.owner_user_id == owner_user_id)
        {
            settled.remove(task_id);
            TaskRemoval::Removed
        } else {
            TaskRemoval::Missing
        }
    }

    /// Accept cancellation only for this owner's tasks registered by the cutoff.
    pub fn abort_conversation_before(
        &self,
        owner_user_id: u64,
        conversation_id: &str,
        stop_at: SystemTime,
    ) -> usize {
        let mut aborted = {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            active
                .conversation_task_ids(owner_user_id, conversation_id)
                .map(|task_ids| {
                    task_ids
                        .iter()
                        .filter_map(|task_id| active.get(task_id))
                        .filter(|entry| {
                            entry.registered_at <= stop_at && entry.control.cancel("user_abort")
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        if let Some(commands) = self.inner.commands.get() {
            aborted = aborted.saturating_add(
                commands.terminate_conversation_background_commands(owner_user_id, conversation_id),
            );
        }
        aborted
    }

    pub fn with_event_sink(launcher: Arc<dyn SessionLauncher>, sink: Arc<dyn EventSink>) -> Self {
        let settled_retention = SettledRetentionPolicy::from_env();
        Self {
            inner: Arc::new(HostInner {
                launcher,
                settlement: OnceLock::new(),
                commands: OnceLock::new(),
                human_gates: OnceLock::new(),
                sink,
                admission: Mutex::new(()),
                active: Mutex::new(TaskTable::new()),
                settled: Mutex::new(SettledTable::new(settled_retention)),
                settled_retention,
                shutting_down: AtomicBool::new(false),
                compact_settled_reports: AtomicBool::new(false),
                storage_fence: StorageReadinessFence::shared(),
                exit_tracker: Arc::new(WorkerExitTracker::default()),
            }),
        }
    }

    /// Attach the live command registry used to resolve `background_command`,
    /// `tool_result`, and `stdin-response` operations.
    pub fn with_command_registry(self, commands: Arc<ActiveTurnRegistry>) -> Self {
        let _ = self.inner.commands.set(commands);
        self
    }

    /// Attach the pending human-gate registry used to resolve `human-response`
    /// events.
    pub fn with_human_gates(self, human_gates: Arc<PendingHumanGateRegistry>) -> Self {
        let _ = self.inner.human_gates.set(human_gates);
        self
    }

    /// Look up `(owner_user_id, conversation_id)` for a tracked live or settled
    /// task id. Used by the shared `PushHubEventSink` when an engine event
    /// carries `taskId` without repeating the owner id.
    pub fn task_scope(&self, task_id: &str) -> Option<(u64, String)> {
        {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = active.get(task_id) {
                return Some((entry.owner_user_id, entry.conversation_id.clone()));
            }
        }
        let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        settled
            .get(task_id)
            .map(|entry| (entry.owner_user_id, entry.conversation_id.clone()))
    }

    /// Strip heavy `content` and `tools` payloads from retained in-memory
    /// settled receipts once `report.terminal_committed == true` (when durable
    /// storage already owns the full turn result). Settlement observers still
    /// receive the complete report before compaction.
    pub fn with_compact_settled_reports(self, compact: bool) -> Self {
        self.inner
            .compact_settled_reports
            .store(compact, Ordering::Relaxed);
        self
    }

    /// Attach a shared storage readiness/drain fence so host shutdown
    /// (`cancel_active` / `shutdown`) cleanly drains every background poller
    /// sharing it, while preserving any previously attached settlement,
    /// command, and human-gate registries.
    pub fn with_storage_readiness_fence(self, fence: Arc<StorageReadinessFence>) -> Self {
        let settlement = OnceLock::new();
        if let Some(observer) = self.inner.settlement.get() {
            let _ = settlement.set(Arc::clone(observer));
        }
        let commands = OnceLock::new();
        if let Some(registry) = self.inner.commands.get() {
            let _ = commands.set(Arc::clone(registry));
        }
        let human_gates = OnceLock::new();
        if let Some(gates) = self.inner.human_gates.get() {
            let _ = human_gates.set(Arc::clone(gates));
        }
        let settled_retention = self.inner.settled_retention;
        Self {
            inner: Arc::new(HostInner {
                launcher: Arc::clone(&self.inner.launcher),
                settlement,
                commands,
                human_gates,
                sink: Arc::clone(&self.inner.sink),
                admission: Mutex::new(()),
                active: Mutex::new(TaskTable::new()),
                settled: Mutex::new(SettledTable::new(settled_retention)),
                settled_retention,
                shutting_down: AtomicBool::new(self.inner.shutting_down.load(Ordering::SeqCst)),
                compact_settled_reports: AtomicBool::new(
                    self.inner.compact_settled_reports.load(Ordering::Relaxed),
                ),
                storage_fence: fence,
                exit_tracker: Arc::new(WorkerExitTracker::default()),
            }),
        }
    }

    /// Return the host's storage readiness/drain event fence.
    pub fn storage_readiness_fence(&self) -> Arc<StorageReadinessFence> {
        Arc::clone(&self.inner.storage_fence)
    }

    /// Mark the host as shutting down and cancel every active task token up
    /// front without blocking on thread joins (safe on async executors).
    pub fn cancel_active(&self, reason: &str) -> usize {
        self.inner.storage_fence.begin_drain(reason);
        let _ = self
            .inner
            .exit_tracker
            .record_deadline_if_unset(Instant::now() + crate::server::shutdown_budget());
        let controls: Vec<Arc<TaskControl>> = {
            let _admission = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.inner.shutting_down.store(true, Ordering::SeqCst);
            let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            active
                .values_mut()
                .map(|entry| Arc::clone(&entry.control))
                .collect()
        };
        let mut cancelled = 0;
        for control in &controls {
            if !control.status().is_terminal() && control.cancel(reason) {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Return the recorded shutdown deadline (captured at the first
    /// `cancel_active` / `shutdown_until`), or derive one from the existing
    /// supervisor shutdown contract (`TOFU_SHUTDOWN_HARD_SECS` minus
    /// `RUNTIME_SHUTDOWN_JOIN_SECONDS`).
    pub fn shutdown_deadline(&self) -> Instant {
        self.inner
            .exit_tracker
            .deadline()
            .unwrap_or_else(|| Instant::now() + crate::server::shutdown_budget())
    }

    /// Cancel every active task with `reason` and wait on the shared exit
    /// condvar until `deadline` for worker threads to finish, cleanly joining
    /// cooperative workers and detaching any wedged worker still running at
    /// `deadline`.
    pub fn shutdown_until(&self, reason: &str, deadline: Instant) -> ShutdownSummary {
        self.inner.storage_fence.begin_drain(reason);
        self.inner.exit_tracker.tighten_deadline(deadline);
        let mut pending = Vec::new();
        let mut controls = Vec::new();
        {
            let _admission = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.inner.shutting_down.store(true, Ordering::SeqCst);
            let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            for (task_id, entry) in active.iter_mut() {
                controls.push(Arc::clone(&entry.control));
                if let Some(handle) = entry.join.take() {
                    pending.push(PendingWorker {
                        task_id: task_id.clone(),
                        attempt_id: entry.attempt_id.clone(),
                        handle,
                        done: Arc::clone(&entry.done),
                    });
                }
            }
        }
        for control in &controls {
            if !control.status().is_terminal() {
                control.cancel(reason);
            }
        }
        let summary =
            join_worker_threads_for_shutdown(pending, &self.inner.exit_tracker, deadline, reason);
        self.inner.exit_tracker.mark_drained();
        summary
    }

    /// Wait for a task's terminal report using its `TaskControl` condition
    /// variable rather than sleep-polling.
    pub fn wait_for_terminal(
        &self,
        owner_user_id: u64,
        task_id: &str,
        timeout: Duration,
    ) -> Result<Option<SessionReport>, HostError> {
        if owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        let control = {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = active.get(task_id) {
                if entry.owner_user_id != owner_user_id {
                    return Err(HostError::TaskNotFound {
                        task_id: task_id.to_owned(),
                    });
                }
                Some(Arc::clone(&entry.control))
            } else {
                None
            }
        };
        if let Some(control) = control {
            return Ok(control.wait_for_terminal(timeout));
        }
        let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        match settled.get(task_id) {
            Some(entry) if entry.owner_user_id == owner_user_id => Ok(Some(entry.report.clone())),
            _ => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
        }
    }

    pub fn observe_settlements(&self, observer: Arc<SettlementObserver>) {
        let _ = self.inner.settlement.set(observer);
    }

    fn task_visible(&self, owner_user_id: u64, task_id: &str) -> Result<(), HostError> {
        let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = active.get(task_id) {
            return if entry.owner_user_id == owner_user_id {
                Ok(())
            } else {
                Err(HostError::TaskNotFound {
                    task_id: task_id.to_owned(),
                })
            };
        }
        drop(active);
        let mut settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        settled.evict_expired(now_unix_ms());
        match settled.get(task_id) {
            Some(entry) if entry.owner_user_id == owner_user_id => Ok(()),
            _ => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
        }
    }
}

impl NativeExecutionHost {
    /// Owner-scoped live task rows for the API task list and background
    /// activity chip. Active tasks come first; settled receipts follow.
    pub fn snapshot_owned(&self, owner_user_id: u64) -> Vec<Value> {
        if owner_user_id == 0 {
            return Vec::new();
        }
        let mut rows = Vec::new();
        // Match settlement's lock order. Keep the transfer blocked across
        // both reads so a task cannot appear as both active and settled.
        let mut settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            for task_id in active.owner_task_ids(owner_user_id) {
                let Some(entry) = active.get(task_id) else {
                    continue;
                };
                let mut meta = Map::new();
                meta.insert("conversation_id".to_owned(), json!(entry.conversation_id));
                meta.insert("attempt_id".to_owned(), json!(entry.attempt_id));
                for (k, v) in &entry.meta_extra {
                    meta.insert(k.clone(), v.clone());
                }
                rows.push(json!({
                    "id": task_id,
                    "task_id": task_id,
                    "kind": entry.kind,
                    "status": entry.control.status().as_str(),
                    "created_at": entry.created_at_ms,
                    "finished_at": Value::Null,
                    "meta": Value::Object(meta),
                }));
            }
        }
        {
            settled.evict_expired(now_unix_ms());
            for task_id in settled.owner_task_ids(owner_user_id) {
                let Some(entry) = settled.get(task_id) else {
                    continue;
                };
                let mut meta = Map::new();
                meta.insert("conversation_id".to_owned(), json!(entry.conversation_id));
                meta.insert("attempt_id".to_owned(), json!(entry.attempt_id));
                meta.insert("terminal".to_owned(), json!(entry.report.terminal));
                meta.insert("requests".to_owned(), json!(entry.report.requests));
                for (k, v) in &entry.meta_extra {
                    meta.insert(k.clone(), v.clone());
                }
                rows.push(json!({
                    "id": task_id,
                    "task_id": task_id,
                    "kind": entry.kind,
                    "status": entry.status.as_str(),
                    "created_at": entry.created_at_ms,
                    "finished_at": entry.finished_at_ms,
                    "meta": Value::Object(meta),
                }));
            }
        }
        rows
    }

    /// Abort every active non-terminal task bound to one worker conversation.
    /// The DAG stores the worker conversation id, not the task id, so the
    /// dispatch effect port needs this identity-resolving entry point.
    pub fn abort_conversation(
        &self,
        owner_user_id: u64,
        conversation_id: &str,
        reason: &str,
    ) -> Result<AbortReceipt, HostError> {
        if owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        let stopped_bg = self
            .inner
            .commands
            .get()
            .map(|commands| {
                commands.terminate_conversation_background_commands(owner_user_id, conversation_id)
            })
            .unwrap_or(0);
        let active_tasks: Vec<(String, Arc<TaskControl>)> = {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            active
                .conversation_task_ids(owner_user_id, conversation_id)
                .map(|ids| {
                    ids.iter()
                        .filter_map(|task_id| {
                            active
                                .get(task_id)
                                .map(|entry| (task_id.clone(), Arc::clone(&entry.control)))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        if !active_tasks.is_empty() {
            let reason = if reason.trim().is_empty() {
                "dag_abort"
            } else {
                reason.trim()
            };
            let mut first_task_id: Option<String> = None;
            let mut accepted_task_id: Option<String> = None;
            let mut any_non_terminal = false;
            let mut any_accepted = false;
            for (task_id, control) in active_tasks {
                if first_task_id.is_none() {
                    first_task_id = Some(task_id.clone());
                }
                if control.status().is_terminal() {
                    continue;
                }
                any_non_terminal = true;
                if control.cancel(reason) {
                    any_accepted = true;
                    if accepted_task_id.is_none() {
                        accepted_task_id = Some(task_id);
                    }
                }
            }
            let task_id = accepted_task_id
                .or(first_task_id)
                .unwrap_or_else(|| conversation_id.to_owned());
            if !any_non_terminal {
                return Ok(AbortReceipt {
                    task_id,
                    accepted: false,
                    already_cancelled: false,
                });
            }
            return Ok(AbortReceipt {
                task_id,
                accepted: any_accepted,
                already_cancelled: !any_accepted,
            });
        }
        let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task_id) = settled
            .conversation_task_ids(owner_user_id, conversation_id)
            .and_then(|ids| ids.iter().next())
        {
            return Ok(AbortReceipt {
                task_id: task_id.clone(),
                accepted: stopped_bg > 0,
                already_cancelled: stopped_bg == 0,
            });
        }
        if stopped_bg > 0 {
            return Ok(AbortReceipt {
                task_id: conversation_id.to_owned(),
                accepted: true,
                already_cancelled: false,
            });
        }
        Err(HostError::TaskNotFound {
            task_id: conversation_id.to_owned(),
        })
    }
}

impl ExecutionHostPort for NativeExecutionHost {
    fn capability(&self) -> HostCapability {
        HostCapability {
            available: true,
            owner: OWNER,
            reason: HOST_REASON,
        }
    }

    fn start(&self, request: StartRequest) -> Result<StartReceipt, HostError> {
        request.identity.validate()?;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(HostError::ShuttingDown);
        }
        let key = request.identity.task_id.clone();
        let attempt_id = request.identity.attempt_id.clone();
        let owner_user_id = request.identity.owner_user_id;

        // Fast pre-check before running expensive unlocked `launcher.prepare`:
        // return immediate foreign-owner, duplicate, or already-running
        // outcomes without touching provider/storage setup.
        {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = active.get(&key) {
                if entry.owner_user_id != owner_user_id {
                    return Err(HostError::TaskNotFound { task_id: key });
                }
                if entry.attempt_id == attempt_id {
                    return Ok(StartReceipt {
                        task_id: key,
                        attempt_id,
                        accepted: true,
                        duplicate: true,
                    });
                }
                if !entry.control.status().is_terminal() {
                    return Err(HostError::TaskAlreadyRunning {
                        task_id: key,
                        running_attempt_id: entry.attempt_id.clone(),
                    });
                }
            }
        }
        {
            let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = settled.get(&key) {
                if entry.owner_user_id != owner_user_id {
                    return Err(HostError::TaskNotFound { task_id: key });
                }
                if entry.attempt_id == attempt_id {
                    return Ok(StartReceipt {
                        task_id: key,
                        attempt_id,
                        accepted: true,
                        duplicate: true,
                    });
                }
            }
        }

        // Validate and construct provider/tool/storage ports completely
        // unlocked so slow route resolution or OAuth refreshes never serialize
        // other users or conversations, and never run twice on the worker.
        request.validate()?;
        let prepared = self.inner.launcher.prepare(&request)?;

        let mut joined_attempt: Option<String> = None;
        let _admission = loop {
            let admission = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.inner.shutting_down.load(Ordering::SeqCst) {
                return Err(HostError::ShuttingDown);
            }

            let stale_join = {
                let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
                let mut remove_orphan = false;
                let stale = match active.get_mut(&key) {
                    Some(entry) if entry.owner_user_id != owner_user_id => {
                        return Err(HostError::TaskNotFound {
                            task_id: key.clone(),
                        });
                    }
                    Some(entry) if entry.attempt_id == attempt_id => {
                        return Ok(StartReceipt {
                            task_id: key,
                            attempt_id,
                            accepted: true,
                            duplicate: true,
                        });
                    }
                    Some(entry) if !entry.control.status().is_terminal() => {
                        return Err(HostError::TaskAlreadyRunning {
                            task_id: key,
                            running_attempt_id: entry.attempt_id.clone(),
                        });
                    }
                    Some(entry) => {
                        if let Some(join) = entry.join.take() {
                            Some((entry.attempt_id.clone(), join))
                        } else if joined_attempt.as_deref() == Some(entry.attempt_id.as_str()) {
                            remove_orphan = true;
                            None
                        } else {
                            return Err(HostError::TaskAlreadyRunning {
                                task_id: key,
                                running_attempt_id: entry.attempt_id.clone(),
                            });
                        }
                    }
                    None => None,
                };
                if remove_orphan {
                    // The stale worker thread we already joined exited without
                    // removing its active row (for example if a settlement
                    // observer panicked); clean it up now.
                    active.remove(&key);
                }
                stale
            };
            if let Some((stale_attempt, join)) = stale_join {
                // Release `admission` before joining the exiting OS thread so
                // one slow-settling task never stalls admission for other
                // conversations, then re-verify state under the lock.
                drop(admission);
                let _ = join.join();
                joined_attempt = Some(stale_attempt);
                continue;
            }
            break admission;
        };

        let control = TaskControl::new(request.identity.clone());
        let cancel = control.cancel_token();
        let sink = Arc::new(TeeSink::new(vec![
            Arc::new(ControlEventSink::new(Arc::clone(&control))),
            Arc::new(TaskEnvelopeEventSink::new(
                Arc::clone(&self.inner.sink),
                key.clone(),
                request.identity.conversation_id.clone(),
                attempt_id.clone(),
            )),
        ]));
        let task_kind = task_kind_from_context(&request.context);
        let meta_extra = task_meta_from_context(&request.context);
        let created_at_ms = now_unix_ms();
        let worker_done = Arc::new(AtomicBool::new(false));
        let exit_guard = WorkerExitGuard {
            done: Arc::clone(&worker_done),
            tracker: Arc::clone(&self.inner.exit_tracker),
        };
        // Use settlement's lock order. A failed spawn leaves the previous
        // receipt visible and never publishes the provisional active row.
        let mut settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = settled.get(&key) {
            if entry.owner_user_id != owner_user_id {
                return Err(HostError::TaskNotFound {
                    task_id: key.clone(),
                });
            }
            if entry.attempt_id == attempt_id {
                return Ok(StartReceipt {
                    task_id: key,
                    attempt_id,
                    accepted: true,
                    duplicate: true,
                });
            }
        }

        let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut entry = ActiveTask {
            owner_user_id,
            conversation_id: request.identity.conversation_id.clone(),
            attempt_id: attempt_id.clone(),
            kind: task_kind.clone(),
            meta_extra: meta_extra.clone(),
            created_at_ms,
            registered_at: SystemTime::now(),
            control: Arc::clone(&control),
            join: None,
            done: worker_done,
        };

        let weak = Arc::downgrade(&self.inner);
        let launcher = Arc::clone(&self.inner.launcher);
        let thread_control = Arc::clone(&control);
        let thread_key = key.clone();
        let thread_attempt = attempt_id.clone();
        let thread_owner = owner_user_id;
        let thread_conversation = request.identity.conversation_id.clone();
        let thread_request = request;
        let thread_kind = task_kind;
        let thread_meta = meta_extra;
        let thread_created_at_ms = created_at_ms;
        let builder = std::thread::Builder::new();
        #[cfg(test)]
        let builder = TestSpawnBuilder(builder);
        let spawned = builder
            .name(format!("tofu-exec-{}", short_name(&key)))
            .spawn(move || {
                // Dropped last so `done` + condvar notification fires only after
                // the launcher, settlement observer, active/settled tables, and
                // every captured handle are released.
                let _exit_guard = exit_guard;
                {
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        launcher.launch_prepared(
                            &thread_request,
                            prepared,
                            Arc::clone(&thread_control),
                            cancel,
                            sink,
                        )
                    }));
                    let report = match outcome {
                        Ok(Ok(report)) => report,
                        Ok(Err(error)) => failed_report(&thread_request, &error),
                        Err(_) => failed_report_detail(
                            &thread_request,
                            "execution_thread_panicked",
                            "the resident execution thread panicked",
                        ),
                    };
                    thread_control.finish(report.clone());
                    if let Some(inner) = Weak::upgrade(&weak) {
                        if let Some(observer) = inner.settlement.get() {
                            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                                observer(&thread_request, &report);
                            })) {
                                let detail = payload
                                    .downcast_ref::<&str>()
                                    .copied()
                                    .or_else(|| {
                                        payload.downcast_ref::<String>().map(String::as_str)
                                    })
                                    .unwrap_or("non-string panic payload");
                                eprintln!(
                                    "[tofu-exec-host] settlement observer panicked for task {}: {}",
                                    thread_key, detail
                                );
                            }
                        }
                        let status = report.status();
                        let mut stored_report = report;
                        if stored_report.terminal_committed
                            && inner.compact_settled_reports.load(Ordering::Relaxed)
                        {
                            stored_report.content.clear();
                            stored_report.content.shrink_to_fit();
                            stored_report.tools.clear();
                            stored_report.tools.shrink_to_fit();
                        }
                        let finished_at_ms = now_unix_ms();
                        let mut settled = inner.settled.lock().unwrap_or_else(|e| e.into_inner());
                        let mut active = inner.active.lock().unwrap_or_else(|e| e.into_inner());
                        if active
                            .get(&thread_key)
                            .is_some_and(|entry| entry.attempt_id == thread_attempt)
                        {
                            active.remove(&thread_key);
                        }
                        settled.insert(
                            thread_key,
                            SettledTask {
                                owner_user_id: thread_owner,
                                conversation_id: thread_conversation,
                                attempt_id: thread_attempt,
                                kind: thread_kind,
                                meta_extra: thread_meta,
                                created_at_ms: thread_created_at_ms,
                                finished_at_ms,
                                status,
                                report: stored_report,
                                last_activity_at_ms: thread_control.last_activity_at_ms(),
                                retention_gen: 0,
                            },
                            finished_at_ms,
                        );
                    }
                    drop((launcher, thread_control, weak, thread_request));
                }
            });
        match spawned {
            Ok(handle) => {
                settled.remove(&key);
                entry.join = Some(handle);
                active.insert(key.clone(), entry);
                Ok(StartReceipt {
                    task_id: key,
                    attempt_id,
                    accepted: true,
                    duplicate: false,
                })
            }
            Err(error) => Err(HostError::ThreadSpawn {
                detail: error.to_string(),
            }),
        }
    }

    fn steer(&self, request: SteerRequest) -> Result<SteerReceipt, HostError> {
        if request.owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        if request.command_id.is_empty()
            || request.command_id.chars().count() > MAX_COMMAND_ID_CHARS
        {
            return Err(HostError::InvalidRequest {
                field: "command_id",
                detail: format!("must be 1..={MAX_COMMAND_ID_CHARS} characters"),
            });
        }
        if request.text.is_empty() || request.text.chars().count() > MAX_STEER_TEXT_CHARS {
            return Err(HostError::InvalidRequest {
                field: "text",
                detail: format!("must be 1..={MAX_STEER_TEXT_CHARS} characters"),
            });
        }
        let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        let entry = self
            .inner
            .find_active(&active, request.owner_user_id, &request.task_id)?;
        if entry.control.status().is_terminal() {
            return Err(HostError::TaskNotRunning {
                task_id: request.task_id,
                status: entry.control.status().as_str().to_owned(),
            });
        }
        let identity = entry.control.identity().clone();
        let command = SteerCommand {
            conversation_id: &identity.conversation_id,
            attempt_id: &identity.attempt_id,
            command_id: &request.command_id,
            text: &request.text,
            author: request.author.clone(),
        };
        let record = match command.record() {
            Ok(record) => record,
            Err(refusal) => {
                return Err(HostError::InvalidRequest {
                    field: "steer",
                    detail: format!("{refusal:?}"),
                })
            }
        };
        let block_id = record["blockId"].as_str().unwrap_or("").to_owned();
        let accepted = entry.control.enqueue_steer(record);
        Ok(SteerReceipt {
            task_id: request.task_id,
            block_id,
            accepted,
        })
    }

    fn abort(&self, request: AbortRequest) -> Result<AbortReceipt, HostError> {
        if request.owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        let control = {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            match self
                .inner
                .find_active(&active, request.owner_user_id, &request.task_id)
            {
                Ok(entry) => Some(Arc::clone(&entry.control)),
                Err(_) => None,
            }
        };
        if let Some(control) = control {
            if control.status().is_terminal() {
                return Ok(AbortReceipt {
                    task_id: request.task_id,
                    accepted: false,
                    already_cancelled: false,
                });
            }
            let reason = if request.reason.trim().is_empty() {
                "user_abort"
            } else {
                request.reason.trim()
            };
            let accepted = control.cancel(reason);
            return Ok(AbortReceipt {
                task_id: request.task_id,
                accepted,
                already_cancelled: !accepted && control.cancel_token().is_cancelled(),
            });
        }
        self.task_visible(request.owner_user_id, &request.task_id)?;
        Ok(AbortReceipt {
            task_id: request.task_id,
            accepted: false,
            already_cancelled: true,
        })
    }

    fn background_command(&self, request: BackgroundCommandRequest) -> Result<Value, HostError> {
        if request.owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        self.task_visible(request.owner_user_id, &request.task_id)?;
        let commands =
            self.inner
                .commands
                .get()
                .ok_or_else(|| HostError::UnsupportedOperation {
                    operation: "background-command",
                    reason: "no command registry is attached to this execution host".to_owned(),
                })?;
        let round = request
            .payload
            .get("roundNum")
            .or_else(|| request.payload.get("round_num"))
            .or_else(|| request.payload.get("round"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|round| *round > 0)
            .ok_or_else(|| HostError::InvalidRequest {
                field: "roundNum",
                detail: "a positive integer roundNum is required".to_owned(),
            })?;
        let tool_call_id = request
            .payload
            .get("toolCallId")
            .or_else(|| request.payload.get("tool_call_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                let id = request.command_id.trim();
                (!id.is_empty()).then_some(id)
            })
            .filter(|id| id.chars().count() <= 256)
            .ok_or_else(|| HostError::InvalidRequest {
                field: "toolCallId",
                detail: "a non-empty toolCallId (<= 256 characters) is required".to_owned(),
            })?;
        if let Some(result) = commands.background_command(
            request.owner_user_id,
            &request.task_id,
            round,
            tool_call_id,
        ) {
            return Ok(result);
        }
        let snapshot = self.status(request.owner_user_id, &request.task_id)?;
        let reason = if snapshot.status == "running" {
            "no_active_command"
        } else {
            "task_not_running"
        };
        Ok(json!({
            "backgrounded": false,
            "reason": reason,
        }))
    }

    fn submit_event(&self, request: EventRequest) -> Result<Value, HostError> {
        if request.owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        self.task_visible(request.owner_user_id, &request.task_id)?;
        let event_obj = request
            .event
            .as_object()
            .ok_or_else(|| HostError::InvalidRequest {
                field: "event",
                detail: "event payload must be a JSON object".to_owned(),
            })?;
        let event_type = event_obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match event_type {
            "tool_result" | "client_tool_result" => {
                let commands =
                    self.inner
                        .commands
                        .get()
                        .ok_or_else(|| HostError::UnsupportedOperation {
                            operation: "event",
                            reason: "no command registry is attached to this execution host"
                                .to_owned(),
                        })?;
                let mut callback = event_obj.clone();
                callback.remove("type");
                let params = ActiveTurnRegistry::client_tool_callback_params(
                    &request.task_id,
                    &Value::Object(callback),
                )
                .ok_or_else(|| HostError::InvalidRequest {
                    field: "event",
                    detail: "tool_result requires call_id, content, and optional boolean is_error"
                        .to_owned(),
                })?;
                let call_id = params["call_id"].as_str().unwrap_or_default().to_owned();
                if !commands.resolve_client_tool(request.owner_user_id, &request.task_id, &params) {
                    return Err(HostError::TaskNotFound {
                        task_id: request.task_id,
                    });
                }
                Ok(json!({
                    "taskId": request.task_id,
                    "callId": call_id,
                    "resolved": true,
                }))
            }
            "human-response" | "human_response" | "guidance_answer" => {
                let human_gates = self.inner.human_gates.get().ok_or_else(|| {
                    HostError::UnsupportedOperation {
                        operation: "event",
                        reason: "no human-gate registry is attached to this execution host"
                            .to_owned(),
                    }
                })?;
                let guidance_id = event_obj
                    .get("guidanceId")
                    .or_else(|| event_obj.get("guidance_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| {
                        !id.is_empty() && id.chars().count() <= MAX_HUMAN_GATE_REQUEST_ID_LENGTH
                    })
                    .ok_or_else(|| HostError::InvalidRequest {
                        field: "guidanceId",
                        detail: "non-empty guidanceId within length bounds is required".to_owned(),
                    })?;
                let response = event_obj
                    .get("response")
                    .and_then(Value::as_str)
                    .filter(|resp| {
                        !resp.trim().is_empty()
                            && resp.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                    })
                    .ok_or_else(|| HostError::InvalidRequest {
                        field: "response",
                        detail: "non-empty response within length bounds is required".to_owned(),
                    })?;
                match human_gates.answer_owned(request.owner_user_id, guidance_id, response) {
                    Ok(Some(_)) => Ok(json!({
                        "taskId": request.task_id,
                        "guidanceId": guidance_id,
                        "resolved": true,
                    })),
                    Ok(None) => Err(HostError::TaskNotFound {
                        task_id: guidance_id.to_owned(),
                    }),
                    Err(error) if error.code == "database_not_found" => {
                        Err(HostError::TaskNotFound {
                            task_id: guidance_id.to_owned(),
                        })
                    }
                    Err(error) => Err(HostError::LaunchFailed {
                        detail: error.message,
                    }),
                }
            }
            "stdin-response" | "stdin_response" => {
                let commands =
                    self.inner
                        .commands
                        .get()
                        .ok_or_else(|| HostError::UnsupportedOperation {
                            operation: "event",
                            reason: "no command registry is attached to this execution host"
                                .to_owned(),
                        })?;
                let stdin_id = event_obj
                    .get("stdinId")
                    .or_else(|| event_obj.get("stdin_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| {
                        !id.is_empty() && id.chars().count() <= MAX_HUMAN_GATE_REQUEST_ID_LENGTH
                    })
                    .ok_or_else(|| HostError::InvalidRequest {
                        field: "stdinId",
                        detail: "non-empty stdinId within length bounds is required".to_owned(),
                    })?;
                let eof = match event_obj.get("eof") {
                    None | Some(Value::Null) => false,
                    Some(value) => value.as_bool().ok_or_else(|| HostError::InvalidRequest {
                        field: "eof",
                        detail: "eof must be a boolean".to_owned(),
                    })?,
                };
                let input = match event_obj.get("input") {
                    None | Some(Value::Null) => "",
                    Some(value) => value.as_str().ok_or_else(|| HostError::InvalidRequest {
                        field: "input",
                        detail: "input must be a string".to_owned(),
                    })?,
                };
                if input.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH {
                    return Err(HostError::InvalidRequest {
                        field: "input",
                        detail: "input exceeds maximum allowed length".to_owned(),
                    });
                }
                let line = (!eof).then_some(input);
                if !commands.respond_to_command_stdin(request.owner_user_id, stdin_id, line) {
                    return Err(HostError::TaskNotFound {
                        task_id: stdin_id.to_owned(),
                    });
                }
                Ok(json!({
                    "taskId": request.task_id,
                    "stdinId": stdin_id,
                    "resolved": true,
                }))
            }
            _ => Err(HostError::InvalidRequest {
                field: "event.type",
                detail: "expected one of `tool_result`, `human-response`, `stdin-response`"
                    .to_owned(),
            }),
        }
    }

    fn status(&self, owner_user_id: u64, task_id: &str) -> Result<TaskSnapshot, HostError> {
        if owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = active.get(task_id) {
            if entry.owner_user_id != owner_user_id {
                return Err(HostError::TaskNotFound {
                    task_id: task_id.to_owned(),
                });
            }
            let status = entry.control.status();
            return Ok(TaskSnapshot {
                task_id: task_id.to_owned(),
                attempt_id: entry.attempt_id.clone(),
                status: status.as_str(),
                terminal: entry.control.report(),
                queued_steers: entry.control.queued_steers(),
                published_events: entry.control.event_count(),
                last_activity_at_ms: entry.control.last_activity_at_ms(),
            });
        }
        drop(active);
        let mut settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        settled.evict_expired(now_unix_ms());
        match settled.get(task_id) {
            Some(entry) if entry.owner_user_id == owner_user_id => Ok(TaskSnapshot {
                task_id: task_id.to_owned(),
                attempt_id: entry.attempt_id.clone(),
                status: entry.status.as_str(),
                terminal: Some(entry.report.clone()),
                queued_steers: 0,
                published_events: entry.report.published_events,
                last_activity_at_ms: entry.last_activity_at_ms,
            }),
            _ => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
        }
    }

    fn shutdown(&self, reason: &str) -> usize {
        let deadline = self.shutdown_deadline();
        NativeExecutionHost::shutdown_until(self, reason, deadline).active
    }

    fn shutdown_until(&self, reason: &str, deadline: Instant) -> ShutdownSummary {
        NativeExecutionHost::shutdown_until(self, reason, deadline)
    }
}

/// Join worker threads during shutdown up to `deadline`, mirroring
/// `tofu-core-rs::engine::serve::join_worker_threads_for_shutdown`. Any thread
/// that finishes before `deadline` is cleanly joined; any wedged thread still
/// running at `deadline` is detached with a diagnostic warning.
fn join_worker_threads_for_shutdown(
    mut pending: Vec<PendingWorker>,
    tracker: &WorkerExitTracker,
    deadline: Instant,
    reason: &str,
) -> ShutdownSummary {
    let active = pending.len();
    let mut joined = 0usize;
    let reap_finished = |pending: &mut Vec<PendingWorker>, joined: &mut usize| {
        let mut idx = 0;
        while idx < pending.len() {
            if pending[idx].done.load(Ordering::Acquire) || pending[idx].handle.is_finished() {
                let worker = pending.swap_remove(idx);
                let _ = worker.handle.join();
                *joined += 1;
            } else {
                idx += 1;
            }
        }
    };
    while !pending.is_empty() {
        reap_finished(&mut pending, &mut joined);
        if pending.is_empty() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let state = tracker.state.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .iter()
            .any(|worker| worker.done.load(Ordering::Acquire) || worker.handle.is_finished())
        {
            continue;
        }
        let _ = tracker
            .changed
            .wait_timeout(state, remaining)
            .unwrap_or_else(|e| e.into_inner());
    }
    reap_finished(&mut pending, &mut joined);

    let mut detached_threads = Vec::with_capacity(pending.len());
    for worker in pending {
        let thread = worker.handle.thread();
        let thread_id = thread.id();
        let thread_label = match thread.name() {
            Some(name) if !name.is_empty() => format!("{name}({thread_id:?})"),
            _ => format!("{thread_id:?}"),
        };
        eprintln!(
            "[tofu-exec-host] detaching wedged worker thread past shutdown deadline \
             task_id={} attempt_id={} thread_id={:?} thread={} reason={}",
            worker.task_id, worker.attempt_id, thread_id, thread_label, reason
        );
        detached_threads.push(format!(
            "task_id={} attempt_id={} thread={}",
            worker.task_id, worker.attempt_id, thread_label
        ));
        drop(worker.handle);
    }
    ShutdownSummary {
        active,
        joined,
        detached: detached_threads.len(),
        detached_threads,
    }
}

impl Drop for NativeExecutionHost {
    fn drop(&mut self) {
        // Only the owner drops the inner host; a Weak-upgraded task thread
        // never reaches this path. Skip if `shutdown_until` already drained so
        // `Drop` never blocks twice on a detached worker.
        if Arc::strong_count(&self.inner) == 1 && !self.inner.exit_tracker.is_drained() {
            let deadline = self.shutdown_deadline();
            let _ = NativeExecutionHost::shutdown_until(self, "server_shutdown", deadline);
        }
    }
}

/// Wait for a task's terminal report. The caller supplies the wait bound.
pub fn wait_for_terminal(
    host: &NativeExecutionHost,
    owner_user_id: u64,
    task_id: &str,
    timeout: Duration,
) -> Result<Option<SessionReport>, HostError> {
    host.wait_for_terminal(owner_user_id, task_id, timeout)
}

fn short_name(task_id: &str) -> String {
    task_id.chars().take(40).collect()
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_WORKER_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
struct TestSpawnBuilder(std::thread::Builder);

#[cfg(test)]
impl TestSpawnBuilder {
    fn name(self, name: String) -> Self {
        Self(self.0.name(name))
    }

    fn spawn(
        self,
        worker: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        if FAIL_NEXT_WORKER_SPAWN.with(|fail| fail.replace(false)) {
            return Err(std::io::Error::other("injected worker spawn failure"));
        }
        self.0.spawn(worker)
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn task_kind_from_context(context: &Value) -> String {
    context
        .get("taskKind")
        .or_else(|| context.get("kind"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("native-turn")
        .to_owned()
}

fn task_meta_from_context(context: &Value) -> Map<String, Value> {
    let mut meta = Map::new();
    for key in ["topic", "direction", "action", "lang", "creative_mode"] {
        if let Some(value) = context.get(key).filter(|value| !value.is_null()) {
            meta.insert(key.to_owned(), value.clone());
        }
    }
    meta
}

fn failed_report(request: &StartRequest, error: &HostError) -> SessionReport {
    failed_report_detail(request, error.code(), &error.detail())
}

fn failed_report_detail(request: &StartRequest, code: &str, detail: &str) -> SessionReport {
    failed_report_fields(
        &request.identity.task_id,
        &request.identity.attempt_id,
        request.content.clone(),
        code,
        detail,
    )
}

fn failed_report_fields(
    task_id: &str,
    attempt_id: &str,
    content: String,
    code: &str,
    detail: &str,
) -> SessionReport {
    SessionReport {
        task_id: task_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        terminal: "error",
        terminal_committed: false,
        finish_reason: None,
        content,
        error_kind: Some(code.to_owned()),
        error_detail: Some(detail.to_owned()),
        requests: 0,
        tools: Vec::new(),
        published_events: 0,
    }
}

#[cfg(test)]
mod conversation_abort_tests {
    use super::*;
    use crate::execution_host::engine::{NullEventSink, SessionLauncher};
    use crate::execution_host::ops::StartRequest;
    use crate::execution_host::task::{SessionReport, TaskStatus};
    use crate::execution_host::CancelToken;
    use std::sync::Arc;

    struct BlockingLauncher {
        entered: Option<Arc<std::sync::Barrier>>,
    }

    impl BlockingLauncher {
        fn new() -> Self {
            Self { entered: None }
        }

        fn with_barrier(entered: Arc<std::sync::Barrier>) -> Self {
            Self {
                entered: Some(entered),
            }
        }
    }

    impl SessionLauncher for BlockingLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            let (tx, rx) = std::sync::mpsc::channel();
            let _guard = cancel.on_cancel(move || {
                let _ = tx.send(());
            });
            if let Some(entered) = &self.entered {
                entered.wait();
            }
            let _ = rx.recv();
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "aborted",
                terminal_committed: true,
                finish_reason: Some("aborted".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 0,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    fn request(conversation_id: &str) -> StartRequest {
        StartRequest {
            identity: crate::execution_host::ops::TaskIdentity {
                owner_user_id: 7,
                task_id: format!("dag-{conversation_id}"),
                conversation_id: conversation_id.to_owned(),
                turn_id: "turn-1".to_owned(),
                attempt_id: "attempt-1".to_owned(),
            },
            model: "worker-model".to_owned(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: vec![crate::execution_host::Message::text(
                crate::execution_host::Role::User,
                "Implement n1",
            )],
            content: String::new(),
            base_revision: 0,
            context: serde_json::json!({}),
        }
    }

    #[test]
    fn rejected_replacement_preserves_terminal_receipt_and_duplicate_start() {
        let host = NativeExecutionHost::new(Arc::new(BlockingLauncher::new()));
        let original = request("conv-replacement");
        let task_id = &original.identity.task_id;
        host.start(original.clone()).unwrap();
        assert!(
            host.abort_conversation(7, "conv-replacement", "user_abort")
                .unwrap()
                .accepted
        );
        let terminal = wait_for_terminal(&host, 7, task_id, Duration::from_secs(5))
            .unwrap()
            .unwrap();

        let mut replacement = original.clone();
        replacement.identity.attempt_id = "attempt-2".into();
        let mut invalid = replacement.clone();
        invalid.model.clear();
        assert!(matches!(
            host.start(invalid),
            Err(HostError::InvalidRequest { field: "model", .. })
        ));
        assert_eq!(
            host.status(7, task_id).unwrap().terminal,
            Some(terminal.clone())
        );

        FAIL_NEXT_WORKER_SPAWN.with(|fail| fail.set(true));
        assert!(matches!(
            host.start(replacement.clone()),
            Err(HostError::ThreadSpawn { .. })
        ));
        let status = host.status(7, task_id).unwrap();
        assert_eq!(status.attempt_id, "attempt-1");
        assert_eq!(status.terminal, Some(terminal));
        assert!(host.start(original.clone()).unwrap().duplicate);

        assert!(!host.start(replacement.clone()).unwrap().duplicate);
        let status = host.status(7, task_id).unwrap();
        assert_eq!(status.attempt_id, "attempt-2");
        assert!(status.terminal.is_none());
        assert!(host.start(replacement).unwrap().duplicate);
    }

    #[test]
    fn abort_conversation_finds_the_task_by_worker_conversation() {
        let entered = Arc::new(std::sync::Barrier::new(2));
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
            Arc::new(NullEventSink),
        );
        let (settled_tx, settled_rx) = std::sync::mpsc::channel();
        host.observe_settlements(Arc::new(move |task, report| {
            let _ = settled_tx.send((task.identity.task_id.clone(), report.status()));
        }));
        let receipt = host.start(request("conv-worker")).expect("start");
        assert!(!receipt.duplicate);
        entered.wait();

        let aborted = host
            .abort_conversation(7, "conv-worker", "parked for redline")
            .expect("abort by conversation");
        assert!(aborted.accepted);
        assert_eq!(aborted.task_id, "dag-conv-worker");

        // A foreign owner can never address the worker.
        assert!(matches!(
            host.abort_conversation(8, "conv-worker", "not mine"),
            Err(HostError::TaskNotFound { .. })
        ));
        // Unknown conversation is a typed not-found, never a silent Ok.
        assert!(matches!(
            host.abort_conversation(7, "conv-unknown", "missing"),
            Err(HostError::TaskNotFound { .. })
        ));

        // Wait deterministically for the cancelled launcher to settle and move
        // from `active` to `settled`, then verify a second abort is an
        // idempotent no-op that still resolves the same conversation.
        let report = wait_for_terminal(&host, 7, "dag-conv-worker", Duration::from_secs(5))
            .expect("status lookup succeeds")
            .expect("cancelled task reports terminal settlement");
        assert_eq!(report.terminal, "aborted");
        assert_eq!(report.status(), TaskStatus::Aborted);
        assert_eq!(
            settled_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("settlement observer fires"),
            ("dag-conv-worker".to_owned(), TaskStatus::Aborted)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while host
            .inner
            .settled
            .lock()
            .unwrap()
            .get("dag-conv-worker")
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "settled row was not published after observer returned"
            );
            std::thread::yield_now();
        }
        let settled = host
            .abort_conversation(7, "conv-worker", "again")
            .expect("settled task stays addressable");
        assert!(!settled.accepted);
        assert!(settled.already_cancelled);
        assert_eq!(settled.task_id, "dag-conv-worker");
    }

    #[test]
    fn joining_a_slow_settling_task_does_not_stall_other_conversations() {
        struct InstantLauncher;

        impl SessionLauncher for InstantLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: String::new(),
                    error_kind: None,
                    error_detail: None,
                    requests: 0,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        let observer_entered = Arc::new(std::sync::Barrier::new(2));
        let observer_release = Arc::new(std::sync::Barrier::new(2));
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(InstantLauncher),
            Arc::new(NullEventSink),
        ));
        let entered_clone = Arc::clone(&observer_entered);
        let release_clone = Arc::clone(&observer_release);
        host.observe_settlements(Arc::new(move |task, _report| {
            if task.identity.task_id == "dag-conv-slow" && task.identity.attempt_id == "attempt-1" {
                entered_clone.wait();
                release_clone.wait();
            }
        }));

        host.start(request("conv-slow"))
            .expect("start first attempt");
        // Worker is now terminal in `active` but still blocked inside settlement observer.
        observer_entered.wait();

        let retry_host = Arc::clone(&host);
        let retry_handle = std::thread::spawn(move || {
            let mut next = request("conv-slow");
            next.identity.attempt_id = "attempt-2".to_owned();
            retry_host.start(next)
        });

        // Wait deterministically until the retry thread has taken the stale
        // join handle out of `active` and released the admission lock to block
        // on `join()`.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while host
            .inner
            .active
            .lock()
            .unwrap()
            .get("dag-conv-slow")
            .is_none_or(|entry| entry.join.is_some())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "retry thread did not take the stale join handle"
            );
            std::thread::yield_now();
        }

        // An unrelated conversation must be admitted immediately without waiting
        // for `conv-slow`'s exiting thread.
        let other = host
            .start(request("conv-other"))
            .expect("unrelated conversation starts while stale task joins");
        assert!(other.accepted);
        assert!(!other.duplicate);

        observer_release.wait();
        let retry_receipt = retry_handle
            .join()
            .expect("retry thread exited cleanly")
            .expect("second attempt starts after stale join");
        assert!(retry_receipt.accepted);
        assert!(!retry_receipt.duplicate);
        assert_eq!(retry_receipt.attempt_id, "attempt-2");
    }

    #[test]
    fn prepare_runs_unlocked_and_passes_payload_without_double_setup() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use std::sync::Barrier;

        struct PreparedToken(usize);

        struct BarrierLauncher {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
            prepare_calls: Arc<AtomicUsize>,
            launch_calls: Arc<AtomicUsize>,
            prepared_hits: Arc<AtomicUsize>,
        }

        impl SessionLauncher for BarrierLauncher {
            fn prepare(
                &self,
                task: &StartRequest,
            ) -> Result<crate::execution_host::engine::PreparedLaunch, HostError> {
                let n = self.prepare_calls.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                if task.identity.conversation_id == "conv-slow-prepare" {
                    self.entered.wait();
                    self.release.wait();
                }
                Ok(Box::new(PreparedToken(n)))
            }

            fn launch(
                &self,
                _task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                self.launch_calls.fetch_add(1, AtomicOrdering::SeqCst);
                panic!("launch_prepared must be invoked instead of launch");
            }

            fn launch_prepared(
                &self,
                task: &StartRequest,
                prepared: crate::execution_host::engine::PreparedLaunch,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                let token = prepared
                    .downcast::<PreparedToken>()
                    .expect("prepared payload must reach worker thread");
                assert!(token.0 > 0);
                self.prepared_hits.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: String::new(),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let prepare_calls = Arc::new(AtomicUsize::new(0));
        let launch_calls = Arc::new(AtomicUsize::new(0));
        let prepared_hits = Arc::new(AtomicUsize::new(0));
        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(BarrierLauncher {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                prepare_calls: Arc::clone(&prepare_calls),
                launch_calls: Arc::clone(&launch_calls),
                prepared_hits: Arc::clone(&prepared_hits),
            }),
            Arc::new(NullEventSink),
        ));

        let slow_host = Arc::clone(&host);
        let slow_thread = std::thread::spawn(move || slow_host.start(request("conv-slow-prepare")));
        entered.wait();

        // While conv-slow-prepare is blocked inside prepare(), another
        // conversation must admit and complete without waiting on any lock.
        let fast = host
            .start(request("conv-fast"))
            .expect("fast start must not block on slow prepare");
        assert!(fast.accepted);
        let fast_report =
            wait_for_terminal(host.as_ref(), 7, "dag-conv-fast", Duration::from_secs(5))
                .unwrap()
                .expect("fast task settled");
        assert_eq!(fast_report.terminal, "done");

        release.wait();
        let slow = slow_thread.join().unwrap().expect("slow start succeeds");
        assert!(slow.accepted);
        let slow_report = wait_for_terminal(
            host.as_ref(),
            7,
            "dag-conv-slow-prepare",
            Duration::from_secs(5),
        )
        .unwrap()
        .expect("slow task settled");
        assert_eq!(slow_report.terminal, "done");

        assert_eq!(prepare_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(launch_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(prepared_hits.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn compact_settled_reports_strips_committed_payloads_after_observer() {
        use crate::execution_host::task::ToolCallReport;

        struct HeavyLauncher {
            committed: bool,
        }

        impl SessionLauncher for HeavyLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: self.committed,
                    finish_reason: Some("stop".to_owned()),
                    content: "large assistant body".to_owned(),
                    error_kind: None,
                    error_detail: None,
                    requests: 2,
                    tools: vec![ToolCallReport {
                        round: 1,
                        call_id: "c1".to_owned(),
                        name: "read_file".to_owned(),
                        effect_state: Some("returned".to_owned()),
                        is_error: false,
                        result_chars: 100,
                        result_preview: "preview".to_owned(),
                    }],
                    published_events: 5,
                })
            }
        }

        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let committed_host = NativeExecutionHost::with_event_sink(
            Arc::new(HeavyLauncher { committed: true }),
            Arc::new(NullEventSink),
        )
        .with_compact_settled_reports(true);
        committed_host.observe_settlements(Arc::new(move |_, report| {
            let _ = observed_tx.send(report.content.clone());
        }));
        committed_host.start(request("conv-compact")).unwrap();
        assert_eq!(
            observed_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("settlement observer receives uncompacted content"),
            "large assistant body"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while committed_host
            .inner
            .settled
            .lock()
            .unwrap()
            .get("dag-conv-compact")
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "compacted settled report was not published"
            );
            std::thread::yield_now();
        }
        let snap = committed_host.status(7, "dag-conv-compact").unwrap();
        let report = snap.terminal.expect("settled report");
        assert!(report.terminal_committed);
        assert!(report.content.is_empty());
        assert!(report.tools.is_empty());
        assert_eq!(report.requests, 2);
        assert_eq!(report.published_events, 5);

        // Uncommitted reports retain their payload so diagnostics are preserved.
        let uncommitted_host = NativeExecutionHost::with_event_sink(
            Arc::new(HeavyLauncher { committed: false }),
            Arc::new(NullEventSink),
        )
        .with_compact_settled_reports(true);
        uncommitted_host.start(request("conv-uncommitted")).unwrap();
        let report = wait_for_terminal(
            &uncommitted_host,
            7,
            "dag-conv-uncommitted",
            Duration::from_secs(5),
        )
        .unwrap()
        .expect("uncommitted report");
        assert!(!report.terminal_committed);
        assert_eq!(report.content, "large assistant body");
        assert_eq!(report.tools.len(), 1);
    }

    #[test]
    fn owner_snapshot_lists_a_task_once_while_it_settles() {
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::new()),
            Arc::new(NullEventSink),
        );
        let publishing = Arc::new(std::sync::Barrier::new(2));
        let worker = Arc::clone(&publishing);
        host.observe_settlements(Arc::new(move |_, _| {
            worker.wait();
        }));
        host.start(request("handoff")).unwrap();
        host.abort_conversation(7, "handoff", "stop").unwrap();

        // The terminal report precedes the move between the two task tables.
        publishing.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rows = host.snapshot_owned(7);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["task_id"], "dag-handoff");
            if !rows[0]["finished_at"].is_null() {
                assert_eq!(rows[0]["status"], "aborted");
                break;
            }
            assert!(Instant::now() < deadline, "missing settled receipt");
            std::thread::yield_now();
        }
    }

    #[test]
    fn owner_snapshot_and_secondary_index_stay_isolated_across_owners() {
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::new()),
            Arc::new(NullEventSink),
        );
        let mut r1 = request("conv-a");
        r1.identity.owner_user_id = 7;
        r1.identity.task_id = "task-owner7".into();
        let mut r2 = request("conv-a");
        r2.identity.owner_user_id = 8;
        r2.identity.task_id = "task-owner8".into();

        host.start(r1).unwrap();
        host.start(r2).unwrap();

        let rows7 = host.snapshot_owned(7);
        assert_eq!(rows7.len(), 1);
        assert_eq!(rows7[0]["task_id"], "task-owner7");

        let rows8 = host.snapshot_owned(8);
        assert_eq!(rows8.len(), 1);
        assert_eq!(rows8[0]["task_id"], "task-owner8");

        let aborted = host.abort_conversation(7, "conv-a", "stop").unwrap();
        assert_eq!(aborted.task_id, "task-owner7");
        assert!(aborted.accepted);

        // Owner 8's task on the same conversation id remains running.
        assert_eq!(host.status(8, "task-owner8").unwrap().status, "running");
        let _ = host.shutdown("test_done");
    }

    #[test]
    fn panicking_settlement_observer_never_wedges_task_in_active() {
        struct QuickLauncher;
        impl SessionLauncher for QuickLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                _cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "done",
                    terminal_committed: true,
                    finish_reason: Some("stop".to_owned()),
                    content: "ok".to_owned(),
                    error_kind: None,
                    error_detail: None,
                    requests: 1,
                    tools: Vec::new(),
                    published_events: 1,
                })
            }
        }

        let host =
            NativeExecutionHost::with_event_sink(Arc::new(QuickLauncher), Arc::new(NullEventSink));
        host.observe_settlements(Arc::new(|_, _| {
            panic!("simulated observer failure");
        }));

        host.start(request("conv-panic-observer")).expect("start");
        let report = wait_for_terminal(&host, 7, "dag-conv-panic-observer", Duration::from_secs(5))
            .expect("wait succeeds")
            .expect("report ready");
        assert_eq!(report.terminal, "done");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while host
            .inner
            .active
            .lock()
            .unwrap()
            .get("dag-conv-panic-observer")
            .is_some()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "task stayed wedged in active after observer panic"
            );
            std::thread::yield_now();
        }
        assert!(host
            .inner
            .settled
            .lock()
            .unwrap()
            .get("dag-conv-panic-observer")
            .is_some());
    }

    #[test]
    fn settled_retention_evicts_by_capacity_and_ttl() {
        let mut table = SettledTable::new(SettledRetentionPolicy {
            ttl_ms: 1_000,
            max_entries: 2,
        });
        let make_row = |task_id: &str, finished_at_ms: u64| SettledTask {
            owner_user_id: 7,
            conversation_id: "conv-ret".to_owned(),
            attempt_id: "att-1".to_owned(),
            kind: "native-turn".to_owned(),
            meta_extra: Map::new(),
            created_at_ms: finished_at_ms,
            finished_at_ms,
            status: TaskStatus::Completed,
            report: SessionReport {
                task_id: task_id.to_owned(),
                attempt_id: "att-1".to_owned(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 0,
            },
            last_activity_at_ms: finished_at_ms,
            retention_gen: 0,
        };

        table.insert("t-1".into(), make_row("t-1", 100), 100);
        table.insert("t-2".into(), make_row("t-2", 200), 200);
        table.insert("t-3".into(), make_row("t-3", 300), 300);

        // Capacity cap evicts oldest (t-1) while retaining t-2 and t-3.
        assert!(table.get("t-1").is_none());
        assert!(table.get("t-2").is_some());
        assert!(table.get("t-3").is_some());

        // TTL eviction drops t-2 at now=1200 (age 1000 >= 1000) while keeping t-3 (age 900).
        table.evict_expired(1_200);
        assert!(table.get("t-2").is_none());
        assert!(table.get("t-3").is_some());

        // At now=1300, t-3 expires as well.
        table.evict_expired(1_300);
        assert!(table.get("t-3").is_none());
        assert_eq!(table.owner_task_ids(7).count(), 0);
    }

    #[test]
    fn with_storage_readiness_fence_preserves_attached_registries_and_shutdown_drains_fence() {
        use crate::execution_host::storage_fence::StorageReadinessState;

        let commands = ActiveTurnRegistry::new();
        let human_gates = PendingHumanGateRegistry::new();
        let fence = StorageReadinessFence::shared();
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::new()),
            Arc::new(NullEventSink),
        )
        .with_command_registry(Arc::clone(&commands))
        .with_human_gates(Arc::clone(&human_gates));
        host.observe_settlements(Arc::new(|_, _| {}));

        let host = host.with_storage_readiness_fence(Arc::clone(&fence));
        assert!(host.inner.settlement.get().is_some());
        assert!(host.inner.commands.get().is_some());
        assert!(host.inner.human_gates.get().is_some());

        assert!(!matches!(
            fence.state(),
            StorageReadinessState::Draining { .. }
        ));
        let _ = host.shutdown("test_shutdown");
        assert!(matches!(
            fence.state(),
            StorageReadinessState::Draining { .. }
        ));
    }

    #[test]
    fn abort_conversation_cancels_all_non_terminal_tasks_on_conversation() {
        let entered = Arc::new(std::sync::Barrier::new(3));
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
            Arc::new(NullEventSink),
        );

        let mut r1 = request("conv-multi");
        r1.identity.task_id = "task-a".into();
        let mut r2 = request("conv-multi");
        r2.identity.task_id = "task-b".into();
        host.start(r1).expect("start task-a");
        host.start(r2).expect("start task-b");
        entered.wait();

        let receipt = host
            .abort_conversation(7, "conv-multi", "stop_all")
            .expect("abort all tasks on conversation");
        assert!(receipt.accepted);

        // Both tasks must settle as aborted, not only the first lexicographic ID.
        let rep_a = wait_for_terminal(&host, 7, "task-a", Duration::from_secs(5))
            .expect("wait task-a")
            .expect("task-a settled");
        let rep_b = wait_for_terminal(&host, 7, "task-b", Duration::from_secs(5))
            .expect("wait task-b")
            .expect("task-b settled");
        assert_eq!(rep_a.status(), TaskStatus::Aborted);
        assert_eq!(rep_b.status(), TaskStatus::Aborted);
    }

    #[test]
    fn shutdown_until_detaches_wedged_worker_and_joins_cooperative_worker() {
        use std::sync::{mpsc, Barrier};

        struct MixedLauncher {
            both_entered: Arc<Barrier>,
            coop_exited: Arc<AtomicBool>,
            wedged_release_rx: Mutex<Option<mpsc::Receiver<()>>>,
            wedged_exited: Arc<AtomicBool>,
        }

        impl SessionLauncher for MixedLauncher {
            fn launch(
                &self,
                task: &StartRequest,
                _control: Arc<TaskControl>,
                cancel: CancelToken,
                _sink: Arc<dyn EventSink>,
            ) -> Result<SessionReport, HostError> {
                if task.identity.task_id == "task-coop" {
                    let (tx, rx) = mpsc::channel();
                    let _guard = cancel.on_cancel(move || {
                        let _ = tx.send(());
                    });
                    self.both_entered.wait();
                    let _ = rx.recv();
                    self.coop_exited.store(true, Ordering::SeqCst);
                } else {
                    let release_rx = self.wedged_release_rx.lock().unwrap().take().unwrap();
                    self.both_entered.wait();
                    // Deliberately ignore `cancel` until the test releases us.
                    let _ = release_rx.recv();
                    self.wedged_exited.store(true, Ordering::SeqCst);
                }
                Ok(SessionReport {
                    task_id: task.identity.task_id.clone(),
                    attempt_id: task.identity.attempt_id.clone(),
                    terminal: "aborted",
                    terminal_committed: true,
                    finish_reason: Some("aborted".to_owned()),
                    content: String::new(),
                    error_kind: None,
                    error_detail: None,
                    requests: 0,
                    tools: Vec::new(),
                    published_events: 0,
                })
            }
        }

        struct ReleaseOnDrop(Option<mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let both_entered = Arc::new(Barrier::new(3));
        let coop_exited = Arc::new(AtomicBool::new(false));
        let wedged_exited = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = mpsc::channel();
        let _release_guard = ReleaseOnDrop(Some(release_tx));

        let host = Arc::new(NativeExecutionHost::with_event_sink(
            Arc::new(MixedLauncher {
                both_entered: Arc::clone(&both_entered),
                coop_exited: Arc::clone(&coop_exited),
                wedged_release_rx: Mutex::new(Some(release_rx)),
                wedged_exited: Arc::clone(&wedged_exited),
            }),
            Arc::new(NullEventSink),
        ));

        let mut coop = request("conv-coop");
        coop.identity.task_id = "task-coop".into();
        let mut wedged = request("conv-wedged");
        wedged.identity.task_id = "task-wedged".into();
        wedged.identity.attempt_id = "attempt-wedged".into();
        host.start(coop).expect("start coop");
        host.start(wedged).expect("start wedged");
        both_entered.wait();

        let (done_tx, done_rx) = mpsc::channel::<ShutdownSummary>();
        let shutdown_host = Arc::clone(&host);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(80);
        let waiter = std::thread::spawn(move || {
            let summary = shutdown_host.shutdown_until("test_shutdown", deadline);
            let _ = done_tx.send(summary);
        });

        let summary = match done_rx.recv_timeout(Duration::from_millis(300)) {
            Ok(summary) => summary,
            Err(_) => {
                drop(_release_guard);
                let _ = waiter.join();
                panic!("shutdown_until hung past deadline with a wedged worker");
            }
        };
        let elapsed = started.elapsed();
        waiter.join().expect("shutdown caller exited");

        assert!(
            elapsed < Duration::from_millis(300),
            "shutdown_until took too long: {elapsed:?}"
        );
        assert!(
            coop_exited.load(Ordering::SeqCst),
            "cooperative worker must be joined before shutdown_until returns"
        );
        assert!(
            !wedged_exited.load(Ordering::SeqCst),
            "wedged worker must still be running when detached at deadline"
        );
        assert_eq!(summary.active, 2);
        assert_eq!(summary.joined, 1);
        assert_eq!(summary.detached, 1);
        assert!(
            summary
                .detached_threads
                .iter()
                .any(|entry| entry.contains("task-wedged") && entry.contains("attempt-wedged")),
            "detached thread detail missing identity: {:?}",
            summary.detached_threads
        );

        // Dropping the host after `shutdown_until` must not block waiting on the detached worker.
        let drop_started = Instant::now();
        drop(host);
        assert!(
            drop_started.elapsed() < Duration::from_millis(200),
            "Drop blocked after shutdown_until already drained"
        );
    }

    #[test]
    fn shutdown_until_returns_promptly_when_all_workers_cooperate() {
        let entered = Arc::new(std::sync::Barrier::new(2));
        let host = NativeExecutionHost::with_event_sink(
            Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
            Arc::new(NullEventSink),
        );
        host.start(request("conv-fast-stop")).expect("start");
        entered.wait();

        let started = Instant::now();
        let summary = host.shutdown_until("test_shutdown", started + Duration::from_secs(5));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cooperative shutdown waited unnecessarily: {:?}",
            started.elapsed()
        );
        assert_eq!(summary.active, 1);
        assert_eq!(summary.joined, 1);
        assert_eq!(summary.detached, 0);
        assert!(summary.detached_threads.is_empty());
    }
}
