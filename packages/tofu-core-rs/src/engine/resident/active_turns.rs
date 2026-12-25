//! Active turn registry, command round guards, steering, and client-tool waiters.

use super::*;
use std::collections::HashSet;
use std::sync::Condvar;

/// A planned restart's drain closed attempt admission in this dying process.
pub const REFUSED_BY_PLANNED_RESTART: &str =
    "this host is quiescing for a planned restart; no new attempt is admitted";

/// One live attempt as a stop observes it ([`ActiveTurnRegistry::live_attempts`]):
/// which attempt it is, and whether its committed work already sits at a
/// resumable boundary a successor can continue from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAttempt {
    pub task_id: String,
    pub attempt_id: String,
    pub status: String,
    pub at_resumable_boundary: bool,
}

/// The active attempt or background command a restart request came from.
///
/// A restart requested from inside one of this host's own command sessions
/// (`ship` launched by a server-managed session, for example) is a
/// self-referential request: that attempt is blocked waiting for the restart
/// answer, so holding the restart for it deadlocks until the deadline and the
/// stop's drain then kills the requester's process group before it can finish
/// the deploy's smoke/probe/receipt closure. The requester is resolved from the
/// process session id of the caller-supplied `requesterPid` against the command
/// sessions this registry tracks — never guessed from a bare count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartRequester {
    /// The process the restart caller named.
    pub pid: u32,
    /// Its isolated command session leader (`setsid` pid == pgid == sid).
    pub session_id: u32,
    /// The owning task, when the session belongs to one this registry knows.
    pub task_id: Option<String>,
    /// The owning active attempt, when its turn is still registered.
    pub attempt_id: Option<String>,
    /// The tracked background command whose session this is, if any.
    pub background_command_id: Option<String>,
    /// The requester's attempt is still in the active-turn registry and was
    /// therefore excluded from the restart hold's in-flight count.
    pub active_attempt: bool,
}

impl RestartRequester {
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "sessionId": self.session_id,
            "taskId": self.task_id,
            "attemptId": self.attempt_id,
            "backgroundCommandId": self.background_command_id,
            "activeAttempt": self.active_attempt,
        })
    }
}

#[cfg(target_os = "linux")]
fn process_session_id(pid: u32) -> Option<u32> {
    if pid <= 1 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close_paren = stat.rfind(')')?;
    let mut fields = stat[close_paren + 1..].split_ascii_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    let _pgrp = fields.next()?;
    let session = fields.next()?.parse::<u32>().ok()?;
    (session > 1).then_some(session)
}

/// Registration descriptor for a live Turn executing in this resident process.
#[derive(Clone)]
pub struct ActiveTurnRegistration {
    pub owner_user_id: u64,
    pub task_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub status: String,
    pub cancel: CancelToken,
    pub pid: Option<u32>,
}

struct ActiveTurnEntry {
    owner_user_id: u64,
    task_id: String,
    conversation_id: String,
    turn_id: String,
    attempt_id: String,
    status: String,
    cancel: CancelToken,
    pid: Option<u32>,
    /// The stop that cancelled this attempt, stamped at the moment the stop's
    /// cancel reached it (`engine::stop_attribution`): the attempt's own record
    /// names the cause and the restart instead of reading as an arbitrary
    /// cancellation.
    stop: Option<super::super::stop_attribution::StopAttribution>,
    work_unit: Option<Value>,
    foreground_commands: Vec<ForegroundCommandSlot>,
    handoff_stop_scope: Option<BackgroundCommandScope>,
    #[cfg(target_os = "linux")]
    handoff_delivery: Option<super::super::tools::command_background::Delivery>,
    command_rounds: HashMap<String, u32>,
    command_events:
        HashMap<(String, std::thread::ThreadId), (String, super::super::ports::ToolEventPublisher)>,
    started_at_ms: u64,
    steers: VecDeque<Value>,
    guidance_answers: VecDeque<String>,
    client_tool_calls: HashMap<String, Arc<PendingClientTool>>,
    compaction_retry: Option<CompactionRetry>,
    /// The attempt reported that its committed work is at a resumable boundary:
    /// a successor resumes it from that checkpoint, so a stop may end while this
    /// entry is still registered without losing anything (`engine::restart_drain`).
    at_resumable_boundary: bool,
}

#[derive(Clone)]
struct CompactionRetry {
    generation: Arc<()>,
    worker: WorkerClaim,
    tenant: String,
    catalog_revision: u64,
    request_id: Option<String>,
}

/// RAII guard that automatically unregisters an active Turn when dropped.
pub struct ActiveTurnGuard {
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) task_id: Option<String>,
}

impl ActiveTurnGuard {
    pub fn task_id(&self) -> &str {
        self.task_id.as_deref().unwrap_or("")
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if let Some(task_id) = self.task_id.take() {
            self.registry.unregister(&task_id);
        }
    }
}

/// Binds an exact tool round until the command tool finishes.
pub struct CommandRoundGuard {
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) task_id: String,
    pub(super) tool_call_id: String,
    pub(super) round: u32,
}

impl Drop for CommandRoundGuard {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = active.get_mut(&self.task_id) {
            if turn.command_rounds.get(&self.tool_call_id) == Some(&self.round) {
                turn.command_rounds.remove(&self.tool_call_id);
            }
        }
    }
}

use super::settled_turns::{SettledTaskEntry, SettledTurnsTable};

/// Owner-scoped registry of live Turns and background commands hosted in this
/// resident process. Holds no capacity cap: every accepted Turn registers freely.
#[derive(Default)]
pub struct ActiveTurnRegistry {
    pub(crate) command_stdin: Arc<super::super::tools::command_stdin::CommandStdinRegistry>,
    turns: Mutex<HashMap<String, ActiveTurnEntry>>,
    /// Signals every change to the live set (admission, settlement, an attempt
    /// reaching a resumable boundary), so a stop observes quiescence instead of
    /// polling a wall clock (`engine::restart_drain`).
    turns_cv: Condvar,
    pub(super) settled_turns: Mutex<SettledTurnsTable>,
    /// A planned restart is draining: new attempt admissions are refused so the
    /// successor process owns them (`engine::restart_drain`).
    quiescing: std::sync::atomic::AtomicBool,
    /// Attempt IDs that reported a resumable boundary while this registry was
    /// quiescing (retained even if they finish settling and unregister before
    /// the drain builds its final report). Lock after `turns` when holding both.
    quiesce_resumable: Mutex<HashSet<String>>,
    /// Attempt IDs explicitly deferred in-process by this live resident host
    /// (e.g. `worker.deferred` after a transient storage outage prevented
    /// committing terminal settlement). Consumed on reclaim so takeover recovery
    /// never misattributes a live in-process deferral to a `server_restart`.
    deferred_attempts: Mutex<HashSet<String>>,
    /// The last planned-restart drain record (`engine::restart_drain`).
    last_drain: Mutex<Option<Value>>,
    /// The stop this process is serving right now ([`super::super::stop_attribution`]).
    /// Replaced, never merged: one process has one stop in progress, and an
    /// attempt reads it back through [`Self::stop_attribution_for`].
    stop: Mutex<Option<super::super::stop_attribution::StopAttribution>>,
    stop_cv: Condvar,
    background_commands: Mutex<HashMap<String, Arc<BackgroundCommandHandle>>>,
    #[cfg(target_os = "linux")]
    pub(in crate::engine) background_poll_events:
        Arc<super::super::tools::command_background_wait::BackgroundPollEvents>,
}

pub(crate) struct CommandEventsGuard {
    pub(super) registry: Arc<ActiveTurnRegistry>,
    task: String,
    occurrence: (String, std::thread::ThreadId),
}

impl Drop for CommandEventsGuard {
    fn drop(&mut self) {
        let mut turns = self
            .registry
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = turns.get_mut(&self.task) {
            turn.command_events.remove(&self.occurrence);
        }
    }
}

pub(in crate::engine) struct ClientToolWaiter {
    pub(super) registry: Arc<ActiveTurnRegistry>,
    task: String,
    pub(super) call: String,
    pub(super) slot: Arc<PendingClientTool>,
    pub(super) cancel: CancelToken,
}

impl ClientToolWaiter {
    pub fn wait(&self, timeout: Duration) -> ClientToolOutcome {
        self.slot.wait(timeout, &self.cancel)
    }
}

impl Drop for ClientToolWaiter {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.slot.close();
        if let Some(turn) = active.get_mut(&self.task) {
            if turn
                .client_tool_calls
                .get(&self.call)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                turn.client_tool_calls.remove(&self.call);
            }
        }
    }
}

impl ActiveTurnRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn register(
        self: &Arc<Self>,
        reg: ActiveTurnRegistration,
    ) -> Result<ActiveTurnGuard, &'static str> {
        if reg.owner_user_id == 0 || reg.task_id.is_empty() {
            return Err(
                "active turn registration requires positive owner_user_id and non-empty task_id",
            );
        }
        if self.is_quiescing() {
            return Err(REFUSED_BY_PLANNED_RESTART);
        }
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_quiescing() {
            return Err(REFUSED_BY_PLANNED_RESTART);
        }
        if guard.contains_key(&reg.task_id) {
            return Err("task_id is already registered as an active turn");
        }
        let task_id = reg.task_id.clone();
        let attempt_id = reg.attempt_id.clone();
        guard.insert(
            task_id.clone(),
            ActiveTurnEntry {
                owner_user_id: reg.owner_user_id,
                task_id: reg.task_id,
                conversation_id: reg.conversation_id,
                turn_id: reg.turn_id,
                attempt_id: reg.attempt_id,
                status: reg.status,
                cancel: reg.cancel,
                pid: reg.pid,
                stop: None,
                work_unit: None,
                foreground_commands: Vec::new(),
                handoff_stop_scope: None,
                #[cfg(target_os = "linux")]
                handoff_delivery: None,
                command_rounds: HashMap::new(),
                command_events: HashMap::new(),
                started_at_ms: now_unix_ms(),
                steers: VecDeque::new(),
                guidance_answers: VecDeque::new(),
                client_tool_calls: HashMap::new(),
                compaction_retry: None,
                at_resumable_boundary: false,
            },
        );
        drop(guard);
        if !attempt_id.is_empty() {
            self.deferred_attempts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&attempt_id);
        }
        self.turns_cv.notify_all();
        self.settled_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task_id);
        Ok(ActiveTurnGuard {
            registry: Arc::clone(self),
            task_id: Some(task_id),
        })
    }

    /// Close admission for a planned restart: every later `register` is
    /// refused (the successor process accepts the work). Idempotent.
    pub fn begin_quiesce(&self) {
        self.quiescing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.turns_cv.notify_all();
        #[cfg(target_os = "linux")]
        self.background_poll_events.notify_all();
    }

    /// True once a planned restart's drain closed admission.
    pub fn is_quiescing(&self) -> bool {
        self.quiescing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Record that `attempt_id` was deferred in-process by this live resident
    /// process (e.g. `worker.deferred` when terminal settlement could not commit)
    /// so same-PID reclaim never stamps a phantom `server_restart`.
    pub fn mark_deferred_attempt(&self, attempt_id: &str) {
        if attempt_id.is_empty() {
            return;
        }
        self.deferred_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(attempt_id.to_owned());
    }

    /// Consume and return whether `attempt_id` was previously marked deferred by
    /// this live process.
    pub fn take_deferred_attempt(&self, attempt_id: &str) -> bool {
        if attempt_id.is_empty() {
            return false;
        }
        self.deferred_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(attempt_id)
    }

    /// Non-destructively check whether `attempt_id` is currently marked deferred
    /// in this process.
    pub fn is_deferred_attempt(&self, attempt_id: &str) -> bool {
        if attempt_id.is_empty() {
            return false;
        }
        self.deferred_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(attempt_id)
    }

    /// True if `attempt_id` is actively executing in this live resident process
    /// (excluding entries already transitioned to `"deferred"`).
    pub fn has_live_attempt(&self, attempt_id: &str) -> bool {
        if attempt_id.is_empty() {
            return false;
        }
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|entry| entry.attempt_id == attempt_id && entry.status != "deferred")
    }

    /// Record the planned-restart drain so the settlement of the restart is
    /// visible to the next reader of this host (and to tests).
    pub fn record_drain_report(&self, report: Value) {
        *self.last_drain.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
    }

    /// The last planned-restart drain record, if any.
    pub fn last_drain_report(&self) -> Option<Value> {
        self.last_drain
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Record the stop this process is serving, with the restart identity its
    /// supervisor published for it (`engine::stop_attribution`).
    ///
    /// An attempt that settles while this stop is in progress reads it back
    /// through [`Self::stop_attribution_for`], so its own durable record names
    /// the cause and the restart instead of reading as an arbitrary cancellation.
    pub fn record_stop_attribution(
        &self,
        attribution: &super::super::stop_attribution::StopAttribution,
    ) {
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = Some(attribution.clone());
        self.stop_cv.notify_all();
    }

    /// The stop this process is serving, if it stamped `reason`.
    pub fn current_stop_attribution(
        &self,
        reason: &str,
    ) -> Option<super::super::stop_attribution::StopAttribution> {
        self.stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|stop| stop.cause == reason)
    }

    /// What cancelled `task_id`, when this process's stop did.
    ///
    /// The attempt's own stamp wins (it was set the moment the stop's cancel
    /// reached this exact attempt, so `forced` is that attempt's fact); an entry
    /// already unregistered falls back to the stop in progress, and only when the
    /// attempt's `reason` is that same stop's cause — a token cancelled by
    /// someone else keeps its own reason and never borrows the stop's identity.
    pub fn stop_attribution_for(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Option<super::super::stop_attribution::StopAttribution> {
        let stamped = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .and_then(|entry| entry.stop.clone())
            .filter(|stop| stop.cause == reason);
        stamped.or_else(|| self.current_stop_attribution(reason))
    }

    /// Cancel every registered attempt with the cause of `attribution`, stamping
    /// each one so its own settlement names the stop that settled it.
    ///
    /// Returns how many tokens this cancel newly fired (an attempt another stop
    /// already cancelled keeps its first reason, exactly like [`Self::cancel_all`]).
    pub fn cancel_all_for_stop(
        &self,
        attribution: &super::super::stop_attribution::StopAttribution,
    ) -> usize {
        self.record_stop_attribution(attribution);
        let tokens: Vec<CancelToken> = {
            let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let mut tokens = Vec::with_capacity(guard.len());
            for entry in guard.values_mut() {
                if entry.cancel.is_cancelled() {
                    continue;
                }
                entry.stop = Some(attribution.clone());
                tokens.push(entry.cancel.clone());
            }
            tokens
        };
        let mut newly_cancelled = 0usize;
        for token in tokens {
            if token.cancel(attribution.cause) {
                newly_cancelled += 1;
            }
        }
        newly_cancelled
    }

    /// Cancel only registered attempts that have NOT reported a resumable
    /// boundary, stamping each newly cancelled attempt with `attribution`.
    /// Attempts already marked `at_resumable_boundary` are never cancelled.
    ///
    /// Returns the sorted list of attempt IDs that were unmarked at the moment
    /// of escalation (the exact set force-settled by this stop).
    pub fn cancel_unmarked_for_stop(
        &self,
        attribution: &super::super::stop_attribution::StopAttribution,
    ) -> Vec<String> {
        self.cancel_unmarked_for_stop_excluding(attribution, None)
    }

    /// [`Self::cancel_unmarked_for_stop`], sparing the attempt identified by
    /// `preserved_task_id`: the restart requester's own attempt is still waiting
    /// on the restart answer and must not be settled by the stop it asked for.
    pub fn cancel_unmarked_for_stop_excluding(
        &self,
        attribution: &super::super::stop_attribution::StopAttribution,
        preserved_task_id: Option<&str>,
    ) -> Vec<String> {
        let (mut unmarked_attempts, tokens): (Vec<String>, Vec<CancelToken>) = {
            let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let mut unmarked = Vec::new();
            let mut tokens = Vec::new();
            for entry in guard.values_mut() {
                if preserved_task_id.is_some_and(|task| entry.task_id == task) {
                    continue;
                }
                if entry.at_resumable_boundary {
                    continue;
                }
                unmarked.push(entry.attempt_id.clone());
                if entry.cancel.is_cancelled() {
                    continue;
                }
                entry.stop = Some(attribution.clone());
                tokens.push(entry.cancel.clone());
            }
            (unmarked, tokens)
        };
        if !unmarked_attempts.is_empty() {
            self.record_stop_attribution(attribution);
        }
        for token in tokens {
            let _ = token.cancel(attribution.cause);
        }
        unmarked_attempts.sort();
        unmarked_attempts
    }

    pub fn unregister(&self, task_id: &str) -> bool {
        let removed = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        self.turns_cv.notify_all();
        let Some(entry) = removed else {
            return false;
        };
        let finished_at_ms = now_unix_ms();
        let settled = SettledTaskEntry::new(
            entry.owner_user_id,
            entry.started_at_ms,
            finished_at_ms,
            entry.task_id.clone(),
            Self::project_settled_task_view(&entry, finished_at_ms),
        );
        self.settled_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(entry.task_id, settled, finished_at_ms);
        true
    }

    pub fn set_status(&self, task_id: &str, status: &str) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.status = status.to_owned();
        }
    }

    pub fn set_pid(&self, task_id: &str, pid: Option<u32>) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.pid = pid;
        }
    }

    pub fn set_work_unit(&self, task_id: &str, work_unit: Option<Value>) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.work_unit = work_unit;
        }
    }

    pub fn bind_command_round(
        self: &Arc<Self>,
        task_id: &str,
        tool_call_id: &str,
        round: u32,
    ) -> Option<CommandRoundGuard> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active.get_mut(task_id)?;
        turn.command_rounds.insert(tool_call_id.to_owned(), round);
        Some(CommandRoundGuard {
            registry: Arc::clone(self),
            task_id: task_id.to_owned(),
            tool_call_id: tool_call_id.to_owned(),
            round,
        })
    }

    pub(in crate::engine) fn open_client_tool(
        self: &Arc<Self>,
        owner: u64,
        task: &str,
        call: String,
    ) -> Option<ClientToolWaiter> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active
            .get_mut(task)
            .filter(|turn| turn.owner_user_id == owner)?;
        if turn.cancel.is_cancelled() {
            return None;
        }
        let Entry::Vacant(entry) = turn.client_tool_calls.entry(call.clone()) else {
            return None;
        };
        let slot = Arc::new(PendingClientTool::default());
        entry.insert(Arc::clone(&slot));
        Some(ClientToolWaiter {
            registry: Arc::clone(self),
            task: task.to_owned(),
            call,
            slot,
            cancel: turn.cancel.clone(),
        })
    }

    pub fn client_tool_callback_params(task: &str, body: &Value) -> Option<Map<String, Value>> {
        let mut params = body.as_object()?.clone();
        params.entry("is_error").or_insert(Value::Bool(false));
        client_tool_handoff::valid_callback(task, &params).then_some(params)
    }

    /// Resolve only the first valid receipt for the exact live owner/task/call.
    pub fn resolve_client_tool(&self, owner: u64, task: &str, params: &Map<String, Value>) -> bool {
        if !client_tool_handoff::valid_callback(task, params) {
            return false;
        }
        let (Some(call_id), Some(content), Some(is_error)) = (
            params.get("call_id").and_then(Value::as_str),
            params.get("content").and_then(Value::as_str),
            params.get("is_error").and_then(Value::as_bool),
        ) else {
            return false;
        };
        let active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = active.get(task).filter(|turn| turn.owner_user_id == owner) else {
            return false;
        };
        let Some(pending) = turn.client_tool_calls.get(call_id) else {
            return false;
        };
        pending.deliver(
            &turn.cancel,
            ClientToolReply {
                content: content.to_owned(),
                is_error,
            },
        )
    }

    pub fn respond_to_command_stdin(&self, owner: u64, id: &str, line: Option<&str>) -> bool {
        use super::super::tools::command_stdin::StdinInput;
        let reply = line.map_or(StdinInput::Eof, |line| StdinInput::Line(line.to_owned()));
        self.command_stdin.respond(owner, id, reply)
    }

    pub(crate) fn command_events(
        &self,
        owner: u64,
        task: &str,
        call: &str,
    ) -> Option<(String, super::super::ports::ToolEventPublisher)> {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .filter(|turn| turn.owner_user_id == owner && !turn.conversation_id.is_empty())?
            .command_events
            .get(&(call.to_owned(), std::thread::current().id()))
            .cloned()
    }

    pub(crate) fn attach_command_events(
        self: &Arc<Self>,
        task: &str,
        call: &str,
        operation_id: &str,
        publisher: super::super::ports::ToolEventPublisher,
    ) -> Option<CommandEventsGuard> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get_mut(task)?;
        let occurrence = (call.to_owned(), std::thread::current().id());
        let std::collections::hash_map::Entry::Vacant(slot) =
            turn.command_events.entry(occurrence.clone())
        else {
            return None;
        };
        slot.insert((operation_id.to_owned(), publisher));
        Some(CommandEventsGuard {
            registry: Arc::clone(self),
            task: task.to_owned(),
            occurrence,
        })
    }

    pub fn register_foreground_command(
        &self,
        task_id: &str,
        tool_call_id: &str,
        pid: u32,
        interrupt: CancelToken,
        handoff: BackgroundHandoffFn,
    ) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.pid = Some(pid);
            entry.foreground_commands.push(ForegroundCommandSlot {
                tool_call_id: tool_call_id.to_owned(),
                round: entry.command_rounds.get(tool_call_id).copied(),
                pid,
                handoff,
                interrupt,
            });
        }
    }

    pub fn clear_foreground_command(&self, task_id: &str, pid: u32) {
        if let Some(entry) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(task_id)
        {
            entry.foreground_commands.retain(|slot| slot.pid != pid);
            entry.pid = entry.foreground_commands.last().map(|slot| slot.pid);
        }
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn bind_handoff_delivery(
        &self,
        owner: u64,
        task: &str,
        conversation: &str,
        delivery: super::super::tools::command_background::Delivery,
        stop_scope: Option<BackgroundCommandScope>,
    ) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = turns.get_mut(task).filter(|turn| {
            turn.owner_user_id == owner
                && turn.conversation_id == conversation
                && !turn.cancel.is_cancelled()
        }) {
            turn.handoff_stop_scope = stop_scope;
            turn.handoff_delivery = Some(delivery);
        }
    }
    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn active_handoff_delivery(
        &self,
        owner: u64,
        task: &str,
    ) -> Option<super::super::tools::command_background::Delivery> {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .filter(|turn| turn.owner_user_id == owner && !turn.cancel.is_cancelled())?
            .handoff_delivery
            .clone()
    }

    /// Transfer a still-live command occurrence before the handoff deadline.
    /// Removal and the interrupt check share the live Turn lock.
    pub(in crate::engine) fn claim_background_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
        pid: u32,
        deadline: Option<Instant>,
    ) -> Option<(Instant, String, Option<BackgroundCommandScope>)> {
        let mut active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = active
            .get_mut(task_id)
            .filter(|turn| turn.owner_user_id == owner_user_id)?;
        let index = turn
            .foreground_commands
            .iter()
            .position(|slot| slot.pid == pid)?;
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline)
            || turn.cancel.is_cancelled()
            || turn.foreground_commands[index].interrupt.is_cancelled()
        {
            return None;
        }
        turn.foreground_commands.remove(index);
        turn.pid = turn.foreground_commands.last().map(|slot| slot.pid);
        Some((now, turn.conversation_id.clone(), turn.handoff_stop_scope))
    }

    pub fn register_background_command(&self, handle: Arc<BackgroundCommandHandle>) {
        let mut bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        bg.retain(|_, existing| !existing.reaped.load(Ordering::SeqCst));
        bg.insert(handle.command_id.clone(), handle);
    }

    /// Publish the recovery watcher's observation without acquiring a Child
    /// or the ability to signal its process group.
    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn observe_recovered_background_command(
        &self,
        owner: u64,
        conversation: &str,
        command_id: &str,
        command: &str,
        pid: u32,
        started_at_ms: u64,
        supervisor_identity: &Value,
        source_scope: BackgroundCommandScope,
    ) -> Option<RecoveredBackgroundObservation> {
        let mut commands = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        commands.retain(|_, existing| !existing.reaped.load(Ordering::SeqCst));
        let Entry::Vacant(entry) = commands.entry(command_id.to_owned()) else {
            return None;
        };
        let handle = Arc::new(BackgroundCommandHandle {
            owner_user_id: owner,
            task_id: String::new(),
            conversation_id: conversation.to_owned(),
            command_id: command_id.to_owned(),
            command: command.to_owned(),
            pid,
            started_at_ms,
            started_at: background_start_instant(started_at_ms),
            running: Arc::new(AtomicBool::new(true)),
            reaped: Arc::new(AtomicBool::new(false)),
            suppress_wake: Arc::new(AtomicBool::new(false)),
            exit_code: Arc::new(Mutex::new(None)),
            reaper: Mutex::new(None),
            supervisor_identity: Some(supervisor_identity.clone()),
            handoff_stop: None,
            source_scope: Some(source_scope),
        });
        entry.insert(Arc::clone(&handle));
        Some(RecoveredBackgroundObservation(
            handle,
            Arc::clone(&self.background_poll_events),
        ))
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn owned_background_stop(
        &self,
        owner: u64,
        conversation: &str,
        command_id: &str,
        scope: BackgroundCommandScope,
    ) -> Option<BackgroundStopTarget> {
        let commands = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handle = commands.get(command_id).filter(|handle| {
            handle.owner_user_id == owner
                && handle.conversation_id == conversation
                && handle.is_running()
        })?;
        if let Some(handoff) = &handle.handoff_stop {
            return (handoff.scope == Some(scope))
                .then(|| BackgroundStopTarget::Handoff(handoff.clone()));
        }
        handle
            .supervisor_identity
            .clone()
            .map(BackgroundStopTarget::Recorded)
    }

    pub(in crate::engine) fn register_direct_background_command(
        &self,
        owner: u64,
        task: &str,
        conversation: &str,
        launch_tracker: impl FnOnce() -> Option<Arc<BackgroundCommandHandle>>,
    ) -> bool {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if !turns.get(task).is_some_and(|turn| {
            turn.owner_user_id == owner
                && turn.conversation_id == conversation
                && !turn.cancel.is_cancelled()
        }) {
            return false;
        }
        let Some(handle) = launch_tracker() else {
            return false;
        };
        self.register_background_command(handle);
        true
    }

    pub(in crate::engine) fn owns_active_conversation(
        &self,
        owner: u64,
        task: &str,
        conversation: &str,
    ) -> bool {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .is_some_and(|turn| {
                turn.owner_user_id == owner
                    && turn.conversation_id == conversation
                    && !turn.cancel.is_cancelled()
            })
    }

    /// Whether a Turn still owns a foreground or background command. A
    /// background command outlives its Turn's tool host, so its managed
    /// scratch may only be removed after this returns false.
    pub fn task_has_live_commands(&self, task_id: &str) -> bool {
        {
            let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            if turns
                .get(task_id)
                .is_some_and(|turn| !turn.foreground_commands.is_empty())
            {
                return true;
            }
        }
        let bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        bg.values()
            .any(|handle| handle.task_id == task_id && handle.is_running())
    }

    /// List running background commands strictly belonging to `owner_user_id`.
    pub fn list_background_commands_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let bg = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = bg
            .values()
            .filter(|cmd| cmd.owner_user_id == owner_user_id && cmd.is_running())
            .map(|cmd| cmd.to_activity_json())
            .collect();
        rows.sort_by(|a, b| a["command_id"].as_str().cmp(&b["command_id"].as_str()));
        rows
    }

    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn background_commands_in_conversation(
        &self,
        owner: u64,
        conversation: &str,
        scope: BackgroundCommandScope,
    ) -> BTreeMap<String, Value> {
        let commands = self
            .background_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        commands
            .values()
            .filter_map(|handle| {
                if handle.owner_user_id != owner
                    || handle.conversation_id != conversation
                    || handle.source_scope != Some(scope)
                    || handle.reaped.load(Ordering::SeqCst)
                {
                    return None;
                }
                let mut info = handle.to_activity_json();
                if info["status"] == "exited" {
                    info["status"] = json!("publishing");
                }
                Some((handle.command_id.clone(), info))
            })
            .collect()
    }

    /// Reap all tracked background commands during host shutdown.
    pub fn shutdown_background_commands(&self) {
        self.shutdown_background_commands_preserving(None);
    }

    /// Reap all tracked background commands during host shutdown, sparing
    /// `preserved_command_id`: that command's process session is the restart
    /// requester (e.g. `ship`) and must survive the old engine so it can finish
    /// the deploy's smoke/probe/receipt closure after the restart answers.
    pub fn shutdown_background_commands_preserving(&self, preserved_command_id: Option<&str>) {
        let handles: Vec<Arc<BackgroundCommandHandle>> = {
            let mut bg = self
                .background_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(preserved) = preserved_command_id {
                let handles = bg
                    .iter()
                    .filter(|(id, _)| id.as_str() != preserved)
                    .map(|(_, handle)| Arc::clone(handle))
                    .collect();
                bg.retain(|id, _| id == preserved);
                handles
            } else {
                bg.drain().map(|(_, h)| h).collect()
            }
        };
        for handle in handles {
            handle.terminate_and_join();
        }
    }

    /// Terminate and reap every tracked background command belonging strictly to
    /// `(owner_user_id, conversation_id)` when that conversation is explicitly stopped.
    pub fn terminate_conversation_background_commands(
        &self,
        owner_user_id: u64,
        conversation_id: &str,
    ) -> usize {
        if owner_user_id == 0 || conversation_id.is_empty() {
            return 0;
        }
        let handles: Vec<Arc<BackgroundCommandHandle>> = {
            let mut bg = self
                .background_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let matched_ids: Vec<String> = bg
                .iter()
                .filter(|(_, handle)| {
                    handle.owner_user_id == owner_user_id
                        && handle.conversation_id == conversation_id
                })
                .map(|(id, _)| id.clone())
                .collect();
            matched_ids
                .into_iter()
                .filter_map(|id| bg.remove(&id))
                .collect()
        };
        if handles.is_empty() {
            return 0;
        }
        std::thread::scope(|scope| {
            let workers: Vec<_> = handles
                .iter()
                .map(|handle| scope.spawn(move || handle.terminate_for_conversation_stop()))
                .collect();
            workers
                .into_iter()
                .filter_map(|worker| worker.join().ok().filter(|&stopped| stopped))
                .count()
        })
    }

    /// Resolve a restart requester process to the command session and owning
    /// attempt/background command this registry tracks.
    ///
    /// Returns `None` when `pid` is not inside any tracked command session —
    /// an operator shell or unrelated process, which must not exempt any work.
    pub fn restart_requester(&self, pid: u32) -> Option<RestartRequester> {
        #[cfg(target_os = "linux")]
        {
            let session_id = process_session_id(pid)?;
            let (background_command_id, background_task_id) = {
                let commands = self
                    .background_commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                commands
                    .values()
                    .find_map(|handle| {
                        (handle.is_running() && handle.pid == session_id).then(|| {
                            (
                                Some(handle.command_id.clone()),
                                (!handle.task_id.is_empty()).then(|| handle.task_id.clone()),
                            )
                        })
                    })
                    .unwrap_or((None, None))
            };
            let (task_id, attempt_id) = {
                let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
                let foreground = turns.values().find(|entry| {
                    entry.pid == Some(session_id)
                        || entry
                            .foreground_commands
                            .iter()
                            .any(|slot| slot.pid == session_id)
                });
                if let Some(entry) = foreground {
                    (Some(entry.task_id.clone()), Some(entry.attempt_id.clone()))
                } else if let Some(task) = background_task_id.as_deref() {
                    match turns.get(task) {
                        Some(entry) => {
                            (Some(entry.task_id.clone()), Some(entry.attempt_id.clone()))
                        }
                        None => (Some(task.to_owned()), None),
                    }
                } else {
                    (None, None)
                }
            };
            if task_id.is_none() && background_command_id.is_none() {
                return None;
            }
            let active_attempt = attempt_id.is_some();
            Some(RestartRequester {
                pid,
                session_id,
                task_id,
                attempt_id,
                background_command_id,
                active_attempt,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }

    /// Live attempt count for the restart gate, excluding the requester's own
    /// active attempt (it is waiting on the answer this gate holds).
    pub fn active_count_excluding(&self, requester: Option<&RestartRequester>) -> usize {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let excluded = requester
            .filter(|requester| requester.active_attempt)
            .and_then(|requester| requester.task_id.as_deref())
            .is_some_and(|task| turns.contains_key(task));
        turns.len().saturating_sub(usize::from(excluded))
    }

    /// Owner-scoped `background` handoff: transfers an active foreground
    /// command to background tracking ONLY when the running command worker
    /// confirms transfer within `deadline_unix_ms`.
    pub fn background_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
        deadline_unix_ms: u64,
    ) -> Option<Value> {
        let remaining_ms = deadline_unix_ms
            .saturating_sub(now_unix_ms())
            .min(ACKNOWLEDGEMENT_MS);
        let deadline = Instant::now() + Duration::from_millis(remaining_ms);
        self.background_before(owner_user_id, task_id, round, tool_call_id, deadline)
    }

    pub fn background_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
    ) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_millis(ACKNOWLEDGEMENT_MS);
        self.background_before(owner_user_id, task_id, round, tool_call_id, deadline)
    }

    fn background_before(
        &self,
        owner_user_id: u64,
        task_id: &str,
        round: u32,
        tool_call_id: &str,
        deadline: Instant,
    ) -> Option<Value> {
        let handoff: Result<BackgroundHandoffFn, &'static str> = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .get(task_id)
                .filter(|e| e.owner_user_id == owner_user_id)?;
            if entry.status != "running" || entry.cancel.is_cancelled() {
                Err("task_not_running")
            } else {
                match entry.foreground_commands.iter().rev().find(|slot| {
                    slot.tool_call_id == tool_call_id && slot.round == Some(round) && slot.pid > 0
                }) {
                    Some(slot) => Ok(Arc::clone(&slot.handoff)),
                    _ => Err("no_active_command"),
                }
            }
        };
        match handoff {
            Err(reason) => Some(json!({
                "backgrounded": false,
                "reason": reason,
            })),
            Ok(cb) => {
                let confirmation = (Instant::now() < deadline).then(|| cb(deadline)).flatten();
                match confirmation {
                    Some(bg_id) => Some(json!({
                        "backgrounded": true,
                        "commandId": bg_id,
                    })),
                    None => Some(json!({
                        "backgrounded": false,
                        "reason": "handoff_timeout",
                    })),
                }
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The live set as a stop observes it: every registered attempt, whether its
    /// committed work is already at a resumable boundary, and which attempt it is.
    ///
    /// This is the only state a drain may end on (`engine::restart_drain`): the
    /// set emptying, or every remaining attempt saying it can be resumed.
    pub fn live_attempts(&self) -> Vec<LiveAttempt> {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| LiveAttempt {
                task_id: entry.task_id.clone(),
                attempt_id: entry.attempt_id.clone(),
                status: entry.status.clone(),
                at_resumable_boundary: entry.at_resumable_boundary,
            })
            .collect()
    }

    /// The attempt reports that its committed work sits at a resumable boundary
    /// (a checkpoint a successor can resume from). Returns whether the report
    /// reached a live attempt; a late report for an attempt that already settled
    /// is `false`, never an error, because the settlement is the better news.
    pub fn mark_resumable_boundary(&self, task_id: &str, attempt_id: &str) -> bool {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = turns
            .get_mut(task_id)
            .filter(|entry| entry.attempt_id == attempt_id)
        else {
            return false;
        };
        // Publish both facts under the waiter's lock. A wake or unregister
        // between them could make a yielding turn look ready for handoff.
        entry.at_resumable_boundary = true;
        if self.is_quiescing() {
            self.quiesce_resumable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(attempt_id.to_owned());
        }
        drop(turns);
        self.turns_cv.notify_all();
        true
    }

    /// Sorted list of attempt IDs that reported a resumable boundary while this
    /// registry was quiescing.
    pub fn quiesce_resumable_attempts(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .quiesce_resumable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Block until the live set is drained: empty, or every remaining attempt at a
    /// resumable boundary. Returns what is left, which is what the stop's record
    /// must name.
    ///
    /// No wall clock: the wait ends on the observable state itself, so an attempt
    /// that runs for minutes is drained instead of killed at a budget's expiry.
    pub fn wait_until_drained(&self) -> Vec<LiveAttempt> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let live = Self::project_live_attempts(&turns);
            if live.is_empty() || live.iter().all(|attempt| attempt.at_resumable_boundary) {
                return live;
            }
            turns = self.turns_cv.wait(turns).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block until the live set is drained (empty, or every remaining attempt
    /// at a resumable boundary) or `timeout` elapses, returning the remaining
    /// live attempts.
    pub fn wait_until_drained_for(&self, timeout: Duration) -> Vec<LiveAttempt> {
        self.wait_until_drained_for_excluding(timeout, None)
    }

    /// [`Self::wait_until_drained_for`], ignoring the requester's own attempt:
    /// it is waiting for this restart and cannot reach a checkpoint until the
    /// restart answers, so waiting for it is the self-deadlock the gate fixes.
    pub fn wait_until_drained_for_excluding(
        &self,
        timeout: Duration,
        preserved_task_id: Option<&str>,
    ) -> Vec<LiveAttempt> {
        self.wait_for_turns(timeout, |turns| {
            turns.values().all(|entry| {
                entry.at_resumable_boundary
                    || preserved_task_id.is_some_and(|task| entry.task_id == task)
            })
        })
    }

    /// A checkpoint reported during quiesce precedes terminal settlement and
    /// guard drop. Only attempts already resumable before quiesce may remain
    /// registered without waiting for them to unwind.
    /// [`Self::wait_until_unwound_for`], sparing the requester's own attempt.
    pub(in crate::engine) fn wait_until_unwound_for_excluding(
        &self,
        timeout: Duration,
        preserved_task_id: Option<&str>,
    ) -> Vec<LiveAttempt> {
        self.wait_for_turns(timeout, |turns| {
            let yielding = self
                .quiesce_resumable
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            turns.values().all(|entry| {
                (entry.at_resumable_boundary && !yielding.contains(&entry.attempt_id))
                    || preserved_task_id.is_some_and(|task| entry.task_id == task)
            })
        })
    }

    fn wait_for_turns(
        &self,
        timeout: Duration,
        done: impl Fn(&HashMap<String, ActiveTurnEntry>) -> bool,
    ) -> Vec<LiveAttempt> {
        let deadline = Instant::now().checked_add(timeout);
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        while !done(&turns) {
            let Some(deadline) = deadline else {
                turns = self.turns_cv.wait(turns).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_turns, _) = self
                .turns_cv
                .wait_timeout(turns, remaining)
                .unwrap_or_else(|e| e.into_inner());
            turns = next_turns;
        }
        Self::project_live_attempts(&turns)
    }

    /// Wait until every attempt has unregistered: the state a stop reaches after
    /// it settled the attempts it could not drain ([`wait_until_drained`] ends on a
    /// weaker condition, because a resumable attempt may stay registered while the
    /// process exits).
    ///
    /// This is the unwinding wait, not a budget: the cancelled loops drop their
    /// registration guards at their next yield point, and the supervisor's own
    /// escalation (the manager's grace, then SIGKILL —
    /// `packages/tofu-manager/src/child.rs`) owns the pathological case where a
    /// loop never yields at all.
    pub fn wait_until_empty(&self) -> usize {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        while !turns.is_empty() {
            turns = self.turns_cv.wait(turns).unwrap_or_else(|e| e.into_inner());
        }
        0
    }

    fn project_live_attempts(turns: &HashMap<String, ActiveTurnEntry>) -> Vec<LiveAttempt> {
        turns
            .values()
            .map(|entry| LiveAttempt {
                task_id: entry.task_id.clone(),
                attempt_id: entry.attempt_id.clone(),
                status: entry.status.clone(),
                at_resumable_boundary: entry.at_resumable_boundary,
            })
            .collect()
    }

    pub(in crate::engine) fn begin_compaction_retry(
        &self,
        identity: &StorageIdentity,
        worker: &WorkerClaim,
        tenant: &str,
        catalog_revision: u64,
    ) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = turns
            .get_mut(&identity.task_id)
            .filter(|turn| turn.attempt_id == identity.attempt_id && !turn.cancel.is_cancelled())
        {
            entry.compaction_retry = Some(CompactionRetry {
                generation: Arc::new(()),
                worker: worker.clone(),
                tenant: tenant.to_owned(),
                catalog_revision,
                request_id: None,
            });
        }
    }

    pub(in crate::engine) fn end_compaction_retry(
        &self,
        task: &str,
        attempt: &str,
    ) -> Option<String> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = turns
            .get_mut(task)
            .filter(|turn| turn.attempt_id == attempt)?;
        entry.compaction_retry.take()?.request_id
    }

    pub(super) fn attach_scheduled_compaction(
        &self,
        owner: u64,
        tenant: &str,
        conversation: &str,
        request_id: &str,
        verify: impl FnOnce(&StorageIdentity, &WorkerClaim, u64) -> bool,
    ) -> Option<String> {
        let (identity, snapshot) = {
            let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let mut candidates = turns.values().filter_map(|entry| {
                let retry = entry.compaction_retry.as_ref()?;
                (entry.owner_user_id == owner
                    && entry.conversation_id == conversation
                    && retry.tenant == tenant
                    && !entry.cancel.is_cancelled())
                .then_some((entry, retry))
            });
            let (entry, retry) = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            (
                StorageIdentity {
                    owner_user_id: owner,
                    conversation_id: conversation.to_owned(),
                    task_id: entry.task_id.clone(),
                    turn_id: entry.turn_id.clone(),
                    attempt_id: entry.attempt_id.clone(),
                },
                retry.clone(),
            )
        };
        if !verify(&identity, &snapshot.worker, snapshot.catalog_revision) {
            return None;
        }
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = turns.get_mut(&identity.task_id).filter(|entry| {
            entry.attempt_id == identity.attempt_id && !entry.cancel.is_cancelled()
        })?;
        let retry = entry
            .compaction_retry
            .as_mut()
            .filter(|retry| Arc::ptr_eq(&retry.generation, &snapshot.generation))?;
        if retry
            .request_id
            .as_deref()
            .is_some_and(|id| id != request_id)
        {
            return None;
        }
        retry.request_id = Some(request_id.to_owned());
        Some(identity.attempt_id)
    }

    /// List live Turns belonging strictly to `owner_user_id`.
    pub fn list_owned(&self, owner_user_id: u64) -> Vec<Value> {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = guard
            .values()
            .filter(|entry| entry.owner_user_id == owner_user_id)
            .map(Self::project_task_view)
            .collect();
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        rows
    }

    /// Snapshot live (and optionally settled) tasks belonging strictly to
    /// `owner_user_id` for `list_active_tasks` (`GET /api/v4/tasks`).
    pub fn list_tasks_owned(&self, owner_user_id: u64, include_settled: bool) -> Vec<Value> {
        let mut active_ids = std::collections::HashSet::new();
        let mut rows: Vec<(bool, u64, String, Value)> = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|entry| entry.owner_user_id == owner_user_id)
                .map(|entry| {
                    active_ids.insert(entry.task_id.clone());
                    let mut view = Self::project_task_view(entry);
                    if let Some(obj) = view.as_object_mut() {
                        obj.insert("active".into(), json!(true));
                        obj.insert("settled".into(), json!(false));
                        obj.insert(
                            "workUnit".into(),
                            entry.work_unit.clone().unwrap_or(Value::Null),
                        );
                    }
                    (true, entry.started_at_ms, entry.task_id.clone(), view)
                })
                .collect()
        };
        if include_settled {
            let mut settled = self.settled_turns.lock().unwrap_or_else(|e| e.into_inner());
            settled.evict_expired(now_unix_ms());
            for entry in settled.values() {
                if entry.owner_user_id == owner_user_id && !active_ids.contains(&entry.task_id) {
                    rows.push((
                        false,
                        entry.started_at_ms,
                        entry.task_id.clone(),
                        entry.snapshot.clone(),
                    ));
                }
            }
        }
        rows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        rows.into_iter().map(|(_, _, _, view)| view).collect()
    }

    /// Owner-scoped removal of one settled task (`DELETE /api/v4/tasks/{id}`).
    /// Active tasks owned by the caller report `{"removed": false, "reason": "task_still_active"}`;
    /// foreign or unknown task IDs return `None` without leaking existence.
    pub fn remove_settled_task_owned(&self, owner_user_id: u64, task_id: &str) -> Option<Value> {
        {
            let active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = active.get(task_id) {
                if entry.owner_user_id == owner_user_id {
                    return Some(json!({
                        "removed": false,
                        "reason": "task_still_active",
                        "taskId": task_id,
                    }));
                }
                return None;
            }
        }
        let mut settled = self.settled_turns.lock().unwrap_or_else(|e| e.into_inner());
        settled.evict_expired(now_unix_ms());
        let owned = settled
            .get(task_id)
            .is_some_and(|entry| entry.owner_user_id == owner_user_id);
        if !owned {
            return None;
        }
        settled.remove(task_id);
        Some(json!({
            "removed": true,
            "taskId": task_id,
        }))
    }

    fn project_task_view(entry: &ActiveTurnEntry) -> Value {
        json!({
            "id": entry.task_id,
            "conversationId": entry.conversation_id,
            "turnId": entry.turn_id,
            "attemptId": entry.attempt_id,
            "status": entry.status,
            "aborted": entry.cancel.is_cancelled(),
            "abortReason": entry.cancel.reason(),
            "pendingSteers": entry.steers.len(),
            "startedAtMs": entry.started_at_ms,
        })
    }

    fn project_settled_task_view(entry: &ActiveTurnEntry, finished_at_ms: u64) -> Value {
        let mut view = Self::project_task_view(entry);
        if let Some(obj) = view.as_object_mut() {
            obj.insert("active".into(), json!(false));
            obj.insert("settled".into(), json!(true));
            obj.insert("finishedAtMs".into(), json!(finished_at_ms));
            obj.insert(
                "workUnit".into(),
                entry.work_unit.clone().unwrap_or(Value::Null),
            );
        }
        view
    }

    /// Owner-scoped `task_view` (`{"task": ..., "workUnit": ...}` or `None`).
    pub fn task_view_owned(&self, owner_user_id: u64, task_id: &str) -> Option<Value> {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)?;
        Some(json!({
            "task": Self::project_task_view(entry),
            "workUnit": entry.work_unit.clone().unwrap_or(Value::Null),
        }))
    }

    /// Runtime-derived actor for a control frame addressing `task_id`: the
    /// registered Turn's conversation and turn ids plus the control-frame tool.
    pub fn cancel_actor_for_task(
        &self,
        owner_user_id: u64,
        task_id: &str,
        tool: &str,
    ) -> crate::engine::cancel_cause::CancelActor {
        let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        match guard
            .get(task_id)
            .filter(|entry| entry.owner_user_id == owner_user_id)
        {
            Some(entry) => crate::engine::cancel_cause::CancelActor::new(
                entry.conversation_id.clone(),
                entry.turn_id.clone(),
                tool,
            ),
            None => crate::engine::cancel_cause::CancelActor::new("", "", tool),
        }
    }

    /// Owner-scoped `task_abort`: triggers `CancelToken::cancel` and returns
    /// `{"aborting": true, "status": <observed status>}` (or `None` if absent/foreign).
    pub fn abort_owned(&self, owner_user_id: u64, task_id: &str, reason: &str) -> Option<Value> {
        let (cancel, status) = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .get(task_id)
                .filter(|e| e.owner_user_id == owner_user_id)?;
            (entry.cancel.clone(), entry.status.clone())
        };
        cancel.cancel(reason);
        Some(json!({
            "aborting": true,
            "status": status,
        }))
    }

    /// Owner-scoped `interrupt`: triggers `CancelToken::cancel` and reports
    /// `{"interrupted": true, "pid": pid}` only when a positive PID exists, or
    /// `{"interrupted": false, "reason": ...}` without `pid` otherwise.
    pub fn interrupt_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        reason: &str,
    ) -> Option<Value> {
        let active = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = active
            .get(task_id)
            .filter(|entry| entry.owner_user_id == owner_user_id)?;
        if entry.cancel.is_cancelled() || entry.status != "running" {
            return Some(json!({"interrupted": false, "reason": "task_not_running"}));
        }
        let Some(slot) = entry.foreground_commands.last().filter(|slot| slot.pid > 0) else {
            return Some(json!({"interrupted": false, "reason": "no_active_command"}));
        };
        // A command occurrence owns this token. The Turn token is untouched.
        slot.interrupt.cancel(reason);
        Some(json!({"interrupted": true, "pid": slot.pid}))
    }

    /// Owner-scoped steer enqueue into a live Turn's FIFO queue.
    pub fn enqueue_steer(
        &self,
        owner_user_id: u64,
        task_id: &str,
        steer: Value,
    ) -> Result<usize, &'static str> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_mut(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)
            .ok_or("active turn not found for authenticated owner")?;
        entry.steers.push_back(steer);
        let pending = entry.steers.len();
        drop(guard);
        #[cfg(target_os = "linux")]
        self.background_poll_events
            .steer_queued(owner_user_id, task_id);
        Ok(pending)
    }

    pub(in crate::engine) fn has_pending_steer(
        &self,
        owner: u64,
        task: &str,
        conversation: &str,
    ) -> bool {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .is_some_and(|entry| {
                entry.owner_user_id == owner
                    && entry.conversation_id == conversation
                    && !entry.steers.is_empty()
            })
    }

    /// Drain pending steers in FIFO order for consumption at the Turn's next boundary.
    pub fn drain_steers(&self, task_id: &str) -> Vec<Value> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(task_id) {
            Some(entry) => entry.steers.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Owner-scoped `guidance_answer`: delivers a validated response text to the
    /// active Turn and returns `{"resolved": true}` (or `None` if absent/foreign).
    pub fn resolve_guidance_owned(
        &self,
        owner_user_id: u64,
        task_id: &str,
        response: &str,
    ) -> Option<Value> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_mut(task_id)
            .filter(|e| e.owner_user_id == owner_user_id)?;
        entry.guidance_answers.push_back(response.to_owned());
        Some(json!({"resolved": true}))
    }

    /// Drain resolved guidance answers in FIFO order for `task_id`.
    pub fn drain_guidance_answers(&self, task_id: &str) -> Vec<String> {
        let mut guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get_mut(task_id) {
            Some(entry) => entry.guidance_answers.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Cancel a single active Turn by `task_id` (used for storage-propagated
    /// durable cancellation signals). Drops the registry lock before invoking
    /// `CancelToken::cancel` hooks.
    pub fn cancel_task(&self, task_id: &str, reason: &str) -> bool {
        let token = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(task_id).map(|entry| entry.cancel.clone())
        };
        token.is_some_and(|cancel| cancel.cancel(reason))
    }

    /// Cancel every currently registered active Turn with `reason` (used on
    /// graceful `SIGTERM`/`SIGINT` drain). Drops the registry lock before
    /// invoking `CancelToken::cancel` hooks.
    pub fn cancel_all(&self, reason: &str) -> usize {
        let tokens: Vec<CancelToken> = {
            let guard = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|entry| entry.cancel.clone()).collect()
        };
        let mut newly_cancelled = 0usize;
        for token in tokens {
            if token.cancel(reason) {
                newly_cancelled += 1;
            }
        }
        newly_cancelled
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::engine::stop_attribution::{RestartIdentity, RestartLookup, StopAttribution};
    use std::sync::Barrier;

    fn make_reg(
        owner: u64,
        task: &str,
        conv: &str,
        cancel: &CancelToken,
    ) -> ActiveTurnRegistration {
        ActiveTurnRegistration {
            owner_user_id: owner,
            task_id: task.into(),
            conversation_id: conv.into(),
            turn_id: format!("turn-{task}"),
            attempt_id: format!("att-{task}"),
            status: "running".into(),
            cancel: cancel.clone(),
            pid: None,
        }
    }

    #[test]
    fn admission_enforces_positive_owner_unique_task_quiesce_and_concurrent_exclusivity() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();

        assert_eq!(
            registry
                .register(make_reg(0, "t-zero", "c1", &cancel))
                .err(),
            Some("active turn registration requires positive owner_user_id and non-empty task_id")
        );
        assert_eq!(
            registry.register(make_reg(7, "", "c1", &cancel)).err(),
            Some("active turn registration requires positive owner_user_id and non-empty task_id")
        );

        // Concurrent admission race on the exact same `task_id`: strictly one wins.
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let reg = Arc::clone(&registry);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let c = CancelToken::new();
                b.wait();
                match reg.register(make_reg(7, "t-race", "c1", &c)) {
                    Ok(guard) => {
                        assert_eq!(guard.task_id(), "t-race");
                        Ok(guard)
                    }
                    Err(msg) => Err(msg),
                }
            }));
        }
        let mut winners = Vec::new();
        let mut losers = Vec::new();
        for h in handles {
            match h.join().unwrap() {
                Ok(guard) => winners.push(guard),
                Err(msg) => losers.push(msg),
            }
        }
        assert_eq!(
            winners.len(),
            1,
            "exactly one concurrent registrant must win"
        );
        assert_eq!(
            losers,
            vec!["task_id is already registered as an active turn"; 3]
        );
        assert_eq!(registry.active_count(), 1);
        drop(winners);
        assert_eq!(registry.active_count(), 0);

        // Settled task is evicted when the same `task_id` re-registers cleanly.
        assert_eq!(registry.list_tasks_owned(7, true).len(), 1);
        assert_eq!(
            registry.list_tasks_owned(7, true)[0]["settled"],
            json!(true)
        );
        let re_guard = registry
            .register(make_reg(7, "t-race", "c1", &CancelToken::new()))
            .unwrap();
        let tasks = registry.list_tasks_owned(7, true);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["active"], json!(true));
        assert_eq!(tasks[0]["settled"], json!(false));
        drop(re_guard);

        // Quiesce closes admission permanently and idempotently.
        assert!(!registry.is_quiescing());
        registry.begin_quiesce();
        registry.begin_quiesce();
        assert!(registry.is_quiescing());
        assert_eq!(
            registry
                .register(make_reg(7, "t-after-quiesce", "c1", &CancelToken::new()))
                .err(),
            Some(REFUSED_BY_PLANNED_RESTART)
        );
    }

    #[test]
    fn owner_scoped_listing_views_and_settled_eviction_never_leak_foreign_tasks() {
        let registry = ActiveTurnRegistry::new();
        let c7 = CancelToken::new();
        let c8 = CancelToken::new();
        let g7 = registry.register(make_reg(7, "t-7", "c-7", &c7)).unwrap();
        let g8 = registry.register(make_reg(8, "t-8", "c-8", &c8)).unwrap();
        registry.set_work_unit("t-7", Some(json!({"kind": "plan"})));

        assert_eq!(registry.list_owned(7).len(), 1);
        assert_eq!(registry.list_owned(7)[0]["id"], "t-7");
        assert_eq!(registry.list_owned(8).len(), 1);
        assert_eq!(registry.list_owned(8)[0]["id"], "t-8");
        assert!(registry.list_owned(99).is_empty());

        let view7 = registry
            .task_view_owned(7, "t-7")
            .expect("owner 7 sees t-7");
        assert_eq!(view7["task"]["id"], "t-7");
        assert_eq!(view7["workUnit"], json!({"kind": "plan"}));
        assert_eq!(registry.task_view_owned(8, "t-7"), None);
        assert_eq!(registry.task_view_owned(7, "t-8"), None);

        // Active task removal refuses for owner, hides existence for foreign owner.
        assert_eq!(
            registry.remove_settled_task_owned(7, "t-7"),
            Some(json!({"removed": false, "reason": "task_still_active", "taskId": "t-7"}))
        );
        assert_eq!(registry.remove_settled_task_owned(8, "t-7"), None);

        // Dropping guard transitions to settled; foreign owner still sees None.
        drop(g7);
        assert_eq!(registry.list_tasks_owned(7, false).len(), 0);
        let with_settled = registry.list_tasks_owned(7, true);
        assert_eq!(with_settled.len(), 1);
        assert_eq!(with_settled[0]["settled"], json!(true));
        assert_eq!(with_settled[0]["workUnit"], json!({"kind": "plan"}));
        assert_eq!(registry.remove_settled_task_owned(8, "t-7"), None);

        // Owner removes settled task once; second removal returns None.
        assert_eq!(
            registry.remove_settled_task_owned(7, "t-7"),
            Some(json!({"removed": true, "taskId": "t-7"}))
        );
        assert_eq!(registry.remove_settled_task_owned(7, "t-7"), None);
        assert!(registry.list_tasks_owned(7, true).is_empty());

        // Unregistering unknown task returns false cleanly.
        assert!(!registry.unregister("does-not-exist"));
        drop(g8);
    }

    #[test]
    fn abort_interrupt_foreground_handoff_and_lock_free_cancel_hooks() {
        let registry = ActiveTurnRegistry::new();
        let turn_cancel = CancelToken::new();
        let _guard = registry
            .register(make_reg(7, "t-fg", "c-fg", &turn_cancel))
            .unwrap();

        // Hook re-entering registry during `cancel_task`/`cancel_all` MUST NOT deadlock.
        let reg_in_hook = Arc::clone(&registry);
        let hook_count = Arc::new(AtomicUsize::new(999));
        let hook_count_bg = Arc::clone(&hook_count);
        let c_hook = CancelToken::new();
        let _g_hook = registry
            .register(make_reg(7, "t-hook", "c-hook", &c_hook))
            .unwrap();
        let _cancel_guard = c_hook.on_cancel(move || {
            hook_count_bg.store(reg_in_hook.active_count(), Ordering::SeqCst);
        });
        assert!(registry.cancel_task("t-hook", "storage_cancel"));
        assert_eq!(hook_count.load(Ordering::SeqCst), 2);
        assert!(!registry.cancel_task("t-hook", "second_cancel"));
        assert!(!registry.cancel_task("t-missing", "no_such_task"));

        // Interrupt before any foreground command reports `no_active_command`.
        assert_eq!(
            registry.interrupt_owned(7, "t-fg", "user_abort"),
            Some(json!({"interrupted": false, "reason": "no_active_command"}))
        );
        assert_eq!(registry.interrupt_owned(8, "t-fg", "user_abort"), None);

        // Register a foreground command bound to round 2; `interrupt_owned` cancels
        // ONLY the command token, leaving the Turn's CancelToken untouched!
        let cmd_interrupt = CancelToken::new();
        let round_guard = registry.bind_command_round("t-fg", "call-1", 2).unwrap();
        let handoff: BackgroundHandoffFn = Arc::new(|_deadline| Some("bg_handoff_1".into()));
        registry.register_foreground_command(
            "t-fg",
            "call-1",
            4242,
            cmd_interrupt.clone(),
            Arc::clone(&handoff),
        );
        assert!(registry.task_has_live_commands("t-fg"));

        // Wrong round/call reports `no_active_command`; exact round confirms handoff.
        assert_eq!(
            registry.background_command(7, "t-fg", 99, "call-1"),
            Some(json!({"backgrounded": false, "reason": "no_active_command"}))
        );
        assert_eq!(
            registry.background_command(7, "t-fg", 2, "call-1"),
            Some(json!({"backgrounded": true, "commandId": "bg_handoff_1"}))
        );
        // Expired deadline yields `handoff_timeout` without calling handoff.
        assert_eq!(
            registry.background_owned(7, "t-fg", 2, "call-1", 1),
            Some(json!({"backgrounded": false, "reason": "handoff_timeout"}))
        );
        assert_eq!(registry.background_command(8, "t-fg", 2, "call-1"), None);

        // Interrupting cancels only the foreground command slot.
        assert_eq!(
            registry.interrupt_owned(7, "t-fg", "user_abort"),
            Some(json!({"interrupted": true, "pid": 4242}))
        );
        assert!(cmd_interrupt.is_cancelled());
        assert!(!turn_cancel.is_cancelled());

        // `claim_background_command` rejects cancelled foreground command.
        assert!(registry
            .claim_background_command(7, "t-fg", 4242, None)
            .is_none());

        // Register a fresh un-cancelled command and claim it atomically once.
        let fresh_int = CancelToken::new();
        registry.register_foreground_command("t-fg", "call-1", 4343, fresh_int, handoff);
        let claimed = registry
            .claim_background_command(
                7,
                "t-fg",
                4343,
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .expect("live command claim must succeed");
        assert_eq!(claimed.1, "c-fg");
        assert!(registry
            .claim_background_command(7, "t-fg", 4343, None)
            .is_none());
        registry.clear_foreground_command("t-fg", 4242);
        assert!(!registry.task_has_live_commands("t-fg"));
        drop(round_guard);

        // Non-running status refuses interrupt & background.
        registry.set_status("t-fg", "paused");
        assert_eq!(
            registry.interrupt_owned(7, "t-fg", "user_abort"),
            Some(json!({"interrupted": false, "reason": "task_not_running"}))
        );
        assert_eq!(
            registry.background_command(7, "t-fg", 2, "call-1"),
            Some(json!({"backgrounded": false, "reason": "task_not_running"}))
        );

        // Owner abort fires turn CancelToken; foreign abort returns None.
        assert_eq!(registry.abort_owned(8, "t-fg", "foreign"), None);
        assert_eq!(
            registry.abort_owned(7, "t-fg", "user_abort"),
            Some(json!({"aborting": true, "status": "paused"}))
        );
        assert_eq!(turn_cancel.reason().as_deref(), Some("user_abort"));
    }

    #[test]
    fn client_tool_resolution_stdin_guidance_steers_compaction_retry_and_stop_attribution() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let guard = registry
            .register(make_reg(7, "t-io", "conv-io", &cancel))
            .unwrap();

        // 1. Client tool waiter: owner-scoped, single-resolution, unblocks waiter deterministically.
        assert!(registry
            .open_client_tool(8, "t-io", "call-1".into())
            .is_none());
        let waiter = registry
            .open_client_tool(7, "t-io", "call-1".into())
            .expect("owner opens client tool waiter");
        assert!(
            registry
                .open_client_tool(7, "t-io", "call-1".into())
                .is_none(),
            "duplicate open for same call_id must refuse"
        );
        let params = ActiveTurnRegistry::client_tool_callback_params(
            "t-io",
            &json!({"call_id": "call-1", "content": "client-ok"}),
        )
        .expect("valid client callback params");
        assert!(!registry.resolve_client_tool(8, "t-io", &params));
        let reg_bg = Arc::clone(&registry);
        let params_bg = params.clone();
        let resolver = thread::spawn(move || reg_bg.resolve_client_tool(7, "t-io", &params_bg));
        let outcome = waiter.wait(Duration::from_secs(5));
        assert!(resolver.join().unwrap());
        match outcome {
            ClientToolOutcome::Answered(reply) => {
                assert_eq!(reply.content, "client-ok");
                assert!(!reply.is_error);
            }
            ClientToolOutcome::Cancelled => panic!("expected Answered, got Cancelled"),
            ClientToolOutcome::TimedOut => panic!("expected Answered, got TimedOut"),
        }
        // Second delivery is rejected; dropping waiter unregisters slot.
        assert!(!registry.resolve_client_tool(7, "t-io", &params));
        drop(waiter);

        // 2. Stdin response returns false when no waiter registered.
        assert!(!registry.respond_to_command_stdin(7, "no-such-stdin", Some("yes\n")));
        assert!(!registry.respond_to_command_stdin(7, "no-such-stdin", None));

        // 3. Guidance answers and steers preserve FIFO order and owner isolation.
        assert_eq!(registry.resolve_guidance_owned(8, "t-io", "no"), None);
        assert_eq!(
            registry.resolve_guidance_owned(7, "t-io", "first"),
            Some(json!({"resolved": true}))
        );
        assert_eq!(
            registry.resolve_guidance_owned(7, "t-io", "second"),
            Some(json!({"resolved": true}))
        );
        assert_eq!(
            registry.drain_guidance_answers("t-io"),
            vec!["first".to_owned(), "second".to_owned()]
        );
        assert!(registry.drain_guidance_answers("t-io").is_empty());

        assert_eq!(registry.enqueue_steer(7, "t-io", json!({"n": 1})), Ok(1));
        assert_eq!(registry.enqueue_steer(7, "t-io", json!({"n": 2})), Ok(2));
        assert_eq!(
            registry.drain_steers("t-io"),
            vec![json!({"n": 1}), json!({"n": 2})]
        );
        assert!(registry.drain_steers("missing").is_empty());

        // 4. Compaction retry attachment enforces unique candidate, verifier, and single request_id.
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "conv-io".into(),
            task_id: "t-io".into(),
            turn_id: "turn-t-io".into(),
            attempt_id: "att-t-io".into(),
        };
        let worker = WorkerClaim {
            worker_id: "w-1".into(),
            fencing_token: 3,
        };
        registry.begin_compaction_retry(&identity, &worker, "tenant-a", 12);
        // Failed verifier refuses.
        assert_eq!(
            registry
                .attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-1", |_, _, _| false),
            None
        );
        // Wrong tenant refuses.
        assert_eq!(
            registry.attach_scheduled_compaction(7, "tenant-b", "conv-io", "req-1", |_, _, _| true),
            None
        );
        // Valid attachment succeeds and is idempotent for same `request_id`, refuses different one.
        assert_eq!(
            registry.attach_scheduled_compaction(
                7,
                "tenant-a",
                "conv-io",
                "req-1",
                |id, claim, rev| id.attempt_id == "att-t-io"
                    && claim.fencing_token == 3
                    && rev == 12
            ),
            Some("att-t-io".into())
        );
        assert_eq!(
            registry.attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-1", |_, _, _| true),
            Some("att-t-io".into())
        );
        assert_eq!(
            registry.attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-2", |_, _, _| true),
            None
        );
        assert_eq!(
            registry.end_compaction_retry("t-io", "att-t-io"),
            Some("req-1".into())
        );

        // 5. Stop attribution stamps live attempts and falls back after unregister only on matching cause.
        let restart = RestartIdentity::from_supervisor_record(
            &json!({"managerPid": 99u64, "lastRestart": {"restartId": "r-9", "source": "restart", "cause": "restart"}}),
            Some(99),
        )
        .unwrap();
        let attr =
            StopAttribution::new("planned_restart", RestartLookup::Named(restart), true).unwrap();
        assert_eq!(registry.cancel_all_for_stop(&attr), 1);
        assert_eq!(
            registry.stop_attribution_for("t-io", "planned_restart"),
            Some(attr.clone())
        );
        assert_eq!(registry.stop_attribution_for("t-io", "user_abort"), None);
        drop(guard);
        assert_eq!(
            registry.stop_attribution_for("t-io", "planned_restart"),
            Some(attr)
        );
        assert_eq!(registry.active_count(), 0);
    }
}
