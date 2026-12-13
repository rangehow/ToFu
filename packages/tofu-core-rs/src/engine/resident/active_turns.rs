//! Active turn registry, command round guards, steering, and client-tool waiters.

use super::*;

/// A planned restart's drain closed attempt admission in this dying process.
pub const REFUSED_BY_PLANNED_RESTART: &str =
    "this host is quiescing for a planned restart; no new attempt is admitted";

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

struct SettledTaskEntry {
    owner_user_id: u64,
    started_at_ms: u64,
    task_id: String,
    snapshot: Value,
}

/// Owner-scoped registry of live Turns and background commands hosted in this
/// resident process. Holds no capacity cap: every accepted Turn registers freely.
#[derive(Default)]
pub struct ActiveTurnRegistry {
    pub(crate) command_stdin: Arc<super::super::tools::command_stdin::CommandStdinRegistry>,
    turns: Mutex<HashMap<String, ActiveTurnEntry>>,
    settled_turns: Mutex<HashMap<String, SettledTaskEntry>>,
    /// A planned restart is draining: new attempt admissions are refused so the
    /// successor process owns them (`engine::restart_drain`).
    quiescing: std::sync::atomic::AtomicBool,
    /// The last planned-restart drain record (`engine::restart_drain`).
    last_drain: Mutex<Option<Value>>,
    /// The stop this process is serving right now ([`super::super::stop_attribution`]).
    /// Replaced, never merged: one process has one stop in progress, and an
    /// attempt reads it back through [`Self::stop_attribution_for`].
    stop: Mutex<Option<super::super::stop_attribution::StopAttribution>>,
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
            },
        );
        drop(guard);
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
    }

    /// True once a planned restart's drain closed admission.
    pub fn is_quiescing(&self) -> bool {
        self.quiescing.load(std::sync::atomic::Ordering::SeqCst)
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

    pub fn unregister(&self, task_id: &str) -> bool {
        let removed = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        let Some(entry) = removed else {
            return false;
        };
        let settled = SettledTaskEntry {
            owner_user_id: entry.owner_user_id,
            started_at_ms: entry.started_at_ms,
            task_id: entry.task_id.clone(),
            snapshot: Self::project_settled_task_view(&entry),
        };
        self.settled_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(entry.task_id, settled);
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
        let handles: Vec<Arc<BackgroundCommandHandle>> = {
            let mut bg = self
                .background_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            bg.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            handle.terminate_and_join();
        }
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
            let settled = self.settled_turns.lock().unwrap_or_else(|e| e.into_inner());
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

    fn project_settled_task_view(entry: &ActiveTurnEntry) -> Value {
        let mut view = Self::project_task_view(entry);
        if let Some(obj) = view.as_object_mut() {
            obj.insert("active".into(), json!(false));
            obj.insert("settled".into(), json!(true));
            obj.insert("finishedAtMs".into(), json!(now_unix_ms()));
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

    #[cfg(target_os = "linux")]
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
