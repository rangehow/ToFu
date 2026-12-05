//! Absolute deadline for an attended main conversation Attempt with no token or tool limit.
use super::super::cancel::CancelToken;
use serde_json::Value;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_agent_core::limits::{evaluate_local_limit_reason, validate_execution_limits};

pub(in crate::engine) const EXCEEDED: &str = "execution_deadline_exceeded";

pub(super) struct Deadline {
    timestamp: f64,
}

impl Deadline {
    pub(super) fn read(attempt: &Value, job: &Value, owner: u64) -> Option<Self> {
        let principal = &job["payload"]["principal"];
        let identity = &attempt["config"]["_conversationExecutionIdentity"];
        if attempt["operation"] != "generate"
            || principal["kind"] != "user"
            || principal["owner_user_id"] != owner
            || identity["version"] != 1
            || identity["attended"] != true
            || identity["principal"] != *principal
        {
            return None;
        }
        let limits = validate_execution_limits(&attempt["config"]["executionLimits"]).ok()??;
        if limits.max_tokens.is_some() || limits.max_tool_calls.is_some() {
            return None;
        }
        Some(Self {
            timestamp: limits.deadline?,
        })
    }

    fn now() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("valid wall clock for an execution deadline")
            .as_secs_f64()
    }

    pub(super) fn expired(&self) -> bool {
        evaluate_local_limit_reason(
            &serde_json::json!({"deadline":self.timestamp}),
            0,
            0,
            0,
            Self::now(),
        ) == Some(EXCEEDED)
    }

    pub(super) fn arm(&self, cancel: &CancelToken) -> Option<DeadlineGuard> {
        let remaining = self.timestamp - Self::now();
        if remaining <= 0.0 {
            cancel.cancel(EXCEEDED);
            return None;
        }
        let wait_time = Duration::try_from_secs_f64(remaining).unwrap_or(Duration::MAX);
        if let Some(cutoff) = Instant::now().checked_add(wait_time) {
            cancel.set_deadline(cutoff, EXCEEDED);
        }
        let (done, wait) = mpsc::channel();
        let cancel = cancel.clone();
        let worker = thread::spawn(move || {
            if wait.recv_timeout(wait_time) == Err(mpsc::RecvTimeoutError::Timeout) {
                cancel.cancel(EXCEEDED);
            }
        });
        Some(DeadlineGuard {
            done,
            worker: Some(worker),
        })
    }
}

pub(super) struct DeadlineGuard {
    done: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        let _ = self.done.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
