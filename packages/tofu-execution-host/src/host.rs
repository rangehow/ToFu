//! The resident execution host: admission, owner scoping, live steer, Stop and
//! terminal status over one launcher per accepted task.
//!
//! Concurrency model: each accepted task runs on its own OS thread
//! (`std::thread::spawn`), never a hardware-derived pool. The host holds only
//! live control planes and compact settled receipts; durable task state and
//! events remain with the composed `DurableStore`/`EventSink` owners.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use tofu_core_rs::engine::ports::EventSink;
use tofu_core_rs::engine::steer::{
    SteerCommand, MAX_COMMAND_ID_CHARS, MAX_STEER_TEXT_CHARS,
};

use crate::engine::{ControlEventSink, NullEventSink, SessionLauncher, TeeSink};
use crate::error::{HostError, OWNER};
use crate::ops::{
    AbortReceipt, AbortRequest, BackgroundCommandRequest, EventRequest, ExecutionHostPort,
    HostCapability, StartReceipt, StartRequest, SteerReceipt, SteerRequest, TaskSnapshot,
};
use crate::task::{SessionReport, TaskControl, TaskStatus};

pub const HOST_REASON: &str =
    "the resident execution host runs the tofu-core-rs agent loop in-process over the composed \
     provider/tool/storage/event ports; no Python execution host is spawned";

struct ActiveTask {
    owner_user_id: u64,
    attempt_id: String,
    registered_at: SystemTime,
    control: Arc<TaskControl>,
    join: Option<std::thread::JoinHandle<()>>,
}

struct SettledTask {
    owner_user_id: u64,
    attempt_id: String,
    status: TaskStatus,
    report: SessionReport,
    last_activity_at_ms: u64,
}

type SettlementObserver = dyn Fn(&StartRequest, &SessionReport) + Send + Sync;

struct HostInner {
    launcher: Arc<dyn SessionLauncher>,
    settlement: OnceLock<Arc<SettlementObserver>>,
    sink: Arc<dyn EventSink>,
    admission: Mutex<()>,
    active: Mutex<HashMap<String, ActiveTask>>,
    settled: Mutex<HashMap<String, SettledTask>>,
    shutting_down: AtomicBool,
}

impl HostInner {
    fn find_active<'a>(
        &self,
        active: &'a HashMap<String, ActiveTask>,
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
        let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
        active
            .values()
            .filter(|entry| {
                entry.owner_user_id == owner_user_id
                    && entry.control.identity().conversation_id == conversation_id
                    && entry.registered_at <= stop_at
                    && entry.control.cancel("user_abort")
            })
            .count()
    }

    pub fn with_event_sink(launcher: Arc<dyn SessionLauncher>, sink: Arc<dyn EventSink>) -> Self {
        Self {
            inner: Arc::new(HostInner {
                launcher,
                settlement: OnceLock::new(),
                sink,
                admission: Mutex::new(()),
                active: Mutex::new(HashMap::new()),
                settled: Mutex::new(HashMap::new()),
                shutting_down: AtomicBool::new(false),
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
        let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
        match settled.get(task_id) {
            Some(entry) if entry.owner_user_id == owner_user_id => Ok(()),
            _ => Err(HostError::TaskNotFound {
                task_id: task_id.to_owned(),
            }),
        }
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
        let _admission = self.inner.admission.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(HostError::ShuttingDown);
        }
        let key = request.identity.task_id.clone();
        let attempt_id = request.identity.attempt_id.clone();
        let owner_user_id = request.identity.owner_user_id;

        let stale_join = {
            let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            match active.get(&key) {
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
                Some(_) => active.remove(&key).and_then(|entry| entry.join),
                None => None,
            }
        };
        if let Some(join) = stale_join {
            let _ = join.join();
        }

        {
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
                settled.remove(&key);
            }
        }

        request.validate()?;
        self.inner.launcher.validate(&request)?;
        let control = TaskControl::new(request.identity.clone());
        let cancel = control.cancel_token();
        let sink = Arc::new(TeeSink::new(vec![
            Arc::new(ControlEventSink::new(Arc::clone(&control))),
            Arc::clone(&self.inner.sink),
        ]));
        {
            let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(
                key.clone(),
                ActiveTask {
                    owner_user_id,
                    attempt_id: attempt_id.clone(),
                    registered_at: SystemTime::now(),
                    control: Arc::clone(&control),
                    join: None,
                },
            );
        }

        let weak = Arc::downgrade(&self.inner);
        let launcher = Arc::clone(&self.inner.launcher);
        let thread_control = Arc::clone(&control);
        let thread_request = request.clone();
        let thread_key = key.clone();
        let thread_attempt = attempt_id.clone();
        let thread_owner = owner_user_id;
        let spawned = std::thread::Builder::new()
            .name(format!("tofu-exec-{}", short_name(&key)))
            .spawn(move || {
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    launcher.launch(&thread_request, Arc::clone(&thread_control), cancel, sink)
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
                        observer(&thread_request, &report);
                    }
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
                            attempt_id: thread_attempt,
                            status: report.status(),
                            report,
                            last_activity_at_ms: thread_control.last_activity_at_ms(),
                        },
                    );
                }
            });
        match spawned {
            Ok(handle) => {
                let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = active.get_mut(&key) {
                    entry.join = Some(handle);
                }
                Ok(StartReceipt {
                    task_id: key,
                    attempt_id,
                    accepted: true,
                    duplicate: false,
                })
            }
            Err(error) => {
                let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
                active.remove(&key);
                control.finish(failed_report_detail(
                    &request,
                    "execution_thread_spawn_failed",
                    &error.to_string(),
                ));
                Err(HostError::ThreadSpawn {
                    detail: error.to_string(),
                })
            }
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
        let block_id = record["blockId"]
            .as_str()
            .unwrap_or("")
            .to_owned();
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

    fn background_command(
        &self,
        request: BackgroundCommandRequest,
    ) -> Result<Value, HostError> {
        self.task_visible(request.owner_user_id, &request.task_id)?;
        Err(HostError::UnsupportedOperation {
            operation: "background-command",
            reason: "background `run_command` handoff is not implemented by the native host yet"
                .to_owned(),
        })
    }

    fn submit_event(&self, request: EventRequest) -> Result<Value, HostError> {
        self.task_visible(request.owner_user_id, &request.task_id)?;
        Err(HostError::UnsupportedOperation {
            operation: "event",
            reason: "task-scoped external events (tool_result/human-response) still belong to \
                     the retained client-tool protocol and are not wired to the native loop"
                .to_owned(),
        })
    }

    fn status(
        &self,
        owner_user_id: u64,
        task_id: &str,
    ) -> Result<TaskSnapshot, HostError> {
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
        let settled = self.inner.settled.lock().unwrap_or_else(|e| e.into_inner());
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
        let _admission = self.inner.admission.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let mut handles = Vec::new();
        let mut controls = Vec::new();
        {
            let mut active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            for entry in active.values_mut() {
                controls.push(Arc::clone(&entry.control));
                if let Some(handle) = entry.join.take() {
                    handles.push(handle);
                }
            }
        }
        for control in &controls {
            if !control.status().is_terminal() {
                control.cancel(reason);
            }
        }
        let count = handles.len();
        for handle in handles {
            let _ = handle.join();
        }
        count
    }
}

impl Drop for NativeExecutionHost {
    fn drop(&mut self) {
        // Only the owner drops the inner host; a Weak-upgraded task thread
        // never reaches this path.
        if Arc::strong_count(&self.inner) == 1 {
            let _ = self.shutdown("server_shutdown");
        }
    }
}

/// Wait for a task's terminal report. The caller supplies the wait bound.
pub fn wait_for_terminal(
    host: &dyn ExecutionHostPort,
    owner_user_id: u64,
    task_id: &str,
    timeout: Duration,
) -> Result<Option<SessionReport>, HostError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let snapshot = host.status(owner_user_id, task_id)?;
        if let Some(report) = snapshot.terminal {
            return Ok(Some(report));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

fn short_name(task_id: &str) -> String {
    task_id.chars().take(40).collect()
}

fn failed_report(request: &StartRequest, error: &HostError) -> SessionReport {
    failed_report_detail(request, error.code(), &error.detail())
}

fn failed_report_detail(
    request: &StartRequest,
    code: &str,
    detail: &str,
) -> SessionReport {
    SessionReport {
        task_id: request.identity.task_id.clone(),
        attempt_id: request.identity.attempt_id.clone(),
        terminal: "error",
        terminal_committed: false,
        finish_reason: None,
        content: request.content.clone(),
        error_kind: Some(code.to_owned()),
        error_detail: Some(detail.to_owned()),
        requests: 0,
        tools: Vec::new(),
        published_events: 0,
    }
}
