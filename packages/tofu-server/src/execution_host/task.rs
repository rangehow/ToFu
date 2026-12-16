//! One live task's shared control plane.
//!
//! The host owns admission and the terminal registry; this type is the
//! per-task state the engine thread, the steer lane, the abort path and status
//! readers share. It is not a durable store: task/event persistence goes
//! through the composed `DurableStore` and `EventSink` ports.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

use crate::execution_host::ops::TaskIdentity;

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
    published_events: AtomicUsize,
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
            published_events: AtomicUsize::new(0),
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
        self.state.lock().unwrap_or_else(|e| e.into_inner()).status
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
            .filter(|record| record.get("deliveryState").and_then(Value::as_str) == Some("pending"))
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
        if block_ids.is_empty() {
            return;
        }
        let mut queue = self.steers.lock().unwrap_or_else(|e| e.into_inner());
        let mut requeued = Vec::new();
        let mut still_taken = Vec::new();
        for record in std::mem::take(&mut queue.taken) {
            let block = record["blockId"].as_str().unwrap_or("");
            if block_ids.iter().any(|id| id == block) {
                requeued.push(record);
            } else {
                still_taken.push(record);
            }
        }
        queue.taken = still_taken;
        if !requeued.is_empty() {
            // Prepend requeued steers ahead of newly queued pending steers so
            // retry preserves original FIFO ordering on the next round boundary.
            let newer_pending = std::mem::take(&mut queue.pending);
            requeued.extend(newer_pending);
            queue.pending = requeued;
        }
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

    pub fn record_event(&self, _event: &Value) {
        self.touch_activity();
        self.published_events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn event_count(&self) -> usize {
        self.published_events.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Barrier;

    fn sample_identity() -> TaskIdentity {
        TaskIdentity {
            owner_user_id: 7,
            task_id: "task-1".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "attempt-1".into(),
        }
    }

    fn report(
        terminal: &'static str,
        committed: bool,
        finish_reason: Option<&str>,
        error_kind: Option<&str>,
    ) -> SessionReport {
        SessionReport {
            task_id: "task-1".into(),
            attempt_id: "attempt-1".into(),
            terminal,
            terminal_committed: committed,
            finish_reason: finish_reason.map(str::to_owned),
            content: "result".into(),
            error_kind: error_kind.map(str::to_owned),
            error_detail: None,
            requests: 1,
            tools: Vec::new(),
            published_events: 2,
        }
    }

    #[test]
    fn task_status_names_and_terminal_flags_cover_every_variant() {
        let cases = [
            (TaskStatus::Running, "running", false),
            (TaskStatus::Cancelling, "cancelling", false),
            (TaskStatus::Completed, "completed", true),
            (TaskStatus::Failed, "failed", true),
            (TaskStatus::Aborted, "aborted", true),
            (TaskStatus::Interrupted, "interrupted", true),
        ];
        for (status, expected_name, expected_terminal) in cases {
            assert_eq!(status.as_str(), expected_name);
            assert_eq!(status.is_terminal(), expected_terminal);
        }
    }

    #[test]
    fn session_report_status_enforces_durability_and_terminal_precedence() {
        // Uncommitted reports are always Interrupted regardless of verdict.
        assert_eq!(
            report("done", false, Some("stop"), None).status(),
            TaskStatus::Interrupted
        );
        assert_eq!(
            report("aborted", false, Some("aborted"), None).status(),
            TaskStatus::Interrupted
        );
        assert_eq!(
            report("error", false, None, Some("provider_error")).status(),
            TaskStatus::Interrupted
        );

        // Committed aborted/error/done outcomes map cleanly.
        assert_eq!(
            report("aborted", true, Some("stop"), None).status(),
            TaskStatus::Aborted
        );
        assert_eq!(
            report("done", true, Some("aborted"), None).status(),
            TaskStatus::Aborted
        );
        assert_eq!(
            report("error", true, None, None).status(),
            TaskStatus::Failed
        );
        assert_eq!(
            report("done", true, Some("stop"), Some("tool_failed")).status(),
            TaskStatus::Failed
        );
        assert_eq!(
            report("done", true, Some("stop"), None).status(),
            TaskStatus::Completed
        );
    }

    #[test]
    fn cancel_and_finish_enforce_monotonic_idempotent_transitions() {
        let control = TaskControl::new(sample_identity());
        assert_eq!(control.identity().task_id, "task-1");
        assert_eq!(control.status(), TaskStatus::Running);
        assert_eq!(control.abort_reason(), None);
        assert_eq!(control.report(), None);
        assert!(control.last_activity_at_ms() > 0);
        assert_eq!(control.event_count(), 0);

        // First cancel transitions Running -> Cancelling and records reason.
        assert!(control.cancel("user_abort"));
        assert_eq!(control.status(), TaskStatus::Cancelling);
        assert_eq!(control.abort_reason().as_deref(), Some("user_abort"));
        assert!(control.cancel_token().is_cancelled());

        // Second cancel is a no-op and preserves the original abort reason.
        assert!(!control.cancel("second_reason"));
        assert_eq!(control.abort_reason().as_deref(), Some("user_abort"));

        // First terminal settlement wins; subsequent finish calls are ignored.
        let first = report("aborted", true, Some("aborted"), None);
        control.finish(first.clone());
        assert_eq!(control.status(), TaskStatus::Aborted);
        assert_eq!(control.report(), Some(first.clone()));

        let competing = report("done", true, Some("stop"), None);
        control.finish(competing);
        assert_eq!(control.status(), TaskStatus::Aborted);
        assert_eq!(control.report(), Some(first));

        // Cancel after terminal settlement is refused without mutating state.
        assert!(!control.cancel("late_abort"));
        assert_eq!(control.status(), TaskStatus::Aborted);
    }

    #[test]
    fn wait_for_terminal_returns_none_at_zero_timeout_and_wakes_on_finish() {
        let control = TaskControl::new(sample_identity());
        assert_eq!(control.wait_for_terminal(Duration::ZERO), None);

        let barrier = Arc::new(Barrier::new(2));
        let finisher_control = Arc::clone(&control);
        let finisher_barrier = Arc::clone(&barrier);
        let expected = report("done", true, Some("stop"), None);
        let expected_clone = expected.clone();
        let handle = std::thread::spawn(move || {
            finisher_barrier.wait();
            finisher_control.finish(expected_clone);
        });
        barrier.wait();
        let observed = control.wait_for_terminal(Duration::from_secs(5));
        handle.join().expect("finisher thread joined");
        assert_eq!(observed, Some(expected));
    }

    #[test]
    fn steer_queue_deduplicates_takes_confirms_and_requeues_deterministically() {
        let control = TaskControl::new(sample_identity());

        // Missing blockId is refused.
        assert!(!control.enqueue_steer(json!({"text": "no block id"})));
        assert_eq!(control.queued_steers(), 0);

        let b1 = json!({"blockId": "blk-1", "deliveryState": "pending", "text": "one"});
        let b2 = json!({"blockId": "blk-2", "deliveryState": "pending", "text": "two"});
        let b3 = json!({"blockId": "blk-3", "deliveryState": "delivered", "text": "three"});
        assert!(control.enqueue_steer(b1.clone()));
        assert!(!control.enqueue_steer(b1.clone()));
        assert!(control.enqueue_steer(b2.clone()));
        assert!(control.enqueue_steer(b3));
        assert_eq!(control.queued_steers(), 3);
        assert_eq!(
            control.live_block_ids(),
            vec!["blk-1".to_owned(), "blk-2".to_owned(), "blk-3".to_owned()]
        );

        // live_records moves pending -> taken and filters to deliveryState == "pending".
        let taken = control.live_records();
        assert_eq!(taken, vec![b1.clone(), b2.clone()]);
        assert_eq!(control.queued_steers(), 0);
        // Already taken blockId cannot be re-enqueued.
        assert!(!control.enqueue_steer(b1.clone()));

        // confirm_steers moves blk-1 into delivered and removes it from live_block_ids.
        control.confirm_steers(&["blk-1".to_owned()]);
        assert_eq!(
            control.live_block_ids(),
            vec!["blk-2".to_owned(), "blk-3".to_owned()]
        );
        // Delivered blockId cannot be re-enqueued.
        assert!(!control.enqueue_steer(b1));

        // requeue_steers returns blk-2 back to the front of pending (ahead of
        // any newer steers) so the next live_records() call yields it again.
        let b4 = json!({"blockId": "blk-4", "deliveryState": "pending", "text": "four"});
        assert!(control.enqueue_steer(b4.clone()));
        control.requeue_steers(&["blk-2".to_owned()]);
        assert_eq!(control.queued_steers(), 2);
        assert_eq!(
            control.live_block_ids(),
            vec!["blk-2".to_owned(), "blk-4".to_owned(), "blk-3".to_owned()]
        );
        assert_eq!(control.live_records(), vec![b2, b4]);
        assert_eq!(control.queued_steers(), 0);

        // record_event increments event_count and refreshes activity timestamp.
        let before_ts = control.last_activity_at_ms();
        control.record_event(&json!({"type": "delta", "content": "hi"}));
        assert_eq!(control.event_count(), 1);
        assert!(control.last_activity_at_ms() >= before_ts);
    }
}
