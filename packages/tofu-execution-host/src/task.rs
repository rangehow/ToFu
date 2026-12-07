//! One live task's shared control plane.
//!
//! The host owns admission and the terminal registry; this type is the
//! per-task state the engine thread, the steer lane, the abort path and status
//! readers share. It is not a durable store: task/event persistence goes
//! through the composed `DurableStore` and `EventSink` ports.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

use serde_json::Value;
use tofu_core_rs::engine::cancel::CancelToken;

use crate::ops::TaskIdentity;

/// Live lifecycle of one native task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    Aborted,
    Interrupted,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Interrupted => "interrupted",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Aborted | Self::Interrupted
        )
    }
}

/// One settled tool call, bounded for status projection.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallReport {
    pub round: u32,
    pub call_id: String,
    pub name: String,
    pub effect_state: Option<String>,
    pub is_error: bool,
    pub result_chars: usize,
    pub result_preview: String,
}

/// Everything observable about one settled attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionReport {
    pub task_id: String,
    pub attempt_id: String,
    /// `done`, `error` or `aborted` (the engine terminal kind).
    pub terminal: &'static str,
    /// `kind` is a verdict, not proof of durability.
    pub terminal_committed: bool,
    pub finish_reason: Option<String>,
    pub content: String,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
    pub requests: u32,
    pub tools: Vec<ToolCallReport>,
    pub published_events: usize,
}

impl SessionReport {
    pub fn status(&self) -> TaskStatus {
        if !self.terminal_committed {
            return TaskStatus::Interrupted;
        }
        if self.terminal == "aborted" || self.finish_reason.as_deref() == Some("aborted") {
            return TaskStatus::Aborted;
        }
        if self.terminal == "error" || self.error_kind.is_some() {
            return TaskStatus::Failed;
        }
        TaskStatus::Completed
    }
}

struct ControlState {
    status: TaskStatus,
    report: Option<SessionReport>,
    abort_reason: Option<String>,
}

#[derive(Default)]
struct SteerQueue {
    pending: Vec<Value>,
    taken: Vec<Value>,
    delivered: Vec<String>,
    requeued: Vec<Value>,
}

impl SteerQueue {
    fn contains(&self, block_id: &str) -> bool {
        self.pending
            .iter()
            .chain(self.taken.iter())
            .any(|record| record["blockId"].as_str() == Some(block_id))
            || self.delivered.iter().any(|id| id == block_id)
    }
}

/// Shared per-task control.
pub struct TaskControl {
    identity: TaskIdentity,
    cancel: CancelToken,
    state: Mutex<ControlState>,
    changed: Condvar,
    steers: Mutex<SteerQueue>,
    events: Mutex<Vec<Value>>,
    last_activity_at_ms: AtomicU64,
}

impl TaskControl {
    pub fn new(identity: TaskIdentity) -> Arc<Self> {
        Arc::new(Self {
            identity,
            cancel: CancelToken::new(),
            state: Mutex::new(ControlState {
                status: TaskStatus::Running,
                report: None,
                abort_reason: None,
            }),
            changed: Condvar::new(),
            steers: Mutex::new(SteerQueue::default()),
            events: Mutex::new(Vec::new()),
            last_activity_at_ms: AtomicU64::new(now_unix_ms()),
        })
    }

    pub fn last_activity_at_ms(&self) -> u64 {
        self.last_activity_at_ms.load(Ordering::Relaxed)
    }

    pub fn touch_activity(&self) {
        self.last_activity_at_ms
            .store(now_unix_ms(), Ordering::Relaxed);
    }

    pub fn identity(&self) -> &TaskIdentity {
        &self.identity
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Accept a Stop. Returns true only for the first acceptance.
    pub fn cancel(&self, reason: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.status.is_terminal() {
            return false;
        }
        let accepted = self.cancel.cancel(reason);
        if accepted {
            state.abort_reason = Some(reason.to_owned());
            if state.status == TaskStatus::Running {
                state.status = TaskStatus::Cancelling;
            }
            self.changed.notify_all();
        }
        accepted
    }

    pub fn abort_reason(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .abort_reason
            .clone()
    }

    pub fn status(&self) -> TaskStatus {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
    }

    pub fn finish(&self, report: SessionReport) {
        let status = report.status();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.status.is_terminal() {
            return;
        }
        state.status = status;
        state.report = Some(report);
        self.changed.notify_all();
    }

    pub fn report(&self) -> Option<SessionReport> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .report
            .clone()
    }

    /// Wait for settlement. The caller owns the wait bound; the host adds no
    /// tuning timeout of its own.
    pub fn wait_for_terminal(&self, timeout: Duration) -> Option<SessionReport> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| state.report.is_none())
            .unwrap_or_else(|e| e.into_inner());
        state.report.clone()
    }

    /// Queue one committed steer record for the next round boundary.
    pub fn enqueue_steer(&self, record: Value) -> bool {
        let Some(block_id) = record.get("blockId").and_then(Value::as_str) else {
            return false;
        };
        let mut queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        if queue.contains(block_id) {
            return false;
        }
        queue.pending.push(record);
        true
    }

    /// The live records the engine should consider at this boundary. Pending
    /// records become taken; a taken record stays until the engine confirms or
    /// requeues it, and the engine ledger prevents a second injection.
    pub fn live_records(&self) -> Vec<Value> {
        let mut queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        let pending = std::mem::take(&mut queue.pending);
        queue.taken.extend(pending);
        queue
            .taken
            .iter()
            .filter(|record| {
                record.get("deliveryState").and_then(Value::as_str) == Some("pending")
            })
            .cloned()
            .collect()
    }

    pub fn confirm_steers(&self, block_ids: &[String]) {
        let mut queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        for block_id in block_ids {
            queue
                .pending
                .retain(|record| record["blockId"].as_str() != Some(block_id.as_str()));
            queue
                .taken
                .retain(|record| record["blockId"].as_str() != Some(block_id.as_str()));
            if !queue.delivered.iter().any(|id| id == block_id) {
                queue.delivered.push(block_id.clone());
            }
        }
    }

    pub fn requeue_steers(&self, block_ids: &[String]) {
        let mut queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        let mut still_taken = Vec::new();
        for record in std::mem::take(&mut queue.taken) {
            let block = record["blockId"].as_str().unwrap_or("");
            if block_ids.iter().any(|id| id == block) {
                queue.requeued.push(record);
            } else {
                still_taken.push(record);
            }
        }
        queue.taken = still_taken;
    }

    pub fn queued_steers(&self) -> usize {
        self.steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len()
    }

    /// Block identities this process owns (pending or taken live steers).
    pub fn live_block_ids(&self) -> Vec<String> {
        let queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        queue
            .pending
            .iter()
            .chain(queue.taken.iter())
            .filter_map(|record| record["blockId"].as_str().map(str::to_owned))
            .collect()
    }

    pub fn record_event(&self, event: &Value) {
        self.touch_activity();
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
    }

    pub fn events(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn event_count(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}
