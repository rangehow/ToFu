//! Pure-Rust ExecutionSession monotonic phase & resource-ownership state machine.
//!
//! Mirrors `lib/agent_core/execution_session.py`.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::CoreError;

pub const MAX_RESOURCES_PER_EXECUTION: usize = 16;

pub const ALLOWED_RESOURCE_NAMES: &[&str] = &[
    "admission",
    "billing",
    "model_route",
    "route",
    "tool_environment",
    "repository_scanner",
    "upstream",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionPhase {
    Created,
    Routed,
    Reserved,
    Admitted,
    Dispatching,
    Settling,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl ExecutionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Routed => "routed",
            Self::Reserved => "reserved",
            Self::Admitted => "admitted",
            Self::Dispatching => "dispatching",
            Self::Settling => "settling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "created" => Self::Created,
            "routed" => Self::Routed,
            "reserved" => Self::Reserved,
            "admitted" => Self::Admitted,
            "dispatching" => Self::Dispatching,
            "settling" => Self::Settling,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }

    pub fn pre_terminal_order(self) -> Option<u8> {
        Some(match self {
            Self::Created => 0,
            Self::Routed => 1,
            Self::Reserved => 2,
            Self::Admitted => 3,
            Self::Dispatching => 4,
            Self::Settling => 5,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct OwnedResourceMeta {
    pub name: String,
    pub release_order: i64,
    pub recoverable: bool,
    pub disposition: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SessionState {
    pub execution_id: String,
    pub kind: String,
    pub owner_user_id: i64,
    pub request_id: String,
    pub created_monotonic: f64,
    pub deadline_monotonic: Option<f64>,
    pub phase: ExecutionPhase,
    pub phase_changed_monotonic: f64,
    pub heartbeat_monotonic: f64,
    pub dispatch_started: bool,
    pub cancel_requested: bool,
    pub cancel_reason: String,
    pub resources: HashMap<String, OwnedResourceMeta>,
    pub terminal_receipt: Option<Value>,
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

impl SessionState {
    pub fn new(
        execution_id: &str,
        kind: &str,
        owner_user_id: i64,
        request_id: &str,
        deadline_seconds: Option<f64>,
        now_monotonic: f64,
    ) -> Result<Self, CoreError> {
        if execution_id.trim().is_empty() {
            return Err(CoreError::value("ExecutionSession requires execution_id"));
        }
        if owner_user_id < 1 {
            return Err(CoreError::value(
                "ExecutionSession requires a positive owner_user_id",
            ));
        }
        if let Some(ds) = deadline_seconds {
            if ds <= 0.0 {
                return Err(CoreError::value("deadline_seconds must be positive"));
            }
        }
        let kind_str = if kind.is_empty() { "execution" } else { kind };
        Ok(Self {
            execution_id: execution_id.to_owned(),
            kind: truncate_chars(kind_str, 64),
            owner_user_id,
            request_id: truncate_chars(request_id, 128),
            created_monotonic: now_monotonic,
            deadline_monotonic: deadline_seconds.map(|d| now_monotonic + d),
            phase: ExecutionPhase::Created,
            phase_changed_monotonic: now_monotonic,
            heartbeat_monotonic: now_monotonic,
            dispatch_started: false,
            cancel_requested: false,
            cancel_reason: String::new(),
            resources: HashMap::new(),
            terminal_receipt: None,
        })
    }

    pub fn advance(
        &mut self,
        target: ExecutionPhase,
        now_monotonic: f64,
    ) -> Result<(bool, String, String), CoreError> {
        let current = self.phase;
        if current.is_terminal() {
            return Ok((
                false,
                current.as_str().to_owned(),
                target.as_str().to_owned(),
            ));
        }
        if target.is_terminal() {
            return Err(CoreError::value("terminal transitions must use settle()"));
        }
        let cur_ord = current.pre_terminal_order().unwrap_or(0);
        let tgt_ord = target.pre_terminal_order().unwrap_or(0);
        if tgt_ord < cur_ord {
            return Err(CoreError::value(format!(
                "execution phase cannot regress {} -> {}",
                current.as_str(),
                target.as_str()
            )));
        }
        if target == current {
            self.heartbeat_monotonic = now_monotonic;
            return Ok((
                false,
                current.as_str().to_owned(),
                target.as_str().to_owned(),
            ));
        }
        self.phase = target;
        self.phase_changed_monotonic = now_monotonic;
        self.heartbeat_monotonic = now_monotonic;
        Ok((
            true,
            current.as_str().to_owned(),
            target.as_str().to_owned(),
        ))
    }

    pub fn mark_dispatch_started(
        &mut self,
        now_monotonic: f64,
    ) -> Result<(bool, String), CoreError> {
        let current = self.phase;
        if current.is_terminal() {
            return Ok((false, current.as_str().to_owned()));
        }
        let cur_ord = current.pre_terminal_order().unwrap_or(0);
        let disp_ord = ExecutionPhase::Dispatching.pre_terminal_order().unwrap();
        if disp_ord < cur_ord {
            return Err(CoreError::value(format!(
                "execution phase cannot regress {} -> {}",
                current.as_str(),
                ExecutionPhase::Dispatching.as_str()
            )));
        }
        let changed = current != ExecutionPhase::Dispatching;
        if changed {
            self.phase = ExecutionPhase::Dispatching;
            self.phase_changed_monotonic = now_monotonic;
        }
        self.heartbeat_monotonic = now_monotonic;
        self.dispatch_started = true;
        Ok((changed, current.as_str().to_owned()))
    }

    pub fn heartbeat(&mut self, now_monotonic: f64) {
        if self.terminal_receipt.is_none() {
            self.heartbeat_monotonic = now_monotonic;
        }
    }

    pub fn request_cancel(&mut self, reason: &str) -> bool {
        if self.terminal_receipt.is_some() {
            return false;
        }
        let first = !self.cancel_requested;
        self.cancel_requested = true;
        if first {
            let r = if reason.is_empty() {
                "cancelled"
            } else {
                reason
            };
            self.cancel_reason = truncate_chars(r, 96);
        }
        first
    }

    pub fn hold_resource(
        &mut self,
        name: &str,
        release_order: i64,
        recoverable: bool,
    ) -> Result<(), CoreError> {
        let resource_name = name.trim();
        if !ALLOWED_RESOURCE_NAMES.contains(&resource_name) {
            let label = if resource_name.is_empty() {
                "<empty>"
            } else {
                resource_name
            };
            return Err(CoreError::value(format!(
                "unsupported execution resource name: {label}"
            )));
        }
        if self.terminal_receipt.is_some() || self.phase == ExecutionPhase::Settling {
            return Err(CoreError::runtime(
                "cannot acquire a resource while execution is settling",
            ));
        }
        if self.resources.contains_key(resource_name) {
            return Err(CoreError::value(format!(
                "execution resource already held: {resource_name}"
            )));
        }
        if self.resources.len() >= MAX_RESOURCES_PER_EXECUTION {
            return Err(CoreError::runtime("execution resource budget exceeded"));
        }
        self.resources.insert(
            resource_name.to_owned(),
            OwnedResourceMeta {
                name: resource_name.to_owned(),
                release_order,
                recoverable,
                disposition: None,
            },
        );
        Ok(())
    }

    /// Begin settlement: validate terminal outcome, transition to `settling`,
    /// return existing frozen receipt if already settled, else return sorted
    /// resource release plan `[(name, recoverable)]` and settlement context fields.
    pub fn begin_settle(
        &mut self,
        outcome: ExecutionPhase,
        cause: &str,
        now_monotonic: f64,
    ) -> Result<Value, CoreError> {
        if !outcome.is_terminal() {
            return Err(CoreError::value("execution outcome must be terminal"));
        }
        if let Some(ref receipt) = self.terminal_receipt {
            return Ok(json!({
                "already_settled": true,
                "receipt": receipt,
            }));
        }
        if self.phase == ExecutionPhase::Settling {
            return Err(CoreError::runtime(
                "execution settlement is already in progress",
            ));
        }
        let previous_phase = self.phase;
        self.phase = ExecutionPhase::Settling;
        self.phase_changed_monotonic = now_monotonic;

        let mut list: Vec<&OwnedResourceMeta> = self.resources.values().collect();
        list.sort_by(|a, b| {
            b.release_order
                .cmp(&a.release_order)
                .then_with(|| a.name.cmp(&b.name))
        });
        let plan: Vec<Value> = list
            .into_iter()
            .filter(|r| r.disposition.is_none())
            .map(|r| {
                json!({
                    "name": r.name,
                    "recoverable": r.recoverable,
                })
            })
            .collect();
        Ok(json!({
            "already_settled": false,
            "previous_phase": previous_phase.as_str(),
            "cause": truncate_chars(cause, 128),
            "dispatch_started": self.dispatch_started,
            "resources": plan,
        }))
    }

    /// Compute final receipt after resources (and optional `on_completed`) have run.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_settle(
        &mut self,
        requested_outcome: ExecutionPhase,
        cause: &str,
        dispositions: Vec<(String, String)>,
        interrupted: bool,
        completion_failed: bool,
        now_monotonic: f64,
    ) -> Value {
        let invariants_satisfied = !interrupted && dispositions.iter().all(|(_, d)| d != "failed");
        let mut final_outcome = requested_outcome;
        let mut final_cause = truncate_chars(cause, 128);
        if !invariants_satisfied {
            final_outcome = ExecutionPhase::Failed;
            if final_cause.is_empty() {
                final_cause = "terminal_resource_invariant_failed".to_owned();
            }
        }
        if completion_failed {
            final_outcome = ExecutionPhase::Failed;
            if final_cause.is_empty() {
                final_cause = "completion_failed".to_owned();
            }
        }
        self.phase = final_outcome;
        self.phase_changed_monotonic = now_monotonic;
        self.heartbeat_monotonic = now_monotonic;
        let duration_seconds = (now_monotonic - self.created_monotonic).max(0.0);
        let disp_json: Vec<Value> = dispositions
            .into_iter()
            .map(|(n, d)| json!([n, d]))
            .collect();
        let receipt = json!({
            "execution_id": self.execution_id,
            "kind": self.kind,
            "requested_outcome": requested_outcome.as_str(),
            "outcome": final_outcome.as_str(),
            "cause": final_cause,
            "invariants_satisfied": invariants_satisfied,
            "resource_dispositions": disp_json,
            "duration_seconds": duration_seconds,
        });
        self.terminal_receipt = Some(receipt.clone());
        self.resources.clear();
        receipt
    }

    pub fn snapshot(&self, now_monotonic: f64) -> Value {
        let mut held: Vec<&str> = self
            .resources
            .iter()
            .filter(|(_, r)| r.disposition.is_none())
            .map(|(k, _)| k.as_str())
            .collect();
        held.sort_unstable();
        json!({
            "kind": self.kind,
            "phase": self.phase.as_str(),
            "age_seconds": (now_monotonic - self.created_monotonic).max(0.0),
            "phase_age_seconds": (now_monotonic - self.phase_changed_monotonic).max(0.0),
            "heartbeat_age_seconds": (now_monotonic - self.heartbeat_monotonic).max(0.0),
            "deadline_remaining_seconds": self.deadline_monotonic.map(|d| d - now_monotonic),
            "dispatch_started": self.dispatch_started,
            "cancel_requested": self.cancel_requested,
            "held_resources": held,
        })
    }
}

pub fn execution_outcome_for_task(
    status: &str,
    finish_reason: &str,
    has_event_error: bool,
) -> &'static str {
    if status == "error" || has_event_error {
        return "failed";
    }
    if matches!(status, "aborted" | "interrupted")
        || matches!(finish_reason, "aborted" | "cancelled" | "interrupted")
    {
        return "cancelled";
    }
    if matches!(finish_reason, "timeout" | "timed_out") {
        return "timed_out";
    }
    "completed"
}

/// Cancel overdue non-terminal sessions in-place and return cancelled session kinds.
pub fn reconcile_overdue_sessions(
    sessions: &mut HashMap<u64, SessionState>,
    handles: &[u64],
    now_monotonic: f64,
) -> Value {
    let mut cancelled_kinds = Vec::new();
    for &h in handles {
        let Some(s) = sessions.get_mut(&h) else {
            continue;
        };
        let Some(deadline) = s.deadline_monotonic else {
            continue;
        };
        if deadline > now_monotonic || s.terminal_receipt.is_some() {
            continue;
        }
        if s.request_cancel("execution_deadline_exceeded") {
            cancelled_kinds.push(s.kind.clone());
        }
    }
    json!({
        "overdue": cancelled_kinds.len(),
        "cancelled_kinds": cancelled_kinds,
    })
}

/// Collect bounded active execution session snapshots in one call.
pub fn active_session_snapshots(
    sessions: &HashMap<u64, SessionState>,
    handles: &[u64],
    limit: i64,
    now_monotonic: f64,
) -> Value {
    let bounded_limit = limit.clamp(1, 1024) as usize;
    let mut out = Vec::with_capacity(handles.len().min(bounded_limit));
    for &h in handles.iter().take(bounded_limit) {
        if let Some(s) = sessions.get(&h) {
            out.push(s.snapshot(now_monotonic));
        }
    }
    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_monotonic_phases_and_release_order() {
        let mut s = SessionState::new("ex-1", "chat", 1, "req-1", Some(10.0), 100.0).unwrap();
        assert!(s.advance(ExecutionPhase::Routed, 101.0).unwrap().0);
        assert!(s.advance(ExecutionPhase::Created, 102.0).is_err());
        s.hold_resource("admission", 100, true).unwrap();
        s.hold_resource("billing", 300, true).unwrap();
        s.hold_resource("model_route", 200, false).unwrap();

        let plan = s
            .begin_settle(ExecutionPhase::Completed, "", 105.0)
            .unwrap();
        let names: Vec<&str> = plan["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["billing", "model_route", "admission"]);

        let receipt = s.finalize_settle(
            ExecutionPhase::Completed,
            "",
            vec![
                ("billing".into(), "released".into()),
                ("model_route".into(), "failed".into()),
                ("admission".into(), "deferred".into()),
            ],
            false,
            false,
            106.0,
        );
        assert_eq!(receipt["outcome"], "failed");
        assert_eq!(receipt["invariants_satisfied"], false);
    }
}
